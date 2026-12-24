//! Authentication of an upgraded socket (m67 §6.6-6.7; server.js `onSocket`, `onFirst`,
//! `authenticate`, `onExchange`, `acceptPhone`, `acceptVscode`): the rate limit, the 10 s
//! deadline, the first request (`auth` / `pair.exchange` on `/ws`, `hello` after an optional
//! `hello.challenge` on `/vscode`), then the accepted client's dispatch.

use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use futures_util::FutureExt;
use serde_json::{json, Value};

use crate::bus;
use crate::clients::{Client, NewClient};
use crate::conn::{ConnHandle, First, Frame};
use crate::devices::{clean_device, device_token_ok, CLOSE_UNAUTHORIZED, LEGACY_OFF};
use crate::door::{unknown, DoorError, Reply, ReplyFuture};
use crate::http::Front;
use crate::log::Log;
use crate::pairing::{normalize_code, PairFailure, WaitSink};
use crate::peer::PeerInfo;
use crate::util::{b64url, ct_eq, hmac_b64url, js_slice, now_ms, random_bytes, round_secs, sha256};

/// server.js `CLOSE_DENIED`.
const CLOSE_DENIED: u16 = 4403;
/// server.js `CLOSE_RATE_LIMITED`.
const CLOSE_RATE_LIMITED: u16 = 4429;
/// A `pair.exchange` socket waits this long for the PC's answer.
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(130);
/// `device.connected` at most once per device per this long.
const CONNECTED_EVENT_MS: u64 = 10 * 60_000;
/// The throttle map is pruned above this many entries.
const CONNECTED_MAP_MAX: usize = 256;
/// `auth` result `protocol` (PROTOCOL.md §10).
const PROTOCOL_VERSION: u32 = 2;
/// Why a `/vscode` socket of another device is refused while legacy pairing is off.
const VSCODE_LEGACY_OFF: &str = "legacy pairing is off: /vscode is for this PC only";

/// Which server a socket was upgraded on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// `/ws`: phones, laptops, the desktop app (and relayed streams).
    Phone,
    /// `/vscode`: extension windows.
    Vscode,
}

impl Kind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Kind::Phone => "phone",
            Kind::Vscode => "vscode",
        }
    }
}

/// `/status.security` counters.
#[derive(Debug, Default)]
pub(crate) struct Security {
    auth_failures: u64,
    last: Option<(String, u64)>,
}

/// `{authFailures, rateLimitedIps, lastAuthFailure: {ip, at} | null}`.
pub(crate) fn security_json(front: &Front) -> Value {
    let s = crate::util::lock(&front.security);
    let last = match &s.last {
        Some((ip, at)) => json!({"ip": ip, "at": at}),
        None => Value::Null,
    };
    let blocked = front.limiter.blocked_count();
    json!({"authFailures": s.auth_failures, "rateLimitedIps": blocked, "lastAuthFailure": last})
}

/// Who a token belongs to (server.js `authenticate`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Outcome {
    device_id: String,
    scope: String,
    name: Option<String>,
    kind: Option<String>,
}

/// server.js `tokenMatches`: compared as SHA-256 digests in constant time.
fn token_matches(expected: &str, given: Option<&Value>) -> bool {
    let Some(given) = given.and_then(Value::as_str) else {
        return false;
    };
    !expected.is_empty() && ct_eq(&sha256(expected.as_bytes()), &sha256(given.as_bytes()))
}

/// server.js `proofMatches`.
fn proof_matches(expected: &str, given: Option<&Value>) -> bool {
    given
        .and_then(Value::as_str)
        .is_some_and(|g| ct_eq(expected.as_bytes(), g.as_bytes()))
}

/// server.js `NONCE_RE`: `^[A-Za-z0-9_-]{22,128}$`.
fn nonce_ok(n: &str) -> bool {
    let ok = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    (22..=128).contains(&n.len()) && n.chars().all(ok)
}

fn plain(message: &str) -> DoorError {
    DoorError {
        code: None,
        message: message.to_string(),
        data: None,
    }
}

fn coded(message: &str, code: &'static str) -> DoorError {
    DoorError {
        code: Some(code),
        message: message.to_string(),
        data: None,
    }
}

