//! cwd sources (spec §4.7, D16): the PowerShell integration that writes `$PWD` to `<session>/cwd`,
//! the process cwd (Windows PEB / macOS `proc_pidinfo`), and the folder a restore starts in.
//! OSC 7 / 9;9 / 633 come from the sniffer (WP3); the registry keeps whichever source is newest.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use crate::registry::SessionMeta;

/// The file the PowerShell prompt wrapper writes (UTF-8, no newline).
pub(crate) const CWD_FILE: &str = "cwd";

/// The longest folder the PEB read accepts, in UTF-16 units (§4.7).
const MAX_CWD_UNITS: usize = 32_767;

/// PEB / environment reads of other processes; `--no-cwd-probe` (config `terminalCwdProbe:false`)
/// turns them off (R2).
static PROBE: AtomicBool = AtomicBool::new(true);

pub(crate) fn set_probe_enabled(on: bool) {
    PROBE.store(on, Ordering::Relaxed);
}

pub(crate) fn probe_enabled() -> bool {
    PROBE.load(Ordering::Relaxed)
}

/// Is `shell` Windows PowerShell or pwsh (basename, case-insensitive, `.exe` optional)?
pub(crate) fn is_powershell(shell: &str) -> bool {
    matches!(
        crate::procs::base_name(shell).as_str(),
        "powershell" | "pwsh"
    )
}

/// The default args with the PowerShell integration (§4.7): `-NoLogo -NoExit -Command <S>`.
/// None for every other shell (they keep their defaults). Used only when `args` were defaulted.
pub(crate) fn integration_args(shell: &str, session_dir: &Path) -> Option<Vec<String>> {
    if !is_powershell(shell) {
        return None;
    }
    let file = session_dir
        .join(CWD_FILE)
        .to_string_lossy()
        .replace('\'', "''");
    let script = format!(
        "$global:__tpF='{file}';$global:__tpL='';$global:__tpP=$function:prompt;\
         function global:prompt{{try{{$l=$executionContext.SessionState.Path.CurrentLocation;\
         if($l.Provider.Name -eq 'FileSystem' -and $l.ProviderPath -ne $global:__tpL)\
         {{$global:__tpL=$l.ProviderPath;[IO.File]::WriteAllText($global:__tpF,$l.ProviderPath)}}}}\
         catch{{}};& $global:__tpP}}"
    );
    Some(vec![
        "-NoLogo".into(),
        "-NoExit".into(),
        "-Command".into(),
        script,
    ])
}

/// The validated current folder of a process: absolute, an existing directory, ≤ 32 767 units
/// (a PEB read can race a `cd`). None when probing is off.
pub(crate) fn process_cwd(pid: u32) -> Option<PathBuf> {
    if !probe_enabled() {
        return None;
    }
    let p = crate::procs::raw_cwd(pid)?;
    valid_dir(&p).then_some(p)
}

fn valid_dir(p: &Path) -> bool {
    let units = p.as_os_str().to_string_lossy().encode_utf16().count();
    units > 0 && units <= MAX_CWD_UNITS && p.is_absolute() && p.is_dir()
}

/// The folder the integration wrote, with its modification time.
pub(crate) fn read_cwd_file(session_dir: &Path) -> Option<(String, SystemTime)> {
    let file = session_dir.join(CWD_FILE);
    let text = std::fs::read_to_string(&file).ok()?;
    let at = std::fs::metadata(&file).and_then(|m| m.modified()).ok()?;
    let text = text.trim_end_matches(['\r', '\n']).to_string();
    (!text.is_empty()).then_some((text, at))
}

/// Checkpoint scan (§4.7): the integration file when present and valid, else the process cwd
/// (not for PowerShell: `Set-Location` does not move it). Returns the folder and when it was
/// observed (ms), so the registry can prefer whichever source is newest (OSC or this).
pub(crate) fn scan_cwd(session_dir: &Path, pid: Option<u32>, shell: &str) -> Option<(String, u64)> {
    if let Some((dir, at)) = read_cwd_file(session_dir) {
        if valid_dir(Path::new(&dir)) {
            let ms = at
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
                .unwrap_or(0);
            return Some((dir, ms));
        }
    }
    if is_powershell(shell) {
        return None;
    }
    let dir = process_cwd(pid?)?;
    Some((dir.to_string_lossy().into_owned(), tp_ipc::util::now_ms()))
}

/// The user's home folder (the last fallback of `lastCwd`).
pub(crate) fn home_dir() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    match std::env::var_os(var) {
        Some(h) if !h.is_empty() => PathBuf::from(h),
        _ => std::env::temp_dir(),
    }
}

/// `lastCwd` (§5.1): the first existing directory among the `cwd` file, `cwdNow`, `cwd`, home.
pub(crate) fn restore_cwd(meta: &SessionMeta, session_dir: &Path) -> PathBuf {
    let v = serde_json::to_value(meta).unwrap_or_default();
    restore_cwd_of(&v, session_dir)
}

