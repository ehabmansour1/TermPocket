//! Workspace identity (`ws`), `meta.json`, Recent, and the `workspace.*` handlers.
//!
//! `ws` = the first 16 hex characters of sha256(machineId + "\n" + sorted root keys), where a
//! root key is the canonical real path without a trailing separator, lowercased on Windows.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::error::{SvcError, SvcResult};
use crate::params::{clamp_int, opt_str};
use crate::rooms::Member;
use crate::svccore::{touch_recent, Caller, Core, Workspace};
use crate::util::{atomic_write, display, hex, is_lower_hex, json_bytes, load_json, lock};
use crate::util::{now_ms, quarantine, sha256};

/// Recent keeps at most this many workspaces.
const MAX_RECENT: usize = 50;

/// `^[0-9a-f]{16}$`: checked before a `ws` is used anywhere, in particular in a path.
pub fn valid_ws(ws: &str) -> bool {
    ws.len() == 16 && ws.bytes().all(is_lower_hex)
}

/// The key of a canonical root: trailing separators trimmed (except a bare `C:\` or `/`),
/// lowercased on Windows.
pub fn root_key(canon: &Path) -> String {
    let mut key = display(canon);
    while key.len() > 1 && key.ends_with(['/', '\\']) && !is_drive_root(&key) {
        key.pop();
    }
    if cfg!(windows) {
        key = key.to_lowercase();
    }
    key
}

fn is_drive_root(s: &str) -> bool {
    s.len() == 3 && s.as_bytes().get(1) == Some(&b':')
}

/// The id of a workspace with these root keys on this machine.
pub fn ws_id(machine_id: &str, keys: &[String]) -> String {
    let mut keys = keys.to_vec();
    keys.sort();
    keys.dedup();
    let seed = format!("{machine_id}\n{}", keys.join("\n"));
    let digest = hex(&sha256(seed.as_bytes()));
    digest.get(..16).unwrap_or_default().to_string()
}

/// The display name of a root: its folder name (`C:` for a drive root).
fn name_for(root: &Path) -> String {
    if let Some(name) = root.file_name() {
        return name.to_string_lossy().into_owned();
    }
    let text = display(root);
    let trimmed = text.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return text;
    }
    trimmed.to_string()
}

/// `canonicalize(input)`, which must be an existing folder.
fn canonical_root(input: &str) -> Result<PathBuf, SvcError> {
    let path = Path::new(input);
    if !path.is_absolute() {
        return Err(SvcError::bad_param("path"));
    }
    let canon = match dunce::canonicalize(path) {
        Ok(c) => c,
        Err(e) => return Err(SvcError::io("open", input, &e)),
    };
    if !canon.is_dir() {
        let message = format!("{input} is not a folder");
        return Err(SvcError::new("E_NOTDIR", message));
    }
    Ok(canon)
}

fn unknown_ws(ws: &str) -> SvcError {
    let message = format!("unknown workspace {ws}: open the folder again");
    SvcError::new("E_NOWS", message)
}

/// What `meta.json` holds.
struct Meta {
    roots: Vec<PathBuf>,
    name: String,
    machine_id: String,
    created: u64,
    last_opened: u64,
}

fn parse_meta(v: &Value) -> Option<Meta> {
    let list = v.get("roots")?.as_array()?;
    let mut roots = Vec::new();
    for root in list {
        roots.push(PathBuf::from(root.as_str()?));
    }
    if roots.is_empty() {
        return None;
    }
    let name = v.get("name")?.as_str()?.to_string();
    let machine_id = v.get("machineId")?.as_str()?.to_string();
    let created = v.get("created").and_then(Value::as_u64).unwrap_or(0);
    let last_opened = v.get("lastOpened").and_then(Value::as_u64).unwrap_or(0);
    Some(Meta {
        roots,
        name,
        machine_id,
        created,
        last_opened,
    })
}

