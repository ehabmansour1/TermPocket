//! The local monitor (m67 §6.13; monitor.js, server.js:668-877): the `/status` snapshot, the
//! shared self-test run, the self-test markers and the embedded `/monitor` dashboard. The HTTP
//! gate (direct loopback, loopback Host, Origin, `Sec-Fetch-Site`) is the front door's.

use std::sync::{Arc, Mutex, Weak};

use serde_json::{json, Value};
use tokio::sync::watch;

use crate::config::RuntimeConfig;
use crate::devices::Devices;
use crate::jsonfile::{self, Shape};
use crate::log::Log;
use crate::pairing::Pairing;
use crate::selftest::{self, Markers, SELFTEST_BUDGET_MS};
use crate::util::{lock, now_ms};

/// The dashboard's CSP: its own files, fetches to this door, nothing external.
pub(crate) const MONITOR_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
                                      img-src 'self' data:; connect-src 'self'; font-src 'self'; \
                                      base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// The dashboard files (from the Node agent's agent/monitor/, gone since WP7 Phase C).
const INDEX_HTML: &[u8] = include_bytes!("../assets/monitor/index.html");
const MONITOR_CSS: &[u8] = include_bytes!("../assets/monitor/monitor.css");
const MONITOR_JS: &[u8] = include_bytes!("../assets/monitor/monitor.js");
const ICON_SVG: &[u8] = include_bytes!("../assets/monitor/icon.svg");

/// A dashboard path → `(body, Content-Type)`, or `None` (404).
pub(crate) fn asset(path: &str) -> Option<(&'static [u8], &'static str)> {
    match path {
        "/monitor" | "/monitor/" => Some((INDEX_HTML, "text/html; charset=utf-8")),
        "/monitor/monitor.css" => Some((MONITOR_CSS, "text/css; charset=utf-8")),
        "/monitor/monitor.js" => Some((MONITOR_JS, "text/javascript; charset=utf-8")),
        "/monitor/icon.svg" => Some((ICON_SVG, "image/svg+xml")),
        _ => None,
    }
}

/// What `/status` reads from the rest of the door (set once the front door is listening). Each
/// source may fail: the monitor then shows its default.
pub(crate) trait StatusSources: Send + Sync {
    /// The listen address and the bound port.
    fn listen(&self) -> (String, u16);
    /// `(relay.json configured, the relay client's status)`.
    fn relay(&self) -> (bool, Option<Value>);
    /// `/ws` clients without the self-test: `{id, ip, client, device, deviceId, via,
    /// connectedAt, attached, streaming}`.
    fn phones(&self) -> Vec<Value>;
    /// `[{windowId, name, folders, connectedAt}]`.
    fn vscode(&self) -> Value;
    fn terminals(&self) -> Value;
    /// `{streams}`.
    fn screen(&self) -> Value;
    /// The windows helper's status (`None`: no helper).
    fn helper(&self) -> Option<Value>;
    /// tp-services' terminal host status.
    fn pty_host(&self) -> Option<Value>;
    /// `{authFailures, rateLimitedIps, lastAuthFailure}`.
    fn security(&self) -> Value;
    /// `sys.info` is answered (else the self-test uses `pty.list`).
    fn has_system(&self) -> bool;
}

/// A shared self-test run: its result once known.
type Running = watch::Receiver<Option<Value>>;

/// The monitor (`FrontDoorDeps.monitor`).
pub(crate) struct Monitor {
    me: Weak<Monitor>,
    cfg: Arc<RuntimeConfig>,
    log: Log,
    devices: Arc<Devices>,
    pairing: Arc<Pairing>,
    started_at: u64,
    host_pid: u32,
    tls: Option<Arc<rustls::ClientConfig>>,
    markers: Arc<Markers>,
    sources: Mutex<Option<Arc<dyn StatusSources>>>,
    running: Mutex<Option<Running>>,
}

fn num(v: Option<&Value>) -> u64 {
    v.and_then(Value::as_f64)
        .filter(|f| f.is_finite() && *f > 0.0)
        .map_or(0, |f| f as u64)
}

