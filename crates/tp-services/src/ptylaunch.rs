//! Starting a terminal host (termpocket-ptyd, or the Node ptyhost as the fallback) so that it
//! outlives the app: outside every job object and without a console.
//!
//! Windows, in order: `CreateProcessW` detached and suspended (a child that landed in a job anyway
//! is terminated before it ran a single instruction, and the next method is tried); the same with
//! `CREATE_BREAKAWAY_FROM_JOB` when the host itself runs in a job; WMI `Win32_Process.Create` over
//! COM (the process is created by the WMI service); last, PowerShell's CIM cmdlets, the path the
//! Node agent has always used. Never `CREATE_NEW_PROCESS_GROUP`: it disables Ctrl+C, and the
//! shells would inherit that. macOS: `posix_spawn` in a new session, every descriptor closed, the
//! signal mask cleared and SIGPIPE/SIGHUP back to their defaults. Everything is passed in argv;
//! the environment carries nothing.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use crate::util::lock;

/// How a terminal host was started.
pub(crate) struct Launched {
    pub pid: u32,
    /// "createprocess", "breakaway", "wmi", "cim", "posix_spawn" or "child".
    pub method: &'static str,
    /// The new process is in a job object (Windows; WMI and CIM results are accepted anyway).
    pub in_job: bool,
    /// The new process runs in the host's logon session (Windows; always true elsewhere).
    pub same_session: bool,
    /// Its exit code, once it has exited, where the host can learn it.
    pub exit: ExitWatch,
}

/// The exit code of a launched process, filled in by a waiter thread.
#[derive(Clone, Default)]
pub(crate) struct ExitWatch(Arc<Mutex<Option<i64>>>);

impl ExitWatch {
    /// The exit code, or `None` while it runs (or when it cannot be known).
    pub(crate) fn code(&self) -> Option<i64> {
        *lock(&self.0)
    }

    fn set(&self, code: i64) {
        *lock(&self.0) = Some(code);
    }
}

// Windows: `exe args` detached, outside every job (see the module comment).
#[cfg(windows)]
pub(crate) use win::launch as launch_detached;

/// Starts `exe args` in a new session (`posix_spawn`); the host chdirs to the home folder itself.
#[cfg(target_os = "macos")]
pub(crate) fn launch_detached(
    exe: &Path,
    args: &[String],
    _cwd: &Path,
) -> Result<Launched, String> {
    mac::launch(exe, args)
}

#[cfg(not(any(windows, target_os = "macos")))]
pub(crate) fn launch_detached(
    _exe: &Path,
    _args: &[String],
    _cwd: &Path,
) -> Result<Launched, String> {
    let why = "starting a detached terminal host is not supported on this system";
    Err(why.to_string())
}

/// A plain child process (tp-door with `TERMPOCKET_PTYD_SPAWN=child`: the tests clean up after
/// themselves). Never used by the app.
pub(crate) fn launch_child(exe: &Path, args: &[String], cwd: &Path) -> Result<Launched, String> {
    let mut cmd = Command::new(exe);
    cmd.args(args).current_dir(cwd);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::null());
    cmd.stderr(Stdio::null());
    no_window(&mut cmd);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => return Err(format!("could not start {}: {e}", exe.display())),
    };
    let pid = child.id();
    let exit = ExitWatch::default();
    let watch = exit.clone();
    let waiter = std::thread::Builder::new()
        .name("tp-ptyd-wait".to_string())
        .spawn(move || {
            if let Ok(status) = child.wait() {
                watch.set(status.code().map_or(-1, i64::from));
            }
        });
    // Without the waiter the exit code stays unknown; the process runs regardless.
    drop(waiter);
    Ok(Launched {
        pid,
        method: "child",
        in_job: false,
        same_session: true,
        exit,
    })
}

#[cfg(windows)]
fn no_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn no_window(_cmd: &mut Command) {}