/// `msg.p && typeof msg.p === 'object' ? msg.p : {}`.
fn params(p: Option<Value>) -> Value {
    match p {
        Some(v) if v.is_object() || v.is_array() => v,
        _ => json!({}),
    }
}

/// The one token check of `/ws` (m3 D7).
fn authenticate(
    front: &Front,
    token: Option<&Value>,
    local: bool,
    selftest: bool,
) -> Option<Outcome> {
    let text = token.and_then(Value::as_str)?;
    if device_token_ok(text) {
        let d = front.devices.verify(text)?;
        return Some(Outcome {
            device_id: d.device_id,
            scope: d.scope,
            name: Some(d.name),
            kind: Some(d.kind),
        });
    }
    if !token_matches(&front.cfg.token, token) {
        return None;
    }
    let id = if local {
        "local"
    } else if front.devices.legacy_enabled() || selftest {
        "legacy"
    } else {
        return None;
    };
    Some(Outcome {
        device_id: id.to_string(),
        scope: "full".to_string(),
        name: None,
        kind: None,
    })
}

/// One upgraded socket before (and while) it authenticates.
struct Ctx {
    front: Arc<Front>,
    conn: ConnHandle,
    peer: PeerInfo,
    kind: Kind,
    key: String,
    local: bool,
}

impl Ctx {
    fn remote(&self) -> &str {
        &self.peer.remote_ip
    }

    fn refuse_if_blocked(&self) -> bool {
        if !self.front.limiter.is_blocked(&self.key) {
            return false;
        }
        let (kind, remote) = (self.kind.name(), self.remote());
        let line = format!("auth: {kind} connection from {remote} refused (rate limited)");
        self.front.log.warn(&line);
        self.conn.ignore_input();
        let reason = "too many failed auth attempts";
        self.conn.close(CLOSE_RATE_LIMITED, reason);
        true
    }

    fn record_failure(&self) {
        self.front.limiter.record_failure(&self.key);
        let mut s = crate::util::lock(&self.front.security);
        s.auth_failures += 1;
        s.last = Some((self.remote().to_string(), now_ms()));
    }

    /// Refuses the first request: an error response (requests only), then 4401 `reason`.
    fn refuse(&self, id: Option<&Value>, e: &str, reason: &str) {
        self.conn.ignore_input();
        if let Some(id) = id {
            self.conn.respond(id, &Err(plain(e)));
        }
        self.conn.close(CLOSE_UNAUTHORIZED, reason);
    }
}

/// Runs the gate on a socket just upgraded on `kind`'s path.
pub(crate) fn on_socket(front: &Arc<Front>, conn: ConnHandle, peer: PeerInfo, kind: Kind) {
    front.clients.track(&conn);
    let key = peer.rate_key(kind == Kind::Vscode);
    let local = peer.trusted_local;
    let ctx = Arc::new(Ctx {
        front: Arc::clone(front),
        conn,
        peer,
        kind,
        key,
        local,
    });
    if ctx.refuse_if_blocked() {
        return;
    }
    if kind == Kind::Vscode && !local && !front.devices.legacy_enabled() {
        let remote = ctx.remote();
        let line = format!("auth: vscode connection from {remote} refused ({VSCODE_LEGACY_OFF})");
        front.log.warn(&line);
        ctx.conn.ignore_input();
        ctx.conn.close(CLOSE_UNAUTHORIZED, LEGACY_OFF);
        return;
    }
    let settled = Arc::new(AtomicBool::new(false));
    spawn_deadline(&ctx, &settled);
    let mut challenge: Option<(String, String)> = None;
    let hook_ctx = Arc::clone(&ctx);
    let hook = move |_conn: &ConnHandle, frame: Option<Frame>| {
        on_first(&hook_ctx, &settled, &mut challenge, frame)
    };
    ctx.conn.set_first(Box::new(hook));
}

