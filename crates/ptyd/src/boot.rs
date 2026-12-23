//! Boot identity and the end-session hook (spec §5.1).
//!
//! `bootId` only picks the dormant label (`restart`/`crash`) and the crash-loop guard; it never
//! decides whether a terminal comes back. The end-session hook marks held sessions before the
//! shells are killed at a shutdown or sign-out: Windows, a hidden top-level window that sees
//! `WM_QUERYENDSESSION`/`WM_ENDSESSION`; macOS, SIGTERM read on a thread through a self-pipe.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

/// Two boot ids are the same boot when their boot times differ by at most this (a clock
/// correction at logon moves `now − ticks`).
const SAME_BOOT_SECS: u64 = 120;

/// What the end-session hook runs. Each closure must be quick and must not panic.
pub(crate) struct EndHooks {
    /// `WM_QUERYENDSESSION` (not `ENDSESSION_CLOSEAPP`) / SIGTERM: set `ending`, mark metas.
    pub query: Box<dyn Fn() + Send + Sync>,
    /// `WM_ENDSESSION(TRUE)` / SIGTERM: `on_end_session` (scan, mark, snapshot, fsync).
    pub end: Box<dyn Fn() + Send + Sync>,
    /// `WM_ENDSESSION(FALSE)`: the shutdown was cancelled; undo the marks (Windows only: a
    /// SIGTERM cannot be taken back).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub cancel: Box<dyn Fn() + Send + Sync>,
}

/// This boot: Windows `"w" + (now − GetTickCount64()) / 10 s`; macOS `"m" + kern.boottime`.
pub(crate) fn boot_id() -> String {
    os::boot_id()
}

/// Boot time in seconds of a boot id; None for a foreign form (test ids compare as text).
fn boot_secs(id: &str) -> Option<(char, u64)> {
    let mut chars = id.chars();
    let kind = chars.next()?;
    let n: u64 = chars.as_str().parse().ok()?;
    match kind {
        'w' => Some((kind, n.checked_mul(10)?)),
        'm' => Some((kind, n)),
        _ => None,
    }
}

/// Same boot, with a 120 s tolerance.
pub(crate) fn same_boot(a: &str, b: &str) -> bool {
    match (boot_secs(a), boot_secs(b)) {
        (Some((ka, sa)), Some((kb, sb))) => ka == kb && sa.abs_diff(sb) <= SAME_BOOT_SECS,
        _ => a == b,
    }
}

/// Install the end-session hook (once per process; a second call is ignored).
pub(crate) fn install_end_session(h: EndHooks) {
    os::install(h);
}

/// Run a hook closure without letting a panic cross the OS callback boundary.
#[cfg(any(windows, target_os = "macos"))]
fn run_guarded(f: &(dyn Fn() + Send + Sync)) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
}

