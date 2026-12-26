//! Process inspection (spec §4.8): the process table, descendants of a shell, `busy`, command lines,
//! environment and cwd reads of a process (Windows PEB, macOS `proc_pidinfo`/`KERN_PROCARGS2`), and
//! the `conlist` helper that lists a console's processes for a kill (D5).
//!
//! Nothing here attaches ptyd to a console: `conlist` runs in a short-lived child process
//! (`termpocket-ptyd conlist <pid>`), so a console that goes away can only end that helper.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;

use crate::registry::LiveRef;

/// One process of the table. `start` is the OS start time as text: the creation FILETIME in
/// decimal (Windows) or `sec.usec` (macOS), the same form as `tp_ipc::util::process_start`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ProcInfo {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
    pub start: String,
}

/// A snapshot of every process, taken once per tick and shared by all sessions.
pub(crate) struct ProcTable {
    procs: Vec<ProcInfo>,
}

/// Images that belong to the console itself and never make a terminal "busy".
const CONSOLE_HOSTS: [&str; 2] = ["conhost.exe", "openconsole.exe"];

/// How many program names `procs` reports.
const MAX_PROGRAMS: usize = 5;

/// Take the process table (Windows: Toolhelp + process times; macOS: `proc_listallpids`).
pub(crate) fn snapshot() -> Result<ProcTable, String> {
    Ok(ProcTable { procs: os::list()? })
}

impl ProcTable {
    #[cfg(test)]
    pub(crate) fn from_vec(procs: Vec<ProcInfo>) -> ProcTable {
        ProcTable { procs }
    }

    pub(crate) fn get(&self, pid: u32) -> Option<&ProcInfo> {
        self.procs.iter().find(|p| p.pid == pid)
    }

    /// Every live descendant of `pid`, breadth first (outermost first). A child counts only if it
    /// was created at or after its parent, which guards against a reused parent pid.
    pub(crate) fn descendants(&self, pid: u32) -> Vec<ProcInfo> {
        let mut children: HashMap<u32, Vec<&ProcInfo>> = HashMap::new();
        for p in &self.procs {
            if p.pid != 0 && p.pid != p.ppid {
                children.entry(p.ppid).or_default().push(p);
            }
        }
        let mut out = Vec::new();
        let mut seen: HashSet<u32> = HashSet::from([pid]);
        let root_start = self.get(pid).and_then(|p| start_key(&p.start));
        let mut queue: VecDeque<(u32, Option<u128>)> = VecDeque::from([(pid, root_start)]);
        while let Some((parent, parent_start)) = queue.pop_front() {
            let Some(kids) = children.get(&parent) else {
                continue;
            };
            for kid in kids {
                let kid_start = start_key(&kid.start);
                let newer = match (parent_start, kid_start) {
                    (Some(a), Some(b)) => b >= a,
                    _ => true,
                };
                if newer && seen.insert(kid.pid) {
                    out.push((*kid).clone());
                    queue.push_back((kid.pid, kid_start));
                }
            }
        }
        out
    }

    /// The chain of parents from `pid` up to (not including) `ancestor`; None if `ancestor` is not
    /// an ancestor of `pid`.
    pub(crate) fn chain_to(&self, pid: u32, ancestor: u32) -> Option<Vec<ProcInfo>> {
        let mut out = Vec::new();
        let mut cur = self.get(pid)?.ppid;
        for _ in 0..64 {
            if cur == ancestor {
                return Some(out);
            }
            let p = self.get(cur)?;
            out.push(p.clone());
            cur = p.ppid;
        }
        None
    }
}

/// A comparable start time: FILETIME ticks (Windows) or microseconds (macOS `sec.usec`).
pub(crate) fn start_key(s: &str) -> Option<u128> {
    match s.split_once('.') {
        Some((sec, usec)) => {
            let sec: u128 = sec.parse().ok()?;
            let usec: u128 = usec.parse().ok()?;
            Some(sec * 1_000_000 + usec)
        }
        None => s.parse().ok(),
    }
}

