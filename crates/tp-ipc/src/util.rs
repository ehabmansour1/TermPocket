//! Small helpers: hashing, encodings, time, atomic writes, user-only permissions, process probes
//! and the single-instance lock.

use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

const HEX: &[u8; 16] = b"0123456789abcdef";
const B64URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Numbers the temporary files of [`atomic_write`] within this process.
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Locks a mutex, recovering from poisoning (a panic elsewhere must not stop the host).
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// SHA-256.
pub fn sha256(b: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(b);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Lowercase hex.
pub fn hex(b: &[u8]) -> String {
    let mut out = String::with_capacity(b.len() * 2);
    for byte in b {
        out.push(table_char(HEX, byte >> 4));
        out.push(table_char(HEX, byte & 0x0f));
    }
    out
}

/// Base64url (RFC 4648 §5) without padding, as Node's `toString('base64url')`.
pub fn b64url(b: &[u8]) -> String {
    let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
    for chunk in b.chunks(3) {
        let b0 = chunk.first().copied().unwrap_or(0);
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        // 1, 2 or 3 input bytes give 2, 3 or 4 characters.
        for i in 0..=chunk.len() {
            let shift = 18 - 6 * i;
            let index = (n >> shift) & 0x3f;
            out.push(table_char(B64URL, index as u8));
        }
    }
    out
}

fn table_char(table: &[u8], index: u8) -> char {
    let byte = table.get(usize::from(index)).copied().unwrap_or(b'?');
    char::from(byte)
}

/// `n` bytes from the system's random source.
pub fn random_bytes(n: usize) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; n];
    if let Err(e) = getrandom::fill(&mut buf) {
        return Err(format!("no system randomness: {e}"));
    }
    Ok(buf)
}

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Writes `<name>.tmp-<pid>-<n>` next to `path` (creating the folder), flushes it, then renames
/// it over `path` (`MoveFileExW(REPLACE_EXISTING)` on Windows). A rename refused because an
/// antivirus or indexer holds the target is retried 5 times, 50 ms apart; after that the old
/// file stays and the error is returned.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return Err(format!("could not create {}: {e}", parent.display()));
        }
    }
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = path.with_file_name(format!("{name}.tmp-{}-{n}", std::process::id()));
    if let Err(e) = write_synced(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("could not write {}: {e}", tmp.display()));
    }
    let mut retries = 0;
    loop {
        match std::fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) if retries < 5 && rename_is_retryable(&e) => {
                retries += 1;
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("could not replace {}: {e}", path.display()));
            }
        }
    }
}

fn rename_is_retryable(e: &std::io::Error) -> bool {
    if !cfg!(windows) {
        return false;
    }
    // ERROR_ACCESS_DENIED (5) and ERROR_SHARING_VIOLATION (32).
    e.kind() == ErrorKind::PermissionDenied || matches!(e.raw_os_error(), Some(5) | Some(32))
}

fn write_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Makes a file readable by the current user only: a protected DACL with the user and SYSTEM
/// (Windows), mode 0600 (Unix).
pub fn protect_file(path: &Path) -> Result<(), String> {
    protect(path, false)
}

/// Makes a folder private to the current user: a protected, inheritable DACL with the user and
/// SYSTEM (Windows), mode 0700 (Unix).
pub fn protect_dir(path: &Path) -> Result<(), String> {
    protect(path, true)
}

