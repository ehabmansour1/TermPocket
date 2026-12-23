//! Info files: `<data>/ptyd/ptyd-<V>.json` (ptyd) and `<config>/ptyhost.json` (Node format, also
//! written by the newest ptyd's legacy face). Both are JSON with 2-space indentation, written to
//! a temporary file and renamed, readable by the user only.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::util::{atomic_write, protect_file};

const UTF8_BOM: &[u8; 3] = b"\xEF\xBB\xBF";

/// The ptyd info file (written after the bind and the adoption import).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PtydInfo {
    pub pid: u32,
    pub pipe: String,
    pub secret: String,
    pub started_at: u64,
    pub version: String,
    pub protocol: u8,
    pub exe: String,
    pub data_dir: String,
    pub boot_id: String,
}

/// `ptyhost.json` exactly as `ptyhost.js` writes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyInfo {
    pub pid: u32,
    pub pipe: String,
    pub secret: String,
    #[serde(default)]
    pub started_at: u64,
    #[serde(default)]
    pub version: String,
    #[serde(default = "protocol_one")]
    pub protocol: u8,
}

fn protocol_one() -> u8 {
    1
}

fn read_body(path: &Path) -> Option<Vec<u8>> {
    let bytes = std::fs::read(path).ok()?;
    match bytes.strip_prefix(UTF8_BOM) {
        Some(rest) => Some(rest.to_vec()),
        None => Some(bytes),
    }
}

/// A ptyd info file; `None` when it is missing or malformed.
pub fn read_ptyd(path: &Path) -> Option<PtydInfo> {
    serde_json::from_slice(&read_body(path)?).ok()
}

/// Writes a ptyd info file (pretty, atomic, user-only).
pub fn write_ptyd(path: &Path, i: &PtydInfo) -> Result<(), String> {
    let text = match serde_json::to_string_pretty(i) {
        Ok(t) => t,
        Err(e) => return Err(format!("could not encode the info file: {e}")),
    };
    write_private(path, text.as_bytes())
}

/// `ptyhost.json` (a UTF-8 BOM is skipped); `None` when it is missing or malformed.
pub fn read_legacy(path: &Path) -> Option<LegacyInfo> {
    serde_json::from_slice(&read_body(path)?).ok()
}

/// `JSON.stringify({pid, pipe, secret, startedAt, version, protocol}, null, 2)`, byte for byte
/// (no trailing newline).
pub fn legacy_json(i: &LegacyInfo) -> String {
    serde_json::to_string_pretty(i).unwrap_or_default()
}

/// Writes `ptyhost.json` (atomic, user-only).
pub fn write_legacy(path: &Path, i: &LegacyInfo) -> Result<(), String> {
    write_private(path, legacy_json(i).as_bytes())
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    atomic_write(path, bytes)?;
    protect_file(path)
}

/// Removes an info file (either format) only while its `secret` is still `secret`.
pub fn remove_if_secret(path: &Path, secret: &str) {
    let Some(body) = read_body(path) else {
        return;
    };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return;
    };
    let theirs = v.get("secret").and_then(serde_json::Value::as_str);
    if theirs.is_some_and(|s| crate::auth::ct_eq(s, secret)) {
        let _ = std::fs::remove_file(path);
    }
}

/// Every readable `<data>/ptyd/ptyd-*.json`, highest version first.
pub fn list_ptyd(data_dir: &Path) -> Vec<(PathBuf, PtydInfo)> {
    let Ok(entries) = std::fs::read_dir(data_dir.join("ptyd")) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("ptyd-") || !name.ends_with(".json") {
            continue;
        }
        let path = entry.path();
        if let Some(info) = read_ptyd(&path) {
            out.push((path, info));
        }
    }
    out.sort_by(|a, b| version_cmp(&b.1.version, &a.1.version));
    out
}

