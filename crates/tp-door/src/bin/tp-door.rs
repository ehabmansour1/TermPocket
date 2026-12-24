//! `tp-door`: tp-services plus the door in Proxy mode, without the app (the conformance suite's
//! svc binary on the `door` stack, m67 §11.3). Prints the door pipe's handoff line, then the
//! door's managed lines, on stdout; logs on stderr; reads control lines on stdin and exits 0 when
//! stdin closes (terminals keep running in termpocket-ptyd). A start failure prints
//! `{"t":"fatal","message"}` and exits 1. With the `test-knobs` feature, `tp-door
//! --as-fake-helper [--test-helper-start-delay-ms <n>]` is the scripted windows helper the door
//! starts for `--fake-helper`.

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::ffi::OsString;
use std::io::{BufRead, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use serde_json::json;
use tp_door::opts::{self, Opts};
use tp_door::{DoorConfig, DoorMode, LineFn, LogFn};
use tp_services::{Config, PtydConfig};

/// The ptyd a test names is used whatever its version.
const ANY_PTYD: &str = "0.0.0";
/// A control line longer than this is dropped (index.js keeps a 64 KiB tail).
const MAX_CONTROL: usize = 64 * 1024;

fn main() -> ExitCode {
    let raw: Vec<OsString> = std::env::args_os().skip(1).collect();
    if let Some(code) = fake_helper_mode(&raw) {
        return code;
    }
    let Some(o) = opts::parse(&raw) else {
        let _ = writeln!(std::io::stderr(), "{}", opts::USAGE);
        return ExitCode::from(2);
    };
    let mut out = std::io::stdout();
    let log: LogFn = Arc::new(|line: &str| {
        let _ = writeln!(std::io::stderr(), "{line}");
    });
    let config = Config {
        config_dir: o.config_dir.clone(),
        data_dir: o.data_dir.clone(),
        pipe: None,
        bind_pipe: false,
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
        Err(message) => {
            services.shutdown();
            return fatal(&mut out, &message);
        }
    };
    match door.handoff_line() {
        Ok(line) => {
            let mut stdout = out.lock();
            let _ = stdout.write_all(line.as_bytes());
            let _ = stdout.flush();
        }
        Err(message) => {
            door.stop();
            services.shutdown();
            return fatal(&mut out, &message);
        }
    }
    read_control(&door);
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
        mode: DoorMode::Proxy {
            pipe: o.pipe.clone(),
        },
        web_root: None,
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
    if o.test || knobs || helper {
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

/// `TERMPOCKET_PTYD_SPAWN=child`: terminal hosts are plain child processes.
fn plain_child() -> bool {
    std::env::var_os("TERMPOCKET_PTYD_SPAWN").is_some_and(|v| v == "child")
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