#[cfg(windows)]
fn protect(path: &Path, dir: bool) -> Result<(), String> {
    use windows::core::PCWSTR;
    use windows::Win32::Security::{
        SetFileSecurityW, DACL_SECURITY_INFORMATION, OBJECT_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION,
    };

    let sid = user_sid()?;
    let flags = if dir { "OICI" } else { "" };
    let sddl = format!("D:P(A;{flags};FA;;;{sid})(A;{flags};FA;;;SY)");
    let sd = win::SecAttr::from_sddl(&sddl)?;
    let wide = win::wide_path(path);
    let info = DACL_SECURITY_INFORMATION.0 | PROTECTED_DACL_SECURITY_INFORMATION.0;
    // SAFETY: `wide` is NUL-terminated and outlives the call; the descriptor is valid while `sd`
    // lives.
    let ok = unsafe {
        SetFileSecurityW(
            PCWSTR(wide.as_ptr()),
            OBJECT_SECURITY_INFORMATION(info),
            sd.descriptor(),
        )
    };
    if ok.as_bool() {
        return Ok(());
    }
    let e = std::io::Error::last_os_error();
    Err(format!("could not protect {}: {e}", path.display()))
}

#[cfg(unix)]
fn protect(path: &Path, dir: bool) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    let mode = if dir { 0o700 } else { 0o600 };
    let perms = std::fs::Permissions::from_mode(mode);
    match std::fs::set_permissions(path, perms) {
        Ok(()) => Ok(()),
        Err(e) => Err(format!("could not protect {}: {e}", path.display())),
    }
}

#[cfg(not(any(windows, unix)))]
fn protect(_path: &Path, _dir: bool) -> Result<(), String> {
    Err("not supported on this platform".to_string())
}

/// The current user's SID as text (`S-1-5-21-…`).
#[cfg(windows)]
pub fn user_sid() -> Result<String, String> {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token = HANDLE::default();
    // SAFETY: plain Win32 calls; every out-pointer is a local that outlives the call, the buffer
    // is u64-aligned and as long as the size the first call reported, and the handles and the
    // string are released below.
    unsafe {
        if let Err(e) = OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) {
            return Err(format!("could not open the process token: {e}"));
        }
        let mut len = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut len);
        let words = usize::try_from(len).unwrap_or(0).div_ceil(8).max(1);
        let mut buf = vec![0u64; words];
        let got = GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            len,
            &mut len,
        );
        let _ = CloseHandle(token);
        if let Err(e) = got {
            return Err(format!("could not read the token user: {e}"));
        }
        let user: *const TOKEN_USER = buf.as_ptr().cast();
        let mut text = PWSTR::null();
        if let Err(e) = ConvertSidToStringSidW((*user).User.Sid, &mut text) {
            return Err(format!("could not convert the user SID: {e}"));
        }
        let sid = text.to_string();
        let _ = LocalFree(Some(HLOCAL(text.0.cast())));
        sid.map_err(|e| format!("bad SID text: {e}"))
    }
}

/// Windows helpers shared by this crate's modules.
#[cfg(windows)]
pub(crate) mod win {
    use std::ffi::c_void;
    use std::path::Path;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};

    /// A self-relative security descriptor built from SDDL; freed on drop.
    pub struct SecAttr {
        /// The `PSECURITY_DESCRIPTOR` (LocalAlloc'd), kept as an address so the type is Send.
        sd: usize,
    }

    impl SecAttr {
        pub fn from_sddl(sddl: &str) -> Result<SecAttr, String> {
            let wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
            let mut sd = PSECURITY_DESCRIPTOR::default();
            // SAFETY: `wide` is NUL-terminated and outlives the call; `sd` receives a LocalAlloc'd
            // descriptor, which Drop frees.
            let made = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR(wide.as_ptr()),
                    1,
                    &mut sd,
                    None,
                )
            };
            if let Err(e) = made {
                return Err(format!("could not build a security descriptor: {e}"));
            }
            Ok(SecAttr { sd: sd.0 as usize })
        }

        pub fn descriptor(&self) -> PSECURITY_DESCRIPTOR {
            PSECURITY_DESCRIPTOR(self.sd as *mut c_void)
        }

        /// `SECURITY_ATTRIBUTES` pointing at this descriptor (valid while `self` lives).
        pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
            let size = std::mem::size_of::<SECURITY_ATTRIBUTES>();
            SECURITY_ATTRIBUTES {
                nLength: u32::try_from(size).unwrap_or(0),
                lpSecurityDescriptor: self.sd as *mut c_void,
                bInheritHandle: false.into(),
            }
        }
    }

    impl Drop for SecAttr {
        fn drop(&mut self) {
            if self.sd != 0 {
                // SAFETY: the descriptor came from LocalAlloc (via the SDDL conversion) and is
                // freed exactly once.
                let _ = unsafe { LocalFree(Some(HLOCAL(self.sd as *mut c_void))) };
            }
        }
    }

    /// A NUL-terminated UTF-16 path.
    pub fn wide_path(path: &Path) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }
}

