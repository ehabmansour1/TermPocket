//! Pairing by code (m67 §6.10; pairing.js, server.js:1473-1490): one-time codes, the pre-auth
//! `pair.exchange`, the approval on this PC, `pair.begin` / `pair.approve`, and the session the
//! `/pair` page shows (pairpage.rs).
//!
//! A code is 10 Crockford base32 characters (50 bits), shown XXXXX-XXXXX, valid 10 minutes, at
//! most 3 live, usable once; 10 wrong codes void every live code. A matching `pair.exchange`
//! becomes a request that waits (≤ 120 s, ≤ 3 at a time) until the user answers on this PC; only
//! an Allow mints a device token. Everything lives in memory: a door restart voids it all. The
//! relay learns only a tag of each live code. Codes and tokens are never logged (they are handed
//! to the log's redaction).

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::oneshot;

use crate::config::RuntimeConfig;
use crate::devices::{clean_device, Devices, KINDS, MAX_DEVICES, VIAS};
use crate::door::{Caller, DoorError, Reply};
use crate::log::{local_hhmm, Log};
use crate::pairpage::{self, PageEnv};
use crate::util::{b64url, ct_eq, encode_uri_component, is_js_space, js_len, lock};
use crate::util::{random_bytes, sha256};

pub(crate) const CODE_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const MAX_LIVE_CODES: usize = 3;
const MAX_PENDING: usize = 3;
const MAX_MISSES: u32 = 10;
/// `/pair` reuses the newest unused code while it has at least this much time left.
const PAGE_REUSE_MS: u64 = 120_000;
const CODE_MS: u64 = 600_000;
const APPROVAL_MS: u64 = 120_000;

pub(crate) const E_PAIR_WRONG: &str = "the pairing code is wrong or has expired";
pub(crate) const E_PAIR_USED: &str =
    "this pairing code was already used: if this was not you, press Deny on the PC";
pub(crate) const E_PAIR_GONE: &str = "that request is no longer waiting";
pub(crate) const E_DENIED_NO: &str = "the PC did not allow this device";
pub(crate) const E_DENIED_TIMEOUT: &str = "nobody answered on the PC within 2 minutes";
const E_CANCELLED: &str = "the pairing request was cancelled";

/// The `pair.*` methods answered here.
pub(crate) const METHODS: [&str; 2] = ["pair.begin", "pair.approve"];

/// Is the waiting socket still open?
pub(crate) type OpenFn = Arc<dyn Fn() -> bool + Send + Sync>;
/// An event to this PC's own windows (`pair.pending`, `pair.done`, `devices.changed`).
pub(crate) type LocalEventFn = Arc<dyn Fn(&str, Value) + Send + Sync>;
/// The relay rendezvous tags of the live unused codes.
pub(crate) type TagsFn = Arc<dyn Fn(Vec<String>) + Send + Sync>;
/// Resolves when the waiting socket closes.
pub(crate) type ClosedFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

/// The socket a `pair.exchange` waits on (server.js `socketCtx`).
pub(crate) struct WaitSink {
    /// Sends `pair.waiting {pc, expires}` to the socket.
    pub on_waiting: Box<dyn FnOnce(Value) + Send>,
    /// The socket is still open (an Allow mints a device only then).
    pub is_open: OpenFn,
    /// Resolves when the socket closes (the request is then cancelled).
    pub closed: ClosedFuture,
}

/// A refused or failed `pair.exchange`: `{e, code}` on the wire, then the socket closes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PairFailure {
    /// `E_PAIR`, `E_DENIED`, `E_BUSY`, `E_BADPARAM` (or `E_IO` from a failed mint).
    pub code: &'static str,
    pub message: String,
    /// A wrong code: counted as a failed auth by the limiter.
    pub failure: bool,
}

impl PairFailure {
    fn new(code: &'static str, message: &str) -> PairFailure {
        PairFailure {
            code,
            message: message.to_string(),
            failure: false,
        }
    }
}

/// The close of the socket after a pairing error frame (m67 §6.6): `E_DENIED` → 4403 `denied`,
/// `E_PAIR` → 4401 `bad pairing code`, `E_BUSY` → 4401 `busy`, else 4401 `bad pairing request`.
pub(crate) fn pair_close(code: &str) -> (u16, &'static str) {
    match code {
        "E_DENIED" => (4403, "denied"),
        "E_PAIR" => (4401, "bad pairing code"),
        "E_BUSY" => (4401, "busy"),
        _ => (4401, "bad pairing request"),
    }
}

/// Typed or scanned code → the 10 canonical characters (uppercase; `-` and white space removed;
/// O→0, I and L→1), or `None`.
pub(crate) fn normalize_code(text: Option<&Value>) -> Option<String> {
    let text = text?.as_str()?;
    if js_len(text) > 64 {
        return None;
    }
    let s: String = text
        .to_uppercase()
        .chars()
        .filter(|c| *c != '-' && !is_js_space(*c))
        .map(|c| match c {
            'O' => '0',
            'I' | 'L' => '1',
            other => other,
        })
        .collect();
    let ok = s.len() == 10 && s.bytes().all(|b| CODE_ALPHABET.contains(&b));
    ok.then_some(s)
}