/// Numeric dotted-version order (`2.10.0` > `2.9.1`); a pre-release (`2.0.0-rc1`) sorts before
/// its release; non-numeric parts compare as text.
pub fn version_cmp(a: &str, b: &str) -> Ordering {
    let (core_a, pre_a) = split_pre(a);
    let (core_b, pre_b) = split_pre(b);
    let mut pa = core_a.split('.');
    let mut pb = core_b.split('.');
    loop {
        let ord = match (pa.next(), pb.next()) {
            (None, None) => break,
            (x, y) => part_cmp(x.unwrap_or("0"), y.unwrap_or("0")),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    match (pre_a, pre_b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(x), Some(y)) => x.cmp(y),
    }
}

fn split_pre(v: &str) -> (&str, Option<&str>) {
    match v.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (v, None),
    }
}

fn part_cmp(a: &str, b: &str) -> Ordering {
    match (a.parse::<u64>(), b.parse::<u64>()) {
        (Ok(x), Ok(y)) => x.cmp(&y),
        _ => a.cmp(b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_json_matches_node() {
        let info = LegacyInfo {
            pid: 1,
            pipe: r"\\.\pipe\termpocket-ptyhost-0123456789abcdef".to_string(),
            secret: "S".to_string(),
            started_at: 2,
            version: "1.0.0".to_string(),
            protocol: 1,
        };
        let want = concat!(
            "{\n",
            "  \"pid\": 1,\n",
            "  \"pipe\": \"\\\\\\\\.\\\\pipe\\\\termpocket-ptyhost-0123456789abcdef\",\n",
            "  \"secret\": \"S\",\n",
            "  \"startedAt\": 2,\n",
            "  \"version\": \"1.0.0\",\n",
            "  \"protocol\": 1\n",
            "}"
        );
        let got = legacy_json(&info);
        assert_eq!(got, want);
        assert_eq!(got.lines().count(), 8);
    }

    #[test]
    fn files_round_trip_and_remove_by_secret() {
        let dir = std::env::temp_dir().join(format!("tp-ipc-info-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let info = PtydInfo {
            pid: 7,
            pipe: "p".to_string(),
            secret: "sec".to_string(),
            started_at: 5,
            version: "2.0.0".to_string(),
            protocol: 2,
            exe: "x".to_string(),
            data_dir: "d".to_string(),
            boot_id: "w1".to_string(),
        };
        let path = crate::names::ptyd_info(&dir, "2.0.0");
        write_ptyd(&path, &info).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("{\n  \"pid\": 7,\n  \"pipe\": \"p\""));
        assert!(text.contains("\"dataDir\": \"d\""));
        assert_eq!(read_ptyd(&path), Some(info.clone()));
        let older = PtydInfo {
            version: "1.9.0".to_string(),
            ..info.clone()
        };
        write_ptyd(&crate::names::ptyd_info(&dir, "1.9.0"), &older).unwrap();
        let listed = list_ptyd(&dir);
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].1.version, "2.0.0");
        remove_if_secret(&path, "other");
        assert!(path.exists());
        remove_if_secret(&path, "sec");
        assert!(!path.exists());

        let legacy = dir.join("ptyhost.json");
        std::fs::write(
            &legacy,
            b"\xEF\xBB\xBF{\"pid\":3,\"pipe\":\"q\",\"secret\":\"s\"}",
        )
        .unwrap();
        let read = read_legacy(&legacy).unwrap();
        assert_eq!((read.pid, read.protocol), (3, 1));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn versions() {
        assert_eq!(version_cmp("2.10.0", "2.9.1"), Ordering::Greater);
        assert_eq!(version_cmp("2.0.0", "2.0.0"), Ordering::Equal);
        assert_eq!(version_cmp("2.0", "2.0.0"), Ordering::Equal);
        assert_eq!(version_cmp("1.9.0", "2.0.0"), Ordering::Less);
        assert_eq!(version_cmp("2.0.0-rc1", "2.0.0"), Ordering::Less);
    }
}