/// The stored meta of `ws` (already validated); a corrupt file is set aside and reads as unknown.
fn read_meta(core: &Core, ws: &str) -> Option<Meta> {
    let file = core.workspaces_dir().join(ws).join("meta.json");
    let value = match load_json(&file) {
        Ok(v) => v?,
        Err(line) => {
            core.log(&line);
            return None;
        }
    };
    let meta = parse_meta(&value);
    if meta.is_none() {
        core.log(&quarantine(&file));
    }
    meta
}

/// Loads a stored workspace (`ws` is already validated); E_NOWS when it is unknown.
pub fn load(core: &Core, ws: &str) -> Result<Workspace, SvcError> {
    let Some(meta) = read_meta(core, ws) else {
        return Err(unknown_ws(ws));
    };
    let dir = core.workspaces_dir().join(ws);
    let id = ws.to_string();
    Ok(Workspace::new(
        id,
        meta.roots,
        meta.name,
        meta.machine_id,
        dir,
    ))
}

/// Opens a folder: canonical root, `ws`, `meta.json`, the top of Recent, the registry. Every
/// client is told that Recent changed.
fn open_root(core: &Core, input: &str) -> Result<Arc<Workspace>, SvcError> {
    let root = canonical_root(input)?;
    let machine_id = core.machine_id()?;
    let ws = ws_id(&machine_id, &[root_key(&root)]);
    let dir = core.workspaces_dir().join(&ws);
    let now = now_ms();
    let created = read_meta(core, &ws).map_or(now, |m| m.created);
    let name = name_for(&root);
    let meta = json!({
        "v": 1,
        "ws": ws,
        "machineId": machine_id,
        "roots": [display(&root)],
        "name": name,
        "created": created,
        "lastOpened": now,
    });
    let file = dir.join("meta.json");
    if let Err(e) = atomic_write(&file, &json_bytes(&meta)) {
        return Err(SvcError::io("write", &display(&file), &e));
    }
    edit_recent(core, &ws, Some(now))?;
    let w = Workspace::new(ws, vec![root], name, machine_id, dir);
    let w = core.insert_workspace(w);
    core.emit_all("workspace.changed", json!({"reason": "recent"}));
    Ok(w)
}

/// `workspace.open` for the host (no room): the folder's `WorkspaceInfo`.
pub fn open_folder(core: &Arc<Core>, path: &Path) -> Result<Value, SvcError> {
    let w = open_root(core, &display(path))?;
    Ok(info_value(core, &w))
}

/// The `WorkspaceInfo` of a workspace (asks git whether the first root is in a repository).
pub fn info_value(core: &Core, w: &Workspace) -> Value {
    let mut folders = Vec::with_capacity(w.roots.len());
    for root in &w.roots {
        folders.push(json!({"name": name_for(root), "path": display(root)}));
    }
    let first = w.roots.first();
    let missing = first.is_none_or(|r| !r.is_dir());
    let is_git = match first {
        Some(root) if !missing => crate::git::is_repo(root),
        _ => false,
    };
    let last_opened = read_meta(core, &w.ws).map_or(0, |m| m.last_opened);
    json!({
        "ws": w.ws,
        "id": w.ws,
        "machineId": w.machine_id,
        "name": w.name,
        "roots": roots_text(&w.roots),
        "folders": folders,
        "isGit": is_git,
        "missing": missing,
        "activeFile": null,
        "lastOpened": last_opened,
    })
}

fn roots_text(roots: &[PathBuf]) -> Vec<String> {
    let mut out = Vec::with_capacity(roots.len());
    for root in roots {
        out.push(display(root));
    }
    out
}

fn recent_file(core: &Core) -> PathBuf {
    core.workspaces_dir().join("recent.json")
}

/// Recent, newest first: `(ws, lastOpened)`.
fn read_recent(core: &Core) -> Vec<(String, u64)> {
    let value = match load_json(&recent_file(core)) {
        Ok(v) => v.unwrap_or_default(),
        Err(line) => {
            core.log(&line);
            Value::Null
        }
    };
    let mut out: Vec<(String, u64)> = Vec::new();
    let Some(items) = value.get("items").and_then(Value::as_array) else {
        return out;
    };
    for item in items {
        let ws = item.get("ws").and_then(Value::as_str).unwrap_or_default();
        let at = item.get("lastOpened").and_then(Value::as_u64).unwrap_or(0);
        if valid_ws(ws) && !out.iter().any(|(w, _)| w == ws) {
            out.push((ws.to_string(), at));
        }
    }
    out
}

