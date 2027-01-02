//! TermPocket's logic that needs no window.
//!
//! Folders, saved PCs, the front door (tp-door Serve, in-process: supervision, status lines,
//! the `engine` subcommand's flags, the gc of the old Node engine copies), the terminal host's
//! staging (ptyd), start at login, the legacy-agent migration, the Upload/Get sync key and the
//! GitHub token in the keychain, the updater's decisions (updplan), the editor windows' labels
//! and what was open last (winplan) and the command line. Kept
//! apart from main.rs so `cargo test` never links the webview.

pub mod autostart;
pub mod frontdoor;
pub mod ghtoken;
pub mod hoststatus;
pub mod machines;
pub mod migrate;
pub mod paths;
pub mod power;
pub mod ptyd;
pub mod synckey;
pub mod updplan;
pub mod winplan;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::hoststatus::MigrationInfo;
use crate::paths::Paths;

/// Log files are rotated (to `<name>.1`) past this size.
const MAX_LOG: u64 = 4 * 1024 * 1024;

pub const USAGE: &str = "Usage: TermPocket [--background]
       TermPocket open <folder>       open a folder in TermPocket
       TermPocket migrate --dry-run   write a report of the old install, change nothing
       TermPocket migrate --revert    go back to the previous TermPocket agent";

/// How the program was started. Parsed before Tauri starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// A user launch: become the host (or ask the running host) and open a window.
    Window,
    /// Autostart: be the host, open no window.
    Background,
    /// `open <folder>`: like `Window`, but opens (or focuses) the window of that folder.
    Open(PathBuf),
    /// `migrate --dry-run`: write the report and exit.
    MigrateDryRun,
    /// `migrate --revert`: go back to the legacy agent and exit.
    MigrateRevert,
    /// Bad arguments: print this and exit.
    Usage(String),
}

/// The mode for the arguments after the program name.
///
/// Unknown arguments (macOS may add `-psn_…` on old systems) mean a normal launch. `open` is
/// checked before the `--background` scan.
pub fn parse_mode(args: &[String]) -> Mode {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if args.first() == Some(&"migrate") {
        return migrate_mode(&args[1..]);
    }
    if args.first() == Some(&"open") {
        return open_mode(&args[1..]);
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

fn open_mode(args: &[&str]) -> Mode {
    match args {
        [dir] if !dir.trim().is_empty() => Mode::Open(PathBuf::from(*dir)),
        _ => Mode::Usage(USAGE.into()),
    }
}

/// Longest machine part of a window label.
const LABEL_MACHINE_MAX: usize = 40;

/// A window label keeps only `[A-Za-z0-9_-]`; anything else becomes `_`.
fn label_char(c: char) -> char {
    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
        c
    } else {
        '_'
    }
}

/// The label of the editor window of workspace `ws` on `machine`: `wb-<machine>-<ws>`.
///
/// One window per workspace with a fixed label, so the window-state plugin keeps the bounds of
/// each folder's window. It still matches the `wb-*` capability.
pub fn workspace_window_label(machine: &str, ws: &str) -> String {
    let short = machine.chars().take(LABEL_MACHINE_MAX);
    let machine: String = short.map(label_char).collect();
    let ws: String = ws.chars().map(label_char).collect();
    format!("wb-{machine}-{ws}")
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
    fn parses_open() {
        let dir = r"C:\Users\me\proj";
        assert_eq!(mode(&["open", dir]), Mode::Open(PathBuf::from(dir)));
        assert_eq!(mode(&["open", "."]), Mode::Open(PathBuf::from(".")));
        let spaced = mode(&["open", "my proj"]);
        assert_eq!(spaced, Mode::Open(PathBuf::from("my proj")));
        // `open` is checked before the --background scan.
        let odd = mode(&["open", "--background"]);
        assert_eq!(odd, Mode::Open(PathBuf::from("--background")));
        assert!(matches!(mode(&["open"]), Mode::Usage(_)));
        assert!(matches!(mode(&["open", " "]), Mode::Usage(_)));
        assert!(matches!(mode(&["open", "a", "b"]), Mode::Usage(_)));
        // Only as the first argument.
        assert_eq!(mode(&["x", "open"]), Mode::Window);
        assert_eq!(mode(&["--background", "open", "a"]), Mode::Background);
    }

    #[test]
    fn usage_lists_open() {
        assert!(USAGE.contains("TermPocket open <folder>"));
        let Mode::Usage(text) = mode(&["open"]) else {
            panic!("open without a folder must print the usage");
        };
        assert!(text.contains("open a folder in TermPocket"));
    }

    #[test]
    fn workspace_window_labels() {
        let ws = "3f9a0c1d2e4b5a69";
        let label = workspace_window_label("local", ws);
        assert_eq!(label, "wb-local-3f9a0c1d2e4b5a69");
        let odd = workspace_window_label("my pc.\u{e9}/x", "a:b");
        assert_eq!(odd, "wb-my_pc___x-a_b");
        let long = "m".repeat(50);
        let cut = workspace_window_label(&long, ws);
        assert_eq!(cut, format!("wb-{}-{ws}", "m".repeat(40)));
        let id = "01JF0000-abc_DEF";
        assert_eq!(workspace_window_label(id, ws), format!("wb-{id}-{ws}"));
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
