//! The relay control socket (m67 §4.2): a port of relayClient.js `startRelayClient`. One
//! supervised task per client connects `<url>/agent`, answers the relay's messages, pings every
//! 25 s, reconnects with backoff and reports its state; each `open` becomes a data socket
//! (`<url>/agent/data?id=…`) handed to `RelaySink::on_open` (M7: a `/ws` socket of the front
//! door, relaybridge.rs).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::{self, Message};
use url::Url;

use crate::jsonfile;
use crate::log::Log;
use crate::relaycfg::{self, RelayCfg};
use crate::tls::{self, WsClient, WsConnErr};
use crate::util::{encode_uri_component, js_len, js_slice, lock, now_ms, round_secs};

/// After close 4000 (relayClient.js:75-77): another PC with the same id, or a relay 1.0 shared by
/// two PCs.
pub(crate) const REPLACED_ERROR: &str = "another PC with the same machine id took this PC's place on the relay (or the relay is older than 1.1 and another PC uses it)";
const MAX_TAGS: usize = 3;
const MAX_SYNC_TAGS: usize = 64;
/// `Number.MAX_SAFE_INTEGER`.
const MAX_SAFE: f64 = 9_007_199_254_740_991.0;
const MAX_BACKOFF_MS: u64 = 30_000;
/// A session's id as the relay sends it: 1–64 characters.
const MAX_SESSION_ID: usize = 64;
/// A version in a relay `update` push: 5–64 characters (`0.0.0` is the shortest).
const MIN_VERSION: usize = 5;
const MAX_VERSION: usize = 64;

/// The client's timings (relayClient.js:64-77); tests and `--test-relay-retry-ms` shorten them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Timings {
    pub ping_ms: u64,
    pub silence_ms: u64,
    pub stale_ms: u64,
    pub backoff_ms: u64,
    pub replaced_retry_ms: u64,
    pub handshake_ms: u64,
}

impl Default for Timings {
    fn default() -> Timings {
        Timings {
            ping_ms: 25_000,
            silence_ms: 70_000,
            stale_ms: 45_000,
            backoff_ms: 1000,
            replaced_retry_ms: 30_000,
            handshake_ms: 15_000,
        }
    }
}

impl Timings {
    /// `--test-relay-retry-ms N`: the backoff base and the wait after a replaced close.
    #[cfg_attr(not(any(test, feature = "test-knobs")), allow(dead_code))]
    pub(crate) fn with_retry_ms(mut self, ms: u64) -> Timings {
        self.backoff_ms = ms.max(1);
        self.replaced_retry_ms = ms.max(1);
        self
    }
}

/// What a client needs besides relay.json: TLS, the `relay`-scoped logger, the timings.
#[derive(Clone)]
pub(crate) struct RelayEnv {
    pub tls: Result<Arc<rustls::ClientConfig>, String>,
    pub log: Log,
    pub timings: Timings,
}

/// `RelaySink::on_state`: `(state, detail, {url, version, multi, isDefault})`.
pub(crate) type StateFn = Arc<dyn Fn(&str, Option<&str>, &Value) + Send + Sync>;

/// Where a client's news goes. Called from the client's task, never with a lock held.
pub(crate) struct RelaySink {
    /// `(state, detail, {url, version, multi, isDefault})`; consecutive duplicates are dropped.
    pub on_state: StateFn,
    /// `{seq, tags, epoch?}`, `{reset: true, epoch}` or `{seq, tags: null, epoch, hello: true}`.
    pub on_sync: Arc<dyn Fn(Value) + Send + Sync>,
    /// A relayed client: its open data socket. The handler owns the session and must call
    /// `open.session.finish()` when both legs are gone.
    pub on_open: Arc<dyn Fn(RelayOpen, WsClient) + Send + Sync>,
    /// The relay mirrors this desktop version: the host checks for updates.
    pub on_update: Arc<dyn Fn(String) + Send + Sync>,
}

/// One relayed client (`{t:"open", id, ip, origin, ua}`).
pub(crate) struct RelayOpen {
    pub id: String,
    /// The `X-Forwarded-For` value: the relay's `ip` (≤ 64 characters) or `relay-unknown`.
    pub ip: String,
    /// The browser's Origin (≤ 200 characters), when the relay sent one.
    pub origin: Option<String>,
    #[allow(dead_code)] // M7 (relaybridge: the peer's user agent)
    pub ua: Option<String>,
    /// The relay's public `host[:port]` (Node's `PUBLIC_HOST`).
    pub public_host: String,
    pub session: SessionCtl,
}

/// A relayed session as the client tracks it: cancel (relay `cancel`, `stop`) and finish.
#[derive(Clone)]
pub(crate) struct SessionCtl {
    inner: Arc<SessionInner>,
}

pub(crate) type DoneFn = Box<dyn FnOnce() + Send>;

struct SessionInner {
    id: String,
    cancel: watch::Sender<bool>,
    done: Mutex<Option<DoneFn>>,
}

impl SessionCtl {
    /// A session that runs `done` once when it finishes.
    pub(crate) fn new(id: &str, done: DoneFn) -> SessionCtl {
        let (cancel, _) = watch::channel(false);
        let inner = SessionInner {
            id: id.to_string(),
            cancel,
            done: Mutex::new(Some(done)),
        };
        SessionCtl {
            inner: Arc::new(inner),
        }
    }

    pub(crate) fn id(&self) -> &str {
        &self.inner.id
    }

    /// Both legs are to be closed with 1000.
    pub(crate) fn cancel(&self) {
        self.inner.cancel.send_replace(true);
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        *self.inner.cancel.borrow()
    }

    /// Resolves once [`cancel`](Self::cancel) was called.
    pub(crate) async fn cancelled(&self) {
        let mut rx = self.inner.cancel.subscribe();
        let _ = rx.wait_for(|c| *c).await;
    }

    /// The session is over: it no longer counts in `status().sessions`. Idempotent.
    pub(crate) fn finish(&self) {
        let done = lock(&self.inner.done).take();
        if let Some(done) = done {
            done();
        }
    }
}

