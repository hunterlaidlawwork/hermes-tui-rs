//! Command-line parsing for `hermes-tui` (hand-rolled; no argument crate).

use std::path::PathBuf;

use crate::theme::DEFAULT_THEME;

/// Parsed command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Args {
    /// Hermes profile passed as `-p <profile>`.
    pub profile: String,
    /// Session id (or `latest`) resumed on the first message.
    pub resume: Option<String>,
    /// Model override passed to `hermes chat --model`.
    pub model: Option<String>,
    /// Working directory for the chat and `@file` paths.
    pub cwd: PathBuf,
    /// `hermes` binary path or name.
    pub hermes: PathBuf,
    /// Start with the stack panel hidden.
    pub no_stack: bool,
    /// Built-in theme name.
    pub theme: String,
    /// Print help and exit.
    pub help: bool,
    /// Print version and exit.
    pub version: bool,
}

/// What `parse_args` decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Parsed {
    /// Run the TUI.
    Run(Args),
    /// Print help text and exit 0.
    Help,
    /// Print the version and exit 0.
    Version,
}

/// Help text printed by `--help`.
pub fn help_text() -> String {
    format!(
        "hermes-tui {} — terminal front-end for the Hermes stack

USAGE:
    hermes-tui [OPTIONS]

OPTIONS:
    -p, --profile <NAME>   Hermes profile passed to `hermes -p <NAME>` (default: $HERMES_PROFILE or \"default\")
        --resume <ID>      Resume a session id, or \"latest\", on the first message
    -m, --model <ID>       Model override passed to `hermes chat --model`
        --cwd <DIR>        Working directory for chat and @file paths (default: current directory)
        --hermes <PATH>    Path to the hermes binary (default: $HERMES_BIN or \"hermes\" on PATH)
        --theme <NAME>     Theme: midnight (default), ember, paper
        --no-stack         Start with the stack health panel hidden (toggle with /stack)
    -h, --help             Show this help
    -V, --version          Show the version

KEYS:
    Enter submit · Shift+Enter / Ctrl+J newline · Tab complete @path
    Up/Down history (first/last input line) · PgUp/PgDn scroll chat
    Ctrl-C stop the running turn; quit on empty input · Esc stop the running turn
    /help lists the in-chat commands",
        crate::VERSION
    )
}

fn env_or(name: &str, fallback: &str) -> String {
    std::env::var(name).ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| fallback.to_string())
}

/// Parse arguments with defaults taken from the process environment.
///
/// `arguments` is the argv tail (no program name).
pub fn parse_args<I>(arguments: I) -> Result<Parsed, String>
where
    I: IntoIterator<Item = String>,
{
    let argv: Vec<String> = arguments.into_iter().collect();
    let mut profile: Option<String> = None;
    let mut resume: Option<String> = None;
    let mut model: Option<String> = None;
    let mut cwd: Option<PathBuf> = None;
    let mut hermes: Option<PathBuf> = None;
    let mut no_stack = false;
    let mut theme: Option<String> = None;
    let mut help = false;
    let mut version = false;

    let mut i = 0usize;
    while i < argv.len() {
        let arg = argv[i].clone();
        // Split `--flag=value` into flag and inline value.
        let (flag, inline): (String, Option<String>) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        let mut take_value = |name: &str| -> Result<String, String> {
            if let Some(v) = inline.clone() {
                if v.is_empty() {
                    return Err(format!("{name} needs a value"));
                }
                return Ok(v);
            }
            i += 1;
            argv.get(i).cloned().filter(|v| !v.is_empty()).ok_or_else(|| format!("{name} needs a value"))
        };
        match flag.as_str() {
            "-h" | "--help" => help = true,
            "-V" | "--version" => version = true,
            "--no-stack" => no_stack = true,
            "-p" | "--profile" => profile = Some(take_value(&flag)?),
            "--resume" => resume = Some(take_value(&flag)?),
            "-m" | "--model" => model = Some(take_value(&flag)?),
            "--cwd" => cwd = Some(PathBuf::from(take_value(&flag)?)),
            "--hermes" => hermes = Some(PathBuf::from(take_value(&flag)?)),
            "--theme" => theme = Some(take_value(&flag)?),
            other => {
                return Err(format!("unknown argument: {other}\n\nRun `hermes-tui --help`."));
            }
        }
        i += 1;
    }

    if help {
        return Ok(Parsed::Help);
    }
    if version {
        return Ok(Parsed::Version);
    }

    let current = std::env::current_dir().map_err(|e| format!("cannot read current directory: {e}"))?;
    let cwd = match cwd {
        Some(dir) if dir.is_absolute() => dir,
        Some(dir) => current.join(dir),
        None => current,
    };
    let hermes =
        hermes.or_else(|| std::env::var_os("HERMES_BIN").map(PathBuf::from)).unwrap_or_else(|| PathBuf::from("hermes"));
    let profile = profile.unwrap_or_else(|| env_or("HERMES_PROFILE", "default"));
    let theme = theme.unwrap_or_else(|| DEFAULT_THEME.to_string());

    Ok(Parsed::Run(Args { profile, resume, model, cwd, hermes, no_stack, theme, help, version }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn run(items: &[&str]) -> Args {
        match parse_args(args(items)).unwrap() {
            Parsed::Run(a) => a,
            other => panic!("expected Run, got {other:?}"),
        }
    }

    #[test]
    fn defaults() {
        let a = run(&[]);
        assert_eq!(a.profile, "default");
        assert!(a.resume.is_none());
        assert!(a.model.is_none());
        assert!(!a.no_stack);
        assert_eq!(a.theme, "midnight");
        assert_eq!(a.hermes, PathBuf::from("hermes"));
    }

    #[test]
    fn parses_every_flag() {
        let a = run(&[
            "-p",
            "dev",
            "--resume",
            "local-1",
            "--model",
            "acme/m1",
            "--cwd",
            "/tmp",
            "--hermes",
            "/opt/hermes",
            "--theme",
            "ember",
            "--no-stack",
        ]);
        assert_eq!(a.profile, "dev");
        assert_eq!(a.resume.as_deref(), Some("local-1"));
        assert_eq!(a.model.as_deref(), Some("acme/m1"));
        // `/tmp` is absolute on Unix; on Windows the driver only keeps the
        // current drive root and resolves `tmp` against it.
        let root = std::env::current_dir().unwrap().ancestors().last().unwrap().to_path_buf();
        assert_eq!(a.cwd, root.join("tmp"));
        assert_eq!(a.hermes, PathBuf::from("/opt/hermes"));
        assert_eq!(a.theme, "ember");
        assert!(a.no_stack);
    }

    #[test]
    fn parses_equals_form() {
        let a = run(&["--profile=work", "--theme=paper", "--resume=latest"]);
        assert_eq!(a.profile, "work");
        assert_eq!(a.theme, "paper");
        assert_eq!(a.resume.as_deref(), Some("latest"));
    }

    #[test]
    fn help_and_version() {
        assert_eq!(parse_args(args(&["--help"])).unwrap(), Parsed::Help);
        assert_eq!(parse_args(args(&["-h"])).unwrap(), Parsed::Help);
        assert_eq!(parse_args(args(&["--version"])).unwrap(), Parsed::Version);
        assert_eq!(parse_args(args(&["-V"])).unwrap(), Parsed::Version);
    }

    #[test]
    fn missing_value_and_unknown_flag() {
        let err = parse_args(args(&["--profile"])).unwrap_err();
        assert!(err.contains("--profile"), "{err}");
        let err = parse_args(args(&["--bogus"])).unwrap_err();
        assert!(err.contains("unknown argument"), "{err}");
        let err = parse_args(args(&["--theme="])).unwrap_err();
        assert!(err.contains("needs a value"), "{err}");
    }

    #[test]
    fn help_text_lists_flags_and_keys() {
        let h = help_text();
        for needle in
            ["--profile", "--resume", "--cwd", "--hermes", "--no-stack", "--theme", "--version", "Shift+Enter", "@path"]
        {
            assert!(h.contains(needle), "help misses {needle}");
        }
    }
}
