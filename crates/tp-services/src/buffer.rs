//! `buffer.*` (hot exit): unsaved editor content per workspace, one file per path in
//! `<data>/workspaces/<ws>/buffers/<key>.json`.
//!
//! A client restores a buffer silently only when its `origin` (a random id the client keeps) is
//! its own; `device` is only a label. Buffers older than 30 days are pruned on load.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{json, Value};

use crate::error::{SvcError, SvcResult};
use crate::params::{content_str, hash_param, HashParam};
use crate::pathsafe::{resolve, resolve_param, Access};
use crate::svccore::{Caller, Core, Workspace};
use crate::util::{atomic_write, display, hex, is_id_byte, is_lower_hex, json_bytes, load_json};
use crate::util::{lock, now_ms, quarantine, sha256, str_of};

/// One buffer is at most 4 MiB.
const MAX_BUFFER: u64 = 4 * 1024 * 1024;
/// At most 200 buffers per workspace.
const MAX_COUNT: usize = 200;
/// At most 64 MiB of buffers per workspace.
const MAX_TOTAL: u64 = 64 * 1024 * 1024;
/// Buffers older than 30 days are dropped when the workspace loads.
const MAX_AGE_MS: u64 = 30 * 24 * 60 * 60 * 1000;

/// The buffers of one workspace, without their content.
pub struct BufferIndex {
    entries: HashMap<String, BufMeta>,
}

struct BufMeta {
    path: String,
    base_hash: Option<String>,
    saved_at: u64,
    device: String,
    origin: String,
    size: u64,
}

/// The file key of a path: 16 hex of sha256(path), lowercased first on Windows and macOS.
fn key_for(path: &str) -> String {
    let mut folded = path.to_string();
    if cfg!(any(windows, target_os = "macos")) {
        folded = folded.to_lowercase();
    }
    let digest = hex(&sha256(folded.as_bytes()));
    digest.get(..16).unwrap_or_default().to_string()
}

fn buffer_file(w: &Workspace, key: &str) -> PathBuf {
    w.dir.join("buffers").join(format!("{key}.json"))
}

fn load_index(core: &Core, w: &Workspace) -> BufferIndex {
    let mut entries = HashMap::new();
    let Ok(list) = std::fs::read_dir(w.dir.join("buffers")) else {
        return BufferIndex { entries };
    };
    let now = now_ms();
    for entry in list.flatten() {
        let file = entry.path();
        let Some(key) = file_key(&file) else {
            continue;
        };
        let Some(meta) = read_meta(core, &file) else {
            continue;
        };
        if now.saturating_sub(meta.saved_at) > MAX_AGE_MS {
            let _ = std::fs::remove_file(&file);
            continue;
        }
        entries.insert(key, meta);
    }
    BufferIndex { entries }
}

/// `<16 hex>.json` → the key.
fn file_key(file: &std::path::Path) -> Option<String> {
    let name = file.file_name()?.to_str()?;
    let key = name.strip_suffix(".json")?;
    let valid = key.len() == 16 && key.bytes().all(is_lower_hex);
    valid.then(|| key.to_string())
}

fn read_meta(core: &Core, file: &std::path::Path) -> Option<BufMeta> {
    let value = match load_json(file) {
        Ok(v) => v?,
        Err(line) => {
            core.log(&line);
            return None;
        }
    };
    let meta = parse_meta(&value);
    if meta.is_none() {
        core.log(&quarantine(file));
    }
    meta
}

fn parse_meta(v: &Value) -> Option<BufMeta> {
    let path = v.get("path")?.as_str()?.to_string();
    let content = v.get("content")?.as_str()?;
    let saved_at = v.get("savedAt")?.as_u64()?;
    let base_hash = v.get("baseHash").and_then(Value::as_str);
    Some(BufMeta {
        path,
        base_hash: base_hash.map(str::to_string),
        saved_at,
        device: str_of(v, "device").to_string(),
        origin: str_of(v, "origin").to_string(),
        size: content.len() as u64,
    })
}