fn finite(v: Option<&Value>) -> Value {
    match v {
        Some(Value::Number(n)) if n.as_f64().is_some_and(f64::is_finite) => {
            Value::Number(n.clone())
        }
        _ => Value::Null,
    }
}

fn int(v: Option<&Value>) -> Value {
    match v {
        Some(Value::Number(n)) if n.is_u64() || n.is_i64() => Value::Number(n.clone()),
        _ => Value::Null,
    }
}

fn text_or_null(v: Option<&Value>) -> Value {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Value::Null,
        Some(Value::String(s)) if s.is_empty() => Value::Null,
        Some(Value::String(s)) => Value::from(s.as_str()),
        Some(other) => Value::from(other.to_string()),
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// `/status.relay` (server.js:830-838).
fn relay_block(configured: bool, r: Option<&Value>) -> Value {
    let get = |k: &str| r.and_then(|r| r.get(k));
    let url = get("url").and_then(Value::as_str).map(String::from);
    json!({
        "configured": configured || truthy(get("configured")),
        "url": url,
        "connected": truthy(get("connected")),
        "since": finite(get("since")),
        "sessions": num(get("sessions")),
        "lastError": text_or_null(get("lastError")),
        "reconnects": num(get("reconnects")),
    })
}

/// `/status.helper` (server.js:843-849).
fn helper_block(h: Option<&Value>) -> Value {
    let get = |k: &str| h.and_then(|h| h.get(k));
    let last_error = match h {
        Some(_) => text_or_null(get("lastError")),
        None => Value::from("windows helper not available"),
    };
    json!({
        "running": truthy(get("running")),
        "pid": int(get("pid")),
        "restarts": num(get("restarts")),
        "lastError": last_error,
    })
}

/// `/status.ptyHost` (server.js:851-862).
fn pty_host_block(ph: Option<&Value>) -> Value {
    let get = |k: &str| ph.and_then(|h| h.get(k));
    let known = |m: &&str| matches!(*m, "ptyd" | "node");
    let mode = get("mode")
        .and_then(Value::as_str)
        .filter(known)
        .unwrap_or("none");
    let version = get("version")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty());
    json!({
        "mode": mode,
        "running": truthy(get("running")),
        "pid": int(get("pid")),
        "sessions": num(get("sessions")),
        "live": num(get("live")),
        "dormant": num(get("dormant")),
        "startedAt": finite(get("startedAt")),
        "version": version,
        "lastError": text_or_null(get("lastError")),
    })
}

// ---- key order ----
//
// serde_json's `Value` sorts object keys (no `preserve_order`, m67 §3.5), where Node's
// `JSON.stringify` keeps the order the object was built in (84-monitor compares `Object.keys`).
// `/status` and the self-test result are written through `jsonfile::to_compact` in Node's order.

/// `/status` (server.js `buildStatus`, :853-876).
const STATUS: Shape = Shape::Obj(&[
    ("ok", Shape::Any),
    ("version", Shape::Any),
    ("pid", Shape::Any),
    ("startedAt", Shape::Any),
    ("uptimeSec", Shape::Any),
    ("now", Shape::Any),
    ("listen", Shape::Keys(&["host", "port"])),
    ("publicUrl", Shape::Any),
    ("relay", RELAY),
    ("phones", Shape::Arr(&PHONE)),
    ("vscode", Shape::Arr(&VSCODE_WINDOW)),
    ("terminals", Shape::Arr(&TERMINAL)),
    ("screen", Shape::Keys(&["streams"])),
    ("helper", HELPER),
    ("ptyHost", PTY_HOST),
    ("security", SECURITY),
    ("devices", DEVICES),
    ("log", Shape::Arr(&LOG_ENTRY)),
]);

/// server.js:819-827.
const RELAY: Shape = Shape::Keys(&[
    "configured",
    "url",
    "connected",
    "since",
    "sessions",
    "lastError",
    "reconnects",
]);

/// server.js `describePhone` (:791-801).
const PHONE: Shape = Shape::Keys(&[
    "id",
    "ip",
    "client",
    "device",
    "deviceId",
    "via",
    "connectedAt",
    "attached",
    "streaming",
]);

