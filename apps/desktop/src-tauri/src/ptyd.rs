//! The terminal host, termpocket-ptyd: staged from the bundle (`<resources>/ptyd`) into
//! `<runtime>/ptyd-<V>/` (the runtime copies of hoststatus.rs), keyed by ptyd's own version, and
//! collected once nothing runs from an old copy. The file services find, start and connect to it
//! (tp-services `set_ptyd`).
//!
//! A copy is in use while a live `<data>/ptyd/ptyd-*.json` names an exe inside it, or while a
//! saved terminal's holder (`<data>/sessions/*/meta.json` `holder.pid`) runs from it. A copy in
//! use is never replaced or removed: on Windows its files are locked, and on macOS the running
//! ptyd would lose the binary it starts again from.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;
use tp_ipc::info::list_ptyd;
use tp_ipc::util::{pid_alive, process_image};

use crate::hoststatus::{self, Kind, MANIFEST, VERSION_FILE};

/// The bundled folder (`<resources>/ptyd`).
pub const PTYD_DIR: &str = "ptyd";
/// The terminal host binary.
pub const PTYD_BIN: &str = if cfg!(windows) {
    "termpocket-ptyd.exe"
} else {
    "termpocket-ptyd"
};
/// Runtime copies: `ptyd-<V>/` with the binary.
pub const PTYD: Kind = Kind {
    prefix: "ptyd-",
    required: &[PTYD_BIN],
};
/// Logged when the copy of this version in use differs from the bundled one.
pub const KEPT_RUNNING: &str = "ptyd: same version, different build; keeping the running copy";

/// A staged ptyd.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedPtyd {
    /// `<runtime>/ptyd-<V>/termpocket-ptyd(.exe)`.
    pub exe: PathBuf,
    /// The bundled `VERSION`.
    pub version: String,
    /// The folder of this version was in use with other contents and was kept as it is
    /// ([`KEPT_RUNNING`]).
    pub kept: bool,
}

/// `<resources>/ptyd` when it holds a `MANIFEST.sha256`, else `TERMPOCKET_PTYD_DIR`
/// (development), else None.
pub fn ptyd_source(resource_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = resource_dir.map(|r| r.join(PTYD_DIR)) {
        if dir.join(MANIFEST).is_file() {
            return Some(dir);
        }
    }
    let dev = std::env::var_os("TERMPOCKET_PTYD_DIR").filter(|v| !v.is_empty())?;
    Some(PathBuf::from(dev))
}

/// Copies the bundled ptyd to `<runtime_dir>/ptyd-<VERSION>` unless an identical copy is there
/// (hoststatus.rs [`hoststatus::stage_runtime`]); a copy of this version that is in use is kept.
pub fn stage_ptyd(source: &Path, runtime_dir: &Path, data_dir: &Path) -> io::Result<StagedPtyd> {
    let version = fs::read_to_string(source.join(VERSION_FILE))?;
    let version = version.trim().to_string();
    let manifest = fs::read(source.join(MANIFEST))?;
    let target = runtime_dir.join(format!("{}{version}", PTYD.prefix));
    let staged = hoststatus::is_staged(&PTYD, &target, &manifest);
    if !staged && target.is_dir() && in_use(&target, data_dir) {
        return Ok(StagedPtyd {
            exe: target.join(PTYD_BIN),
            version,
            kept: true,
        });
    }
    let dir = hoststatus::stage_runtime(&PTYD, source, runtime_dir, &version)?;
    let exe = dir.join(PTYD_BIN);
    #[cfg(target_os = "macos")]
    unquarantine(&exe)?;
    Ok(StagedPtyd {
        exe,
        version,
        kept: false,
    })
}

/// macOS: the copy runs without a Gatekeeper prompt (no quarantine) and is executable.
#[cfg(target_os = "macos")]
fn unquarantine(exe: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(exe, fs::Permissions::from_mode(0o755))?;
    let Ok(path) = CString::new(exe.as_os_str().as_bytes()) else {
        let kind = io::ErrorKind::InvalidInput;
        return Err(io::Error::new(kind, "NUL in the path"));
    };
    let name = c"com.apple.quarantine";
    // SAFETY: both arguments are NUL-terminated strings that outlive the call.
    let removed = unsafe { libc::removexattr(path.as_ptr(), name.as_ptr(), 0) };
    if removed == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::ENOATTR) {
        return Ok(());
    }
    Err(e)
}

