//! `tp-door`: tp-services, ptyd and the door as the front door in this one process, without the
//! app (the conformance suite's engine binary, its `rust` target, m67 §11.3). stdout carries the
//! managed lines only (`ready`, `pair`, …; a failed start has sent `fatal` itself, a failure
//! before the door starts prints `{"t":"fatal","message"}`); logs go to stderr; stdin takes the
//! control lines (`pair.decide`, `test.clock`). Exit 0 on stdin EOF or SIGINT/SIGTERM/SIGHUP
//! (unix), 1 after `fatal`, 2 on a usage error. Terminals keep running in termpocket-ptyd.
//! `--serve` is accepted and changes nothing (the Proxy mode went in WP7 Phase C).
//!
//! `tp-door --launch-probe <exe> <out.json>` (moved from m5's tp-svc, review RC10) starts `exe`
//! the way the app starts termpocket-ptyd (outside every job) and writes
//! `{"inJob","method","pid"}` (the CI Task Scheduler probe). With the `test-knobs` feature,
//! `tp-door --as-fake-helper [--test-helper-start-delay-ms <n>]` is the scripted windows helper
//! the door starts for `--fake-helper`.

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::ffi::{OsStr, OsString};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tp_door::opts::{self, Opts};
use tp_door::{DoorConfig, LineFn, LogFn};
use tp_services::{launch_probe, Config, PtydConfig};

/// The ptyd a test names is used whatever its version.
const ANY_PTYD: &str = "0.0.0";
/// A control line longer than this is dropped (index.js keeps a 64 KiB tail).
const MAX_CONTROL: usize = 64 * 1024;
/// How long the listener may take to bind before the start counts as failed.
const READY_WAIT: Duration = Duration::from_secs(60);