struct Shared {
    /// relay.json's url (`RELAY`).
    url: String,
    key: String,
    /// `https://host[:port]` (never the key).
    origin: String,
    public_host: String,
    control_url: String,
    data_suffix: String,
    machine: Option<String>,
    sink: RelaySink,
    env: RelayEnv,
    st: Mutex<St>,
    stop_tx: watch::Sender<bool>,
}

#[derive(Default)]
struct St {
    /// Some while the control socket is open.
    ctl: Option<mpsc::UnboundedSender<Message>>,
    backoff: u64,
    last_pong: u64,
    disposed: bool,
    ever_connected: bool,
    connected_since: Option<u64>,
    last_error: Option<String>,
    reconnects: u64,
    last_reported: String,
    relay_version: Option<String>,
    multi: Option<bool>,
    is_default: Option<bool>,
    relay_sync: bool,
    pair_tags: Vec<String>,
    sessions: HashMap<String, SessionCtl>,
}

/// A running relay client. Dropping it stops it without waiting.
pub(crate) struct RelayClient {
    shared: Arc<Shared>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for RelayClient {
    fn drop(&mut self) {
        let sessions = dispose(&self.shared);
        for s in sessions {
            s.cancel();
        }
        self.shared.stop_tx.send_replace(true);
    }
}

fn dispose(sh: &Shared) -> Vec<SessionCtl> {
    let mut st = lock(&sh.st);
    st.disposed = true;
    st.sessions.values().cloned().collect()
}

impl RelayClient {
    /// A client with the default TLS config, timings and a stderr logger. Call it inside a tokio
    /// runtime.
    #[allow(dead_code)] // the door uses start_with (its logger and knobs)
    pub(crate) fn start(cfg: RelayCfg, machine_id: Option<String>, sink: RelaySink) -> RelayClient {
        let env = RelayEnv {
            tls: tls::client_config(None),
            log: Log::stderr().scope("relay"),
            timings: Timings::default(),
        };
        RelayClient::start_with(cfg, machine_id, sink, env)
    }

    /// Starts connecting at once (supervised task on the current runtime).
    pub(crate) fn start_with(
        cfg: RelayCfg,
        machine_id: Option<String>,
        sink: RelaySink,
        env: RelayEnv,
    ) -> RelayClient {
        let relay = cfg.url.clone();
        let origin = relaycfg::http_origin(&relay).unwrap_or_else(|| relay.clone());
        let public_host = relaycfg::public_host(&relay).unwrap_or_default();
        let machine = machine_id.filter(|m| relaycfg::valid_machine_id(m));
        let mut query = Vec::new();
        if let Some(m) = &machine {
            query.push(format!("m={}", encode_uri_component(m)));
        }
        if !cfg.may_default {
            query.push("default=0".to_string());
        }
        let control_url = if query.is_empty() {
            format!("{relay}/agent")
        } else {
            format!("{relay}/agent?{}", query.join("&"))
        };
        let data_suffix = machine
            .as_ref()
            .map(|m| format!("&m={}", encode_uri_component(m)))
            .unwrap_or_default();
        let (stop_tx, _) = watch::channel(false);
        let st = St {
            backoff: env.timings.backoff_ms,
            last_pong: now_ms(),
            ..St::default()
        };
        let shared = Arc::new(Shared {
            url: relay,
            key: cfg.key,
            origin,
            public_host,
            control_url,
            data_suffix,
            machine,
            sink,
            env,
            st: Mutex::new(st),
            stop_tx,
        });
        let task = match tokio::runtime::Handle::try_current() {
            Ok(_) => {
                let sh = Arc::clone(&shared);
                let log = shared.env.log.clone();
                let factory = move || run(Arc::clone(&sh));
                Some(crate::door::supervise("relay client", &log, factory))
            }
            Err(_) => {
                shared
                    .env
                    .log
                    .error("relay: started outside a runtime; not connecting");
                None
            }
        };
        RelayClient {
            shared,
            task: Mutex::new(task),
        }
    }

    /// The live pairing tags (≤ 3 valid, de-duplicated); sent now and after every `hello`.
    pub(crate) fn set_pair_tags(&self, tags: Vec<String>) {
        let tags = clean_pair_tags(&tags);
        let disposed = {
            let mut st = lock(&self.shared.st);
            st.pair_tags = tags.clone();
            st.disposed
        };
        if !disposed {
            send_ctl(&self.shared, &json!({"t": "pair", "tags": tags}));
        }
    }

    /// Asks the relay to make this PC its default machine; false when not connected.
    pub(crate) fn make_default(&self) -> bool {
        if lock(&self.shared.st).disposed {
            return false;
        }
        send_ctl(&self.shared, &json!({"t": "make-default"}))
    }

    /// `/status.relay` (relayClient.js:467-487); never the key.
    pub(crate) fn status(&self) -> Value {
        let sh = &self.shared;
        let st = lock(&sh.st);
        let open = st.ctl.is_some();
        let silent = now_ms().saturating_sub(st.last_pong);
        let stale = open && silent > sh.env.timings.stale_ms;
        let connected = open && !stale;
        let err = if stale {
            Some(stale_text(silent))
        } else {
            st.last_error.clone()
        };
        json!({
            "configured": true,
            "url": sh.url,
            "connected": connected,
            "since": if connected { st.connected_since } else { None },
            "sessions": st.sessions.len(),
            "lastError": err,
            "reconnects": st.reconnects,
            "relayVersion": st.relay_version,
            "multi": st.multi,
            "isDefault": st.is_default,
            "sync": st.relay_sync,
        })
    }

