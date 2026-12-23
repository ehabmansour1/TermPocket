//! Names of the terminal-host pipes, info files and locks.
//!
//! - ptyd: `\\.\pipe\termpocket-ptyd-<V>-<h16>-<r8>` (Windows; `r8` is fresh per start, so other
//!   local users cannot squat a name they cannot predict) or `<data>/ptyd/s-<V>.sock` (macOS).
//!   Never recompute it to find a ptyd: read the info file.
//! - The legacy (Node) name `\\.\pipe\termpocket-ptyhost-<h16>`, exactly as `ptyhost.js`
//!   `defaultPipeName(configDir)` computes it, because old clients compute it themselves.

use std::path::{Path, PathBuf};

use crate::util::{hex, random_bytes, sha256};

/// A Unix socket path longer than this falls back to `$TMPDIR`.
const SOCKET_PATH_MAX: usize = 100;

/// The first 16 hex characters of `sha256(lower(user) + "\n" + lower(dir))`.
fn h16(user: &str, dir: &str) -> String {
    let text = format!("{}\n{}", user.to_lowercase(), dir.to_lowercase());
    let digest = hex(&sha256(text.as_bytes()));
    digest.get(..16).unwrap_or_default().to_string()
}

/// The main pipe of ptyd `version` for `data_dir` (the `--data` string).
pub fn ptyd_pipe(version: &str, data_dir: &str) -> Result<String, String> {
    let h = h16(&current_user(), data_dir);
    if cfg!(windows) {
        let r8 = hex(&random_bytes(4)?);
        return Ok(format!(r"\\.\pipe\termpocket-ptyd-{version}-{h}-{r8}"));
    }
    let socket = Path::new(data_dir)
        .join("ptyd")
        .join(format!("s-{version}.sock"));
    let socket = socket.to_string_lossy().into_owned();
    if socket.len() <= SOCKET_PATH_MAX {
        return Ok(socket);
    }
    Ok(format!("{}/tp-ptyd-{version}-{h}.sock", node_tmpdir()))
}

/// `<data>/ptyd/ptyd-<V>.json`.
pub fn ptyd_info(data_dir: &Path, version: &str) -> PathBuf {
    data_dir.join("ptyd").join(format!("ptyd-{version}.json"))
}

/// `<data>/ptyd/ptyd-<V>.lock`.
pub fn ptyd_lock(data_dir: &Path, version: &str) -> PathBuf {
    data_dir.join("ptyd").join(format!("ptyd-{version}.lock"))
}

/// The pipe old clients compute for `config_dir` (`ptyhost.js` `defaultPipeName`).
pub fn node_legacy_pipe(config_dir: &str) -> String {
    node_legacy_pipe_for(config_dir, &current_user())
}

/// [`node_legacy_pipe`] for a given user name (`os.userInfo().username`).
pub fn node_legacy_pipe_for(config_dir: &str, user: &str) -> String {
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dir = if config_dir.is_empty() {
        "."
    } else {
        config_dir
    };
    let resolved = node_path_resolve(dir, &cwd);
    let h = h16(user, &resolved);
    if cfg!(windows) {
        return format!(r"\\.\pipe\termpocket-ptyhost-{h}");
    }
    format!("{}/termpocket-ptyhost-{h}.sock", node_tmpdir())
}

/// Node's `os.tmpdir()` on Unix: `$TMPDIR` (or `$TMP`, `$TEMP`, `/tmp`) without a trailing `/`.
fn node_tmpdir() -> String {
    let var = ["TMPDIR", "TMP", "TEMP"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()));
    let mut dir = var.unwrap_or_else(|| "/tmp".to_string());
    while dir.len() > 1 && dir.ends_with('/') {
        dir.pop();
    }
    dir
}

/// The current user's login name, as Node's `os.userInfo().username` (`GetUserNameW` /
/// `getpwuid_r`), falling back to `USERNAME`/`USER`, then "user".
pub fn current_user() -> String {
    if let Some(name) = os_user_name() {
        return name;
    }
    let var = if cfg!(windows) { "USERNAME" } else { "USER" };
    match std::env::var(var) {
        Ok(v) if !v.is_empty() => v,
        _ => "user".to_string(),
    }
}

#[cfg(windows)]
fn os_user_name() -> Option<String> {
    use windows::core::PWSTR;
    use windows::Win32::System::WindowsProgramming::GetUserNameW;

    let mut buf = vec![0u16; 257];
    let mut len = u32::try_from(buf.len()).ok()?;
    // SAFETY: the buffer holds `len` u16s; `len` receives the count including the NUL.
    unsafe { GetUserNameW(Some(PWSTR(buf.as_mut_ptr())), &mut len) }.ok()?;
    let used = usize::try_from(len).ok()?.saturating_sub(1);
    let name = String::from_utf16_lossy(buf.get(..used)?);
    (!name.is_empty()).then_some(name)
}

#[cfg(unix)]
fn os_user_name() -> Option<String> {
    // SAFETY: getpwuid_r writes into our passwd and buffer; pw_name points into the buffer,
    // which outlives the CStr read.
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut buf = vec![libc::c_char::default(); 4096];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let r = libc::getpwuid_r(
            libc::getuid(),
            &mut pwd,
            buf.as_mut_ptr(),
            buf.len(),
            &mut result,
        );
        if r != 0 || result.is_null() || pwd.pw_name.is_null() {
            return None;
        }
        let name = std::ffi::CStr::from_ptr(pwd.pw_name).to_string_lossy();
        (!name.is_empty()).then(|| name.into_owned())
    }
}

#[cfg(not(any(windows, unix)))]
fn os_user_name() -> Option<String> {
    None
}