/// `XXXXX-XXXXX`.
pub(crate) fn format_code(code: &str) -> String {
    let (a, b) = code.split_at(code.len().min(5));
    format!("{a}-{b}")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The relay rendezvous tag of a (normalised) code: the first 32 hex of
/// sha256("termpocket-pair\n" + code).
pub(crate) fn pair_tag(code: &str) -> String {
    let digest = sha256(format!("termpocket-pair\n{code}").as_bytes());
    hex(&digest[..16])
}

fn code_hash(code: &str) -> [u8; 32] {
    sha256(format!("termpocket-code\n{code}").as_bytes())
}

fn new_code() -> Result<String, String> {
    let bytes = random_bytes(10)?;
    Ok(bytes
        .iter()
        .map(|b| char::from(CODE_ALPHABET[usize::from(b & 31)]))
        .collect())
}

fn coded(code: &'static str, message: impl Into<String>) -> DoorError {
    DoorError {
        code: Some(code),
        message: message.into(),
        data: None,
    }
}

struct Session {
    pair_id: String,
    code: String,
    hash: [u8; 32],
    tag: String,
    expires_at: u64,
    misses: u32,
    used: bool,
}

/// A waiting request as `pair.request` / `devices.list.pending` show it.
#[derive(Clone)]
struct Request {
    req: String,
    name: String,
    kind: String,
    via: String,
    ip: String,
    expires: u64,
}

impl Request {
    fn to_json(&self) -> Value {
        json!({"req": self.req, "name": self.name, "kind": self.kind, "via": self.via,
            "ip": self.ip, "expires": self.expires})
    }
}

type Answer = Result<Value, PairFailure>;
/// What an Allow came to: `(result, answer, decide() result, (device id, name))`.
type Minted = (
    &'static str,
    Answer,
    Option<&'static str>,
    Option<(String, String)>,
);

struct Waiting {
    request: Request,
    tx: oneshot::Sender<Answer>,
    is_open: OpenFn,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Decided(bool),
    Expired,
    Cancelled,
}

#[derive(Default)]
struct St {
    /// Oldest first.
    sessions: Vec<Session>,
    /// In arrival order.
    requests: Vec<Waiting>,
    last_tags: Option<String>,
    disposed: bool,
}

impl St {
    fn live_tags(&self, now: u64) -> Vec<String> {
        self.sessions
            .iter()
            .filter(|s| !s.used && s.expires_at > now && s.misses < MAX_MISSES)
            .map(|s| s.tag.clone())
            .collect()
    }

    /// Drops expired and burned sessions.
    fn prune(&mut self, now: u64) {
        self.sessions
            .retain(|s| s.expires_at > now && s.misses < MAX_MISSES);
    }

    /// The tags to send when they changed (or always with `force`).
    fn tags_update(&mut self, now: u64, force: bool) -> Option<Vec<String>> {
        let tags = self.live_tags(now);
        let key = tags.join(",");
        if !force && self.last_tags.as_deref() == Some(key.as_str()) {
            return None;
        }
        self.last_tags = Some(key);
        Some(tags)
    }
}

/// Pairing (`FrontDoorDeps.pairing`).
pub(crate) struct Pairing {
    me: Weak<Pairing>,
    cfg: Arc<RuntimeConfig>,
    devices: Arc<Devices>,
    log: Log,
    approval_ms: u64,
    code_ms: u64,
    st: Mutex<St>,
    local_event: Mutex<Option<LocalEventFn>>,
    tags_sink: Mutex<Option<TagsFn>>,
}

impl Pairing {
    pub(crate) fn new(cfg: Arc<RuntimeConfig>, devices: Arc<Devices>, log: Log) -> Arc<Pairing> {
        let approval_ms = cfg.knobs.pair_approval_ms.unwrap_or(APPROVAL_MS);
        Arc::new_cyclic(|me| Pairing {
            me: me.clone(),
            cfg,
            devices,
            log,
            approval_ms,
            code_ms: CODE_MS,
            st: Mutex::new(St::default()),
            local_event: Mutex::new(None),
            tags_sink: Mutex::new(None),
        })
    }

    /// Where `pair.pending`, `pair.done` and `devices.changed` go (the front door's local
    /// clients).
    pub(crate) fn set_local_events(&self, f: Option<LocalEventFn>) {
        *lock(&self.local_event) = f;
    }

    /// Where the relay tags go (the relay client); the current ones are sent at once.
    pub(crate) fn set_tags_sink(&self, f: Option<TagsFn>) {
        *lock(&self.tags_sink) = f;
        self.republish();
    }

    fn now(&self) -> u64 {
        self.cfg.clock.now()
    }

    fn line(&self, v: &Value) {
        (self.cfg.on_line)(&v.to_string());
    }

    fn local(&self, ev: &str, p: Value) {
        let f = lock(&self.local_event).clone();
        if let Some(f) = f {
            f(ev, p);
        }
    }

    fn send_tags(&self, tags: Option<Vec<String>>) {
        let Some(tags) = tags else {
            return;
        };
        let f = lock(&self.tags_sink).clone();
        if let Some(f) = f {
            f(tags);
        }
    }

    /// Drops expired and burned codes; the relay hears about a changed set of tags.
    fn prune(&self) {
        let now = self.now();
        let tags = {
            let mut st = lock(&self.st);
            st.prune(now);
            st.tags_update(now, false)
        };
        self.send_tags(tags);
    }

    /// The relay tags of the live unused codes.
    pub(crate) fn tags(&self) -> Vec<String> {
        let now = self.now();
        lock(&self.st).live_tags(now)
    }

    /// The live tags to the relay again (after a relay client restart).
    pub(crate) fn republish(&self) {
        let now = self.now();
        let tags = lock(&self.st).tags_update(now, true);
        self.send_tags(tags);
    }

    /// The waiting requests (`devices.list.pending`, local callers only).
    pub(crate) fn pending(&self) -> Vec<Value> {
        let st = lock(&self.st);
        st.requests.iter().map(|w| w.request.to_json()).collect()
    }

    fn describe(&self, pair_id: &str, code: &str, expires_at: u64) -> Value {
        let routes = self.cfg.routes.list();
        let m = if self.cfg.machine_id.is_empty() {
            String::new()
        } else {
            format!("?m={}", encode_uri_component(&self.cfg.machine_id))
        };
        let link = self
            .cfg
            .routes
            .link_base()
            .map(|b| format!("{}/{m}#pair={code}", b.trim_end_matches('/')));
        let machine = (!self.cfg.machine_id.is_empty()).then(|| self.cfg.machine_id.clone());
        json!({
            "pairId": pair_id, "code": format_code(code), "expiresAt": expires_at,
            "machineId": machine, "name": self.cfg.hostname, "routes": routes, "link": link,
        })
    }

    /// pairing.js `begin`: a new code (the oldest of 4 is dropped).
    fn begin(&self, scope: Option<&Value>) -> Reply {
        if lock(&self.st).disposed {
            return Err(coded("E_BUSY", "pairing is not available"));
        }
        match scope {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) if s == "full" => {}
            Some(Value::String(s)) if s == "view" => {
                let msg = "view-only pairing is not available yet";
                return Err(coded("E_BADPARAM", msg));
            }
            Some(_) => return Err(coded("E_BADPARAM", "missing or invalid parameter: scope")),
        }
        self.prune();
        let io = |e: String| coded("E_IO", e);
        let pair_id = format!("pp_{}", b64url(&random_bytes(9).map_err(io)?));
        let now = self.now();
        let expires_at = now + self.code_ms;
        let (code, tags) = {
            let mut st = lock(&self.st);
            let mut code = new_code().map_err(io)?;
            while st.sessions.iter().any(|s| s.code == code) {
                code = new_code().map_err(io)?;
            }
            st.sessions.push(Session {
                pair_id: pair_id.clone(),
                code: code.clone(),
                hash: code_hash(&code),
                tag: pair_tag(&code),
                expires_at,
                misses: 0,
                used: false,
            });
            while st.sessions.len() > MAX_LIVE_CODES {
                st.sessions.remove(0);
            }
            (code, st.tags_update(now, false))
        };
        self.log.add_secret(&code);
        self.log.add_secret(&format_code(&code));
        self.send_tags(tags);
        self.expire_later(self.code_ms + 50);
        let until = local_hhmm(expires_at);
        self.log
            .info(&format!("pairing code created (valid until {until})"));
        Ok(self.describe(&pair_id, &code, expires_at))
    }

    /// One timer per code: drops it from the relay's tags when it expires.
    fn expire_later(&self, ms: u64) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let me = self.me.clone();
        rt.spawn(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            if let Some(me) = me.upgrade() {
                if !lock(&me.st).disposed {
                    me.prune();
                }
            }
        });
    }

    /// The session `/pair` shows: the newest unused code with ≥ 120 s left, else a new one.
    fn page_session(&self, fresh: bool) -> Reply {
        self.prune();
        if !fresh {
            let now = self.now();
            let found = {
                let st = lock(&self.st);
                st.sessions
                    .iter()
                    .rev()
                    .find(|s| !s.used && s.expires_at.saturating_sub(now) >= PAGE_REUSE_MS)
                    .map(|s| (s.pair_id.clone(), s.code.clone(), s.expires_at))
            };
            if let Some((pair_id, code, expires_at)) = found {
                return Ok(self.describe(&pair_id, &code, expires_at));
            }
        }
        self.begin(None)
    }

    /// The `/pair` page (`?new=1` → `new`).
    pub(crate) fn page(&self, new: bool) -> String {
        let session = self.page_session(new).unwrap_or(Value::Null);
        let lan_urls = if self.cfg.routes.wildcard() {
            let ips = crate::sysinfo::os_info().ips;
            self.cfg.routes.lan_urls(&ips)
        } else {
            Vec::new()
        };
        let env = PageEnv {
            legacy_enabled: self.devices.legacy_enabled(),
            lan_urls,
            relay_old: self.cfg.routes.relay_old(),
            now: self.now(),
        };
        pairpage::render(&session, &env)
    }

    /// The pre-auth `pair.exchange` of a socket (m67 §6.6): `peer` gives its `via` and IP.
    pub(crate) async fn exchange(
        &self,
        p: Value,
        peer: &crate::peer::PeerInfo,
        waiting: WaitSink,
    ) -> Result<Value, PairFailure> {
        let (via, ip) = peer_route(peer);
        self.exchange_with(&p, &via, &ip, waiting).await
    }

    /// `pair.exchange` from a socket reached `via` from `ip`.
    pub(crate) async fn exchange_with(
        &self,
        p: &Value,
        via: &str,
        ip: &str,
        waiting: WaitSink,
    ) -> Result<Value, PairFailure> {
        let WaitSink {
            on_waiting,
            is_open,
            closed,
        } = waiting;
        let (request, rx) = self.enqueue(p, via, ip, is_open)?;
        on_waiting(json!({"pc": self.cfg.hostname, "expires": request.expires}));
        let mut line = request.to_json();
        line["t"] = Value::from("pair.request");
        self.line(&line);
        self.local("pair.pending", request.to_json());
        let from = if request.ip.is_empty() {
            String::new()
        } else {
            format!(" from {}", request.ip)
        };
        let Request {
            req,
            name,
            kind,
            via,
            ..
        } = &request;
        self.log.info(&format!(
            "pairing request {req}: {name} ({kind}) via {via}{from}"
        ));
        let mut rx = rx;
        let approval = Duration::from_millis(self.approval_ms);
        tokio::select! {
            answer = &mut rx => return answer.unwrap_or_else(|_| Err(cancelled())),
            () = closed => {
                self.finish(req, Outcome::Cancelled);
            }
            () = tokio::time::sleep(approval) => {
                self.finish(req, Outcome::Expired);
            }
        }
        rx.await.unwrap_or_else(|_| Err(cancelled()))
    }

    /// The synchronous part of an exchange: checks, the code marked used, the request queued.
    fn enqueue(
        &self,
        p: &Value,
        via: &str,
        ip: &str,
        is_open: OpenFn,
    ) -> Result<(Request, oneshot::Receiver<Answer>), PairFailure> {
        if lock(&self.st).disposed {
            return Err(PairFailure::new("E_BUSY", "pairing is not available"));
        }
        let Some(code) = normalize_code(p.get("code")) else {
            let msg = "missing or invalid parameter: code";
            return Err(PairFailure::new("E_BADPARAM", msg));
        };
        let name = clean_device(p.get("name"));
        if name.is_empty() {
            let msg = "missing or invalid parameter: name";
            return Err(PairFailure::new("E_BADPARAM", msg));
        }
        let kind = p
            .get("kind")
            .and_then(Value::as_str)
            .filter(|k| KINDS.contains(k))
            .unwrap_or("browser")
            .to_string();
        // devices before pairing (lock order).
        let full = self.devices.count() >= MAX_DEVICES;
        let random = random_bytes(12).map_err(|e| PairFailure::new("E_BUSY", &e))?;
        let req = format!("r_{}", b64url(&random));
        self.prune();
        let hash = code_hash(&code);
        let now = self.now();
        let (request, rx, tags) = {
            let mut st = lock(&self.st);
            // Compare against every session (no early exit).
            let mut hit = None;
            for (i, s) in st.sessions.iter().enumerate() {
                if ct_eq(&s.hash, &hash) && hit.is_none() {
                    hit = Some(i);
                }
            }
            let Some(hit) = hit else {
                for s in st.sessions.iter_mut() {
                    s.misses += 1;
                }
                let burned = st
                    .sessions
                    .iter()
                    .filter(|s| s.misses >= MAX_MISSES)
                    .count();
                st.prune(now);
                let tags = st.tags_update(now, false);
                drop(st);
                if burned > 0 {
                    self.log.warn(&format!(
                        "{burned} pairing code(s) voided after {MAX_MISSES} wrong codes"
                    ));
                }
                self.send_tags(tags);
                return Err(PairFailure {
                    code: "E_PAIR",
                    message: E_PAIR_WRONG.to_string(),
                    failure: true,
                });
            };
            if st.sessions[hit].used {
                return Err(PairFailure::new("E_PAIR", E_PAIR_USED));
            }
            if st.requests.len() >= MAX_PENDING {
                let msg = "too many pairing requests are waiting: answer them on the PC first";
                return Err(PairFailure::new("E_BUSY", msg));
            }
            if full {
                let msg = format!("too many paired devices ({MAX_DEVICES}): revoke one first");
                return Err(PairFailure::new("E_BUSY", &msg));
            }
            st.sessions[hit].used = true;
            let tags = st.tags_update(now, false);
            let via = if VIAS.contains(&via) { via } else { "direct" };
            // Printable ASCII without spaces (the host drops a `pair.request` line with anything
            // else).
            let ip: String = ip
                .chars()
                .filter(|c| ('\u{21}'..='\u{7e}').contains(c))
                .take(64)
                .collect();
            let request = Request {
                req,
                name,
                kind,
                via: via.to_string(),
                ip,
                expires: now + self.approval_ms,
            };
            let (tx, rx) = oneshot::channel();
            st.requests.push(Waiting {
                request: request.clone(),
                tx,
                is_open,
            });
            (request, rx, tags)
        };
        self.send_tags(tags);
        Ok((request, rx))
    }

    /// The user's answer (`by` is for the log). The first answer wins: `allowed` | `denied`, or
    /// `None` when the request is not waiting (any more).
    pub(crate) fn decide(&self, req: &str, allow: bool, by: &str) -> Option<&'static str> {
        let waiting = lock(&self.st).requests.iter().any(|w| w.request.req == req);
        if !waiting {
            return None;
        }
        let what = if allow { "allow" } else { "deny" };
        self.log
            .info(&format!("pairing request {req}: {what} from {by}"));
        self.finish(req, Outcome::Decided(allow))
    }

    /// Settles a waiting request (once).
    fn finish(&self, req: &str, outcome: Outcome) -> Option<&'static str> {
        let entry = {
            let mut st = lock(&self.st);
            let at = st.requests.iter().position(|w| w.request.req == req)?;
            st.requests.remove(at)
        };
        let Waiting {
            request,
            tx,
            is_open,
        } = entry;
        let (result, answer, ret, device) = match outcome {
            Outcome::Decided(true) if !is_open() => ("cancelled", Err(cancelled()), None, None),
            Outcome::Decided(true) => self.mint(&request),
            Outcome::Decided(false) => {
                let e = PairFailure::new("E_DENIED", E_DENIED_NO);
                ("denied", Err(e), Some("denied"), None)
            }
            Outcome::Expired => {
                let e = PairFailure::new("E_DENIED", E_DENIED_TIMEOUT);
                ("expired", Err(e), None, None)
            }
            Outcome::Cancelled => ("cancelled", Err(cancelled()), None, None),
        };
        self.done(&request, result, device.as_ref());
        if result == "allowed" {
            self.local("devices.changed", json!({}));
        }
        let _ = tx.send(answer);
        ret
    }

    /// An Allow: the device is added and its token handed over once.
    fn mint(&self, r: &Request) -> Minted {
        match self.devices.mint(&r.name, &r.kind, &r.via) {
            Ok((device, token)) => {
                self.log.add_secret(&token);
                let id = device["id"].as_str().unwrap_or_default().to_string();
                let name = device["name"].as_str().unwrap_or_default().to_string();
                let id_set = !self.cfg.machine_id.is_empty();
                let machine = id_set.then(|| self.cfg.machine_id.clone());
                let answer = json!({
                    "deviceId": id, "token": token, "machineId": machine,
                    "name": self.cfg.hostname, "scope": "full", "routes": self.cfg.routes.list(),
                });
                ("allowed", Ok(answer), Some("allowed"), Some((id, name)))
            }
            Err(e) => {
                let req = &r.req;
                let msg = &e.message;
                self.log.error(&format!(
                    "pairing request {req}: cannot add the device: {msg}"
                ));
                let failure = PairFailure {
                    code: e.code.unwrap_or("E_BUSY"),
                    message: e.message,
                    failure: false,
                };
                ("denied", Err(failure), Some("denied"), None)
            }
        }
    }

    /// `pair.done` as managed line and local event, and the log line.
    fn done(&self, r: &Request, result: &str, device: Option<&(String, String)>) {
        let mut line = json!({"t": "pair.done", "req": r.req, "result": result});
        let mut event = json!({"req": r.req, "result": result});
        if let Some((id, _)) = device {
            line["deviceId"] = Value::from(id.as_str());
            event["deviceId"] = Value::from(id.as_str());
        }
        let name = device.map_or(r.name.as_str(), |(_, n)| n.as_str());
        event["name"] = Value::from(name);
        self.line(&line);
        self.local("pair.done", event);
        self.log
            .info(&format!("pairing request {} ({}): {result}", r.req, r.name));
    }

    /// `test.clock` (--test): the clock moved; codes and waiting requests whose time has passed
    /// expire now (the timers do the same in real time).
    pub(crate) fn tick(&self) {
        if lock(&self.st).disposed {
            return;
        }
        self.prune();
        let now = self.now();
        let due: Vec<String> = {
            let st = lock(&self.st);
            st.requests
                .iter()
                .filter(|w| w.request.expires <= now)
                .map(|w| w.request.req.clone())
                .collect()
        };
        for req in due {
            self.finish(&req, Outcome::Expired);
        }
    }

    /// Door stop: waiting requests are cancelled, codes forgotten.
    pub(crate) fn dispose(&self) {
        let reqs: Vec<String> = {
            let mut st = lock(&self.st);
            if st.disposed {
                return;
            }
            st.disposed = true;
            st.requests.iter().map(|w| w.request.req.clone()).collect()
        };
        for req in reqs {
            self.finish(&req, Outcome::Cancelled);
        }
        lock(&self.st).sessions.clear();
    }

    /// `pair.begin`, `pair.approve` (local callers only); `None` for other methods.
    pub(crate) async fn call(&self, m: &str, p: Value, c: &Caller) -> Option<Reply> {
        if !METHODS.contains(&m) {
            return None;
        }
        if !c.local {
            let msg = "only TermPocket on this PC can do that";
            return Some(Err(coded("E_FORBIDDEN", msg)));
        }
        Some(match m {
            "pair.begin" => self.begin(p.get("scope")),
            _ => self.approve(&p, c),
        })
    }

    fn approve(&self, p: &Value, c: &Caller) -> Reply {
        let req = match p.get("req").and_then(Value::as_str) {
            Some(r) if !r.is_empty() && js_len(r) <= 64 => r,
            _ => return Err(coded("E_BADPARAM", "missing or invalid parameter: req")),
        };
        let Some(allow) = p.get("allow").and_then(Value::as_bool) else {
            return Err(coded("E_BADPARAM", "missing or invalid parameter: allow"));
        };
        let by = format!("this PC ({})", c.client);
        match self.decide(req, allow, &by) {
            Some(result) => Ok(json!({ "result": result })),
            None => Err(coded("E_PAIR", E_PAIR_GONE)),
        }
    }
}