    /// Sessions closed with 1000, then the control socket `1000 "agent shutting down"`; no state
    /// report after this. Waits up to 2 s for the task.
    pub(crate) async fn stop(&self) {
        for s in dispose(&self.shared) {
            s.cancel();
        }
        self.shared.stop_tx.send_replace(true);
        let task = lock(&self.task).take();
        if let Some(mut task) = task {
            if tokio::time::timeout(Duration::from_secs(2), &mut task)
                .await
                .is_err()
            {
                task.abort();
            }
        }
    }
}

/// `≤ 3` tags matching `^[0-9a-f]{32}$`, de-duplicated, order kept (`:489-492`).
fn clean_pair_tags(tags: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in tags {
        if is_hex(t, 32) && !out.contains(t) {
            out.push(t.clone());
        }
    }
    out.truncate(MAX_TAGS);
    out
}

/// Exactly `n` lowercase hex digits.
fn is_hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `Number.isSafeInteger(v) && v >= 0`.
fn safe_uint(v: Option<&Value>) -> Option<u64> {
    let n = v?.as_number()?;
    if let Some(u) = n.as_u64() {
        return (u as f64 <= MAX_SAFE).then_some(u);
    }
    if n.as_i64().is_some() {
        return None; // negative
    }
    let f = n.as_f64()?;
    if f.fract() != 0.0 || !(0.0..=MAX_SAFE).contains(&f) {
        return None;
    }
    Some(f as u64)
}

/// A relay 1.2 `{t:"sync"}` message as `on_sync` receives it, or `None` (relayClient.js:39-58).
pub(crate) fn parse_sync_push(m: &Value) -> Option<Value> {
    let obj = m.as_object()?;
    fn epoch_ok(v: Option<&Value>) -> Option<&str> {
        v.and_then(Value::as_str).filter(|e| is_hex(e, 16))
    }
    match obj.get("reset") {
        Some(Value::Bool(true)) => {
            let epoch = epoch_ok(obj.get("epoch"))?;
            return Some(json!({"reset": true, "epoch": epoch}));
        }
        None | Some(Value::Bool(false)) => {}
        Some(_) => return None,
    }
    let seq = safe_uint(obj.get("seq"))?;
    let tags = match obj.get("tags") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::Array(items)) => {
            if items.len() > MAX_SYNC_TAGS {
                return None;
            }
            let mut out: Vec<String> = Vec::new();
            for t in items {
                let t = t.as_str().filter(|t| is_hex(t, 32))?;
                if !out.iter().any(|known| known == t) {
                    out.push(t.to_string());
                }
            }
            Value::from(out)
        }
        Some(_) => return None,
    };
    let mut out = json!({"seq": seq, "tags": tags});
    if let Some(e) = obj.get("epoch") {
        let epoch = e.as_str().filter(|e| is_hex(e, 16))?;
        if let Value::Object(map) = &mut out {
            map.insert("epoch".to_string(), Value::from(epoch));
        }
    }
    Some(out)
}

/// A relay 1.3 `{t:"vault", tag, ver, dev}` push as `on_sync` receives it
/// (`{vault: true, tag, ver, dev}`), or `None` (PROTOCOL.md §10.16).
pub(crate) fn parse_vault_push(m: &Value) -> Option<Value> {
    let tag = m.get("tag").and_then(Value::as_str)?;
    let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    if tag.len() != 32 || !tag.bytes().all(hex) {
        return None;
    }
    let ver = m.get("ver").and_then(Value::as_u64)?;
    let dev = js_slice(m.get("dev").and_then(Value::as_str).unwrap_or_default(), 64);
    Some(json!({"vault": true, "tag": tag, "ver": ver, "dev": dev}))
}

/// A semver version as the relay names it (spec O3.4): `MAJOR.MINOR.PATCH` (digits, no leading
/// zeros except `0`), an optional `-<pre>` and `+<build>` of `[0-9A-Za-z.-]`, at most 64
/// characters; no `v` prefix.
pub(crate) fn valid_version(s: &str) -> bool {
    if s.len() > MAX_VERSION {
        return false;
    }
    let (rest, build) = match s.split_once('+') {
        Some((rest, build)) => (rest, Some(build)),
        None => (s, None),
    };
    let (core, pre) = match rest.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (rest, None),
    };
    let ident = |t: &str| {
        let ok = |b: u8| b.is_ascii_alphanumeric() || b == b'.' || b == b'-';
        !t.is_empty() && t.bytes().all(ok)
    };
    if pre.is_some_and(|p| !ident(p)) || build.is_some_and(|b| !ident(b)) {
        return false;
    }
    let number = |n: &&str| {
        let digits = !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
        digits && (n.len() == 1 || !n.starts_with('0'))
    };
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3 && parts.iter().all(number)
}

/// A relay 1.5 `{t:"update", version}` push: the version the relay mirrors (5–64 characters,
/// [`valid_version`]), or `None`.
pub(crate) fn parse_update_push(m: &Value) -> Option<String> {
    let version = m.get("version").and_then(Value::as_str)?;
    let sized = (MIN_VERSION..=MAX_VERSION).contains(&version.len());
    (sized && valid_version(version)).then(|| version.to_string())
}

/// `hello.sync` of a relay 1.2 (`{api: 1, epoch, head}`): `(epoch, head)` (relayClient.js:61-65).
pub(crate) fn parse_hello_sync(v: Option<&Value>) -> Option<(String, u64)> {
    let obj = v?.as_object()?;
    if obj.get("api").and_then(Value::as_f64) != Some(1.0) {
        return None;
    }
    let epoch = obj
        .get("epoch")
        .and_then(Value::as_str)
        .filter(|e| is_hex(e, 16))?;
    let head = safe_uint(obj.get("head"))?;
    Some((epoch.to_string(), head))
}

/// `String(v ?? '')`.
fn js_text(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(v) => jsonfile::from_value(v).js_string(),
    }
}

fn stale_text(silent_ms: u64) -> String {
    format!(
        "relay not answering (no reply for {} s)",
        round_secs(silent_ms)
    )
}

/// The state as `on_state` reports it (relayClient.js `currentState`).
fn current_state(st: &St, t: &Timings) -> (&'static str, Option<String>) {
    let open = st.ctl.is_some();
    let silent = now_ms().saturating_sub(st.last_pong);
    if open && silent > t.stale_ms {
        return ("error", Some(stale_text(silent)));
    }
    if open {
        return ("connected", None);
    }
    match &st.last_error {
        Some(e) => ("error", Some(e.clone())),
        None => ("connecting", None),
    }
}

fn opt_text<T: ToString>(v: &Option<T>) -> String {
    v.as_ref()
        .map_or_else(|| "null".to_string(), ToString::to_string)
}

