//! macOS PTY (§4.4): `openpty`, the child in its own session with the slave as controlling
//! terminal, every signal back to its default and an empty signal mask, `IUTF8` and `VERASE`
//! = DEL. The reader owns the master and polls it together with a wake socket: after the
//! process exits, the waiter wakes the reader, which drains what is buffered and stops (a
//! grandchild that keeps the slave open must not hold the session forever).
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tp_ipc::util::lock;

use crate::session::{PtyParts, PtyProc, PtyReq};
use crate::shell::{split_line, Argv};

/// `IUTF8` (the same bit on macOS and Linux).
const IUTF8: libc::tcflag_t = 0x4000;
/// DEL, the erase character terminals send for Backspace.
const ERASE: libc::cc_t = 0x7f;
/// After SIGHUP, the process group is killed if the shell has not exited by then.
const KILL_AFTER: Duration = Duration::from_secs(3);
/// Once the process exited, the reader waits this long for more buffered output.
const DRAIN_POLL_MS: libc::c_int = 50;

/// Held from `openpty` until the child is forked (§4.4): `openpty` does not set close-on-exec, so
/// a fork in between (another spawn) would hand this terminal's master and slave to that child
/// for good. Every fork in ptyd on Unix is this spawn, so holding it here covers them all.
static SPAWN: Mutex<()> = Mutex::new(());

/// An `ioctl` request in the platform's request type.
fn request<T>(v: T) -> libc::c_ulong
where
    libc::c_ulong: TryFrom<T>,
{
    libc::c_ulong::try_from(v).unwrap_or(0)
}

fn os_err(what: &str) -> String {
    format!("{what}: {}", io::Error::last_os_error())
}

fn set_cloexec(fd: RawFd) -> Result<(), String> {
    // SAFETY: fcntl on a descriptor we own.
    let r = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    if r == -1 {
        return Err(os_err("fcntl"));
    }
    Ok(())
}

fn winsize(cols: u16, rows: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

/// `openpty` → (master, slave), both close-on-exec. The caller holds [`SPAWN`].
fn open_pty(cols: u16, rows: u16) -> Result<(OwnedFd, OwnedFd), String> {
    let mut master: libc::c_int = -1;
    let mut slave: libc::c_int = -1;
    let mut ws = winsize(cols, rows);
    // SAFETY: valid out-pointers; no name buffer and no termios (set below).
    let r = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut::<libc::c_char>(),
            std::ptr::null_mut::<libc::termios>(),
            &mut ws,
        )
    };
    if r != 0 {
        return Err(os_err("openpty"));
    }
    // SAFETY: openpty returned two new descriptors that nothing else owns.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    set_cloexec(master.as_raw_fd())?;
    set_cloexec(slave.as_raw_fd())?;
    Ok((master, slave))
}

/// `IUTF8` on, `VERASE` = DEL (what a terminal emulator's shell expects).
fn configure(slave: RawFd) -> Result<(), String> {
    // SAFETY: termios is plain data; tcgetattr fills it.
    let mut t: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: a valid terminal descriptor and a valid termios.
    if unsafe { libc::tcgetattr(slave, &mut t) } != 0 {
        return Err(os_err("tcgetattr"));
    }
    t.c_iflag |= IUTF8;
    if let Some(c) = t.c_cc.get_mut(libc::VERASE) {
        *c = ERASE;
    }
    // SAFETY: as above.
    if unsafe { libc::tcsetattr(slave, libc::TCSANOW, &t) } != 0 {
        return Err(os_err("tcsetattr"));
    }
    Ok(())
}

struct UnixPty {
    pid: u32,
    /// A copy of the master for `TIOCSWINSZ`.
    ctl: OwnedFd,
    exited: Arc<AtomicBool>,
}

impl PtyProc for UnixPty {
    fn pid(&self) -> Option<u32> {
        Some(self.pid)
    }

    fn resize(&self, cols: u16, rows: u16) -> Result<(), String> {
        let ws = winsize(cols, rows);
        // SAFETY: TIOCSWINSZ reads one winsize from a valid pointer.
        let r = unsafe {
            libc::ioctl(
                self.ctl.as_raw_fd(),
                request(libc::TIOCSWINSZ),
                std::ptr::from_ref(&ws),
            )
        };
        if r == -1 {
            return Err(os_err("TIOCSWINSZ"));
        }
        Ok(())
    }

