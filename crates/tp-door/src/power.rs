//! The power actions' fixed command lines and their runner (m67 §5.3; system.js:35-82). No
//! input of the caller ever reaches an argv: the action picks one of these arrays.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use crate::util::is_js_space;

/// `power` `action`.
pub(crate) const POWER_ACTIONS: &[&str] = &[
    "lock",
    "sleep",
    "hibernate",
    "shutdown",
    "restart",
    "logoff",
    "cancel",
];

/// "Unable to abort the system shutdown because no shutdown was in progress."
const ERROR_NO_SHUTDOWN_IN_PROGRESS: i32 = 1116;
const RUN_TIMEOUT: Duration = Duration::from_secs(15);
const SHUTDOWN_NOTE: &str = "TermPocket: shutdown requested from phone";
const RESTART_NOTE: &str = "TermPocket: restart requested from phone";

/// One fixed command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PowerCommand {
    pub(crate) file: String,
    pub(crate) args: Vec<&'static str>,
}

/// `<SystemRoot>\System32\<exe>` (`SystemRoot`, else `windir`, else `C:\Windows`).
fn system32(exe: &str) -> String {
    let root = ["SystemRoot", "windir"]
        .iter()
        .filter_map(std::env::var_os)
        .find(|v| !v.is_empty())
        .map_or_else(|| PathBuf::from("C:\\Windows"), PathBuf::from);
    let path = root.join("System32").join(exe);
    path.to_string_lossy().into_owned()
}

/// The command line of an action (`None`: not an action).
pub(crate) fn command(action: &str) -> Option<PowerCommand> {
    let (exe, args): (&str, &[&'static str]) = match action {
        "lock" => ("rundll32.exe", &["user32.dll,LockWorkStation"]),
        // The helper's SetSuspendState is the first choice; this is the fallback.
        "sleep" => ("rundll32.exe", &["powrprof.dll,SetSuspendState", "0,1,0"]),
        "hibernate" => ("shutdown.exe", &["/h"]),
        "shutdown" => ("shutdown.exe", &["/s", "/t", "30", "/c", SHUTDOWN_NOTE]),
        "restart" => ("shutdown.exe", &["/r", "/t", "30", "/c", RESTART_NOTE]),
        "logoff" => ("shutdown.exe", &["/l"]),
        "cancel" => ("shutdown.exe", &["/a"]),
        _ => return None,
    };
    Some(PowerCommand {
        file: system32(exe),
        args: args.to_vec(),
    })
}

/// A failed run, as Node's `execFile` error.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RunError {
    /// The exit code (`None`: not started, killed, timed out).
    pub(crate) code: Option<i32>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) message: String,
}

/// Runs a command line (hidden, 15 s at most, killed after that).
pub(crate) async fn run(cmd: &PowerCommand) -> Result<(), RunError> {
    let mut std_cmd = std::process::Command::new(&cmd.file);
    std_cmd
        .args(&cmd.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::helper::hide_window(&mut std_cmd);
    let mut command = tokio::process::Command::from(std_cmd);
    command.kill_on_drop(true);
    let shown = format!("{} {}", cmd.file, cmd.args.join(" "));
    let child = command.spawn().map_err(|e| RunError {
        message: format!("spawn {} {e}", cmd.file),
        ..RunError::default()
    })?;
    // Dropping the child on the timeout kills it (kill_on_drop).
    let output = match tokio::time::timeout(RUN_TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(e)) => {
            return Err(RunError {
                message: format!("Command failed: {shown}: {e}"),
                ..RunError::default()
            });
        }
        Err(_) => {
            return Err(RunError {
                message: format!("Command failed: {shown} (timed out)"),
                ..RunError::default()
            });
        }
    };
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    Err(RunError {
        code: output.status.code(),
        message: format!("Command failed: {shown}\n{stderr}"),
        stdout,
        stderr,
    })
}

