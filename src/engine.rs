//! Engine: spawns `hermes chat` per message and streams events back.
//!
//! The child is always spawned from an argv array (never through a shell),
//! with the verified one-shot streaming flags:
//!
//! ```text
//! hermes -p <profile> chat --format stream-json --query-file - [--model <id>] [--resume <id|latest>]
//! ```
//!
//! The prompt is written to the child's stdin (`--query-file -`), so prompts
//! carrying `@file` content are never subject to argv length limits and nothing
//! is shell-interpreted. The session id from the terminal `result` event is
//! reused as `--resume <id>` on the next message.
//!
//! On Unix the child is started in its own process group (`process_group(0)`)
//! so stopping a turn kills the whole tree (Hermes tool subprocesses included)
//! rather than orphaning them.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::event::{self, Event};

/// Message sent from a turn's reader threads to the UI.
#[derive(Clone, Debug, PartialEq)]
pub enum TurnMessage {
    /// One parsed stream event.
    Event(Event),
    /// One stderr line from the child.
    Stderr(String),
    /// The child exited. `stopped` is true when the UI killed it.
    Exited {
        /// Exit code, or `None` when killed by a signal.
        code: Option<i32>,
        /// True when `Turn::stop()` requested the kill.
        stopped: bool,
    },
}

/// Engine configuration.
#[derive(Clone, Debug)]
pub struct EngineConfig {
    /// `hermes` binary (path or name resolved on `PATH`).
    pub binary: PathBuf,
    /// Hermes profile passed as `-p <profile>`.
    pub profile: String,
    /// Optional model override passed as `--model <id>` after `chat`.
    pub model: Option<String>,
    /// Working directory for the child and for relative `--resume` lookups.
    pub cwd: PathBuf,
}

/// One-shot Hermes engine.
#[derive(Clone, Debug)]
pub struct Engine {
    cfg: EngineConfig,
}

impl Engine {
    /// Create an engine.
    pub fn new(binary: PathBuf, profile: String, model: Option<String>, cwd: PathBuf) -> Self {
        Self { cfg: EngineConfig { binary, profile, model, cwd } }
    }

    /// Current profile.
    pub fn profile(&self) -> &str {
        &self.cfg.profile
    }

    /// Switch the profile used by the next turn.
    pub fn set_profile(&mut self, profile: String) {
        self.cfg.profile = profile;
    }

    /// Set or clear the model override.
    pub fn set_model(&mut self, model: Option<String>) {
        self.cfg.model = model;
    }

    /// Build the argv for one turn. Exposed for tests and diagnostics.
    pub fn args(&self, resume: Option<&str>) -> Vec<String> {
        let mut args = vec![
            "-p".to_string(),
            self.cfg.profile.clone(),
            "chat".to_string(),
            "--format".to_string(),
            "stream-json".to_string(),
            "--query-file".to_string(),
            "-".to_string(),
        ];
        if let Some(model) = &self.cfg.model {
            args.push("--model".to_string());
            args.push(model.clone());
        }
        if let Some(id) = resume {
            args.push("--resume".to_string());
            args.push(id.to_string());
        }
        args
    }

    /// Spawn one turn. The prompt is written to the child's stdin and the pipe
    /// is closed immediately so the one-shot `hermes` run cannot wait on it.
    pub fn start_turn(&self, prompt: &str, resume: Option<&str>) -> std::io::Result<Turn> {
        let argv = self.args(resume);
        let mut command = Command::new(&self.cfg.binary);
        command
            .args(&argv)
            .current_dir(&self.cfg.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn()?;
        let pid = child.id();

        if let Some(mut stdin) = child.stdin.take() {
            // A child that exits before reading stdin (bad flags, missing
            // auth) closes the pipe; the reader thread reports the exit.
            let _ = stdin.write_all(prompt.as_bytes());
        }

        let (tx, rx) = mpsc::channel();
        let stopped = Arc::new(AtomicBool::new(false));
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let child = Arc::new(Mutex::new(child));

        if let Some(err) = stderr {
            let tx_stderr = tx.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(err).lines().map_while(Result::ok) {
                    if tx_stderr.send(TurnMessage::Stderr(line)).is_err() {
                        break;
                    }
                }
            });
        }

        let child_reader = Arc::clone(&child);
        let stopped_reader = Arc::clone(&stopped);
        std::thread::spawn(move || {
            if let Some(out) = stdout {
                for line in BufReader::new(out).lines().map_while(Result::ok) {
                    if let Some(ev) = event::parse_event_line(&line)
                        && tx.send(TurnMessage::Event(ev)).is_err()
                    {
                        break;
                    }
                }
            }
            let code = {
                let mut guard = child_reader.lock().unwrap_or_else(|p| p.into_inner());
                guard.wait().ok().and_then(|s| s.code())
            };
            let _ = tx.send(TurnMessage::Exited { code, stopped: stopped_reader.load(Ordering::SeqCst) });
        });

        Ok(Turn { rx, child, stopped, pid, started: Instant::now() })
    }
}

