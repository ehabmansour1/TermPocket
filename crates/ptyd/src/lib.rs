//! `termpocket-ptyd`: the TermPocket terminal host. ConPTY (Windows) and openpty (macOS)
//! sessions that outlive the app, served over the v1 pipe protocol of `agent/src/ptyhost.js`
//! and its v2 extensions, with scrollback on disk, dormant sessions after a restart,
//! adoption of older hosts and a legacy face for old clients.
//!
//! - [`server`]: the process, the pipe, connections and their queues; [`ops`]: requests.
//! - [`registry`] / [`session`]: sessions and their output pipeline; [`ring`], [`store`]: the
//!   in-memory ring and the on-disk log, snapshot and meta.
//! - `pty_win` / `pty_unix`: the PTY layer; [`shell`]: shells, arguments and environment.
//! - [`vt`], [`snapshot`], [`sniff`]: the terminal model (WP3); [`seed`]: the sanitized `seed`
//!   of a spawn (handoff).
//! - [`adopt`], [`legacy`], [`dormant`], [`boot`], [`procs`], [`cwd`], [`claude`]: WP2.

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

mod adopt;
mod boot;
mod claude;
mod cwd;
mod dormant;
mod legacy;
mod log;
mod ops;
mod opts;
mod procs;
#[cfg(unix)]
mod pty_unix;
#[cfg(windows)]
mod pty_win;
mod registry;
mod replygate;
mod ring;
mod seed;
mod server;
mod session;
mod shell;
mod snapshot;
mod sniff;
mod store;
mod vt;

use std::io::Write;

/// Runs the command line of this process and returns the exit code:
///
/// ```text
/// termpocket-ptyd [serve] --home <config> --data <data> …    (the host, see opts.rs)
/// termpocket-ptyd hook claude --dir <session dir>
/// termpocket-ptyd conlist <pid>
/// termpocket-ptyd snapshot-file --in <raw file> --cols C --rows R [--lines N] [--resize CxR]
/// termpocket-ptyd --version
/// ```
pub fn run() -> i32 {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    dispatch(&args)
}

fn dispatch(args: &[String]) -> i32 {
    let rest = args.get(1..).unwrap_or_default();
    match args.first().map(String::as_str) {
        Some("hook") => claude::run_hook(rest),
        Some("conlist") => procs::run_conlist(rest),
        Some("snapshot-file") => snapshot::snapshot_file(rest),
        Some("--version") => {
            let mut out = std::io::stdout();
            let _ = writeln!(out, "{}", opts::PTYD_VERSION);
            let _ = out.flush();
            0
        }
        Some("serve") => server::run(rest),
        _ => server::run(args),
    }
}
