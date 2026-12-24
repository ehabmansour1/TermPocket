//! Upload/Get transport (m67 §4.6, port of `agent/src/syncNet.js`): the door is the HTTPS client
//! of the relay's `/sync/v1` API for tp-services. It never sees the sync key K or any plaintext
//! (that stays in tp-services); it owns this PC's relay sync credential, `<config>/sync.json`:
//!
//! ```text
//! {v:1, url:"https://pc.example.com", id:"s_…", secret, how:"relay-key"|"enrolled",
//!  enrolled?: {"d_…": machineId}, created?: ["s_…"]}
//! ```
//!
//! * tp-services sends `{"t":"net","id","req"}` on the door link; [`SyncNet::on_net_request`]
//!   checks the allowlist, adds the credential, queues (4 in flight, FIFO, 64 waiting, 60 s from
//!   arrival) and answers `{"op":"net.res",…}` through `to_services`.
//! * Whenever `[state, dev, epoch, limits, push]` changes, `{"op":"sync.net",…}` goes the same way
//!   (and once at start, as the engine did after every `ready`).
//! * `syncnet.*` (`/ws` methods of TermPocket on this PC) are answered by [`SyncNet::call`].
//!
//! Locks: `st` is never held across `.await`, a log line or `to_services`; `save_gate` (taken
//! before `st`) only orders the writes of `sync.json`.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{watch, Semaphore};
use tokio::time::Instant;

use crate::door::{Caller, DoorError, Reply};
use crate::jsonfile::{self, OValue};
use crate::log::Log;
use crate::syncreq::{
    self as req, coded, Answer, HttpReq, Limits, Prepared, BUSY, DEFAULT_LIMITS, NO_SERVER, REFUSED,
};
use crate::util::{lock, random_bytes};

type BoxFut = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
type ToServices = Arc<dyn Fn(&str) + Send + Sync>;

const SYNC_FILE: &str = "sync.json";
/// After a failed registration, ensure() tries again at most this often…
const ENSURE_RETRY: Duration = Duration::from_millis(30_000);
/// …and after a busy answer (relay starting up, rate limit).
const BUSY_RETRY: Duration = Duration::from_millis(2000);
/// A background `/usage` probe after a successful answer while the state is not `ok`.
const REPROBE: Duration = Duration::from_millis(5000);
/// `syncnet.set` checks the new credential with this timeout.
const SET_PROBE_MS: u64 = 5000;
/// While unreachable, ensure() runs again after this delay, doubling up to the maximum.
const UNREACHABLE_RETRY_MS: u64 = 30_000;
const UNREACHABLE_RETRY_MAX_MS: u64 = 300_000;
/// JS `Number.MAX_SAFE_INTEGER`.
const MAX_SAFE: i64 = 9_007_199_254_740_991;

/// The `/ws` methods answered here (server.js:1503-1549).
pub(crate) const METHODS: [&str; 7] = [
    "syncnet.status",
    "syncnet.ensure",
    "syncnet.enroll",
    "syncnet.set",
    "syncnet.forget",
    "syncnet.devices",
    "syncnet.remove",
];

#[derive(Debug, Clone)]
struct Cred {
    url: String,
    id: String,
    secret: String,
    how: &'static str,
}

impl Cred {
    fn auth(&self) -> String {
        format!("TP-Sync {}.{}", self.id, self.secret)
    }
}

#[derive(Debug, Clone)]
struct RelayKey {
    origin: String,
    key: String,
}

struct St {
    cred: Option<Cred>,
    /// Paired device `d_…` → the machineId it enrolled (file order kept).
    enrolled: Vec<(String, String)>,
    /// Relay devices this PC registered for other computers.
    created: Vec<String>,
    /// Enrolments in progress: machineId → the paired device asking (None: this PC).
    enrolling: Vec<(String, Option<String>)>,
    state: &'static str,
    detail: Option<String>,
    dev: String,
    epoch: String,
    limits: Limits,
    used: Value,
    quota: Value,
    relay: Option<RelayKey>,
    relay_up: bool,
    machine: Option<String>,
    name: String,
    retry_ms: u64,
    retry_delay_ms: u64,
    retry_armed: bool,
    retry_gen: u64,
    last_reported: String,
    register_retry_at: Option<Instant>,
    probed_at: Option<Instant>,
    stopped: bool,
}

impl St {
    fn new() -> St {
        St {
            cred: None,
            enrolled: Vec::new(),
            created: Vec::new(),
            enrolling: Vec::new(),
            state: "none",
            detail: None,
            dev: String::new(),
            epoch: String::new(),
            limits: DEFAULT_LIMITS,
            used: Value::Null,
            quota: Value::Null,
            relay: None,
            relay_up: false,
            machine: None,
            name: "PC".to_string(),
            retry_ms: UNREACHABLE_RETRY_MS,
            retry_delay_ms: UNREACHABLE_RETRY_MS,
            retry_armed: false,
            retry_gen: 0,
            last_reported: String::new(),
            register_retry_at: None,
            probed_at: None,
            stopped: false,
        }
    }

    /// relay.json's relay when its key may be used here: only on that relay's own origin.
    fn key_relay(&self) -> Option<RelayKey> {
        let relay = self.relay.as_ref()?;
        match &self.cred {
            Some(c) if c.url != relay.origin => None,
            _ => Some(relay.clone()),
        }
    }

    /// Where requests go: the credential's server, else the relay of relay.json.
    fn base(&self) -> Option<String> {
        match &self.cred {
            Some(c) => Some(c.url.clone()),
            None => self.relay.as_ref().map(|r| r.origin.clone()),
        }
    }

    /// The relay pushes `{t:"sync"}` for this PC's sync server (syncNet.js:339-343).
    fn push_on(&self) -> bool {
        self.relay_up && self.key_relay().is_some()
    }

    /// A credential changed: nothing about the relay is known until `/usage` answers.
    fn cred_changed(&mut self) {
        self.dev.clear();
        self.epoch.clear();
        self.used = Value::Null;
        self.quota = Value::Null;
        self.limits = DEFAULT_LIMITS;
    }

    /// syncNet.js `state()`.
    fn value(&self) -> Value {
        let mut v = json!({
            "state": self.state,
            "url": self.base(),
            "id": self.cred.as_ref().map(|c| c.id.clone()),
            "dev": self.dev,
            "epoch": self.epoch,
            "limits": self.limits.to_json(),
            "used": self.used,
            "quota": self.quota,
            "how": self.cred.as_ref().map(|c| c.how),
            "push": self.push_on(),
        });
        if let (Some(d), Value::Object(m)) = (&self.detail, &mut v) {
            m.insert("detail".to_string(), Value::from(d.clone()));
        }
        v
    }
}

// ---- sync.json --------------------------------------------------------------------------------

