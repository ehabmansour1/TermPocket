//! Windows PTY: ConPTY (§4.4). Two anonymous pipes, `CreatePseudoConsole`, and
//! `CreateProcessW` with `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE`, no inherited handles and a
//! Unicode environment block. On exit, `ClosePseudoConsole` runs on its own thread while the
//! reader drains to EOF (Windows 10 blocks it until the output pipe is empty).
//!
//! The ConPTY comes from `conpty.dll` + `OpenConsole.exe` next to ptyd (or in its `conpty`
//! subfolder) when they are there: node-pty's build of the Windows Terminal ConPTY, as VS Code
//! uses. The one built into Windows 10 drops SGR 2 (faint: Claude Code's grey placeholder shows
//! bright white) and hides the cursor with `CSI 25 l`. Without the files, when they do not load
//! or when `CreatePseudoConsole` fails there, Windows' own ConPTY is used
//! (`TERMPOCKET_CONPTY=inbox` forces it). The bundled one asks the terminal for its attributes
//! (DA1) before any output and holds the output until the answer (or 3 s): [`Handshake`]
//! answers that query itself.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::ffi::c_void;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use tp_ipc::util::lock;
use windows::core::{HRESULT, PCSTR, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Console::{
    ClosePseudoConsole, CreatePseudoConsole, ResizePseudoConsole, COORD, HPCON,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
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
/// `TERMPOCKET_CONPTY=inbox`: every new terminal on the ConPTY built into Windows.
const CONPTY_ENV: &str = "TERMPOCKET_CONPTY";
/// The bundled ConPTY's start-up query (DA1) and ptyd's answer: xterm.js's (a VT100 with
/// advanced video), what VS Code's terminal answers.
const DA1_QUERY: &[u8] = b"\x1b[c";
const DA1_REPLY: &[u8] = b"\x1b[?1;2c";
/// What takes the query's place in the output: the cursor is visible, as in any fresh terminal.
/// A raw replay of the session then holds a DECTCEM even when the program never sets one, so a
/// client does not take it for a Windows 10 ring painted with the cursor hidden (that ConPTY ends
/// every frame with `CSI ? 25 h`; this one does not).
const CURSOR_SHOWN: &[u8] = b"\x1b[?25h";
/// The start-up query is looked for in this many bytes of output at most.
const HANDSHAKE_SCAN: usize = 256;

// ------------------------------------------------------------------------------------------------
// The bundled ConPTY (conpty.dll)
// ------------------------------------------------------------------------------------------------

type RawFn = unsafe extern "system" fn() -> isize;
type CreateFn = unsafe extern "system" fn(COORD, HANDLE, HANDLE, u32, *mut HPCON) -> HRESULT;
type ResizeFn = unsafe extern "system" fn(HPCON, COORD) -> HRESULT;
type CloseFn = unsafe extern "system" fn(HPCON);

/// The exports of the bundled `conpty.dll` (same signatures as kernel32's).
#[derive(Clone, Copy)]
struct Bundled {
    create: CreateFn,
    resize: ResizeFn,
    close: CloseFn,
}

static BUNDLED: OnceLock<Option<Bundled>> = OnceLock::new();

/// The bundled ConPTY, loaded once (None: Windows' own).
fn bundled() -> Option<Bundled> {
    *BUNDLED.get_or_init(load_bundled)
}

fn load_bundled() -> Option<Bundled> {
    let forced = std::env::var(CONPTY_ENV).unwrap_or_default();
    if forced.eq_ignore_ascii_case("inbox") {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let dir = bundled_dir(exe.parent()?)?;
    let dll = wide(&dir.join("conpty.dll").to_string_lossy());
    // SAFETY: a NUL-terminated path; the library stays loaded for the life of the process.
    let module = unsafe { LoadLibraryW(PCWSTR(dll.as_ptr())) }.ok()?;
    // SAFETY: NUL-terminated names; each export has the signature of the kernel32 function of
    // the same name without the `Conpty` prefix (Windows Terminal's conpty.dll).
    unsafe {
        let create = GetProcAddress(module, name(b"ConptyCreatePseudoConsole\0"))?;
        let resize = GetProcAddress(module, name(b"ConptyResizePseudoConsole\0"))?;
        let close = GetProcAddress(module, name(b"ConptyClosePseudoConsole\0"))?;
        Some(Bundled {
            create: std::mem::transmute::<RawFn, CreateFn>(create),
            resize: std::mem::transmute::<RawFn, ResizeFn>(resize),
            close: std::mem::transmute::<RawFn, CloseFn>(close),
        })
    }
}

fn name(n: &'static [u8]) -> PCSTR {
    PCSTR(n.as_ptr())
}

/// The folder with `conpty.dll` and `OpenConsole.exe`: ptyd's own, or its `conpty` subfolder.
fn bundled_dir(exe_dir: &Path) -> Option<PathBuf> {
    let sub = exe_dir.join("conpty");
    if has_conpty(exe_dir) {
        Some(exe_dir.to_path_buf())
    } else if has_conpty(&sub) {
        Some(sub)
    } else {
        None
    }
}

fn has_conpty(dir: &Path) -> bool {
    dir.join("conpty.dll").is_file() && dir.join("OpenConsole.exe").is_file()
}

/// A pseudo console from the bundled ConPTY, else (none, or it failed) from Windows.
fn create_console(
    size: COORD,
    input: HANDLE,
    output: HANDLE,
) -> Result<(HPCON, Option<Bundled>), String> {
    if let Some(api) = bundled() {
        let mut hpc = HPCON(0);
        // SAFETY: valid pipe handles and a pointer to a local; ConPTY duplicates what it keeps.
        let hr = unsafe { (api.create)(size, input, output, 0, &mut hpc) };
        if hr.is_ok() {
            return Ok((hpc, Some(api)));
        }
    }
    // SAFETY: as above.
    let hpc = unsafe { CreatePseudoConsole(size, input, output, 0) }.map_err(|e| e.message())?;
    Ok((hpc, None))
}

fn close_console(api: Option<Bundled>, h: isize) {
    // SAFETY: the caller took the handle out of its mutex, so it is closed once, by the
    // ConPTY that created it.
    unsafe {
        match api {
            Some(api) => (api.close)(HPCON(h)),
            None => ClosePseudoConsole(HPCON(h)),
        }
    }
}

/// The input pipe, shared by the input queue and the [`Handshake`] answer.
struct PipeIn(Arc<File>);

impl Write for PipeIn {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        (&*self.0).write(b)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self.0).flush()
    }
}

/// The output of a bundled ConPTY: its start-up DA1 query (within the first
/// [`HANDSHAKE_SCAN`] bytes) is answered at once, as a terminal, and replaced by [`CURSOR_SHOWN`],
/// so no viewer, replay or VT model answers it again (ConPTY would hand a second answer to the
/// shell as typed text). Everything else passes unchanged.
struct Handshake<R, W> {
    inner: R,
    /// The input pipe, until the query was answered (or not found).
    reply: Option<W>,
    /// Output for the caller's next reads.
    ready: Vec<u8>,
    /// A trailing prefix of the query, held until the next chunk.
    carry: Vec<u8>,
    seen: usize,
}

impl<R: Read, W: Write> Handshake<R, W> {
    fn new(inner: R, reply: W) -> Handshake<R, W> {
        Handshake {
            inner,
            reply: Some(reply),
            ready: Vec::new(),
            carry: Vec::new(),
            seen: 0,
        }
    }

    fn scan(&mut self, chunk: &[u8]) {
        let mut data = std::mem::take(&mut self.carry);
        data.extend_from_slice(chunk);
        self.seen += chunk.len();
        if let Some(at) = query_at(&data) {
            if let Some(mut w) = self.reply.take() {
                let _ = w.write_all(DA1_REPLY).and_then(|()| w.flush());
            }
            let rest = data.split_off(at + DA1_QUERY.len());
            data.truncate(at);
            data.extend_from_slice(CURSOR_SHOWN);
            data.extend_from_slice(&rest);
        } else if self.seen >= HANDSHAKE_SCAN {
            self.reply = None;
        } else {
            let keep = data.len() - query_prefix(&data);
            self.carry = data.split_off(keep);
        }
        self.ready.extend_from_slice(&data);
    }
}

impl<R: Read, W: Write> Read for Handshake<R, W> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if !self.ready.is_empty() {
                let n = buf.len().min(self.ready.len());
                buf[..n].copy_from_slice(&self.ready[..n]);
                self.ready.drain(..n);
                return Ok(n);
            }
            if self.reply.is_none() {
                if self.carry.is_empty() {
                    return self.inner.read(buf);
                }
                self.ready = std::mem::take(&mut self.carry);
                continue;
            }
            let mut chunk = vec![0u8; buf.len()];
            let n = self.inner.read(&mut chunk)?;
            if n == 0 {
                // EOF before the query: what is held goes out, then EOF.
                self.reply = None;
                if self.carry.is_empty() {
                    return Ok(0);
                }
                continue;
            }
            self.scan(chunk.get(..n).unwrap_or_default());
        }
    }
}

