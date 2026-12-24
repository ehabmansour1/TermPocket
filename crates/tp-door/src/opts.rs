//! The `tp-door` binary's arguments (the conformance suite's svc binary on the `door` stack):
//! `--config|--home <dir> --data <dir> [--pipe <name>] [--sync-key-file <path>] [--ptyd <exe>]
//! [--node-fallback <node> <script>] [--helper-dir <dir>] [--demo-dir <dir>]`, plus the test
//! knobs `--test`, `--test-extra-root <pem>`, `--test-relay-retry-ms <n>`, `--test-sync-retry-ms
//! <n>` (honoured only in a build with the `test-knobs` feature). Paths must be absolute.

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

pub const USAGE: &str = "usage: tp-door --config <dir> --data <dir> [--pipe <name>] \
                         [--sync-key-file <path>] [--ptyd <exe>] \
                         [--node-fallback <node> <script>] [--helper-dir <dir>] \
                         [--demo-dir <dir>] [--test] [--test-extra-root <pem>] \
                         [--test-relay-retry-ms <n>] [--test-sync-retry-ms <n>] (absolute paths)";

/// The parsed arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Opts {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub pipe: Option<String>,
    pub sync_key_file: Option<PathBuf>,
    pub ptyd: Option<PathBuf>,
    pub node_fallback: Option<(PathBuf, PathBuf)>,
    pub helper_dir: Option<PathBuf>,
    pub demo_dir: Option<PathBuf>,
    pub test: bool,
    pub extra_root: Option<PathBuf>,
    pub relay_retry_ms: Option<u64>,
    pub sync_retry_ms: Option<u64>,
}

fn absolute(value: &OsStr) -> Option<PathBuf> {
    let path = PathBuf::from(value);
    path.is_absolute().then_some(path)
}

fn millis(value: &OsStr) -> Option<u64> {
    value.to_str()?.parse::<u64>().ok().filter(|n| *n > 0)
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
            [flag, node, script, tail @ ..] if flag == "--node-fallback" => {
                o.node_fallback = Some((absolute(node)?, absolute(script)?));
                rest = tail;
            }
            [flag, value, tail @ ..] => {
                match flag.to_str()? {
                    "--config" | "--home" => config_dir = Some(absolute(value)?),
                    "--data" => data_dir = Some(absolute(value)?),
                    "--pipe" => o.pipe = Some(value.to_str()?.to_string()),
                    "--sync-key-file" => o.sync_key_file = Some(absolute(value)?),
                    "--ptyd" => o.ptyd = Some(absolute(value)?),
                    "--helper-dir" => o.helper_dir = Some(absolute(value)?),
                    "--demo-dir" => o.demo_dir = Some(absolute(value)?),
                    "--test-extra-root" => o.extra_root = Some(absolute(value)?),
                    "--test-relay-retry-ms" => o.relay_retry_ms = Some(millis(value)?),
                    "--test-sync-retry-ms" => o.sync_retry_ms = Some(millis(value)?),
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
        let (home, data, node, script) = (abs("home"), abs("data"), abs("node"), abs("a.js"));
        let raw = args(&[
            "--home",
            &home,
            "--data",
            &data,
            "--pipe",
            "p1",
            "--test",
            "--node-fallback",
            &node,
            &script,
            "--test-relay-retry-ms",
            "200",
        ]);
        let o = parse(&raw).unwrap();
        assert_eq!(o.config_dir, PathBuf::from(&home));
        assert_eq!(o.data_dir, PathBuf::from(&data));
        assert_eq!(o.pipe.as_deref(), Some("p1"));
        assert!(o.test);
        assert_eq!(
            o.node_fallback,
            Some((PathBuf::from(&node), PathBuf::from(&script)))
        );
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
    }
}