/// Kill the child and, on Unix, its whole process group.
fn terminate(child: &mut Child, pid: u32) {
    #[cfg(unix)]
    {
        // SAFETY: `kill(2)` with a negative pid signals the process group whose
        // id equals `pid`; the child was started with `process_group(0)`, so
        // its pgid is its pid. This is the group we created and own.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Handle to a running turn. Dropping it kills the child if it is still alive.
pub struct Turn {
    /// Receiver for this turn's messages.
    pub rx: Receiver<TurnMessage>,
    /// Start instant.
    pub started: Instant,
    child: Arc<Mutex<Child>>,
    stopped: Arc<AtomicBool>,
    pid: u32,
}

impl Turn {
    /// Ask the child (and its process group) to stop. Safe to call more than once.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        let mut guard = self.child.lock().unwrap_or_else(|p| p.into_inner());
        if matches!(guard.try_wait(), Ok(None)) {
            terminate(&mut guard, self.pid);
        }
    }

    /// True when [`Turn::stop`] was called.
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut guard = self.child.lock().unwrap_or_else(|p| p.into_inner());
        if matches!(guard.try_wait(), Ok(None)) {
            terminate(&mut guard, self.pid);
        }
    }
}

/// Resolve a `hermes` binary: an explicit path is checked directly, a bare
/// name is searched on `PATH`.
pub fn resolve_binary(binary: &Path) -> Option<PathBuf> {
    if binary.components().count() > 1 || binary.is_absolute() {
        return binary.is_file().then(|| binary.to_path_buf());
    }
    let name = binary.to_str()?;
    let path = std::env::var_os("PATH")?;
    let mut names = vec![name.to_string()];
    #[cfg(windows)]
    if binary.extension().is_none() {
        // Probe PATHEXT extensions so a bare `cmd` resolves to `cmd.exe`.
        let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
        for ext in pathext.split(';').map(str::trim).filter(|ext| !ext.is_empty()) {
            let ext = ext.trim_start_matches('.');
            names.push(format!("{name}.{ext}"));
        }
    }
    for dir in std::env::split_paths(&path) {
        for candidate_name in &names {
            let candidate = dir.join(candidate_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Best-effort read of the profile's configured default model from
/// `~/.hermes/profiles/<profile>/config.yaml` or `~/.hermes/config.yaml`.
pub fn profile_default_model(profile: &str, home: &Path) -> Option<String> {
    let candidates = [
        home.join(".hermes").join("profiles").join(profile).join("config.yaml"),
        home.join(".hermes").join("config.yaml"),
    ];
    for path in candidates {
        if let Some(model) = model_default_in_yaml(&path) {
            return Some(model);
        }
    }
    None
}

fn model_default_in_yaml(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut in_model = false;
    for line in text.lines() {
        let is_top_level = !line.starts_with(' ') && !line.starts_with('\t');
        if is_top_level {
            in_model = line.trim_end() == "model:";
            continue;
        }
        if in_model {
            let t = line.trim();
            if let Some(rest) = t.strip_prefix("default:") {
                let value = rest.trim().trim_matches('"').trim_matches('\'');
                if !value.is_empty() {
                    return Some(value.to_string());
                }
            }
        }
    }
    None
}

/// Whether a line looks like a Hermes "needs a human" exit (code 3).
pub fn exit_hint(code: Option<i32>) -> &'static str {
    match code {
        Some(3) => " (exit 3: hermes needed a human response; retry with --yolo or use the gateway mode)",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine(model: Option<&str>) -> Engine {
        Engine::new(PathBuf::from("hermes"), "dev".to_string(), model.map(str::to_string), PathBuf::from("/tmp"))
    }

    #[test]
    fn args_first_turn() {
        assert_eq!(engine(None).args(None), vec!["-p", "dev", "chat", "--format", "stream-json", "--query-file", "-"]);
    }

    #[test]
    fn args_with_model_and_resume() {
        let argv = engine(Some("deepseek/x")).args(Some("local-123"));
        assert_eq!(
            argv,
            vec![
                "-p",
                "dev",
                "chat",
                "--format",
                "stream-json",
                "--query-file",
                "-",
                "--model",
                "deepseek/x",
                "--resume",
                "local-123"
            ]
        );
        assert!(argv.iter().all(|a| !a.contains('\'') && !a.contains(';')));
    }

    #[test]
    fn resolve_rejects_missing_path() {
        assert!(resolve_binary(Path::new("/definitely/not/here/hermes")).is_none());
    }

    #[test]
    fn resolve_finds_binary_on_path() {
        // `sh` exists on every Unix in PATH, `cmd` on every Windows; a bare name
        // resolves to a file (with PATHEXT probing on Windows).
        #[cfg(windows)]
        let name = "cmd";
        #[cfg(not(windows))]
        let name = "sh";
        assert!(resolve_binary(Path::new(name)).is_some());
    }

    #[test]
    fn reads_model_default_from_yaml() {
        let dir = std::env::temp_dir().join(format!("hermes-tui-yaml-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".hermes").join("profiles").join("work")).unwrap();
        std::fs::write(
            dir.join(".hermes").join("profiles").join("work").join("config.yaml"),
            "agent:\n  max_turns: 10\nmodel:\n  default: \"acme/model-1\"\n  provider: acme\n",
        )
        .unwrap();
        let got = profile_default_model("work", &dir);
        assert_eq!(got.as_deref(), Some("acme/model-1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exit_hint_for_code_three() {
        assert!(exit_hint(Some(3)).contains("exit 3"));
        assert!(exit_hint(Some(0)).is_empty());
        assert!(exit_hint(None).is_empty());
    }
}