/// `origin` when it is `^[A-Za-z0-9_-]{8,64}$`, else "" (`workspace.focus` uses the same rule).
pub(crate) fn origin_param(p: &Value) -> String {
    let origin = str_of(p, "origin");
    let valid = (8..=64).contains(&origin.len()) && origin.bytes().all(is_id_byte);
    if !valid {
        return String::new();
    }
    origin.to_string()
}

fn no_buffer(path: &str) -> SvcError {
    let message = format!("there is no unsaved buffer for {path}");
    SvcError::new("E_NOTFOUND", message)
}

/// The per-workspace limits, not counting the buffer `key` replaces.
fn check_limits(index: &BufferIndex, key: &str, size: u64) -> Result<(), SvcError> {
    let mut count = 0;
    let mut total = 0;
    for (k, meta) in &index.entries {
        if k != key {
            count += 1;
            total += meta.size;
        }
    }
    if count >= MAX_COUNT {
        let message = format!("this folder has too many unsaved buffers (limit {MAX_COUNT})");
        return Err(SvcError::new("E_TOOBIG", message));
    }
    if total + size > MAX_TOTAL {
        let what = "the unsaved buffers of this folder";
        return Err(SvcError::too_big(what, total + size, MAX_TOTAL));
    }
    Ok(())
}

/// `buffer.put {ws, path, baseHash, content, origin?}` → `{path, savedAt}`.
pub fn put(core: &Arc<Core>, p: &Value, caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    let target = resolve_param(&w, p, "path", Access::Read)?;
    let base_hash = match hash_param(p, "baseHash")? {
        HashParam::Hash(hash) => Some(hash),
        HashParam::Absent | HashParam::Null => None,
    };
    let content = content_str(p, "content")?;
    let size = content.len() as u64;
    if size > MAX_BUFFER {
        return Err(SvcError::too_big("the unsaved buffer", size, MAX_BUFFER));
    }
    let origin = origin_param(p);
    let key = key_for(&target.display);
    let saved_at = now_ms();
    let stored = json!({
        "v": 1,
        "path": target.display,
        "baseHash": base_hash,
        "content": content,
        "savedAt": saved_at,
        "device": caller.device,
        "origin": origin,
        "client": caller.client,
    });
    {
        let mut guard = lock(&w.buffers);
        let index = guard.get_or_insert_with(|| load_index(core, &w));
        check_limits(index, &key, size)?;
        let file = buffer_file(&w, &key);
        if let Err(e) = atomic_write(&file, &json_bytes(&stored)) {
            return Err(SvcError::io("write", &display(&file), &e));
        }
        let meta = BufMeta {
            path: target.display.clone(),
            base_hash,
            saved_at,
            device: caller.device.clone(),
            origin,
            size,
        };
        index.entries.insert(key, meta);
    }
    emit_changed(core, &w.ws, caller, &target.display, "put", saved_at);
    Ok(json!({"path": target.display, "savedAt": saved_at}))
}

/// `buffer.list {ws}` → the buffers without content, newest first.
pub fn list(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    let mut guard = lock(&w.buffers);
    let index = guard.get_or_insert_with(|| load_index(core, &w));
    let mut metas: Vec<&BufMeta> = index.entries.values().collect();
    metas.sort_by_key(|m| std::cmp::Reverse(m.saved_at));
    let out: Vec<Value> = metas.into_iter().map(meta_value).collect();
    Ok(Value::Array(out))
}

fn meta_value(m: &BufMeta) -> Value {
    json!({
        "path": m.path,
        "baseHash": m.base_hash,
        "savedAt": m.saved_at,
        "device": m.device,
        "origin": m.origin,
        "size": m.size,
    })
}

/// `buffer.get {ws, path}` → the buffer with its content, or E_NOTFOUND.
pub fn get(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    let target = resolve_param(&w, p, "path", Access::Read)?;
    let key = key_for(&target.display);
    let file = buffer_file(&w, &key);
    let mut guard = lock(&w.buffers);
    let index = guard.get_or_insert_with(|| load_index(core, &w));
    if !index.entries.contains_key(&key) {
        return Err(no_buffer(&target.display));
    }
    let stored = match load_json(&file) {
        Ok(Some(v)) => v,
        Ok(None) => Value::Null,
        Err(line) => {
            core.log(&line);
            Value::Null
        }
    };
    let Some(content) = stored.get("content").and_then(Value::as_str) else {
        index.entries.remove(&key);
        return Err(no_buffer(&target.display));
    };
    Ok(json!({
        "path": str_of(&stored, "path"),
        "baseHash": stored.get("baseHash").and_then(Value::as_str),
        "content": content,
        "savedAt": stored.get("savedAt").and_then(Value::as_u64).unwrap_or(0),
        "device": str_of(&stored, "device"),
        "origin": str_of(&stored, "origin"),
    }))
}