/// One deadline for the whole handshake (a `/vscode` challenge round trip included).
fn spawn_deadline(ctx: &Arc<Ctx>, settled: &Arc<AtomicBool>) {
    let ctx = Arc::clone(ctx);
    let settled = Arc::clone(settled);
    let closed = ctx.conn.closed();
    let timeout = ctx.front.auth_timeout;
    tokio::spawn(async move {
        tokio::select! {
            _ = tokio::time::sleep(timeout) => {}
            _ = closed => return,
        }
        if settled.swap(true, Ordering::SeqCst) {
            return;
        }
        ctx.conn.ignore_input();
        let (kind, remote) = (ctx.kind.name(), ctx.remote());
        let line = format!("auth: {kind} {remote} did not authenticate in time");
        ctx.front.log.info(&line);
        ctx.conn.close(CLOSE_UNAUTHORIZED, "auth timeout");
    });
}

fn on_first(
    ctx: &Arc<Ctx>,
    settled: &AtomicBool,
    challenge: &mut Option<(String, String)>,
    frame: Option<Frame>,
) -> First {
    if settled.load(Ordering::SeqCst) {
        return First::Done;
    }
    let req = match frame {
        Some(Frame::Req { id, m, p }) => Some((id, m, p)),
        _ => None,
    };
    if ctx.kind == Kind::Vscode && challenge.is_none() {
        if let Some((id, _, p)) = req.as_ref().filter(|r| r.1 == "hello.challenge") {
            return on_challenge(ctx, settled, challenge, id, p.as_ref());
        }
    }
    if settled.swap(true, Ordering::SeqCst) {
        return First::Done;
    }
    let want = match ctx.kind {
        Kind::Phone => "auth or pair.exchange",
        Kind::Vscode => "hello",
    };
    let first_ok = |m: &str| match ctx.kind {
        Kind::Phone => m == "auth" || m == "pair.exchange",
        Kind::Vscode => m == "hello",
    };
    let (id, m, p) = match req {
        Some((id, m, p)) if first_ok(&m) => (id, m, p),
        other => {
            let id = other.map(|r| r.0);
            let (kind, remote) = (ctx.kind.name(), ctx.remote());
            let line = format!("auth: {kind} {remote} sent no {want} request");
            ctx.front.log.info(&line);
            let e = format!("first message must be {want}");
            ctx.refuse(id.as_ref(), &e, "unauthorized");
            return First::Done;
        }
    };
    if ctx.refuse_if_blocked() {
        return First::Done;
    }
    let p = params(p);
    match (ctx.kind, m.as_str()) {
        (Kind::Phone, "pair.exchange") => on_exchange(ctx, id, p),
        (Kind::Vscode, _) => on_hello(ctx, challenge.as_ref(), &id, p),
        _ => on_auth(ctx, &id, p),
    }
    First::Done
}

/// `/vscode` step 1 (PROTOCOL §5.1): the door proves it knows the token first.
fn on_challenge(
    ctx: &Arc<Ctx>,
    settled: &AtomicBool,
    challenge: &mut Option<(String, String)>,
    id: &Value,
    p: Option<&Value>,
) -> First {
    if ctx.refuse_if_blocked() {
        settled.store(true, Ordering::SeqCst);
        return First::Done;
    }
    let nonce = p.and_then(|p| p.get("nonce")).and_then(Value::as_str);
    let Some(client_nonce) = nonce.filter(|n| nonce_ok(n)) else {
        settled.store(true, Ordering::SeqCst);
        ctx.refuse(Some(id), "hello.challenge: nonce required", "unauthorized");
        return First::Done;
    };
    let server_nonce = match random_bytes(32) {
        Ok(b) => b64url(&b),
        Err(e) => {
            let line = format!("auth: no random bytes for a challenge: {e}");
            ctx.front.log.error(&line);
            settled.store(true, Ordering::SeqCst);
            ctx.refuse(Some(id), "hello.challenge failed", "unauthorized");
            return First::Done;
        }
    };
    let token = &ctx.front.cfg.token;
    let proof = hmac_b64url(token, "termpocket-agent", client_nonce, &server_nonce);
    let r = json!({"nonce": server_nonce, "proof": proof});
    ctx.conn.respond(id, &Ok(r));
    *challenge = Some((client_nonce.to_string(), server_nonce));
    First::Keep
}

