//! The monitor's self-test (m67 §6.13; monitor.js:124-321): the local `/healthz`, a local
//! WebSocket `auth` with the real token and a one-time marker, then (only with an http(s) public
//! URL) the public `/healthz` and a public WebSocket round trip, within 14.5 s.

use std::collections::HashSet;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;
use url::Url;

use crate::relaycfg::valid_machine_id;
use crate::tls::{self, WsConnErr};
use crate::util::{b64url, encode_uri_component, js_slice, lock, random_bytes};

pub(crate) const SELFTEST_BUDGET_MS: u64 = 14_500;

/// The self-test's own `/ws` connections (`auth.p.client`): trusted only while issued and not
/// released by this process.
#[derive(Default)]
pub(crate) struct Markers {
    live: Mutex<HashSet<String>>,
}

impl Markers {
    pub(crate) fn create(&self) -> String {
        let fallback = |_e: String| crate::util::now_ms().to_le_bytes().to_vec();
        let bytes = random_bytes(12).unwrap_or_else(fallback);
        let m = format!("selftest-{}", b64url(&bytes));
        lock(&self.live).insert(m.clone());
        m
    }

    pub(crate) fn release(&self, m: &str) {
        lock(&self.live).remove(m);
    }

    pub(crate) fn has(&self, m: &str) -> bool {
        lock(&self.live).contains(m)
    }
}

/// What a run needs.
pub(crate) struct Ctx {
    /// The listen address and the bound port.
    pub host: String,
    pub port: u16,
    pub token: String,
    /// The runtime `publicUrl`.
    pub public_url: Option<String>,
    pub machine_id: String,
    pub relay_configured: bool,
    /// `sys.info`, or `pty.list` without the system methods.
    pub method: &'static str,
    pub tls: Option<Arc<rustls::ClientConfig>>,
    pub markers: Arc<Markers>,
    pub budget_ms: u64,
}

/// `Math.round(ms / 100) / 10` as JavaScript prints it.
fn secs_text(ms: u64) -> String {
    let tenths = (ms + 50) / 100;
    let (whole, frac) = (tenths / 10, tenths % 10);
    if frac == 0 {
        whole.to_string()
    } else {
        format!("{whole}.{frac}")
    }
}