fn report(sh: &Shared) {
    let (state, detail, info) = {
        let mut st = lock(&sh.st);
        if st.disposed {
            return;
        }
        let (state, detail) = current_state(&st, &sh.env.timings);
        let shown = match &detail {
            Some(d) if state == "error" && d.starts_with("relay not answering") => {
                "stale".to_string()
            }
            Some(d) => d.clone(),
            None => "null".to_string(),
        };
        let key = format!(
            "{state}|{shown}|{}|{}|{}",
            opt_text(&st.relay_version),
            opt_text(&st.multi),
            opt_text(&st.is_default)
        );
        if key == st.last_reported {
            return;
        }
        st.last_reported = key;
        let info = json!({
            "url": sh.origin,
            "version": st.relay_version,
            "multi": st.multi,
            "isDefault": st.is_default,
        });
        (state, detail, info)
    };
    (sh.sink.on_state)(state, detail.as_deref(), &info);
}

fn send_ctl(sh: &Shared, v: &Value) -> bool {
    let st = lock(&sh.st);
    match &st.ctl {
        Some(tx) => tx.send(Message::text(v.to_string())).is_ok(),
        None => false,
    }
}

fn emit_sync(sh: &Shared, msg: Value) {
    if lock(&sh.st).disposed {
        return;
    }
    (sh.sink.on_sync)(msg);
}

/// A relay 1.5 `update` push to the sink (no lock held).
fn emit_update(sh: &Shared, version: String) {
    if lock(&sh.st).disposed {
        return;
    }
    (sh.sink.on_update)(version);
}

fn stopped(rx: &watch::Receiver<bool>) -> bool {
    *rx.borrow()
}

/// Resolves once `stop` was called. Returns `()`, never the watch's `Ref` (a read guard): inside
/// `tokio::select!` the arm's output lives through the handler, and a guard held across the
/// handler's awaits would make the task's future `!Send`.
async fn until_stopped(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|s| *s).await;
}

/// The client's life: connect, serve, wait, again; until `stop`.
async fn run(sh: Arc<Shared>) {
    {
        // A fresh start (also after a crash): never "connected" from a dead socket.
        let mut st = lock(&sh.st);
        st.ctl = None;
        st.connected_since = None;
        st.last_reported.clear();
    }
    let mut stop_rx = sh.stop_tx.subscribe();
    let log = sh.env.log.clone();
    let tls_cfg = match &sh.env.tls {
        Ok(cfg) => Arc::clone(cfg),
        Err(e) => return give_up(&sh, &mut stop_rx, e).await,
    };
    let Ok(url) = Url::parse(&sh.control_url) else {
        return give_up(&sh, &mut stop_rx, "not a valid relay address").await;
    };
    let auth = ("Authorization", format!("Bearer {}", sh.key));
    loop {
        if stopped(&stop_rx) {
            return;
        }
        report(&sh);
        let req = match tls::ws_request(&url, std::slice::from_ref(&auth)) {
            Ok(req) => req,
            Err(e) => return give_up(&sh, &mut stop_rx, &e).await,
        };
        let timeout = Duration::from_millis(sh.env.timings.handshake_ms);
        let attempt = tokio::select! {
            r = tls::connect_ws_full(&url, req, &tls_cfg, timeout) => r,
            _ = until_stopped(&mut stop_rx) => return,
        };
        let code = match attempt {
            Ok(ws) => match session(&sh, ws, &mut stop_rx).await {
                Some(code) => code,
                None => return,
            },
            Err(WsConnErr::Refused(status)) => {
                let hint = if status == 401 {
                    " (wrong key in relay.json?)"
                } else {
                    ""
                };
                let e = format!("relay refused the connection: HTTP {status}{hint}");
                log.warn(&e);
                lock(&sh.st).last_error = Some(e);
                1006
            }
            Err(other) => {
                socket_error(&sh, &other.text());
                1006
            }
        };
        if stopped(&stop_rx) || lock(&sh.st).disposed {
            return;
        }
        let wait = after_close(&sh, code);
        report(&sh);
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(wait)) => {}
            _ = until_stopped(&mut stop_rx) => return,
        }
    }
}

/// A setup error that no retry fixes: reported once, then idle until `stop`.
async fn give_up(sh: &Shared, stop_rx: &mut watch::Receiver<bool>, why: &str) {
    let e = format!("relay socket error: {why}");
    sh.env.log.error(&e);
    lock(&sh.st).last_error = Some(e);
    report(sh);
    until_stopped(stop_rx).await;
}

fn socket_error(sh: &Shared, msg: &str) {
    let warn = {
        let mut st = lock(&sh.st);
        st.last_error = Some(format!("relay socket error: {msg}"));
        st.ever_connected || st.backoff <= 2000
    };
    if warn {
        sh.env.log.warn(&format!("relay socket error: {msg}"));
    }
}

/// The close handler (relayClient.js:358-375): last error, log line, backoff; returns the wait.
fn after_close(sh: &Shared, code: u16) -> u64 {
    let t = sh.env.timings;
    let (wait, line, warn) = {
        let mut st = lock(&sh.st);
        let mut wait = st.backoff;
        let (line, warn) = if code == 4000 {
            st.last_error = Some(REPLACED_ERROR.to_string());
            wait = wait.max(t.replaced_retry_ms);
            let line = format!("{REPLACED_ERROR}; retrying in {}s", round_secs(wait));
            (line, true)
        } else {
            if st.connected_since.is_some() && st.last_error.is_none() {
                st.last_error = Some(format!("relay connection closed ({code})"));
            }
            let line = format!(
                "relay connection closed ({code}); retrying in {}s",
                round_secs(wait)
            );
            (line, false)
        };
        st.connected_since = None;
        st.reconnects += 1;
        st.backoff = st.backoff.saturating_mul(2).min(MAX_BACKOFF_MS);
        (wait, line, warn)
    };
    if warn {
        sh.env.log.warn(&line);
    } else {
        sh.env.log.info(&line);
    }
    wait
}

/// Socket-level failures (reset, EOF) close the socket quietly, as Node's `ws` does.
fn quiet_error(e: &tungstenite::Error) -> bool {
    matches!(
        e,
        tungstenite::Error::ConnectionClosed
            | tungstenite::Error::AlreadyClosed
            | tungstenite::Error::Io(_)
    )
}

enum Tick {
    Ping,
    Silent,
}