fn cancelled() -> PairFailure {
    PairFailure::new("E_DENIED", E_CANCELLED)
}

/// The `via` label and the remote IP of a peer (m67 §6.4).
fn peer_route(peer: &crate::peer::PeerInfo) -> (String, String) {
    (peer.via.to_string(), peer.remote_ip.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Clock, ServeKnobs};
    use crate::routes::Routes;
    use std::sync::atomic::{AtomicBool, Ordering};

    type Lines = Arc<Mutex<Vec<String>>>;
    type Events = Arc<Mutex<Vec<(String, Value)>>>;

    struct Fixture {
        pairing: Arc<Pairing>,
        devices: Arc<Devices>,
        cfg: Arc<RuntimeConfig>,
        lines: Lines,
        events: Events,
        tags: Arc<Mutex<Vec<Vec<String>>>>,
    }

    fn fixture(approval_ms: Option<u64>) -> Fixture {
        let lines: Lines = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&lines);
        let on_line: crate::door::LineFn = Arc::new(move |l: &str| {
            seen.lock().unwrap().push(l.to_string());
        });
        let log = Log::with_debug(Arc::new(|_l: &str| {}), false);
        let clock = Clock::default();
        let cfg = Arc::new(RuntimeConfig {
            config_dir: std::env::temp_dir(),
            config_path: std::env::temp_dir().join("config.json"),
            data_dir: std::env::temp_dir(),
            port: 0,
            host: "127.0.0.1".to_string(),
            token: "t".repeat(43),
            machine_id: "01JABCDEFGHJKMNPQRSTVWXYZ0".to_string(),
            allowed_hosts: Vec::new(),
            user_public_url: None,
            version: "1.0.0".to_string(),
            hostname: "DEV-PC".to_string(),
            user: "you".to_string(),
            platform: "win32",
            knobs: ServeKnobs {
                pair_approval_ms: approval_ms,
                ..ServeKnobs::default()
            },
            routes: Arc::new(Routes::new(
                Some("https://pc.example.com".to_string()),
                "127.0.0.1",
                8765,
            )),
            on_line,
            clock: clock.clone(),
        });
        let devices = Devices::new(None, log.clone(), clock);
        let pairing = Pairing::new(Arc::clone(&cfg), Arc::clone(&devices), log);
        let events: Events = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&events);
        pairing.set_local_events(Some(Arc::new(move |ev: &str, p: Value| {
            seen.lock().unwrap().push((ev.to_string(), p));
        })));
        let tags = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&tags);
        pairing.set_tags_sink(Some(Arc::new(move |t: Vec<String>| {
            seen.lock().unwrap().push(t);
        })));
        Fixture {
            pairing,
            devices,
            cfg,
            lines,
            events,
            tags,
        }
    }

    fn local() -> Caller {
        Caller {
            client: "c1".to_string(),
            local: true,
            device_id: "local".to_string(),
            ..Caller::default()
        }
    }

    type Socket = (WaitSink, Arc<AtomicBool>, oneshot::Sender<()>);

    fn socket() -> Socket {
        let open = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&open);
        let (close_tx, close_rx) = oneshot::channel::<()>();
        let sink = WaitSink {
            on_waiting: Box::new(|_p: Value| {}),
            is_open: Arc::new(move || flag.load(Ordering::SeqCst)),
            closed: Box::pin(async move {
                let _ = close_rx.await;
            }),
        };
        (sink, open, close_tx)
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// agent/test/vectors/pairing-codes.json (m67 §11.2; shared with pairing.test.mjs and
    /// pairing-client.test.mjs).
    #[test]
    fn the_shared_code_vectors() {
        let text = include_str!("../../../agent/test/vectors/pairing-codes.json");
        let v: Value = serde_json::from_str(text).unwrap();
        let cases = &v["cases"];
        let alphabet = std::str::from_utf8(CODE_ALPHABET).unwrap();
        assert_eq!(cases["alphabet"][0]["alphabet"].as_str(), Some(alphabet));
        for c in cases["normalize"].as_array().unwrap() {
            let got = normalize_code(Some(&c["in"]));
            assert_eq!(got.as_deref(), c["out"].as_str(), "{c}");
        }
        for c in cases["format"].as_array().unwrap() {
            let code = c["in"].as_str().unwrap();
            assert_eq!(Some(format_code(code).as_str()), c["out"].as_str(), "{c}");
        }
        for c in cases["tags"].as_array().unwrap() {
            let code = c["code"].as_str().unwrap();
            assert_eq!(Some(pair_tag(code).as_str()), c["tag"].as_str(), "{c}");
        }
    }

    #[test]
    fn codes_normalise_and_tag() {
        let n = |s: &str| normalize_code(Some(&Value::from(s)));
        assert_eq!(n("abcde-fghjk").as_deref(), Some("ABCDEFGHJK"));
        assert_eq!(n(" o1il0 \t 23456 ").as_deref(), Some("0111023456"));
        assert_eq!(n("ABCDE-FGHJU"), None, "U is not in the alphabet");
        assert_eq!(n(&"A".repeat(65)), None);
        assert_eq!(normalize_code(Some(&Value::from(5))), None);
        assert_eq!(format_code("ABCDEFGHJK"), "ABCDE-FGHJK");
        let tag = pair_tag("ABCDEFGHJK");
        assert_eq!(tag.len(), 32);
        assert!(tag
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        let failure = PairFailure::new("E_DENIED", E_DENIED_NO);
        assert_eq!(pair_close(failure.code), (4403, "denied"));
        let other = PairFailure::new("E_BADPARAM", "x");
        assert_eq!(pair_close(other.code), (4401, "bad pairing request"));
    }

    #[test]
    fn begin_page_and_tags() {
        rt().block_on(async {
            let f = fixture(None);
            let r = f
                .pairing
                .call("pair.begin", json!({}), &local())
                .await
                .unwrap();
            let s = r.unwrap();
            let code = s["code"].as_str().unwrap().to_string();
            assert_eq!(code.len(), 11);
            assert!(s["pairId"].as_str().unwrap().starts_with("pp_"));
            assert_eq!(s["name"], "DEV-PC");
            let link = s["link"].as_str().unwrap();
            let want = format!(
                "https://pc.example.com/?m=01JABCDEFGHJKMNPQRSTVWXYZ0#pair={}",
                code.replace('-', "")
            );
            assert_eq!(link, want);
            assert_eq!(f.pairing.tags().len(), 1);
            assert_eq!(f.tags.lock().unwrap().last().unwrap().len(), 1);
            // The page reuses that code (it has 10 min left) unless asked for a new one.
            let page = f.pairing.page(false);
            assert!(page.contains(&code));
            let page = f.pairing.page(true);
            assert!(!page.contains(&code));
            assert_eq!(f.pairing.tags().len(), 2);
            let view = f
                .pairing
                .call("pair.begin", json!({"scope": "view"}), &local())
                .await;
            assert_eq!(view.unwrap().unwrap_err().code, Some("E_BADPARAM"));
            let phone = Caller::default();
            let r = f
                .pairing
                .call("pair.begin", json!({}), &phone)
                .await
                .unwrap();
            assert_eq!(r.unwrap_err().code, Some("E_FORBIDDEN"));
            assert!(f
                .pairing
                .call("pair.other", json!({}), &local())
                .await
                .is_none());
            // Codes expire with the clock.
            f.cfg.clock.advance(CODE_MS);
            f.pairing.tick();
            assert!(f.pairing.tags().is_empty());
        });
    }

    #[test]
    fn exchange_allow_mints_a_device() {
        rt().block_on(async {
            let f = fixture(None);
            let s = f.pairing.call("pair.begin", json!({}), &local()).await;
            let code = s.unwrap().unwrap()["code"].as_str().unwrap().to_lowercase();
            let (sink, _open, _close) = socket();
            let p = json!({"code": code, "name": " Pixel ", "kind": "phone"});
            let pairing = Arc::clone(&f.pairing);
            let task = tokio::spawn(async move {
                pairing
                    .exchange_with(&p, "relay", "203.0.113.9 x", sink)
                    .await
            });
            let req = loop {
                tokio::task::yield_now().await;
                if let Some(r) = f.pairing.pending().first() {
                    break r["req"].as_str().unwrap().to_string();
                }
            };
            assert!(
                f.pairing.tags().is_empty(),
                "a used code is no longer a live tag"
            );
            assert_eq!(f.pairing.decide(&req, true, "host"), Some("allowed"));
            assert_eq!(
                f.pairing.decide(&req, false, "host"),
                None,
                "first answer wins"
            );
            let r = task.await.unwrap().unwrap();
            assert_eq!(r["scope"], "full");
            assert_eq!(r["name"], "DEV-PC");
            let token = r["token"].as_str().unwrap();
            let auth = f.devices.verify(token).unwrap();
            assert_eq!((auth.name.as_str(), auth.kind.as_str()), ("Pixel", "phone"));
            let lines = f.lines.lock().unwrap().clone();
            let request: Value = serde_json::from_str(&lines[0]).unwrap();
            assert_eq!(request["t"], "pair.request");
            assert_eq!(request["ip"], "203.0.113.9x");
            assert_eq!(request["via"], "relay");
            let done: Value = serde_json::from_str(&lines[1]).unwrap();
            assert_eq!(done["result"], "allowed");
            assert_eq!(done["deviceId"], r["deviceId"]);
            let events = f.events.lock().unwrap().clone();
            let names: Vec<&str> = events.iter().map(|(e, _)| e.as_str()).collect();
            assert_eq!(names, ["pair.pending", "pair.done", "devices.changed"]);
            assert_eq!(events[1].1["name"], "Pixel");
            // The code was used once.
            let (sink, _open, _close) = socket();
            let again = json!({"code": code, "name": "Other"});
            let e = f.pairing.exchange_with(&again, "direct", "", sink).await;
            assert_eq!(e.unwrap_err().message, E_PAIR_USED);
        });
    }

    #[test]
    fn wrong_codes_deny_timeout_and_close() {
        rt().block_on(async {
            let f = fixture(Some(60_000));
            let s = f.pairing.call("pair.begin", json!({}), &local()).await;
            let code = s.unwrap().unwrap()["code"].as_str().unwrap().to_string();
            for _ in 0..9 {
                let (sink, _o, _c) = socket();
                let p = json!({"code": "00000-00000", "name": "x"});
                let e = f
                    .pairing
                    .exchange_with(&p, "direct", "", sink)
                    .await
                    .unwrap_err();
                assert!(e.failure);
                assert_eq!(e.message, E_PAIR_WRONG);
            }
            assert_eq!(f.pairing.tags().len(), 1, "9 misses: still live");
            let (sink, _o, _c) = socket();
            let bad = json!({"code": "nope", "name": "x"});
            let e = f
                .pairing
                .exchange_with(&bad, "direct", "", sink)
                .await
                .unwrap_err();
            assert_eq!((e.code, e.failure), ("E_BADPARAM", false));
            // Deny.
            let (sink, _o, _c) = socket();
            let p = json!({"code": code, "name": "Laptop", "kind": "computer"});
            let pairing = Arc::clone(&f.pairing);
            let task = tokio::spawn(async move {
                pairing
                    .exchange_with(&p, "tailscale", "100.1.2.3", sink)
                    .await
            });
            let req = loop {
                tokio::task::yield_now().await;
                if let Some(r) = f.pairing.pending().first() {
                    break r["req"].as_str().unwrap().to_string();
                }
            };
            let (me, deny) = (local(), json!({"req": req, "allow": false}));
            let r = f.pairing.call("pair.approve", deny, &me).await.unwrap();
            assert_eq!(r.unwrap(), json!({"result": "denied"}));
            let e = task.await.unwrap().unwrap_err();
            assert_eq!((e.code, e.message.as_str()), ("E_DENIED", E_DENIED_NO));
            let allow = json!({"req": req, "allow": true});
            let r = f.pairing.call("pair.approve", allow, &me).await.unwrap();
            assert_eq!(r.unwrap_err().message, E_PAIR_GONE);
            // Expiry through the test clock, and a closed socket.
            let s = f.pairing.call("pair.begin", json!({}), &local()).await;
            let code = s.unwrap().unwrap()["code"].as_str().unwrap().to_string();
            let (sink, _o, _c) = socket();
            let p = json!({"code": code, "name": "Tablet"});
            let pairing = Arc::clone(&f.pairing);
            let task =
                tokio::spawn(async move { pairing.exchange_with(&p, "direct", "", sink).await });
            while f.pairing.pending().is_empty() {
                tokio::task::yield_now().await;
            }
            f.cfg.clock.advance(60_000);
            f.pairing.tick();
            let e = task.await.unwrap().unwrap_err();
            assert_eq!(e.message, E_DENIED_TIMEOUT);
            let s = f.pairing.call("pair.begin", json!({}), &local()).await;
            let code = s.unwrap().unwrap()["code"].as_str().unwrap().to_string();
            let (sink, open, close) = socket();
            let p = json!({"code": code, "name": "Tablet"});
            let pairing = Arc::clone(&f.pairing);
            let task =
                tokio::spawn(async move { pairing.exchange_with(&p, "direct", "", sink).await });
            while f.pairing.pending().is_empty() {
                tokio::task::yield_now().await;
            }
            open.store(false, Ordering::SeqCst);
            let _ = close.send(());
            let e = task.await.unwrap().unwrap_err();
            assert_eq!(e.message, E_CANCELLED);
            assert!(f.pairing.pending().is_empty());
            assert_eq!(f.devices.count(), 0);
        });
    }
}