fn elapsed_ms(t0: Instant) -> u64 {
    u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn remaining_ms(deadline: Instant, cap: u64) -> u64 {
    let left = deadline.saturating_duration_since(Instant::now());
    u64::try_from(left.as_millis()).unwrap_or(u64::MAX).min(cap)
}

/// monitor.js `timedStep`.
async fn timed_step<F, Fut>(steps: &mut Vec<Value>, name: &str, deadline: Instant, cap: u64, f: F)
where
    F: FnOnce(u64) -> Fut,
    Fut: Future<Output = Result<String, String>>,
{
    let t0 = Instant::now();
    let budget = remaining_ms(deadline, cap);
    let (ok, detail) = if budget < 200 {
        (false, "skipped: self-test time budget used up".to_string())
    } else {
        match tokio::time::timeout(Duration::from_millis(budget), f(budget)).await {
            Ok(Ok(detail)) => (true, detail),
            Ok(Err(e)) => (false, e),
            Err(_) => (false, format!("timed out after {} s", secs_text(budget))),
        }
    };
    steps.push(json!({"name": name, "ok": ok, "ms": elapsed_ms(t0), "detail": detail}));
}

/// The useful part of a reqwest error (the innermost cause).
fn network_error(e: &reqwest::Error) -> String {
    use std::error::Error as _;
    let mut source = e.source();
    let mut innermost = None;
    while let Some(s) = source {
        if let Some(io) = s.downcast_ref::<std::io::Error>() {
            return tls::io_text(io);
        }
        innermost = Some(s.to_string());
        source = s.source();
    }
    innermost.unwrap_or_else(|| "network error".to_string())
}

/// `(status, JSON body or null, text)`.
type Fetched = (u16, Value, String);

/// monitor.js `getJson`.
async fn get_json(client: &reqwest::Client, url: &str, timeout_ms: u64) -> Result<Fetched, String> {
    let host = Url::parse(url)
        .map(|u| tls::authority(&u))
        .unwrap_or_default();
    let send = client.get(url).header("Cache-Control", "no-store").send();
    let res = match tokio::time::timeout(Duration::from_millis(timeout_ms), send).await {
        Err(_) => {
            let why = format!("no answer within {} s", secs_text(timeout_ms));
            return Err(format!("cannot reach {host}: {why}"));
        }
        Ok(Err(e)) => return Err(format!("cannot reach {host}: {}", network_error(&e))),
        Ok(Ok(res)) => res,
    };
    let status = res.status().as_u16();
    let text = res.text().await.unwrap_or_default();
    let body = serde_json::from_str(&text).unwrap_or(Value::Null);
    Ok((status, body, text))
}

/// What a value shows in a template string (`'?'` when missing).
fn shown(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "?".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// A phone WebSocket: `auth` with the real token, then one `method` round trip.
pub(crate) struct RoundTrip<'a> {
    pub url: &'a str,
    pub token: &'a str,
    pub client_name: &'a str,
    pub origin: Option<&'a str>,
    pub method: &'a str,
    pub timeout_ms: u64,
    pub tls: &'a Arc<rustls::ClientConfig>,
}

/// monitor.js `wsRoundTrip`: a short description, or why it failed.
pub(crate) async fn ws_round_trip(rt: RoundTrip<'_>) -> Result<String, String> {
    let t0 = Instant::now();
    let mut auth_ms = 0u64;
    let work = round_trip(&rt, t0, &mut auth_ms);
    let outcome = tokio::time::timeout(Duration::from_millis(rt.timeout_ms), work).await;
    match outcome {
        Ok(result) => result,
        Err(_) if auth_ms > 0 => Err(format!("{} did not answer in time", rt.method)),
        Err(_) => Err("no answer to auth in time".to_string()),
    }
}

async fn round_trip(rt: &RoundTrip<'_>, t0: Instant, auth_ms: &mut u64) -> Result<String, String> {
    let url = Url::parse(rt.url).map_err(|e| format!("Invalid URL: {e}"))?;
    let extra: Vec<(&str, String)> = rt
        .origin
        .map(|o| vec![("Origin", o.to_string())])
        .unwrap_or_default();
    let req = tls::ws_request(&url, &extra)?;
    let timeout = Duration::from_millis(rt.timeout_ms.max(500));
    let mut ws = match tls::connect_ws_full(&url, req, rt.tls, timeout).await {
        Ok(ws) => ws,
        Err(WsConnErr::Refused(code)) => return Err(format!("HTTP {code} on WebSocket upgrade")),
        Err(e) => return Err(e.text()),
    };
    let auth = json!({"t": "req", "id": 1, "m": "auth",
        "p": {"token": rt.token, "client": rt.client_name}});
    let result = exchange(&mut ws, rt, &auth, t0, auth_ms).await;
    let frame = CloseFrame {
        code: CloseCode::from(1000),
        reason: "self-test done".into(),
    };
    let bye = ws.send(Message::Close(Some(frame)));
    let _ = tokio::time::timeout(Duration::from_secs(1), bye).await;
    result
}

async fn exchange(
    ws: &mut tls::WsClient,
    rt: &RoundTrip<'_>,
    auth: &Value,
    t0: Instant,
    auth_ms: &mut u64,
) -> Result<String, String> {
    ws.send(Message::text(auth.to_string()))
        .await
        .map_err(|e| e.to_string())?;
    loop {
        let text = match ws.next().await {
            None => return Err("socket closed (1006)".to_string()),
            Some(Err(e)) => return Err(e.to_string()),
            Some(Ok(Message::Close(f))) => {
                let (code, why) = f.map_or((1005, String::new()), |f| {
                    (u16::from(f.code), f.reason.as_str().to_string())
                });
                let why = if why.is_empty() {
                    String::new()
                } else {
                    format!(": {why}")
                };
                return Err(format!("socket closed ({code}{why})"));
            }
            Some(Ok(Message::Text(t))) => t.as_str().to_string(),
            Some(Ok(_)) => continue,
        };
        let Ok(msg) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if msg.get("t").and_then(Value::as_str) != Some("res") {
            continue;
        }
        let ok = msg.get("ok") == Some(&Value::Bool(true));
        let e = msg
            .get("e")
            .and_then(Value::as_str)
            .filter(|e| !e.is_empty())
            .unwrap_or("unknown error");
        match msg.get("id").and_then(Value::as_i64) {
            Some(1) => {
                if !ok {
                    return Err(format!("auth refused: {e}"));
                }
                *auth_ms = elapsed_ms(t0).max(1);
                let call = json!({"t": "req", "id": 2, "m": rt.method, "p": {}});
                ws.send(Message::text(call.to_string()))
                    .await
                    .map_err(|e| e.to_string())?;
            }
            Some(2) => {
                let method = rt.method;
                if !ok {
                    return Err(format!("{method} failed: {e}"));
                }
                let host = msg.pointer("/r/hostname").and_then(Value::as_str);
                let what = match host.filter(|h| !h.is_empty() && method == "sys.info") {
                    Some(h) => format!(" ({h})"),
                    None => String::new(),
                };
                let auth = *auth_ms;
                let rest = elapsed_ms(t0).saturating_sub(auth);
                return Ok(format!("auth {auth} ms, {method}{what} {rest} ms"));
            }
            _ => {}
        }
    }
}

fn no_tls() -> String {
    "TLS setup failed: see the log".to_string()
}

/// Step 1: this door's `/healthz`.
async fn local_healthz(
    client: Option<reqwest::Client>,
    url: String,
    ms: u64,
) -> Result<String, String> {
    let client = client.ok_or_else(no_tls)?;
    let (status, body, text) = get_json(&client, &url, ms).await?;
    if status != 200 || body.get("ok") != Some(&Value::Bool(true)) {
        return Err(format!("HTTP {status}: {}", js_slice(&text, 120)));
    }
    let version = match body.get("version") {
        None => "undefined".to_string(),
        some => shown(some),
    };
    Ok(format!("HTTP 200, version {version}"))
}

/// Step 3: the public `/healthz` (with a relay, this PC must be online on it).
async fn public_healthz(
    client: Option<reqwest::Client>,
    url: String,
    relay: bool,
    ms: u64,
) -> Result<String, String> {
    let client = client.ok_or_else(no_tls)?;
    let (status, body, text) = get_json(&client, &url, ms).await?;
    if status != 200 || body.get("ok") != Some(&Value::Bool(true)) {
        let head = js_slice(&text, 120);
        let head = if head.is_empty() {
            "empty response"
        } else {
            head
        };
        return Err(format!("HTTP {status}: {head}"));
    }
    let online = match body.get("online") {
        None | Some(Value::Null) => body.get("pcOnline"),
        some => some,
    };
    if relay && online != Some(&Value::Bool(true)) {
        let msg = "relay is up but reports pcOnline:false — this PC is not connected to it";
        return Err(msg.to_string());
    }
    Ok(if relay {
        format!(
            "HTTP 200, relay {}, pcOnline: true",
            shown(body.get("relay"))
        )
    } else {
        format!("HTTP 200, version {}", shown(body.get("version")))
    })
}

/// Steps 2 and 4: a phone round trip under a fresh marker.
struct Phone {
    url: String,
    origin: Option<String>,
    token: String,
    method: &'static str,
    tls: Option<Arc<rustls::ClientConfig>>,
    markers: Arc<Markers>,
}

impl Phone {
    async fn run(&self, ms: u64) -> Result<String, String> {
        let cfg = self.tls.as_ref().ok_or_else(no_tls)?;
        let marker = self.markers.create();
        let rt = RoundTrip {
            url: &self.url,
            token: &self.token,
            client_name: &marker,
            origin: self.origin.as_deref(),
            method: self.method,
            timeout_ms: ms,
            tls: cfg,
        };
        let result = ws_round_trip(rt).await;
        self.markers.release(&marker);
        result
    }
}

/// monitor.js `runSelftest`: `{ok, steps:[{name, ok, ms, detail}]}` (not redacted yet).
pub(crate) async fn run(ctx: Ctx) -> Value {
    let deadline = Instant::now() + Duration::from_millis(ctx.budget_ms);
    let mut steps: Vec<Value> = Vec::new();
    let host = match ctx.host.as_str() {
        "" | "0.0.0.0" | "::" => "127.0.0.1",
        h => h,
    };
    let host_part = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let local_base = format!("http://{host_part}:{}", ctx.port);
    let method = ctx.method;
    let tls_cfg = ctx.tls.clone();
    let client = tls_cfg.as_ref().and_then(|c| tls::http_client(c).ok());

    let url = format!("{local_base}/healthz");
    let c = client.clone();
    let step = |ms| local_healthz(c, url, ms);
    timed_step(
        &mut steps,
        "Local agent responds (/healthz)",
        deadline,
        3000,
        step,
    )
    .await;

    let name = format!("Local WebSocket: auth + {method}");
    let phone = Phone {
        url: format!("ws://{host_part}:{}/ws", ctx.port),
        origin: None,
        token: ctx.token.clone(),
        method,
        tls: tls_cfg.clone(),
        markers: Arc::clone(&ctx.markers),
    };
    timed_step(&mut steps, &name, deadline, 4000, |ms| phone.run(ms)).await;

    let public = ctx
        .public_url
        .as_deref()
        .map(|u| u.trim_end_matches('/').to_string())
        .unwrap_or_default();
    let lower = public.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        let relay = ctx.relay_configured;
        let query = if valid_machine_id(&ctx.machine_id) {
            format!("?m={}", encode_uri_component(&ctx.machine_id))
        } else {
            String::new()
        };
        let name = format!("Public endpoint reachable ({public}/healthz)");
        let url = format!("{public}/healthz{query}");
        let c = client.clone();
        let step = |ms| public_healthz(c, url, relay, ms);
        timed_step(&mut steps, &name, deadline, 5000, step).await;
        let name = format!("Public round trip (phone path): auth + {method}");
        let phone = Phone {
            url: format!("ws{}/ws{query}", &public[4..]),
            origin: Some(public.clone()),
            token: ctx.token.clone(),
            method,
            tls: tls_cfg.clone(),
            markers: Arc::clone(&ctx.markers),
        };
        timed_step(&mut steps, &name, deadline, 8000, |ms| phone.run(ms)).await;
    } else {
        let detail = "skipped: no relay or public URL configured (local network only)";
        steps.push(json!({"name": "Public access", "ok": true, "ms": 0, "detail": detail}));
    }
    let ok = steps.iter().all(|s| s["ok"] == Value::Bool(true));
    json!({"ok": ok, "steps": steps})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_and_numbers() {
        let m = Markers::default();
        let a = m.create();
        assert!(a.starts_with("selftest-") && a.len() == 9 + 16);
        assert!(m.has(&a));
        m.release(&a);
        assert!(!m.has(&a));
        assert!(!m.has("selftest-forged"));
        assert_eq!(secs_text(3000), "3");
        assert_eq!(secs_text(2950), "3");
        assert_eq!(secs_text(1234), "1.2");
        assert_eq!(secs_text(250), "0.3");
        assert_eq!(shown(None), "?");
        assert_eq!(shown(Some(&json!("1.2.0"))), "1.2.0");
        assert_eq!(shown(Some(&json!(2))), "2");
    }

    #[test]
    fn a_run_against_nothing_fails_quickly_without_a_public_url() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // A port nobody listens on (bound, then released).
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let ctx = Ctx {
            host: "0.0.0.0".to_string(),
            port,
            token: "t".repeat(43),
            public_url: None,
            machine_id: String::new(),
            relay_configured: false,
            method: "sys.info",
            tls: tls::client_config(None).ok(),
            markers: Arc::new(Markers::default()),
            budget_ms: 3000,
        };
        let markers = Arc::clone(&ctx.markers);
        let r = rt.block_on(run(ctx));
        assert_eq!(r["ok"], false);
        let steps = r["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0]["name"], "Local agent responds (/healthz)");
        assert_eq!(steps[0]["ok"], false);
        let detail = steps[0]["detail"].as_str().unwrap();
        assert!(
            detail.starts_with(&format!("cannot reach 127.0.0.1:{port}: ")),
            "{detail}"
        );
        assert_eq!(steps[1]["name"], "Local WebSocket: auth + sys.info");
        assert_eq!(steps[1]["ok"], false);
        assert_eq!(steps[2]["name"], "Public access");
        assert_eq!(steps[2]["ok"], true);
        assert!(!markers.has("selftest-x"));
    }
}