/// A credential file as loaded.
#[derive(Debug)]
struct Loaded {
    cred: Cred,
    enrolled: Vec<(String, String)>,
    created: Vec<String>,
}

/// A field of a JSON object (the last one wins, as in `JSON.parse`).
fn field<'a>(o: &'a OValue, key: &str) -> Option<&'a OValue> {
    match o {
        OValue::Obj(fields) => fields.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v),
        _ => None,
    }
}

fn ostr(o: Option<&OValue>) -> Option<&str> {
    match o {
        Some(OValue::Str(s)) => Some(s.as_str()),
        _ => None,
    }
}

/// syncNet.js `load()` checks (:266-291): the credential, or the `secret` of a damaged file (a
/// string, for the redaction) as the error.
fn parse_file(doc: Option<&OValue>) -> Result<Loaded, Option<String>> {
    let Some(j) = doc else {
        return Err(None);
    };
    let damaged = ostr(field(j, "secret")).map(str::to_string);
    let v_ok = matches!(field(j, "v"), Some(OValue::Num(n)) if n.as_f64() == Some(1.0));
    let url = ostr(field(j, "url")).and_then(req::stored_origin);
    let id = ostr(field(j, "id")).filter(|s| req::sync_id_ok(s));
    let secret = ostr(field(j, "secret")).filter(|s| req::sync_secret_ok(s));
    let (true, Some(url), Some(id), Some(secret)) = (v_ok, url, id, secret) else {
        return Err(damaged);
    };
    let how = if ostr(field(j, "how")) == Some("relay-key") {
        "relay-key"
    } else {
        "enrolled"
    };
    let mut enrolled: Vec<(String, String)> = Vec::new();
    if let Some(OValue::Obj(pairs)) = field(j, "enrolled") {
        for (d, m) in pairs {
            let Some(m) = ostr(Some(m)).filter(|m| req::machine_ok(m)) else {
                continue;
            };
            if !req::device_id_ok(d) {
                continue;
            }
            match enrolled.iter_mut().find(|(k, _)| k == d) {
                Some(e) => e.1 = m.to_string(),
                None => enrolled.push((d.clone(), m.to_string())),
            }
        }
    }
    let mut created: Vec<String> = Vec::new();
    if let Some(OValue::Arr(items)) = field(j, "created") {
        for x in items {
            if let Some(s) = ostr(Some(x)).filter(|s| req::sync_id_ok(s)) {
                if !created.iter().any(|c| c == s) {
                    created.push(s.to_string());
                }
            }
        }
    }
    Ok(Loaded {
        cred: Cred {
            url,
            id: id.to_string(),
            secret: secret.to_string(),
            how,
        },
        enrolled,
        created,
    })
}

/// The file `{v, url, id, secret, how, enrolled?, created?}` in this key order (syncNet.js:294-305).
fn file_doc(cred: &Cred, enrolled: &[(String, String)], created: &[String]) -> OValue {
    let s = |x: &str| OValue::Str(x.to_string());
    let mut o: Vec<(String, OValue)> = vec![
        ("v".to_string(), OValue::Num(serde_json::Number::from(1u64))),
        ("url".to_string(), s(&cred.url)),
        ("id".to_string(), s(&cred.id)),
        ("secret".to_string(), s(&cred.secret)),
        ("how".to_string(), s(cred.how)),
    ];
    if !enrolled.is_empty() {
        let pairs = enrolled.iter().map(|(d, m)| (d.clone(), s(m))).collect();
        o.push(("enrolled".to_string(), OValue::Obj(pairs)));
    }
    if !created.is_empty() {
        let items = created.iter().map(|c| s(c)).collect();
        o.push(("created".to_string(), OValue::Arr(items)));
    }
    OValue::Obj(o)
}

/// `err.code || err.message` for an I/O error.
fn io_text(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(n) => format!("{:?} (os error {n})", e.kind()),
        None => e.to_string(),
    }
}

/// JS truthiness of a JSON value.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// A 200 whose JSON is truthy and not `{ok:false}` (syncNet.js `r.json && r.json.ok !== false`).
fn usage_ok(r: &Answer) -> bool {
    r.status == 200
        && truthy(r.json.as_ref())
        && r.json.as_ref().and_then(|j| j.get("ok")) != Some(&Value::Bool(false))
}

/// Why a request got no answer: its error text, else "no answer" (syncNet.js `r.e || 'no answer'`).
fn no_answer(r: &Answer) -> String {
    match r.e.as_deref() {
        Some(e) if !e.is_empty() => e.to_string(),
        _ => "no answer".to_string(),
    }
}

/// The last 6 characters of an id (ASCII ids only).
fn last6(id: &str) -> &str {
    id.get(id.len().saturating_sub(6)..).unwrap_or(id)
}

fn bad_param(name: &str) -> DoorError {
    coded(
        "E_BADPARAM",
        format!("missing or invalid parameter: {name}"),
    )
}

// ---- the transport ----------------------------------------------------------------------------

struct Inner {
    file: PathBuf,
    config_dir: PathBuf,
    log: Log,
    http: Option<reqwest::Client>,
    to_services: ToServices,
    rt: Option<tokio::runtime::Handle>,
    stop_tx: watch::Sender<bool>,
    st: Mutex<St>,
    save_gate: Mutex<()>,
    slots: Arc<Semaphore>,
    /// Services requests accepted and not answered yet (in flight + waiting).
    pending: AtomicUsize,
    max_inflight: usize,
    timeout_ms: u64,
    ensure_gate: tokio::sync::Mutex<()>,
    ensure_runs: AtomicU64,
    probe_gate: tokio::sync::Mutex<()>,
    probe_runs: AtomicU64,
    /// M7: a paired device's stored kind (the door keeps devices.json); M6: the caller's.
    kind_of: Mutex<Option<KindFn>>,
}

/// A paired device's stored kind (M7: the device store).
pub(crate) type KindFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// The door's Upload/Get transport. Dropping it stops it: queued requests answer
/// `engine shutting down`, requests in flight are cancelled, nothing is reported any more.
pub(crate) struct SyncNet {
    inner: Arc<Inner>,
}

impl Drop for SyncNet {
    fn drop(&mut self) {
        self.inner.stop();
    }
}