/// Removes `ws` from Recent, then puts it on top when `opened_at` is given.
fn edit_recent(core: &Core, ws: &str, opened_at: Option<u64>) -> Result<(), SvcError> {
    let _gate = lock(&core.recent_gate);
    let mut items = read_recent(core);
    items.retain(|(w, _)| w != ws);
    if let Some(at) = opened_at {
        items.insert(0, (ws.to_string(), at));
    }
    items.truncate(MAX_RECENT);
    let list: Vec<Value> = items.iter().map(|(w, at)| recent_item(w, *at)).collect();
    let doc = json!({"v": 1, "items": list});
    let file = recent_file(core);
    if let Err(e) = atomic_write(&file, &json_bytes(&doc)) {
        return Err(SvcError::io("write", &display(&file), &e));
    }
    Ok(())
}

fn recent_item(ws: &str, at: u64) -> Value {
    json!({"ws": ws, "lastOpened": at})
}

fn ws_param(p: &Value) -> Result<&str, SvcError> {
    let ws = p.get("ws").and_then(Value::as_str).unwrap_or_default();
    if !valid_ws(ws) {
        return Err(SvcError::bad_param("ws"));
    }
    Ok(ws)
}

/// The folder of `workspace.open`: `{path}` or `{roots:[path]}` (exactly one).
fn open_param(p: &Value) -> Result<String, SvcError> {
    if let Some(path) = opt_str(p, "path")? {
        return Ok(path.to_string());
    }
    let Some(roots) = p.get("roots") else {
        return Err(SvcError::bad_param("path"));
    };
    let only = match roots.as_array().map(Vec::as_slice) {
        Some([only]) => only.as_str(),
        _ => None,
    };
    match only {
        Some(path) if !path.is_empty() => Ok(path.to_string()),
        _ => Err(SvcError::bad_param("roots")),
    }
}

/// `workspace.open {path}` or `{roots:[path]}` → WorkspaceInfo (the caller joins the room).
pub fn open(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let input = open_param(p)?;
    let w = open_root(core, &input)?;
    Ok(info_value(core, &w))
}

/// `workspace.info {ws}` → WorkspaceInfo (the caller joins the room).
pub fn info(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    Ok(info_value(core, &w))
}

/// `workspace.close {ws}`: the caller leaves the room (a presence change when it was in it).
pub fn close(core: &Arc<Core>, p: &Value, caller: &Caller) -> SvcResult {
    let ws = ws_param(p)?;
    let removed = lock(&core.rooms).leave(ws, caller.link, &caller.client);
    if removed {
        touch_recent(core);
    }
    Ok(Value::Bool(true))
}

/// `workspace.recent {max?}` → RecentEntry[], newest first.
pub fn recent(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let max = clamp_int(p, "max", 1, MAX_RECENT as i64, 20);
    let max = usize::try_from(max).unwrap_or(1);
    let mut out = Vec::new();
    for (ws, at) in read_recent(core) {
        if out.len() >= max {
            break;
        }
        let Some(meta) = read_meta(core, &ws) else {
            continue;
        };
        out.push(recent_entry(core, &ws, &meta, at));
    }
    Ok(Value::Array(out))
}

fn recent_entry(core: &Core, ws: &str, meta: &Meta, at: u64) -> Value {
    let missing = meta.roots.first().is_none_or(|r| !r.is_dir());
    let members = lock(&core.rooms).members(ws);
    let devices = open_on(&members);
    let (live, attention, dormant) = {
        let links = lock(&core.ptylinks);
        let live = links.live_count(ws);
        (live, links.attention_count(ws), links.dormant_count(ws))
    };
    json!({
        "ws": ws,
        "name": meta.name,
        "roots": roots_text(&meta.roots),
        "machineId": meta.machine_id,
        "lastOpened": at,
        "missing": missing,
        "openOn": devices,
        "terminals": {"live": live, "attention": attention, "dormant": dormant},
    })
}