/// The 25 s check (relayClient.js:380-393).
fn tick(sh: &Shared) -> Tick {
    report(sh);
    let t = sh.env.timings;
    let silent = {
        let st = lock(&sh.st);
        now_ms().saturating_sub(st.last_pong) > t.silence_ms
    };
    if silent {
        let e = format!(
            "relay silent for {} s; reconnecting",
            round_secs(t.silence_ms)
        );
        lock(&sh.st).last_error = Some(e.clone());
        sh.env.log.warn(&e);
        return Tick::Silent;
    }
    Tick::Ping
}

fn close_ctl(sh: &Shared) {
    lock(&sh.st).ctl = None;
}

/// One open control socket; the close code, or `None` after `stop`.
async fn session(
    sh: &Arc<Shared>,
    ws: WsClient,
    stop_rx: &mut watch::Receiver<bool>,
) -> Option<u16> {
    let t = sh.env.timings;
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
    {
        let mut st = lock(&sh.st);
        st.backoff = t.backoff_ms;
        st.last_pong = now_ms();
        st.ever_connected = true;
        st.connected_since = Some(now_ms());
        st.last_error = None;
        st.ctl = Some(tx);
    }
    let as_m = sh
        .machine
        .as_ref()
        .map(|m| format!(" as {m}"))
        .unwrap_or_default();
    sh.env
        .log
        .info(&format!("connected to relay {}{as_m}", sh.url));
    report(sh);
    let (mut out, mut inp) = ws.split();
    let period = Duration::from_millis(t.ping_ms.max(1));
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let code = loop {
        tokio::select! {
            _ = until_stopped(stop_rx) => {
                let frame = CloseFrame {
                    code: CloseCode::from(1000),
                    reason: "agent shutting down".into(),
                };
                let bye = out.send(Message::Close(Some(frame)));
                let _ = tokio::time::timeout(Duration::from_secs(1), bye).await;
                close_ctl(sh);
                return None;
            }
            msg = rx.recv() => {
                let Some(msg) = msg else {
                    break 1006;
                };
                if out.send(msg).await.is_err() {
                    break 1006;
                }
            }
            _ = ticker.tick() => {
                if let Tick::Silent = tick(sh) {
                    break 1006;
                }
                let ping = json!({"t": "ping", "at": now_ms()}).to_string();
                if out.send(Message::Ping(Bytes::new())).await.is_err() {
                    break 1006;
                }
                if out.send(Message::text(ping)).await.is_err() {
                    break 1006;
                }
            }
            frame = inp.next() => match frame {
                None => break 1006,
                Some(Err(e)) => {
                    if !quiet_error(&e) {
                        socket_error(sh, &e.to_string());
                    }
                    break 1006;
                }
                Some(Ok(Message::Close(f))) => {
                    let code = f.map_or(1005, |f| u16::from(f.code));
                    let _ = tokio::time::timeout(Duration::from_secs(1), out.flush()).await;
                    break code;
                }
                Some(Ok(Message::Pong(_))) => {
                    lock(&sh.st).last_pong = now_ms();
                    report(sh);
                }
                Some(Ok(Message::Ping(_))) => {
                    // tungstenite queued the pong: write it now.
                    let _ = out.flush().await;
                }
                Some(Ok(Message::Text(text))) => on_message(sh, text.as_str()),
                Some(Ok(Message::Binary(b))) => {
                    if let Ok(text) = std::str::from_utf8(&b) {
                        on_message(sh, text);
                    }
                }
                Some(Ok(Message::Frame(_))) => {}
            },
        }
    };
    close_ctl(sh);
    Some(code)
}

fn on_message(sh: &Arc<Shared>, text: &str) {
    let text = tp_ipc::frame::scrub_lone_surrogates(text);
    let Ok(m) = serde_json::from_str::<Value>(&text) else {
        return;
    };
    match m.get("t").and_then(Value::as_str) {
        Some("open") => open_session(sh, &m),
        Some("cancel") => close_session(sh, m.get("id")),
        Some("pong") => {
            lock(&sh.st).last_pong = now_ms();
            report(sh);
        }
        Some("hello") => on_hello(sh, &m),
        Some("state") => {
            lock(&sh.st).is_default = Some(m.get("isDefault") == Some(&Value::Bool(true)));
            report(sh);
        }
        Some("sync") => match parse_sync_push(&m) {
            Some(msg) => emit_sync(sh, msg),
            None => sh.env.log.debug("relay: ignored an invalid sync message"),
        },
        Some("vault") => match parse_vault_push(&m) {
            Some(msg) => emit_sync(sh, msg),
            None => sh.env.log.debug("relay: ignored an invalid vault message"),
        },
        Some("update") => match parse_update_push(&m) {
            Some(version) => emit_update(sh, version),
            None => sh.env.log.debug("relay: ignored an invalid update message"),
        },
        _ => {}
    }
}

fn on_hello(sh: &Arc<Shared>, m: &Value) {
    let version = js_slice(&js_text(m.get("relay")), 32).to_string();
    let hello_sync = parse_hello_sync(m.get("sync"));
    let tags = {
        let mut st = lock(&sh.st);
        st.relay_version = (!version.is_empty()).then_some(version);
        st.multi = Some(m.get("multi") == Some(&Value::Bool(true)));
        st.is_default = Some(m.get("isDefault") == Some(&Value::Bool(true)));
        st.relay_sync = hello_sync.is_some();
        st.pair_tags.clone()
    };
    if !tags.is_empty() {
        send_ctl(sh, &json!({"t": "pair", "tags": tags}));
    }
    report(sh);
    if let Some((epoch, head)) = hello_sync {
        emit_sync(
            sh,
            json!({"seq": head, "tags": null, "epoch": epoch, "hello": true}),
        );
    }
    // Relay 1.3: the vault generation, so the services read again what changed while away.
    let vault_gen = m
        .get("sync")
        .and_then(|s| s.get("vault"))
        .and_then(Value::as_u64);
    if let Some(gen) = vault_gen {
        emit_sync(sh, json!({"vault": true, "gen": gen}));
    }
}

fn str_field<'a>(m: &'a Value, k: &str) -> Option<&'a str> {
    m.get(k).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// `open {id, ip, origin, ua}`: the data socket, then `on_open` (relayClient.js:395-421).
