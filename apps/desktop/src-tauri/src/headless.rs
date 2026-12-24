//! The hidden `engine` subcommand, M7 Serve form (m67 D3, §2.7, review RC11):
//! `TermPocket engine --managed --home <config> --data <data> [--ptyd <exe>]
//! [--sync-key-file <path>] [--web-root <dir>] [--helper-dir <dir>] [--demo-dir <dir>] [--test]`,
//! the flag names of the `tp-door` bin and of the conformance harness (target.mjs): `--managed`
//! may come anywhere, the rest is `tp_door::opts` (absolute paths; `--config` is `--home`).
//!
//! Runs what the tray runs, without a tray or windows: tp-services (no pipe), the terminal host
//! (only with `--ptyd`), then the front door (tp-door Serve) in this process. stdout carries only
//! the managed lines (PROTOCOL.md §10.3: `ready`, `pair`, `devices.warning`, `relay`, `tailscale`,
//! `pair.request`, `pair.done`, `device.connected`, `fatal`), one JSON object per line; logs go
//! to stderr. stdin takes the control lines (`pair.decide`; at most 64 KiB each). Exit code 0 on
//! stdin EOF (macOS: also SIGINT, SIGTERM, SIGHUP), 1 after `fatal` or when the listener does not
//! bind within 60 s, 2 on a usage error. No tray, autostart, migration or keychain: the sync key
//! comes only from `--sync-key-file`, so a run on temporary folders never reads or replaces the
//! user's key. Without `--web-root` the pages come from `TERMPOCKET_WEB_DIR` (absolute) or the
//! installed `web/` folder, the helper from the installed `helper/` folder. This build has no test
//! knobs (cargo feature `test-knobs`, D19): `--test` alone is accepted and changes nothing; any
//! other knob is ignored with one warning on stderr.

use std::ffi::OsString;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use termpocket_desktop_core::frontdoor;
use termpocket_desktop_core::paths::Paths;

const USAGE: &str = "usage: TermPocket engine --managed --home <config> --data <data> \
                     [--ptyd <exe>] [--sync-key-file <path>] [--web-root <dir>] \
                     [--helper-dir <dir>] [--demo-dir <dir>] [--test] (absolute paths)";
/// Said once when test knobs are given to this build (D19).
const KNOBS_IGNORED: &str =
    "TermPocket engine: test knobs need a build with the test-knobs feature; ignored";

/// The ptyd a test names is used whatever its version.
const ANY_PTYD: &str = "0.0.0";
/// A control line longer than this is dropped (as the `tp-door` bin does).
const MAX_CONTROL: usize = 64 * 1024;
/// How long the listener may take to bind before the start counts as failed.
const READY_WAIT: Duration = Duration::from_secs(60);

/// The arguments after `engine`; returns the exit code.
pub fn run(raw: &[OsString]) -> i32 {
    let Some(o) = frontdoor::parse_engine_args(raw) else {
        err_line(USAGE);
        return 2;
    };
    // Before any thread starts: every later thread inherits the blocked signals.
    #[cfg(target_os = "macos")]
    let signals = signals::block();
    let paths = Paths::from_dirs(o.config_dir.clone(), o.data_dir.clone());
    if let Err(e) = paths.ensure() {
        return fatal(&format!("cannot create the folders: {e}"));
    }
    if frontdoor::has_knobs(&o) {
        err_line(KNOBS_IGNORED);
    }
    let version = env!("CARGO_PKG_VERSION").to_string();
    let log: tp_services::LogFn = Arc::new(err_line);
    let config = tp_services::Config {
        config_dir: paths.config_dir.clone(),
        data_dir: paths.data_dir.clone(),
        pipe: None,
        bind_pipe: false,
        version: version.clone(),
        log: Some(Arc::clone(&log)),
    };
    let services = match tp_services::start(config) {
        Ok(services) => services,
        Err(e) => return fatal(&e),
    };
    // Never the keychain: no file, no key.
    if let Some(file) = o.sync_key_file.clone() {
        services.set_key_provider(Arc::new(move || read_key(&file)));
    }
    if let Some(exe) = o.ptyd.clone() {
        if let Err(e) = start_terminals(&services, &paths, exe) {
            services.shutdown();
            return fatal(&e);
        }
    }
    // The installed folders, unless the command line names others.
    let resources = frontdoor::exe_resource_dir();
    let env_web = std::env::var_os(frontdoor::WEB_DIR_ENV);
    let installed_web = frontdoor::web_root(env_web, resources.as_deref());
    let installed_helper = frontdoor::helper_dir(resources.as_deref());
    let web_root = o.web_root.clone().or(installed_web);
    if web_root.is_none() {
        err_line(frontdoor::NO_WEB);
    }
    let helper_dir = o.helper_dir.clone().or(installed_helper);
    let door_cfg = tp_door::DoorConfig {
        config_dir: paths.config_dir.clone(),
        data_dir: paths.data_dir.clone(),
        version,
        services: services.clone(),
        mode: tp_door::DoorMode::Serve,
        web_root,
        helper_dir,
        demo_dir: o.demo_dir.clone(),
        on_line: Arc::new(out_line),
        log,
        host_pid: std::process::id(),
    };
    let door = match tp_door::start(door_cfg) {
        Ok(door) => door,
        Err(_) => {
            // The door sent its own `fatal` line.
            services.shutdown();
            return 1;
        }
    };
    #[cfg(target_os = "macos")]
    if let Some(set) = signals {
        signals::watch(set, door.clone(), services.clone());
    }
    // `ready` once bound, or `fatal` (the port is in use).
    if door.wait_ready(READY_WAIT).is_err() {
        door.stop();
        services.shutdown();
        return 1;
    }
    read_control(&door);
    // The quit order of the tray: the front door, then the services; terminals keep running.
    door.stop();
    services.shutdown();
    0
}