/// `buffer.drop {ws, path}` → true (also when there was none).
pub fn drop_buffer(core: &Arc<Core>, p: &Value, caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    let target = resolve_param(&w, p, "path", Access::Read)?;
    let key = key_for(&target.display);
    let file = buffer_file(&w, &key);
    let existed = {
        let mut guard = lock(&w.buffers);
        let index = guard.get_or_insert_with(|| load_index(core, &w));
        let existed = index.entries.remove(&key).is_some();
        if let Err(e) = std::fs::remove_file(&file) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(SvcError::io("delete", &display(&file), &e));
            }
        }
        existed
    };
    if existed {
        emit_changed(core, &w.ws, caller, &target.display, "drop", now_ms());
    }
    Ok(Value::Bool(true))
}

/// Some editor (any window, any device) holds unsaved changes for this path: a read-only lookup
/// in the workspace's buffer index (or its files when the index is not loaded yet). The path is
/// absolute or relative to the first root, spelled as `buffer.put` stores it.
pub(crate) fn has_buffer(w: &Workspace, rel_or_abs: &std::path::Path) -> bool {
    let input = display(rel_or_abs);
    let Ok(target) = resolve(w, &input, Access::Read) else {
        return false;
    };
    let key = key_for(&target.display);
    if let Some(index) = lock(&w.buffers).as_ref() {
        return index.entries.contains_key(&key);
    }
    buffer_file(w, &key).is_file()
}

