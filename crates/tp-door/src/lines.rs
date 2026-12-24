//! The door's JSON lines (m67 D10, §3 rule 2, §4.4, §4.7): managed `relay` lines, the
//! `{"t":"door"}` snapshot, `{"t":"log"}` entries for Node, `res` frames, `fatal`.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Map, Value};

use crate::door::Reply;

/// `^E_[A-Z_]+$`.
pub(crate) fn code_ok(code: &str) -> bool {
    code.strip_prefix("E_")
        .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_uppercase() || b == b'_'))
}

/// A wire code (`^E_[A-Z_]+$`) as `&'static str` for a `DoorError`; at most 256 distinct codes
/// are kept (the codes peers use are a small set), later ones read as no code.
pub(crate) fn intern_code(code: &str) -> Option<&'static str> {
    static CODES: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    if !code_ok(code) {
        return None;
    }
    let mut set = crate::util::lock(CODES.get_or_init(Mutex::default));
    if let Some(c) = set.get(code) {
        return Some(*c);
    }
    if set.len() >= 256 {
        return None;
    }
    let leaked: &'static str = Box::leak(code.to_string().into_boxed_str());
    set.insert(leaked);
    Some(leaked)
}

/// `{"t":"relay", state, detail?, url, version?, multi?, isDefault?, app?}` (index.js:442-451):
/// `url` = the client's info url or the relay origin; the optional fields only when known.
pub(crate) fn relay_line(
    state: &str,
    detail: Option<&str>,
    info: &Value,
    origin: Option<&str>,
    app: bool,
) -> Value {
    let mut m = Map::new();
    m.insert("t".into(), Value::from("relay"));
    m.insert("state".into(), Value::from(state));
    if let Some(d) = detail.filter(|d| !d.is_empty()) {
        m.insert("detail".into(), Value::from(d));
    }
    let url = info
        .get("url")
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty())
        .or(origin);
    m.insert("url".into(), url.map_or(Value::Null, Value::from));
    if let Some(v) = info
        .get("version")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
    {
        m.insert("version".into(), Value::from(v));
    }
    if let Some(b) = info.get("multi").and_then(Value::as_bool) {
        m.insert("multi".into(), Value::Bool(b));
    }
    if let Some(b) = info.get("isDefault").and_then(Value::as_bool) {
        m.insert("isDefault".into(), Value::Bool(b));
    }
    if app {
        m.insert("app".into(), Value::Bool(true));
    }
    Value::Object(m)
}

/// `{"t":"relay","state":"off"}`.
pub(crate) fn relay_off() -> Value {
    json!({"t": "relay", "state": "off"})
}

/// `{"t":"relay","state":"error","detail":"relay disabled: <msg>"}` (an invalid relay.json).
pub(crate) fn relay_disabled(msg: &str) -> Value {
    json!({"t": "relay", "state": "error", "detail": format!("relay disabled: {msg}")})
}

/// `/status.relay` while relay.json is invalid (index.js:662-670).
pub(crate) fn relay_disabled_status(msg: &str) -> Value {
    json!({
        "configured": true,
        "url": null,
        "connected": false,
        "since": null,
        "sessions": 0,
        "lastError": format!("relay disabled: {msg}"),
        "reconnects": 0,
    })
}

/// `{"t":"door","relay":status|null,"helper":null,"screen":{"streams":0},"streaming":[]}` (M6a:
/// no helper yet).
pub(crate) fn door_line(relay: Option<Value>) -> Value {
    json!({
        "t": "door",
        "relay": relay.unwrap_or(Value::Null),
        "helper": null,
        "screen": {"streams": 0},
        "streaming": [],
    })
}

/// A ring entry for Node (`{"t":"log",at,level,scope,msg}`).
pub(crate) fn log_line(entry: &Value) -> Value {
    let mut m = Map::new();
    m.insert("t".into(), Value::from("log"));
    if let Value::Object(fields) = entry {
        for (k, v) in fields {
            m.insert(k.clone(), v.clone());
        }
    }
    Value::Object(m)
}

