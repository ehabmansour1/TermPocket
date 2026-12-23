//! Command line of `termpocket-ptyd [serve]`.
//!
//! ```text
//! termpocket-ptyd [serve] --home <config> --data <data> [--pipe P] [--info F] [--log-dir D]
//!                 [--scrollback N] [--first-id N] [--idle-ms N] [--v1-info F] [--no-adopt]
//!                 [--no-legacy] [--no-cwd-probe] [--debug] [--no-history]
//!                 [--test [--test-boot-id X] [--test-version V] [--test-path DIR]
//!                         [--test-log-cap N] [--test-total-cap N] [--test-now-offset MS]
//!                         [--test-panic-vt SID] [--test-end-session]]
//! ```
//!
//! As in `ptyhost.js`, a value that starts with `--` reads as `"true"`, and numbers use JS
//! `Number(x) || default`. `--test-*` flags are ignored without `--test`. `--home` and `--data`
//! are required: ptyd never derives the user's real folders by itself.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::path::PathBuf;

/// The ptyd version (D28): names the pipe, the info and lock files and the runtime folder.
pub(crate) const PTYD_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Log files rotate past this (7.5 MiB).
const LOG_CAP: u64 = 7 * 1024 * 1024 + 512 * 1024;
/// All session folders together stay under this.
const TOTAL_CAP: u64 = 1024 * 1024 * 1024;
const SCROLLBACK_DEFAULT: usize = 262_144;
const SCROLLBACK_MIN: usize = 1024;
const IDLE_MS_DEFAULT: u64 = 600_000;

#[derive(Clone, Debug)]
pub(crate) struct Opts {
    /// The config folder (`<config>`, where `ptyhost.json` lives).
    pub home: PathBuf,
    /// The data folder (`<data>`).
    pub data: PathBuf,
    /// `--data` as given (it keys the pipe name).
    pub data_arg: String,
    pub pipe: Option<String>,
    pub info: Option<PathBuf>,
    pub log_dir: PathBuf,
    pub scrollback: usize,
    pub first_id: u64,
    pub idle_ms: u64,
    pub v1_info: Option<PathBuf>,
    pub no_adopt: bool,
    pub no_legacy: bool,
    pub no_cwd_probe: bool,
    pub debug: bool,
    pub no_history: bool,
    pub test: bool,
    pub test_boot_id: Option<String>,
    /// The version this process runs as: `CARGO_PKG_VERSION`, or `--test-version` under `--test`.
    pub version: String,
    pub test_path: Option<PathBuf>,
    pub log_cap: u64,
    pub total_cap: u64,
    pub test_now_offset: i64,
    pub test_panic_vt: Option<String>,
    pub test_end_session: bool,
}

/// `--name value` pairs and bare flags, as `ptyhost.js` `parseArgs` reads them.
fn pairs(args: &[String]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(a) = args.get(i) {
        if let Some(key) = a.strip_prefix("--") {
            match args.get(i + 1) {
                Some(v) if !v.starts_with("--") => {
                    out.push((key.to_string(), v.clone()));
                    i += 1;
                }
                _ => out.push((key.to_string(), "true".to_string())),
            }
        }
        i += 1;
    }
    out
}

/// JS `Number(v) || dflt` for a positive integer flag.
fn number(v: Option<&String>, dflt: u64) -> u64 {
    let Some(v) = v else {
        return dflt;
    };
    match v.trim().parse::<f64>() {
        Ok(n) if n.is_finite() && n >= 1.0 => n.floor() as u64,
        _ => dflt,
    }
}

fn flag(v: Option<&String>) -> bool {
    v.is_some_and(|s| s != "false" && s != "0")
}

pub(crate) fn parse(args: &[String]) -> Result<Opts, String> {
    let list = pairs(args);
    let get = |k: &str| list.iter().rev().find(|(n, _)| n == k).map(|(_, v)| v);
    let value = |k: &str| get(k).filter(|v| v.as_str() != "true");
    let Some(home) = value("home").map(PathBuf::from) else {
        return Err("--home <config folder> is required".to_string());
    };
    let Some(data_arg) = value("data").cloned() else {
        return Err("--data <data folder> is required".to_string());
    };
    let data = PathBuf::from(&data_arg);
    let test = flag(get("test"));
    let t = |k: &str| if test { value(k) } else { None };
    let scrollback = number(get("scrollback"), SCROLLBACK_DEFAULT as u64);
    let scrollback = usize::try_from(scrollback)
        .unwrap_or(SCROLLBACK_DEFAULT)
        .max(SCROLLBACK_MIN);
    let offset = t("test-now-offset").and_then(|v| v.trim().parse::<i64>().ok());
    Ok(Opts {
        log_dir: value("log-dir").map_or_else(|| data.join("logs"), PathBuf::from),
        home,
        data,
        data_arg,
        pipe: value("pipe").cloned(),
        info: value("info").map(PathBuf::from),
        scrollback,
        first_id: number(get("first-id"), 1),
        idle_ms: number(get("idle-ms"), IDLE_MS_DEFAULT),
        v1_info: value("v1-info").map(PathBuf::from),
        no_adopt: flag(get("no-adopt")),
        no_legacy: flag(get("no-legacy")),
        no_cwd_probe: flag(get("no-cwd-probe")),
        debug: flag(get("debug")),
        no_history: flag(get("no-history")),
        test,
        test_boot_id: t("test-boot-id").cloned(),
        version: t("test-version")
            .cloned()
            .unwrap_or_else(|| PTYD_VERSION.to_string()),
        test_path: t("test-path").map(PathBuf::from),
        log_cap: number(t("test-log-cap"), LOG_CAP),
        total_cap: number(t("test-total-cap"), TOTAL_CAP),
        test_now_offset: offset.unwrap_or(0),
        test_panic_vt: t("test-panic-vt").cloned(),
        test_end_session: test && flag(get("test-end-session")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn home_and_data_are_required() {
        assert!(parse(&args("--data D")).is_err());
        assert!(parse(&args("--home H")).is_err());
        assert!(parse(&args("--home --data D")).is_err());
        let o = parse(&args("serve --home H --data D")).unwrap();
        assert_eq!(o.home, PathBuf::from("H"));
        assert_eq!(o.data_arg, "D");
        assert_eq!(o.log_dir, PathBuf::from("D").join("logs"));
        assert_eq!(o.scrollback, 262_144);
        assert_eq!(o.idle_ms, 600_000);
        assert_eq!(o.first_id, 1);
        assert_eq!(o.version, PTYD_VERSION);
    }

    #[test]
    fn node_style_values() {
        let line = "--home H --data D --pipe --first-id 7 --idle-ms x --scrollback 5";
        let o = parse(&args(line)).unwrap();
        assert_eq!(o.pipe, None);
        assert_eq!(o.first_id, 7);
        assert_eq!(o.idle_ms, 600_000);
        assert_eq!(o.scrollback, 1024);
    }

    #[test]
    fn test_flags_need_test() {
        let line = "--home H --data D --test-version 1.9.0 --test-log-cap 65536 --test-end-session";
        let o = parse(&args(line)).unwrap();
        assert_eq!(o.version, PTYD_VERSION);
        assert_eq!(o.log_cap, LOG_CAP);
        assert!(!o.test_end_session);
        let o = parse(&args(&format!("{line} --test --test-now-offset -5000"))).unwrap();
        assert_eq!(o.version, "1.9.0");
        assert_eq!(o.log_cap, 65_536);
        assert!(o.test_end_session);
        assert_eq!(o.test_now_offset, -5000);
    }
}