fn query_at(data: &[u8]) -> Option<usize> {
    let n = DA1_QUERY.len();
    data.windows(n).position(|w| w == DA1_QUERY)
}

/// The length of the longest proper prefix of the query that ends `data`.
fn query_prefix(data: &[u8]) -> usize {
    (1..DA1_QUERY.len())
        .rev()
        .find(|&n| data.ends_with(&DA1_QUERY[..n]))
        .unwrap_or(0)
}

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

/// The pseudo console, closed once (by the exit watcher, or when dropped), and the ConPTY that
/// made it (None: Windows' own).
struct Console {
    handle: Mutex<Option<isize>>,
    api: Option<Bundled>,
}

impl Console {
    fn close_async(&self) {
        let Some(h) = lock(&self.handle).take() else {
            return;
        };
        let api = self.api;
        let closer = std::thread::Builder::new()
            .name("tp-ptyd-conclose".into())
            .spawn(move || close_console(api, h));
        if closer.is_err() {
            // Inline when no thread can be started.
            close_console(api, h);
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
        let g = lock(&self.console.handle);
        let Some(h) = *g else {
            return Ok(());
        };
        let size = coord(cols, rows);
        // SAFETY: the console is open while its handle is in the mutex (held here).
        let done = unsafe {
            match self.console.api {
                Some(api) => (api.resize)(HPCON(h), size).ok(),
                None => ResizePseudoConsole(HPCON(h), size),
            }
        };
        done.map_err(|e| e.message())
    }

    fn conpty(&self) -> Option<&'static str> {
        let kind = match self.console.api {
            Some(_) => "bundled",
            None => "inbox",
        };
        Some(kind)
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
    let size = coord(req.cols, req.rows);
    let (hpc, api) = create_console(size, in_r.get(), out_w.get())?;
    let console = Arc::new(Console {
        handle: Mutex::new(Some(hpc.0)),
        api,
    });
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
    let writer = Arc::new(unsafe { File::from_raw_handle(in_w.get().0) });
    std::mem::forget(out_r);
    std::mem::forget(in_w);
    let reader: Box<dyn Read + Send> = if api.is_some() {
        Box::new(Handshake::new(reader, PipeIn(Arc::clone(&writer))))
    } else {
        Box::new(reader)
    };
    let wait_process = Arc::clone(&process);
    let wait_console = Arc::clone(&console);
    Ok(PtyParts {
        proc: Box::new(WinPty {
            pid: pi.dwProcessId,
            process,
            console,
        }),
        reader,
        writer: Box::new(PipeIn(writer)),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// Output in the given chunks, at most one per read.
    struct Chunks(Vec<&'static [u8]>);

    impl Read for Chunks {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let Some(c) = self.0.first_mut() else {
                return Ok(0);
            };
            let all: &'static [u8] = std::mem::take(c);
            let n = all.len().min(buf.len());
            buf[..n].copy_from_slice(&all[..n]);
            *c = &all[n..];
            if c.is_empty() {
                self.0.remove(0);
            }
            Ok(n)
        }
    }

    #[derive(Clone, Default)]
    struct Sent(Rc<RefCell<Vec<u8>>>);

    impl Write for Sent {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(b);
            Ok(b.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// (output as read, what was written to the input pipe)
    fn run(chunks: &[&'static [u8]]) -> (Vec<u8>, Vec<u8>) {
        let sent = Sent::default();
        let mut h = Handshake::new(Chunks(chunks.to_vec()), sent.clone());
        let mut out = Vec::new();
        h.read_to_end(&mut out).unwrap();
        let replies = sent.0.borrow().clone();
        (out, replies)
    }

    #[test]
    fn startup_query_is_answered_and_replaced() {
        let start: &[u8] = b"\x1b[c\x1b[?1004h\x1b[?9001h";
        let (out, sent) = run(&[b"\x1b[1t", start, b"A\x1b[2mB"]);
        assert_eq!(out, b"\x1b[1t\x1b[?25h\x1b[?1004h\x1b[?9001hA\x1b[2mB");
        assert_eq!(sent, DA1_REPLY);
    }

    #[test]
    fn query_split_across_reads() {
        let (out, sent) = run(&[b"\x1b[1t\x1b", b"[", b"c", b" then \x1b[c"]);
        // Only the first query is the handshake; a program's later one goes to the viewers.
        assert_eq!(out, b"\x1b[1t\x1b[?25h then \x1b[c");
        assert_eq!(sent, DA1_REPLY);
    }

    #[test]
    fn no_query_no_answer() {
        let text: &'static [u8] = &[b'x'; HANDSHAKE_SCAN];
        let (out, sent) = run(&[text, b"\x1b[c\x1b"]);
        assert_eq!(out.len(), HANDSHAKE_SCAN + 4);
        assert!(out.ends_with(b"\x1b[c\x1b"));
        assert!(sent.is_empty());
        let (out, sent) = run(&[b"ab\x1b["]);
        assert_eq!(out, b"ab\x1b[");
        assert!(sent.is_empty());
    }

    #[test]
    fn query_prefixes() {
        assert_eq!(query_prefix(b"abc"), 0);
        assert_eq!(query_prefix(b"a\x1b"), 1);
        assert_eq!(query_prefix(b"a\x1b["), 2);
        assert_eq!(query_at(b"x\x1b[c"), Some(1));
        assert_eq!(query_at(b"\x1b[0c"), None);
    }
}