/// vscodeHub.js `monitorStatus` (:252-257).
const VSCODE_WINDOW: Shape = Shape::Keys(&["windowId", "name", "folders", "connectedAt"]);

/// ptyFacade.js `monitorStatus` (:714-722).
const TERMINAL: Shape = Shape::Keys(&[
    "id",
    "title",
    "pid",
    "exited",
    "dormant",
    "mirror",
    "attachedClients",
]);

/// server.js:832-837.
const HELPER: Shape = Shape::Keys(&["running", "pid", "restarts", "lastError"]);

/// server.js:840-850.
const PTY_HOST: Shape = Shape::Keys(&[
    "mode",
    "running",
    "pid",
    "sessions",
    "live",
    "dormant",
    "startedAt",
    "version",
    "lastError",
]);

/// server.js:869-873; `lastAuthFailure` as :1034 records it.
const SECURITY: Shape = Shape::Obj(&[
    ("authFailures", Shape::Any),
    ("rateLimitedIps", Shape::Any),
    ("lastAuthFailure", Shape::Keys(&["ip", "at"])),
]);

/// server.js:874.
const DEVICES: Shape = Shape::Keys(&["count", "legacyEnabled", "pending"]);

/// monitor.js `createLogRing` (:105, :119).
const LOG_ENTRY: Shape = Shape::Keys(&["at", "level", "scope", "msg"]);

/// The self-test result (monitor.js `runSelftest`, :329).
const SELFTEST: Shape = Shape::Obj(&[("ok", Shape::Any), ("steps", Shape::Arr(&STEP))]);

/// A self-test step (monitor.js `timedStep`, :181; the skipped public step, :326).
const STEP: Shape = Shape::Keys(&["name", "ok", "ms", "detail"]);

/// The `POST /status/selftest` body: `JSON.stringify` of the result, keys in monitor.js's order.
pub(crate) fn selftest_body(result: &Value) -> String {
    jsonfile::to_compact(result, &SELFTEST)
}

impl Monitor {
    pub(crate) fn new(
        cfg: Arc<RuntimeConfig>,
        log: Log,
        devices: Arc<Devices>,
        pairing: Arc<Pairing>,
        host_pid: u32,
        tls: Option<Arc<rustls::ClientConfig>>,
    ) -> Arc<Monitor> {
        Arc::new_cyclic(|me| Monitor {
            me: me.clone(),
            cfg,
            log,
            devices,
            pairing,
            started_at: now_ms(),
            host_pid,
            tls,
            markers: Arc::new(Markers::default()),
            sources: Mutex::new(None),
            running: Mutex::new(None),
        })
    }

    /// The rest of the door, once it is listening.
    pub(crate) fn set_sources(&self, sources: Option<Arc<dyn StatusSources>>) {
        *lock(&self.sources) = sources;
    }

    fn sources(&self) -> Option<Arc<dyn StatusSources>> {
        lock(&self.sources).clone()
    }

    /// A one-time self-test marker (`auth.p.client`).
    #[allow(dead_code)] // m67 §13.0 contract; the self-test issues and releases its own markers
    pub(crate) fn marker_new(&self) -> String {
        self.markers.create()
    }

    /// True only for a marker this process issued and has not released yet.
    pub(crate) fn marker_valid(&self, m: &str) -> bool {
        self.markers.has(m)
    }

    #[allow(dead_code)] // m67 §13.0 contract (see marker_new)
    pub(crate) fn marker_release(&self, m: &str) {
        self.markers.release(m);
    }