/// A process start in Unix milliseconds.
pub(crate) fn start_ms(s: &str) -> Option<u64> {
    const FILETIME_UNIX_MS: u128 = 11_644_473_600_000;
    let ms = match s.split_once('.') {
        Some(_) => start_key(s)? / 1000,
        None => (start_key(s)? / 10_000).checked_sub(FILETIME_UNIX_MS)?,
    };
    u64::try_from(ms).ok()
}

/// The base name of a process or path, lowercased, without `.exe`.
pub(crate) fn base_name(name: &str) -> String {
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(name)
        .to_lowercase();
    match base.strip_suffix(".exe") {
        Some(b) => b.to_string(),
        None => base,
    }
}

/// `busy` for one live session (fresh scan) and up to five program names (§4.8).
pub(crate) fn busy(live: &LiveRef) -> (bool, Vec<String>) {
    let Some(pid) = live.pid else {
        return (false, Vec::new());
    };
    let of = |t: ProcTable| busy_of(&t, pid, &live.shell);
    snapshot().map_or_else(|_| (false, Vec::new()), of)
}

/// `busy` of a session's shell `shell`. Git Bash on Windows (`Git\bin\bash.exe`) only runs
/// `usr\bin\bash.exe`, the real shell, as its child: busy is measured from that child (the newest
/// `bash` child started after the shell), so a Git Bash at its prompt is not busy. Likewise a
/// launcher with the shell's own name on Windows (scoop's `shims\pwsh.exe` runs the real
/// `pwsh.exe` and waits for it): when that is the shell's only child, busy is measured from it
/// (R3D4). A child with another name is a program, also another shell the user started.
pub(crate) fn busy_of(t: &ProcTable, shell_pid: u32, shell: &str) -> (bool, Vec<String>) {
    let start = t.get(shell_pid).and_then(|p| start_key(&p.start));
    let after = |p: &ProcInfo| match (start, start_key(&p.start)) {
        (Some(a), Some(b)) => b >= a,
        _ => true,
    };
    let child = |p: &&ProcInfo| p.ppid == shell_pid && p.pid != shell_pid && after(p);
    if crate::shell::is_git_bash(shell) {
        let inner = |p: &&ProcInfo| child(p) && base_name(&p.name) == "bash";
        return match t.procs.iter().find(inner) {
            Some(p) => busy_in(t, p.pid),
            None => busy_in(t, shell_pid),
        };
    }
    if !cfg!(windows) {
        return busy_in(t, shell_pid);
    }
    let own = base_name(shell);
    let console = |p: &&ProcInfo| CONSOLE_HOSTS.contains(&p.name.to_lowercase().as_str());
    let kids: Vec<&ProcInfo> = t.procs.iter().filter(|p| child(p) && !console(p)).collect();
    match kids.as_slice() {
        [only] if !own.is_empty() && base_name(&only.name) == own => busy_in(t, only.pid),
        _ => busy_in(t, shell_pid),
    }
}

/// `busy` against a table already taken (the tick shares one table across sessions).
pub(crate) fn busy_in(t: &ProcTable, shell_pid: u32) -> (bool, Vec<String>) {
    let kids: Vec<ProcInfo> = t
        .descendants(shell_pid)
        .into_iter()
        .filter(|p| !CONSOLE_HOSTS.contains(&p.name.to_lowercase().as_str()))
        .collect();
    let programs = program_names(&kids);
    (os::foreground_busy(shell_pid, !kids.is_empty()), programs)
}

/// Program names as a person reads them: the base name, lowercased, without `.exe`
/// (`PING.EXE` → `ping`, as `sleep` on macOS).
fn program_names(kids: &[ProcInfo]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for k in kids {
        let name = base_name(&k.name);
        if !name.is_empty() && !out.contains(&name) {
            out.push(name);
        }
        if out.len() >= MAX_PROGRAMS {
            break;
        }
    }
    out
}

/// The argv of a process (Windows: `ProcessCommandLineInformation`, split with the
/// CommandLineToArgvW rules; macOS: `KERN_PROCARGS2`).
pub(crate) fn command_line(pid: u32) -> Option<Vec<String>> {
    os::command_line(pid)
}