impl SyncNet {
    /// Loads `sync.json` and reports the state once (`{"op":"sync.net"}` through `to_services`).
    /// Call it inside the door runtime: background work is spawned on the current runtime. `log`
    /// is used as given (pass the `sync`-scoped logger; lines start with `sync: ` as the engine's).
    pub(crate) fn start(
        config_dir: &Path,
        log: Log,
        tls: Arc<rustls::ClientConfig>,
        to_services: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> SyncNet {
        let http = match crate::tls::http_client(&tls) {
            Ok(c) => Some(c),
            Err(e) => {
                log.error(&format!(
                    "sync: no HTTPS client ({e}); Upload/Get cannot reach the relay"
                ));
                None
            }
        };
        let rt = tokio::runtime::Handle::try_current().ok();
        if rt.is_none() {
            log.error("sync: started outside the door runtime; background checks are off");
        }
        let (stop_tx, _) = watch::channel(false);
        let inner = Arc::new(Inner {
            file: config_dir.join(SYNC_FILE),
            config_dir: config_dir.to_path_buf(),
            log,
            http,
            to_services,
            rt,
            stop_tx,
            st: Mutex::new(St::new()),
            save_gate: Mutex::new(()),
            slots: Arc::new(Semaphore::new(req::SYNC_NET_MAX_INFLIGHT)),
            pending: AtomicUsize::new(0),
            max_inflight: req::SYNC_NET_MAX_INFLIGHT,
            timeout_ms: req::SYNC_NET_TIMEOUT_MS,
            ensure_gate: tokio::sync::Mutex::new(()),
            ensure_runs: AtomicU64::new(0),
            probe_gate: tokio::sync::Mutex::new(()),
            probe_runs: AtomicU64::new(0),
            kind_of: Mutex::new(None),
        });
        inner.load();
        inner.report(true);
        SyncNet { inner }
    }

    /// This PC's machineId (registration, "that is this PC") and name (registration).
    pub(crate) fn set_identity(&self, machine_id: &str, name: &str) {
        let name = req::clean_device(Some(&Value::from(name)));
        let mut st = lock(&self.inner.st);
        st.machine = req::machine_ok(machine_id).then(|| machine_id.to_string());
        st.name = if name.is_empty() {
            "PC".to_string()
        } else {
            name
        };
    }

    /// relay.json in use: `(url, key)` with url `wss://…`, or `None`.
    pub(crate) fn set_relay(&self, relay: Option<(String, String)>) {
        let key = relay.and_then(|(url, key)| {
            let origin = req::relay_http_origin(&url)?;
            (!key.is_empty()).then_some(RelayKey { origin, key })
        });
        lock(&self.inner.st).relay = key;
        self.inner.report(false);
    }

    /// relay.json's control socket is up (the relay pushes `{t:"sync"}` on it) or down.
    pub(crate) fn set_push(&self, up: bool) {
        lock(&self.inner.st).relay_up = up;
        self.inner.report(false);
    }

    /// Registers this PC with the relay key, or probes `/usage` (in the background).
    pub(crate) fn ensure(&self, force: bool) {
        let me = Arc::clone(&self.inner);
        self.inner.spawn(Box::pin(async move {
            me.ensure_run(force).await;
        }));
    }

    /// The relay's data epoch as last seen (`None` while unknown).
    pub(crate) fn epoch(&self) -> Option<String> {
        let st = lock(&self.inner.st);
        (!st.epoch.is_empty()).then(|| st.epoch.clone())
    }

    /// `{"t":"net","id","req"}` from tp-services: answered `{"op":"net.res",…}`; never fails.
    pub(crate) fn on_net_request(&self, line: &Value) {
        self.inner.on_net_request(line);
    }

    /// `syncnet.*` for a `/ws` caller; `None` for any other method.
    pub(crate) async fn call(&self, m: &str, p: Value, c: &Caller) -> Option<Reply> {
        if !METHODS.contains(&m) {
            return None;
        }
        let p = if p.is_object() { p } else { json!({}) };
        Some(dispatch(&self.inner, m, &p, c).await)
    }

    /// M7: `syncnet.enroll` from a paired device checks the kind stored in devices.json (the
    /// door's store), not the one its socket declared.
    #[allow(dead_code)] // set by the Serve orchestration (managed.rs)
    pub(crate) fn set_kind_source(&self, f: Option<KindFn>) {
        *lock(&self.inner.kind_of) = f;
    }

    /// `--test-sync-retry-ms N`: the first background re-check while unreachable.
    #[cfg(feature = "test-knobs")]
    pub(crate) fn set_retry_ms(&self, ms: u64) {
        let mut st = lock(&self.inner.st);
        st.retry_ms = ms.max(1);
        st.retry_delay_ms = st.retry_ms;
    }
}

/// The kind of a calling device: the store's (M7), else what the caller declared (M6).
fn device_kind(inner: &Inner, c: &Caller) -> String {
    let source = lock(&inner.kind_of).clone();
    match source {
        Some(f) => f(&c.device_id).unwrap_or_default(),
        None => c.kind.clone(),
    }
}

async fn dispatch(inner: &Arc<Inner>, m: &str, p: &Value, c: &Caller) -> Reply {
    let require_local = || {
        if c.local {
            Ok(())
        } else {
            Err(coded(
                "E_FORBIDDEN",
                "only TermPocket on this PC can do that",
            ))
        }
    };
    match m {
        "syncnet.status" => {
            require_local()?;
            match p.get("probeSize") {
                None | Some(Value::Bool(false)) => Ok(inner.status(None)),
                Some(Value::Bool(true)) => {
                    let probe = inner.probe_size().await;
                    Ok(inner.status(Some(probe)))
                }
                Some(_) => Err(bad_param("probeSize")),
            }
        }
        "syncnet.ensure" => {
            require_local()?;
            inner.ensure_run(true).await;
            Ok(inner.status(None))
        }
        "syncnet.enroll" => {
            let device = if c.local {
                None
            } else if req::device_id_ok(&c.device_id) && device_kind(inner, c) == "computer" {
                Some(c.device_id.clone())
            } else {
                return Err(coded(
                    "E_FORBIDDEN",
                    "only this PC or a paired computer can do that",
                ));
            };
            inner
                .enroll(p.get("machineId"), p.get("name"), device)
                .await
        }
        "syncnet.set" => {
            require_local()?;
            inner
                .set(p.get("url"), p.get("id"), p.get("secret"))
                .await?;
            Ok(inner.status(None))
        }
        "syncnet.forget" => {
            require_local()?;
            inner.forget();
            Ok(json!({"forgot": true}))
        }
        "syncnet.devices" => {
            require_local()?;
            let devices = inner.devices().await?;
            Ok(json!({ "devices": devices }))
        }
        "syncnet.remove" => {
            require_local()?;
            inner.remove(p.get("id")).await?;
            Ok(json!({"removed": true}))
        }
        _ => Err(DoorError {
            code: None,
            message: format!("unknown method: {m}"),
            data: None,
        }),
    }
}

impl Inner {
    fn spawn(&self, f: BoxFut) {
        if let Some(h) = &self.rt {
            drop(h.spawn(f));
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms)
    }

    fn stop(&self) {
        {
            let mut st = lock(&self.st);
            st.stopped = true;
            st.retry_armed = false;
            st.retry_gen += 1;
        }
        self.stop_tx.send_replace(true);
        self.slots.close();
    }