/// `--ptyd`: tp-services finds or starts that terminal host (as the tray does).
/// `TERMPOCKET_PTYD_SPAWN=child`: terminal hosts are plain child processes (the tests).
fn start_terminals(
    services: &tp_services::Services,
    paths: &Paths,
    exe: PathBuf,
) -> Result<(), String> {
    let plain_child = std::env::var_os("TERMPOCKET_PTYD_SPAWN").is_some_and(|v| v == "child");
    let cfg = tp_services::PtydConfig {
        exe: Some(exe),
        version: ANY_PTYD.to_string(),
        config_dir: paths.config_dir.clone(),
        plain_child,
    };
    services.set_ptyd(cfg)
}

/// Control lines until stdin closes (a trailing `\r` is stripped).
fn read_control(door: &tp_door::Door) {
    let stdin = std::io::stdin();
    let mut reader = stdin.lock();
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if buf.len() > MAX_CONTROL {
            continue;
        }
        let text = String::from_utf8_lossy(&buf);
        let line = text.trim_end_matches('\n').trim_end_matches('\r');
        if !line.is_empty() {
            door.control(line);
        }
    }
}

/// One line on stdout (never panics on a closed pipe).
fn out_line(line: &str) {
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{line}");
    let _ = stdout.flush();
}

fn err_line(line: &str) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// `{"t":"fatal","message"}` on stdout, exit code 1.
fn fatal(message: &str) -> i32 {
    out_line(&json!({"t": "fatal", "message": message}).to_string());
    1
}

/// The stored form in `file` (trimmed); no file (or an empty one) → no key.
fn read_key(file: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(file) {
        Ok(text) if text.trim().is_empty() => Ok(None),
        Ok(text) => Ok(Some(text.trim().to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("could not read the sync key file: {e}")),
    }
}

/// macOS: SIGINT, SIGTERM and SIGHUP end the front door cleanly (exit 0): they are blocked in
/// every thread and taken by one waiting thread (`sigwait`), which stops the door and the services
/// and exits (as the `tp-door` bin does). Windows has no such signals (stdin EOF ends it).
#[cfg(target_os = "macos")]
mod signals {
    /// Blocks the three signals in this thread (and so in every thread it starts later).
    pub(crate) fn block() -> Option<libc::sigset_t> {
        // SAFETY: `set` is a plain C value that sigemptyset initialises before any other use;
        // pthread_sigmask only reads it (the old mask is not wanted: null).
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGINT);
            libc::sigaddset(&mut set, libc::SIGTERM);
            libc::sigaddset(&mut set, libc::SIGHUP);
            let blocked = libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) == 0;
            blocked.then_some(set)
        }
    }

    /// The waiting thread: the first of the signals stops the door and exits 0.
    pub(crate) fn watch(set: libc::sigset_t, door: tp_door::Door, services: tp_services::Services) {
        let spawned = std::thread::Builder::new()
            .name("signals".to_string())
            .spawn(move || {
                let mut sig: libc::c_int = 0;
                // SAFETY: `set` was initialised by block(); `sig` is a valid out pointer.
                let waited = unsafe { libc::sigwait(&set, &mut sig) };
                if waited != 0 {
                    return;
                }
                door.stop();
                services.shutdown();
                std::process::exit(0);
            });
        drop(spawned);
    }
}