/// A numeric id as the client sent it: an integral `f64` below 2^53 is written as an integer.
pub(crate) fn echo_id(id: &Value) -> Value {
    if let Value::Number(n) = id {
        if n.is_f64() {
            if let Some(f) = n.as_f64() {
                if f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0 {
                    // Exact: |f| < 2^53.
                    return Value::from(f as i64);
                }
            }
        }
    }
    id.clone()
}

/// `{"t":"res",id,"ok":true,"r"}` or `{"t":"res",id,"ok":false,"e","code"?,"data"?}`.
pub(crate) fn res_frame(id: &Value, reply: Reply) -> Value {
    let id = echo_id(id);
    match reply {
        Ok(r) => json!({"t": "res", "id": id, "ok": true, "r": r}),
        Err(e) => {
            let mut m = Map::new();
            m.insert("t".into(), Value::from("res"));
            m.insert("id".into(), id);
            m.insert("ok".into(), Value::Bool(false));
            m.insert("e".into(), Value::from(e.message));
            if let Some(code) = e.code.filter(|c| code_ok(c)) {
                m.insert("code".into(), Value::from(code));
                if let Some(data) = e.data {
                    m.insert("data".into(), data);
                }
            }
            Value::Object(m)
        }
    }
}

/// `{"t":"fatal","message"}`.
pub(crate) fn fatal_line(message: &str) -> Value {
    json!({"t": "fatal", "message": message})
}

/// `{"t":"fatal","message","code"?,"port"?}` (M7: only before `ready`).
pub(crate) fn fatal_with(message: &str, code: Option<&str>, port: Option<u16>) -> Value {
    let mut line = fatal_line(message);
    if let Some(code) = code {
        line["code"] = Value::from(code);
    }
    if let Some(port) = port {
        line["port"] = Value::from(port);
    }
    line
}

/// `{"t":"ready","machineId","version","port","host"}` (M7, after listen: the bound port).
pub(crate) fn ready_line(machine_id: &str, version: &str, port: u16, host: &str) -> Value {
    json!({"t": "ready", "machineId": machine_id, "version": version, "port": port, "host": host})
}

/// `{"t":"pair","url":"<loopback origin>/pair"}`.
pub(crate) fn pair_line(loopback: &str) -> Value {
    json!({"t": "pair", "url": format!("{loopback}/pair")})
}

/// `{"t":"tailscale","state":"on","url"}` or `{"t":"tailscale","state":"off"}`.
pub(crate) fn tailscale_line(url: Option<&str>) -> Value {
    match url {
        Some(url) => json!({"t": "tailscale", "state": "on", "url": url}),
        None => json!({"t": "tailscale", "state": "off"}),
    }
}

/// `{"t":"devices.warning","detail"}` (devices.json was reset).
pub(crate) fn devices_warning_line(detail: &str) -> Value {
    json!({"t": "devices.warning", "detail": detail})
}

/// `{"t":"device.connected",id,name,kind?,via,at}` (sent with the local `device.connected` event;
/// `at` from the door's clock).
#[allow(dead_code)] // sent by the front door's client registry (clients.rs, WP5)
pub(crate) fn device_connected_line(
    id: &str,
    name: &str,
    kind: Option<&str>,
    via: &str,
    at: u64,
) -> Value {
    let mut line = json!({"t": "device.connected", "id": id, "name": name, "via": via, "at": at});
    if let Some(kind) = kind.filter(|k| !k.is_empty()) {
        line["kind"] = Value::from(kind);
    }
    line
}