/// One variable of a process's environment (Windows: PEB, ≤ 64 KiB; macOS: `KERN_PROCARGS2`).
/// Off when PEB probing is disabled (`--no-cwd-probe`).
pub(crate) fn env_var(pid: u32, name: &str) -> Option<String> {
    if !crate::cwd::probe_enabled() {
        return None;
    }
    os::env_var(pid, name)
}

/// The current folder of a process as the OS reports it, unvalidated (see `cwd::process_cwd`).
pub(crate) fn raw_cwd(pid: u32) -> Option<PathBuf> {
    os::raw_cwd(pid)
}

/// Split a Windows command line the way `CommandLineToArgvW` does.
#[cfg(any(windows, test))]
pub(crate) fn split_command_line(s: &str) -> Vec<String> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    // The program name: up to the first blank, or a quoted run without escapes.
    let mut first = String::new();
    if chars.first() == Some(&'"') {
        i = 1;
        while let Some(&c) = chars.get(i) {
            i += 1;
            if c == '"' {
                break;
            }
            first.push(c);
        }
    } else {
        while let Some(&c) = chars.get(i) {
            if c == ' ' || c == '\t' {
                break;
            }
            first.push(c);
            i += 1;
        }
    }
    out.push(first);
    loop {
        while matches!(chars.get(i), Some(' ') | Some('\t')) {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let mut arg = String::new();
        let mut quoted = false;
        while let Some(&c) = chars.get(i) {
            if (c == ' ' || c == '\t') && !quoted {
                break;
            }
            if c == '\\' {
                let mut n = 0;
                while chars.get(i) == Some(&'\\') {
                    n += 1;
                    i += 1;
                }
                if chars.get(i) == Some(&'"') {
                    arg.extend(std::iter::repeat_n('\\', n / 2));
                    if n % 2 == 1 {
                        arg.push('"');
                        i += 1;
                    }
                } else {
                    arg.extend(std::iter::repeat_n('\\', n));
                }
                continue;
            }
            if c == '"' {
                if quoted && chars.get(i + 1) == Some(&'"') {
                    arg.push('"');
                    i += 2;
                    continue;
                }
                quoted = !quoted;
                i += 1;
                continue;
            }
            arg.push(c);
            i += 1;
        }
        out.push(arg);
    }
    out
}