/// Whether a process with this pid exists (a process we may not open counts as alive).
#[cfg(windows)]
pub fn pid_alive(pid: u32) -> bool {
    use windows::core::HRESULT;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    if pid == 0 {
        return false;
    }
    // SAFETY: plain Win32 calls on a handle we opened and close.
    unsafe {
        match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(handle) => {
                let mut code = 0u32;
                let read = GetExitCodeProcess(handle, &mut code).is_ok();
                let _ = CloseHandle(handle);
                // STILL_ACTIVE = 259.
                !read || code == 259
            }
            Err(e) => e.code() == HRESULT::from_win32(5),
        }
    }
}

/// Whether a process with this pid exists (EPERM counts as alive).
#[cfg(unix)]
pub fn pid_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: kill with signal 0 only checks for existence and permission.
    let r = unsafe { libc::kill(pid, 0) };
    if r == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(any(windows, unix)))]
pub fn pid_alive(_pid: u32) -> bool {
    false
}

/// The OS start time of a process, as a guard against pid reuse: the creation FILETIME as a
/// decimal string (Windows), `sec.usec` (macOS).
#[cfg(windows)]
pub fn process_start(pid: u32) -> Option<String> {
    use windows::Win32::Foundation::{CloseHandle, FILETIME};
    use windows::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    // SAFETY: plain Win32 calls on a handle we opened and close; the FILETIMEs are locals.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let got = GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user);
        let _ = CloseHandle(handle);
        got.ok()?;
        let value = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        Some(value.to_string())
    }
}

#[cfg(target_os = "macos")]
pub fn process_start(pid: u32) -> Option<String> {
    let info = bsd_info(pid)?;
    Some(format!(
        "{}.{:06}",
        info.pbi_start_tvsec, info.pbi_start_tvusec
    ))
}

#[cfg(target_os = "macos")]
fn bsd_info(pid: u32) -> Option<libc::proc_bsdinfo> {
    let pid = libc::c_int::try_from(pid).ok()?;
    // SAFETY: proc_bsdinfo is plain old data, so all zeroes is a valid value.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
    // SAFETY: the buffer is a local of exactly `size` bytes.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            std::ptr::addr_of_mut!(info).cast(),
            size,
        )
    };
    if n != size {
        return None;
    }
    Some(info)
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn process_start(_pid: u32) -> Option<String> {
    None
}

/// The executable of a process (`QueryFullProcessImageNameW` / `proc_pidpath`).
#[cfg(windows)]
pub fn process_image(pid: u32) -> Option<PathBuf> {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    let mut buf = vec![0u16; 32768];
    let mut len = u32::try_from(buf.len()).unwrap_or(0);
    // SAFETY: the buffer holds `len` u16s; the handle is closed below.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let got = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(handle);
        got.ok()?;
    }
    let used = buf.get(..usize::try_from(len).unwrap_or(0))?;
    Some(PathBuf::from(String::from_utf16_lossy(used)))
}

