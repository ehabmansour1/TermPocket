//! `<log-dir>/ptyd-<V>.log`: `ISO LEVEL [ptyd <pid>] msg`, rotated to `.1` at 1 MB. Never
//! terminal content, never a secret. DEBUG lines only with `--debug`.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tp_ipc::util::{lock, now_ms};

const ROTATE_AT: u64 = 1024 * 1024;

/// A cheap, cloneable handle on the log file. Logging never fails the caller.
#[derive(Clone)]
pub(crate) struct Log {
    inner: Arc<Inner>,
}

struct Inner {
    path: Option<PathBuf>,
    debug: bool,
    file: Mutex<()>,
}

impl Log {
    pub(crate) fn open(dir: &Path, version: &str, debug: bool) -> Log {
        let _ = std::fs::create_dir_all(dir);
        Log {
            inner: Arc::new(Inner {
                path: Some(dir.join(format!("ptyd-{version}.log"))),
                debug,
                file: Mutex::new(()),
            }),
        }
    }

    /// A log that writes nowhere (subcommands and tests).
    #[cfg(test)]
    pub(crate) fn none() -> Log {
        Log {
            inner: Arc::new(Inner {
                path: None,
                debug: false,
                file: Mutex::new(()),
            }),
        }
    }

    pub(crate) fn info(&self, msg: &str) {
        self.write("INFO ", msg);
    }

    pub(crate) fn warn(&self, msg: &str) {
        self.write("WARN ", msg);
    }

    pub(crate) fn error(&self, msg: &str) {
        self.write("ERROR", msg);
    }

    pub(crate) fn debug(&self, msg: &str) {
        if self.inner.debug {
            self.write("DEBUG", msg);
        }
    }

    fn write(&self, level: &str, msg: &str) {
        let Some(path) = &self.inner.path else {
            return;
        };
        let line = format!(
            "{} {level} [ptyd {}] {msg}\n",
            iso_utc(now_ms()),
            std::process::id()
        );
        let _guard = lock(&self.inner.file);
        if std::fs::metadata(path).is_ok_and(|m| m.len() > ROTATE_AT) {
            let mut old = path.clone().into_os_string();
            old.push(".1");
            let _ = std::fs::rename(path, PathBuf::from(old));
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path);
        if let Ok(mut file) = file {
            let _ = file.write_all(line.as_bytes());
        }
    }
}

/// `2026-12-23T09:12:00.123Z` (as JS `toISOString`).
pub(crate) fn iso_utc(ms: u64) -> String {
    let secs = ms / 1000;
    let millis = ms % 1000;
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rem = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Days since 1970-01-01 → (year, month, day) (H. Hinnant's algorithm).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (
        y,
        u32::try_from(m).unwrap_or(1),
        u32::try_from(d).unwrap_or(1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_dates() {
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_utc(1_766_400_000_123), "2025-12-22T10:40:00.123Z");
        assert_eq!(iso_utc(951_782_400_000), "2000-02-29T00:00:00.000Z");
    }

    #[test]
    fn writes_and_rotates() {
        let dir = std::env::temp_dir().join(format!("ptyd-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let log = Log::open(&dir, "9.9.9", false);
        log.info("hello");
        log.debug("hidden");
        let text = std::fs::read_to_string(dir.join("ptyd-9.9.9.log")).unwrap();
        assert!(text.contains(" INFO  [ptyd "));
        assert!(text.ends_with("] hello\n"));
        assert!(!text.contains("hidden"));
        Log::none().error("nowhere");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