/// [`restore_cwd`] over the meta.json value (the dormant scan reads metas as JSON).
pub(crate) fn restore_cwd_of(meta: &serde_json::Value, session_dir: &Path) -> PathBuf {
    let file = read_cwd_file(session_dir).map(|(d, _)| d);
    let now = meta
        .get("cwdNow")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let start = meta.get("cwd").and_then(|v| v.as_str()).map(str::to_string);
    for c in [file, now, start].into_iter().flatten() {
        let p = PathBuf::from(&c);
        if p.is_absolute() && p.is_dir() {
            return p;
        }
    }
    home_dir()
}

/// Delete the `cwd` file before a respawn, so the "prompt is ready" signal (§5.3) only fires
/// for a write after the spawn.
pub(crate) fn clear_cwd_file(session_dir: &Path) {
    let _ = std::fs::remove_file(session_dir.join(CWD_FILE));
}

/// Did the integration write the `cwd` file at or after `since`? (the prompt-ready signal)
pub(crate) fn cwd_file_written_since(session_dir: &Path, since: SystemTime) -> bool {
    std::fs::metadata(session_dir.join(CWD_FILE))
        .and_then(|m| m.modified())
        .is_ok_and(|at| at >= since)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tp-ptyd-cwd-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn powershell_integration_string() {
        let dir = PathBuf::from(if cfg!(windows) {
            r"C:\Users\O'Neil\x"
        } else {
            "/Users/O'Neil/x"
        });
        let args = integration_args("C:\\Windows\\PowerShell.EXE", &dir).unwrap();
        assert_eq!(&args[..3], &["-NoLogo", "-NoExit", "-Command"]);
        let s = &args[3];
        let file = dir.join(CWD_FILE).to_string_lossy().replace('\'', "''");
        assert!(
            s.starts_with(&format!("$global:__tpF='{file}';$global:__tpL='';")),
            "{s}"
        );
        assert!(s.contains("O''Neil"));
        assert!(!s.contains('"'));
        assert!(!s.contains('\n'));
        assert!(s.ends_with("catch{};& $global:__tpP}"), "{s}");
        assert!(s.contains("function global:prompt{try{$l=$executionContext.SessionState.Path.CurrentLocation;if($l.Provider.Name -eq 'FileSystem' -and $l.ProviderPath -ne $global:__tpL){$global:__tpL=$l.ProviderPath;[IO.File]::WriteAllText($global:__tpF,$l.ProviderPath)}}"));
        assert!(integration_args("pwsh", &dir).is_some());
        assert!(integration_args("cmd.exe", &dir).is_none());
        assert!(integration_args("/bin/zsh", &dir).is_none());
    }

    #[test]
    fn own_process_cwd_matches_std() {
        let ours = process_cwd(std::process::id()).unwrap();
        let std_cwd = std::env::current_dir().unwrap();
        let norm = |p: &Path| {
            let s = p
                .to_string_lossy()
                .trim_end_matches(['\\', '/'])
                .to_string();
            if cfg!(windows) {
                s.to_lowercase()
            } else {
                s
            }
        };
        let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        assert_eq!(norm(&real(&ours)), norm(&real(&std_cwd)));
    }

    #[test]
    fn last_cwd_fallback_order() {
        let d = temp("order");
        let a = d.join("a");
        let b = d.join("b");
        let c = d.join("c");
        std::fs::create_dir_all(&b).unwrap();
        std::fs::create_dir_all(&c).unwrap();
        let session = d.join("s");
        std::fs::create_dir_all(&session).unwrap();
        let meta = serde_json::json!({"cwd": c.to_string_lossy(), "cwdNow": b.to_string_lossy()});
        assert_eq!(restore_cwd_of(&meta, &session), b);
        std::fs::write(session.join(CWD_FILE), a.to_string_lossy().as_bytes()).unwrap();
        assert_eq!(
            restore_cwd_of(&meta, &session),
            b,
            "a missing folder in the file is skipped"
        );
        std::fs::create_dir_all(&a).unwrap();
        assert_eq!(restore_cwd_of(&meta, &session), a);
        clear_cwd_file(&session);
        let meta = serde_json::json!({"cwd": c.to_string_lossy(), "cwdNow": d.join("gone").to_string_lossy()});
        assert_eq!(restore_cwd_of(&meta, &session), c);
        let meta = serde_json::json!({"cwd": "relative", "cwdNow": null});
        assert_eq!(restore_cwd_of(&meta, &session), home_dir());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn prompt_ready_signal_needs_a_fresh_write() {
        let d = temp("ready");
        std::fs::write(d.join(CWD_FILE), "x").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        clear_cwd_file(&d);
        let since = SystemTime::now();
        assert!(!cwd_file_written_since(&d, since));
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(d.join(CWD_FILE), d.to_string_lossy().as_bytes()).unwrap();
        assert!(cwd_file_written_since(&d, since));
        let (got, _) = read_cwd_file(&d).unwrap();
        assert_eq!(PathBuf::from(&got), d);
        assert!(scan_cwd(&d, None, "powershell.exe").is_some());
        let _ = std::fs::remove_dir_all(&d);
    }
}
