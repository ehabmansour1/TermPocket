//! The `tp-door` binary's arguments (the conformance suite's engine binary, m67 §11.3, and the
//! app's `engine` subcommand): `--config|--home <dir> --data <dir> [--sync-key-file <path>]
//! [--ptyd <exe>] [--helper-dir <dir>] [--demo-dir <dir>] [--web-root <dir>] [--serve]`, plus the
//! test knobs `--test`, `--test-extra-root <pem>`, `--test-relay-retry-ms <n>`,
//! `--test-sync-retry-ms <n>`, `--fake-helper`, `--test-helper-start-delay-ms <n>` (honoured only
//! in a build with the `test-knobs` feature). Paths must be absolute. The door is always the front
//! door: `--serve` (M7) is accepted and changes nothing; `--pipe` went with the Proxy mode (WP7
//! Phase C) and `--node-fallback` with the Node terminal host (M6b), both are refused.
//!
//! The front door's knobs (m67 §11.6, honoured only with `--test`) are
//! `--test-auth-timeout-ms <n>`, `--test-rate-limit <max>,<windowMs>`, `--test-web-root <dir>`,
//! `--test-vsc-call-timeout-ms <n>`, `--test-pair-approval-ms <n>` and `--test-echo`.

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

pub const USAGE: &str = "usage: tp-door --config <dir> --data <dir> [--sync-key-file <path>] \
                         [--ptyd <exe>] [--helper-dir <dir>] [--demo-dir <dir>] [--serve] \
                         [--web-root <dir>] [--test] [--test-extra-root <pem>] \
                         [--test-relay-retry-ms <n>] [--test-sync-retry-ms <n>] \
                         [--fake-helper] [--test-helper-start-delay-ms <n>] \
                         [--test-auth-timeout-ms <n>] [--test-rate-limit <max>,<windowMs>] \
                         [--test-web-root <dir>] [--test-vsc-call-timeout-ms <n>] \
                         [--test-pair-approval-ms <n>] [--test-echo] (absolute paths), \
                         or tp-door --launch-probe <exe> <out.json> (absolute paths)";

/// The parsed arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Opts {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub sync_key_file: Option<PathBuf>,
    pub ptyd: Option<PathBuf>,
    pub helper_dir: Option<PathBuf>,
    pub demo_dir: Option<PathBuf>,
    pub test: bool,
    pub extra_root: Option<PathBuf>,
    pub relay_retry_ms: Option<u64>,
    pub sync_retry_ms: Option<u64>,
    /// `--fake-helper`: the scripted helper instead of winhelper.ps1.
    pub fake_helper: bool,
    pub helper_start_delay_ms: Option<u64>,
    /// `--serve` was given (M7). It changes nothing: the door is always the front door.
    pub serve: bool,
    pub web_root: Option<PathBuf>,
    pub auth_timeout_ms: Option<u64>,
    /// `--test-rate-limit max,windowMs`.
    pub rate_limit: Option<(u32, u64)>,
    pub test_web_root: Option<PathBuf>,
    pub vsc_call_timeout_ms: Option<u64>,
    pub pair_approval_ms: Option<u64>,
    pub test_echo: bool,
}

fn absolute(value: &OsStr) -> Option<PathBuf> {
    let path = PathBuf::from(value);
    path.is_absolute().then_some(path)
}

fn millis(value: &OsStr) -> Option<u64> {
    value.to_str()?.parse::<u64>().ok().filter(|n| *n > 0)
}

/// A front-door knob: a whole number of milliseconds from 1 to 3600000 (index.js `knobMs`).
fn knob_ms(value: &OsStr) -> Option<u64> {
    let text = value.to_str()?;
    let digits = !text.is_empty() && text.len() <= 7 && text.bytes().all(|b| b.is_ascii_digit());
    let n = text.parse::<u64>().ok().filter(|_| digits)?;
    (1..=3_600_000).contains(&n).then_some(n)
}

/// `^(\d{1,6}),(\d{1,9})$`, both at least 1.
fn rate_limit(value: &OsStr) -> Option<(u32, u64)> {
    let (max, window) = value.to_str()?.split_once(',')?;
    let digits =
        |s: &str, n: usize| (1..=n).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(max, 6) || !digits(window, 9) {
        return None;
    }
    let (max, window) = (max.parse::<u32>().ok()?, window.parse::<u64>().ok()?);
    (max >= 1 && window >= 1).then_some((max, window))
}

/// A directory knob: relative to the working directory when not absolute (`path.resolve`).
fn resolved(value: &OsStr) -> Option<PathBuf> {
    let path = PathBuf::from(value);
    if path.as_os_str().is_empty() {
        return None;
    }
    if path.is_absolute() {
        return Some(path);
    }
    std::env::current_dir().ok().map(|dir| dir.join(path))
}