/// `/vscode` `hello`: the proof of a challenge, or the master token (older extensions).
fn on_hello(ctx: &Arc<Ctx>, challenge: Option<&(String, String)>, id: &Value, p: Value) {
    let token = &ctx.front.cfg.token;
    let ok = match challenge {
        Some((cn, sn)) => {
            let expected = hmac_b64url(token, "termpocket-ext", sn, cn);
            proof_matches(&expected, p.get("proof"))
        }
        None => token_matches(token, p.get("token")),
    };
    if !ok {
        ctx.record_failure();
        let line = format!("auth: bad token from vscode {}", ctx.remote());
        ctx.front.log.warn(&line);
        ctx.refuse(Some(id), "bad token", "bad token");
        return;
    }
    let front = &ctx.front;
    match front.vscode.hello(ctx.conn.clone(), p, ctx.remote()) {
        Ok(r) => {
            let r = if r.is_null() {
                json!({"version": front.cfg.version})
            } else {
                r
            };
            ctx.conn.respond(id, &Ok(r));
            front.clients.add_vscode(&ctx.conn, ctx.local);
        }
        Err(e) => {
            ctx.conn.ignore_input();
            ctx.conn.respond(id, &Err(plain(&e)));
            ctx.conn.close(CLOSE_UNAUTHORIZED, "bad hello");
        }
    }
}

/// `/ws` `auth {token, client?, device?, probe?}`.
fn on_auth(ctx: &Arc<Ctx>, id: &Value, p: Value) {
    let front = &ctx.front;
    let marker = p.get("client").and_then(Value::as_str);
    let selftest = marker.is_some_and(|m| front.monitor.marker_valid(m));
    let Some(outcome) = authenticate(front, p.get("token"), ctx.local, selftest) else {
        ctx.record_failure();
        // The master token from another device while legacy pairing is off: the same failure,
        // but the close reason lets the app say why.
        let token = p.get("token").and_then(Value::as_str);
        let legacy_off = !ctx.local
            && !front.devices.legacy_enabled()
            && token.is_some_and(|t| !device_token_ok(t))
            && token_matches(&front.cfg.token, p.get("token"));
        let remote = ctx.remote();
        let line = if legacy_off {
            format!("auth: master token refused from {remote} (legacy pairing is off)")
        } else {
            format!("auth: bad token from phone {remote}")
        };
        front.log.warn(&line);
        let reason = if legacy_off { LEGACY_OFF } else { "bad token" };
        ctx.refuse(Some(id), "bad token", reason);
        return;
    };
    accept_phone(ctx, id, &p, outcome, selftest);
}

/// `/^E_[A-Z_]+$/`.
fn pair_code_ok(code: &str) -> bool {
    let Some(rest) = code.strip_prefix("E_") else {
        return false;
    };
    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_uppercase() || c == '_')
}

/// The pre-auth `pair.exchange` (§10.13): the device token (close 1000) or an error.
fn on_exchange(ctx: &Arc<Ctx>, id: Value, p: Value) {
    let conn = ctx.conn.clone();
    conn.ignore_input();
    if normalize_code(p.get("code")).is_none() {
        // A typo is not a guess: no failure counted.
        let e = coded("missing or invalid parameter: code", "E_BADPARAM");
        conn.respond(&id, &Err(e));
        conn.close(CLOSE_UNAUTHORIZED, "bad pairing request");
        return;
    }
    let mut peer = ctx.peer.clone();
    if ctx.local {
        peer.via = "local";
    }
    let finished = Arc::new(AtomicBool::new(false));
    {
        let (ctx, finished) = (Arc::clone(ctx), Arc::clone(&finished));
        let closed = conn.closed();
        tokio::spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep(EXCHANGE_TIMEOUT) => {}
                _ = closed => return,
            }
            if finished.load(Ordering::SeqCst) {
                return;
            }
            let line = format!("pair: {} waited too long; closing", ctx.remote());
            ctx.front.log.info(&line);
            ctx.conn.close(CLOSE_UNAUTHORIZED, "pairing timeout");
        });
    }
    let (w, o) = (conn.clone(), conn.clone());
    let sink = WaitSink {
        on_waiting: Box::new(move |x: Value| {
            w.notify("pair.waiting", x);
        }),
        is_open: Arc::new(move || o.is_open()),
        closed: conn.closed(),
    };
    let ctx = Arc::clone(ctx);
    tokio::spawn(async move {
        let result = ctx.front.pairing.exchange(p, &peer, sink).await;
        finished.store(true, Ordering::SeqCst);
        exchanged(&ctx, &id, peer.via, result);
    });
}

