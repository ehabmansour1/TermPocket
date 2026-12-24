//! `state.*`: one JSON document per workspace (`editors`, `viewState`, `terminals`), stored in
//! `<data>/workspaces/<ws>/state.json`. The last writer wins per top-level key.

use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::error::{SvcError, SvcResult};
use crate::svccore::{Caller, Core, Workspace};
use crate::util::{atomic_write, display, json_bytes, load_json, lock, now_ms, quarantine};

/// At most this many top-level keys.
const MAX_KEYS: usize = 64;
/// The serialised document is at most 1 MiB.
const MAX_BYTES: u64 = 1024 * 1024;
/// `state.changed` carries the changed values while their JSON is at most this long.
const MAX_EVENT_VALUES: usize = 32 * 1024;

/// The loaded document and its revision.
pub struct StateDoc {
    pub rev: u64,
    pub doc: Map<String, Value>,
}

/// The keys to set and to delete.
type Patch = (Map<String, Value>, Vec<String>);

fn empty() -> StateDoc {
    StateDoc {
        rev: 0,
        doc: Map::new(),
    }
}

fn load(core: &Core, w: &Workspace) -> StateDoc {
    let file = w.dir.join("state.json");
    let value = match load_json(&file) {
        Ok(Some(v)) => v,
        Ok(None) => return empty(),
        Err(line) => {
            core.log(&line);
            return empty();
        }
    };
    let rev = value.get("rev").and_then(Value::as_u64);
    let doc = value.get("doc").and_then(Value::as_object);
    let (Some(rev), Some(doc)) = (rev, doc) else {
        core.log(&quarantine(&file));
        return empty();
    };
    StateDoc {
        rev,
        doc: doc.clone(),
    }
}

/// `state.get {ws}` → `{rev, doc}` (rev 0 and `{}` for a new workspace).
pub fn get(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    let mut guard = lock(&w.state);
    let state = guard.get_or_insert_with(|| load(core, &w));
    Ok(json!({"rev": state.rev, "doc": state.doc}))
}

/// `state.patch {ws, set?, del?}` → `{rev}`; emits `state.changed` to the room, with the changed
/// values when they are small.
pub fn patch(core: &Arc<Core>, p: &Value, caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    let change = patch_params(p)?;
    let rev = apply(core, &w, &change)?;
    let (set, del) = change;
    let keys: Vec<String> = set.keys().cloned().chain(del.iter().cloned()).collect();
    let by = json!({"client": caller.client, "device": caller.device});
    let mut payload = json!({"rev": rev, "keys": keys, "by": by});
    if let (Some((values, deleted)), Value::Object(map)) = (changed(set, del), &mut payload) {
        map.insert("values".to_string(), values);
        map.insert("deleted".to_string(), deleted);
    }
    core.emit_ws(&w.ws, "state.changed", payload);
    Ok(json!({"rev": rev}))
}

/// The event's `values` (`{key: value}` of the keys set) and `deleted` (the keys deleted; a key
/// both set and deleted is deleted), or None when the values' JSON is over [`MAX_EVENT_VALUES`]
/// (the clients read the document again).
fn changed(mut values: Map<String, Value>, del: Vec<String>) -> Option<(Value, Value)> {
    for key in &del {
        values.remove(key);
    }
    let size = serde_json::to_vec(&values).map_or(usize::MAX, |bytes| bytes.len());
    if size > MAX_EVENT_VALUES {
        return None;
    }
    Some((Value::Object(values), Value::from(del)))
}

/// Applies a patch to a copy, checks the limits, writes `state.json`, then stores it.
fn apply(core: &Core, w: &Workspace, change: &Patch) -> Result<u64, SvcError> {
    let (set, del) = change;
    let mut guard = lock(&w.state);
    let state = guard.get_or_insert_with(|| load(core, w));
    let mut doc = state.doc.clone();
    for (key, value) in set {
        doc.insert(key.clone(), value.clone());
    }
    for key in del {
        doc.remove(key);
    }
    if doc.len() > MAX_KEYS {
        let count = doc.len();
        let message = format!("the state document has {count} keys (limit 64)");
        return Err(SvcError::new("E_TOOBIG", message));
    }
    let size = serde_json::to_vec(&doc).map_or(0, |bytes| bytes.len() as u64);
    if size > MAX_BYTES {
        return Err(SvcError::too_big("the state document", size, MAX_BYTES));
    }
    let rev = state.rev + 1;
    let file = w.dir.join("state.json");
    let stored = json!({"v": 1, "rev": rev, "doc": doc, "updated": now_ms()});
    if let Err(e) = atomic_write(&file, &json_bytes(&stored)) {
        return Err(SvcError::io("write", &display(&file), &e));
    }
    state.rev = rev;
    state.doc = doc;
    Ok(rev)
}

fn patch_params(p: &Value) -> Result<Patch, SvcError> {
    let set = match p.get("set") {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => Some(map.clone()),
        Some(_) => return Err(SvcError::bad_param("set")),
    };
    let del = match p.get("del") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => Some(del_keys(items)?),
        Some(_) => return Err(SvcError::bad_param("del")),
    };
    if set.is_none() && del.is_none() {
        return Err(SvcError::bad_param("set"));
    }
    let set = set.unwrap_or_default();
    if !set.keys().all(|key| valid_key(key)) {
        return Err(SvcError::bad_param("set"));
    }
    Ok((set, del.unwrap_or_default()))
}

fn del_keys(items: &[Value]) -> Result<Vec<String>, SvcError> {
    let mut keys = Vec::with_capacity(items.len());
    for item in items {
        match item.as_str() {
            Some(key) if valid_key(key) => keys.push(key.to_string()),
            _ => return Err(SvcError::bad_param("del")),
        }
    }
    Ok(keys)
}