    /// The `/status` snapshot as a value (before redaction).
    fn build(&self) -> Value {
        let now = now_ms();
        let src = self.sources();
        let (host, port) = src
            .as_ref()
            .map_or_else(|| (self.cfg.host.clone(), self.cfg.port), |s| s.listen());
        let (configured, relay) = src.as_ref().map_or((false, None), |s| s.relay());
        let pending = self.pairing.pending().len();
        let log = self.log.ring();
        let skip = log.len().saturating_sub(200);
        json!({
            "ok": true,
            "version": self.cfg.version,
            "pid": self.host_pid,
            "startedAt": self.started_at,
            "uptimeSec": now.saturating_sub(self.started_at) / 1000,
            "now": now,
            "listen": {"host": host, "port": port},
            "publicUrl": self.cfg.routes.public_url(),
            "relay": relay_block(configured, relay.as_ref()),
            "phones": src.as_ref().map_or_else(Vec::new, |s| s.phones()),
            "vscode": src.as_ref().map_or_else(|| json!([]), |s| s.vscode()),
            "terminals": src.as_ref().map_or_else(|| json!([]), |s| s.terminals()),
            "screen": src.as_ref().map_or_else(|| json!({"streams": 0}), |s| s.screen()),
            "helper": helper_block(src.as_ref().and_then(|s| s.helper()).as_ref()),
            "ptyHost": pty_host_block(src.as_ref().and_then(|s| s.pty_host()).as_ref()),
            "security": src.as_ref().map_or_else(
                || json!({"authFailures": 0, "rateLimitedIps": 0, "lastAuthFailure": null}),
                |s| s.security()
            ),
            "devices": {
                "count": self.devices.count(),
                "legacyEnabled": self.devices.legacy_enabled(),
                "pending": pending,
            },
            "log": log.into_iter().skip(skip).collect::<Vec<Value>>(),
        })
    }

    /// The `/status` body (`JSON.stringify` of the snapshot, keys in Node's order): every known
    /// secret scrubbed from the final text (literals only).
    pub(crate) fn status_json(&self) -> String {
        let text = jsonfile::to_compact(&self.build(), &STATUS);
        self.log.redact_literals(&text)
    }

    /// `POST /status/selftest`: one run at a time; concurrent callers share it. The result is
    /// redacted (literals only; written with [`selftest_body`]).
    pub(crate) async fn selftest(&self) -> Value {
        let (mut rx, start) = {
            let mut slot = lock(&self.running);
            match slot.as_ref() {
                Some(rx) => (rx.clone(), None),
                None => {
                    let (tx, rx) = watch::channel(None);
                    *slot = Some(rx.clone());
                    (rx, Some(tx))
                }
            }
        };
        if let Some(tx) = start {
            self.start_run(tx);
        }
        loop {
            if let Some(v) = rx.borrow().clone() {
                return v;
            }
            if rx.changed().await.is_err() {
                let v = rx.borrow().clone();
                return v.unwrap_or_else(|| json!({"ok": false, "steps": []}));
            }
        }
    }