/// Removes the `ptyd-*` copies other than `keep` that nothing runs from, and staging leftovers.
/// Windows: renamed to a trash name first (a locked folder stays as it is); macOS: deleted.
pub fn gc_ptyd(runtime_dir: &Path, data_dir: &Path, keep: &Path) {
    let Ok(entries) = fs::read_dir(runtime_dir) else {
        return;
    };
    let Some(busy) = busy_exes(data_dir) else {
        return;
    };
    for entry in entries.map_while(Result::ok) {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let leftover = name.starts_with(".ptyd-");
        let copy = name.starts_with(PTYD.prefix);
        if !(leftover || copy) || key(&path) == key(keep) {
            continue;
        }
        if copy && busy.iter().any(|exe| inside(exe, &path)) {
            continue;
        }
        remove(&path);
    }
}

#[cfg(windows)]
fn remove(dir: &Path) {
    let trash = hoststatus::trash_name(dir);
    if fs::rename(dir, &trash).is_ok() {
        let _ = fs::remove_dir_all(trash);
    }
}

#[cfg(not(windows))]
fn remove(dir: &Path) {
    let _ = fs::remove_dir_all(dir);
}

/// The copy holds the exe of a live info file or of a live session holder.
fn in_use(dir: &Path, data_dir: &Path) -> bool {
    match busy_exes(data_dir) {
        Some(busy) => busy.iter().any(|exe| inside(exe, dir)),
        None => true,
    }
}

/// The executables ptyd copies run from: those the live info files name, and those of live
/// session holders. None when a live holder's executable cannot be read (everything counts as
/// in use then). Also the live-image rule of the engine copies' gc (frontdoor.rs).
pub(crate) fn busy_exes(data_dir: &Path) -> Option<Vec<PathBuf>> {
    let mut busy = Vec::new();
    for (_, info) in list_ptyd(data_dir) {
        if pid_alive(info.pid) {
            busy.push(PathBuf::from(info.exe));
        }
    }
    let Ok(entries) = fs::read_dir(data_dir.join("sessions")) else {
        return Some(busy);
    };
    for entry in entries.map_while(Result::ok) {
        let Some(pid) = holder_pid(&entry.path()) else {
            continue;
        };
        if !pid_alive(pid) {
            continue;
        }
        busy.push(process_image(pid)?);
    }
    Some(busy)
}

/// `meta.json`'s `holder.pid` of a session folder.
fn holder_pid(dir: &Path) -> Option<u32> {
    let text = fs::read(dir.join("meta.json")).ok()?;
    let meta: Value = serde_json::from_slice(&text).ok()?;
    let pid = meta.get("holder")?.get("pid")?.as_u64()?;
    u32::try_from(pid).ok().filter(|p| *p != 0)
}

/// `path` lies inside `dir` (case-insensitive on Windows, where `\\?\` is ignored too).
pub(crate) fn inside(path: &Path, dir: &Path) -> bool {
    let (path, dir) = (key(path), key(dir));
    let sep = if cfg!(windows) { '\\' } else { '/' };
    let rest = path.strip_prefix(dir.as_str());
    rest.is_some_and(|rest| rest.starts_with(sep))
}

