// Moving files and folders to the OS trash (fs.delete, and untracked files in git.discard).
// Windows: SHFileOperationW with FOF_ALLOWUNDO, refused up front where the Recycle Bin would
// delete for good (non-fixed drives, network paths). macOS: NSFileManager.trashItemAtURL through
// osascript's JavaScript bridge (no Finder Apple Events, so no Automation prompt). Paths go in
// batches of at most 100 per call.

use std::path::{Path, PathBuf};

/// Paths per SHFileOperationW / osascript call.
#[cfg(any(windows, target_os = "macos"))]
const BATCH: usize = 100;

/// Moves one file or folder to the trash.
pub fn move_to_trash(path: &Path) -> Result<(), String> {
    move_to_trash_many(&[path.to_path_buf()])
}

/// Moves every path to the Recycle Bin, or refuses before touching anything when one of them is
/// not on a local fixed drive.
#[cfg(windows)]
pub fn move_to_trash_many(paths: &[PathBuf]) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;
    use windows::Win32::UI::Shell::{SHFileOperationW, SHFILEOPSTRUCTW};

    const DRIVE_FIXED: u32 = 3;
    // FOF_ALLOWUNDO deletes for good, silently, where there is no Recycle Bin: fixed drives only.
    for p in paths {
        let root = match drive_root(p) {
            Some(root) => root,
            None => return Err("network folders have no Recycle Bin".to_string()),
        };
        let wide: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is NUL-terminated and outlives the call.
        let kind = unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) };
        if kind != DRIVE_FIXED {
            return Err("this drive has no Recycle Bin".to_string());
        }
    }
    for batch in paths.chunks(BATCH) {
        // pFrom is a list of NUL-terminated paths, ended by one more NUL.
        let mut from: Vec<u16> = Vec::new();
        for p in batch {
            from.extend(p.as_os_str().encode_wide());
            from.push(0);
        }
        from.push(0);
        let mut op = SHFILEOPSTRUCTW {
            wFunc: 3, // FO_DELETE
            pFrom: PCWSTR(from.as_ptr()),
            // FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT
            fFlags: 0x0040 | 0x0010 | 0x0400 | 0x0004,
            ..Default::default()
        };
        // SAFETY: `op` only points at `from`, which outlives the call; no window, no name mappings.
        let rc = unsafe { SHFileOperationW(&mut op) };
        if rc != 0 {
            return Err(format!("error 0x{rc:x}"));
        }
        if op.fAnyOperationsAborted.as_bool() {
            return Err("the operation was cancelled".to_string());
        }
    }
    Ok(())
}

/// `X:\` for a path on drive X, `None` for UNC and every other form.
#[cfg(windows)]
fn drive_root(path: &Path) -> Option<String> {
    let text = path.to_string_lossy();
    let mut chars = text.chars();
    let letter = chars.next()?;
    let colon = chars.next()?;
    let sep = chars.next()?;
    if !letter.is_ascii_alphabetic() || colon != ':' || (sep != '\\' && sep != '/') {
        return None;
    }
    Some(format!("{}:\\", letter.to_ascii_uppercase()))
}

/// Moves every path to the Trash through NSFileManager; the first failure stops and names its path.
#[cfg(target_os = "macos")]
pub fn move_to_trash_many(paths: &[PathBuf]) -> Result<(), String> {
    for batch in paths.chunks(BATCH) {
        trash_batch(batch)?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn trash_batch(batch: &[PathBuf]) -> Result<(), String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    // Every argv entry is one absolute path (so none starts with '-').
    const JXA: &str = "function run(argv){ObjC.import('Foundation');\
var fm=$.NSFileManager.defaultManager;\
for(var i=0;i<argv.length;i++){\
if(!fm.trashItemAtURLResultingItemURLError($.NSURL.fileURLWithPath(argv[i]),null,null))\
{throw new Error('the system refused: '+argv[i]);}}\
return 'ok';}";

    let tenths = u64::try_from(batch.len() / 10).unwrap_or(10);
    let limit = Duration::from_secs(15 + tenths);
    let mut cmd = Command::new("/usr/bin/osascript");
    cmd.args(["-l", "JavaScript", "-e", JXA]).args(batch);
    cmd.stdin(Stdio::null()).stdout(Stdio::null());
    cmd.stderr(Stdio::piped());
    let spawned = cmd.spawn();
    let mut child = spawned.map_err(|e| format!("osascript could not start: {e}"))?;
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() >= limit => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("the Trash did not answer in time".to_string());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(format!("osascript failed: {e}")),
        }
    };
    if status.success() {
        return Ok(());
    }
    let mut err = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        let _ = pipe.read_to_string(&mut err);
    }
    let text: String = err.trim().chars().take(300).collect();
    if text.is_empty() {
        return Err(format!("osascript exited with {status}"));
    }
    Err(text)
}

/// No trash on other systems: fs.delete then answers E_TRASH and the client asks first.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn move_to_trash_many(_paths: &[PathBuf]) -> Result<(), String> {
    Err("the trash is not supported on this system".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tp-svc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dunce::canonicalize(&dir).unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn drive_roots() {
        assert_eq!(drive_root(Path::new(r"C:\x")), Some(r"C:\".to_string()));
        assert_eq!(drive_root(Path::new(r"d:/x")), Some(r"D:\".to_string()));
        assert_eq!(drive_root(Path::new(r"\\srv\share\x")), None);
        assert_eq!(drive_root(Path::new("C:")), None);
    }

    #[cfg(windows)]
    #[test]
    fn network_paths_are_refused_without_touching_anything() {
        let dir = temp_dir("trash-unc");
        let local = dir.join("keep.txt");
        std::fs::write(&local, "x").unwrap();
        let paths = [local.clone(), PathBuf::from(r"\\srv\share\x")];
        assert!(move_to_trash_many(&paths).is_err());
        assert!(local.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn two_files_go_to_the_trash() {
        let dir = temp_dir("trash-two");
        let a = dir.join("a.txt");
        let b = dir.join("b b.txt");
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();
        move_to_trash_many(&[a.clone(), b.clone()]).unwrap();
        assert!(!a.exists());
        assert!(!b.exists());
        let one = dir.join("one.txt");
        std::fs::write(&one, "1").unwrap();
        move_to_trash(&one).unwrap();
        assert!(!one.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    #[test]
    fn other_systems_refuse() {
        let dir = temp_dir("trash-none");
        assert!(move_to_trash(&dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