/// Windows: the pids attached to the console of `shell_pid`, from the `conlist` helper
/// (`<exe> conlist <pid>`, no window, 2 s timeout). None when the helper failed.
#[cfg(windows)]
pub(crate) fn console_list(exe: &std::path::Path, shell_pid: u32) -> Option<Vec<u32>> {
    use std::io::Read;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut child = Command::new(exe)
        .args(["conlist", &shell_pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut text = String::new();
    child.stdout.take()?.read_to_string(&mut text).ok()?;
    let pids: Vec<u32> = serde_json::from_str(text.trim()).ok()?;
    (!pids.is_empty()).then_some(pids)
}

/// The helper side of `termpocket-ptyd conlist <pid>`: attach to that console, print its process
/// list as one JSON array line, exit. Only this helper ever attaches to a console (D5).
pub(crate) fn run_conlist(args: &[String]) -> i32 {
    let Some(pid) = args.iter().find_map(|a| a.parse::<u32>().ok()) else {
        return 1;
    };
    match os::console_pids(pid) {
        Some(pids) => {
            use std::io::Write;
            let line = serde_json::Value::from(pids).to_string();
            let mut out = std::io::stdout();
            if writeln!(out, "{line}").is_err() || out.flush().is_err() {
                return 1;
            }
            0
        }
        None => 1,
    }
}

#[cfg(windows)]
mod os {
    use std::ffi::c_void;
    use std::path::PathBuf;

    use windows::Wdk::System::Threading::{
        NtQueryInformationProcess, ProcessBasicInformation, ProcessCommandLineInformation,
        ProcessWow64Information, PROCESSINFOCLASS,
    };
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_ACCESS_RIGHTS, PROCESS_QUERY_INFORMATION,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
    };

    use super::ProcInfo;

    /// x64 offsets (§4.7): PEB.ProcessParameters, and in RTL_USER_PROCESS_PARAMETERS
    /// CurrentDirectory.DosPath, Environment and EnvironmentSize.
    const PEB_PARAMS: usize = 0x20;
    const PARAMS_CWD: usize = 0x38;
    const PARAMS_ENV: usize = 0x80;
    const PARAMS_ENV_SIZE: usize = 0x3F0;
    const MAX_ENV_BYTES: usize = 64 * 1024;
    const MAX_PATH_UNITS: usize = 32_767;

    struct Owned(HANDLE);

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: the handle was opened by us and is closed exactly once.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    fn open(pid: u32, access: PROCESS_ACCESS_RIGHTS) -> Option<Owned> {
        // SAFETY: plain Win32 call; the handle is owned by the guard.
        let h = unsafe { OpenProcess(access, false, pid) }.ok()?;
        Some(Owned(h))
    }

    fn query(h: &Owned, class: PROCESSINFOCLASS, buf: *mut c_void, len: u32) -> Option<u32> {
        let mut ret = 0u32;
        // SAFETY: `buf` points to `len` writable bytes owned by the caller.
        let st = unsafe { NtQueryInformationProcess(h.0, class, buf, len, &mut ret) };
        (st.0 >= 0).then_some(ret)
    }

    fn read(h: &Owned, addr: usize, buf: &mut [u8]) -> bool {
        if addr == 0 || buf.is_empty() {
            return false;
        }
        let src = addr as *const c_void;
        // SAFETY: the destination is our own buffer of `buf.len()` bytes; the source is in the
        // other process and is validated by the kernel.
        unsafe { ReadProcessMemory(h.0, src, buf.as_mut_ptr().cast(), buf.len(), None) }.is_ok()
    }

    fn read_usize(h: &Owned, addr: usize) -> Option<usize> {
        let mut b = [0u8; 8];
        read(h, addr, &mut b).then(|| usize::from_le_bytes(b))
    }

    fn utf16(bytes: &[u8]) -> Vec<u16> {
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect()
    }

    /// ProcessParameters of a 64-bit process (WoW64 processes are skipped: other offsets).
    fn params(h: &Owned) -> Option<usize> {
        let mut wow = 0usize;
        let wow_ptr: *mut usize = &mut wow;
        query(h, ProcessWow64Information, wow_ptr.cast(), 8)?;
        if wow != 0 {
            return None;
        }
        let mut pbi = [0usize; 6];
        query(h, ProcessBasicInformation, pbi.as_mut_ptr().cast(), 48)?;
        let peb = *pbi.get(1)?;
        read_usize(h, peb.checked_add(PEB_PARAMS)?)
    }

    pub(super) fn list() -> Result<Vec<ProcInfo>, String> {
        use windows::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        };
        // SAFETY: plain Win32 call; the handle is owned by the guard.
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        let snap = Owned(snap.map_err(|e| format!("process snapshot failed: {e}"))?);
        // SAFETY: PROCESSENTRY32W is plain data; all-zero is a valid value.
        let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut out = Vec::new();
        // SAFETY: `entry` is a valid PROCESSENTRY32W with dwSize set.
        let mut ok = unsafe { Process32FirstW(snap.0, &mut entry) }.is_ok();
        while ok {
            let raw = &entry.szExeFile;
            let len = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
            let name = String::from_utf16_lossy(raw.get(..len).unwrap_or(&[]));
            let pid = entry.th32ProcessID;
            let start = tp_ipc::util::process_start(pid).unwrap_or_default();
            out.push(ProcInfo {
                pid,
                ppid: entry.th32ParentProcessID,
                name,
                start,
            });
            // SAFETY: as above.
            ok = unsafe { Process32NextW(snap.0, &mut entry) }.is_ok();
        }
        Ok(out)
    }

    /// Windows: busy = a live descendant other than the console host (no console attach, D5).
    pub(super) fn foreground_busy(_shell_pid: u32, has_descendants: bool) -> bool {
        has_descendants
    }

    pub(super) fn command_line(pid: u32) -> Option<Vec<String>> {
        let h = open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
        let mut words = 8 * 1024usize;
        for _ in 0..3 {
            let mut buf = vec![0u64; words];
            let len = u32::try_from(words * 8).ok()?;
            match query(
                &h,
                ProcessCommandLineInformation,
                buf.as_mut_ptr().cast(),
                len,
            ) {
                Some(_) => {
                    let base = buf.as_ptr() as usize;
                    // SAFETY: `buf` is a live allocation of `words * 8` bytes.
                    let bytes: &[u8] =
                        unsafe { std::slice::from_raw_parts(buf.as_ptr().cast(), words * 8) };
                    let n = usize::from(u16::from_le_bytes([*bytes.first()?, *bytes.get(1)?]));
                    let ptr = usize::from_le_bytes(bytes.get(8..16)?.try_into().ok()?);
                    let off = ptr.checked_sub(base)?;
                    let text = String::from_utf16_lossy(&utf16(bytes.get(off..off + n)?));
                    return Some(super::split_command_line(&text));
                }
                None => words *= 8,
            }
        }
        None
    }

    pub(super) fn env_var(pid: u32, name: &str) -> Option<String> {
        let h = open(pid, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ)?;
        let p = params(&h)?;
        let env = read_usize(&h, p + PARAMS_ENV)?;
        let size = read_usize(&h, p + PARAMS_ENV_SIZE)?.min(MAX_ENV_BYTES) & !1;
        let mut buf = vec![0u8; size];
        if !read(&h, env, &mut buf) {
            return None;
        }
        let text = String::from_utf16_lossy(&utf16(&buf));
        let prefix = format!("{}=", name.to_lowercase());
        text.split('\0')
            .find(|kv| kv.to_lowercase().starts_with(&prefix))
            .map(|kv| kv.get(prefix.len()..).unwrap_or("").to_string())
    }

    pub(super) fn raw_cwd(pid: u32) -> Option<PathBuf> {
        let h = open(pid, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ)?;
        let p = params(&h)?;
        let mut us = [0u8; 16];
        if !read(&h, p + PARAMS_CWD, &mut us) {
            return None;
        }
        let units = usize::from(u16::from_le_bytes([us[0], us[1]])) / 2;
        if units == 0 || units > MAX_PATH_UNITS {
            return None;
        }
        let ptr = usize::from_le_bytes(us.get(8..16)?.try_into().ok()?);
        let mut buf = vec![0u8; units * 2];
        if !read(&h, ptr, &mut buf) {
            return None;
        }
        let mut s = String::from_utf16_lossy(&utf16(&buf));
        // The PEB keeps a trailing separator ("C:\proj\"); drop it except at a drive root.
        if s.len() > 3 && (s.ends_with('\\') || s.ends_with('/')) {
            s.pop();
        }
        Some(PathBuf::from(s))
    }

    pub(super) fn console_pids(pid: u32) -> Option<Vec<u32>> {
        use windows::Win32::System::Console::{AttachConsole, FreeConsole, GetConsoleProcessList};
        // SAFETY: plain Win32 calls in this short-lived helper process; if the console goes away
        // while attached, only this helper ends (that is why it is a separate process).
        unsafe {
            let _ = FreeConsole();
            AttachConsole(pid).ok()?;
            let mut buf = vec![0u32; 256];
            let mut n = GetConsoleProcessList(&mut buf) as usize;
            if n > buf.len() {
                buf = vec![0u32; n + 16];
                n = GetConsoleProcessList(&mut buf) as usize;
            }
            let _ = FreeConsole();
            if n == 0 || n > buf.len() {
                return None;
            }
            buf.truncate(n);
            Some(buf)
        }
    }
}