    fn stopped(&self) -> bool {
        lock(&self.st).stopped
    }

    fn cred(&self) -> Option<Cred> {
        lock(&self.st).cred.clone()
    }

    fn state_value(&self) -> Value {
        lock(&self.st).value()
    }

    /// server.js `syncnet.status` result: never the secret; `id6` = the id's last 6 characters.
    fn status(&self, probe: Option<&'static str>) -> Value {
        let st = lock(&self.st);
        let epoch = if st.epoch.is_empty() {
            Value::Null
        } else {
            Value::from(st.epoch.clone())
        };
        let mut out = json!({
            "state": st.state,
            "url": st.base(),
            "id6": st.cred.as_ref().map(|c| last6(&c.id).to_string()),
            "epoch": epoch,
            "limits": st.limits.to_json(),
            "used": st.used,
            "quota": st.quota,
            "how": st.cred.as_ref().map(|c| c.how),
        });
        if let Value::Object(m) = &mut out {
            if let Some(d) = st
                .detail
                .as_ref()
                .filter(|d| st.state != "ok" && !d.is_empty())
            {
                m.insert("detail".to_string(), Value::from(req::cut_utf16(d, 300)));
            }
            if let Some(p) = probe {
                m.insert("probe".to_string(), Value::from(p));
            }
        }
        out
    }

    // ---- sync.json ----------------------------------------------------------------------------

    fn load(&self) {
        if let Err(e) = std::fs::read(&self.file) {
            if e.kind() != std::io::ErrorKind::NotFound {
                self.log.error(&format!(
                    "sync: cannot read {SYNC_FILE} ({}); Upload/Get has no server until it is set up again",
                    io_text(&e)
                ));
            }
            return;
        }
        let doc = jsonfile::read(&self.file).ok().flatten();
        match parse_file(doc.as_ref()) {
            Ok(l) => {
                self.log.add_secret(&l.cred.secret);
                let mut st = lock(&self.st);
                st.cred = Some(l.cred);
                st.enrolled = l.enrolled;
                st.created = l.created;
                st.state = "unreachable";
                st.detail = Some("not checked yet".to_string());
            }
            Err(secret) => {
                // A secret in a damaged file still must not show up in a log line.
                if let Some(s) = secret {
                    self.log.add_secret(&s);
                }
                let aside = self.config_dir.join(format!("{SYNC_FILE}.corrupt"));
                let _ = std::fs::rename(&self.file, aside);
                self.log.error(&format!(
                    "sync: {SYNC_FILE} is damaged; moved aside as {SYNC_FILE}.corrupt (Upload/Get needs its server set up again)"
                ));
            }
        }
    }

    fn save(&self) {
        let _order = lock(&self.save_gate);
        let doc = {
            let st = lock(&self.st);
            st.cred
                .as_ref()
                .map(|c| file_doc(c, &st.enrolled, &st.created))
        };
        let Some(doc) = doc else {
            return;
        };
        let written = std::fs::create_dir_all(&self.config_dir)
            .map_err(|e| io_text(&e))
            .and_then(|()| jsonfile::write_atomic(&self.file, &doc));
        if let Err(e) = written {
            self.log
                .error(&format!("sync: cannot write {SYNC_FILE}: {e}"));
        }
    }

    // ---- state --------------------------------------------------------------------------------

    /// `{"op":"sync.net"}` when `[state, dev, epoch, limits, push]` changed (or `force`).
    fn report(&self, force: bool) {
        let line = {
            let mut st = lock(&self.st);
            if st.stopped {
                return;
            }
            let push = st.push_on();
            let key = format!(
                "{}|{}|{}|{:?}|{}",
                st.state, st.dev, st.epoch, st.limits, push
            );
            if !force && key == st.last_reported {
                return;
            }
            st.last_reported = key;
            json!({
                "op": "sync.net",
                "state": st.state,
                "dev": st.dev,
                "epoch": st.epoch,
                "limits": st.limits.to_json(),
                "push": push,
            })
            .to_string()
        };
        (self.to_services)(&line);
    }

    fn set_state(self: &Arc<Self>, next: &'static str, why: Option<String>) {
        let changed = {
            let mut st = lock(&self.st);
            let changed = st.state != next;
            st.state = next;
            st.detail = why.clone();
            if next != "ok" {
                st.dev.clear();
            }
            changed
        };
        if changed {
            let why = why.map(|w| format!(" ({w})")).unwrap_or_default();
            self.log.info(&format!("sync: server {next}{why}"));
        }
        if next == "unreachable" {
            self.schedule_retry();
        } else {
            self.stop_retry();
        }
        self.report(false);
    }

    fn stop_retry(&self) {
        let mut st = lock(&self.st);
        st.retry_armed = false;
        st.retry_gen += 1;
        st.retry_delay_ms = st.retry_ms;
    }