    /// SIGHUP to the shell (as node-pty), then SIGKILL to its process group after 3 s.
    fn kill(&self, _exe: &Path) {
        if self.exited.load(Ordering::SeqCst) {
            return;
        }
        let Ok(pid) = libc::pid_t::try_from(self.pid) else {
            return;
        };
        // SAFETY: plain signal delivery to our own child.
        unsafe {
            libc::kill(pid, libc::SIGHUP);
        }
        let exited = Arc::clone(&self.exited);
        let _ = std::thread::Builder::new()
            .name("tp-ptyd-kill".into())
            .spawn(move || {
                std::thread::sleep(KILL_AFTER);
                if !exited.load(Ordering::SeqCst) {
                    // SAFETY: the child leads its own process group (setsid) and has not been
                    // reaped, so the group id is still ours.
                    unsafe {
                        libc::killpg(pid, libc::SIGKILL);
                    }
                }
            });
    }
}

/// The master side, read with `poll` next to the wake socket.
struct PtyReader {
    master: OwnedFd,
    wake: UnixStream,
    stopping: bool,
}

impl Read for PtyReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let mut fds = [
                libc::pollfd {
                    fd: self.master.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.wake.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // While draining, only the master is polled: the wake socket stays readable, and
            // polling it would end the drain window at once.
            let (count, timeout) = if self.stopping {
                (1, DRAIN_POLL_MS)
            } else {
                (2, -1)
            };
            // SAFETY: `count` (1 or 2) valid pollfd entries.
            let n = unsafe { libc::poll(fds.as_mut_ptr(), count, timeout) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            let [m, w] = fds;
            // POLLNVAL too: should poll ever refuse the device, a blocking read still works.
            let ready = libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL;
            if m.revents & ready != 0 {
                // SAFETY: reads at most buf.len() bytes into buf.
                let r = unsafe {
                    libc::read(self.master.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len())
                };
                if r > 0 {
                    return Ok(usize::try_from(r).unwrap_or(0));
                }
                if r == 0 {
                    return Ok(0);
                }
                let e = io::Error::last_os_error();
                match e.kind() {
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock => continue,
                    // EIO: every slave descriptor is closed.
                    _ => return Ok(0),
                }
            }
            if self.stopping {
                // Nothing more within the drain window.
                return Ok(0);
            }
            if w.revents != 0 {
                self.stopping = true;
            }
        }
    }
}

/// Starts `req` on a new pseudo terminal.
pub(crate) fn spawn(req: &PtyReq) -> Result<PtyParts, String> {
    // Released after the fork (below), or on any early return.
    let forking = lock(&SPAWN);
    let (master, slave) = open_pty(req.cols, req.rows)?;
    configure(slave.as_raw_fd())?;
    let dup = |fd: &OwnedFd| fd.try_clone().map_err(|e| e.to_string());
    let (stdin, stdout, stderr) = (dup(&slave)?, dup(&slave)?, slave);
    let args = match &req.args {
        Argv::List(list) => list.clone(),
        Argv::Line(line) => split_line(line),
    };
    let mut cmd = Command::new(&req.file);
    cmd.args(&args)
        .current_dir(&req.cwd)
        .env_clear()
        .envs(req.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::from(stdin))
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    // SAFETY: the closure only makes async-signal-safe calls (setsid, ioctl, signal,
    // sigemptyset, sigprocmask) between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::ioctl(0, request(libc::TIOCSCTTY), 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            for sig in (1..32).filter(|s| *s != libc::SIGKILL && *s != libc::SIGSTOP) {
                libc::signal(sig, libc::SIG_DFL);
            }
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigprocmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    // The slave copies went to the child (dropped with `cmd`); only the master stays here.
    drop(cmd);
    drop(forking);
    let pid = child.id();
    let (wake_tx, wake_rx) = match UnixStream::pair() {
        Ok(p) => p,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e.to_string());
        }
    };
    let writer = match dup(&master) {
        Ok(fd) => File::from(fd),
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
    };
    let ctl = match dup(&master) {
        Ok(fd) => fd,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
    };
    let exited = Arc::new(AtomicBool::new(false));
    let exited_w = Arc::clone(&exited);
    Ok(PtyParts {
        proc: Box::new(UnixPty { pid, ctl, exited }),
        reader: Box::new(PtyReader {
            master,
            wake: wake_rx,
            stopping: false,
        }),
        writer: Box::new(writer),
        wait: Box::new(move || {
            let status = child.wait();
            exited_w.store(true, Ordering::SeqCst);
            let mut wake = &wake_tx;
            let _ = wake.write_all(&[1]);
            match status {
                Ok(s) => (Some(s.code().unwrap_or(0)), s.signal()),
                Err(_) => (None, None),
            }
        }),
    })
}