/// Compact JSON plus `"\n"`.
pub(crate) fn to_line(v: &Value) -> String {
    tp_ipc::frame::to_line(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::door::DoorError;

    #[test]
    fn relay_lines_follow_index_js() {
        let info = json!({"url": "https://pc.example.com", "version": "1.2.0", "multi": true,
            "isDefault": null});
        let line = relay_line("connected", None, &info, None, true);
        let want = json!({"t": "relay", "state": "connected", "url": "https://pc.example.com",
            "version": "1.2.0", "multi": true, "app": true});
        assert_eq!(line, want);
        let info = json!({"url": "", "version": null, "multi": null, "isDefault": false});
        let line = relay_line(
            "error",
            Some("boom"),
            &info,
            Some("https://o.example.com"),
            false,
        );
        let want = json!({"t": "relay", "state": "error", "detail": "boom",
            "url": "https://o.example.com", "isDefault": false});
        assert_eq!(line, want);
        assert_eq!(relay_off().to_string(), r#"{"state":"off","t":"relay"}"#);
        let status = relay_disabled_status("x: bad");
        assert_eq!(status["lastError"], "relay disabled: x: bad");
        assert_eq!(relay_disabled("x: bad")["detail"], "relay disabled: x: bad");
    }

    #[test]
    fn res_frames_follow_rpc_js() {
        let ok = res_frame(&json!(3.0), Ok(json!({"a": 1})));
        assert_eq!(
            to_line(&ok),
            "{\"id\":3,\"ok\":true,\"r\":{\"a\":1},\"t\":\"res\"}\n"
        );
        let e = DoorError {
            code: Some("E_RELAY"),
            message: "no".to_string(),
            data: Some(json!({"x": 1})),
        };
        let frame = res_frame(&json!("a"), Err(e));
        let want = json!({"t":"res","id":"a","ok":false,"e":"no","code":"E_RELAY","data":{"x":1}});
        assert_eq!(frame, want);
        let e = DoorError {
            code: Some("bad"),
            message: "no".to_string(),
            data: Some(json!(1)),
        };
        let frame = res_frame(&json!(1.5), Err(e));
        assert_eq!(frame, json!({"t":"res","id":1.5,"ok":false,"e":"no"}));
        assert!(code_ok("E_BUSY") && !code_ok("E_") && !code_ok("E_x"));
        let log = log_line(&json!({"at": 1, "level": "INFO", "scope": "relay", "msg": "m"}));
        assert_eq!(log["t"], "log");
        assert_eq!(log["scope"], "relay");
        let door = door_line(None);
        assert_eq!(door["relay"], Value::Null);
        assert_eq!(door["screen"]["streams"], 0);
    }

    #[test]
    fn managed_lines_follow_index_js() {
        let ready = ready_line("m1", "1.2.3", 4567, "0.0.0.0");
        let want = concat!(
            r#"{"host":"0.0.0.0","machineId":"m1","port":4567,"#,
            r#""t":"ready","version":"1.2.3"}"#
        );
        assert_eq!(ready.to_string(), want);
        let pair = pair_line("http://[::1]:9");
        assert_eq!(pair, json!({"t": "pair", "url": "http://[::1]:9/pair"}));
        assert_eq!(
            tailscale_line(None),
            json!({"t": "tailscale", "state": "off"})
        );
        let on = tailscale_line(Some("https://pc.example.com"));
        assert_eq!(on["url"], "https://pc.example.com");
        assert_eq!(devices_warning_line("x")["detail"], "x");
        let fatal = fatal_with("port 1 on h is already in use", Some("EADDRINUSE"), Some(1));
        let want = json!({"t": "fatal", "message": "port 1 on h is already in use",
            "code": "EADDRINUSE", "port": 1});
        assert_eq!(fatal, want);
        assert_eq!(fatal_with("m", None, None), fatal_line("m"));
        let seen = device_connected_line("d_1", "Pixel", Some("phone"), "relay", 5);
        let want = json!({"t": "device.connected", "id": "d_1", "name": "Pixel",
            "kind": "phone", "via": "relay", "at": 5});
        assert_eq!(seen, want);
        assert!(device_connected_line("legacy", "x", None, "direct", 5)
            .get("kind")
            .is_none());
    }
}