    fn start_run(&self, tx: watch::Sender<Option<Value>>) {
        let src = self.sources();
        let (host, port) = src
            .as_ref()
            .map_or_else(|| (self.cfg.host.clone(), self.cfg.port), |s| s.listen());
        let relay_configured = src.as_ref().is_some_and(|s| s.relay().0);
        let system = src.as_ref().is_none_or(|s| s.has_system());
        let ctx = selftest::Ctx {
            host,
            port,
            token: self.cfg.token.clone(),
            public_url: self.cfg.routes.public_url(),
            machine_id: self.cfg.machine_id.clone(),
            relay_configured,
            method: if system { "sys.info" } else { "pty.list" },
            tls: self.tls.clone(),
            markers: Arc::clone(&self.markers),
            budget_ms: SELFTEST_BUDGET_MS,
        };
        let me = self.me.clone();
        tokio::spawn(async move {
            let result = selftest::run(ctx).await;
            let Some(me) = me.upgrade() else {
                let _ = tx.send(Some(result));
                return;
            };
            let failed: Vec<&str> = result["steps"]
                .as_array()
                .map(|steps| {
                    steps
                        .iter()
                        .filter(|s| s["ok"] != Value::Bool(true))
                        .filter_map(|s| s["name"].as_str())
                        .collect()
                })
                .unwrap_or_default();
            if failed.is_empty() {
                let n = result["steps"].as_array().map_or(0, Vec::len);
                me.log.info(&format!("self-test passed ({n} steps)"));
            } else {
                me.log
                    .warn(&format!("self-test failed: {}", failed.join("; ")));
            }
            // Redacted in the text the client gets (`selftest_body` writes the value read back
            // here as the same text).
            let text = me.log.redact_literals(&selftest_body(&result));
            let redacted = serde_json::from_str(&text).unwrap_or(result);
            *lock(&me.running) = None;
            let _ = tx.send(Some(redacted));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Clock, ServeKnobs};
    use crate::jsonfile::OValue;
    use crate::routes::Routes;

    /// A literal secret that `/status` must scrub.
    const SECRET: &str = "sekrit-device-name-0123";

    /// The rest of a door as `/status` reads it (objects in serde_json's sorted key order).
    struct Fake;

    impl StatusSources for Fake {
        fn listen(&self) -> (String, u16) {
            ("127.0.0.1".to_string(), 8765)
        }

        fn relay(&self) -> (bool, Option<Value>) {
            let status = json!({"url": "wss://pc.example.com", "connected": true});
            (true, Some(status))
        }

        fn phones(&self) -> Vec<Value> {
            let row = json!({"id": 1, "ip": "127.0.0.1", "client": "app", "device": SECRET,
                "deviceId": "d_1", "via": "direct", "connectedAt": 1, "attached": ["t1"],
                "streaming": false});
            vec![row]
        }

        fn vscode(&self) -> Value {
            json!([{"windowId": "w1", "name": "a", "folders": ["C:/a"], "connectedAt": 1}])
        }

        fn terminals(&self) -> Value {
            json!([{"id": "t1", "title": "pwsh", "pid": 7, "exited": false, "dormant": false,
                "mirror": false, "attachedClients": 1}])
        }

        fn screen(&self) -> Value {
            json!({"streams": 1})
        }

        fn helper(&self) -> Option<Value> {
            Some(json!({"running": true, "pid": 42, "restarts": 0}))
        }

        fn pty_host(&self) -> Option<Value> {
            Some(json!({"mode": "ptyd", "running": true, "pid": 7, "sessions": 1}))
        }

        fn security(&self) -> Value {
            json!({"authFailures": 1, "rateLimitedIps": 1,
                "lastAuthFailure": {"ip": "198.51.100.84", "at": 1}})
        }

        fn has_system(&self) -> bool {
            true
        }
    }

    fn fixture() -> Arc<Monitor> {
        let log = Log::with_debug(Arc::new(|_l: &str| {}), false);
        let clock = Clock::default();
        let cfg = Arc::new(RuntimeConfig {
            config_dir: std::env::temp_dir(),
            config_path: std::env::temp_dir().join("config.json"),
            data_dir: std::env::temp_dir(),
            port: 0,
            host: "127.0.0.1".to_string(),
            token: "t".repeat(43),
            machine_id: String::new(),
            allowed_hosts: Vec::new(),
            user_public_url: None,
            version: "1.0.0".to_string(),
            hostname: "DEV-PC".to_string(),
            user: "you".to_string(),
            platform: "win32",
            knobs: ServeKnobs::default(),
            routes: Arc::new(Routes::new(None, "127.0.0.1", 8765)),
            on_line: Arc::new(|_l: &str| {}),
            clock: clock.clone(),
        });
        let devices = Devices::new(None, log.clone(), clock);
        let pairing = Pairing::new(Arc::clone(&cfg), Arc::clone(&devices), log.clone());
        Monitor::new(cfg, log, devices, pairing, 4242, None)
    }

    /// The keys of an object (or of an array's first item), in order, space-separated.
    fn keys_of(v: Option<&OValue>) -> String {
        match v {
            Some(OValue::Obj(fields)) => {
                let keys: Vec<&str> = fields.iter().map(|(k, _)| k.as_str()).collect();
                keys.join(" ")
            }
            Some(OValue::Arr(items)) => keys_of(items.first()),
            _ => String::new(),
        }
    }

    #[test]
    fn status_in_node_key_order() {
        let m = fixture();
        m.log.info("started");
        m.log.add_secret(SECRET);
        let src: Arc<dyn StatusSources> = Arc::new(Fake);
        m.set_sources(Some(src));
        // Nothing lost or changed on the way: the text reads back as the value.
        let v = m.build();
        let text = jsonfile::to_compact(&v, &STATUS);
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), v);
        // The body is still redacted (its final text).
        let body = m.status_json();
        assert!(body.contains("[redacted]") && !body.contains(SECRET));
        let st = jsonfile::parse(&body).unwrap();
        let keys = |k: &str| keys_of(st.get(k));
        let top = concat!(
            "ok version pid startedAt uptimeSec now listen publicUrl relay phones vscode ",
            "terminals screen helper ptyHost security devices log"
        );
        assert_eq!(keys_of(Some(&st)), top);
        assert_eq!(keys("listen"), "host port");
        assert_eq!(
            keys("relay"),
            "configured url connected since sessions lastError reconnects"
        );
        assert_eq!(
            keys("phones"),
            "id ip client device deviceId via connectedAt attached streaming"
        );
        assert_eq!(keys("vscode"), "windowId name folders connectedAt");
        assert_eq!(
            keys("terminals"),
            "id title pid exited dormant mirror attachedClients"
        );
        assert_eq!(keys("screen"), "streams");
        assert_eq!(keys("helper"), "running pid restarts lastError");
        assert_eq!(
            keys("ptyHost"),
            "mode running pid sessions live dormant startedAt version lastError"
        );
        assert_eq!(
            keys("security"),
            "authFailures rateLimitedIps lastAuthFailure"
        );
        let security = st.get("security").unwrap();
        assert_eq!(keys_of(security.get("lastAuthFailure")), "ip at");
        assert_eq!(keys("devices"), "count legacyEnabled pending");
        assert_eq!(keys("log"), "at level scope msg");
    }