/// Node's lexical `path.resolve(p)` with `cwd` as `process.cwd()`: absolute, `.`/`..` collapsed,
/// no trailing separator except at a root; on Windows `/` becomes `\`.
pub fn node_path_resolve(p: &str, cwd: &str) -> String {
    if cfg!(windows) {
        win_resolve(p, cwd)
    } else {
        posix_resolve(p, cwd)
    }
}

fn posix_resolve(p: &str, cwd: &str) -> String {
    let joined = if p.starts_with('/') {
        p.to_string()
    } else {
        format!("{cwd}/{p}")
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    format!("/{}", parts.join("/"))
}

/// The root of a Windows path (`C:\`, `\\server\share\`, `\`, `C:` or ""), and the rest.
fn win_split_root(p: &str) -> (String, &str) {
    let b = p.as_bytes();
    let sep = |i: usize| matches!(b.get(i), Some(b'\\') | Some(b'/'));
    if sep(0) && sep(1) {
        // UNC: \\server\share\rest
        let rest = p.get(2..).unwrap_or_default();
        let mut it = rest.splitn(3, ['\\', '/']);
        let server = it.next().unwrap_or_default();
        let share = it.next().unwrap_or_default();
        let tail = it.next().unwrap_or_default();
        if !server.is_empty() && !share.is_empty() {
            return (format!("\\\\{server}\\{share}\\"), tail);
        }
        return ("\\".to_string(), rest);
    }
    let drive = b.first().is_some_and(u8::is_ascii_alphabetic) && b.get(1) == Some(&b':');
    if drive {
        let letter = p.get(..2).unwrap_or_default();
        if sep(2) {
            return (format!("{letter}\\"), p.get(3..).unwrap_or_default());
        }
        return (letter.to_string(), p.get(2..).unwrap_or_default());
    }
    if sep(0) {
        return ("\\".to_string(), p.get(1..).unwrap_or_default());
    }
    (String::new(), p)
}

fn win_resolve(p: &str, cwd: &str) -> String {
    let (root, rest) = win_split_root(p);
    let (cwd_root, cwd_rest) = win_split_root(cwd);
    let (root, mut parts) = if root.ends_with('\\') && root.len() > 1 {
        // Fully absolute: C:\ or \\server\share\.
        (root, Vec::new())
    } else if root == "\\" {
        // Root-relative: the drive of the cwd.
        (cwd_root, Vec::new())
    } else if root.is_empty() || cwd_root.to_lowercase().starts_with(&root.to_lowercase()) {
        // Relative, or drive-relative on the cwd's drive.
        (cwd_root, win_parts(cwd_rest))
    } else {
        // Drive-relative on another drive: that drive's root.
        (format!("{root}\\"), Vec::new())
    };
    for part in rest.split(['\\', '/']) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other.to_string()),
        }
    }
    format!("{root}{}", parts.join("\\"))
}

fn win_parts(rest: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    for part in rest.split(['\\', '/']) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other.to_string()),
        }
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_pipe_vectors_from_ptyhost_js() {
        if !cfg!(windows) {
            return;
        }
        let dir = r"C:\Users\Test User\AppData\Roaming\TermPocket";
        let want = r"\\.\pipe\termpocket-ptyhost-0dec152dd41506c3";
        assert_eq!(node_legacy_pipe_for(dir, "Test User"), want);
        let want = r"\\.\pipe\termpocket-ptyhost-9ac22739d8a69fbd";
        let a = node_legacy_pipe_for("C:/Users/x/AppData/Roaming/TermPocket/", "USER");
        let b = node_legacy_pipe_for(r"c:\users\x\appdata\roaming\termpocket", "user");
        assert_eq!(a, want);
        assert_eq!(b, want);
    }

    #[test]
    fn windows_resolve() {
        let cwd = r"D:\work\proj";
        assert_eq!(win_resolve(r"C:/a/b/../c/", cwd), r"C:\a\c");
        assert_eq!(win_resolve(r"C:\", cwd), r"C:\");
        assert_eq!(win_resolve(r"sub\.\x", cwd), r"D:\work\proj\sub\x");
        assert_eq!(win_resolve(r"..\..\..", cwd), r"D:\");
        assert_eq!(win_resolve(r"\top", cwd), r"D:\top");
        assert_eq!(win_resolve(r"\\srv\share\a\..\b", cwd), r"\\srv\share\b");
    }

    #[test]
    fn posix_resolve_collapses() {
        assert_eq!(posix_resolve("/a/b/../c/", "/x"), "/a/c");
        assert_eq!(posix_resolve("rel/./y", "/home/u"), "/home/u/rel/y");
        assert_eq!(posix_resolve("/", "/x"), "/");
        assert_eq!(posix_resolve("../../..", "/x"), "/");
    }

    #[test]
    fn ptyd_names() {
        let data = std::env::temp_dir().join("tp-ipc-names-data");
        let data = data.to_string_lossy().into_owned();
        let a = ptyd_pipe("2.0.0", &data).unwrap();
        if cfg!(windows) {
            let rest = a.strip_prefix(r"\\.\pipe\termpocket-ptyd-2.0.0-").unwrap();
            assert_eq!(rest.len(), 16 + 1 + 8);
            assert_ne!(a, ptyd_pipe("2.0.0", &data).unwrap());
        } else {
            assert!(a.ends_with(".sock"));
            assert!(a.len() <= SOCKET_PATH_MAX || a.contains("tp-ptyd-2.0.0-"));
        }
        let base = Path::new("/data");
        assert_eq!(
            ptyd_info(base, "2.0.0"),
            base.join("ptyd").join("ptyd-2.0.0.json")
        );
        assert_eq!(
            ptyd_lock(base, "2.0.0"),
            base.join("ptyd").join("ptyd-2.0.0.lock")
        );
        assert!(!current_user().is_empty());
    }
}