/// `^[A-Za-z][A-Za-z0-9_.-]{0,63}$`.
fn valid_key(key: &str) -> bool {
    let mut bytes = key.bytes();
    let first = bytes.next().is_some_and(|b| b.is_ascii_alphabetic());
    first && key.len() <= 64 && bytes.all(key_byte)
}

fn key_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-'
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svccore::test_core;

    fn workspace(core: &Arc<Core>, base: &std::path::Path) -> String {
        let dir = base.join("proj");
        std::fs::create_dir_all(&dir).unwrap();
        let info = crate::workspace::open_folder(core, &dir).unwrap();
        info["ws"].as_str().unwrap().to_string()
    }

    #[test]
    fn patches_increment_rev_and_persist() {
        let (core, base) = test_core("state-basic");
        let ws = workspace(&core, &base);
        let me = Caller::test(1, "c1");
        let first = get(&core, &json!({"ws": ws}), &me).unwrap();
        assert_eq!(first, json!({"rev": 0, "doc": {}}));
        let p = json!({"ws": ws, "set": {"editors": {"v": 1}, "terminals": [1]}});
        assert_eq!(patch(&core, &p, &me).unwrap(), json!({"rev": 1}));
        let p = json!({"ws": ws, "set": {"editors": {"v": 2}}, "del": ["terminals"]});
        assert_eq!(patch(&core, &p, &me).unwrap(), json!({"rev": 2}));
        let w = core.workspace_by_id(&ws).unwrap();
        *lock(&w.state) = None;
        let again = get(&core, &json!({"ws": ws}), &me).unwrap();
        assert_eq!(again, json!({"rev": 2, "doc": {"editors": {"v": 2}}}));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn keys_and_limits() {
        let (core, base) = test_core("state-limits");
        let ws = workspace(&core, &base);
        let me = Caller::test(1, "c1");
        let bad = [
            json!({"ws": ws}),
            json!({"ws": ws, "set": []}),
            json!({"ws": ws, "set": {"1abc": 1}}),
            json!({"ws": ws, "set": {"a b": 1}}),
            json!({"ws": ws, "del": [1]}),
            json!({"ws": ws, "set": {"k".repeat(65): 1}}),
        ];
        for p in bad {
            let e = patch(&core, &p, &me).err().unwrap();
            assert_eq!(e.code, "E_BADPARAM", "{p}");
        }
        let ok = json!({"ws": ws, "set": {"a.b_c-9": 1}});
        assert!(patch(&core, &ok, &me).is_ok());
        let huge = "x".repeat(1024 * 1024 + 1);
        let p = json!({"ws": ws, "set": {"big": huge}});
        assert_eq!(patch(&core, &p, &me).err().unwrap().code, "E_TOOBIG");
        let mut many = Map::new();
        for i in 0..65 {
            many.insert(format!("k{i}"), json!(i));
        }
        let p = json!({"ws": ws, "set": many});
        assert_eq!(patch(&core, &p, &me).err().unwrap().code, "E_TOOBIG");
        let doc = get(&core, &json!({"ws": ws}), &me).unwrap();
        assert_eq!(doc["rev"], 1);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn the_room_hears_about_changes() {
        let (core, base) = test_core("state-event");
        let ws = workspace(&core, &base);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let link = core.add_link(tx);
        let other = Caller::test(link, "c2");
        lock(&core.rooms).join(&ws, &other);
        let me = Caller::test(link, "c1");
        let p = json!({"ws": ws, "set": {"editors": {}}});
        patch(&core, &p, &me).unwrap();
        let line: String = rx.try_recv().unwrap();
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["ev"], "state.changed");
        let want = json!({
            "ws": ws,
            "rev": 1,
            "keys": ["editors"],
            "by": {"client": "c1", "device": "device-c1"},
            "values": {"editors": {}},
            "deleted": [],
        });
        assert_eq!(frame["p"], want);
        std::fs::remove_dir_all(&base).unwrap();
    }

    fn next_frame(rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>) -> Value {
        let line = rx.try_recv().unwrap();
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["ev"], "state.changed");
        frame
    }

    #[test]
    fn small_changes_carry_their_values() {
        let (core, base) = test_core("state-values");
        let ws = workspace(&core, &base);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let link = core.add_link(tx);
        let me = Caller::test(link, "c1");
        lock(&core.rooms).join(&ws, &me);
        let set = json!({"editors": {"v": 1}, "gone": 1});
        let p = json!({"ws": ws, "set": set, "del": ["gone", "old"]});
        patch(&core, &p, &me).unwrap();
        let frame = next_frame(&mut rx);
        assert_eq!(frame["p"]["values"], json!({"editors": {"v": 1}}));
        assert_eq!(frame["p"]["deleted"], json!(["gone", "old"]));
        // Over 32 KiB: neither field (the clients read the document again).
        let p = json!({"ws": ws, "set": {"big": "x".repeat(MAX_EVENT_VALUES)}});
        patch(&core, &p, &me).unwrap();
        let frame = next_frame(&mut rx);
        assert_eq!(frame["p"]["keys"], json!(["big"]));
        assert!(frame["p"].get("values").is_none());
        assert!(frame["p"].get("deleted").is_none());
        let p = json!({"ws": ws, "del": ["big"]});
        patch(&core, &p, &me).unwrap();
        let frame = next_frame(&mut rx);
        assert_eq!(frame["p"]["values"], json!({}));
        assert_eq!(frame["p"]["deleted"], json!(["big"]));
        std::fs::remove_dir_all(&base).unwrap();
    }
}