#[cfg(target_os = "macos")]
pub fn process_image(pid: u32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;

    let pid = libc::c_int::try_from(pid).ok()?;
    let mut buf = vec![0u8; 4096];
    let size = u32::try_from(buf.len()).ok()?;
    // SAFETY: the buffer holds `size` bytes.
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), size) };
    let n = usize::try_from(n).ok()?;
    if n == 0 {
        return None;
    }
    let bytes = buf.get(..n)?;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn process_image(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

/// Held for the life of the process; released when dropped (or when the process ends).
pub struct InstanceLock {
    _file: std::fs::File,
}

/// Takes the exclusive lock file (Windows: share mode 0; Unix: `flock(LOCK_EX|LOCK_NB)`).
/// `Ok(None)` when another process holds it.
#[cfg(windows)]
pub fn instance_lock(path: &Path) -> Result<Option<InstanceLock>, String> {
    use std::os::windows::fs::OpenOptionsExt;

    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    options.share_mode(0);
    match options.open(path) {
        Ok(file) => Ok(Some(InstanceLock { _file: file })),
        // ERROR_SHARING_VIOLATION
        Err(e) if e.raw_os_error() == Some(32) => Ok(None),
        Err(e) => Err(format!("could not open {}: {e}", path.display())),
    }
}

#[cfg(unix)]
pub fn instance_lock(path: &Path) -> Result<Option<InstanceLock>, String> {
    use std::os::unix::io::AsRawFd;

    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    let file = match options.open(path) {
        Ok(file) => file,
        Err(e) => return Err(format!("could not open {}: {e}", path.display())),
    };
    // SAFETY: flock on a descriptor we own.
    let r = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if r == 0 {
        return Ok(Some(InstanceLock { _file: file }));
    }
    let e = std::io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
        return Ok(None);
    }
    Err(format!("could not lock {}: {e}", path.display()))
}

#[cfg(not(any(windows, unix)))]
pub fn instance_lock(_path: &Path) -> Result<Option<InstanceLock>, String> {
    Err("not supported on this platform".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tp-ipc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn encodings() {
        assert_eq!(hex(&[0x00, 0x9f, 0xff]), "009fff");
        assert_eq!(b64url(b""), "");
        assert_eq!(b64url(b"f"), "Zg");
        assert_eq!(b64url(b"fo"), "Zm8");
        assert_eq!(b64url(b"foo"), "Zm9v");
        assert_eq!(b64url(&[0xfb, 0xff]), "-_8");
        let want = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(hex(&sha256(b"abc")), want);
        assert_eq!(random_bytes(16).unwrap().len(), 16);
        assert_ne!(random_bytes(32).unwrap(), random_bytes(32).unwrap());
    }

    #[test]
    fn atomic_write_replaces_and_protects() {
        let dir = temp("atomic");
        let file = dir.join("sub").join("x.json");
        atomic_write(&file, b"one").unwrap();
        atomic_write(&file, b"two").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"two");
        let left = std::fs::read_dir(file.parent().unwrap()).unwrap().count();
        assert_eq!(left, 1);
        protect_file(&file).unwrap();
        protect_dir(&dir.join("sub")).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"two");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn own_process_probes() {
        let me = std::process::id();
        assert!(pid_alive(me));
        assert!(!pid_alive(0));
        if cfg!(any(windows, target_os = "macos")) {
            let a = process_start(me).unwrap();
            assert_eq!(Some(a), process_start(me));
        }
        let image = process_image(me).unwrap();
        let exe = std::env::current_exe().unwrap();
        let name = |p: &Path| p.file_name().unwrap().to_string_lossy().to_lowercase();
        assert_eq!(name(&image), name(&exe));
    }

    #[test]
    fn instance_lock_is_exclusive() {
        let dir = temp("lock");
        let file = dir.join("ptyd-2.0.0.lock");
        let held = instance_lock(&file).unwrap();
        assert!(held.is_some());
        if cfg!(windows) {
            // Share mode 0 refuses a second open even within the same process.
            assert!(instance_lock(&file).unwrap().is_none());
        }
        drop(held);
        assert!(instance_lock(&file).unwrap().is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
