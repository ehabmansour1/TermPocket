//! The front door's listener (m67 §6.1, §6.5, §6.13 gate; server.js): hyper HTTP/1.1 with
//! upgrades. Plain requests: the Host check, the loopback monitor (`/status`, `/monitor`),
//! `/healthz`, `/pair`, then the static PWA (statics.rs). Upgrades: closing → 503, Host → 421,
//! Origin → 403, `/ws` and `/vscode` (else 404), the ws handshake checks, then the socket goes to
//! the gate (gate.rs).

use std::collections::HashMap;
use std::convert::Infallible;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http::header::{HeaderName, HeaderValue, HOST};
use http::{HeaderMap, Method, Request, Response, StatusCode, Version};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use url::Url;

use crate::bus::Bus;
use crate::clients::Clients;
use crate::config::{Clock, RuntimeConfig};
use crate::conn::ConnHandle;
use crate::devices::Devices;
use crate::door::ReplyFuture;
use crate::gate::{self, Kind, Security};
use crate::limiter::{Limiter, MAX_FAILURES, WINDOW_MS};
use crate::log::Log;
use crate::methods::MethodTable;
use crate::monitor::{self, Monitor, MONITOR_CSP};
use crate::pairing::Pairing;
use crate::pairpage::PAIR_CSP;
use crate::peer::{node_header, PeerInfo};
use crate::policy::{monitor_origin_ok, OriginReq, Policy};
use crate::util::{js_slice, lock};
use crate::wscodec::{self, Opts, MAX_PAYLOAD};

/// server.js `AUTH_TIMEOUT_MS`.
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
/// hyper's limit for a request's header block.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(60);
/// After `1001 agent shutting down`, how long the sockets get before they are destroyed.
const STOP_GRACE: Duration = Duration::from_millis(500);
/// server.js:625.
const MISDIRECTED: &str = "Misdirected Request: unknown Host. If this is a name you use for this \
                           PC, add it to \"allowedHosts\" in config.json.";
const TEXT: &str = "text/plain; charset=utf-8";
const JSON: &str = "application/json; charset=utf-8";
const HTML: &str = "text/html; charset=utf-8";

/// A response body: a buffer or a file stream.
pub(crate) type Body = UnsyncBoxBody<Bytes, io::Error>;

/// A `/vscode` window's `hello` (the hub, vscodehub.rs): `{version}` or why it is refused.
pub(crate) trait VscodeHandler: Send + Sync {
    fn hello(&self, conn: ConnHandle, p: Value, remote: &str) -> Result<Value, String>;
}

/// What the front door is built from (door.rs).
pub(crate) struct FrontDoorDeps {
    pub cfg: Arc<RuntimeConfig>,
    pub log: Log,
    pub web_root: PathBuf,
    pub devices: Arc<Devices>,
    pub pairing: Arc<Pairing>,
    pub monitor: Arc<Monitor>,
    pub bus: Arc<Bus>,
    pub methods: MethodTable,
    pub vscode: Arc<dyn VscodeHandler>,
}

/// A failed bind: `EADDRINUSE`, another OS code name, or `ELISTEN`; `message` is the cause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BindError {
    pub code: String,
    pub message: String,
}

/// The front door's shared state (gate.rs and relaybridge.rs read it).
pub(crate) struct Front {
    pub(crate) cfg: Arc<RuntimeConfig>,
    pub(crate) log: Log,
    pub(crate) web_root: PathBuf,
    pub(crate) pairing: Arc<Pairing>,
    pub(crate) devices: Arc<Devices>,
    pub(crate) monitor: Arc<Monitor>,
    pub(crate) bus: Arc<Bus>,
    pub(crate) methods: MethodTable,
    pub(crate) vscode: Arc<dyn VscodeHandler>,
    pub(crate) clients: Arc<Clients>,
    pub(crate) policy: Arc<Policy>,
    pub(crate) limiter: Arc<Limiter>,
    pub(crate) security: Mutex<Security>,
    /// `pty, vscode, [sys], [screen], [input], devices`.
    pub(crate) base_features: Vec<String>,
    /// `device.connected` throttle: device id (or `legacy:<ip>`) → when.
    pub(crate) announced: Mutex<HashMap<String, u64>>,
    pub(crate) auth_timeout: Duration,
}

