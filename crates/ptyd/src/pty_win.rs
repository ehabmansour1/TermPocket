//! Windows PTY: ConPTY (§4.4). Two anonymous pipes, `CreatePseudoConsole`, and
//! `CreateProcessW` with `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE`, no inherited handles and a
//! Unicode environment block. On exit, `ClosePseudoConsole` runs on its own thread while the
//! reader drains to EOF (Windows 10 blocks it until the output pipe is empty).
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::ffi::c_void;
use std::fs::File;
use std::io::Read;
use std::os::windows::io::FromRawHandle;
use std::path::Path;
use std::sync::{Arc, Mutex};

use tp_ipc::util::lock;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Console::{
    ClosePseudoConsole, CreatePseudoConsole, ResizePseudoConsole, COORD, HPCON,
};
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
    InitializeProcThreadAttributeList, OpenProcess, TerminateProcess, UpdateProcThreadAttribute,
    WaitForSingleObject, CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT, INFINITE,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, PROCESS_TERMINATE,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, STARTF_USESTDHANDLES, STARTUPINFOEXW,
};

use crate::session::{PtyParts, PtyProc, PtyReq};
use crate::shell::{args_to_command_line, env_block};

/// `IMAGE_SUBSYSTEM_WINDOWS_GUI`.
const SUBSYSTEM_GUI: u16 = 2;
/// The exit code a killed console process reports: `STATUS_CONTROL_C_EXIT`, what node-pty's
/// kill (closing the console) gives a shell, so a v1 `exit` after `kill` is the same
/// `-1073741510` as from the Node host.
const KILLED_EXIT_CODE: u32 = 0xC000_013A;

/// An owned handle (stored as an integer: `HANDLE` is not `Send`).
struct Owned(usize);

impl Owned {
    fn new(h: HANDLE) -> Owned {
        Owned(h.0 as usize)
    }

    fn get(&self) -> HANDLE {
        HANDLE(self.0 as *mut c_void)
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        if self.0 != 0 {
            // SAFETY: a handle this struct owns, closed once.
            unsafe {
                let _ = CloseHandle(self.get());
            }
        }
    }
}

/// The pseudo console, closed once (by the exit watcher, or when dropped).
struct Console(Mutex<Option<isize>>);

impl Console {
    fn close_async(&self) {
        let Some(h) = lock(&self.0).take() else {
            return;
        };
        let closer = std::thread::Builder::new()
            .name("tp-ptyd-conclose".into())
            .spawn(move || {
                // SAFETY: the console handle is taken out of the mutex, so it is closed once.
                unsafe { ClosePseudoConsole(HPCON(h)) }
            });
        if closer.is_err() {
            // SAFETY: as above; inline when no thread can be started.
            unsafe { ClosePseudoConsole(HPCON(h)) }
        }
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        self.close_async();
    }
}

struct WinPty {
    pid: u32,
    process: Arc<Owned>,
    console: Arc<Console>,
}

fn coord(cols: u16, rows: u16) -> COORD {
    COORD {
        X: i16::try_from(cols).unwrap_or(i16::MAX),
        Y: i16::try_from(rows).unwrap_or(i16::MAX),
    }
}

impl PtyProc for WinPty {
    fn pid(&self) -> Option<u32> {
        Some(self.pid)
    }

    fn resize(&self, cols: u16, rows: u16) -> Result<(), String> {
        let g = lock(&self.console.0);
        let Some(h) = *g else {
            return Ok(());
        };
        // SAFETY: the console is open while its handle is in the mutex (held here).
        unsafe { ResizePseudoConsole(HPCON(h), coord(cols, rows)) }.map_err(|e| e.message())
    }

    /// §4.5: the console's processes from the `conlist` helper, else the shell and its
    /// descendants (skipping GUI programs); then the shell itself.
    fn kill(&self, exe: &Path) {
        let own = std::process::id();
        match crate::procs::console_list(exe, self.pid) {
            Some(pids) => {
                for p in pids.into_iter().filter(|p| *p != own) {
                    terminate(p);
                }
            }
            None => {
                if let Ok(table) = crate::procs::snapshot() {
                    for p in table.descendants(self.pid) {
                        if p.pid != own && !is_gui(p.pid) {
                            terminate(p.pid);
                        }
                    }
                }
            }
        }
        // SAFETY: our process handle, open while `self` lives.
        unsafe {
            let _ = TerminateProcess(self.process.get(), KILLED_EXIT_CODE);
        }
    }
}

fn terminate(pid: u32) {
    // SAFETY: OpenProcess/TerminateProcess/CloseHandle on a handle we open and close here.
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, pid) {
            let _ = TerminateProcess(h, KILLED_EXIT_CODE);
            let _ = CloseHandle(h);
        }
    }
}

