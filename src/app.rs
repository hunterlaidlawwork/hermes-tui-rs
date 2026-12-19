//! Application state: transcript blocks, multiline input editor, history,
//! commands, turn lifecycle and the status counters. No rendering here.

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyModifiers};
use serde_json::Value;
use unicode_width::UnicodeWidthStr;

use crate::engine::{Engine, Turn, TurnMessage};
use crate::event::{Event, Tokens, session_id_from_stderr};
use crate::mentions::{self, MentionLimits};
use crate::stack::StackState;
use crate::theme::Theme;

/// In-chat command help, shown by `/help`.
pub const COMMAND_HELP: &str = "\
/help              show this help
/quit              exit (or Ctrl-C on empty input)
/clear             clear the transcript and start a new session
/profile [name]    list profiles in ~/.hermes/profiles, or switch profile
/model [id]        show or set the model override (`/model -` clears it)
/resume <id|latest> resume a session on the next message
/stack             toggle the stack health panel
/errors [fix <id>|status]  report Hermes errors via errfix (list, fix one, job status)

@path              attach a file (Tab completes the path; contents go with the next message)

Enter submit · Shift+Enter or Ctrl+J newline · Tab complete @path
Up/Down history on the first/last input line · PgUp/PgDn or wheel scroll the chat
Ctrl-C stop the running turn, or quit on empty input · Esc stop the running turn";

/// Binary used for `/errors` (`ERRFIX_BIN` overrides it; default `errfix`).
fn errfix_bin() -> String {
    std::env::var("ERRFIX_BIN").ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "errfix".to_string())
}