/// The listening front door (`FrontDoorDeps` → `bind`).
pub(crate) struct FrontDoor {
    front: Arc<Front>,
    addr: SocketAddr,
    stop_tx: watch::Sender<bool>,
    stopped: AtomicBool,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

/// The OS code name Node reports for a failed listen.
fn bind_error(e: &io::Error) -> BindError {
    let code = match e.kind() {
        io::ErrorKind::AddrInUse => "EADDRINUSE",
        io::ErrorKind::PermissionDenied => "EACCES",
        io::ErrorKind::AddrNotAvailable => "EADDRNOTAVAIL",
        _ => "ELISTEN",
    };
    BindError {
        code: code.to_string(),
        message: e.to_string(),
    }
}

/// Door methods whose presence adds a feature.
const METHOD_FEATURES: [(&str, &str); 3] = [
    ("sys.info", "sys"),
    ("screen.start", "screen"),
    ("input.mouse", "input"),
];

/// `pty, vscode`, then `sys`, `screen`, `input` when their methods exist, then `devices`.
fn base_features(methods: &MethodTable) -> Vec<String> {
    let mut out = vec!["pty".to_string(), "vscode".to_string()];
    for (m, f) in METHOD_FEATURES {
        if methods.has(m) {
            out.push(f.to_string());
        }
    }
    out.push("devices".to_string());
    out
}

impl FrontDoor {
    /// Binds `cfg.host:cfg.port` and starts serving (inside the door's runtime).
    pub(crate) async fn bind(deps: FrontDoorDeps) -> Result<FrontDoor, BindError> {
        let cfg = Arc::clone(&deps.cfg);
        let target = (cfg.host.as_str(), cfg.port);
        let listener = TcpListener::bind(target)
            .await
            .map_err(|e| bind_error(&e))?;
        let addr = listener.local_addr().map_err(|e| bind_error(&e))?;
        let machine = crate::sysinfo::os_info().hostname;
        let policy = Arc::new(Policy::new(&cfg, &machine));
        let (max, window) = match cfg.knobs.rate_limit {
            Some((max, window)) => (max as usize, window),
            None => (MAX_FAILURES, WINDOW_MS),
        };
        // Wall time, as server.js's limiter (Date.now()): `test.clock` does not age failures out.
        let limiter = Arc::new(Limiter::new(max, window, Clock::default()));
        for name in deps.methods.defined_twice() {
            let line = format!("server: method {name} defined twice; keeping the first");
            deps.log.warn(&line);
        }
        let knob = cfg.knobs.auth_timeout_ms;
        let auth_timeout = knob.map_or(AUTH_TIMEOUT, Duration::from_millis);
        let front = Arc::new(Front {
            base_features: base_features(&deps.methods),
            clients: Clients::new(deps.log.clone()),
            cfg,
            log: deps.log,
            web_root: deps.web_root,
            pairing: deps.pairing,
            devices: deps.devices,
            monitor: deps.monitor,
            bus: deps.bus,
            methods: deps.methods,
            vscode: deps.vscode,
            policy,
            limiter,
            security: Mutex::new(Security::default()),
            announced: Mutex::new(HashMap::new()),
            auth_timeout,
        });
        let weak = Arc::downgrade(&front);
        let on_change = Arc::new(move || {
            if let Some(front) = weak.upgrade() {
                let features = gate::features(&front);
                let p = json!({ "features": features });
                front.clients.broadcast("features.changed", p);
            }
        });
        front.bus.attach(Arc::clone(&front.clients), on_change);
        let (stop_tx, stop_rx) = watch::channel(false);
        let accept = tokio::spawn(accept_loop(Arc::clone(&front), listener, stop_rx));
        let sweep = tokio::spawn(sweep_loop(Arc::clone(&front.limiter)));
        Ok(FrontDoor {
            front,
            addr,
            stop_tx,
            stopped: AtomicBool::new(false),
            tasks: Mutex::new(vec![accept, sweep]),
        })
    }

    /// The bound address (port 0 resolved).
    pub(crate) fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub(crate) fn clients(&self) -> Arc<Clients> {
        Arc::clone(&self.front.clients)
    }

    pub(crate) fn policy(&self) -> Arc<Policy> {
        Arc::clone(&self.front.policy)
    }

    /// `/status.security`.
    pub(crate) fn security(&self) -> Value {
        gate::security_json(&self.front)
    }

    pub(crate) fn front(&self) -> &Arc<Front> {
        &self.front
    }

