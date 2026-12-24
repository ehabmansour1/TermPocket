//! The machine-level focus (PROTOCOL.md §10.7): the folder everyone works in on this PC. A
//! device's deliberate folder switch sets it (`workspace.focus`), every client hears the change
//! (the event `workspace.focus`, not coalesced) and the other devices follow. One per PC, kept in
//! `<data>/workspaces/focus.json`; `rev` only grows, across restarts too. Focusing the folder that
//! already has the focus changes nothing and sends nothing (no echo loops); forgetting it clears
//! the focus (`ws: null`).

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{json, Value};

use crate::error::{SvcError, SvcResult};
use crate::svccore::{Caller, Core};
use crate::util::{atomic_write, display, json_bytes, load_json, lock, now_ms, str_of};
use crate::workspace::valid_ws;

/// The event every client gets when the focus changes (payload: the Focus).
const EVENT: &str = "workspace.focus";

/// The focus. `rev` 0: never set on this PC; `ws` None: cleared by `workspace.forget`.
#[derive(Debug, Clone, Default)]
pub struct Focus {
    pub ws: Option<String>,
    pub rev: u64,
    /// The PC's time (ms) of the change.
    pub at: u64,
    /// `{client, device, deviceId, via, origin?}` of the call that made the change.
    pub by: Value,
}

impl Focus {
    /// The wire form `{ws, rev, at, by}`.
    pub fn value(&self) -> Value {
        json!({"ws": self.ws, "rev": self.rev, "at": self.at, "by": self.by})
    }
}

fn focus_file(core: &Core) -> PathBuf {
    core.workspaces_dir().join("focus.json")
}

/// focus.json: a missing file is no focus yet, a corrupt one is set aside (and logged).
fn load(core: &Core) -> Focus {
    let value = match load_json(&focus_file(core)) {
        Ok(Some(v)) => v,
        Ok(None) => return Focus::default(),
        Err(line) => {
            core.log(&line);
            return Focus::default();
        }
    };
    let ws = str_of(&value, "ws");
    let by = value.get("by").filter(|by| by.is_object());
    Focus {
        ws: valid_ws(ws).then(|| ws.to_string()),
        rev: value.get("rev").and_then(Value::as_u64).unwrap_or(0),
        at: value.get("at").and_then(Value::as_u64).unwrap_or(0),
        by: by.cloned().unwrap_or_else(|| json!({})),
    }
}

fn store(core: &Core, focus: &Focus) -> Result<(), SvcError> {
    let doc = json!({"v": 1, "ws": focus.ws, "rev": focus.rev, "at": focus.at, "by": focus.by});
    let file = focus_file(core);
    if let Err(e) = atomic_write(&file, &json_bytes(&doc)) {
        return Err(SvcError::io("write", &display(&file), &e));
    }
    Ok(())
}

/// The focus now (focus.json is read on the first use).
pub fn current(core: &Core) -> Focus {
    let mut guard = lock(&core.focus);
    guard.get_or_insert_with(|| load(core)).clone()
}

/// Who changed the focus: `{client, device, deviceId, via}`, plus the call's `origin` when it is
/// valid (the rule of `buffer.put`; an invalid one is left out, it is not an error).
fn by_value(caller: &Caller, p: &Value) -> Value {
    let mut by = json!({
        "client": caller.client,
        "device": caller.device,
        "deviceId": caller.device_id,
        "via": caller.via,
    });
    let origin = crate::buffer::origin_param(p);
    if origin.is_empty() {
        return by;
    }
    if let Value::Object(map) = &mut by {
        map.insert("origin".to_string(), Value::from(origin));
    }
    by
}

/// Makes `ws` the focus (rev + 1, now, `by`) and writes focus.json; `focus` stays as it was when
/// the write fails.
fn replace(core: &Core, focus: &mut Focus, ws: Option<String>, by: Value) -> Result<(), SvcError> {
    let next = Focus {
        ws,
        rev: focus.rev + 1,
        at: now_ms(),
        by,
    };
    store(core, &next)?;
    *focus = next;
    Ok(())
}