fn main() -> ExitCode {
    let raw: Vec<OsString> = std::env::args_os().skip(1).collect();
    if let [flag, exe, out] = raw.as_slice() {
        if flag == "--launch-probe" {
            return probe(exe, out);
        }
    }
    if let Some(code) = fake_helper_mode(&raw) {
        return code;
    }
    let Some(o) = opts::parse(&raw) else {
        let _ = writeln!(std::io::stderr(), "{}", opts::USAGE);
        return ExitCode::from(2);
    };
    // Before any thread starts: every later thread inherits the blocked signals (unix).
    #[cfg(unix)]
    let signals = signals::block();
    let mut out = std::io::stdout();
    let log: LogFn = Arc::new(|line: &str| {
        let _ = writeln!(std::io::stderr(), "{line}");
    });
    let config = Config {
        config_dir: o.config_dir.clone(),
        data_dir: o.data_dir.clone(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        log: Some(Arc::clone(&log)),
    };
    let services = match tp_services::start(config) {
        Ok(services) => services,
        Err(message) => return fatal(&mut out, &message),
    };
    if let Some(file) = o.sync_key_file.clone() {
        services.set_key_provider(Arc::new(move || read_key(&file)));
    }
    if o.ptyd.is_some() {
        let ptyd = PtydConfig {
            exe: o.ptyd.clone(),
            version: ANY_PTYD.to_string(),
            config_dir: o.config_dir.clone(),
            plain_child: plain_child(),
        };
        if let Err(message) = services.set_ptyd(ptyd) {
            services.shutdown();
            return fatal(&mut out, &message);
        }
    }
    let on_line: LineFn = Arc::new(|line: &str| {
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{line}");
        let _ = stdout.flush();
    });
    let door = match tp_door::start(door_config(&o, services.clone(), on_line, log)) {
        Ok(door) => door,
        Err(_) => {
            // The door sent its own `fatal` line.
            services.shutdown();
            return ExitCode::from(1);
        }
    };
    #[cfg(unix)]
    if let Some(set) = signals {
        signals::watch(set, door.clone(), services.clone());
    }
    serve(&door, &services)
}

/// Wait for the listener (`ready` or `fatal`), then control lines until stdin closes.
fn serve(door: &tp_door::Door, services: &tp_services::Services) -> ExitCode {
    if door.wait_ready(READY_WAIT).is_err() {
        door.stop();
        services.shutdown();
        return ExitCode::from(1);
    }
    read_control(door);
    door.stop();
    services.shutdown();
    ExitCode::SUCCESS
}

fn door_config(
    o: &Opts,
    services: tp_services::Services,
    on_line: LineFn,
    log: LogFn,
) -> DoorConfig {
    warn_knobs(o);
    DoorConfig {
        config_dir: o.config_dir.clone(),
        data_dir: o.data_dir.clone(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        services,
        web_root: o.web_root.clone(),
        helper_dir: o.helper_dir.clone(),
        demo_dir: o.demo_dir.clone(),
        on_line,
        log,
        host_pid: std::process::id(),
        #[cfg(feature = "test-knobs")]
        knobs: tp_door::Knobs {
            test: o.test,
            extra_root: o.extra_root.clone(),
            relay_retry_ms: o.relay_retry_ms,
            sync_retry_ms: o.sync_retry_ms,
            fake_helper: o.fake_helper,
            helper_start_delay_ms: o.helper_start_delay_ms,
            auth_timeout_ms: o.auth_timeout_ms,
            rate_limit: o.rate_limit,
            web_root: o.test_web_root.clone(),
            vsc_call_timeout_ms: o.vsc_call_timeout_ms,
            pair_approval_ms: o.pair_approval_ms,
            test_echo: o.test_echo,
        },
    }
}

/// `--as-fake-helper [--test-helper-start-delay-ms <n>]`: this process is the scripted helper.
#[cfg(feature = "test-knobs")]
fn fake_helper_mode(raw: &[OsString]) -> Option<ExitCode> {
    let (first, rest) = raw.split_first()?;
    if first != "--as-fake-helper" {
        return None;
    }
    let delay = match rest {
        [flag, ms] if flag == "--test-helper-start-delay-ms" => {
            ms.to_str().and_then(|s| s.parse::<u64>().ok())
        }
        _ => None,
    };
    let code = tp_door::run_fake_helper(delay, None);
    Some(ExitCode::from(u8::try_from(code).unwrap_or(1)))
}

#[cfg(not(feature = "test-knobs"))]
fn fake_helper_mode(_raw: &[OsString]) -> Option<ExitCode> {
    None
}

/// Knobs given to a build without the feature are ignored (said once on stderr).
#[cfg(not(feature = "test-knobs"))]
fn warn_knobs(o: &Opts) {
    let knobs = o.extra_root.is_some() || o.relay_retry_ms.is_some() || o.sync_retry_ms.is_some();
    let helper = o.fake_helper || o.helper_start_delay_ms.is_some();
    let front = o.auth_timeout_ms.is_some()
        || o.rate_limit.is_some()
        || o.test_web_root.is_some()
        || o.vsc_call_timeout_ms.is_some()
        || o.pair_approval_ms.is_some()
        || o.test_echo;
    if o.test || knobs || helper || front {
        let _ = writeln!(
            std::io::stderr(),
            "tp-door: test knobs need a build with the test-knobs feature; ignored"
        );
    }
}

#[cfg(feature = "test-knobs")]
fn warn_knobs(_o: &Opts) {}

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

/// `{"t":"fatal","message"}` on stdout, exit code 1.
fn fatal(out: &mut std::io::Stdout, message: &str) -> ExitCode {
    let fatal = json!({"t": "fatal", "message": message});
    let _ = writeln!(out, "{fatal}");
    let _ = out.flush();
    ExitCode::from(1)
}

/// SIGINT, SIGTERM and SIGHUP end the door cleanly (exit 0): they are blocked in every
/// thread and taken by one waiting thread (`sigwait`), which stops the door and exits.
#[cfg(unix)]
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

/// `TERMPOCKET_PTYD_SPAWN=child`: terminal hosts are plain child processes.
fn plain_child() -> bool {
    std::env::var_os("TERMPOCKET_PTYD_SPAWN").is_some_and(|v| v == "child")
}

/// `--launch-probe <exe> <out.json>` (absolute paths): the started ptyd keeps running (the probe
/// checks that it survives the end of its Task Scheduler task); its folders are `<out>.home`.
fn probe(exe: &OsStr, out: &OsStr) -> ExitCode {
    let (Some(exe), Some(out)) = (absolute(exe), absolute(out)) else {
        let _ = writeln!(std::io::stderr(), "{}", opts::USAGE);
        return ExitCode::from(2);
    };
    let found = match launch_probe(&exe, &out.with_extension("home")) {
        Ok(found) => found,
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "launch probe failed: {e}");
            return ExitCode::from(1);
        }
    };
    if let Err(e) = std::fs::write(&out, found.to_string()) {
        let _ = writeln!(std::io::stderr(), "could not write {}: {e}", out.display());
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

fn absolute(value: &OsStr) -> Option<PathBuf> {
    let path = PathBuf::from(value);
    path.is_absolute().then_some(path)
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