fn exchanged(ctx: &Ctx, id: &Value, via: &str, result: Result<Value, PairFailure>) {
    let conn = &ctx.conn;
    let f = match result {
        Ok(r) => {
            conn.respond(id, &Ok(r));
            conn.close(1000, "paired");
            return;
        }
        Err(f) => f,
    };
    let code = if pair_code_ok(f.code) {
        f.code
    } else {
        "E_PAIR"
    };
    let remote = ctx.remote();
    if f.failure {
        ctx.record_failure();
        let line = format!("pair: wrong pairing code from {remote} (via {via})");
        ctx.front.log.warn(&line);
    } else {
        let line = format!("pair: request from {remote} (via {via}) ended: {code}");
        ctx.front.log.info(&line);
    }
    let message = if f.message.is_empty() {
        "pairing failed"
    } else {
        f.message.as_str()
    };
    conn.respond(id, &Err(coded(message, code)));
    let (close, reason) = match code {
        "E_DENIED" => (CLOSE_DENIED, "denied"),
        "E_PAIR" => (CLOSE_UNAUTHORIZED, "bad pairing code"),
        "E_BUSY" => (CLOSE_UNAUTHORIZED, "busy"),
        _ => (CLOSE_UNAUTHORIZED, "bad pairing request"),
    };
    conn.close(close, reason);
}

/// An object with its keys in this order (serde_json sorts them).
fn ordered(fields: &[(&str, Value)]) -> String {
    let mut out = String::from("{");
    for (i, (k, v)) in fields.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&Value::from(*k).to_string());
        out.push(':');
        out.push_str(&v.to_string());
    }
    out.push('}');
    out
}

/// The features of the `auth` result: the door's, then tp-services'.
pub(crate) fn features(front: &Front) -> Vec<String> {
    let mut all = front.base_features.clone();
    all.extend(front.bus.features());
    all
}

/// The `auth` result (server.js `helloInfo` + client), keys in Node's order.
fn auth_result(front: &Front, client: &Client) -> String {
    let cfg = &front.cfg;
    let machine = if cfg.machine_id.is_empty() {
        Value::Null
    } else {
        Value::from(cfg.machine_id.as_str())
    };
    let fields = [
        ("version", Value::from(cfg.version.as_str())),
        ("protocol", Value::from(PROTOCOL_VERSION)),
        ("machineId", machine),
        ("hostname", Value::from(cfg.hostname.as_str())),
        ("platform", Value::from(cfg.platform)),
        ("user", Value::from(cfg.user.as_str())),
        ("features", Value::from(features(front))),
        ("clientId", Value::from(client.id.as_str())),
        ("deviceId", Value::from(client.device_id())),
        ("scope", Value::from(client.scope())),
        ("routes", Value::from(cfg.routes.list())),
    ];
    ordered(&fields)
}

fn accept_phone(ctx: &Arc<Ctx>, id: &Value, p: &Value, outcome: Outcome, selftest: bool) {
    let front = &ctx.front;
    let client_name = match p.get("client") {
        _ if selftest => "selftest".to_string(),
        Some(Value::String(s)) => js_slice(s, 40).to_string(),
        _ => "unknown".to_string(),
    };
    let device = if outcome.device_id.starts_with("d_") {
        outcome.name.unwrap_or_default()
    } else {
        clean_device(p.get("device"))
    };
    let base = NewClient {
        remote: ctx.remote().to_string(),
        via: ctx.peer.via,
        client_name,
        device,
        device_id: outcome.device_id,
        scope: outcome.scope,
        device_kind: outcome.kind,
        probe: p.get("probe") == Some(&Value::Bool(true)),
        local: ctx.local,
        selftest,
        connected_at: now_ms(),
    };
    let client = front.clients.add(&ctx.conn, base);
    let remote_device = client.device_id() != "local" && !selftest;
    {
        let (front, client) = (Arc::clone(front), Arc::clone(&client));
        let on_request = move |conn: &ConnHandle, id: Value, m: String, p: Value| {
            dispatch(&front, &client, conn, id, &m, p);
        };
        ctx.conn.on_request(Arc::new(on_request));
    }
    {
        let (front, client) = (Arc::clone(front), Arc::clone(&client));
        let on_close = move |_code: u16, _reason: &str| {
            on_phone_close(&front, &client, remote_device);
        };
        ctx.conn.on_close(Box::new(on_close));
    }
    ctx.conn.respond_raw(id, &auth_result(front, &client));
    let via = if client.local() {
        "local"
    } else {
        client.via()
    };
    let name = serde_json::to_string(client.client_name()).unwrap_or_default();
    let inner = 1..name.len().saturating_sub(1);
    let name = name.get(inner).unwrap_or_default();
    let probe = if client.probe() { " (probe)" } else { "" };
    front.log.info(&format!(
        "phone connected: ip={} via={via} device={} client={name}{probe}",
        client.remote(),
        client.device_id()
    ));
    if remote_device {
        front.devices.seen(client.device_id(), via);
        if !client.probe() {
            announce_connected(front, &client, via);
            front.clients.notify_local("devices.changed", json!({}));
        }
    }
}