/// `workspace.focus {ws, origin?}` → Focus: `ws` (a known workspace) becomes the focus and every
/// client hears it. When it already is the focus, the current Focus comes back and nothing is
/// written or sent.
pub fn focus(core: &Arc<Core>, p: &Value, caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    let payload = {
        let mut guard = lock(&core.focus);
        let focus = guard.get_or_insert_with(|| load(core));
        if focus.ws.as_deref() == Some(w.ws.as_str()) {
            return Ok(focus.value());
        }
        replace(core, focus, Some(w.ws.clone()), by_value(caller, p))?;
        focus.value()
    };
    core.emit_all(EVENT, payload.clone());
    Ok(payload)
}

/// `workspace.focused {}` → Focus, or null before the first `workspace.focus` on this PC.
pub fn focused(core: &Arc<Core>, _p: &Value, _caller: &Caller) -> SvcResult {
    let focus = current(core);
    if focus.rev == 0 {
        return Ok(Value::Null);
    }
    Ok(focus.value())
}

/// `workspace.forget {ws, origin?}`: when `ws` has the focus, the focus is cleared (`ws: null`,
/// rev + 1), written and sent to every client. Nothing happens for another workspace.
pub fn forgotten(core: &Core, ws: &str, caller: &Caller, p: &Value) -> Result<(), SvcError> {
    let payload = {
        let mut guard = lock(&core.focus);
        let focus = guard.get_or_insert_with(|| load(core));
        if focus.ws.as_deref() != Some(ws) {
            return Ok(());
        }
        replace(core, focus, None, by_value(caller, p))?;
        focus.value()
    };
    core.emit_all(EVENT, payload);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svccore::{test_core, LogFn};
    use std::path::Path;

    type Rx = tokio::sync::mpsc::UnboundedReceiver<String>;

    /// The `workspace.focus` frames received so far (each one for every client: no `to`).
    fn focus_frames(rx: &mut Rx) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(line) = rx.try_recv() {
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["ev"] == EVENT {
                assert!(frame.get("to").is_none(), "{frame}");
                out.push(frame);
            }
        }
        out
    }

    fn open(core: &Arc<Core>, base: &Path, name: &str) -> String {
        let dir = base.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let info = crate::workspace::open_folder(core, &dir).unwrap();
        info["ws"].as_str().unwrap().to_string()
    }

    #[test]
    fn a_focus_reaches_every_link_once() {
        let (core, base) = test_core("focus-emit");
        let (tx1, mut rx1) = tokio::sync::mpsc::unbounded_channel();
        let (tx2, mut rx2) = tokio::sync::mpsc::unbounded_channel();
        let one = core.add_link(tx1);
        core.add_link(tx2);
        let ws = open(&core, &base, "proj");
        let me = Caller::test(one, "c1");
        assert_eq!(focused(&core, &json!({}), &me).unwrap(), Value::Null);
        let origin = "origin-1234";
        let got = focus(&core, &json!({"ws": ws, "origin": origin}), &me).unwrap();
        assert_eq!(got["ws"], ws.as_str());
        assert_eq!(got["rev"], 1);
        assert!(got["at"].as_u64().unwrap() > 0);
        let by = json!({
            "client": "c1",
            "device": "device-c1",
            "deviceId": "local",
            "via": "direct",
            "origin": origin,
        });
        assert_eq!(got["by"], by);
        // Both links (every client of each), whether or not anyone is in the folder's room.
        for rx in [&mut rx1, &mut rx2] {
            let sent = focus_frames(rx);
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0]["p"], got);
        }
        // The same folder again: the same Focus, nothing written or sent.
        let other = Caller::test(one, "c2");
        let again = focus(&core, &json!({"ws": ws}), &other).unwrap();
        assert_eq!(again, got);
        assert!(focus_frames(&mut rx1).is_empty());
        assert!(focus_frames(&mut rx2).is_empty());
        assert_eq!(focused(&core, &json!({}), &other).unwrap(), got);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn bad_folders_and_origins() {
        let (core, base) = test_core("focus-errors");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        core.add_link(tx);
        let me = Caller::test(1, "c1");
        let cases = [
            (json!({}), "E_BADPARAM"),
            (json!({"ws": "../../x"}), "E_BADPARAM"),
            (json!({"ws": 7}), "E_BADPARAM"),
            (json!({"ws": "0123456789abcdef"}), "E_NOWS"),
        ];
        for (p, code) in cases {
            let e = focus(&core, &p, &me).err().unwrap();
            assert_eq!(e.code, code, "{p}");
        }
        assert_eq!(focused(&core, &json!({}), &me).unwrap(), Value::Null);
        assert!(focus_frames(&mut rx).is_empty());
        // An invalid origin is left out, not an error.
        let ws = open(&core, &base, "proj");
        let bad_origins = [
            json!("bad origin!"),
            json!("short"),
            json!(5),
            json!("o".repeat(65)),
        ];
        for bad in bad_origins {
            let p = json!({"ws": ws, "origin": bad});
            let got = focus(&core, &p, &me).unwrap();
            assert!(got["by"].get("origin").is_none(), "{bad}");
            let forget = json!({"ws": ws});
            crate::workspace::forget(&core, &forget, &me).unwrap();
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn forget_clears_it_and_it_survives_a_restart() {
        let (core, base) = test_core("focus-forget");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        core.add_link(tx);
        let a = open(&core, &base, "a");
        let b = open(&core, &base, "b");
        let me = Caller::test(1, "c1");
        let first = focus(&core, &json!({"ws": a}), &me).unwrap();
        assert_eq!(first["rev"], 1);
        assert_eq!(focus_frames(&mut rx).len(), 1);
        // Another folder forgotten: the focus stays.
        crate::workspace::forget(&core, &json!({"ws": b}), &me).unwrap();
        assert!(focus_frames(&mut rx).is_empty());
        assert_eq!(focused(&core, &json!({}), &me).unwrap(), first);
        // The focused folder forgotten: ws null, rev + 1, sent to everyone.
        let other = Caller::test(1, "c2");
        let p = json!({"ws": a, "origin": "origin-5678"});
        crate::workspace::forget(&core, &p, &other).unwrap();
        let sent = focus_frames(&mut rx);
        assert_eq!(sent.len(), 1);
        let cleared = sent[0]["p"].clone();
        assert_eq!(cleared["ws"], Value::Null);
        assert_eq!(cleared["rev"], 2);
        assert_eq!(cleared["by"]["client"], "c2");
        assert_eq!(cleared["by"]["origin"], "origin-5678");
        assert_eq!(focused(&core, &json!({}), &me).unwrap(), cleared);
        // Forgetting it again changes nothing.
        crate::workspace::forget(&core, &json!({"ws": a}), &me).unwrap();
        assert!(focus_frames(&mut rx).is_empty());
        let last = focus(&core, &json!({"ws": b}), &me).unwrap();
        assert_eq!(last["rev"], 3);
        // A fresh Core on the same folders reads focus.json back; rev keeps growing.
        let log: LogFn = Arc::new(|_: &str| {});
        let dirs = (core.config_dir.clone(), core.data_dir.clone());
        let fresh = Arc::new(Core::new(dirs.0, dirs.1, "0".into(), log));
        assert_eq!(focused(&fresh, &json!({}), &me).unwrap(), last);
        assert_eq!(current(&fresh).ws.as_deref(), Some(b.as_str()));
        let next = focus(&fresh, &json!({"ws": a}), &me).unwrap();
        assert_eq!(next["rev"], 4);
        let _ = std::fs::remove_dir_all(&base);
    }
}