/// Is the image of `pid` a GUI-subsystem program (PE optional header `Subsystem == 2`)?
fn is_gui(pid: u32) -> bool {
    let Some(path) = tp_ipc::util::process_image(pid) else {
        return false;
    };
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut head = vec![0u8; 4096];
    let n = f.read(&mut head).unwrap_or(0);
    let head = head.get(..n).unwrap_or_default();
    let pe = head
        .get(0x3c..0x40)
        .and_then(|b| <[u8; 4]>::try_from(b).ok())
        .map(u32::from_le_bytes)
        .and_then(|v| usize::try_from(v).ok());
    // Signature (4) + COFF header (20) + Subsystem at offset 68 of the optional header.
    let sub = pe
        .and_then(|at| head.get(at + 92..at + 94))
        .and_then(|b| <[u8; 2]>::try_from(b).ok())
        .map(u16::from_le_bytes);
    sub == Some(SUBSYSTEM_GUI)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn pipe() -> Result<(Owned, Owned), String> {
    let mut r = HANDLE::default();
    let mut w = HANDLE::default();
    // SAFETY: CreatePipe writes two handles that we own from here on.
    unsafe { CreatePipe(&mut r, &mut w, None, 0) }.map_err(|e| e.message())?;
    Ok((Owned::new(r), Owned::new(w)))
}

/// Starts `req` in a new pseudo console.
pub(crate) fn spawn(req: &PtyReq) -> Result<PtyParts, String> {
    let (in_r, in_w) = pipe()?;
    let (out_r, out_w) = pipe()?;
    // SAFETY: the pipe handles are valid; ConPTY duplicates the ends it keeps.
    let hpc = unsafe { CreatePseudoConsole(coord(req.cols, req.rows), in_r.get(), out_w.get(), 0) }
        .map_err(|e| e.message())?;
    let console = Arc::new(Console(Mutex::new(Some(hpc.0))));
    // ConPTY holds its own copies now; ours would keep the pipes open forever.
    drop(in_r);
    drop(out_w);

    // The attribute list (8-byte aligned storage).
    let mut size = 0usize;
    // SAFETY: the size query; failure with ERROR_INSUFFICIENT_BUFFER is expected.
    let _ = unsafe { InitializeProcThreadAttributeList(None, 1, None, &mut size) };
    let mut storage = vec![0u64; size.div_ceil(8).max(1)];
    let list = LPPROC_THREAD_ATTRIBUTE_LIST(storage.as_mut_ptr().cast());
    // SAFETY: `storage` holds at least `size` bytes and outlives the list's use below.
    unsafe { InitializeProcThreadAttributeList(Some(list), 1, None, &mut size) }
        .map_err(|e| e.message())?;
    // SAFETY: the pseudo console attribute takes the HPCON value itself.
    let updated = unsafe {
        UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
            Some(hpc.0 as *const c_void),
            std::mem::size_of::<HPCON>(),
            None,
            None,
        )
    };
    if let Err(e) = updated {
        // SAFETY: the list was initialized above.
        unsafe { DeleteProcThreadAttributeList(list) };
        return Err(e.message());
    }
    let mut si = STARTUPINFOEXW::default();
    si.StartupInfo.cb = u32::try_from(std::mem::size_of::<STARTUPINFOEXW>()).unwrap_or(0);
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.lpAttributeList = list;
    let mut cmd = wide(&args_to_command_line(&req.file, &req.args));
    let cwd = wide(&req.cwd);
    let env = env_block(&req.env);
    let mut pi = PROCESS_INFORMATION::default();
    // SAFETY: every buffer (command line, cwd, environment, startup info) outlives the call;
    // the command line buffer is mutable as CreateProcessW requires.
    let created = unsafe {
        CreateProcessW(
            PCWSTR::null(),
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            false,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
            Some(env.as_ptr().cast()),
            PCWSTR(cwd.as_ptr()),
            &si.StartupInfo,
            &mut pi,
        )
    };
    // SAFETY: the list was initialized above and is no longer needed.
    unsafe { DeleteProcThreadAttributeList(list) };
    drop(storage);
    if let Err(e) = created {
        let msg = e.message();
        return Err(if msg.is_empty() { e.to_string() } else { msg });
    }
    drop(Owned::new(pi.hThread));
    let process = Arc::new(Owned::new(pi.hProcess));
    // SAFETY: the pipe ends are ours; each File owns one from here on (std maps a broken pipe
    // to EOF on read).
    let reader = unsafe { File::from_raw_handle(out_r.get().0) };
    let writer = unsafe { File::from_raw_handle(in_w.get().0) };
    std::mem::forget(out_r);
    std::mem::forget(in_w);
    let wait_process = Arc::clone(&process);
    let wait_console = Arc::clone(&console);
    Ok(PtyParts {
        proc: Box::new(WinPty {
            pid: pi.dwProcessId,
            process,
            console,
        }),
        reader: Box::new(reader),
        writer: Box::new(writer),
        wait: Box::new(move || {
            let mut code = 0u32;
            // SAFETY: the process handle stays open while `wait_process` lives.
            let ok = unsafe {
                let _ = WaitForSingleObject(wait_process.get(), INFINITE);
                GetExitCodeProcess(wait_process.get(), &mut code).is_ok()
            };
            // The reader drains while the console closes on its own thread.
            wait_console.close_async();
            (ok.then_some(code as i32), None)
        }),
    })
}