/// One argument quoted for a Windows command line (CommandLineToArgvW rules), as
/// `ptyhostClient.js` `quoteWinArg` does: quoted only when empty or when it holds white space or
/// a `"`; backslashes are doubled only before a quote.
#[cfg(any(windows, test))]
pub(crate) fn quote_win_arg(arg: &str) -> String {
    let plain = !arg.is_empty() && !arg.chars().any(|c| c.is_whitespace() || c == '"');
    if plain {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for c in arg.chars() {
        if c == '\\' {
            backslashes += 1;
            continue;
        }
        if c == '"' {
            out.push_str(&"\\".repeat(backslashes * 2 + 1));
        } else {
            out.push_str(&"\\".repeat(backslashes));
        }
        out.push(c);
        backslashes = 0;
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

/// `"<exe>" args…`, each part quoted with [`quote_win_arg`].
#[cfg(any(windows, test))]
pub(crate) fn command_line(exe: &Path, args: &[String]) -> String {
    let exe = exe.to_string_lossy();
    let mut parts = vec![quote_win_arg(&exe)];
    parts.extend(args.iter().map(|a| quote_win_arg(a)));
    parts.join(" ")
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::io::Read;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use windows::core::{w, IUnknown, Interface, BOOL, BSTR, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoSetProxyBlanket, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE,
    };
    use windows::Win32::System::JobObjects::IsProcessInJob;
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows::Win32::System::Rpc::{RPC_C_AUTHN_WINNT, RPC_C_AUTHZ_NONE};
    use windows::Win32::System::Threading::{
        CreateProcessW, GetCurrentProcess, GetExitCodeProcess, OpenProcess, ResumeThread,
        TerminateProcess, CREATE_BREAKAWAY_FROM_JOB, CREATE_DEFAULT_ERROR_MODE, CREATE_SUSPENDED,
        CREATE_UNICODE_ENVIRONMENT, DETACHED_PROCESS, PROCESS_INFORMATION,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, STARTUPINFOW,
    };
    use windows::Win32::System::Variant::VARIANT;
    use windows::Win32::System::Wmi::{
        IWbemClassObject, IWbemContext, IWbemLocator, IWbemServices, WbemLocator,
    };

    use super::{command_line, ExitWatch, Launched};

    /// `Win32_ProcessStartup.CreateFlags`: DETACHED_PROCESS | CREATE_DEFAULT_ERROR_MODE.
    const WMI_CREATE_FLAGS: i32 = 0x0400_0008;
    /// powershell.exe without a console window.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    /// How long WMI and the PowerShell path may take.
    const SLOW_PATH: Duration = Duration::from_secs(20);
    /// The proven path of the Node agent (ptyhostClient.js), with the command line in the
    /// environment of PowerShell (never in the script, so no quoting of user paths).
    const CIM_SCRIPT: &str = "$ErrorActionPreference='Stop'; \
        $si = New-CimInstance -ClassName Win32_ProcessStartup -ClientOnly -Property \
        @{ ShowWindow = [uint16]0; CreateFlags = [uint32]8 }; \
        $r = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments \
        @{ CommandLine = $env:TERMPOCKET_PTYHOST_CMD; CurrentDirectory = $env:USERPROFILE; \
        ProcessStartupInformation = $si }; \
        if ($r.ReturnValue -ne 0) { throw ('Win32_Process.Create returned ' + $r.ReturnValue) }; \
        [Console]::Out.Write($r.ProcessId)";

    pub(crate) fn launch(exe: &Path, args: &[String], cwd: &Path) -> Result<Launched, String> {
        let line = command_line(exe, args);
        // SAFETY: the pseudo handle of this process needs no closing.
        let host_in_job = in_job(unsafe { GetCurrentProcess() });
        let mut why = Vec::new();
        // Breaking away is tried only when this process runs in a job itself.
        let tries: &[bool] = if host_in_job {
            &[false, true]
        } else {
            &[false]
        };
        for &breakaway in tries {
            match create(&line, cwd, breakaway) {
                Ok(Some(launched)) => return Ok(launched),
                Ok(None) => why.push("the new process landed in a job".to_string()),
                Err(e) => why.push(e),
            }
        }
        let dir = cwd.to_string_lossy().into_owned();
        match on_thread(&line, &dir) {
            Ok(pid) => return Ok(accepted(pid, "wmi")),
            Err(e) => why.push(format!("WMI: {e}")),
        }
        match cim_create(&line) {
            Ok(pid) => return Ok(accepted(pid, "cim")),
            Err(e) => why.push(format!("PowerShell: {e}")),
        }
        Err(why.join("; "))
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Methods 1 and 2: created suspended; resumed only when it is outside every job.
    fn create(line: &str, cwd: &Path, breakaway: bool) -> Result<Option<Launched>, String> {
        let mut flags = DETACHED_PROCESS
            | CREATE_SUSPENDED
            | CREATE_UNICODE_ENVIRONMENT
            | CREATE_DEFAULT_ERROR_MODE;
        let mut method = "createprocess";
        if breakaway {
            flags |= CREATE_BREAKAWAY_FROM_JOB;
            method = "breakaway";
        }
        let mut cmd = wide(line);
        let dir = wide(&cwd.to_string_lossy());
        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            ..Default::default()
        };
        let mut info = PROCESS_INFORMATION::default();
        // SAFETY: `cmd` is a mutable NUL-terminated buffer and `dir` a NUL-terminated string,
        // both alive for the call; `startup` and `info` are valid structs.
        let created = unsafe {
            CreateProcessW(
                PCWSTR::null(),
                Some(PWSTR(cmd.as_mut_ptr())),
                None,
                None,
                false,
                flags,
                None,
                PCWSTR(dir.as_ptr()),
                &startup,
                &mut info,
            )
        };
        if let Err(e) = created {
            return Err(format!("CreateProcessW ({method}): {e}"));
        }
        let pid = info.dwProcessId;
        if in_job(info.hProcess) {
            // SAFETY: the handles come from CreateProcessW; the process never ran.
            unsafe {
                let _ = TerminateProcess(info.hProcess, 1);
                let _ = CloseHandle(info.hThread);
                let _ = CloseHandle(info.hProcess);
            }
            return Ok(None);
        }
        // SAFETY: the thread handle comes from CreateProcessW and is closed once.
        unsafe {
            let _ = ResumeThread(info.hThread);
            let _ = CloseHandle(info.hThread);
        }
        let exit = ExitWatch::default();
        wait_for(info.hProcess, exit.clone());
        Ok(Some(Launched {
            pid,
            method,
            in_job: false,
            same_session: same_session(pid),
            exit,
        }))
    }

    /// A WMI or CIM result: accepted as it is (the WMI service created it); `inJob` is only
    /// reported. The exit code is watched through a handle opened on the pid.
    fn accepted(pid: u32, method: &'static str) -> Launched {
        let exit = ExitWatch::default();
        let rights = PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
        // SAFETY: a plain Win32 call; the handle is closed by the waiter.
        let opened = unsafe { OpenProcess(rights, false, pid) };
        let mut job = false;
        if let Ok(process) = opened {
            job = in_job(process);
            wait_for(process, exit.clone());
        }
        Launched {
            pid,
            method,
            in_job: job,
            same_session: same_session(pid),
            exit,
        }
    }

    fn in_job(process: HANDLE) -> bool {
        let mut result = BOOL::default();
        // SAFETY: `process` is a valid process handle; `result` outlives the call.
        let checked = unsafe { IsProcessInJob(process, None, &mut result) };
        checked.is_ok() && result.as_bool()
    }

    fn same_session(pid: u32) -> bool {
        let mut mine = 0u32;
        let mut theirs = 0u32;
        // SAFETY: plain Win32 calls writing into the two locals.
        unsafe {
            let a = ProcessIdToSessionId(std::process::id(), &mut mine);
            let b = ProcessIdToSessionId(pid, &mut theirs);
            a.is_ok() && b.is_ok() && mine == theirs
        }
    }

    /// Waits on its own thread for the process to exit; the thread owns (and closes) `process`.
    fn wait_for(process: HANDLE, exit: ExitWatch) {
        let raw = process.0 as isize;
        let spawned = std::thread::Builder::new()
            .name("tp-ptyd-wait".to_string())
            .spawn(move || {
                use windows::Win32::System::Threading::WaitForSingleObject;
                let process = HANDLE(raw as *mut c_void);
                let mut code = 0u32;
                // SAFETY: this thread owns the handle and closes it once.
                unsafe {
                    let _ = WaitForSingleObject(process, u32::MAX);
                    if GetExitCodeProcess(process, &mut code).is_ok() {
                        exit.set(i64::from(code));
                    }
                    let _ = CloseHandle(process);
                }
            });
        if spawned.is_err() {
            // SAFETY: the thread never started, so the handle is still ours to close.
            unsafe {
                let _ = CloseHandle(HANDLE(raw as *mut c_void));
            }
        }
    }

    /// Method 3 on a dedicated MTA thread (no `CoInitializeSecurity`: the process-wide default
    /// security is not ours to set).
    fn on_thread(line: &str, dir: &str) -> Result<u32, String> {
        let (tx, rx) = mpsc::channel();
        let line = line.to_string();
        let dir = dir.to_string();
        let spawned = std::thread::Builder::new()
            .name("tp-ptyd-wmi".to_string())
            .spawn(move || {
                let _ = tx.send(wmi_thread(&line, &dir));
            });
        if let Err(e) = spawned {
            return Err(format!("no thread: {e}"));
        }
        match rx.recv_timeout(SLOW_PATH) {
            Ok(result) => result,
            Err(_) => Err("no answer within 20 s".to_string()),
        }
    }

    fn wmi_thread(line: &str, dir: &str) -> Result<u32, String> {
        // SAFETY: initialises COM on this (new) thread; balanced by CoUninitialize below.
        let init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if init.is_err() {
            return Err(format!("COM did not start (0x{:08x})", init.0));
        }
        // Every COM object is released inside `wmi_create`, before COM is shut down.
        let result = wmi_create(line, dir);
        // SAFETY: matches the successful CoInitializeEx above.
        unsafe { CoUninitialize() };
        result
    }

    fn text(e: windows::core::Error) -> String {
        e.to_string()
    }

    fn wmi_create(line: &str, dir: &str) -> Result<u32, String> {
        // SAFETY: COM is initialised (MTA) on this thread; every interface is owned by a wrapper
        // that releases it; each VARIANT and BSTR outlives the call it is passed to.
        unsafe {
            let locator: IWbemLocator =
                CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER).map_err(text)?;
            let empty = BSTR::new();
            let namespace = BSTR::from("ROOT\\CIMV2");
            let server = locator
                .ConnectServer(
                    &namespace,
                    &empty,
                    &empty,
                    &empty,
                    0,
                    &empty,
                    None::<&IWbemContext>,
                )
                .map_err(text)?;
            CoSetProxyBlanket(
                &server,
                RPC_C_AUTHN_WINNT,
                RPC_C_AUTHZ_NONE,
                PCWSTR::null(),
                RPC_C_AUTHN_LEVEL_CALL,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                None,
                EOAC_NONE,
            )
            .map_err(text)?;
            let process = class(&server, "Win32_Process")?;
            let mut signature: Option<IWbemClassObject> = None;
            let no_out: *mut Option<IWbemClassObject> = std::ptr::null_mut();
            process
                .GetMethod(w!("Create"), 0, &mut signature, no_out)
                .map_err(text)?;
            let Some(signature) = signature else {
                return Err("Win32_Process.Create has no parameters".to_string());
            };
            let params = signature.SpawnInstance(0).map_err(text)?;
            let command = VARIANT::from(BSTR::from(line));
            params
                .Put(w!("CommandLine"), 0, &command, 0)
                .map_err(text)?;
            let folder = VARIANT::from(BSTR::from(dir));
            params
                .Put(w!("CurrentDirectory"), 0, &folder, 0)
                .map_err(text)?;
            let startup_class = class(&server, "Win32_ProcessStartup")?;
            let startup = startup_class.SpawnInstance(0).map_err(text)?;
            let hidden = VARIANT::from(0i32);
            startup.Put(w!("ShowWindow"), 0, &hidden, 0).map_err(text)?;
            let flags = VARIANT::from(WMI_CREATE_FLAGS);
            startup.Put(w!("CreateFlags"), 0, &flags, 0).map_err(text)?;
            let embedded: IUnknown = startup.cast().map_err(text)?;
            let embedded = VARIANT::from(embedded);
            params
                .Put(w!("ProcessStartupInformation"), 0, &embedded, 0)
                .map_err(text)?;
            let mut out: Option<IWbemClassObject> = None;
            server
                .ExecMethod(
                    &BSTR::from("Win32_Process"),
                    &BSTR::from("Create"),
                    Default::default(),
                    None::<&IWbemContext>,
                    &params,
                    Some(&mut out),
                    None,
                )
                .map_err(text)?;
            let Some(out) = out else {
                return Err("Win32_Process.Create gave no result".to_string());
            };
            let code = property_u32(&out, w!("ReturnValue"))?;
            if code != 0 {
                return Err(format!("Win32_Process.Create returned {code}"));
            }
            property_u32(&out, w!("ProcessId"))
        }
    }

    fn class(server: &IWbemServices, name: &str) -> Result<IWbemClassObject, String> {
        let mut object: Option<IWbemClassObject> = None;
        let path = BSTR::from(name);
        // SAFETY: COM is initialised on this thread; `object` outlives the call.
        let got = unsafe {
            server.GetObject(
                &path,
                Default::default(),
                None::<&IWbemContext>,
                Some(&mut object),
                None,
            )
        };
        got.map_err(text)?;
        object.ok_or_else(|| format!("no WMI class {name}"))
    }

    fn property_u32(object: &IWbemClassObject, name: PCWSTR) -> Result<u32, String> {
        let mut value = VARIANT::default();
        // SAFETY: COM is initialised on this thread; `value` outlives the call.
        let got = unsafe { object.Get(name, 0, &mut value, None, None) };
        got.map_err(text)?;
        u32::try_from(&value).map_err(text)
    }

    /// Method 4: PowerShell's CIM cmdlets, without a console window, at most 20 s.
    fn cim_create(line: &str) -> Result<u32, String> {
        let windir = std::env::var_os("WINDIR").map(PathBuf::from);
        let windir = windir.unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let shell = windir.join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        let mut cmd = Command::new(shell);
        cmd.args(["-NoProfile", "-NonInteractive"]);
        cmd.args(["-ExecutionPolicy", "Bypass", "-Command", CIM_SCRIPT]);
        cmd.env("TERMPOCKET_PTYHOST_CMD", line);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::null());
        cmd.creation_flags(CREATE_NO_WINDOW);
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        let deadline = Instant::now() + SLOW_PATH;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("no answer within 20 s".to_string());
                }
                Err(e) => return Err(e.to_string()),
            }
        };
        let mut out = String::new();
        if let Some(mut stdout) = child.stdout.take() {
            let _ = stdout.read_to_string(&mut out);
        }
        match out.trim().parse::<u32>() {
            Ok(pid) if pid > 0 => Ok(pid),
            _ => Err(format!("it failed ({status})")),
        }
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    use super::{ExitWatch, Launched};

    // From <spawn.h>; defined here because libc may lack the Apple-only ones.
    const POSIX_SPAWN_SETSIGDEF: libc::c_int = 0x04;
    const POSIX_SPAWN_SETSIGMASK: libc::c_int = 0x08;
    const POSIX_SPAWN_SETSID: libc::c_int = 0x0400;
    const POSIX_SPAWN_CLOEXEC_DEFAULT: libc::c_int = 0x4000;

    /// posix_spawn takes `char *const argv[]`: the strings are never written to.
    fn as_arg(s: &CString) -> *mut libc::c_char {
        s.as_ptr().cast_mut()
    }

    fn c_string(bytes: &[u8]) -> Result<CString, String> {
        CString::new(bytes).map_err(|_| "an argument contains a NUL character".to_string())
    }

    pub(super) fn launch(exe: &Path, args: &[String]) -> Result<Launched, String> {
        let path = c_string(exe.as_os_str().as_bytes())?;
        let mut owned = vec![path.clone()];
        for arg in args {
            owned.push(c_string(arg.as_bytes())?);
        }
        let mut argv: Vec<*mut libc::c_char> = owned.iter().map(as_arg).collect();
        argv.push(std::ptr::null_mut());
        let mut vars = Vec::new();
        for (key, value) in std::env::vars_os() {
            let mut entry = key.as_bytes().to_vec();
            entry.push(b'=');
            entry.extend_from_slice(value.as_bytes());
            if let Ok(entry) = CString::new(entry) {
                vars.push(entry);
            }
        }
        let mut envp: Vec<*mut libc::c_char> = vars.iter().map(as_arg).collect();
        envp.push(std::ptr::null_mut());
        let null = c_string(b"/dev/null")?;
        let mut pid: libc::pid_t = 0;
        // SAFETY: every pointer passed points into a CString or Vec that outlives the calls; the
        // attribute and file-action objects are initialised before use and destroyed once.
        let rc = unsafe {
            let mut attr: libc::posix_spawnattr_t = std::ptr::null_mut();
            let mut actions: libc::posix_spawn_file_actions_t = std::ptr::null_mut();
            let mut rc = libc::posix_spawnattr_init(&mut attr);
            if rc != 0 {
                return Err(format!("posix_spawnattr_init failed ({rc})"));
            }
            rc = libc::posix_spawn_file_actions_init(&mut actions);
            if rc != 0 {
                libc::posix_spawnattr_destroy(&mut attr);
                return Err(format!("posix_spawn_file_actions_init failed ({rc})"));
            }
            let flags = POSIX_SPAWN_SETSID
                | POSIX_SPAWN_CLOEXEC_DEFAULT
                | POSIX_SPAWN_SETSIGMASK
                | POSIX_SPAWN_SETSIGDEF;
            rc = libc::posix_spawnattr_setflags(&mut attr, flags as libc::c_short);
            let mut mask: libc::sigset_t = 0;
            libc::sigemptyset(&mut mask);
            if rc == 0 {
                rc = libc::posix_spawnattr_setsigmask(&mut attr, &mask);
            }
            let mut defaults: libc::sigset_t = 0;
            libc::sigemptyset(&mut defaults);
            libc::sigaddset(&mut defaults, libc::SIGPIPE);
            libc::sigaddset(&mut defaults, libc::SIGHUP);
            if rc == 0 {
                rc = libc::posix_spawnattr_setsigdefault(&mut attr, &defaults);
            }
            let write = libc::O_WRONLY;
            let stdio = [(0, libc::O_RDONLY), (1, write), (2, write)];
            for (fd, mode) in stdio {
                if rc == 0 {
                    rc = libc::posix_spawn_file_actions_addopen(
                        &mut actions,
                        fd,
                        null.as_ptr(),
                        mode,
                        0,
                    );
                }
            }
            if rc == 0 {
                rc = libc::posix_spawn(
                    &mut pid,
                    path.as_ptr(),
                    &actions,
                    &attr,
                    argv.as_ptr(),
                    envp.as_ptr(),
                );
            }
            libc::posix_spawn_file_actions_destroy(&mut actions);
            libc::posix_spawnattr_destroy(&mut attr);
            rc
        };
        if rc != 0 {
            let e = std::io::Error::from_raw_os_error(rc);
            return Err(format!("posix_spawn {}: {e}", exe.display()));
        }
        let exit = ExitWatch::default();
        reap(pid, exit.clone());
        Ok(Launched {
            pid: u32::try_from(pid).unwrap_or_default(),
            method: "posix_spawn",
            in_job: false,
            same_session: true,
            exit,
        })
    }

    /// Waits for the child on its own thread (no zombie stays behind when it exits early).
    fn reap(pid: libc::pid_t, exit: ExitWatch) {
        let spawned = std::thread::Builder::new()
            .name("tp-ptyd-wait".to_string())
            .spawn(move || {
                let mut status: libc::c_int = 0;
                // SAFETY: waits for our own child only.
                let got = unsafe { libc::waitpid(pid, &mut status, 0) };
                if got != pid {
                    return;
                }
                if status & 0x7f == 0 {
                    exit.set(i64::from((status >> 8) & 0xff));
                } else {
                    exit.set(128 + i64::from(status & 0x7f));
                }
            });
        // Without the thread the exit code stays unknown; the process runs regardless.
        drop(spawned);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_quoted_like_the_node_agent() {
        let cases = [
            ("plain", "plain"),
            ("", "\"\""),
            ("with space", "\"with space\""),
            ("tab\there", "\"tab\there\""),
            ("say \"hi\"", "\"say \\\"hi\\\"\""),
            (r"C:\dir\", r"C:\dir\"),
            (r"C:\my dir\", r#""C:\my dir\\""#),
            (r#"a\"b"#, r#""a\\\"b""#),
            (r"back\\slash", r"back\\slash"),
        ];
        for (arg, want) in cases {
            assert_eq!(quote_win_arg(arg), want, "{arg}");
        }
        let exe = std::path::Path::new(r"C:\Users\A B\Data\ptyd.exe");
        let args = vec!["--home".to_string(), r"C:\Users\A B\Roaming".to_string()];
        let line = command_line(exe, &args);
        let want = r#""C:\Users\A B\Data\ptyd.exe" --home "C:\Users\A B\Roaming""#;
        assert_eq!(line, want);
    }

    #[test]
    fn a_plain_child_reports_its_exit_code() {
        let base = std::env::temp_dir();
        let (exe, args) = if cfg!(windows) {
            let args = vec!["/c".to_string(), "exit 3".to_string()];
            (std::path::PathBuf::from("cmd.exe"), args)
        } else {
            let args = vec!["-c".to_string(), "exit 3".to_string()];
            (std::path::PathBuf::from("/bin/sh"), args)
        };
        let launched = launch_child(&exe, &args, &base).unwrap();
        assert_eq!(launched.method, "child");
        assert!(launched.pid > 0);
        for _ in 0..200 {
            if launched.exit.code().is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert_eq!(launched.exit.code(), Some(3));
        let missing = base.join("no-such-program-tp");
        assert!(launch_child(&missing, &[], &base).is_err());
    }
}