fn on_phone_close(front: &Arc<Front>, client: &Arc<Client>, remote_device: bool) {
    front.clients.remove(&client.id);
    let secs = round_secs(now_ms().saturating_sub(client.connected_at()));
    let tail = if client.selftest() {
        " (self-test)"
    } else {
        ""
    };
    let remote = client.remote();
    let line = format!("phone disconnected: ip={remote} after {secs}s{tail}");
    front.log.info(&line);
    if remote_device && !client.probe() {
        front.clients.notify_local("devices.changed", json!({}));
    }
    front.bus.client_closed(&client.id);
    front.methods.client_closed(&client.id);
}

/// `device.connected` to this PC's windows and the managed line, at most once per device (or
/// per `legacy:<ip>`) per 10 min.
fn announce_connected(front: &Arc<Front>, client: &Client, via: &str) {
    let legacy = client.device_id() == "legacy";
    let key = if legacy {
        format!("legacy:{}", client.remote())
    } else {
        client.device_id().to_string()
    };
    let t = front.cfg.clock.now();
    {
        let mut seen = crate::util::lock(&front.announced);
        let recent = |last: &u64| t.saturating_sub(*last) < CONNECTED_EVENT_MS;
        if seen.get(&key).is_some_and(recent) {
            return;
        }
        seen.insert(key, t);
        if seen.len() > CONNECTED_MAP_MAX {
            seen.retain(|_, at| t.saturating_sub(*at) < CONNECTED_EVENT_MS);
        }
    }
    let device = client.device();
    let name = if !device.is_empty() {
        device.as_str()
    } else if legacy {
        "A device paired with the old link"
    } else {
        "A paired device"
    };
    let id = client.device_id();
    let kind = client.kind();
    let line = format!("device connected: {name} ({id}) via {via}");
    front.log.info(&line);
    let event = json!({"deviceId": id, "name": name, "kind": kind, "via": via});
    front.clients.notify_local("device.connected", event);
    let line = crate::lines::device_connected_line(id, name, kind, via, t);
    (front.cfg.on_line)(&line.to_string());
}

/// An authenticated `/ws` request: door methods first (first registration wins), then the
/// tp-services namespaces through the bus, else `unknown method`.
fn dispatch(
    front: &Arc<Front>,
    client: &Arc<Client>,
    conn: &ConnHandle,
    id: Value,
    m: &str,
    p: Value,
) {
    if client.revoked() {
        conn.respond(&id, &Err(plain("bad token")));
        return;
    }
    if m == "auth" {
        let again = authenticate(front, p.get("token"), client.local(), client.selftest());
        match again {
            Some(o) if o.device_id == client.device_id() => {
                conn.respond_raw(&id, &auth_result(front, client));
            }
            _ => conn.respond(&id, &Err(plain("bad token"))),
        }
        return;
    }
    let p = params(Some(p));
    let caller = client.caller();
    if let Some(h) = front.methods.get(m) {
        let fut = crate::http::renaming(front, m, h(p, caller));
        run(&front.log, conn, id, m, fut);
        return;
    }
    if bus::forwards(m) {
        front.bus.call_forward(m, p, &caller, id, conn.out());
        return;
    }
    conn.respond(&id, &Err(unknown(m)));
}