#[cfg(windows)]
mod os {
    use std::sync::OnceLock;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
    use windows::Win32::System::SystemInformation::GetTickCount64;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassW,
        TranslateMessage, ENDSESSION_CLOSEAPP, MSG, WM_ENDSESSION, WM_QUERYENDSESSION, WNDCLASSW,
        WS_EX_TOOLWINDOW, WS_OVERLAPPED,
    };

    use super::EndHooks;

    static HOOKS: OnceLock<EndHooks> = OnceLock::new();

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub(super) fn boot_id() -> String {
        // SAFETY: plain Win32 call without arguments.
        let ticks = unsafe { GetTickCount64() };
        let boot_ms = tp_ipc::util::now_ms().saturating_sub(ticks);
        format!("w{}", boot_ms / 10_000)
    }

    pub(super) fn install(h: EndHooks) {
        if HOOKS.set(h).is_err() {
            return;
        }
        // Best effort (§5.1): without the window, a shutdown is labelled "crash" and still restored.
        let _ = std::thread::Builder::new()
            .name("tp-ptyd-endsession".into())
            .spawn(run);
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        let close_app = (lp.0 as usize as u32) & ENDSESSION_CLOSEAPP != 0;
        match msg {
            WM_QUERYENDSESSION => {
                if !close_app {
                    if let Some(h) = HOOKS.get() {
                        super::run_guarded(h.query.as_ref());
                    }
                }
                LRESULT(1)
            }
            WM_ENDSESSION => {
                if let Some(h) = HOOKS.get() {
                    if wp.0 == 0 {
                        super::run_guarded(h.cancel.as_ref());
                    } else if !close_app {
                        let reason = wide("Saving terminals");
                        // SAFETY: `hwnd` is our window; `reason` outlives the call.
                        let _ = unsafe { ShutdownBlockReasonCreate(hwnd, PCWSTR(reason.as_ptr())) };
                        super::run_guarded(h.end.as_ref());
                        // SAFETY: as above.
                        let _ = unsafe { ShutdownBlockReasonDestroy(hwnd) };
                    }
                }
                LRESULT(0)
            }
            // SAFETY: the default handling of every other message, with the arguments we got.
            _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
        }
    }

    /// A hidden top-level window (never shown; a message-only window gets no broadcasts) and a
    /// message loop on this thread.
    fn run() {
        let class = wide("TermPocketPtydEnd");
        // SAFETY: plain Win32 calls on this thread; the strings outlive the window class and the
        // window, which live as long as the process.
        unsafe {
            let Ok(module) = GetModuleHandleW(PCWSTR::null()) else {
                return;
            };
            let hinst = HINSTANCE(module.0);
            let mut wc: WNDCLASSW = std::mem::zeroed();
            wc.lpfnWndProc = Some(wndproc);
            wc.hInstance = hinst;
            wc.lpszClassName = PCWSTR(class.as_ptr());
            if RegisterClassW(&wc) == 0 {
                return;
            }
            let window = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                PCWSTR(class.as_ptr()),
                PCWSTR(class.as_ptr()),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinst),
                None,
            );
            if window.is_err() {
                return;
            }
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod os {
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::sync::OnceLock;

    use super::EndHooks;

    static HOOKS: OnceLock<EndHooks> = OnceLock::new();
    /// Write end of the self-pipe the SIGTERM handler writes one byte to.
    static TERM_FD: AtomicI32 = AtomicI32::new(-1);

    pub(super) fn boot_id() -> String {
        let mut mib = [libc::CTL_KERN, libc::KERN_BOOTTIME];
        // SAFETY: timeval is plain data; all-zero is a valid value.
        let mut tv: libc::timeval = unsafe { std::mem::zeroed() };
        let mut size = std::mem::size_of::<libc::timeval>();
        let tv_ptr: *mut libc::timeval = &mut tv;
        // SAFETY: the buffer is `size` bytes of our own memory.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                2,
                tv_ptr.cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return "m0".into();
        }
        format!("m{}", tv.tv_sec)
    }

    extern "C" fn on_term(_sig: libc::c_int) {
        let fd = TERM_FD.load(Ordering::Relaxed);
        if fd >= 0 {
            let b = [1u8];
            // SAFETY: write(2) is async-signal-safe; `b` is a valid one-byte buffer.
            let _ = unsafe { libc::write(fd, b.as_ptr().cast(), 1) };
        }
    }

    pub(super) fn install(h: EndHooks) {
        if HOOKS.set(h).is_err() {
            return;
        }
        let mut fds: [libc::c_int; 2] = [-1; 2];
        // SAFETY: `fds` holds two ints for pipe(2).
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return;
        }
        let [read_fd, write_fd] = fds;
        for fd in fds {
            // SAFETY: plain fcntl on our own fds (never inherited by shells).
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        TERM_FD.store(write_fd, Ordering::Relaxed);
        let spawned = std::thread::Builder::new()
            .name("tp-ptyd-sigterm".into())
            .spawn(move || {
                let mut b = [0u8; 1];
                loop {
                    // SAFETY: reading one byte into our own buffer.
                    let n = unsafe { libc::read(read_fd, b.as_mut_ptr().cast(), 1) };
                    if n == 1 {
                        break;
                    }
                    if n == 0 {
                        return;
                    }
                }
                if let Some(h) = HOOKS.get() {
                    super::run_guarded(h.query.as_ref());
                    super::run_guarded(h.end.as_ref());
                }
                std::process::exit(0);
            });
        if spawned.is_err() {
            return;
        }
        // SAFETY: sigaction is plain data; the handler only calls write(2).
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_term as extern "C" fn(libc::c_int) as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            sa.sa_flags = libc::SA_RESTART;
            libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod os {
    use super::EndHooks;

    pub(super) fn boot_id() -> String {
        "x0".into()
    }

    pub(super) fn install(_h: EndHooks) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_boot_tolerance() {
        // Windows ids count 10 s units: 9 units = 90 s apart → same boot.
        assert!(same_boot("w176639000", "w176639009"));
        assert!(!same_boot("w176639000", "w176639013"));
        assert!(same_boot("m1766390000", "m1766390090"));
        assert!(!same_boot("m1766390000", "m1766390121"));
        assert!(!same_boot("m1766390000", "w176639000"));
        // Test ids (--test-boot-id) compare as text.
        assert!(same_boot("b1", "b1"));
        assert!(!same_boot("b1", "b2"));
    }

    #[test]
    fn boot_id_is_stable_within_a_run() {
        let a = boot_id();
        let b = boot_id();
        assert!(same_boot(&a, &b), "{a} {b}");
        if cfg!(windows) {
            assert!(a.starts_with('w'));
        }
        if cfg!(target_os = "macos") {
            assert!(a.starts_with('m') && a != "m0");
        }
    }
}