    #[test]
    fn selftest_result_in_node_key_order() {
        let result = json!({"steps": [{"detail": "x", "ms": 3, "name": "a", "ok": true}],
            "ok": true});
        let want = r#"{"ok":true,"steps":[{"name":"a","ok":true,"ms":3,"detail":"x"}]}"#;
        assert_eq!(selftest_body(&result), want);
        // Read back after redaction, the value is written as the same text.
        let back: Value = serde_json::from_str(want).unwrap();
        assert_eq!(selftest_body(&back), want);
        let empty = json!({"ok": false, "steps": []});
        assert_eq!(selftest_body(&empty), r#"{"ok":false,"steps":[]}"#);
    }

    #[test]
    fn assets_and_blocks() {
        let (body, kind) = asset("/monitor/").unwrap();
        assert_eq!(kind, "text/html; charset=utf-8");
        assert!(body.len() > 1000);
        assert_eq!(asset("/monitor").unwrap().0, body);
        assert_eq!(asset("/monitor/icon.svg").unwrap().1, "image/svg+xml");
        assert!(asset("/monitor/../config.json").is_none());
        assert!(MONITOR_CSP.contains("img-src 'self' data:; connect-src 'self'; font-src 'self';"));
        let h = helper_block(None);
        assert_eq!(h["lastError"], "windows helper not available");
        assert_eq!(h["pid"], Value::Null);
        let h = helper_block(Some(&json!({"running": true, "pid": 42, "restarts": 2})));
        assert_eq!(
            h,
            json!({"running": true, "pid": 42, "restarts": 2, "lastError": null})
        );
        let p = pty_host_block(Some(&json!({"mode": "ptyd", "sessions": 3, "version": ""})));
        assert_eq!(p["mode"], "ptyd");
        assert_eq!(p["sessions"], 3);
        assert_eq!(p["version"], Value::Null);
        assert_eq!(pty_host_block(None)["mode"], "none");
        let r = relay_block(
            true,
            Some(&json!({"url": "wss://pc.example.com", "sessions": 2})),
        );
        assert_eq!(r["configured"], true);
        assert_eq!(r["sessions"], 2);
        assert_eq!(r["lastError"], Value::Null);
        assert_eq!(relay_block(false, None)["url"], Value::Null);
    }
}