/// One entry per device, oldest first: the earliest member of each device (its `since` and
/// `via`). A paired device (`d_…`) is one device on every socket; the others ("local",
/// "legacy", unknown) are told apart by their names too.
fn open_on(members: &[Member]) -> Vec<Value> {
    let mut by_device: BTreeMap<String, &Member> = BTreeMap::new();
    for m in members {
        let earliest = by_device.entry(device_key(m)).or_insert(m);
        if m.since < earliest.since {
            *earliest = m;
        }
    }
    let mut first: Vec<&Member> = by_device.into_values().collect();
    first.sort_by_key(|m| m.since);
    first.into_iter().map(member_value).collect()
}

fn device_key(m: &Member) -> String {
    if m.device_id.starts_with("d_") {
        return m.device_id.clone();
    }
    format!("{}\n{}", m.device_id, m.device)
}

fn member_value(m: &Member) -> Value {
    json!({"device": m.device, "deviceId": m.device_id, "via": m.via, "since": m.since})
}

/// `workspace.forget {ws, origin?}`: removes it from Recent only (state and buffers stay); when it
/// had the machine's focus, the focus is cleared (focus.rs).
pub fn forget(core: &Arc<Core>, p: &Value, caller: &Caller) -> SvcResult {
    let ws = ws_param(p)?;
    edit_recent(core, ws, None)?;
    core.emit_all("workspace.changed", json!({"reason": "recent"}));
    crate::focus::forgotten(core, ws, caller, p)?;
    Ok(Value::Bool(true))
}

/// `workspace.resolve {ws}` → `{ws, roots}` (for the engine's `pty.create`; no room).
pub fn resolve(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    Ok(json!({"ws": w.ws, "roots": roots_text(&w.roots)}))
}

/// The newest Recent workspace whose first root still exists: `(ws, name, root)`.
pub fn recent_existing(core: &Core) -> Option<(String, String, PathBuf)> {
    for (ws, _) in read_recent(core) {
        if let Some((name, root)) = existing_root(core, &ws) {
            return Some((ws, name, root));
        }
    }
    None
}

/// The workspace with the machine's focus when its first root still exists: `(ws, name, root)`.
pub fn focused_existing(core: &Core) -> Option<(String, String, PathBuf)> {
    let ws = crate::focus::current(core).ws?;
    let (name, root) = existing_root(core, &ws)?;
    Some((ws, name, root))
}

/// The stored name and first root of `ws` (already validated) when that root still exists.
fn existing_root(core: &Core, ws: &str) -> Option<(String, PathBuf)> {
    let meta = read_meta(core, ws)?;
    let root = meta.roots.into_iter().next()?;
    if !root.is_dir() {
        return None;
    }
    Some((meta.name, root))
}

/// The workspace of a checkout published without a window (2.4, C3): its `ws`, the same id
/// `workspace.open` gives the folder. `meta.json` is written when it is missing (marked
/// `hidden`); Recent, the registry and the switcher are left alone.
pub(crate) fn open_hidden(core: &Core, top: &Path) -> Result<String, SvcError> {
    let root = canonical_root(&display(top))?;
    let machine_id = core.machine_id()?;
    let ws = ws_id(&machine_id, &[root_key(&root)]);
    if read_meta(core, &ws).is_some() {
        return Ok(ws);
    }
    let meta = json!({
        "v": 1,
        "ws": ws,
        "machineId": machine_id,
        "roots": [display(&root)],
        "name": name_for(&root),
        "created": now_ms(),
        "lastOpened": 0,
        "hidden": true,
    });
    let file = core.workspaces_dir().join(&ws).join("meta.json");
    if let Err(e) = atomic_write(&file, &json_bytes(&meta)) {
        return Err(SvcError::io("write", &display(&file), &e));
    }
    Ok(ws)
}