    /// Stops accepting, closes every socket `1001 agent shutting down`, destroys what is left
    /// after 500 ms.
    pub(crate) async fn stop(&self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        let clients = &self.front.clients;
        clients.set_closing();
        self.stop_tx.send_replace(true);
        clients.close_all(1001, "agent shutting down", false);
        let deadline = tokio::time::Instant::now() + STOP_GRACE;
        while clients.open_sockets() > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        clients.close_all(1006, "", true);
        for task in lock(&self.tasks).drain(..) {
            task.abort();
        }
    }
}

impl Drop for FrontDoor {
    fn drop(&mut self) {
        self.stop_tx.send_replace(true);
        for task in lock(&self.tasks).drain(..) {
            task.abort();
        }
    }
}

async fn sweep_loop(limiter: Arc<Limiter>) {
    let mut tick = tokio::time::interval(limiter.sweep_every());
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await;
    loop {
        tick.tick().await;
        limiter.sweep();
    }
}

async fn accept_loop(front: Arc<Front>, listener: TcpListener, mut stop: watch::Receiver<bool>) {
    loop {
        let accepted = tokio::select! {
            r = listener.accept() => r,
            _ = stop.wait_for(|s| *s) => return,
        };
        match accepted {
            Ok((stream, peer)) => {
                let _ = stream.set_nodelay(true);
                tokio::spawn(serve_conn(Arc::clone(&front), stream, peer, stop.clone()));
            }
            Err(e) => {
                front.log.debug(&format!("http: accept failed: {e}"));
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

async fn serve_conn(
    front: Arc<Front>,
    stream: TcpStream,
    peer: SocketAddr,
    mut stop: watch::Receiver<bool>,
) {
    let svc_front = Arc::clone(&front);
    let svc = service_fn(move |req: Request<Incoming>| {
        let front = Arc::clone(&svc_front);
        async move { Ok::<Response<Body>, Infallible>(handle(front, peer, req).await) }
    });
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .keep_alive(true)
        .header_read_timeout(HEADER_READ_TIMEOUT);
    let io = TokioIo::new(stream);
    let conn = builder.serve_connection(io, svc).with_upgrades();
    tokio::pin!(conn);
    let done = tokio::select! {
        r = conn.as_mut() => Some(r),
        _ = stop.wait_for(|s| *s) => None,
    };
    let result = match done {
        Some(r) => r,
        None => {
            conn.as_mut().graceful_shutdown();
            match tokio::time::timeout(STOP_GRACE, conn.as_mut()).await {
                Ok(r) => r,
                Err(_) => return,
            }
        }
    };
    if let Err(e) = result {
        let line = format!("http: connection from {peer}: {e}");
        front.log.debug(&line);
    }
}

// ---- responses ------------------------------------------------------------------------------

pub(crate) fn full(b: Bytes) -> Body {
    let body = Full::new(b).map_err(|never: Infallible| match never {});
    body.boxed_unsync()
}

/// A response with these headers in this order (a repeated name replaces the earlier value).
pub(crate) fn response(status: u16, headers: &[(&str, String)], body: Body) -> Response<Body> {
    let mut res = Response::new(body);
    *res.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let map = res.headers_mut();
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes());
        let value = HeaderValue::from_str(value);
        if let (Ok(name), Ok(value)) = (name, value) {
            map.insert(name, value);
        }
    }
    res
}

/// server.js `baseHeaders`.
pub(crate) fn base_headers() -> Vec<(&'static str, String)> {
    vec![
        ("X-Content-Type-Options", "nosniff".to_string()),
        ("Referrer-Policy", "no-referrer".to_string()),
        ("X-Frame-Options", "DENY".to_string()),
    ]
}

/// server.js `sendText`: base headers, the type, the length, `no-store`, then `extra`; a HEAD
/// gets the headers only.
pub(crate) fn send_text(
    head: bool,
    status: u16,
    text: &str,
    content_type: &str,
    extra: &[(&'static str, String)],
) -> Response<Body> {
    let body = Bytes::copy_from_slice(text.as_bytes());
    let mut headers = base_headers();
    headers.push(("Content-Type", content_type.to_string()));
    headers.push(("Content-Length", body.len().to_string()));
    headers.push(("Cache-Control", "no-store".to_string()));
    headers.extend(extra.iter().cloned());
    let body = if head { full(Bytes::new()) } else { full(body) };
    response(status, &headers, body)
}

fn not_found(head: bool) -> Response<Body> {
    send_text(head, 404, "Not Found", TEXT, &[])
}

fn forbidden(head: bool) -> Response<Body> {
    send_text(head, 403, "Forbidden", TEXT, &[])
}

fn not_allowed(head: bool, allow: &str) -> Response<Body> {
    let extra = [("Allow", allow.to_string())];
    send_text(head, 405, "Method Not Allowed", TEXT, &extra)
}

// ---- requests -------------------------------------------------------------------------------

/// The WHATWG pathname Node routes on (`new URL(req.url, 'http://localhost')`), with the URL.
fn parse_target(target: &str) -> Option<Url> {
    let base = Url::parse("http://localhost/").ok()?;
    base.join(target).ok()
}

/// `JSON.stringify(String(v ?? '').slice(0, 100))`.
fn quoted(v: Option<&str>) -> String {
    let cut = js_slice(v.unwrap_or_default(), 100);
    serde_json::to_string(cut).unwrap_or_default()
}

async fn handle(front: Arc<Front>, remote: SocketAddr, req: Request<Incoming>) -> Response<Body> {
    let peer = PeerInfo::classify(&remote.ip().to_string(), req.headers());
    let target = req.uri().to_string();
    if wscodec::is_upgrade(req.headers()) {
        let url = parse_target(&target);
        let path = url.map(|u| u.path().to_string()).unwrap_or_default();
        return upgrade(&front, peer, req, &path);
    }
    // Node's HTTP layer (requireHostHeader, RFC 9112 §3.2): an HTTP/1.1 request without any Host
    // header is a bare 400 that ends the connection; an empty Host goes on to the 421 below.
    if req.version() == Version::HTTP_11 && !req.headers().contains_key(HOST) {
        return response(
            400,
            &[("Connection", "close".to_string())],
            full(Bytes::new()),
        );
    }
    let head = req.method() == Method::HEAD;
    let Some(url) = parse_target(&target) else {
        return send_text(head, 400, "Bad Request", TEXT, &[]);
    };
    let pathname = url.path();
    let headers = req.headers();
    let host = node_header(headers, "host");
    if front.policy.check_host(host.as_deref()).is_none() {
        let (h, ip) = (quoted(host.as_deref()), &peer.remote_ip);
        front.log.warn(&format!("http: refused Host {h} from {ip}"));
        return send_text(head, 421, MISDIRECTED, TEXT, &[]);
    }
    let status = pathname == "/status" || pathname == "/status/selftest";
    if status || pathname == "/monitor" || pathname.starts_with("/monitor/") {
        return handle_monitor(&front, &peer, req.method(), headers, pathname).await;
    }
    let get = req.method() == Method::GET || head;
    if pathname == "/healthz" {
        if !get {
            return not_allowed(head, "GET, HEAD");
        }
        let body = json!({"ok": true, "version": front.cfg.version}).to_string();
        return send_text(head, 200, &body, JSON, &[]);
    }
    if !get {
        return not_allowed(head, "GET, HEAD");
    }
    if pathname == "/pair" || pathname == "/pair/" {
        if !peer.direct_local || !Policy::is_loopback_host(host.as_deref()) {
            return not_found(head);
        }
        // `?new=1` changes state: a page of another site must not keep voiding the code.
        if !fetch_site_ok(headers) {
            return forbidden(head);
        }
        let mut new = false;
        if let Some((_, v)) = url.query_pairs().find(|(k, _)| k == "new") {
            new = v == "1";
        }
        let page = front.pairing.page(new);
        let extra = [("Content-Security-Policy", PAIR_CSP.to_string())];
        return send_text(head, 200, &page, HTML, &extra);
    }
    crate::statics::serve(&front.web_root, head, pathname, headers, &front.log).await
}

/// `Sec-Fetch-Site` absent, `same-origin` or `none`.
fn fetch_site_ok(headers: &HeaderMap) -> bool {
    let site = node_header(headers, "sec-fetch-site");
    site.is_none_or(|s| s == "same-origin" || s == "none")
}

/// `--test-echo` (test knobs): `/__echo` is the Autobahn echo socket.
fn knob_echo(front: &Front) -> bool {
    front.cfg.knobs.test_echo
}

/// The loopback monitor (§6.13).
async fn handle_monitor(
    front: &Front,
    peer: &PeerInfo,
    method: &Method,
    headers: &HeaderMap,
    pathname: &str,
) -> Response<Body> {
    let head = method == Method::HEAD;
    let host = node_header(headers, "host");
    if !peer.direct_no_proxy || !Policy::is_loopback_host(host.as_deref()) {
        return not_found(head);
    }
    let origin = node_header(headers, "origin");
    if !monitor_origin_ok(origin.as_deref(), host.as_deref()) || !fetch_site_ok(headers) {
        return forbidden(head);
    }
    let get = method == Method::GET || head;
    if pathname == "/status" {
        if !get {
            return not_allowed(head, "GET, HEAD");
        }
        return send_text(head, 200, &front.monitor.status_json(), JSON, &[]);
    }
    if pathname == "/status/selftest" {
        if method != Method::POST {
            return not_allowed(head, "POST");
        }
        if node_header(headers, "x-termpocket-monitor").as_deref() != Some("1") {
            let text = "Forbidden: X-TermPocket-Monitor: 1 header required";
            return send_text(head, 403, text, TEXT, &[]);
        }
        let result = front.monitor.selftest().await;
        let body = monitor::selftest_body(&result);
        return send_text(head, 200, &body, JSON, &[]);
    }
    if !get {
        return not_allowed(head, "GET, HEAD");
    }
    let Some((body, content_type)) = monitor::asset(pathname) else {
        return not_found(head);
    };
    let mut h = base_headers();
    h.push(("Content-Type", content_type.to_string()));
    h.push(("Content-Length", body.len().to_string()));
    h.push(("Cache-Control", "no-store".to_string()));
    h.push(("Content-Security-Policy", MONITOR_CSP.to_string()));
    h.push(("Cross-Origin-Resource-Policy", "same-origin".to_string()));
    let body = if head {
        Bytes::new()
    } else {
        Bytes::from_static(body)
    };
    response(200, &h, full(body))
}

// ---- upgrades -------------------------------------------------------------------------------

/// server.js `rejectUpgrade`: the status line, `Connection: close`, `Content-Length: 0`.
fn reject_upgrade(status: u16) -> Response<Body> {
    let headers = [
        ("Connection", "close".to_string()),
        ("Content-Length", "0".to_string()),
    ];
    response(status, &headers, full(Bytes::new()))
}

/// The checks before an upgrade is routed (also for relayed streams): closing → 503, Host →
/// 421, Origin → 403.
pub(crate) fn upgrade_allowed(
    front: &Front,
    peer: &PeerInfo,
    headers: &HeaderMap,
    pathname: &str,
) -> Result<(), u16> {
    if front.clients.is_closing() {
        return Err(503);
    }
    let host = node_header(headers, "host");
    if front.policy.check_host(host.as_deref()).is_none() {
        let (h, ip) = (quoted(host.as_deref()), &peer.remote_ip);
        front.log.warn(&format!("ws: refused Host {h} from {ip}"));
        return Err(421);
    }
    let origin = node_header(headers, "origin");
    let fwd_host = node_header(headers, "x-forwarded-host");
    let req = OriginReq {
        origin: origin.as_deref(),
        host: host.as_deref(),
        fwd_host: fwd_host.as_deref(),
        loopback: peer.loopback,
        pathname,
    };
    if !front.policy.check_origin(&req) {
        let (o, ip) = (quoted(origin.as_deref()), &peer.remote_ip);
        let line = format!("ws: refused cross-origin upgrade from {o} ({ip})");
        front.log.warn(&line);
        return Err(403);
    }
    Ok(())
}

/// The socket kind of an upgrade path (`/__echo` only with the test knob).
fn upgrade_kind(front: &Front, pathname: &str) -> Option<Option<Kind>> {
    match pathname {
        "/ws" => Some(Some(Kind::Phone)),
        "/vscode" => Some(Some(Kind::Vscode)),
        "/__echo" if knob_echo(front) => Some(None),
        _ => None,
    }
}

fn upgrade(
    front: &Arc<Front>,
    peer: PeerInfo,
    mut req: Request<Incoming>,
    path: &str,
) -> Response<Body> {
    if let Err(status) = upgrade_allowed(front, &peer, req.headers(), path) {
        return reject_upgrade(status);
    }
    let Some(kind) = upgrade_kind(front, path) else {
        return reject_upgrade(404);
    };
    let deflate = kind != Some(Kind::Vscode);
    let accept = match wscodec::check_upgrade(req.method(), req.headers(), deflate) {
        Ok(a) => a,
        Err(r) => return handshake_refused(r.status, r.message, r.version),
    };
    let res = match wscodec::accept_response(&accept).body(full(Bytes::new())) {
        Ok(res) => res,
        Err(_) => return reject_upgrade(500),
    };
    let on_upgrade = hyper::upgrade::on(&mut req);
    let opts = Opts {
        deflate: accept.deflate,
        ping: kind.is_some(),
        max: MAX_PAYLOAD,
    };
    let front = Arc::clone(front);
    tokio::spawn(async move {
        let upgraded = match on_upgrade.await {
            Ok(u) => u,
            Err(e) => {
                let line = format!("ws: upgrade from {} failed: {e}", peer.remote_ip);
                front.log.debug(&line);
                return;
            }
        };
        let transport = wscodec::serve(TokioIo::new(upgraded), opts);
        let Some(kind) = kind else {
            echo(transport);
            return;
        };
        let label = format!("{}:{}", kind.name(), peer.remote_ip);
        let conn = ConnHandle::start(transport, &label, front.log.clone());
        gate::on_socket(&front, conn, peer, kind);
    });
    res
}

/// ws `abortHandshake`: the status, `Connection: close`, an HTML type and the message.
fn handshake_refused(status: u16, message: &str, version: bool) -> Response<Body> {
    let mut headers = vec![
        ("Connection", "close".to_string()),
        ("Content-Type", "text/html".to_string()),
        ("Content-Length", message.len().to_string()),
    ];
    if version {
        headers.push(("Sec-WebSocket-Version", "13, 8".to_string()));
    }
    let body = full(Bytes::copy_from_slice(message.as_bytes()));
    response(status, &headers, body)
}

/// `/__echo` (Autobahn, test knobs only): every message back as it came.
fn echo(t: wscodec::WsTransport) {
    let wscodec::WsTransport { out, mut inbound } = t;
    tokio::spawn(async move {
        while let Some(msg) = inbound.recv().await {
            match msg {
                wscodec::Inbound::Text(s) => {
                    out.text(Bytes::from(s));
                }
                wscodec::Inbound::Binary(b) => {
                    out.binary(Bytes::from(b));
                }
                wscodec::Inbound::Closed(..) => return,
            }
        }
    });
}

/// A method future wrapped so a `devices.rename` also renames the open sockets of the device.
pub(crate) fn renaming(front: &Front, m: &str, fut: ReplyFuture) -> ReplyFuture {
    if m != "devices.rename" {
        return fut;
    }
    let clients = Arc::clone(&front.clients);
    Box::pin(async move {
        let reply = fut.await;
        if let Ok(row) = &reply {
            let id = row.get("id").and_then(Value::as_str);
            let name = row.get("name").and_then(Value::as_str);
            if let (Some(id), Some(name)) = (id, name) {
                clients.set_device_name(id, name);
            }
        }
        reply
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_and_texts() {
        let path = |t: &str| parse_target(t).map(|u| u.path().to_string());
        assert_eq!(path("/a/../b").as_deref(), Some("/b"));
        assert_eq!(path("/a/%2e%2e/b").as_deref(), Some("/b"));
        assert_eq!(path("/x?y#z").as_deref(), Some("/x"));
        assert_eq!(path("http://h/p").as_deref(), Some("/p"));
        assert_eq!(quoted(Some("a\"b")), r#""a\"b""#);
        assert_eq!(quoted(None), r#""""#);
        let e = bind_error(&io::Error::from(io::ErrorKind::AddrInUse));
        assert_eq!(e.code, "EADDRINUSE");
        let r = not_allowed(true, "POST");
        assert_eq!(r.status(), 405);
        assert_eq!(r.headers()["allow"], "POST");
        assert_eq!(r.headers()["content-length"], "18");
        assert_eq!(r.headers()["x-frame-options"], "DENY");
        let mut t = MethodTable::new();
        assert_eq!(base_features(&t), ["pty", "vscode", "devices"]);
        let h = crate::methods::handler(|_p, _c| async {
            let r: crate::door::Reply = Ok(json!(1));
            r
        });
        t.add("screen.start", h);
        assert_eq!(base_features(&t), ["pty", "vscode", "screen", "devices"]);
    }
}
