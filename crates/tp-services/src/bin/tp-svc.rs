//! `tp-svc --config <dir> --data <dir> [--pipe <name>]`: runs the file services alone (for the
//! conformance suite). Prints the handoff line, then runs until stdin closes.

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use serde_json::json;
use tp_services::{start, Config};

const USAGE: &str = "usage: tp-svc --config <dir> --data <dir> [--pipe <name>] (absolute paths)";

struct Args {
    config_dir: PathBuf,
    data_dir: PathBuf,
    pipe: Option<String>,
}

fn main() -> ExitCode {
    let raw: Vec<OsString> = std::env::args_os().skip(1).collect();
    let Some(args) = parse_args(&raw) else {
        let _ = writeln!(std::io::stderr(), "{USAGE}");
        return ExitCode::from(2);
    };
    let config = Config {
        config_dir: args.config_dir,
        data_dir: args.data_dir,
        pipe: args.pipe,
        version: env!("CARGO_PKG_VERSION").to_string(),
        log: None,
    };
    let mut out = std::io::stdout();
    let services = match start(config) {
        Ok(services) => services,
        Err(message) => {
            let fatal = json!({"t": "fatal", "message": message});
            let _ = writeln!(out, "{fatal}");
            let _ = out.flush();
            return ExitCode::from(1);
        }
    };
    let _ = out.write_all(services.handoff_line().as_bytes());
    let _ = out.flush();
    let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
    services.shutdown();
    ExitCode::SUCCESS
}

/// `--config` and `--data` (absolute) are required; `--pipe` is optional.
fn parse_args(raw: &[OsString]) -> Option<Args> {
    let mut config_dir = None;
    let mut data_dir = None;
    let mut pipe = None;
    let mut rest = raw;
    while let [flag, value, tail @ ..] = rest {
        match flag.to_str()? {
            "--config" => config_dir = Some(absolute(value)?),
            "--data" => data_dir = Some(absolute(value)?),
            "--pipe" => pipe = Some(value.to_str()?.to_string()),
            _ => return None,
        }
        rest = tail;
    }
    if !rest.is_empty() {
        return None;
    }
    Some(Args {
        config_dir: config_dir?,
        data_dir: data_dir?,
        pipe,
    })
}

fn absolute(value: &OsStr) -> Option<PathBuf> {
    let path = PathBuf::from(value);
    path.is_absolute().then_some(path)
}