    /// Unreachable: check again later (backoff), so the state returns to `ok` by itself.
    fn schedule_retry(self: &Arc<Self>) {
        let plan = {
            let mut st = lock(&self.st);
            if st.stopped || st.retry_armed || (st.cred.is_none() && st.relay.is_none()) {
                None
            } else {
                let ms = st.retry_delay_ms;
                st.retry_delay_ms = (ms * 2).min(st.retry_ms.max(UNREACHABLE_RETRY_MAX_MS));
                st.retry_armed = true;
                Some((ms, st.retry_gen))
            }
        };
        let Some((ms, gen)) = plan else {
            return;
        };
        let me = Arc::clone(self);
        self.spawn(Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            let go = {
                let mut st = lock(&me.st);
                if st.retry_gen != gen || !st.retry_armed {
                    false
                } else {
                    st.retry_armed = false;
                    !st.stopped && st.state == "unreachable"
                }
            };
            if go {
                me.ensure_run(true).await;
            }
        }));
    }

    fn apply_usage(self: &Arc<Self>, json: &Value) -> bool {
        if !json.is_object() {
            return false;
        }
        {
            let mut st = lock(&self.st);
            if let Some(e) = req::str_field(json, "epoch").filter(|e| req::epoch_ok(e)) {
                st.epoch = e.to_string();
            }
            st.limits = Limits::clean(json.get("limits"));
            st.used = req::finite_or_null(json.get("used"));
            st.quota = req::finite_or_null(json.get("quota"));
            st.dev = st.cred.as_ref().map(|c| c.id.clone()).unwrap_or_default();
            st.probed_at = Some(Instant::now());
        }
        self.set_state("ok", None);
        true
    }

    /// The effect of a relay answer to a request made with this PC's own credential.
    fn note_answer(self: &Arc<Self>, r: &Answer, p: &str) {
        let state = lock(&self.st).state;
        if r.status == 0 {
            if r.network && state == "ok" {
                self.set_state("unreachable", Some(no_answer(r)));
            }
            return;
        }
        if r.status == 401 {
            return self.set_state("revoked", Some("HTTP 401".to_string()));
        }
        if r.is_old_relay() && !p.starts_with("/sync/v1/obj/") {
            return self.set_state("old", Some(format!("HTTP {}", r.status)));
        }
        if r.is_sync_off() {
            return self.set_state("off", Some("turned off on the relay".to_string()));
        }
        if p == "/sync/v1/usage" && usage_ok(r) {
            if let Some(j) = &r.json {
                self.apply_usage(j);
            }
            return;
        }
        if state != "ok" && (200..500).contains(&r.status) && r.status != 429 {
            self.reprobe();
        }
    }

    fn reprobe(self: &Arc<Self>) {
        let busy = self.probe_gate.try_lock().is_err();
        let recent = lock(&self.st)
            .probed_at
            .is_some_and(|t| t.elapsed() < REPROBE);
        if busy || recent || self.stopped() {
            return;
        }
        let me = Arc::clone(self);
        let ms = self.timeout_ms;
        self.spawn(Box::pin(async move {
            me.probe(ms).await;
        }));
    }

    // ---- HTTP ---------------------------------------------------------------------------------

    async fn http(&self, r: HttpReq<'_>) -> Answer {
        let label = format!("{} {}", r.method, req::short_path(r.path));
        let t0 = Instant::now();
        let a = req::send(self.http.as_ref(), r, self.stop_tx.subscribe()).await;
        self.log.debug(&format!(
            "sync: {label} {} {}ms",
            a.status,
            t0.elapsed().as_millis()
        ));
        a
    }

    // ---- registration and probes --------------------------------------------------------------

    /// GET `/usage` with this PC's credential; updates the state (one at a time).
    async fn probe(self: &Arc<Self>, ms: u64) {
        let ticket = self.probe_runs.load(Ordering::SeqCst);
        let _gate = self.probe_gate.lock().await;
        if self.probe_runs.load(Ordering::SeqCst) != ticket {
            return;
        }
        if let Some(cred) = self.cred() {
            let auth = cred.auth();
            let r = self
                .http(HttpReq {
                    method: "GET",
                    origin: &cred.url,
                    path: "/sync/v1/usage",
                    search: "",
                    body: None,
                    content_type: None,
                    auth: &auth,
                    timeout: Duration::from_millis(ms),
                })
                .await;
            lock(&self.st).probed_at = Some(Instant::now());
            let state = lock(&self.st).state;
            if r.status == 0 && r.code.is_none() {
                if state != "revoked" {
                    self.set_state("unreachable", Some(no_answer(&r)));
                }
            } else if usage_ok(&r) {
                if let Some(j) = &r.json {
                    self.apply_usage(j);
                }
            } else if r.status == 429 || (r.status == 503 && !r.is_sync_off()) {
                self.set_state("unreachable", Some(BUSY.to_string()));
            } else {
                self.note_answer(&r, "/sync/v1/usage");
                if lock(&self.st).state == "ok" && r.status != 200 {
                    self.set_state("unreachable", Some(format!("HTTP {}", r.status)));
                }
            }
        }
        self.probe_runs.fetch_add(1, Ordering::SeqCst);
    }

    /// POST `/sync/v1/devices` with the relay key for this PC itself (syncNet.js:564-592).
    async fn register(self: &Arc<Self>, relay: RelayKey) {
        let (machine, name) = {
            let st = lock(&self.st);
            (st.machine.clone(), st.name.clone())
        };
        let Some(machine) = machine else {
            self.set_state("none", Some("this PC has no machine id".to_string()));
            return;
        };
        let body = json!({"machineId": machine, "name": name})
            .to_string()
            .into_bytes();
        let auth = format!("Bearer {}", relay.key);
        let r = self
            .http(HttpReq {
                method: "POST",
                origin: &relay.origin,
                path: "/sync/v1/devices",
                search: "",
                body: Some(body),
                content_type: Some("application/json"),
                auth: &auth,
                timeout: self.timeout(),
            })
            .await;
        let j = r.json.clone().unwrap_or(Value::Null);
        let id = req::str_field(&j, "id").filter(|s| req::sync_id_ok(s));
        let secret = req::str_field(&j, "secret").filter(|s| req::sync_secret_ok(s));
        if let (true, Some(id), Some(secret)) = (r.status == 201 || r.status == 200, id, secret) {
            self.log.add_secret(secret);
            {
                let mut st = lock(&self.st);
                st.cred = Some(Cred {
                    url: relay.origin.clone(),
                    id: id.to_string(),
                    secret: secret.to_string(),
                    how: "relay-key",
                });
                st.cred_changed();
                if let Some(e) = req::str_field(&j, "epoch").filter(|e| req::epoch_ok(e)) {
                    st.epoch = e.to_string();
                }
                st.register_retry_at = None;
            }
            self.save();
            self.log.info(&format!(
                "sync: registered this PC on the relay (device …{})",
                last6(id)
            ));
            self.probe(self.timeout_ms).await;
            return;
        }
        // A busy relay (starting, rate limit) is asked again soon; anything else every 30 s.
        let busy = r.status == 429 || (r.status == 503 && !r.is_sync_off());
        let wait = if busy { BUSY_RETRY } else { ENSURE_RETRY };
        lock(&self.st).register_retry_at = Some(Instant::now() + wait);
        if r.status == 0 {
            self.set_state("unreachable", Some(no_answer(&r)));
        } else if r.is_old_relay() {
            self.set_state("old", Some(format!("HTTP {}", r.status)));
        } else if r.is_sync_off() {
            self.set_state("off", Some("turned off on the relay".to_string()));
        } else if r.status == 401 {
            let why = "the relay refused the relay key (HTTP 401)".to_string();
            self.set_state("none", Some(why));
        } else if r.status == 429 || r.status == 503 {
            self.set_state("unreachable", Some(BUSY.to_string()));
        } else {
            let why = match req::str_field(&j, "e").filter(|e| !e.is_empty()) {
                Some(e) => req::cut_utf16(e, 200),
                None => format!("HTTP {}", r.status),
            };
            self.set_state("unreachable", Some(why));
        }
    }

    /// Registers this PC with the relay key when relay.json exists and there is no credential (or
    /// one made with the key for another relay), else probes `/usage`. One run at a time; a caller
    /// that waited for a run gets that run's result. Returns `state()`.
    async fn ensure_run(self: &Arc<Self>, force: bool) -> Value {
        if self.stopped() {
            return self.state_value();
        }
        let ticket = self.ensure_runs.load(Ordering::SeqCst);
        let _gate = self.ensure_gate.lock().await;
        if self.ensure_runs.load(Ordering::SeqCst) != ticket {
            return self.state_value();
        }
        let (relay, cred, retry_at) = {
            let st = lock(&self.st);
            (st.relay.clone(), st.cred.clone(), st.register_retry_at)
        };
        let stale = match (&cred, &relay) {
            (Some(c), Some(r)) => c.how == "relay-key" && c.url != r.origin,
            _ => false,
        };
        match (relay, cred) {
            (Some(relay), cred) if cred.is_none() || stale => {
                let waiting = retry_at.is_some_and(|t| Instant::now() < t);
                if force || !waiting {
                    self.register(relay).await;
                }
            }
            (_, None) => self.set_state("none", None),
            (_, Some(_)) => self.probe(self.timeout_ms).await,
        }
        self.ensure_runs.fetch_add(1, Ordering::SeqCst);
        self.state_value()
    }

    // ---- services requests --------------------------------------------------------------------

    fn answer(&self, id: &Value, a: &Answer) {
        let mut m = serde_json::Map::new();
        m.insert("op".to_string(), Value::from("net.res"));
        m.insert("id".to_string(), id.clone());
        m.extend(a.wire());
        (self.to_services)(&Value::Object(m).to_string());
    }

    fn on_net_request(self: &Arc<Self>, line: &Value) {
        // Number.isSafeInteger(msg.id): other ids are ignored.
        let Some(id) = line
            .get("id")
            .filter(|v| {
                v.as_i64()
                    .is_some_and(|n| (-MAX_SAFE..=MAX_SAFE).contains(&n))
            })
            .cloned()
        else {
            return;
        };
        if self.stopped() {
            return self.answer(&id, &Answer::fail("engine shutting down"));
        }
        let prep = match req::prepare(line.get("req")) {
            Ok(p) => p,
            Err(a) => return self.answer(&id, &a),
        };
        // At most MAX_QUEUE waiting behind the requests in flight (syncNet.js:715).
        // fetch_update is try_update on the newest Rust only; keep the name every toolchain has.
        #[allow(deprecated)]
        let accepted = self
            .pending
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n.saturating_sub(self.max_inflight) < req::MAX_QUEUE).then_some(n + 1)
            })
            .is_ok();
        if !accepted {
            return self.answer(&id, &Answer::fail("too many requests"));
        }
        let arrived = Instant::now();
        let me = Arc::clone(self);
        self.spawn(Box::pin(async move {
            let deadline = arrived + me.timeout();
            let slot =
                tokio::time::timeout_at(deadline, Arc::clone(&me.slots).acquire_owned()).await;
            let a = match slot {
                // Still queued at the deadline: answered without being sent.
                Err(_) => Answer::fail("timeout"),
                Ok(Err(_)) => Answer::fail("engine shutting down"),
                Ok(Ok(permit)) => {
                    let a = if Instant::now() >= deadline {
                        Answer::fail("timeout")
                    } else {
                        me.run(&prep, deadline).await
                    };
                    drop(permit);
                    a
                }
            };
            me.pending.fetch_sub(1, Ordering::SeqCst);
            me.answer(&id, &a);
        }));
    }

    /// Sends one services request; `deadline` = its arrival + the timeout.
    async fn run(self: &Arc<Self>, prep: &Prepared, deadline: Instant) -> Answer {
        if self.cred().is_none() {
            self.ensure_run(false).await;
        }
        let Some(cred) = self.cred() else {
            return Answer::nocred();
        };
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Answer::fail("timeout");
        }
        let auth = cred.auth();
        let r = self
            .http(HttpReq {
                method: &prep.method,
                origin: &cred.url,
                path: &prep.path,
                search: &prep.search,
                body: prep.body.clone(),
                content_type: prep.content_type,
                auth: &auth,
                timeout: left,
            })
            .await;
        self.note_answer(&r, &prep.path);
        r
    }

    // ---- engine-owned operations (syncnet.*) --------------------------------------------------

    /// The credential to act with: this PC's own, else the relay key (auth, url, own credential).
    async fn acting_auth(self: &Arc<Self>) -> Result<(String, String, bool), DoorError> {
        if self.cred().is_none() {
            self.ensure_run(false).await;
        }
        let (cred, relay) = {
            let st = lock(&self.st);
            (st.cred.clone(), st.key_relay())
        };
        if let Some(c) = cred {
            return Ok((c.auth(), c.url, true));
        }
        if let Some(r) = relay {
            return Ok((format!("Bearer {}", r.key), r.origin, false));
        }
        Err(coded("E_SYNC_NOSERVER", NO_SERVER))
    }

    /// Registers ANOTHER computer on the relay (syncNet.js:746-783, RV5 binding).
    async fn enroll(
        self: &Arc<Self>,
        m: Option<&Value>,
        name: Option<&Value>,
        device: Option<String>,
    ) -> Reply {
        let Some(m) = m.and_then(Value::as_str).filter(|m| req::machine_ok(m)) else {
            return Err(bad_param("machineId"));
        };
        let nm = req::clean_device(name);
        if nm.is_empty() {
            return Err(bad_param("name"));
        }
        let d = device.filter(|d| req::device_id_ok(d));
        {
            let mut st = lock(&self.st);
            if st.machine.as_deref() == Some(m) {
                return Err(coded("E_FORBIDDEN", "that is this PC"));
            }
            if let Some(d) = &d {
                let taken = st
                    .enrolled
                    .iter()
                    .any(|(other, mid)| (other == d && mid != m) || (other != d && mid == m));
                if taken {
                    return Err(coded(
                        "E_FORBIDDEN",
                        "that computer is already set up for Upload/Get",
                    ));
                }
            }
            // One enrolment per machineId and per paired device at a time.
            let busy = st
                .enrolling
                .iter()
                .any(|(mid, by)| mid == m || (d.is_some() && by.as_deref() == d.as_deref()));
            if busy {
                return Err(coded(
                    "E_BUSY",
                    "that computer is being set up for Upload/Get: try again in a moment",
                ));
            }
            st.enrolling.push((m.to_string(), d.clone()));
        }
        let out = self.enroll_run(m, &nm, d.as_deref()).await;
        lock(&self.st).enrolling.retain(|(mid, _)| mid != m);
        out
    }

    async fn enroll_run(self: &Arc<Self>, m: &str, nm: &str, d: Option<&str>) -> Reply {
        let (auth, url, own) = self.acting_auth().await?;
        let body = json!({"machineId": m, "name": nm}).to_string().into_bytes();
        let r = self
            .http(HttpReq {
                method: "POST",
                origin: &url,
                path: "/sync/v1/devices",
                search: "",
                body: Some(body),
                content_type: Some("application/json"),
                auth: &auth,
                timeout: self.timeout(),
            })
            .await;
        if own {
            self.note_answer(&r, "/sync/v1/devices");
        }
        let j = r.json.clone().unwrap_or(Value::Null);
        let not_refused = j.get("ok") != Some(&Value::Bool(false));
        let id = req::str_field(&j, "id").filter(|s| req::sync_id_ok(s));
        let secret = req::str_field(&j, "secret").filter(|s| req::sync_secret_ok(s));
        let ok = (r.status == 201 || r.status == 200) && j.is_object() && not_refused;
        let (true, Some(id), Some(secret)) = (ok, id, secret) else {
            return Err(req::relay_error(&r));
        };
        self.log.add_secret(secret);
        let epoch = {
            let mut st = lock(&self.st);
            if let Some(d) = d {
                match st.enrolled.iter_mut().find(|(k, _)| k == d) {
                    Some(e) => e.1 = m.to_string(),
                    None => st.enrolled.push((d.to_string(), m.to_string())),
                }
            }
            if !st.created.iter().any(|c| c == id) {
                st.created.push(id.to_string());
            }
            match req::str_field(&j, "epoch").filter(|e| req::epoch_ok(e)) {
                Some(e) => Value::from(e),
                None if !st.epoch.is_empty() => Value::from(st.epoch.clone()),
                None => Value::Null,
            }
        };
        self.save();
        self.log.info(&format!("sync device created for {nm}"));
        Ok(json!({"url": url, "id": id, "secret": secret, "epoch": epoch}))
    }

    /// Uses a credential made for this computer by a paired PC (syncNet.js:786-804).
    async fn set(
        self: &Arc<Self>,
        url: Option<&Value>,
        id: Option<&Value>,
        secret: Option<&Value>,
    ) -> Result<(), DoorError> {
        let Some(origin) = url.and_then(Value::as_str).and_then(req::sync_base_url) else {
            return Err(bad_param("url"));
        };
        let Some(id) = id.and_then(Value::as_str).filter(|s| req::sync_id_ok(s)) else {
            return Err(bad_param("id"));
        };
        let Some(secret) = secret
            .and_then(Value::as_str)
            .filter(|s| req::sync_secret_ok(s))
        else {
            return Err(bad_param("secret"));
        };
        self.log.add_secret(secret);
        let auth = format!("TP-Sync {id}.{secret}");
        let r = self
            .http(HttpReq {
                method: "GET",
                origin: &origin,
                path: "/sync/v1/usage",
                search: "",
                body: None,
                content_type: None,
                auth: &auth,
                timeout: Duration::from_millis(SET_PROBE_MS),
            })
            .await;
        if r.status == 401 {
            return Err(coded("E_SYNC_OFFLINE", REFUSED));
        }
        {
            let mut st = lock(&self.st);
            st.cred = Some(Cred {
                url: origin,
                id: id.to_string(),
                secret: secret.to_string(),
                how: "enrolled",
            });
            st.cred_changed();
        }
        self.save();
        self.log.info(&format!(
            "sync: this computer now uses the sync device …{}",
            last6(id)
        ));
        if usage_ok(&r) {
            if let Some(j) = &r.json {
                self.apply_usage(j);
            }
        } else if r.status == 0 {
            self.set_state("unreachable", Some(no_answer(&r)));
        } else if r.is_old_relay() {
            self.set_state("old", Some(format!("HTTP {}", r.status)));
        } else if r.is_sync_off() {
            self.set_state("off", Some("turned off on the relay".to_string()));
        } else if r.status == 429 || r.status == 503 {
            self.set_state("unreachable", Some(BUSY.to_string()));
        } else {
            self.set_state("unreachable", Some(format!("HTTP {}", r.status)));
        }
        Ok(())
    }

    /// Drops the credential (sync.json → sync.json.removed).
    fn forget(self: &Arc<Self>) {
        let aside = self.config_dir.join(format!("{SYNC_FILE}.removed"));
        if let Err(e) = std::fs::rename(&self.file, aside) {
            if e.kind() != std::io::ErrorKind::NotFound {
                self.log.warn(&format!(
                    "sync: cannot move {SYNC_FILE} aside: {}",
                    io_text(&e)
                ));
            }
        }
        let had = {
            let mut st = lock(&self.st);
            let had = st.cred.take().is_some();
            st.cred_changed();
            st.register_retry_at = None;
            had
        };
        if had {
            self.log.info("sync: this computer forgot its sync device");
        }
        self.set_state("none", None);
    }

    /// The relay's sync devices, each marked `you` and `removable` (syncNet.js:825-847).
    async fn devices(self: &Arc<Self>) -> Result<Value, DoorError> {
        let (auth, url, own) = self.acting_auth().await?;
        let r = self
            .http(HttpReq {
                method: "GET",
                origin: &url,
                path: "/sync/v1/devices",
                search: "",
                body: None,
                content_type: None,
                auth: &auth,
                timeout: self.timeout(),
            })
            .await;
        if own {
            self.note_answer(&r, "/sync/v1/devices");
        }
        let list = r
            .json
            .as_ref()
            .and_then(|j| j.get("devices"))
            .and_then(Value::as_array)
            .filter(|_| r.status == 200);
        let Some(list) = list else {
            return Err(req::relay_error(&r));
        };
        let (key, cred, created) = {
            let st = lock(&self.st);
            (
                st.key_relay().is_some(),
                st.cred.clone(),
                st.created.clone(),
            )
        };
        let mut out: Vec<Value> = Vec::new();
        for d in list {
            let Some(id) = d
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| req::sync_id_ok(s))
            else {
                continue;
            };
            let mine = cred.as_ref().is_some_and(|c| c.id == id);
            let by_me = cred.as_ref().is_some_and(|c| {
                created.iter().any(|x| x == id)
                    || req::str_field(d, "createdBy") == Some(c.id.as_str())
            });
            let name = req::clean_device(d.get("name"));
            let name = if name.is_empty() {
                Value::Null
            } else {
                Value::from(name)
            };
            out.push(json!({
                "id": id,
                "machineId": req::str_field(d, "machineId").filter(|m| req::machine_ok(m)),
                "name": name,
                "kid": req::str_field(d, "kid").filter(|k| req::epoch_ok(k)),
                "createdAt": req::finite_or_null(d.get("createdAt")),
                "lastSeen": req::finite_or_null(d.get("lastSeen")),
                "you": mine,
                "removable": key || mine || by_me,
            }));
        }
        Ok(Value::Array(out))
    }

    /// DELETE `/sync/v1/devices/:id`: immediate on the relay (syncNet.js:850-870).
    async fn remove(self: &Arc<Self>, id: Option<&Value>) -> Result<(), DoorError> {
        let Some(id) = id.and_then(Value::as_str).filter(|s| req::sync_id_ok(s)) else {
            return Err(bad_param("id"));
        };
        let (relay, cred) = {
            let st = lock(&self.st);
            (st.key_relay(), st.cred.clone())
        };
        let own_id = cred.as_ref().is_some_and(|c| c.id == id);
        let (auth, url, device) = match (relay, cred) {
            (Some(r), _) if !own_id => (format!("Bearer {}", r.key), r.origin, false),
            (_, Some(c)) => (c.auth(), c.url, true),
            _ => return Err(coded("E_SYNC_NOSERVER", NO_SERVER)),
        };
        let path = format!("/sync/v1/devices/{id}");
        let r = self
            .http(HttpReq {
                method: "DELETE",
                origin: &url,
                path: &path,
                search: "",
                body: None,
                content_type: None,
                auth: &auth,
                timeout: self.timeout(),
            })
            .await;
        if device && !own_id {
            self.note_answer(&r, "/sync/v1/devices");
        }
        if (200..300).contains(&r.status) {
            lock(&self.st).created.retain(|x| x != id);
            self.log
                .info(&format!("sync: removed the sync device …{}", last6(id)));
            if own_id {
                self.forget();
            } else {
                self.save();
            }
            return Ok(());
        }
        if r.status == 403 {
            return Err(coded(
                "E_FORBIDDEN",
                "remove it on the PC that has your relay key",
            ));
        }
        if r.status == 404 && r.is_relay_code() {
            return Err(coded("E_NOTFOUND", "unknown sync device: refresh the list"));
        }
        Err(req::relay_error(&r))
    }

    /// "Test upload size": PUT one object of `limits.obj` random bytes under a random id.
    async fn probe_size(self: &Arc<Self>) -> &'static str {
        if self.cred().is_none() {
            self.ensure_run(false).await;
        }
        let Some(cred) = self.cred() else {
            return "failed";
        };
        let obj = lock(&self.st).limits.obj;
        let size = if (65_536..=DEFAULT_LIMITS.obj).contains(&obj) {
            obj
        } else {
            DEFAULT_LIMITS.obj
        };
        let (Ok(id), Ok(body)) = (random_bytes(32), random_bytes(size as usize)) else {
            return "failed";
        };
        let path = format!("/sync/v1/obj/{}", req::hex(&id));
        let auth = cred.auth();
        let r = self
            .http(HttpReq {
                method: "PUT",
                origin: &cred.url,
                path: &path,
                search: "",
                body: Some(body),
                content_type: Some("application/octet-stream"),
                auth: &auth,
                timeout: self.timeout(),
            })
            .await;
        if r.status == 201 || r.status == 200 {
            return "ok";
        }
        if r.status == 413 || (r.status == 0 && r.network && r.reset) {
            return "too-big";
        }
        self.note_answer(&r, "/sync/v1/obj/");
        "failed"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(fields: Vec<(&str, OValue)>) -> OValue {
        OValue::Obj(
            fields
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
        )
    }

    fn s(x: &str) -> OValue {
        OValue::Str(x.to_string())
    }

    fn one() -> OValue {
        OValue::Num(serde_json::Number::from(1u64))
    }

    const ID: &str = "s_0123456789abcdef01234567";

    fn secret() -> String {
        "S".repeat(43)
    }

    #[test]
    fn a_node_written_file_loads() {
        let doc = obj(vec![
            ("v", one()),
            ("url", s("https://pc.example.com")),
            ("id", s(ID)),
            ("secret", s(&secret())),
            ("how", s("relay-key")),
            (
                "enrolled",
                obj(vec![
                    (
                        "d_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                        s("01CONFORMANCE000000000000B"),
                    ),
                    ("bad", s("01CONFORMANCE000000000000C")),
                ]),
            ),
            ("created", OValue::Arr(vec![s(ID), s(ID), s("nope")])),
        ]);
        let l = parse_file(Some(&doc)).unwrap_or_else(|_| panic!("valid file"));
        assert_eq!(l.cred.url, "https://pc.example.com");
        assert_eq!(l.cred.how, "relay-key");
        assert_eq!(l.enrolled.len(), 1);
        assert_eq!(l.created, vec![ID.to_string()]);
        // Written back in the engine's key order.
        let text = jsonfile::to_text(&file_doc(&l.cred, &l.enrolled, &l.created));
        let order = [
            "\"v\"",
            "\"url\"",
            "\"id\"",
            "\"secret\"",
            "\"how\"",
            "\"enrolled\"",
            "\"created\"",
        ];
        let keys: Vec<usize> = order
            .iter()
            .map(|k| text.find(k).unwrap_or(usize::MAX))
            .collect();
        assert!(keys.windows(2).all(|w| w[0] < w[1]), "{text}");
    }

    #[test]
    fn damaged_files_hand_back_their_secret() {
        let bad_v = obj(vec![("v", s("1")), ("secret", s("a-secret-in-a-bad-file"))]);
        assert_eq!(
            parse_file(Some(&bad_v)).err(),
            Some(Some("a-secret-in-a-bad-file".to_string()))
        );
        assert_eq!(parse_file(None).err(), Some(None));
        let bad_url = obj(vec![
            ("v", one()),
            ("url", s("ftp://x")),
            ("id", s(ID)),
            ("secret", s(&secret())),
        ]);
        assert!(parse_file(Some(&bad_url)).is_err());
        let enrolled_how = obj(vec![
            ("v", one()),
            ("url", s("http://127.0.0.1:9")),
            ("id", s(ID)),
            ("secret", s(&secret())),
            ("how", s("other")),
        ]);
        let l = parse_file(Some(&enrolled_how)).unwrap_or_else(|_| panic!("valid file"));
        assert_eq!(l.cred.how, "enrolled");
    }

    #[test]
    fn push_and_key_relay_follow_the_origin() {
        let mut st = St::new();
        st.relay = Some(RelayKey {
            origin: "https://pc.example.com".to_string(),
            key: "k".repeat(40),
        });
        st.relay_up = true;
        assert!(st.push_on());
        st.cred = Some(Cred {
            url: "https://other.example.com".to_string(),
            id: ID.to_string(),
            secret: secret(),
            how: "enrolled",
        });
        // The relay key never goes to a server the credential was enrolled on elsewhere.
        assert!(st.key_relay().is_none());
        assert!(!st.push_on());
        assert_eq!(st.base().as_deref(), Some("https://other.example.com"));
        let v = st.value();
        assert_eq!(v["how"], "enrolled");
        assert!(v.get("secret").is_none());
    }

    #[test]
    fn small_helpers() {
        assert_eq!(last6(ID), "234567");
        assert!(truthy(Some(&json!({}))));
        assert!(!truthy(Some(&json!(0))));
        let ok = Answer {
            status: 200,
            json: Some(json!({"ok": false})),
            ..Answer::default()
        };
        assert!(!usage_ok(&ok));
    }
}
