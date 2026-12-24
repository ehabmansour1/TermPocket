//! `tp-svc --config <dir> --data <dir> [--pipe <name>] [--sync-key-file <path>] [--ptyd <exe>]
//! [--node-fallback <node> <script>]`: runs the file services alone (for the conformance suite).
//! Prints the handoff line, then runs until stdin closes. The sync key file holds the key's stored
//! form; it is read on each use of the key. `--ptyd` and `--node-fallback` give the services a
//! terminal host (termpocket-ptyd, or the engine's Node host); `TERMPOCKET_PTYD_SPAWN=child`
//! starts it as a plain child process, so a test ends it with tp-svc.
//!
//! `tp-svc --launch-probe <exe> <out.json>` starts `exe` the way the app starts termpocket-ptyd
//! (outside every job) and writes `{"inJob","method","pid"}` (the CI Task Scheduler probe).

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use serde_json::json;
use tp_services::{launch_probe, start, Config, PtydConfig};

const USAGE: &str = "usage: tp-svc --config <dir> --data <dir> [--pipe <name>] \
                     [--sync-key-file <path>] [--ptyd <exe>] [--node-fallback <node> <script>] \
                     (absolute paths), or tp-svc --launch-probe <exe> <out.json>";

/// The ptyd a test names is used whatever its version.
const ANY_PTYD: &str = "0.0.0";

struct Args {
    config_dir: PathBuf,
    data_dir: PathBuf,
    pipe: Option<String>,
    sync_key_file: Option<PathBuf>,
    ptyd: Option<PathBuf>,
    node_fallback: Option<(PathBuf, PathBuf)>,
}

fn main() -> ExitCode {
    let raw: Vec<OsString> = std::env::args_os().skip(1).collect();
    if let [flag, exe, out] = raw.as_slice() {
        if flag == "--launch-probe" {
            return probe(exe, out);
        }
    }
    let Some(args) = parse_args(&raw) else {
        let _ = writeln!(std::io::stderr(), "{USAGE}");
        return ExitCode::from(2);
    };
    let config = Config {
        config_dir: args.config_dir.clone(),
        data_dir: args.data_dir,
        pipe: args.pipe,
        bind_pipe: true,
        version: env!("CARGO_PKG_VERSION").to_string(),
        log: None,
    };
    let mut out = std::io::stdout();
    let services = match start(config) {
        Ok(services) => services,
        Err(message) => return fatal(&mut out, &message),
    };
    if let Some(file) = args.sync_key_file {
        services.set_key_provider(Arc::new(move || read_key(&file)));
    }
    if args.ptyd.is_some() || args.node_fallback.is_some() {
        let ptyd = PtydConfig {
            exe: args.ptyd,
            version: ANY_PTYD.to_string(),
            config_dir: args.config_dir,
            node_fallback: args.node_fallback,
            plain_child: plain_child(),
        };
        if let Err(message) = services.set_ptyd(ptyd) {
            services.shutdown();
            return fatal(&mut out, &message);
        }
    }
    let line = match services.handoff_line() {
        Ok(line) => line,
        Err(message) => {
            services.shutdown();
            return fatal(&mut out, &message);
        }
    };
    let _ = out.write_all(line.as_bytes());
    let _ = out.flush();
    let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
    services.shutdown();
    ExitCode::SUCCESS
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

/// `--launch-probe <exe> <out.json>`: the started ptyd keeps running (the probe checks that it
/// survives the end of its Task Scheduler task); its folders are `<out>.home`.
fn probe(exe: &OsStr, out: &OsStr) -> ExitCode {
    let (Some(exe), Some(out)) = (absolute(exe), absolute(out)) else {
        let _ = writeln!(std::io::stderr(), "{USAGE}");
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

/// The stored form in `file` (trimmed); no file (or an empty one) → no key.
fn read_key(file: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(file) {
        Ok(text) if text.trim().is_empty() => Ok(None),
        Ok(text) => Ok(Some(text.trim().to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("could not read the sync key file: {e}")),
    }
}

/// `--config` and `--data` (absolute) are required; `--pipe`, `--sync-key-file`, `--ptyd` and
/// `--node-fallback` (absolute paths) are optional.
fn parse_args(raw: &[OsString]) -> Option<Args> {
    let mut config_dir = None;
    let mut data_dir = None;
    let mut pipe = None;
    let mut sync_key_file = None;
    let mut ptyd = None;
    let mut node_fallback = None;
    let mut rest = raw;
    loop {
        match rest {
            [] => break,
            [flag, node, script, tail @ ..] if flag == "--node-fallback" => {
                node_fallback = Some((absolute(node)?, absolute(script)?));
                rest = tail;
            }
            [flag, value, tail @ ..] => {
                match flag.to_str()? {
                    "--config" => config_dir = Some(absolute(value)?),
                    "--data" => data_dir = Some(absolute(value)?),
                    "--pipe" => pipe = Some(value.to_str()?.to_string()),
                    "--sync-key-file" => sync_key_file = Some(absolute(value)?),
                    "--ptyd" => ptyd = Some(absolute(value)?),
                    _ => return None,
                }
                rest = tail;
            }
            [_] => return None,
        }
    }
    Some(Args {
        config_dir: config_dir?,
        data_dir: data_dir?,
        pipe,
        sync_key_file,
        ptyd,
        node_fallback,
    })
}

fn absolute(value: &OsStr) -> Option<PathBuf> {
    let path = PathBuf::from(value);
    path.is_absolute().then_some(path)
}