/// Runs a method: polled once at once (so it starts in request order, as Node's synchronous
/// start does), then on its own task if it has to wait. A panic answers `internal error`.
pub(crate) fn run(log: &Log, conn: &ConnHandle, id: Value, m: &str, mut fut: ReplyFuture) {
    let mut cx = Context::from_waker(Waker::noop());
    let first = std::panic::catch_unwind(AssertUnwindSafe(|| fut.as_mut().poll(&mut cx)));
    let reply = match first {
        Ok(Poll::Ready(reply)) => reply,
        Ok(Poll::Pending) => {
            let (log, conn, m) = (log.clone(), conn.clone(), m.to_string());
            tokio::spawn(async move {
                let reply = match AssertUnwindSafe(fut).catch_unwind().await {
                    Ok(reply) => reply,
                    Err(payload) => crashed(&log, &m, &*payload),
                };
                conn.respond(&id, &reply);
            });
            return;
        }
        Err(payload) => crashed(log, m, &*payload),
    };
    conn.respond(&id, &reply);
}

fn crashed(log: &Log, m: &str, payload: &(dyn std::any::Any + Send)) -> Reply {
    let why = crate::util::panic_message(payload);
    log.error(&format!("{m} failed: {why}"));
    Err(plain("internal error"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_nonces_and_codes() {
        assert!(token_matches(
            "secret-token-1234",
            Some(&json!("secret-token-1234"))
        ));
        assert!(!token_matches(
            "secret-token-1234",
            Some(&json!("secret-token-123"))
        ));
        assert!(!token_matches("", Some(&json!(""))));
        assert!(!token_matches("x", Some(&json!(1))));
        assert!(proof_matches("abc", Some(&json!("abc"))) && !proof_matches("abc", None));
        assert!(nonce_ok(&"a".repeat(22)) && nonce_ok("abcdefghij-_ABCDEFGHIJ0"));
        assert!(!nonce_ok(&"a".repeat(21)) && !nonce_ok(&"a".repeat(129)));
        assert!(!nonce_ok("abcdefghijklmnopqrstu+"));
        assert!(pair_code_ok("E_DENIED") && pair_code_ok("E_BAD_PARAM"));
        assert!(!pair_code_ok("E_") && !pair_code_ok("EPAIR") && !pair_code_ok("E_x"));
        assert_eq!(params(Some(json!([1]))), json!([1]));
        assert_eq!(params(Some(json!(null))), json!({}));
        assert_eq!(params(None), json!({}));
        let text = ordered(&[("b", json!(1)), ("a", json!("x"))]);
        assert_eq!(text, r#"{"b":1,"a":"x"}"#);
        assert_eq!(Kind::Vscode.name(), "vscode");
    }

    /// agent/test/vectors/vscode-handshake.json (m67 §11.2; shared with core.test.mjs).
    #[test]
    fn the_shared_handshake_vectors() {
        let text = include_str!("../../../agent/test/vectors/vscode-handshake.json");
        let doc: Value = serde_json::from_str(text).unwrap();
        let cases = &doc["cases"];
        for c in cases["proofs"].as_array().unwrap() {
            let token = c["token"].as_str().unwrap();
            let cn = c["clientNonce"].as_str().unwrap();
            let sn = c["serverNonce"].as_str().unwrap();
            let agent = hmac_b64url(token, "termpocket-agent", cn, sn);
            assert_eq!(agent, c["agentProof"], "{c}");
            let ext = hmac_b64url(token, "termpocket-ext", sn, cn);
            assert_eq!(ext, c["extensionProof"], "{c}");
        }
        for c in cases["nonces"].as_array().unwrap() {
            let ok = c["nonce"].as_str().is_some_and(nonce_ok);
            assert_eq!(ok, c["valid"], "{c}");
        }
        for c in cases["tokens"].as_array().unwrap() {
            let expected = c["expected"].as_str().unwrap();
            let ok = token_matches(expected, Some(&c["given"]));
            assert_eq!(ok, c["match"], "{c}");
        }
    }
}
