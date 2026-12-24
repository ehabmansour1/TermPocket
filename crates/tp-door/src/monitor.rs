//! The local monitor (m67 §6.13; monitor.js, server.js:668-877): the `/status` snapshot, the
//! shared self-test run, the self-test markers and the embedded `/monitor` dashboard. The HTTP
//! gate (direct loopback, loopback Host, Origin, `Sec-Fetch-Site`) is the front door's.

use std::sync::{Arc, Mutex, Weak};

use serde_json::{json, Value};
use tokio::sync::watch;

use crate::config::RuntimeConfig;
use crate::devices::Devices;
use crate::log::Log;
use crate::pairing::Pairing;
use crate::selftest::{self, Markers, SELFTEST_BUDGET_MS};
use crate::util::{lock, now_ms};

/// The dashboard's CSP: its own files, fetches to this door, nothing external.
pub(crate) const MONITOR_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
                                      img-src 'self' data:; connect-src 'self'; font-src 'self'; \
                                      base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// The dashboard files (byte copies of agent/monitor/*).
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

    /// The `/status` body: every known secret scrubbed from the final text (literals only).
    pub(crate) fn status_json(&self) -> String {
        self.log.redact_literals(&self.build().to_string())
    }

    /// `POST /status/selftest`: one run at a time; concurrent callers share it. The result is
    /// redacted (literals only).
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
            let text = me.log.redact_literals(&result.to_string());
            let redacted = serde_json::from_str(&text).unwrap_or(result);
            *lock(&me.running) = None;
            let _ = tx.send(Some(redacted));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