#[cfg(target_os = "macos")]
mod os {
    use std::ffi::c_void;
    use std::path::PathBuf;

    use super::ProcInfo;

    fn cstr(chars: &[libc::c_char]) -> String {
        let bytes: Vec<u8> = chars
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    pub(super) fn bsdinfo(pid: u32) -> Option<libc::proc_bsdinfo> {
        // SAFETY: proc_bsdinfo is plain data; all-zero is a valid value.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let ptr: *mut libc::proc_bsdinfo = &mut info;
        let pid = libc::c_int::try_from(pid).ok()?;
        // SAFETY: the buffer is `size` bytes of our own memory.
        let n = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, ptr.cast(), size) };
        (n == size).then_some(info)
    }

    pub(super) fn list() -> Result<Vec<ProcInfo>, String> {
        // SAFETY: a null buffer asks for the count only.
        let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        if n <= 0 {
            return Err("proc_listallpids failed".into());
        }
        let cap = usize::try_from(n).unwrap_or(0) + 64;
        let mut pids: Vec<libc::c_int> = vec![0; cap];
        let bytes = libc::c_int::try_from(cap * std::mem::size_of::<libc::c_int>())
            .map_err(|e| e.to_string())?;
        // SAFETY: the buffer holds `cap` ints, `bytes` long.
        let got = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast::<c_void>(), bytes) };
        if got <= 0 {
            return Err("proc_listallpids failed".into());
        }
        pids.truncate(usize::try_from(got).unwrap_or(0).min(cap));
        let mut out = Vec::new();
        for pid in pids {
            let Ok(pid) = u32::try_from(pid) else {
                continue;
            };
            let Some(info) = bsdinfo(pid) else {
                continue;
            };
            let mut name = cstr(&info.pbi_name);
            if name.is_empty() {
                name = cstr(&info.pbi_comm);
            }
            let start = format!("{}.{:06}", info.pbi_start_tvsec, info.pbi_start_tvusec);
            out.push(ProcInfo {
                pid,
                ppid: info.pbi_ppid,
                name,
                start,
            });
        }
        Ok(out)
    }

    /// macOS: the tty's foreground process group is not the shell's own, and the table has a
    /// descendant. The table was taken before this read: a program forked in between already
    /// holds the terminal but is not in it, and `busy` would come without a program name.
    pub(super) fn foreground_busy(shell_pid: u32, has_descendants: bool) -> bool {
        has_descendants
            && bsdinfo(shell_pid).is_some_and(|i| i.e_tpgid != 0 && i.e_tpgid != i.pbi_pgid)
    }

    /// `KERN_PROCARGS2`: argc, the exec path, then argv and the environment.
    fn procargs(pid: u32) -> Option<(Vec<String>, Vec<String>)> {
        let pid = libc::c_int::try_from(pid).ok()?;
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        let mut size: libc::size_t = 0;
        // SAFETY: a null buffer asks for the size only.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                std::ptr::null_mut(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || size < 4 {
            return None;
        }
        let mut buf = vec![0u8; size];
        // SAFETY: the buffer is `size` bytes of our own memory.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                buf.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return None;
        }
        buf.truncate(size);
        let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?);
        let argc = usize::try_from(argc).ok()?;
        let mut i = 4;
        while buf.get(i).is_some_and(|&b| b != 0) {
            i += 1;
        }
        while buf.get(i) == Some(&0) {
            i += 1;
        }
        let mut strings = Vec::new();
        while i < buf.len() {
            let end = buf
                .get(i..)?
                .iter()
                .position(|&b| b == 0)
                .map_or(buf.len(), |p| i + p);
            let s = String::from_utf8_lossy(buf.get(i..end)?).into_owned();
            if s.is_empty() && strings.len() >= argc {
                break;
            }
            strings.push(s);
            i = end + 1;
        }
        let env = strings.split_off(argc.min(strings.len()));
        Some((strings, env))
    }

    pub(super) fn command_line(pid: u32) -> Option<Vec<String>> {
        procargs(pid).map(|(argv, _)| argv)
    }

    pub(super) fn env_var(pid: u32, name: &str) -> Option<String> {
        let (_, env) = procargs(pid)?;
        let prefix = format!("{name}=");
        env.iter()
            .find(|kv| kv.starts_with(&prefix))
            .map(|kv| kv.get(prefix.len()..).unwrap_or("").to_string())
    }

    pub(super) fn raw_cwd(pid: u32) -> Option<PathBuf> {
        // SAFETY: proc_vnodepathinfo is plain data; all-zero is a valid value.
        let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
        let ptr: *mut libc::proc_vnodepathinfo = &mut info;
        let pid = libc::c_int::try_from(pid).ok()?;
        // SAFETY: the buffer is `size` bytes of our own memory.
        let n =
            unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, ptr.cast(), size) };
        if n != size {
            return None;
        }
        let flat: Vec<libc::c_char> = info.pvi_cdir.vip_path.iter().flatten().copied().collect();
        let s = cstr(&flat);
        (!s.is_empty()).then(|| PathBuf::from(s))
    }

    pub(super) fn console_pids(_pid: u32) -> Option<Vec<u32>> {
        None
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod os {
    use std::path::PathBuf;

    use super::ProcInfo;

    pub(super) fn list() -> Result<Vec<ProcInfo>, String> {
        Err("process inspection is not supported on this OS".into())
    }

    pub(super) fn foreground_busy(_shell_pid: u32, has_descendants: bool) -> bool {
        has_descendants
    }

    pub(super) fn command_line(_pid: u32) -> Option<Vec<String>> {
        None
    }

    pub(super) fn env_var(_pid: u32, _name: &str) -> Option<String> {
        None
    }

    pub(super) fn raw_cwd(_pid: u32) -> Option<PathBuf> {
        None
    }

    pub(super) fn console_pids(_pid: u32) -> Option<Vec<u32>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: u32, ppid: u32, name: &str, start: &str) -> ProcInfo {
        ProcInfo {
            pid,
            ppid,
            name: name.into(),
            start: start.into(),
        }
    }

    #[test]
    fn descendants_are_breadth_first_and_guard_pid_reuse() {
        let t = ProcTable::from_vec(vec![
            p(10, 1, "shell", "100"),
            p(11, 10, "node.exe", "110"),
            p(12, 11, "claude", "120"),
            p(13, 10, "conhost.exe", "105"),
            // A stale child of an older process that once had pid 10: created before the shell.
            p(14, 10, "old.exe", "50"),
        ]);
        let d: Vec<u32> = t.descendants(10).iter().map(|x| x.pid).collect();
        assert_eq!(d, vec![11, 13, 12]);
        let (busy, programs) = busy_in(&t, 10);
        assert_eq!(programs, vec!["node".to_string(), "claude".to_string()]);
        if cfg!(windows) {
            assert!(busy);
        }
        assert_eq!(t.chain_to(12, 10).map(|c| c.len()), Some(1));
        assert_eq!(t.chain_to(12, 99), None);
    }

    /// R2D1: Git Bash at its prompt (the launcher and the real shell) is not busy; a program run
    /// from the real shell (through MSYS's forked bash) is.
    #[test]
    fn git_bash_counts_from_its_real_shell() {
        let git = r"C:\Program Files\Git\bin\bash.exe";
        let idle = ProcTable::from_vec(vec![
            p(20, 1, "bash.exe", "100"),
            p(21, 20, "bash.exe", "110"),
        ]);
        let busy = ProcTable::from_vec(vec![
            p(20, 1, "bash.exe", "100"),
            p(21, 20, "bash.exe", "110"),
            p(22, 21, "bash.exe", "120"),
            p(23, 22, "vim.exe", "130"),
        ]);
        if cfg!(windows) {
            assert_eq!(busy_of(&idle, 20, git), (false, Vec::new()));
            let (yes, programs) = busy_of(&busy, 20, git);
            assert!(yes);
            assert_eq!(programs, vec!["bash".to_string(), "vim".to_string()]);
        } else {
            // Not Git Bash elsewhere: the plain rule.
            assert_eq!(busy_of(&idle, 20, git), busy_in(&idle, 20));
        }
        // Another shell keeps the plain rule.
        assert_eq!(busy_of(&idle, 20, "pwsh"), busy_in(&idle, 20));
    }

    /// R3D4: a launcher with the shell's name (scoop's pwsh shim) counts from the shell it runs;
    /// a program under that shell, or another shell under the session's, keeps it busy.
    #[test]
    fn a_shell_launcher_counts_from_its_shell() {
        let shim = r"C:\Users\me\scoop\shims\pwsh.exe";
        let idle = ProcTable::from_vec(vec![
            p(30, 1, "pwsh.exe", "100"),
            p(31, 30, "pwsh.exe", "110"),
            p(32, 30, "conhost.exe", "105"),
        ]);
        let busy = ProcTable::from_vec(vec![
            p(30, 1, "pwsh.exe", "100"),
            p(31, 30, "pwsh.exe", "110"),
            p(33, 31, "vim.exe", "130"),
        ]);
        let nested = ProcTable::from_vec(vec![
            p(30, 1, "pwsh.exe", "100"),
            p(34, 30, "bash.exe", "140"),
        ]);
        let two = ProcTable::from_vec(vec![
            p(30, 1, "pwsh.exe", "100"),
            p(31, 30, "pwsh.exe", "110"),
            p(35, 30, "ping.exe", "150"),
        ]);
        if cfg!(windows) {
            assert_eq!(busy_of(&idle, 30, shim), (false, Vec::new()));
            let (yes, programs) = busy_of(&busy, 30, shim);
            assert!(yes);
            assert_eq!(programs, vec!["vim".to_string()]);
        } else {
            assert_eq!(busy_of(&idle, 30, shim), busy_in(&idle, 30));
            assert_eq!(busy_of(&busy, 30, shim), busy_in(&busy, 30));
        }
        assert_eq!(busy_of(&nested, 30, shim), busy_in(&nested, 30));
        assert_eq!(busy_of(&two, 30, shim), busy_in(&two, 30));
        if cfg!(windows) {
            assert!(busy_of(&nested, 30, shim).0, "a shell the user started");
            assert!(busy_of(&two, 30, shim).0);
        }
    }

    #[test]
    fn busy_needs_a_descendant_in_the_table() {
        // A program forked after the table was taken may already hold the terminal (macOS reads
        // the foreground group after the table): without its row, the shell is not busy yet.
        let me = std::process::id();
        let t = ProcTable::from_vec(vec![p(me, 1, "shell", "100")]);
        assert_eq!(busy_in(&t, me), (false, Vec::new()));
    }

    #[test]
    fn start_times() {
        assert_eq!(start_ms("1766400000.500000"), Some(1_766_400_000_500));
        // 2025-12-22T10:40:00Z as a FILETIME.
        let ft: u128 = (1_766_400_000_000u128 + 11_644_473_600_000) * 10_000;
        assert_eq!(start_ms(&ft.to_string()), Some(1_766_400_000_000));
        assert!(start_key("1.000002") > start_key("1.000001"));
        assert_eq!(base_name("C:\\x\\Claude.EXE"), "claude");
        assert_eq!(base_name("/usr/bin/zsh"), "zsh");
    }

    #[test]
    fn command_line_split() {
        let v = split_command_line(r#""C:\Program Files\node.exe" a "b c" d\"e f\\"g h" \\\\"#);
        assert_eq!(
            v,
            vec![
                r"C:\Program Files\node.exe",
                "a",
                "b c",
                "d\"e",
                r"f\g h",
                r"\\\\"
            ]
        );
        let v = split_command_line("cmd.exe /d /s /c \"claude.cmd --resume x\"");
        assert_eq!(
            v,
            vec!["cmd.exe", "/d", "/s", "/c", "claude.cmd --resume x"]
        );
        assert_eq!(split_command_line("a \"\" b"), vec!["a", "", "b"]);
    }

    #[test]
    fn our_own_process_is_in_the_table() {
        let t = snapshot().unwrap();
        let me = t.get(std::process::id()).unwrap();
        assert!(!me.name.is_empty());
        let argv = command_line(std::process::id()).unwrap();
        assert!(!argv.is_empty());
    }

    #[test]
    fn descendants_include_a_spawned_child() {
        let mut child = if cfg!(windows) {
            std::process::Command::new("cmd")
                .args(["/c", "ping -n 5 127.0.0.1 >NUL"])
                .spawn()
        } else {
            std::process::Command::new("sleep").arg("5").spawn()
        }
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        let t = snapshot().unwrap();
        let kids = t.descendants(std::process::id());
        let _ = child.kill();
        let _ = child.wait();
        assert!(kids.iter().any(|k| k.pid == child.id()), "{kids:?}");
    }
}