/// Run the errfix CLI with fixed argv and return stdout, or a plain install/exit message.
fn errfix_run(args: &[&str]) -> Result<String, String> {
    let bin = errfix_bin();
    let out = Command::new(&bin).args(args).output().map_err(|e| {
        format!("errfix is not installed ({e}) — install errfix-rs: sh ~/projects/errfix-rs/install.sh")
    })?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let msg =
            if err.trim().is_empty() { String::from_utf8_lossy(&out.stdout).into_owned() } else { err.into_owned() };
        return Err(format!(
            "errfix exited {}: {}",
            out.status.code().unwrap_or(-1),
            msg.trim().chars().take(200).collect::<String>()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn errfix_list() -> Result<String, String> {
    let text = errfix_run(&["scan", "--json"])?;
    let v: Value = serde_json::from_str(text.trim()).map_err(|e| format!("errfix scan returned invalid JSON: {e}"))?;
    let errors = v["errors"].as_array().cloned().unwrap_or_default();
    if errors.is_empty() {
        return Ok("Report errors — no open errors".to_string());
    }
    let mut lines =
        vec![format!("Report errors — {} open (fix: /errors fix <id> · jobs: /errors status)", errors.len())];
    for e in errors.iter().take(60) {
        let sev = e["severity"].as_str().unwrap_or("error");
        lines.push(format!(
            "  {:5} ×{:<3} {}  [{}] {}",
            if sev == "error" { "ERROR" } else { "WARN" },
            e["occurrences"].as_u64().unwrap_or(0),
            e["id"].as_str().unwrap_or(""),
            e["source"].as_str().unwrap_or(""),
            e["title"].as_str().unwrap_or("")
        ));
    }
    Ok(lines.join(
        "
",
    ))
}

fn errfix_jobs() -> Result<String, String> {
    let text = errfix_run(&["fix", "--status", "--json"])?;
    let v: Value = serde_json::from_str(text.trim()).map_err(|e| format!("errfix jobs returned invalid JSON: {e}"))?;
    let jobs = v["jobs"].as_array().cloned().unwrap_or_default();
    if jobs.is_empty() {
        return Ok("errfix jobs — none".to_string());
    }
    let mut lines = vec![format!("errfix jobs — {}", jobs.len())];
    for j in &jobs {
        lines.push(format!(
            "  {:<9} {}  {}  {}",
            j["status"].as_str().unwrap_or(""),
            j["id"].as_str().unwrap_or(""),
            j["kind"].as_str().unwrap_or(""),
            j["title"].as_str().unwrap_or("")
        ));
        if let Some(r) = j["reason"].as_str().filter(|r| !r.is_empty()) {
            lines.push(format!("            {r}"));
        }
    }
    Ok(lines.join(
        "
",
    ))
}

fn errfix_fix(id: &str) -> Result<String, String> {
    let safe = !id.is_empty()
        && id.len() <= 80
        && id.chars().next().map(|c| c.is_ascii_alphanumeric()).unwrap_or(false)
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.');
    if !safe {
        return Err(format!("invalid error id: {id}"));
    }
    let text = errfix_run(&["fix", id, "--yes", "--json"])?;
    let v: Value = serde_json::from_str(text.trim()).map_err(|e| format!("errfix fix returned invalid JSON: {e}"))?;
    let jobs = v["jobs"].as_array().cloned().unwrap_or_default();
    if jobs.is_empty() {
        let notes: Vec<String> = v["notes"]
            .as_array()
            .map(|a| a.iter().filter_map(|n| n.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        return Ok(format!(
            "errfix fix {} — {}",
            id,
            if notes.is_empty() { "no job".to_string() } else { notes.join("; ") }
        ));
    }
    let mut lines = Vec::new();
    for j in &jobs {
        lines.push(format!(
            "{} {}  {}",
            j["status"].as_str().unwrap_or(""),
            j["id"].as_str().unwrap_or(""),
            j["reason"].as_str().unwrap_or("")
        ));
    }
    Ok(lines.join("\n"))
}

/// CLI-derived configuration for one session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppConfig {
    /// Hermes profile.
    pub profile: String,
    /// Model override passed to `hermes chat --model`.
    pub model: Option<String>,
    /// Model label shown before the first result.
    pub model_label: String,
    /// Working directory for the child process and `@file` paths.
    pub cwd: PathBuf,
    /// Path or name of the `hermes` binary.
    pub hermes: PathBuf,
    /// Session id (or `latest`) passed as `--resume` on the first message.
    pub resume: Option<String>,
    /// Start with the stack panel shown.
    pub stack_enabled: bool,
}

/// The result half of a tool card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolResultView {
    /// Tool output (may be long).
    pub output: String,
    /// Whether the tool call failed.
    pub is_error: bool,
    /// Duration reported by Hermes.
    pub duration_ms: Option<u64>,
}

/// One chat transcript block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    /// User message, as typed.
    User(String),
    /// Assistant text (Markdown), accumulated from `text` deltas.
    Assistant(String),
    /// Tool call card.
    Tool {
        /// Tool name.
        name: String,
        /// Call id used to pair `tool_use` with `tool_result`.
        id: Option<String>,
        /// Formatted arguments.
        args: String,
        /// Result, once the `tool_result` arrived.
        result: Option<ToolResultView>,
    },
    /// Error card.
    Error(String),
    /// Informational line (commands, session id, notices).
    Info(String),
}

/// Multiline input editor with a byte cursor that always sits on a char boundary.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Input {
    /// Full text, lines separated by `\n`.
    pub text: String,
    /// Cursor byte offset into `text`.
    pub cursor: usize,
}

fn prev_boundary(s: &str, i: usize) -> usize {
    s[..i].char_indices().next_back().map(|(j, _)| j).unwrap_or(0)
}

fn next_boundary(s: &str, i: usize) -> usize {
    s[i..].chars().next().map(|c| i + c.len_utf8()).unwrap_or(i)
}

fn line_start(s: &str, i: usize) -> usize {
    s[..i].rfind('\n').map(|j| j + 1).unwrap_or(0)
}

fn line_end(s: &str, i: usize) -> usize {
    s[i..].find('\n').map(|j| i + j).unwrap_or(s.len())
}

impl Input {
    /// Empty input.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the text and move the cursor to the end.
    pub fn set_text(&mut self, text: String) {
        self.text = text;
        self.cursor = self.text.len();
    }

    /// True when there is no text.
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Insert one character at the cursor.
    pub fn insert_char(&mut self, ch: char) {
        self.text.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
    }

    /// Insert a string at the cursor (newlines kept, `\r\n` normalized).
    pub fn insert_str(&mut self, s: &str) {
        let norm = s.replace("\r\n", "\n").replace('\r', "\n");
        self.text.insert_str(self.cursor, &norm);
        self.cursor += norm.len();
    }

    /// Delete the character before the cursor.
    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = prev_boundary(&self.text, self.cursor);
        self.text.replace_range(prev..self.cursor, "");
        self.cursor = prev;
    }

    /// Delete the character after the cursor.
    pub fn delete(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        let next = next_boundary(&self.text, self.cursor);
        self.text.replace_range(self.cursor..next, "");
    }

    /// Move one character left.
    pub fn left(&mut self) {
        if self.cursor > 0 {
            self.cursor = prev_boundary(&self.text, self.cursor);
        }
    }

    /// Move one character right.
    pub fn right(&mut self) {
        if self.cursor < self.text.len() {
            self.cursor = next_boundary(&self.text, self.cursor);
        }
    }

    /// Move to the start of the current line.
    pub fn home(&mut self) {
        self.cursor = line_start(&self.text, self.cursor);
    }

    /// Move to the end of the current line.
    pub fn end(&mut self) {
        self.cursor = line_end(&self.text, self.cursor);
    }

    /// Move up one line, keeping the display column. Returns false on the first line.
    pub fn move_up(&mut self) -> bool {
        let ls = line_start(&self.text, self.cursor);
        if ls == 0 {
            return false;
        }
        let col = self.text[ls..self.cursor].chars().count();
        let prev_end = ls - 1;
        let prev_start = line_start(&self.text, prev_end);
        let mut idx = prev_start;
        let mut seen = 0usize;
        while idx < prev_end && seen < col {
            idx = next_boundary(&self.text, idx);
            seen += 1;
        }
        self.cursor = idx;
        true
    }

    /// Move down one line, keeping the display column. Returns false on the last line.
    pub fn move_down(&mut self) -> bool {
        let le = line_end(&self.text, self.cursor);
        if le >= self.text.len() {
            return false;
        }
        let ls = line_start(&self.text, self.cursor);
        let col = self.text[ls..self.cursor].chars().count();
        let next_start = le + 1;
        let next_end = line_end(&self.text, next_start);
        let mut idx = next_start;
        let mut seen = 0usize;
        while idx < next_end && seen < col {
            idx = next_boundary(&self.text, idx);
            seen += 1;
        }
        self.cursor = idx;
        true
    }

    /// Zero-based line index of the cursor.
    pub fn cursor_line(&self) -> usize {
        self.text[..self.cursor].matches('\n').count()
    }

    /// Display width of the text before the cursor on its line.
    pub fn cursor_col(&self) -> usize {
        let ls = line_start(&self.text, self.cursor);
        UnicodeWidthStr::width(&self.text[ls..self.cursor])
    }

    /// Lines of the input.
    pub fn lines(&self) -> Vec<&str> {
        self.text.split('\n').collect()
    }
}

