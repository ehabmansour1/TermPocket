//! TermPocket's logic that needs no window.
//!
//! Folders, saved PCs, the engine (staging, supervision, status lines), start at login, the
//! legacy-agent migration and the command line. Kept apart from main.rs so `cargo test` never
//! links the webview.

pub mod autostart;
pub mod engine;
pub mod machines;
pub mod migrate;
pub mod paths;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::process::Command;

use crate::engine::MigrationInfo;
use crate::paths::Paths;

/// Log files are rotated (to `<name>.1`) past this size.
const MAX_LOG: u64 = 4 * 1024 * 1024;

pub const USAGE: &str = "Usage: TermPocket [--background]
       TermPocket migrate --dry-run   write a report of the old install, change nothing
       TermPocket migrate --revert    go back to the previous TermPocket agent";

/// How the program was started. Parsed before Tauri starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// A user launch: become the host (or ask the running host) and open a window.
    Window,
    /// Autostart: be the host, open no window.
    Background,
    /// `migrate --dry-run`: write the report and exit.
    MigrateDryRun,
    /// `migrate --revert`: go back to the legacy agent and exit.
    MigrateRevert,
    /// Bad arguments: print this and exit.
    Usage(String),
}

/// The mode for the arguments after the program name.
///
/// Unknown arguments (macOS may add `-psn_…` on old systems) mean a normal launch.
pub fn parse_mode(args: &[String]) -> Mode {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if args.first() == Some(&"migrate") {
        return migrate_mode(&args[1..]);
    }
    if args.contains(&"--background") {
        return Mode::Background;
    }
    Mode::Window
}

fn migrate_mode(args: &[&str]) -> Mode {
    match args {
        ["--dry-run"] => Mode::MigrateDryRun,
        ["--revert"] => Mode::MigrateRevert,
        _ => Mode::Usage(USAGE.into()),
    }
}

/// Whether the legacy (pre-app) TermPocket agent is installed or running on this PC.
pub fn legacy_present(paths: &Paths) -> bool {
    migrate::detect(paths).detected()
}

/// The migration state for host-status.
pub fn migration_info(paths: &Paths) -> MigrationInfo {
    let state = migrate::state(paths);
    MigrationInfo {
        state: state.state.as_str().to_string(),
        detail: state.detail,
        revert_until: state.revert_until,
    }
}

/// Appends a timestamped line to a log file (best effort).
pub fn append_log(file: &Path, line: &str) {
    let size = fs::metadata(file).map(|m| m.len()).unwrap_or(0);
    if size > MAX_LOG {
        let _ = fs::rename(file, file.with_extension("log.1"));
    }
    if let Some(dir) = file.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let opened = OpenOptions::new().create(true).append(true).open(file);
    if let Ok(mut out) = opened {
        let ms = machines::now_ms();
        let _ = writeln!(out, "[{ms}] {line}");
    }
}

/// Windows: no console window for a console program started by this GUI app.
#[cfg(windows)]
pub fn hide_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

/// Windows: no console window for a console program started by this GUI app.
#[cfg(not(windows))]
pub fn hide_window(_cmd: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(args: &[&str]) -> Mode {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        parse_mode(&args)
    }

    #[test]
    fn parses_modes() {
        assert_eq!(mode(&[]), Mode::Window);
        assert_eq!(mode(&["-psn_0_12345"]), Mode::Window);
        assert_eq!(mode(&["--background"]), Mode::Background);
        assert_eq!(mode(&["migrate", "--dry-run"]), Mode::MigrateDryRun);
        assert_eq!(mode(&["migrate", "--revert"]), Mode::MigrateRevert);
        assert!(matches!(mode(&["migrate"]), Mode::Usage(_)));
        assert!(matches!(mode(&["migrate", "--x"]), Mode::Usage(_)));
        let both = mode(&["migrate", "--dry-run", "--revert"]);
        assert!(matches!(both, Mode::Usage(_)));
    }

    #[test]
    fn appends_and_rotates_logs() {
        let name = format!("termpocket-log-test-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let file = dir.join("host.log");
        append_log(&file, "one");
        append_log(&file, "two");
        let text = fs::read_to_string(file).unwrap();
        assert!(text.contains("] one\n"));
        assert!(text.ends_with("] two\n"));
        let _ = fs::remove_dir_all(dir);
    }
}