#[cfg(windows)]
fn key(path: &Path) -> String {
    let text = path.to_string_lossy().replace('/', "\\").to_lowercase();
    let plain = text.strip_prefix(r"\\?\").unwrap_or(&text);
    plain.trim_end_matches('\\').to_string()
}

#[cfg(not(windows))]
fn key(path: &Path) -> String {
    let text = path.to_string_lossy();
    text.trim_end_matches('/').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("termpocket-ptyd-{name}-{pid}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake_ptyd(dir: &Path, version: &str, manifest: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(PTYD_BIN), "ptyd").unwrap();
        fs::write(dir.join(VERSION_FILE), format!("{version}\n")).unwrap();
        fs::write(dir.join(MANIFEST), manifest).unwrap();
    }

    /// `<data>/ptyd/ptyd-<version>.json` naming `exe`, for process `pid`.
    fn info_file(data: &Path, version: &str, exe: &Path, pid: u32) {
        let dir = data.join("ptyd");
        fs::create_dir_all(&dir).unwrap();
        let info = serde_json::json!({
            "pid": pid,
            "pipe": "test-pipe-not-real",
            "secret": "s",
            "startedAt": 1,
            "version": version,
            "protocol": 2,
            "exe": exe.to_string_lossy(),
            "dataDir": data.to_string_lossy(),
            "bootId": "b",
        });
        let file = dir.join(format!("ptyd-{version}.json"));
        fs::write(file, info.to_string()).unwrap();
    }

    #[test]
    fn stages_the_bundled_ptyd() {
        let root = temp_dir("stage");
        let source = root.join("resources").join(PTYD_DIR);
        let runtime = root.join("data").join("runtime");
        let data = root.join("data");
        fake_ptyd(&source, "2.0.0", "aa  ptyd\n");
        let staged = stage_ptyd(&source, &runtime, &data).unwrap();
        let dir = runtime.join("ptyd-2.0.0");
        assert_eq!(staged.exe, dir.join(PTYD_BIN));
        assert_eq!(staged.version, "2.0.0");
        assert!(!staged.kept);
        assert!(staged.exe.is_file());
        // Same build: kept as it is.
        fs::write(dir.join("marker"), "x").unwrap();
        assert_eq!(stage_ptyd(&source, &runtime, &data).unwrap(), staged);
        assert!(dir.join("marker").exists());
        // Another build of the same version, unused: replaced.
        fs::write(source.join(MANIFEST), "bb  ptyd\n").unwrap();
        assert_eq!(stage_ptyd(&source, &runtime, &data).unwrap(), staged);
        assert!(!dir.join("marker").exists());
        // Another build again, but the copy runs (a live info file names it): kept.
        fs::write(dir.join("marker"), "x").unwrap();
        info_file(&data, "2.0.0", &staged.exe, std::process::id());
        fs::write(source.join(MANIFEST), "cc  ptyd\n").unwrap();
        let kept = stage_ptyd(&source, &runtime, &data).unwrap();
        assert!(kept.kept);
        assert_eq!(kept.exe, staged.exe);
        assert!(dir.join("marker").exists());
        // A source without its binary is not a ptyd.
        let empty = root.join("empty");
        fake_ptyd(&empty, "2.0.1", "dd  ptyd\n");
        fs::remove_file(empty.join(PTYD_BIN)).unwrap();
        assert!(stage_ptyd(&empty, &runtime, &data).is_err());
        assert!(!runtime.join("ptyd-2.0.1").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn gc_keeps_copies_in_use() {
        let root = temp_dir("gc");
        let data = root.join("data");
        let runtime = data.join("runtime");
        let keep = runtime.join("ptyd-2.0.0");
        let running = runtime.join("ptyd-1.9.0");
        let ended = runtime.join("ptyd-1.8.0");
        let unnamed = runtime.join("ptyd-1.7.0");
        for dir in [&keep, &running, &ended, &unnamed] {
            fake_ptyd(dir, "x", "m");
        }
        let leftover = runtime.join(".ptyd-2.0.0.tmp-1");
        let engine = runtime.join("engine-0.5.0");
        fs::create_dir_all(&leftover).unwrap();
        fs::create_dir_all(&engine).unwrap();
        // This test process stands in for a live ptyd; pid 0 is never alive.
        info_file(&data, "1.9.0", &running.join(PTYD_BIN), std::process::id());
        info_file(&data, "1.8.0", &ended.join(PTYD_BIN), 0);
        gc_ptyd(&runtime, &data, &keep);
        assert!(keep.exists());
        assert!(running.exists());
        assert!(!ended.exists());
        assert!(!unnamed.exists());
        assert!(!leftover.exists());
        assert!(engine.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn paths_inside_a_copy() {
        let dir = if cfg!(windows) {
            PathBuf::from(r"C:\Data\runtime\ptyd-2.0.0")
        } else {
            PathBuf::from("/data/runtime/ptyd-2.0.0")
        };
        assert!(inside(&dir.join(PTYD_BIN), &dir));
        assert!(!inside(&dir, &dir));
        let other = dir.with_file_name("ptyd-2.0.0-1234abcd");
        assert!(!inside(&other.join(PTYD_BIN), &dir));
        if cfg!(windows) {
            let long = PathBuf::from(r"\\?\c:\data\RUNTIME\ptyd-2.0.0\termpocket-ptyd.exe");
            assert!(inside(&long, &dir));
        }
        assert_eq!(PTYD.prefix, "ptyd-");
    }
}