/// Recent's workspaces with their stored roots, newest first: `(ws, roots, lastOpened)`.
pub(crate) fn recent_roots(core: &Core) -> Vec<(String, Vec<PathBuf>, u64)> {
    let mut out = Vec::new();
    for (ws, at) in read_recent(core) {
        if let Some(meta) = read_meta(core, &ws) {
            out.push((ws, meta.roots, at));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svccore::{test_core, TEST_MACHINE};

    fn folder(base: &Path, name: &str) -> PathBuf {
        let dir = base.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn open_path(core: &Arc<Core>, path: &str) -> Value {
        let caller = Caller::test(1, "c1");
        open(core, &json!({"path": path}), &caller).unwrap()
    }

    fn recent_ws(core: &Arc<Core>) -> Vec<String> {
        let caller = Caller::test(1, "c1");
        let list = recent(core, &json!({}), &caller).unwrap();
        let mut out = Vec::new();
        for entry in list.as_array().unwrap() {
            out.push(entry["ws"].as_str().unwrap().to_string());
        }
        out
    }

    #[test]
    fn known_vector() {
        let seed = format!("{TEST_MACHINE}\nc:\\x");
        let want = hex(&sha256(seed.as_bytes()));
        let got = ws_id(TEST_MACHINE, &["c:\\x".to_string()]);
        assert_eq!(got, want.get(..16).unwrap());
        assert!(valid_ws(&got));
        let twice = ws_id(TEST_MACHINE, &["c:\\x".to_string(), "c:\\x".to_string()]);
        assert_eq!(twice, got);
    }

    #[test]
    fn the_same_folder_gives_the_same_ws() {
        let (core, base) = test_core("ws-same");
        let proj = folder(&base, "proj");
        let plain = open_path(&core, &display(&proj));
        let ws = plain["ws"].as_str().unwrap().to_string();
        let sep = std::path::MAIN_SEPARATOR;
        let trailing = format!("{}{sep}", display(&proj));
        assert_eq!(open_path(&core, &trailing)["ws"], ws.as_str());
        let dotted = format!("{}{sep}.{sep}", display(&proj));
        assert_eq!(open_path(&core, &dotted)["ws"], ws.as_str());
        if cfg!(windows) {
            let upper = display(&proj).to_uppercase();
            assert_eq!(open_path(&core, &upper)["ws"], ws.as_str());
        }
        let want = ws_id(TEST_MACHINE, &[root_key(&proj)]);
        assert_eq!(ws, want);
        assert_eq!(plain["name"], "proj");
        assert_eq!(plain["folders"][0]["path"], display(&proj).as_str());
        assert_eq!(plain["missing"], false);
        assert_eq!(plain["isGit"], false);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn open_errors() {
        let (core, base) = test_core("ws-errors");
        let caller = Caller::test(1, "c1");
        let file = base.join("file.txt");
        std::fs::write(&file, "x").unwrap();
        let cases = [
            (json!({}), "E_BADPARAM"),
            (json!({"path": "relative/dir"}), "E_BADPARAM"),
            (json!({"roots": []}), "E_BADPARAM"),
            (json!({"path": display(&base.join("nope"))}), "E_NOTFOUND"),
            (json!({"path": display(&file)}), "E_NOTDIR"),
        ];
        for (p, code) in cases {
            let e = open(&core, &p, &caller).err().unwrap();
            assert_eq!(e.code, code, "{p}");
        }
        let ok = open(&core, &json!({"roots": [display(&base)]}), &caller);
        assert!(ok.is_ok());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn recent_order_forget_and_info() {
        let (core, base) = test_core("ws-recent");
        let caller = Caller::test(1, "c1");
        let a = open_path(&core, &display(&folder(&base, "a")));
        let b = open_path(&core, &display(&folder(&base, "b")));
        let (a, b) = (a["ws"].as_str().unwrap(), b["ws"].as_str().unwrap());
        assert_eq!(recent_ws(&core), vec![b, a]);
        open_path(&core, &display(&base.join("a")));
        assert_eq!(recent_ws(&core), vec![a, b]);
        forget(&core, &json!({"ws": b}), &caller).unwrap();
        assert_eq!(recent_ws(&core), vec![a]);
        let got = info(&core, &json!({"ws": b}), &caller).unwrap();
        assert_eq!(got["name"], "b");
        let resolved = resolve(&core, &json!({"ws": a}), &caller).unwrap();
        assert_eq!(resolved["roots"][0], display(&base.join("a")).as_str());
        let unknown = info(&core, &json!({"ws": "0000000000000000"}), &caller);
        assert_eq!(unknown.err().unwrap().code, "E_NOWS");
        let found = recent_existing(&core).unwrap();
        assert_eq!(found.0, a);
        std::fs::remove_dir_all(base.join("a")).unwrap();
        let list = recent(&core, &json!({}), &caller).unwrap();
        assert_eq!(list[0]["missing"], true);
        assert!(recent_existing(&core).is_none());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_corrupt_meta_is_set_aside() {
        let (core, base) = test_core("ws-corrupt");
        let ws = "00112233445566aa";
        let dir = core.workspaces_dir().join(ws);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("meta.json"), "{broken").unwrap();
        let e = core.workspace_by_id(ws).err().unwrap();
        assert_eq!(e.code, "E_NOWS");
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1);
        assert!(names[0].starts_with("meta.json.bad-"));
        std::fs::remove_dir_all(&base).unwrap();
    }

    const LAPTOP: &str = "d_0123456789ABCDEFGHJKMNPQRS";

    fn member(link: u64, client: &str, device: &str, device_id: &str, via: &str) -> Caller {
        Caller {
            link,
            client: client.to_string(),
            via: via.to_string(),
            device: device.to_string(),
            device_id: device_id.to_string(),
            local: false,
        }
    }

    /// Joins with a pause, so every member has its own `since`.
    fn join(core: &Core, ws: &str, caller: &Caller) {
        std::thread::sleep(std::time::Duration::from_millis(5));
        lock(&core.rooms).join(ws, caller);
    }

    fn entry_of(core: &Arc<Core>, ws: &str) -> Value {
        let list = recent(core, &json!({}), &Caller::test(1, "c1")).unwrap();
        let found = list.as_array().unwrap().iter().find(|e| e["ws"] == ws);
        found.unwrap().clone()
    }

    #[test]
    fn open_on_lists_each_device_once() {
        let (core, base) = test_core("ws-presence");
        let info = open_path(&core, &display(&folder(&base, "proj")));
        let ws = info["ws"].as_str().unwrap();
        // One paired laptop on two engine links (two windows), this PC, two legacy phones (one
        // of them with two sockets).
        let joins = [
            (1, "c1", "LAPTOP-B", LAPTOP, "relay"),
            (1, "c2", "DESKTOP", "local", "direct"),
            (2, "c1", "LAPTOP-B", LAPTOP, "tailscale"),
            (1, "c3", "Phone 1", "legacy", "relay"),
            (1, "c4", "Phone 2", "legacy", "relay"),
            (1, "c5", "Phone 1", "legacy", "direct"),
        ];
        for (link, client, device, id, via) in joins {
            join(&core, ws, &member(link, client, device, id, via));
        }
        assert_eq!(core.room_size(ws), 6);
        let entry = entry_of(&core, ws);
        let open_on = entry["openOn"].as_array().unwrap();
        let mut devices = Vec::new();
        for o in open_on {
            devices.push(o["device"].as_str().unwrap());
        }
        assert_eq!(devices, ["LAPTOP-B", "DESKTOP", "Phone 1", "Phone 2"]);
        let laptop = &open_on[0];
        assert_eq!(laptop["deviceId"], LAPTOP);
        assert_eq!(laptop["via"], "relay", "the earliest socket's");
        let members = lock(&core.rooms).members(ws);
        assert_eq!(laptop["since"], members[0].since, "the earliest join");
        assert_eq!(open_on[1]["deviceId"], "local");
        assert_eq!(open_on[2]["via"], "relay");
        assert_eq!(open_on[3]["deviceId"], "legacy");
        // The laptop's first window leaves: it is still there, through the other one, since then.
        lock(&core.rooms).leave_client(1, "c1");
        let entry = entry_of(&core, ws);
        assert_eq!(entry["openOn"].as_array().unwrap().len(), 4);
        assert_eq!(entry["openOn"][0]["device"], "DESKTOP");
        let laptop = &entry["openOn"][1];
        assert_eq!(laptop["deviceId"], LAPTOP);
        assert_eq!(laptop["via"], "tailscale");
        // Unknown device ids (an older engine) group by name.
        join(&core, ws, &member(3, "c1", "Old", "", "direct"));
        join(&core, ws, &member(3, "c2", "Old", "", "relay"));
        let entry = entry_of(&core, ws);
        assert_eq!(entry["openOn"].as_array().unwrap().len(), 5);
        assert_eq!(entry["openOn"][4]["via"], "direct");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn terminals_count_live_and_attention() {
        let (core, base) = test_core("ws-terminals");
        let info = open_path(&core, &display(&folder(&base, "proj")));
        let ws = info["ws"].as_str().unwrap();
        let other = "fedcba9876543210";
        {
            let mut links = lock(&core.ptylinks);
            links.link("p1", ws, 1).unwrap();
            links.link("p2", ws, 2).unwrap();
            links.link("p3", other, 3).unwrap();
            let ids = vec!["p2".to_string(), "p3".to_string(), "p4".to_string()];
            links.set_attention(ids);
        }
        let entry = entry_of(&core, ws);
        let want = json!({"live": 2, "attention": 1, "dormant": 0});
        assert_eq!(entry["terminals"], want);
        assert_eq!(entry["openOn"], json!([]));
        // A terminal that ended with a reboot counts as dormant, not as running.
        lock(&core.ptylinks).set_dormant(vec!["p1".to_string()]);
        let entry = entry_of(&core, ws);
        let want = json!({"live": 1, "attention": 1, "dormant": 1});
        assert_eq!(entry["terminals"], want);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_hidden_workspace_stays_out_of_recent() {
        let (core, base) = test_core("ws-hidden");
        let proj = folder(&base, "proj");
        let ws = open_hidden(&core, &proj).unwrap();
        assert!(valid_ws(&ws));
        assert!(recent_ws(&core).is_empty(), "not in Recent");
        assert!(core.loaded().is_empty(), "not in the registry");
        let file = core.workspaces_dir().join(&ws).join("meta.json");
        let meta = load_json(&file).unwrap().unwrap();
        assert_eq!(meta["hidden"], true);
        assert_eq!(meta["name"], "proj");
        assert_eq!(meta["lastOpened"], 0);
        let again = open_hidden(&core, &proj).unwrap();
        assert_eq!(again, ws, "the same id again");
        let w = load(&core, &ws).unwrap();
        assert_eq!(w.roots, std::slice::from_ref(&proj));
        assert!(recent_roots(&core).is_empty());
        // Opened as a window later: the same workspace, now in Recent.
        let opened = open_folder(&core, &proj).unwrap();
        assert_eq!(opened["ws"], ws.as_str());
        assert_eq!(recent_ws(&core), std::slice::from_ref(&ws));
        let roots = recent_roots(&core);
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].0, ws);
        assert_eq!(roots[0].1, std::slice::from_ref(&proj));
        let meta = load_json(&file).unwrap().unwrap();
        assert_eq!(meta["hidden"], Value::Null);
        assert_eq!(open_hidden(&core, &proj).unwrap(), ws);
        let gone = open_hidden(&core, &base.join("nope"));
        assert_eq!(gone.unwrap_err().code, "E_NOTFOUND");
        std::fs::remove_dir_all(&base).unwrap();
    }
}