fn open_session(sh: &Arc<Shared>, m: &Value) {
    let Some(id) = m.get("id").and_then(Value::as_str) else {
        return;
    };
    if id.is_empty() || js_len(id) > MAX_SESSION_ID {
        return;
    }
    let ip = str_field(m, "ip").map_or("relay-unknown", |ip| js_slice(ip, 64));
    let origin = str_field(m, "origin").map(|o| js_slice(o, 200).to_string());
    let ua = m
        .get("ua")
        .and_then(Value::as_str)
        .map(|u| js_slice(u, 300).to_string());
    let ctl = {
        let mut st = lock(&sh.st);
        if st.disposed || st.sessions.contains_key(id) {
            return;
        }
        let weak = Arc::downgrade(sh);
        let key = id.to_string();
        let done: DoneFn = Box::new(move || {
            if let Some(sh) = weak.upgrade() {
                lock(&sh.st).sessions.remove(&key);
            }
        });
        let ctl = SessionCtl::new(id, done);
        st.sessions.insert(id.to_string(), ctl.clone());
        ctl
    };
    let id6 = js_slice(id, 6).to_string();
    sh.env.log.info(&format!("relay client {id6} from {ip}"));
    let open = RelayOpen {
        id: id.to_string(),
        ip: ip.to_string(),
        origin,
        ua,
        public_host: sh.public_host.clone(),
        session: ctl,
    };
    let sh = Arc::clone(sh);
    tokio::spawn(async move {
        let session = open.session.clone();
        let leg = tokio::select! {
            r = data_leg(&sh, &open.id) => r,
            _ = session.cancelled() => {
                session.finish();
                return;
            }
        };
        match leg {
            Ok(ws) if !session.is_cancelled() => (sh.sink.on_open)(open, ws),
            Ok(mut ws) => {
                let _ = ws.close(None).await;
                session.finish();
            }
            Err(e) => {
                sh.env.log.warn(&format!("relay data socket {id6}: {e}"));
                session.finish();
            }
        }
    });
}

/// `<url>/agent/data?id=<id>[&m=]` with the key; no extensions.
async fn data_leg(sh: &Shared, id: &str) -> Result<WsClient, String> {
    let tls_cfg = sh.env.tls.clone()?;
    let text = format!(
        "{}/agent/data?id={}{}",
        sh.url,
        encode_uri_component(id),
        sh.data_suffix
    );
    let url = Url::parse(&text).map_err(|e| e.to_string())?;
    let auth = [("Authorization", format!("Bearer {}", sh.key))];
    let req = tls::ws_request(&url, &auth)?;
    let timeout = Duration::from_millis(sh.env.timings.handshake_ms);
    tls::connect_ws(&url, req, &tls_cfg, timeout).await
}