/// `<action> failed: <stderr stdout, whitespace collapsed>` (else the error's message).
pub(crate) fn command_error(action: &str, e: &RunError) -> String {
    let both = format!("{} {}", e.stderr, e.stdout);
    let words: Vec<&str> = both.split(is_js_space).filter(|w| !w.is_empty()).collect();
    let detail = if words.is_empty() {
        e.message.clone()
    } else {
        words.join(" ")
    };
    format!("{action} failed: {detail}")
}

/// `shutdown /a` with no shutdown in progress: the wanted end state.
pub(crate) fn nothing_to_cancel(e: &RunError) -> bool {
    let text = format!("{} {}", e.stdout, e.stderr);
    let marker = format!("({ERROR_NO_SHUTDOWN_IN_PROGRESS})");
    e.code == Some(ERROR_NO_SHUTDOWN_IN_PROGRESS) || text.contains(&marker)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How a Windows argv element is quoted on the command line (std and libuv agree for
    /// elements without quotes or backslashes, which is all these arrays hold).
    fn quoted(arg: &str) -> String {
        if arg.is_empty() || arg.contains([' ', '\t']) {
            format!("\"{arg}\"")
        } else {
            arg.to_string()
        }
    }

    #[test]
    fn the_fixed_command_lines() {
        let shutdown = command("shutdown").unwrap();
        assert!(shutdown.file.ends_with("shutdown.exe"), "{}", shutdown.file);
        assert!(shutdown.file.contains("System32"));
        let want = ["/s", "/t", "30", "/c", SHUTDOWN_NOTE];
        assert_eq!(shutdown.args, want);
        let line: Vec<String> = shutdown.args.iter().copied().map(quoted).collect();
        let want = "/s /t 30 /c \"TermPocket: shutdown requested from phone\"";
        assert_eq!(line.join(" "), want);
        for a in &shutdown.args {
            assert!(!a.contains(['"', '\\']), "no element needs escaping: {a}");
        }
        assert_eq!(command("restart").unwrap().args[0], "/r");
        let restart = command("restart").unwrap().args[4];
        assert_eq!(restart, "TermPocket: restart requested from phone");
        let lock = command("lock").unwrap();
        assert_eq!(lock.args, ["user32.dll,LockWorkStation"]);
        let sleep = command("sleep").unwrap();
        assert!(sleep.file.ends_with("rundll32.exe"));
        assert_eq!(sleep.args, ["powrprof.dll,SetSuspendState", "0,1,0"]);
        assert_eq!(command("hibernate").unwrap().args, ["/h"]);
        assert_eq!(command("logoff").unwrap().args, ["/l"]);
        assert_eq!(command("cancel").unwrap().args, ["/a"]);
        assert_eq!(command("reboot"), None);
        for a in POWER_ACTIONS {
            assert!(command(a).is_some(), "{a}");
        }
        let logoff = command("logoff").unwrap();
        assert!(logoff.file.ends_with("shutdown.exe"), "{}", logoff.file);
    }

    #[test]
    fn errors_and_cancel() {
        let e = RunError {
            code: Some(1),
            stdout: "\r\n".to_string(),
            stderr: "Access is denied.\r\n  (5)\r\n".to_string(),
            message: "Command failed: x".to_string(),
        };
        let text = command_error("lock", &e);
        assert_eq!(text, "lock failed: Access is denied. (5)");
        let quiet = RunError {
            message: "spawn x ENOENT".to_string(),
            ..RunError::default()
        };
        let text = command_error("cancel", &quiet);
        assert_eq!(text, "cancel failed: spawn x ENOENT");
        assert!(!nothing_to_cancel(&e));
        let by_code = RunError {
            code: Some(1116),
            ..RunError::default()
        };
        assert!(nothing_to_cancel(&by_code));
        let by_text = RunError {
            code: Some(1),
            stdout: "Unable to abort the system shutdown. (1116)".to_string(),
            ..RunError::default()
        };
        assert!(nothing_to_cancel(&by_text));
    }
}