/// Format tool arguments (an optional JSON object) as `key=value` pairs.
pub fn format_tool_args(input: Option<&Value>) -> String {
    let Some(v) = input else { return String::new() };
    if let Some(obj) = v.as_object() {
        let mut parts = Vec::with_capacity(obj.len());
        for (k, val) in obj {
            let rendered = match val {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            parts.push(format!("{k}={rendered}"));
        }
        parts.join(", ")
    } else if v.is_null() {
        String::new()
    } else {
        v.to_string()
    }
}

/// Truncate to `max` characters, appending `…` when cut.
pub fn truncate_chars(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// List profile directory names under `~/.hermes/profiles` (hidden dirs skipped).
pub fn list_profiles(home: &std::path::Path) -> Vec<String> {
    let dir = home.join(".hermes").join("profiles");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| !n.starts_with('.'))
        .collect();
    names.sort();
    names
}

/// Shorten a path for the header by replacing the home prefix with `~`.
pub fn short_path(path: &std::path::Path, home: &std::path::Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// Comma-grouped integer.
pub fn fmt_int(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    let len = s.len();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Format a cost in USD.
pub fn fmt_cost(cost: f64) -> String {
    format!("${cost:.4}")
}

struct TabCycle {
    typed: String,
    candidates: Vec<String>,
    index: usize,
    token_start: usize,
}

/// Full application state.
pub struct App {
    /// Static configuration from the CLI.
    pub config: AppConfig,
    /// Active theme.
    pub theme: Theme,
    /// Home directory used for profiles and the stack panel.
    pub home: PathBuf,
    /// Transcript blocks.
    pub blocks: Vec<Block>,
    /// Input editor.
    pub input: Input,
    /// Submitted user messages, oldest first.
    pub history: Vec<String>,
    /// Current history index while browsing.
    pub hist_idx: Option<usize>,
    draft: String,
    /// Active Hermes profile.
    pub profile: String,
    /// Session id captured from the last `result`, reused as `--resume`.
    pub session_id: Option<String>,
    /// Explicit `/resume` target for the next message.
    pub resume_target: Option<String>,
    /// Model override passed to `hermes chat --model`.
    pub model_override: Option<String>,
    /// Model label shown in the header and status bar.
    pub model_label: String,
    initial_model_label: String,
    /// A turn is running.
    pub running: bool,
    /// The last turn reported a `result` event.
    pub turn_got_result: bool,
    turn_text_len: usize,
    turn_stderr: Vec<String>,
    stopped_note: bool,
    busy_notice_shown: bool,
    announced_session: bool,
    /// Start instant of the running (or last) turn.
    pub started: Option<Instant>,
    /// Elapsed time of the running (or last) turn.
    pub elapsed: Duration,
    /// Token counts from the last `result` (covers the session on resumed runs).
    pub tokens: Tokens,
    /// Sum of any cost fields reported by result events.
    pub cost_usd: Option<f64>,
    /// Turns started in this transcript.
    pub turns: u32,
    /// Set by `/quit`, Ctrl-C on empty input, or the main loop.
    pub should_quit: bool,
    /// First visible chat line.
    pub scroll: usize,
    /// Follow the tail of the transcript.
    pub follow: bool,
    /// Chat viewport height, updated by the renderer.
    pub viewport: usize,
    /// Total rendered chat lines, updated by the renderer.
    pub total_lines: usize,
    /// Stack panel state.
    pub stack: StackState,
    engine: Engine,
    turn: Option<Turn>,
    tab: Option<TabCycle>,
}

impl App {
    /// Create the app. Starts a stack measurement when the panel is enabled.
    pub fn new(config: AppConfig, theme: Theme, home: PathBuf) -> Self {
        let engine =
            Engine::new(config.hermes.clone(), config.profile.clone(), config.model.clone(), config.cwd.clone());
        let mut stack = StackState::new(config.stack_enabled, home.clone());
        if config.stack_enabled {
            stack.refresh();
        }
        let profile = config.profile.clone();
        let model_override = config.model.clone();
        let model_label = config.model_label.clone();
        let initial_model_label = model_label.clone();
        let resume_target = config.resume.clone();
        let mut app = Self {
            profile,
            session_id: None,
            resume_target,
            model_override,
            model_label,
            initial_model_label,
            config,
            theme,
            home,
            blocks: Vec::new(),
            input: Input::new(),
            history: Vec::new(),
            hist_idx: None,
            draft: String::new(),
            running: false,
            turn_got_result: false,
            turn_text_len: 0,
            turn_stderr: Vec::new(),
            stopped_note: false,
            busy_notice_shown: false,
            announced_session: false,
            started: None,
            elapsed: Duration::default(),
            tokens: Tokens::default(),
            cost_usd: None,
            turns: 0,
            should_quit: false,
            scroll: 0,
            follow: true,
            viewport: 20,
            total_lines: 0,
            stack,
            engine,
            turn: None,
            tab: None,
        };
        app.blocks.push(Block::Info(format!(
            "hermes-tui {} · profile {} · /help for commands · @path attaches a file",
            crate::VERSION,
            app.profile
        )));
        app
    }

    /// Current working directory.
    pub fn cwd(&self) -> &std::path::Path {
        &self.config.cwd
    }

    /// Header connection label and state keyword: `ready`, `running`, `error`.
    pub fn connection(&self) -> &'static str {
        if self.running {
            "streaming"
        } else if self.blocks.last().is_some_and(|b| matches!(b, Block::Error(_))) {
            "error"
        } else {
            "ready"
        }
    }

    /// Short session id for the status bar.
    pub fn short_session(&self) -> String {
        match &self.session_id {
            Some(id) if id.chars().count() > 18 => {
                let head: String = id.chars().take(14).collect();
                format!("{head}…")
            }
            Some(id) => id.clone(),
            None => "new session".to_string(),
        }
    }

    /// Insert pasted text at the cursor.
    pub fn paste(&mut self, text: &str) {
        self.input.insert_str(text);
        self.tab = None;
    }

    /// Submit the input: run a command when it starts with `/`, else start a turn.
    pub fn submit(&mut self) {
        if self.running {
            if !self.input.text.trim().is_empty() && !self.busy_notice_shown {
                self.busy_notice_shown = true;
                self.blocks.push(Block::Info("a turn is still running — Ctrl-C stops it".to_string()));
            }
            return;
        }
        let text = self.input.text.trim().to_string();
        if text.is_empty() {
            return;
        }
        self.input = Input::new();
        self.hist_idx = None;
        self.draft.clear();
        self.tab = None;
        if text.starts_with('/') {
            self.command(&text);
            return;
        }
        self.history.push(text.clone());
        self.blocks.push(Block::User(text.clone()));
        let prompt = mentions::expand_mentions(&self.config.cwd, &text, MentionLimits::default());
        self.start_turn(&prompt);
    }

    fn start_turn(&mut self, prompt: &str) {
        let resume = self.session_id.clone().or_else(|| self.resume_target.clone());
        match self.engine.start_turn(prompt, resume.as_deref()) {
            Ok(turn) => {
                self.turn = Some(turn);
                self.running = true;
                self.turn_got_result = false;
                self.turn_text_len = 0;
                self.turn_stderr.clear();
                self.stopped_note = false;
                self.busy_notice_shown = false;
                self.started = Some(Instant::now());
                self.elapsed = Duration::default();
                self.follow = true;
                self.turns += 1;
            }
            Err(e) => {
                self.blocks.push(Block::Error(format!("could not start hermes: {e}")));
                self.running = false;
            }
        }
    }

    fn command(&mut self, text: &str) {
        let mut parts = text.splitn(2, char::is_whitespace);
        let cmd = parts.next().unwrap_or("");
        let arg = parts.next().map(str::trim).unwrap_or("");
        match cmd {
            "/help" => self.blocks.push(Block::Info(COMMAND_HELP.to_string())),
            "/quit" | "/exit" => self.should_quit = true,
            "/clear" => {
                self.blocks.clear();
                self.session_id = None;
                self.resume_target = None;
                self.announced_session = false;
                self.tokens = Tokens::default();
                self.cost_usd = None;
                self.elapsed = Duration::default();
                self.turns = 0;
                self.scroll = 0;
                self.follow = true;
                self.blocks.push(Block::Info("cleared · the next message starts a new session".to_string()));
            }
            "/profile" => {
                if arg.is_empty() {
                    let list = list_profiles(&self.home);
                    let text = if list.is_empty() {
                        "no profiles found under ~/.hermes/profiles".to_string()
                    } else {
                        format!("profiles ({}): {}\ncurrent: {}", list.len(), list.join(", "), self.profile)
                    };
                    self.blocks.push(Block::Info(text));
                } else {
                    self.switch_profile(arg);
                }
            }
            "/model" => {
                if arg.is_empty() {
                    self.blocks.push(Block::Info(format!(
                        "model: {} · override: {}",
                        self.model_label,
                        self.model_override.as_deref().unwrap_or("none (profile default)")
                    )));
                } else if arg == "-" {
                    self.model_override = None;
                    self.model_label = self.initial_model_label.clone();
                    self.engine.set_model(None);
                    self.blocks.push(Block::Info(format!("model override cleared · {}", self.model_label)));
                } else {
                    self.model_override = Some(arg.to_string());
                    self.model_label = arg.to_string();
                    self.engine.set_model(Some(arg.to_string()));
                    self.blocks.push(Block::Info(format!("model → {arg} (passed as --model)")));
                }
            }
            "/resume" => {
                if arg.is_empty() {
                    self.blocks.push(Block::Info(
                        "usage: /resume <session-id|latest> · applies to the next message".to_string(),
                    ));
                } else {
                    self.session_id = None;
                    self.resume_target = Some(arg.to_string());
                    self.announced_session = false;
                    self.blocks.push(Block::Info(format!("next message resumes session {arg}")));
                }
            }
            "/stack" => self.stack.toggle(),
            "/errors" => {
                let parts: Vec<&str> = arg.split_whitespace().collect();
                let result = match parts.as_slice() {
                    [] => errfix_list(),
                    ["status"] | ["jobs"] => errfix_jobs(),
                    ["fix", id] => errfix_fix(id),
                    ["report", id] => {
                        errfix_run(&["report", id, "--json"]).map(|t| match serde_json::from_str::<Value>(t.trim()) {
                            Ok(v) => format!(
                                "{} · {} · {} ×{} · {}\n{}\nsignature: {}",
                                v["id"].as_str().unwrap_or(id),
                                v["severity"].as_str().unwrap_or(""),
                                v["source"].as_str().unwrap_or(""),
                                v["occurrences"].as_u64().unwrap_or(0),
                                v["title"].as_str().unwrap_or(""),
                                v["detail"].as_str().unwrap_or(""),
                                v["signature"].as_str().unwrap_or("")
                            ),
                            Err(_) => t,
                        })
                    }
                    _ => Err("usage: /errors [fix <id>|report <id>|status]".to_string()),
                };
                match result {
                    Ok(text) => self.blocks.push(Block::Info(text)),
                    Err(e) => self.blocks.push(Block::Error(e)),
                }
            }
            _ => self.blocks.push(Block::Error(format!("unknown command {cmd} · /help lists commands"))),
        }
    }

    fn switch_profile(&mut self, name: &str) {
        if name != "default" {
            let list = list_profiles(&self.home);
            if !list.iter().any(|p| p == name) {
                self.blocks.push(Block::Error(format!(
                    "profile not found: {name} · available: {}",
                    if list.is_empty() { "none".to_string() } else { list.join(", ") }
                )));
                return;
            }
        }
        self.profile = name.to_string();
        self.config.profile = name.to_string();
        self.engine.set_profile(name.to_string());
        self.session_id = None;
        self.resume_target = None;
        self.announced_session = false;
        self.blocks.push(Block::Info(format!("profile → {name} · new session")));
    }

    /// Stop the running turn (Ctrl-C / Esc). Marks it as user-stopped.
    pub fn stop_turn(&mut self) {
        if let Some(turn) = &self.turn {
            turn.stop();
            self.stopped_note = true;
        }
    }

    /// Ctrl-C: stop a running turn; quit on empty input; clear the input otherwise.
    fn interrupt(&mut self) {
        if self.running {
            self.stop_turn();
        } else if self.input.text.is_empty() {
            self.should_quit = true;
        } else {
            self.input = Input::new();
            self.hist_idx = None;
            self.draft.clear();
            self.tab = None;
        }
    }

    /// Scroll up `n` lines and stop following the tail.
    pub fn scroll_up(&mut self, n: usize) {
        self.follow = false;
        self.scroll = self.scroll.saturating_sub(n);
    }

    /// Scroll down `n` lines; re-enable tail following at the bottom.
    pub fn scroll_down(&mut self, n: usize) {
        let max_scroll = self.total_lines.saturating_sub(self.viewport);
        self.scroll = (self.scroll + n).min(max_scroll);
        if self.scroll >= max_scroll {
            self.follow = true;
        }
    }

    /// Handle one key press.
    pub fn handle_key(&mut self, code: KeyCode, mods: KeyModifiers) {
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        let shift = mods.contains(KeyModifiers::SHIFT);
        let alt = mods.contains(KeyModifiers::ALT);
        match code {
            KeyCode::Char('c') if ctrl => self.interrupt(),
            KeyCode::Char('j') if ctrl => {
                self.input.insert_char('\n');
                self.tab = None;
            }
            KeyCode::Char('a') if ctrl => self.input.home(),
            KeyCode::Char('e') if ctrl => self.input.end(),
            KeyCode::Enter if shift || alt => {
                self.input.insert_char('\n');
                self.tab = None;
            }
            KeyCode::Enter => self.submit(),
            KeyCode::Backspace => {
                self.input.backspace();
                self.tab = None;
            }
            KeyCode::Delete => {
                self.input.delete();
                self.tab = None;
            }
            KeyCode::Left => self.input.left(),
            KeyCode::Right => self.input.right(),
            KeyCode::Home => self.input.home(),
            KeyCode::End => self.input.end(),
            KeyCode::Up => self.key_up(),
            KeyCode::Down => self.key_down(),
            KeyCode::Tab => self.complete(),
            KeyCode::PageUp => {
                let n = (self.viewport / 2).max(1);
                self.scroll_up(n);
            }
            KeyCode::PageDown => {
                let n = (self.viewport / 2).max(1);
                self.scroll_down(n);
            }
            KeyCode::Esc => {
                if self.running {
                    self.stop_turn();
                }
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                self.input.insert_char(c);
                self.tab = None;
            }
            _ => {}
        }
    }

    fn key_up(&mut self) {
        if self.input.move_up() {
            return;
        }
        if self.history.is_empty() {
            return;
        }
        match self.hist_idx {
            None => {
                self.draft = self.input.text.clone();
                let idx = self.history.len() - 1;
                self.hist_idx = Some(idx);
                self.input.set_text(self.history[idx].clone());
            }
            Some(0) => {}
            Some(i) => {
                self.hist_idx = Some(i - 1);
                self.input.set_text(self.history[i - 1].clone());
            }
        }
    }

    fn key_down(&mut self) {
        if self.input.move_down() {
            return;
        }
        let Some(i) = self.hist_idx else { return };
        if i + 1 < self.history.len() {
            self.hist_idx = Some(i + 1);
            self.input.set_text(self.history[i + 1].clone());
        } else {
            self.hist_idx = None;
            let draft = std::mem::take(&mut self.draft);
            self.input.set_text(draft);
        }
    }

    /// Tab: complete the `@path` token under the cursor, cycling on repeat.
    fn complete(&mut self) {
        let cursor = self.input.cursor;
        let before = &self.input.text[..cursor];
        let token_start = before.rfind(char::is_whitespace).map(|i| i + 1).unwrap_or(0);
        let token = &before[token_start..];
        let Some(at_rel) = token.rfind('@') else {
            return;
        };
        let at = token_start + at_rel;
        let typed_now = token[at_rel + 1..].to_string();

        let (candidates, index, typed_orig) = match &self.tab {
            Some(cycle) if cycle.token_start == at && cursor == at + 1 + cycle.candidates[cycle.index].len() => {
                let next = (cycle.index + 1) % cycle.candidates.len();
                (cycle.candidates.clone(), next, cycle.typed.clone())
            }
            _ => {
                let fresh = mentions::complete_paths(&self.config.cwd, &typed_now);
                if fresh.is_empty() {
                    return;
                }
                (fresh, 0, typed_now)
            }
        };
        let Some(candidate) = candidates.get(index).cloned() else {
            return;
        };
        self.input.text.replace_range(at + 1..cursor, &candidate);
        self.input.cursor = at + 1 + candidate.len();
        self.tab = Some(TabCycle { typed: typed_orig, candidates, index, token_start: at });
    }

    /// Drain engine and stack channels and refresh timers. Call once per frame.
    pub fn poll(&mut self) {
        let mut messages = Vec::new();
        if let Some(turn) = &self.turn {
            while let Ok(msg) = turn.rx.try_recv() {
                messages.push(msg);
            }
        }
        let mut turn_finished = false;
        for msg in messages {
            match msg {
                TurnMessage::Stderr(line) => {
                    if let Some(id) = session_id_from_stderr(&line)
                        && self.session_id.is_none()
                    {
                        self.session_id = Some(id);
                    }
                    if !line.trim().is_empty() {
                        self.turn_stderr.push(line);
                        if self.turn_stderr.len() > 8 {
                            self.turn_stderr.remove(0);
                        }
                    }
                }
                TurnMessage::Event(ev) => self.apply_event(ev),
                TurnMessage::Exited { code, stopped } => {
                    self.on_exit(code, stopped);
                    turn_finished = true;
                }
            }
        }
        if turn_finished {
            self.turn = None;
        }
        if self.running
            && let Some(started) = self.started
        {
            self.elapsed = started.elapsed();
        }
        self.stack.poll();
    }

    fn on_exit(&mut self, code: Option<i32>, stopped: bool) {
        if stopped || self.stopped_note {
            self.running = false;
            self.stopped_note = false;
            self.blocks.push(Block::Info("■ stopped".to_string()));
        } else if !self.turn_got_result {
            self.running = false;
            let code_text = code.map(|c| c.to_string()).unwrap_or_else(|| "signal".to_string());
            let mut msg = format!("hermes exited ({code_text}) without a result{}", crate::engine::exit_hint(code));
            if !self.turn_stderr.is_empty() {
                let tail: Vec<&str> = self.turn_stderr.iter().rev().take(3).rev().map(|s| s.trim()).collect();
                msg.push('\n');
                msg.push_str(&tail.join("\n"));
            }
            self.blocks.push(Block::Error(msg));
        } else {
            // Result already recorded the elapsed time; just settle the state.
            self.running = false;
        }
    }

    /// Apply one parsed stream event to the transcript.
    pub fn apply_event(&mut self, ev: Event) {
        match ev {
            Event::Init { model, session_id } => {
                if let Some(m) = model
                    && !m.is_empty()
                    && self.model_override.is_none()
                    && self.model_label == self.initial_model_label
                {
                    self.model_label = m;
                }
                if let Some(s) = session_id {
                    self.session_id = Some(s);
                }
            }
            Event::Text(t) => {
                if t.is_empty() {
                    return;
                }
                self.turn_text_len += t.len();
                match self.blocks.last_mut() {
                    Some(Block::Assistant(text)) => text.push_str(&t),
                    _ => self.blocks.push(Block::Assistant(t)),
                }
            }
            Event::ToolUse { name, id, input } => {
                let args = format_tool_args(input.as_ref());
                self.blocks.push(Block::Tool { name, id, args, result: None });
            }
            Event::ToolResult { name, id, output, duration_ms, is_error } => {
                let view = ToolResultView { output, is_error, duration_ms };
                let mut placed = false;
                for block in self.blocks.iter_mut().rev() {
                    if let Block::Tool { name: n, id: bid, result, .. } = block {
                        if result.is_some() {
                            continue;
                        }
                        let id_match = id.is_some() && bid == &id;
                        if id_match || n == &name {
                            *result = Some(view.clone());
                            placed = true;
                            break;
                        }
                    }
                }
                if !placed {
                    self.blocks.push(Block::Tool { name, id, args: String::new(), result: Some(view) });
                }
            }
            Event::Result { session_id, exit_code, text, tokens, duration_ms, error, cost_usd } => {
                self.turn_got_result = true;
                if let Some(s) = session_id {
                    self.session_id = Some(s);
                }
                if let Some(t) = tokens {
                    self.tokens = t;
                }
                if let Some(c) = cost_usd {
                    *self.cost_usd.get_or_insert(0.0) += c;
                }
                if let Some(ms) = duration_ms {
                    self.elapsed = Duration::from_millis(ms);
                } else if let Some(started) = self.started {
                    self.elapsed = started.elapsed();
                }
                let err = error.filter(|e| !e.is_empty());
                if let Some(final_text) = text
                    && !final_text.is_empty()
                    && self.turn_text_len == 0
                {
                    self.blocks.push(Block::Assistant(final_text));
                }
                if !self.announced_session
                    && let Some(id) = &self.session_id
                    && !id.is_empty()
                {
                    self.announced_session = true;
                    self.blocks.push(Block::Info(format!("session {id}")));
                }
                if let Some(e) = &err {
                    self.blocks.push(Block::Error(e.clone()));
                } else if exit_code.unwrap_or(0) != 0 {
                    self.blocks.push(Block::Error(format!("hermes result exit code {}", exit_code.unwrap_or(0))));
                }
                self.running = false;
            }
            Event::Other => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Theme;
    use std::fs;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hermes-tui-app-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".hermes").join("profiles").join("alpha")).unwrap();
        fs::create_dir_all(dir.join(".hermes").join("profiles").join("beta")).unwrap();
        fs::create_dir_all(dir.join(".hermes").join("profiles").join(".deleted")).unwrap();
        dir
    }

    fn app_with(home: &std::path::Path) -> App {
        let cfg = AppConfig {
            profile: "default".to_string(),
            model: None,
            model_label: "profile-default-model".to_string(),
            cwd: home.to_path_buf(),
            hermes: PathBuf::from("/nonexistent/hermes-does-not-exist"),
            resume: None,
            stack_enabled: false,
        };
        App::new(cfg, Theme::midnight(), home.to_path_buf())
    }

    fn type_text(app: &mut App, s: &str) {
        for ch in s.chars() {
            if ch == '\n' {
                app.handle_key(KeyCode::Enter, KeyModifiers::CONTROL | KeyModifiers::SHIFT);
            } else {
                app.handle_key(KeyCode::Char(ch), KeyModifiers::NONE);
            }
        }
    }

    #[test]
    fn typing_and_shift_enter_newline() {
        let home = scratch("typing-keys");
        let mut app = app_with(&home);
        type_text(&mut app, "a\nb");
        assert_eq!(app.input.text, "a\nb");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn input_editing_basics() {
        let mut input = Input::new();
        input.insert_str("hello");
        input.left();
        input.insert_char('X');
        assert_eq!(input.text, "hellXo");
        input.backspace();
        assert_eq!(input.text, "hello");
        input.home();
        assert_eq!(input.cursor, 0);
        input.end();
        assert_eq!(input.cursor, 5);
        input.left();
        input.delete();
        assert_eq!(input.text, "hell");
        input.insert_char('o');
        assert_eq!(input.text, "hello");
    }

    #[test]
    fn input_multiline_up_down_and_home_end() {
        let mut input = Input::new();
        input.insert_str("one\ntwo\nthree");
        input.cursor = input.text.find("two").unwrap() + 2; // "tw|o"
        assert!(input.move_up());
        assert_eq!(input.cursor_col(), 2);
        assert_eq!(input.cursor_line(), 0);
        assert!(input.move_down());
        assert_eq!(input.cursor_line(), 1);
        assert_eq!(input.cursor_col(), 2);
        input.end();
        assert_eq!(&input.text[input.cursor..input.cursor + 1], "\n");
        input.home();
        assert_eq!(input.cursor_line(), 1);
        assert_eq!(input.cursor_col(), 0);
        // First line: move_up returns false.
        input.cursor = 1;
        assert!(!input.move_up());
        // Last line: move_down returns false.
        input.cursor = input.text.len();
        assert!(!input.move_down());
    }

    #[test]
    fn input_handles_unicode_boundaries() {
        let mut input = Input::new();
        input.insert_str("héllo");
        input.left();
        input.backspace();
        assert_eq!(input.text, "hélo");
        input.left();
        input.left();
        input.delete();
        assert_eq!(input.text, "hlo");
    }

    #[test]
    fn newline_keys_and_submit() {
        let home = scratch("typing");
        let mut app = app_with(&home);
        app.handle_key(KeyCode::Char('a'), KeyModifiers::NONE);
        app.handle_key(KeyCode::Char('b'), KeyModifiers::NONE);
        app.handle_key(KeyCode::Enter, KeyModifiers::SHIFT);
        app.handle_key(KeyCode::Char('c'), KeyModifiers::NONE);
        app.handle_key(KeyCode::Char('j'), KeyModifiers::CONTROL);
        app.handle_key(KeyCode::Char('d'), KeyModifiers::NONE);
        assert_eq!(app.input.text, "ab\nc\nd");
        // Ctrl-J is a newline, not a submit.
        assert!(app.blocks.iter().all(|b| !matches!(b, Block::User(_))));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn ctrl_c_quits_on_empty_and_clears_text() {
        let home = scratch("ctrlc");
        let cfg = AppConfig {
            profile: "default".to_string(),
            model: None,
            model_label: "m".to_string(),
            cwd: home.to_path_buf(),
            hermes: PathBuf::from("hermes"),
            resume: None,
            stack_enabled: false,
        };
        let mut app = App::new(cfg, Theme::default(), home.clone());
        app.handle_key(KeyCode::Char('x'), KeyModifiers::NONE);
        app.handle_key(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(!app.should_quit);
        assert!(app.input.is_empty());
        app.handle_key(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(app.should_quit);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn help_and_unknown_commands() {
        let home = scratch("commands");
        let mut app = app_with(&home);
        app.input.set_text("/help".to_string());
        app.submit();
        assert!(app.blocks.iter().any(|b| matches!(b, Block::Info(t) if t.contains("/resume"))));
        app.input.set_text("/nope".to_string());
        app.submit();
        assert!(matches!(app.blocks.last(), Some(Block::Error(e)) if e.contains("unknown command")));
        app.input.set_text("/quit".to_string());
        app.submit();
        assert!(app.should_quit);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn profile_listing_and_switching() {
        let home = scratch("profiles");
        let mut app = app_with(&home);
        app.input.set_text("/profile".to_string());
        app.submit();
        let listed = app.blocks.last().cloned().unwrap();
        match listed {
            Block::Info(t) => {
                assert!(t.contains("alpha"), "{t}");
                assert!(t.contains("beta"), "{t}");
                assert!(!t.contains(".deleted"), "{t}");
                assert!(t.contains("current: default"));
            }
            other => panic!("unexpected {other:?}"),
        }
        app.input.set_text("/profile missing".to_string());
        app.submit();
        assert!(matches!(app.blocks.last(), Some(Block::Error(e)) if e.contains("profile not found")));
        assert_eq!(app.profile, "default");
        app.input.set_text("/profile beta".to_string());
        app.submit();
        assert_eq!(app.profile, "beta");
        assert_eq!(app.engine.profile(), "beta");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn model_and_resume_commands() {
        let home = scratch("model");
        let mut app = app_with(&home);
        app.input.set_text("/model acme/one".to_string());
        app.submit();
        assert_eq!(app.model_override.as_deref(), Some("acme/one"));
        assert_eq!(app.model_label, "acme/one");
        assert!(app.engine.args(None).contains(&"acme/one".to_string()));
        app.input.set_text("/model".to_string());
        app.submit();
        assert!(matches!(app.blocks.last(), Some(Block::Info(t)) if t.contains("acme/one")));
        app.input.set_text("/model -".to_string());
        app.submit();
        assert!(app.model_override.is_none());
        assert_eq!(app.model_label, "profile-default-model");
        app.input.set_text("/resume latest".to_string());
        app.submit();
        assert_eq!(app.resume_target.as_deref(), Some("latest"));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn clear_resets_transcript_and_session() {
        let home = scratch("clear");
        let mut app = app_with(&home);
        app.blocks.push(Block::User("hi".to_string()));
        app.blocks.push(Block::Assistant("hello".to_string()));
        app.session_id = Some("local-1".to_string());
        app.tokens = Tokens { input: 5, output: 2, total: 7, cache_read: 0, cache_write: 0 };
        app.input.set_text("/clear".to_string());
        app.submit();
        assert_eq!(app.blocks.len(), 1);
        assert!(app.session_id.is_none());
        assert_eq!(app.tokens.total, 0);
        assert_eq!(app.turns, 0);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn history_up_down_recalls_and_restores_draft() {
        let home = scratch("history");
        let mut app = app_with(&home);
        app.history = vec!["first".to_string(), "second".to_string()];
        app.input.set_text("draft".to_string());
        app.handle_key(KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(app.input.text, "second");
        app.handle_key(KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(app.input.text, "first");
        app.handle_key(KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(app.input.text, "first");
        app.handle_key(KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.input.text, "second");
        app.handle_key(KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.input.text, "draft");
        assert!(app.hist_idx.is_none());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn tab_completes_at_mentions_and_cycles() {
        let home = scratch("tab");
        fs::write(home.join("README.md"), "readme\n").unwrap();
        fs::write(home.join("ROADMAP.md"), "roadmap\n").unwrap();
        let mut app = app_with(&home);
        app.input.set_text("look at @R".to_string());
        app.handle_key(KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.input.text, "look at @README.md");
        app.handle_key(KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.input.text, "look at @ROADMAP.md");
        app.handle_key(KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.input.text, "look at @README.md");
        // No @ token: Tab does nothing.
        app.input.set_text("plain".to_string());
        app.handle_key(KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.input.text, "plain");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn applies_a_stream_into_blocks_and_totals() {
        let home = scratch("stream");
        let mut app = app_with(&home);
        app.blocks.clear();
        app.apply_event(Event::Init { model: Some("stream-model".to_string()), session_id: None });
        app.apply_event(Event::Text("hello ".to_string()));
        app.apply_event(Event::Text("world".to_string()));
        app.apply_event(Event::ToolUse {
            name: "read_file".to_string(),
            id: Some("call-1".to_string()),
            input: Some(serde_json::json!({"path": "README.md"})),
        });
        app.apply_event(Event::ToolResult {
            name: "read_file".to_string(),
            id: Some("call-1".to_string()),
            output: "data".to_string(),
            duration_ms: Some(4),
            is_error: false,
        });
        app.apply_event(Event::Text(" done".to_string()));
        app.apply_event(Event::Result {
            session_id: Some("local-sess".to_string()),
            exit_code: Some(0),
            text: Some("hello world done".to_string()),
            tokens: Some(Tokens { input: 100, output: 20, total: 120, cache_read: 50, cache_write: 0 }),
            duration_ms: Some(900),
            error: None,
            cost_usd: Some(0.5),
        });
        assert_eq!(app.model_label, "stream-model");
        assert_eq!(app.session_id.as_deref(), Some("local-sess"));
        assert!(!app.running);
        assert_eq!(app.tokens.input, 100);
        assert_eq!(app.cost_usd, Some(0.5));
        assert_eq!(app.elapsed, Duration::from_millis(900));
        let assistants: Vec<&String> = app
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Assistant(t) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(assistants, vec!["hello world", " done"]);
        let tool = app
            .blocks
            .iter()
            .find_map(|b| match b {
                Block::Tool { name, args, result, .. } => Some((name, args, result)),
                _ => None,
            })
            .unwrap();
        assert_eq!(tool.0, "read_file");
        assert_eq!(tool.1, "path=README.md");
        assert_eq!(tool.2.as_ref().unwrap().duration_ms, Some(4));
        assert!(app.blocks.iter().any(|b| matches!(b, Block::Info(t) if t.contains("session local-sess"))));
    }

    #[test]
    fn result_text_used_when_no_deltas_arrived() {
        let home = scratch("resultonly");
        let mut app = app_with(&home);
        app.blocks.clear();
        app.apply_event(Event::Result {
            session_id: None,
            exit_code: Some(0),
            text: Some("final only".to_string()),
            tokens: None,
            duration_ms: None,
            error: None,
            cost_usd: None,
        });
        assert_eq!(app.blocks, vec![Block::Assistant("final only".to_string())]);
    }

    #[test]
    fn result_error_becomes_error_card() {
        let home = scratch("resulterr");
        let mut app = app_with(&home);
        app.blocks.clear();
        app.apply_event(Event::Result {
            session_id: Some("s".to_string()),
            exit_code: Some(1),
            text: Some(String::new()),
            tokens: None,
            duration_ms: None,
            error: Some("provider down".to_string()),
            cost_usd: None,
        });
        assert_eq!(app.blocks.last(), Some(&Block::Error("provider down".to_string())));
        assert!(!app.running);
    }

    #[test]
    fn format_args_and_truncate() {
        let v = serde_json::json!({"path": "a.rs", "limit": 10});
        assert_eq!(format_tool_args(Some(&v)), "limit=10, path=a.rs");
        assert_eq!(format_tool_args(None), "");
        assert_eq!(truncate_chars("abcdef", 4), "abc…");
        assert_eq!(truncate_chars("abc", 4), "abc");
        assert_eq!(fmt_int(1234567), "1,234,567");
        assert_eq!(fmt_cost(0.01234), "$0.0123");
    }

    #[test]
    fn short_path_replaces_home() {
        let home = std::path::Path::new("/home/someone");
        assert_eq!(short_path(std::path::Path::new("/home/someone"), home), "~");
        assert_eq!(short_path(std::path::Path::new("/home/someone/work/x"), home), "~/work/x");
        assert_eq!(short_path(std::path::Path::new("/opt/y"), home), "/opt/y");
    }

    #[test]
    fn failed_spawn_becomes_error_card() {
        let home = scratch("badspawn");
        let mut app = app_with(&home);
        app.blocks.clear();
        app.input.set_text("hello".to_string());
        app.submit();
        assert!(!app.running);
        match app.blocks.last() {
            Some(Block::Error(e)) => assert!(e.starts_with("could not start hermes:"), "{e}"),
            other => panic!("unexpected {other:?}"),
        }
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn scroll_clamps_and_follow_toggles() {
        let home = scratch("scroll");
        let mut app = app_with(&home);
        app.total_lines = 100;
        app.viewport = 20;
        app.follow = true;
        app.scroll_up(5);
        assert!(!app.follow);
        assert_eq!(app.scroll, 0);
        app.scroll_down(3);
        assert_eq!(app.scroll, 3);
        app.scroll_down(200);
        assert!(app.follow);
        assert_eq!(app.scroll, 80);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    #[cfg(unix)]
    fn errors_command_and_help_are_wired() {
        assert!(COMMAND_HELP.contains("/errors"));
        let home = scratch("errorscmd");
        let bin = home.join("fake-errfix.sh");
        fs::write(&bin, "#!/bin/sh\nprintf '{\"errors\":[{\"id\":\"e123\",\"severity\":\"error\",\"occurrences\":2,\"source\":\"gateway-log\",\"title\":\"boom\"}]}'\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&bin).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&bin, perms).unwrap();
        }
        unsafe { std::env::set_var("ERRFIX_BIN", &bin) };
        let mut app = app_with(&home);
        app.blocks.clear();
        app.input.set_text("/errors".to_string());
        app.submit();
        match app.blocks.last() {
            Some(Block::Info(t)) => {
                assert!(t.contains("Report errors — 1 open"), "{t}");
                assert!(t.contains("e123"));
                assert!(t.contains("boom"));
            }
            other => panic!("unexpected {other:?}"),
        }
        unsafe { std::env::set_var("ERRFIX_BIN", "/nonexistent/errfix-does-not-exist") };
        app.input.set_text("/errors".to_string());
        app.submit();
        match app.blocks.last() {
            Some(Block::Error(e)) => assert!(e.contains("not installed"), "{e}"),
            other => panic!("unexpected {other:?}"),
        }
        unsafe { std::env::remove_var("ERRFIX_BIN") };
        let _ = fs::remove_dir_all(&home);
    }
}