/// The arguments after the program name; `None` → print [`USAGE`].
pub fn parse(raw: &[OsString]) -> Option<Opts> {
    let mut config_dir = None;
    let mut data_dir = None;
    let mut o = Opts::default();
    let mut rest = raw;
    loop {
        match rest {
            [] => break,
            [flag, tail @ ..] if flag == "--test" => {
                o.test = true;
                rest = tail;
            }
            [flag, tail @ ..] if flag == "--fake-helper" => {
                o.fake_helper = true;
                rest = tail;
            }
            [flag, tail @ ..] if flag == "--serve" => {
                o.serve = true;
                rest = tail;
            }
            [flag, tail @ ..] if flag == "--test-echo" => {
                o.test_echo = true;
                rest = tail;
            }
            [flag, value, tail @ ..] => {
                match flag.to_str()? {
                    "--config" | "--home" => config_dir = Some(absolute(value)?),
                    "--data" => data_dir = Some(absolute(value)?),
                    "--sync-key-file" => o.sync_key_file = Some(absolute(value)?),
                    "--ptyd" => o.ptyd = Some(absolute(value)?),
                    "--helper-dir" => o.helper_dir = Some(absolute(value)?),
                    "--demo-dir" => o.demo_dir = Some(absolute(value)?),
                    "--test-extra-root" => o.extra_root = Some(absolute(value)?),
                    "--test-relay-retry-ms" => o.relay_retry_ms = Some(millis(value)?),
                    "--test-sync-retry-ms" => o.sync_retry_ms = Some(millis(value)?),
                    "--test-helper-start-delay-ms" => {
                        o.helper_start_delay_ms = Some(millis(value)?);
                    }
                    "--web-root" => o.web_root = Some(absolute(value)?),
                    "--test-auth-timeout-ms" => o.auth_timeout_ms = Some(knob_ms(value)?),
                    "--test-rate-limit" => o.rate_limit = Some(rate_limit(value)?),
                    "--test-web-root" => o.test_web_root = Some(resolved(value)?),
                    "--test-vsc-call-timeout-ms" => o.vsc_call_timeout_ms = Some(knob_ms(value)?),
                    "--test-pair-approval-ms" => o.pair_approval_ms = Some(knob_ms(value)?),
                    _ => return None,
                }
                rest = tail;
            }
            [_] => return None,
        }
    }
    o.config_dir = config_dir?;
    o.data_dir = data_dir?;
    Some(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    fn abs(name: &str) -> String {
        let path = std::env::temp_dir().join(name);
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn parses_the_conformance_arguments() {
        let (home, data, helper) = (abs("home"), abs("data"), abs("helper"));
        let raw = args(&[
            "--home",
            &home,
            "--data",
            &data,
            "--test",
            "--helper-dir",
            &helper,
            "--fake-helper",
            "--test-helper-start-delay-ms",
            "300",
            "--test-relay-retry-ms",
            "200",
        ]);
        let o = parse(&raw).unwrap();
        assert_eq!(o.config_dir, PathBuf::from(&home));
        assert_eq!(o.data_dir, PathBuf::from(&data));
        assert!(o.test);
        assert_eq!(o.helper_dir, Some(PathBuf::from(&helper)));
        assert!(o.fake_helper);
        assert_eq!(o.helper_start_delay_ms, Some(300));
        assert_eq!(o.relay_retry_ms, Some(200));
        assert_eq!(o.sync_retry_ms, None);
    }

    #[test]
    fn refuses_bad_arguments() {
        let (home, data) = (abs("home"), abs("data"));
        assert!(parse(&args(&["--config", &home])).is_none(), "no --data");
        assert!(
            parse(&args(&["--config", "rel", "--data", &data])).is_none(),
            "relative"
        );
        assert!(parse(&args(&["--config", &home, "--data", &data, "--bogus", "x"])).is_none());
        let zero: [&str; 6] = [
            "--config",
            &home,
            "--data",
            &data,
            "--test-sync-retry-ms",
            "0",
        ];
        assert!(parse(&args(&zero)).is_none());
        assert!(parse(&args(&["--config", &home, "--data"])).is_none());
        let node = abs("node");
        let gone: [&str; 7] = [
            "--config",
            &home,
            "--data",
            &data,
            "--node-fallback",
            &node,
            &node,
        ];
        assert!(parse(&args(&gone)).is_none(), "--node-fallback is gone");
        let pipe: [&str; 6] = ["--config", &home, "--data", &data, "--pipe", "p1"];
        assert!(parse(&args(&pipe)).is_none(), "--pipe is gone");
    }

    #[test]
    fn parses_the_serve_arguments() {
        let (home, data, web) = (abs("home"), abs("data"), abs("web"));
        let raw = args(&[
            "--serve",
            "--test",
            "--home",
            &home,
            "--data",
            &data,
            "--web-root",
            &web,
            "--test-auth-timeout-ms",
            "1500",
            "--test-rate-limit",
            "3,60000",
            "--test-vsc-call-timeout-ms",
            "3600000",
            "--test-pair-approval-ms",
            "1",
            "--test-echo",
            "--test-web-root",
            "fixture",
        ]);
        let o = parse(&raw).unwrap();
        assert!(o.serve && o.test && o.test_echo);
        assert_eq!(o.web_root, Some(PathBuf::from(&web)));
        assert_eq!(o.auth_timeout_ms, Some(1500));
        assert_eq!(o.rate_limit, Some((3, 60_000)));
        assert_eq!(o.vsc_call_timeout_ms, Some(3_600_000));
        assert_eq!(o.pair_approval_ms, Some(1));
        let fixture = o.test_web_root.unwrap();
        assert!(fixture.is_absolute() && fixture.ends_with("fixture"));
        assert!(
            !parse(&args(&["--home", &home, "--data", &data]))
                .unwrap()
                .serve
        );
    }

    #[test]
    fn refuses_bad_knobs() {
        for v in ["0", "3600001", "1.5", "-1", "", "1e3", "12345678"] {
            assert_eq!(knob_ms(OsStr::new(v)), None, "{v}");
        }
        for v in [
            "0,1",
            "1,0",
            "1234567,1",
            "1,1234567890",
            "1",
            ",1",
            "1,",
            "a,1",
            "1,2,3",
        ] {
            assert_eq!(rate_limit(OsStr::new(v)), None, "{v}");
        }
        assert_eq!(
            rate_limit(OsStr::new("999999,999999999")),
            Some((999_999, 999_999_999))
        );
        let (home, data) = (abs("home"), abs("data"));
        let relative: [&str; 6] = ["--config", &home, "--data", &data, "--web-root", "web"];
        assert!(
            parse(&args(&relative)).is_none(),
            "--web-root must be absolute"
        );
    }
}
