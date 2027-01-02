//! The editor windows' plan: their labels and what was open last, without any window code
//! (wins.rs opens them).
//!
//! `<data>/open-windows.json` keeps the editor windows that are open: `{v: 1, windows: [{label,
//! machineId, ws}]}`, the last used one last. wins.rs writes it whenever a window shows something
//! else or closes, never while the app quits, so the next start opens the same windows again.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::machines::{self, LOCAL_ID};
use crate::updplan::write_atomic;

/// The first editor window's label (all of them match the `wb-*` capability).
pub const MAIN_LABEL: &str = "wb-main";
const FILE_NAME: &str = "open-windows.json";
/// At most this many windows open again at a start.
const MAX_RESTORED: usize = 12;
/// A workspace id is at most this long (commands.rs).
const MAX_WS: usize = 64;

/// What an editor window shows: a PC and maybe one of its folders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Place {
    /// The window's label: the window-state plugin keeps its bounds by it.
    pub label: String,
    pub machine_id: String,
    #[serde(default)]
    pub ws: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Doc {
    v: u32,
    windows: Vec<Place>,
}

/// The label of a new editor window: `wb-main`, else the lowest free `wb-2`, `wb-3`, … (so a
/// second window comes back where the last second window was).
pub fn free_label(taken: impl Fn(&str) -> bool) -> String {
    if !taken(MAIN_LABEL) {
        return MAIN_LABEL.to_string();
    }
    let mut n: u32 = 2;
    loop {
        let label = format!("wb-{n}");
        if !taken(&label) {
            return label;
        }
        n += 1;
    }
}

/// A label `free_label` makes.
fn valid_label(label: &str) -> bool {
    if label == MAIN_LABEL {
        return true;
    }
    let number = label.strip_prefix("wb-").unwrap_or_default();
    let digits = number.bytes().all(|b| b.is_ascii_digit());
    (1..=4).contains(&number.len()) && digits
}

fn valid_ws(ws: &str) -> bool {
    let ok = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    !ws.is_empty() && ws.len() <= MAX_WS && ws.bytes().all(ok)
}

fn valid(place: &Place) -> bool {
    let id = place.machine_id.as_str();
    let machine = id == LOCAL_ID || machines::check_id(id).is_ok();
    let ws = place.ws.as_deref().is_none_or(valid_ws);
    machine && ws && valid_label(&place.label)
}

/// The windows of open-windows.json's `text` that can open again: valid ones, each label and each
/// folder once, the last used ones when there are too many.
fn parse(text: &str) -> Vec<Place> {
    let doc: Doc = match serde_json::from_str(text) {
        Ok(doc) => doc,
        Err(_) => return Vec::new(),
    };
    let mut places: Vec<Place> = Vec::new();
    for place in doc.windows.into_iter().filter(valid) {
        let twice = places.iter().any(|p| {
            let folder = p.machine_id == place.machine_id && p.ws == place.ws;
            p.label == place.label || (place.ws.is_some() && folder)
        });
        if !twice {
            places.push(place);
        }
    }
    let extra = places.len().saturating_sub(MAX_RESTORED);
    places.split_off(extra)
}

/// The windows that were open last (none: no file, or it cannot be read).
pub fn read(data_dir: &Path) -> Vec<Place> {
    parse(&fs::read_to_string(data_dir.join(FILE_NAME)).unwrap_or_default())
}

/// Keeps the windows that are open now.
pub fn write(data_dir: &Path, places: &[Place]) -> Result<(), String> {
    let windows = places.to_vec();
    let body = serde_json::to_string(&Doc { v: 1, windows });
    let body = body.map_err(|e| e.to_string())?;
    write_atomic(&data_dir.join(FILE_NAME), &format!("{body}\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(label: &str, machine: &str, ws: Option<&str>) -> Place {
        Place {
            label: label.to_string(),
            machine_id: machine.to_string(),
            ws: ws.map(str::to_string),
        }
    }

    #[test]
    fn labels_fill_the_gaps() {
        assert_eq!(free_label(|_| false), "wb-main");
        assert_eq!(free_label(|l| l == "wb-main"), "wb-2");
        let taken = ["wb-main", "wb-2", "wb-4"];
        assert_eq!(free_label(|l| taken.contains(&l)), "wb-3");
        assert_eq!(free_label(|l| l == "wb-2"), "wb-main");
    }

    #[test]
    fn written_windows_come_back() {
        let id = uuid::Uuid::new_v4();
        let dir = std::env::temp_dir().join(format!("tp-winplan-{id}"));
        assert!(read(&dir).is_empty());
        let places = [
            place("wb-2", "local", Some("0123456789abcdef")),
            place("wb-main", "pc-1", None),
        ];
        write(&dir, &places).unwrap();
        assert_eq!(read(&dir), places);
        write(&dir, &[]).unwrap();
        assert!(read(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bad_or_double_windows_are_left_out() {
        assert!(parse("").is_empty());
        assert!(parse("[]").is_empty());
        let windows = vec![
            place("wb-main", "local", Some("aaaa")),
            place("wb-main", "local", Some("bbbb")),
            place("wb-2", "local", Some("aaaa")),
            place("wb-3", "local", Some("../x")),
            place("wb-4", "no/pc", None),
            place("update", "local", None),
            place("wb-", "local", None),
            place("wb-5", "local", None),
            place("wb-6", "local", None),
        ];
        let text = serde_json::to_string(&Doc { v: 1, windows }).unwrap();
        let labels: Vec<String> = parse(&text).into_iter().map(|p| p.label).collect();
        assert_eq!(labels, ["wb-main", "wb-5", "wb-6"]);
    }

    #[test]
    fn too_many_windows_keep_the_last_used() {
        let label = |n: usize| format!("wb-{}", n + 2);
        let windows: Vec<Place> = (0..20).map(|n| place(&label(n), "local", None)).collect();
        let text = serde_json::to_string(&Doc { v: 1, windows }).unwrap();
        let places = parse(&text);
        assert_eq!(places.len(), MAX_RESTORED);
        assert_eq!(places[MAX_RESTORED - 1].label, label(19));
    }
}