/// `cancel {id}`: both legs closed with 1000.
fn close_session(sh: &Shared, id: Option<&Value>) {
    let Some(id) = id.and_then(Value::as_str) else {
        return;
    };
    let ctl = lock(&sh.st).sessions.remove(id);
    if let Some(ctl) = ctl {
        ctl.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn sync_messages_parse_as_node() {
        let e = "0123456789abcdef";
        let tag = "d70bb4348da240ef48f3c0c3697b9a99";
        let ok = [
            (
                json!({"t":"sync","reset":true,"epoch":e}),
                json!({"reset":true,"epoch":e}),
            ),
            (json!({"seq":5}), json!({"seq":5,"tags":null})),
            (
                json!({"seq":5.0,"tags":null,"reset":false}),
                json!({"seq":5,"tags":null}),
            ),
            (
                json!({"seq":0,"tags":[tag,tag],"epoch":e}),
                json!({"seq":0,"tags":[tag],"epoch":e}),
            ),
            (
                json!({"seq":9007199254740991u64}),
                json!({"seq":9007199254740991u64,"tags":null}),
            ),
        ];
        for (input, want) in ok {
            assert_eq!(parse_sync_push(&input), Some(want), "{input}");
        }
        let bad = [
            json!({"reset":true}),
            json!({"reset":true,"epoch":"0123456789ABCDEF"}),
            json!({"reset":null,"seq":1}),
            json!({"reset":1,"seq":1}),
            json!({"seq":-1}),
            json!({"seq":1.5}),
            json!({"seq":9007199254740992u64}),
            json!({"seq":"1"}),
            json!({"seq":1,"tags":"x"}),
            json!({"seq":1,"tags":["nothex"]}),
            json!({"seq":1,"epoch":null}),
            json!({"seq":1,"tags":vec![tag; 65]}),
            json!([1]),
        ];
        for input in bad {
            assert_eq!(parse_sync_push(&input), None, "{input}");
        }
        let hello = json!({"api":1,"epoch":e,"head":7});
        assert_eq!(parse_hello_sync(Some(&hello)), Some((e.to_string(), 7)));
        assert_eq!(
            parse_hello_sync(Some(&json!({"api":2,"epoch":e,"head":7}))),
            None
        );
        assert_eq!(
            parse_hello_sync(Some(&json!({"api":1,"epoch":e,"head":-1}))),
            None
        );
        assert_eq!(parse_hello_sync(None), None);
    }

    #[test]
    fn vault_pushes_are_checked() {
        let tag = "0123456789abcdef0123456789abcdef";
        let input = json!({"t": "vault", "tag": tag, "ver": 7, "dev": "s_abc"});
        let want = json!({"vault": true, "tag": tag, "ver": 7, "dev": "s_abc"});
        assert_eq!(parse_vault_push(&input), Some(want));
        for bad in [
            json!({"t": "vault", "tag": "0123", "ver": 7}),
            json!({"t": "vault", "tag": tag.to_uppercase(), "ver": 7}),
            json!({"t": "vault", "tag": tag, "ver": -1}),
            json!({"t": "vault", "tag": tag}),
        ] {
            assert_eq!(parse_vault_push(&bad), None, "{bad}");
        }
    }

    #[test]
    fn update_pushes_are_checked() {
        for good in [
            "2.4.1",
            "2.4.1-preview",
            "2.4.1+b1",
            "0.0.0",
            "10.20.30-rc.1+x-y",
        ] {
            let m = json!({"t": "update", "version": good});
            assert_eq!(parse_update_push(&m).as_deref(), Some(good), "{good}");
        }
        let long_ok = format!("1.2.3-{}", "a".repeat(58));
        assert_eq!(long_ok.len(), 64);
        let long_ok_push = json!({"t": "update", "version": long_ok.clone()});
        assert_eq!(parse_update_push(&long_ok_push), Some(long_ok));
        let too_long = format!("1.2.3-{}", "a".repeat(59));
        assert_eq!(too_long.len(), 65);
        let bad = [
            json!({"t": "update", "version": "v2.4.1"}),
            json!({"t": "update", "version": "2.4"}),
            json!({"t": "update", "version": ""}),
            json!({"t": "update", "version": too_long}),
            json!({"t": "update", "version": 241}),
            json!({"t": "update"}),
            json!({"t": "update", "version": "01.2.3"}),
            json!({"t": "update", "version": "2.4.1-"}),
            json!({"t": "update", "version": "2.4.1+a+b"}),
            json!({"t": "update", "version": "../x"}),
            json!({"t": "update", "version": "2.4.1 "}),
        ];
        for m in bad {
            assert_eq!(parse_update_push(&m), None, "{m}");
        }
    }

    #[test]
    fn pair_tags_are_cleaned() {
        let a = "a".repeat(32);
        let b = "b".repeat(32);
        let (c, d) = ("c".repeat(32), "d".repeat(32));
        let tags = vec![a.clone(), "x".into(), a.clone(), b.clone(), c.clone(), d];
        assert_eq!(clean_pair_tags(&tags), vec![a, b, c]);
        assert_eq!(js_text(Some(&json!(1.5))), "1.5");
        assert_eq!(js_text(Some(&Value::Null)), "");
    }

    type State = (String, Option<String>, Value);
    /// `(id, ip, origin, ua)` of an `open`.
    type Open = (String, String, Option<String>, String);

    struct Seen {
        states: Mutex<Vec<State>>,
        syncs: Mutex<Vec<Value>>,
        opens: Mutex<Vec<Open>>,
        updates: Mutex<Vec<String>>,
    }

    fn sink(seen: &Arc<Seen>) -> RelaySink {
        let (a, b, c) = (Arc::clone(seen), Arc::clone(seen), Arc::clone(seen));
        let u = Arc::clone(seen);
        RelaySink {
            on_state: Arc::new(move |s: &str, d: Option<&str>, i: &Value| {
                let entry = (s.to_string(), d.map(String::from), i.clone());
                a.states.lock().unwrap().push(entry);
            }),
            on_sync: Arc::new(move |v: Value| b.syncs.lock().unwrap().push(v)),
            on_open: Arc::new(move |open: RelayOpen, ws: WsClient| {
                let host = open.public_host.clone();
                let entry = (open.id.clone(), open.ip.clone(), open.origin.clone(), host);
                c.opens.lock().unwrap().push(entry);
                drop(ws);
                open.session.finish();
            }),
            on_update: Arc::new(move |v: String| u.updates.lock().unwrap().push(v)),
        }
    }

    fn quiet_log() -> Log {
        Log::with_debug(Arc::new(|_: &str| {}), false)
    }

    fn env() -> RelayEnv {
        let timings = Timings {
            ping_ms: 100,
            silence_ms: 10_000,
            stale_ms: 10_000,
            backoff_ms: 20,
            replaced_retry_ms: 60,
            handshake_ms: 2000,
        };
        RelayEnv {
            tls: tls::client_config(None),
            log: quiet_log(),
            timings,
        }
    }

    fn cfg(url: String, may_default: bool) -> RelayCfg {
        RelayCfg {
            url,
            key: "k".repeat(40),
            may_default,
            app: false,
            file: PathBuf::from("relay.json"),
        }
    }

    async fn wait_until(what: &str, f: impl Fn() -> bool) {
        for _ in 0..300 {
            if f() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for {what}");
    }

    #[test]
    fn hello_pair_tags_open_and_replaced() {
        rt().block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let paths = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
            let seen_paths = Arc::clone(&paths);
            let server = tokio::spawn(async move {
                // The control socket.
                let (tcp, _) = listener.accept().await.unwrap();
                let p = Arc::clone(&seen_paths);
                let cb = move |req: &Request, res: Response| -> Result<Response, ErrorResponse> {
                    let auth = req.headers()["authorization"].to_str().unwrap().to_string();
                    p.lock().unwrap().push((req.uri().to_string(), auth));
                    Ok(res)
                };
                let mut ctl = tokio_tungstenite::accept_hdr_async(tcp, cb).await.unwrap();
                let hello = json!({"t":"hello","relay":"1.2.0","multi":true,"isDefault":true,
                    "sync":{"api":1,"epoch":"0123456789abcdef","head":4}});
                ctl.send(Message::text(hello.to_string())).await.unwrap();
                // The pair tags arrive (sent by set_pair_tags once open, and after hello).
                let mut got_pair = false;
                let mut got_ping = false;
                while !(got_pair && got_ping) {
                    let msg = ctl.next().await.unwrap().unwrap();
                    if let Message::Text(t) = msg {
                        let v: Value = serde_json::from_str(t.as_str()).unwrap();
                        if v["t"] == "pair" && v["tags"].as_array().unwrap().len() == 1 {
                            got_pair = true;
                        }
                        if v["t"] == "ping" {
                            got_ping = true;
                        }
                    }
                }
                let open = json!({"t": "open", "id": "abcdefgh12", "ip": "203.0.113.9",
                    "origin": "https://pc.example.com"});
                ctl.send(Message::text(open.to_string())).await.unwrap();
                // The data socket.
                let (tcp, _) = listener.accept().await.unwrap();
                let p = Arc::clone(&seen_paths);
                let cb = move |req: &Request, res: Response| -> Result<Response, ErrorResponse> {
                    let auth = req.headers()["authorization"].to_str().unwrap().to_string();
                    p.lock().unwrap().push((req.uri().to_string(), auth));
                    Ok(res)
                };
                let mut data = tokio_tungstenite::accept_hdr_async(tcp, cb).await.unwrap();
                let _ = data.next().await;
                // Replaced: close 4000.
                let frame = CloseFrame {
                    code: CloseCode::from(4000),
                    reason: "replaced".into(),
                };
                ctl.send(Message::Close(Some(frame))).await.unwrap();
                let _ = ctl.next().await;
                listener
            });
            let seen = Arc::new(Seen {
                states: Mutex::new(Vec::new()),
                syncs: Mutex::new(Vec::new()),
                opens: Mutex::new(Vec::new()),
                updates: Mutex::new(Vec::new()),
            });
            let url = format!("ws://127.0.0.1:{port}");
            let client = RelayClient::start_with(
                cfg(url.clone(), false),
                Some("01ABCDEFGH".to_string()),
                sink(&seen),
                env(),
            );
            let up = |s: &State| s.0 == "connected" && s.2["version"] == "1.2.0";
            wait_until("connected", || seen.states.lock().unwrap().iter().any(up)).await;
            client.set_pair_tags(vec!["a".repeat(32), "nope".to_string()]);
            wait_until("the open", || !seen.opens.lock().unwrap().is_empty()).await;
            let opens = seen.opens.lock().unwrap().clone();
            let host = format!("127.0.0.1:{port}");
            let origin = Some("https://pc.example.com".to_string());
            let want = (
                "abcdefgh12".to_string(),
                "203.0.113.9".to_string(),
                origin,
                host,
            );
            assert_eq!(opens[0], want);
            wait_until("replaced", || {
                client.status()["lastError"] == REPLACED_ERROR
            })
            .await;
            let syncs = seen.syncs.lock().unwrap().clone();
            let hello = json!({"seq": 4, "tags": null, "epoch": "0123456789abcdef", "hello": true});
            assert_eq!(syncs[0], hello);
            let paths = paths.lock().unwrap().clone();
            assert_eq!(paths[0].0, "/agent?m=01ABCDEFGH&default=0");
            assert_eq!(paths[0].1, format!("Bearer {}", "k".repeat(40)));
            assert_eq!(paths[1].0, "/agent/data?id=abcdefgh12&m=01ABCDEFGH");
            let st = client.status();
            assert_eq!(st["configured"], true);
            assert_eq!(st["url"], url);
            assert_eq!(st["multi"], true);
            assert_eq!(st["isDefault"], true);
            assert_eq!(st["sync"], true);
            assert_eq!(st["sessions"], 0);
            assert!(st["reconnects"].as_u64().unwrap() >= 1);
            let states = seen.states.lock().unwrap().clone();
            assert_eq!(states[0].0, "connecting");
            assert_eq!(states[0].2["url"], format!("http://127.0.0.1:{port}"));
            let replaced = |s: &State| s.1.as_deref() == Some(REPLACED_ERROR);
            assert!(states.iter().any(|s| s.0 == "error" && replaced(s)));
            for w in states.windows(2) {
                assert_ne!(w[0], w[1], "no duplicates");
            }
            client.stop().await;
            let n = seen.states.lock().unwrap().len();
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(seen.states.lock().unwrap().len(), n, "nothing after stop");
            assert!(!client.make_default());
            drop(server);
        });
    }

    #[test]
    fn update_pushes_reach_the_sink() {
        rt().block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut ctl = tokio_tungstenite::accept_async(tcp).await.unwrap();
                let frames = [
                    json!({"t": "hello", "relay": "1.5.0", "multi": true}),
                    json!({"t": "update", "version": "9.9.9"}),
                    json!({"t": "update", "version": "../x"}),
                    json!({"t": "update"}),
                    // Handled after the three above: the test waits for it.
                    json!({"t": "sync", "seq": 7}),
                ];
                for frame in frames {
                    ctl.send(Message::text(frame.to_string())).await.unwrap();
                }
                // The socket stays open until the test ends.
                while let Some(Ok(_)) = ctl.next().await {}
            });
            let seen = Arc::new(Seen {
                states: Mutex::new(Vec::new()),
                syncs: Mutex::new(Vec::new()),
                opens: Mutex::new(Vec::new()),
                updates: Mutex::new(Vec::new()),
            });
            let relay = cfg(format!("ws://127.0.0.1:{port}"), true);
            let client = RelayClient::start_with(relay, None, sink(&seen), env());
            let synced = || !seen.syncs.lock().unwrap().is_empty();
            wait_until("the sync push after the updates", synced).await;
            let updates = seen.updates.lock().unwrap().clone();
            assert_eq!(updates, vec!["9.9.9".to_string()]);
            client.stop().await;
            server.abort();
        });
    }

    #[test]
    fn an_http_refusal_is_reported_and_retried() {
        rt().block_on(async {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                loop {
                    let (mut tcp, _) = listener.accept().await.unwrap();
                    let mut buf = [0u8; 2048];
                    let _ = tcp.read(&mut buf).await;
                    let res = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n";
                    let _ = tcp.write_all(res.as_bytes()).await;
                }
            });
            let seen = Arc::new(Seen {
                states: Mutex::new(Vec::new()),
                syncs: Mutex::new(Vec::new()),
                opens: Mutex::new(Vec::new()),
                updates: Mutex::new(Vec::new()),
            });
            let relay = cfg(format!("ws://127.0.0.1:{port}"), true);
            let client = RelayClient::start_with(relay, None, sink(&seen), env());
            let want = "relay refused the connection: HTTP 401 (wrong key in relay.json?)";
            wait_until("the refusal", || client.status()["lastError"] == want).await;
            let retried = || client.status()["reconnects"].as_u64().unwrap_or(0) >= 2;
            wait_until("a retry", retried).await;
            let states = seen.states.lock().unwrap().clone();
            assert!(states
                .iter()
                .any(|s| s.0 == "error" && s.1.as_deref() == Some(want)));
            assert_eq!(client.status()["connected"], false);
            client.stop().await;
            server.abort();
        });
    }

    #[test]
    fn a_closed_port_is_a_socket_error() {
        rt().block_on(async {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            drop(listener);
            let seen = Arc::new(Seen {
                states: Mutex::new(Vec::new()),
                syncs: Mutex::new(Vec::new()),
                opens: Mutex::new(Vec::new()),
                updates: Mutex::new(Vec::new()),
            });
            let relay = cfg(format!("ws://127.0.0.1:{port}"), true);
            let client = RelayClient::start_with(relay, None, sink(&seen), env());
            wait_until("the error", || {
                client.status()["lastError"]
                    .as_str()
                    .is_some_and(|e| e.starts_with("relay socket error: "))
            })
            .await;
            client.stop().await;
        });
    }
}