fn emit_changed(core: &Core, ws: &str, caller: &Caller, path: &str, op: &str, saved_at: u64) {
    let by = json!({"client": caller.client, "device": caller.device});
    let payload = json!({
        "path": path,
        "op": op,
        "savedAt": saved_at,
        "device": caller.device,
        "by": by,
    });
    core.emit_ws(ws, "buffer.changed", payload);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svccore::test_core;

    fn setup(name: &str) -> (Arc<Core>, PathBuf, String) {
        let (core, base) = test_core(name);
        let dir = base.join("proj");
        std::fs::create_dir_all(&dir).unwrap();
        let info = crate::workspace::open_folder(&core, &dir).unwrap();
        let ws = info["ws"].as_str().unwrap().to_string();
        (core, base, ws)
    }

    #[test]
    fn put_list_get_drop() {
        let (core, base, ws) = setup("buffer-basic");
        let me = Caller::test(1, "c1");
        let hash = "b".repeat(64);
        let origin = "origin-1234";
        let p = json!({
            "ws": ws,
            "path": "a.txt",
            "baseHash": hash,
            "content": "hi",
            "origin": origin,
        });
        let put_result = put(&core, &p, &me).unwrap();
        assert!(put_result["path"].as_str().unwrap().ends_with("a.txt"));
        let p = json!({
            "ws": ws,
            "path": "b.txt",
            "baseHash": null,
            "content": "",
            "origin": "bad",
        });
        put(&core, &p, &me).unwrap();
        let listed = list(&core, &json!({"ws": ws}), &me).unwrap();
        assert_eq!(listed.as_array().unwrap().len(), 2);
        let a = listed
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["path"].as_str().unwrap().ends_with("a.txt"))
            .unwrap();
        assert_eq!(a["baseHash"], hash.as_str());
        assert_eq!(a["origin"], origin);
        assert_eq!(a["device"], "device-c1");
        assert_eq!(a["size"], 2);
        let got = get(&core, &json!({"ws": ws, "path": "a.txt"}), &me).unwrap();
        assert_eq!(got["content"], "hi");
        assert_eq!(got["origin"], origin);
        let b = get(&core, &json!({"ws": ws, "path": "b.txt"}), &me).unwrap();
        assert_eq!(b["origin"], "");
        assert_eq!(b["baseHash"], Value::Null);
        let w = core.workspace_by_id(&ws).unwrap();
        *lock(&w.buffers) = None;
        let reloaded = list(&core, &json!({"ws": ws}), &me).unwrap();
        assert_eq!(reloaded.as_array().unwrap().len(), 2);
        let drop_p = json!({"ws": ws, "path": "a.txt"});
        assert_eq!(drop_buffer(&core, &drop_p, &me).unwrap(), json!(true));
        assert_eq!(drop_buffer(&core, &drop_p, &me).unwrap(), json!(true));
        let e = get(&core, &drop_p, &me).err().unwrap();
        assert_eq!(e.code, "E_NOTFOUND");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn has_buffer_sees_loaded_and_unloaded_indexes() {
        let (core, base, ws) = setup("buffer-has");
        let me = Caller::test(1, "c1");
        let w = core.workspace_by_id(&ws).unwrap();
        let root = w.roots[0].clone();
        let rel = std::path::Path::new("src/a.txt");
        assert!(!has_buffer(&w, rel));
        let p = json!({"ws": ws, "path": "src/a.txt", "content": "unsaved"});
        put(&core, &p, &me).unwrap();
        assert!(has_buffer(&w, rel));
        assert!(has_buffer(&w, &root.join("src").join("a.txt")));
        assert!(!has_buffer(&w, std::path::Path::new("src/b.txt")));
        *lock(&w.buffers) = None;
        assert!(has_buffer(&w, rel), "found through the buffer files");
        assert!(!has_buffer(&w, std::path::Path::new("../x.txt")));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn keys_fold_case_where_the_file_system_does() {
        let lower = key_for("/x/readme.md");
        let upper = key_for("/x/README.md");
        let folds = cfg!(any(windows, target_os = "macos"));
        assert_eq!(lower == upper, folds);
        assert_eq!(lower.len(), 16);
        assert_ne!(key_for("/x/a"), key_for("/x/b"));
    }

    #[test]
    fn limits() {
        let (core, base, ws) = setup("buffer-limits");
        let me = Caller::test(1, "c1");
        let big = "x".repeat(4 * 1024 * 1024 + 1);
        let p = json!({"ws": ws, "path": "big.txt", "baseHash": null, "content": big});
        assert_eq!(put(&core, &p, &me).err().unwrap().code, "E_TOOBIG");
        for i in 0..MAX_COUNT {
            let p = json!({"ws": ws, "path": format!("f{i}.txt"), "content": "x"});
            put(&core, &p, &me).unwrap();
        }
        let p = json!({"ws": ws, "path": "one-more.txt", "content": "x"});
        assert_eq!(put(&core, &p, &me).err().unwrap().code, "E_TOOBIG");
        let p = json!({"ws": ws, "path": "f0.txt", "content": "replaced"});
        assert!(put(&core, &p, &me).is_ok());
        let p = json!({"ws": ws, "path": "x.txt", "baseHash": "nothex", "content": ""});
        assert_eq!(put(&core, &p, &me).err().unwrap().code, "E_BADPARAM");
        let p = json!({"ws": ws, "path": "../x.txt", "content": ""});
        assert_eq!(put(&core, &p, &me).err().unwrap().code, "E_OUTSIDE");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn old_buffers_are_pruned_on_load() {
        let (core, base, ws) = setup("buffer-prune");
        let me = Caller::test(1, "c1");
        let p = json!({"ws": ws, "path": "keep.txt", "content": "k"});
        put(&core, &p, &me).unwrap();
        let w = core.workspace_by_id(&ws).unwrap();
        let old_name = format!("{}.json", "0".repeat(16));
        let old_file = w.dir.join("buffers").join(old_name);
        let saved_at = now_ms() - 31 * 24 * 60 * 60 * 1000;
        let old = json!({"v": 1, "path": "old.txt", "content": "o", "savedAt": saved_at});
        std::fs::write(&old_file, old.to_string()).unwrap();
        *lock(&w.buffers) = None;
        let listed = list(&core, &json!({"ws": ws}), &me).unwrap();
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert!(!old_file.exists());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
