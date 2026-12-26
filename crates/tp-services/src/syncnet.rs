//! The net bridge (M4 §4.6): tp-services asks the engine to make allowlisted HTTPS requests to
//! the relay's `/sync/v1` (`{"t":"net",…}` on the door's link) and waits for `{"op":"net.res"}`.
//! The engine (tp-door) adds the relay credential itself: tp-services never sees it, and the
//! engine never sees K.
//!
//! Also here: the engine's `sync.net` reports (relay state, this device's id, epoch, limits)
//! and the typed relay calls with their HTTP status → `SvcError` mapping (§4.2).

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc};
use std::time::Duration;

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedSender;

use crate::error::SvcError;
use crate::svccore::{to_line, Core};
use crate::syncfmt::{Sealed, VAULT_BODY_MAX};
use crate::util::{hex, is_lower_hex, lock, sha256, str_of};

/// tp-services waits this long for each answer (the engine gives up at 60 s).
pub(crate) const NET_WAIT_MS: u64 = 65_000;
/// A busy relay (503) is retried this many times, this far apart.
const BUSY_RETRIES: u32 = 3;
const BUSY_WAIT: Duration = Duration::from_secs(2);
const MIB: u64 = 1_048_576;

/// The relay's limits, clamped to the documented ranges (they are unauthenticated, RV28).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    pub obj: u64,
    pub log: u64,
    pub have: u64,
    pub records: u64,
    pub objs: u64,
}

impl Limits {
    fn defaults() -> Limits {
        Limits {
            obj: MIB,
            log: 65_536,
            have: 1024,
            records: 64,
            objs: 256,
        }
    }

    /// From the relay's `limits` object; a missing value keeps its default, any other value is
    /// clamped into its range.
    pub(crate) fn from_value(v: Option<&Value>) -> Limits {
        let d = Limits::defaults();
        let get = |key: &str, min: u64, max: u64, default: u64| -> u64 {
            let n = v.and_then(|v| v.get(key)).and_then(Value::as_u64);
            n.map_or(default, |n| n.clamp(min, max))
        };
        Limits {
            obj: get("obj", 65_536, MIB, d.obj),
            log: get("log", 1024, 65_536, d.log),
            have: get("have", 1, 1024, d.have),
            records: get("records", 1, 64, d.records),
            objs: get("objs", 1, 256, d.objs),
        }
    }
}

/// The engine's last `sync.net` report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NetState {
    /// "ok", "none", "old", "off", "unreachable" or "revoked".
    pub state: String,
    /// This computer's relay device id (`s_…`), "" until known.
    pub dev: String,
    pub epoch: String,
    pub limits: Limits,
    /// The relay pushes `sync` messages to this engine (it has a control socket).
    pub push: bool,
}

/// One answer of the engine (`status` 0: network error, timeout, no link).
#[derive(Debug, Clone, Default)]
pub(crate) struct NetRes {
    pub status: u64,
    pub json: Option<Value>,
    pub bytes: Option<Vec<u8>>,
    pub e: String,
    pub code: String,
}

impl NetRes {
    fn fail(e: &str) -> NetRes {
        NetRes {
            e: e.to_string(),
            ..NetRes::default()
        }
    }

    /// The relay's error code (`{ok:false, code}`).
    fn relay_code(&self) -> &str {
        self.json.as_ref().map_or("", |j| str_of(j, "code"))
    }
}

type Waiter = mpsc::Sender<NetRes>;

/// The link the net requests go through, the waiting requests and the last state.
pub(crate) struct NetLink {
    link: Option<(u64, UnboundedSender<String>)>,
    pending: HashMap<u64, (u64, Waiter)>,
    next_id: u64,
    state: NetState,
}

impl NetLink {
    pub(crate) fn new() -> NetLink {
        NetLink {
            link: None,
            pending: HashMap::new(),
            next_id: 0,
            state: unknown_state(),
        }
    }
}

/// Before the engine's first report (or after it left): "unreachable", so an Upload asks the
/// relay once (`GET /usage`) instead of failing with a stale answer.
fn unknown_state() -> NetState {
    NetState {
        state: "unreachable".to_string(),
        dev: String::new(),
        epoch: String::new(),
        limits: Limits::defaults(),
        push: false,
    }
}

/// The engine link `link` carries the net requests from now on.
pub(crate) fn attach(core: &Arc<Core>, link: u64, tx: UnboundedSender<String>) {
    lock(&core.sync.net).link = Some((link, tx));
    crate::syncstore::start_timer(core);
}

/// The link closed: its waiters get `status 0, "engine disconnected"`; the state is unknown.
pub(crate) fn detach(core: &Core, link: u64) {
    let waiters = {
        let mut net = lock(&core.sync.net);
        if net.link.as_ref().is_some_and(|(id, _)| *id == link) {
            net.link = None;
            net.state = unknown_state();
        }
        let gone: Vec<u64> = net
            .pending
            .iter()
            .filter(|(_, (l, _))| *l == link)
            .map(|(id, _)| *id)
            .collect();
        let mut waiters = Vec::with_capacity(gone.len());
        for id in gone {
            if let Some((_, w)) = net.pending.remove(&id) {
                waiters.push(w);
            }
        }
        waiters
    };
    for w in waiters {
        let _ = w.send(NetRes::fail("engine disconnected"));
    }
}

/// `{"op":"net.res","id","status","json"|"b64"|"e"[,"code"]}` from the engine.
pub(crate) fn on_response(core: &Core, msg: &Value) {
    let Some(id) = msg.get("id").and_then(Value::as_u64) else {
        return;
    };
    let Some((_, waiter)) = lock(&core.sync.net).pending.remove(&id) else {
        return;
    };
    let mut res = NetRes {
        status: msg.get("status").and_then(Value::as_u64).unwrap_or(0),
        json: msg.get("json").filter(|v| !v.is_null()).cloned(),
        bytes: None,
        e: str_of(msg, "e").chars().take(300).collect(),
        code: str_of(msg, "code").chars().take(32).collect(),
    };
    if let Some(b64) = msg.get("b64").and_then(Value::as_str) {
        match STANDARD.decode(b64) {
            Ok(bytes) => res.bytes = Some(bytes),
            Err(_) => res = NetRes::fail("the engine sent broken data"),
        }
    }
    let _ = waiter.send(res);
}

/// `{"op":"sync.net","state","dev","epoch","limits","push"}`: the relay state as the engine
/// sees it. tp-services answers nothing. Runs on the link's reader: the state is swapped here,
/// what follows from a change runs on a thread (it writes files).
pub(crate) fn on_state(core: &Arc<Core>, msg: &Value) {
    let next = parse_state(msg);
    let (dev_changed, state_changed) = {
        let mut net = lock(&core.sync.net);
        let before = std::mem::replace(&mut net.state, next.clone());
        // A new epoch (the relay's data was reset) needs a fetch as a state change does (§7.1).
        let epoch_changed = before.epoch != next.epoch && !next.epoch.is_empty();
        let state_changed = before.state != next.state || epoch_changed;
        (before.dev != next.dev, state_changed)
    };
    if !dev_changed && !state_changed {
        return;
    }
    let weak = Arc::downgrade(core);
    let spawned = std::thread::Builder::new()
        .name("tp-sync-net".to_string())
        .spawn(move || {
            if let Some(core) = weak.upgrade() {
                crate::syncstore::on_net_change(&core, dev_changed, state_changed);
            }
        });
    if let Err(e) = spawned {
        core.log(&format!("sync: could not start a thread: {e}"));
    }
}

fn parse_state(msg: &Value) -> NetState {
    let mut state = str_of(msg, "state");
    let known = ["ok", "none", "old", "off", "unreachable", "revoked"];
    if !known.contains(&state) {
        state = "unreachable";
    }
    let mut dev = str_of(msg, "dev");
    if !valid_dev(dev) {
        dev = "";
    }
    let mut epoch = str_of(msg, "epoch");
    if epoch.len() != 16 || !epoch.bytes().all(is_lower_hex) {
        epoch = "";
    }
    NetState {
        state: state.to_string(),
        dev: dev.to_string(),
        epoch: epoch.to_string(),
        limits: Limits::from_value(msg.get("limits")),
        push: msg.get("push").and_then(Value::as_bool) == Some(true),
    }
}

/// `^s_[0-9a-f]{24}$`.
pub(crate) fn valid_dev(dev: &str) -> bool {
    let Some(rest) = dev.strip_prefix("s_") else {
        return false;
    };
    rest.len() == 24 && rest.bytes().all(is_lower_hex)
}

/// The last state the engine reported.
pub(crate) fn net_state(core: &Core) -> NetState {
    lock(&core.sync.net).state.clone()
}

/// Tests: the engine reports the relay as reachable, with this computer as device `dev`.
#[cfg(test)]
pub(crate) fn test_online(core: &Core, dev: &str) {
    let mut net = lock(&core.sync.net);
    net.state.state = "ok".to_string();
    net.state.dev = dev.to_string();
}

// ---- requests -------------------------------------------------------------------------------

/// One request through the engine; never fails (status 0 carries the reason).
fn call(
    core: &Core,
    method: &str,
    path: &str,
    query: Option<Value>,
    body: Option<Value>,
    bytes: Option<&[u8]>,
) -> NetRes {
    let mut req = json!({"method": method, "path": path});
    if let Value::Object(map) = &mut req {
        if let Some(q) = query {
            map.insert("query".to_string(), q);
        }
        if let Some(b) = body {
            map.insert("json".to_string(), b);
        }
        if let Some(raw) = bytes {
            map.insert("b64".to_string(), Value::from(STANDARD.encode(raw)));
        }
    }
    let (tx, rx) = mpsc::channel::<NetRes>();
    let registered = {
        let mut net = lock(&core.sync.net);
        match net.link.clone() {
            Some((link, sender)) => {
                net.next_id += 1;
                let id = net.next_id;
                net.pending.insert(id, (link, tx));
                Some((id, sender))
            }
            None => None,
        }
    };
    let Some((id, sender)) = registered else {
        return NetRes::fail("engine disconnected");
    };
    let frame = json!({"t": "net", "id": id, "req": req});
    let sent = to_line(&frame).is_some_and(|line| sender.send(line).is_ok());
    if !sent {
        lock(&core.sync.net).pending.remove(&id);
        return NetRes::fail("engine disconnected");
    }
    let wait = Duration::from_millis(core.sync.net_wait_ms.load(Ordering::Relaxed));
    match rx.recv_timeout(wait) {
        Ok(res) => res,
        Err(_) => {
            lock(&core.sync.net).pending.remove(&id);
            NetRes::fail("timeout")
        }
    }
}

/// A 2xx answer's JSON (`{}` when it has none), else the mapped error.
fn json_call(
    core: &Core,
    method: &str,
    path: &str,
    query: Option<Value>,
    body: Option<Value>,
) -> Result<Value, SvcError> {
    let res = call(core, method, path, query, body, None);
    if (200..300).contains(&res.status) {
        return Ok(res.json.unwrap_or_else(|| json!({})));
    }
    Err(map_error(core, &res))
}

/// The HTTP status → `SvcError` mapping (§4.2, §10.3).
fn map_error(core: &Core, res: &NetRes) -> SvcError {
    let code = res.relay_code();
    match res.status {
        0 if res.code == "nocred" => no_server(),
        0 => SvcError::new(
            "E_SYNC_OFFLINE",
            format!("your server cannot be reached: {}", short(&res.e)),
        ),
        401 => SvcError::new(
            "E_SYNC_OFFLINE",
            "your server refused this computer (HTTP 401): it was removed from Upload/Get",
        ),
        404 => old_relay(),
        409 => conflict(res, code),
        413 => SvcError::new(
            "E_TOOBIG",
            "your server refused an upload as too large: set SYNC_MAX_OBJ=524288 on the relay \
             (docs/relay.md)",
        ),
        503 if code == "E_SYNC_OFF" => sync_off(),
        429 | 503 => busy(),
        507 => {
            crate::syncstore::note_full(core);
            full_error(res.json.as_ref())
        }
        n => SvcError::new(
            "E_SYNC_OFFLINE",
            format!("your server cannot be reached: it answered HTTP {n}"),
        ),
    }
}

fn short(text: &str) -> String {
    let t: String = text.chars().take(200).collect();
    if t.is_empty() {
        return "no answer".to_string();
    }
    t
}

fn no_server() -> SvcError {
    SvcError::new(
        "E_SYNC_NOSERVER",
        "Upload needs your server: pair this computer with a code (Welcome › PCs), or set up \
         your relay (docs/relay.md)",
    )
}

fn old_relay() -> SvcError {
    SvcError::new(
        "E_SYNC_NOSERVER",
        "your server does not have Upload/Get yet: update the relay to 1.2 (docs/relay.md)",
    )
}

fn sync_off() -> SvcError {
    SvcError::new("E_SYNC_NOSERVER", "Upload/Get is turned off on your server")
}

fn busy() -> SvcError {
    let message = "your server is busy: try again in a moment";
    SvcError::new("E_SYNC_OFFLINE", message)
}

/// 409: `E_STALE {lastDseq}` and `E_MISSING {missing}` are handled by the callers.
fn conflict(res: &NetRes, code: &str) -> SvcError {
    let body = res.json.clone().unwrap_or_else(|| json!({}));
    match code {
        "E_STALE" => {
            let last = body.get("lastDseq").and_then(Value::as_u64).unwrap_or(0);
            let msg = "your server has newer uploads from this computer";
            SvcError::new("E_STALE", msg).with_data(json!({"lastDseq": last}))
        }
        "E_MISSING" => {
            let missing = body.get("missing").cloned().unwrap_or_else(|| json!([]));
            let msg = "your server is missing uploaded parts";
            SvcError::new("E_MISSING", msg).with_data(json!({"missing": missing}))
        }
        "E_TOOMANY" => {
            let msg = "your server keeps no more copies (too many)";
            SvcError::new("E_TOOMANY", msg).with_data(body)
        }
        _ => {
            let e = short(str_of(&body, "e"));
            SvcError::new("E_SYNC_OFFLINE", format!("your server refused this: {e}"))
        }
    }
}

/// 507 with the relay's numbers when it sent them.
fn full_error(body: Option<&Value>) -> SvcError {
    let get = |k: &str| body.and_then(|b| b.get(k)).and_then(Value::as_u64);
    let text = body.map_or("", |b| str_of(b, "e")).to_lowercase();
    if text.contains("disk") {
        return SvcError::new("E_SYNC_FULL", "your server's disk is almost full");
    }
    let used = get("used").unwrap_or(0);
    let quota = get("quota").unwrap_or(0);
    let ttl = get("ttlDays").unwrap_or(30);
    let message = format!(
        "your server's sync space is full ({} of {} MB): uploads older than {ttl} days are \
         removed automatically",
        used / MIB,
        quota / MIB
    );
    let data = json!({"used": used, "quota": quota, "ttlDays": ttl});
    SvcError::new("E_SYNC_FULL", message).with_data(data)
}

fn bad_answer() -> SvcError {
    let message = "your server cannot be reached: it sent an unexpected answer";
    SvcError::new("E_SYNC_OFFLINE", message)
}

fn valid_obj_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(is_lower_hex)
}

// ---- typed relay calls ------------------------------------------------------------------------

/// `POST /sync/v1/obj/have {ids}` → the ids the relay does not have (≤ `limits.have` ids).
pub(crate) fn have(core: &Core, ids: &[String]) -> Result<Vec<String>, SvcError> {
    let body = json!({"ids": ids});
    let answer = json_call(core, "POST", "/sync/v1/obj/have", None, Some(body))?;
    let Some(list) = answer.get("missing").and_then(Value::as_array) else {
        return Err(bad_answer());
    };
    let mut missing = Vec::with_capacity(list.len());
    for item in list {
        match item.as_str() {
            Some(id) if ids.iter().any(|x| x.as_str() == id) => missing.push(id.to_string()),
            _ => return Err(bad_answer()),
        }
    }
    Ok(missing)
}

/// `PUT /sync/v1/obj/<id>`; a busy relay (503) is retried 3 times, 2 s apart. The bytes pass the
/// upload bucket first; preempted (Bulk) work stops here, between objects (2.4, C4.1): its
/// records are posted only after their objects.
pub(crate) fn put_obj(core: &Core, id: &str, bytes: &[u8]) -> Result<(), SvcError> {
    if !valid_obj_id(id) {
        return Err(SvcError::bad_param("id"));
    }
    if crate::syncpace::cancelled() {
        return Err(preempted());
    }
    crate::syncpace::pace(core, bytes.len());
    if crate::syncpace::cancelled() {
        return Err(preempted());
    }
    let path = format!("/sync/v1/obj/{id}");
    let mut retries = 0;
    loop {
        let res = call(core, "PUT", &path, None, None, Some(bytes));
        if (200..300).contains(&res.status) {
            return Ok(());
        }
        let busy = res.status == 503 && res.relay_code() != "E_SYNC_OFF";
        if busy && retries < BUSY_RETRIES {
            retries += 1;
            std::thread::sleep(BUSY_WAIT);
            continue;
        }
        return Err(map_error(core, &res));
    }
}

/// Preempted (Bulk) work: it is tried again later.
fn preempted() -> SvcError {
    SvcError::new("E_BUSY", "the upload was preempted: next time")
}

/// `GET /sync/v1/obj/<id>` → the ciphertext; `None` when the relay no longer has it (404). The
/// bytes pass the download bucket.
pub(crate) fn get_obj(core: &Core, id: &str) -> Result<Option<Vec<u8>>, SvcError> {
    if !valid_obj_id(id) {
        return Err(SvcError::bad_param("id"));
    }
    let path = format!("/sync/v1/obj/{id}");
    let res = call(core, "GET", &path, None, None, None);
    match res.status {
        200 => match res.bytes {
            Some(bytes) => {
                crate::syncpace::pace_down(core, bytes.len());
                Ok(Some(bytes))
            }
            None => Err(bad_answer()),
        },
        404 => Ok(None),
        _ => Err(map_error(core, &res)),
    }
}

/// `POST /sync/v1/log {records}` → one relay seq per record, in order. 409 → `E_STALE` with
/// `data.lastDseq`, or `E_MISSING` with `data.missing`.
pub(crate) fn post_log(core: &Core, recs: &[Sealed]) -> Result<Vec<u64>, SvcError> {
    let limits = net_state(core).limits;
    for r in recs {
        if r.body.len() as u64 > limits.log || r.objs.len() as u64 > limits.objs {
            let message = "an upload record is larger than your server accepts";
            return Err(SvcError::new("E_TOOBIG", message));
        }
    }
    let records: Vec<Value> = recs
        .iter()
        .map(|r| json!({"dseq": r.dseq, "tags": r.tags, "objs": r.objs, "body": r.body}))
        .collect();
    let body = json!({"records": records});
    let bytes: usize = recs.iter().map(|r| r.body.len()).sum();
    crate::syncpace::pace(core, bytes);
    let answer = json_call(core, "POST", "/sync/v1/log", None, Some(body))?;
    let Some(list) = answer.get("seqs").and_then(Value::as_array) else {
        return Err(bad_answer());
    };
    let seqs: Vec<u64> = list.iter().filter_map(Value::as_u64).collect();
    if seqs.len() != recs.len() {
        return Err(bad_answer());
    }
    Ok(seqs)
}

/// One page of `GET /sync/v1/log`.
pub(crate) struct LogPage {
    /// The raw stored lines (validated by the caller).
    pub records: Vec<Value>,
    pub next: u64,
    pub more: bool,
    /// Per relay device: the highest seq it acknowledged for these tags.
    pub seen: BTreeMap<String, u64>,
}

/// `GET /sync/v1/log?tag=…&since=…&limit=…`.
pub(crate) fn get_log(
    core: &Core,
    tags: &[String],
    since: u64,
    limit: u64,
) -> Result<LogPage, SvcError> {
    let query = json!({"tag": tags, "since": since.to_string(), "limit": limit.to_string()});
    let answer = json_call(core, "GET", "/sync/v1/log", Some(query), None)?;
    let Some(records) = answer.get("records").and_then(Value::as_array) else {
        return Err(bad_answer());
    };
    let mut seen = BTreeMap::new();
    if let Some(map) = answer.get("seen").and_then(Value::as_object) {
        for (dev, seq) in map {
            if let (true, Some(seq)) = (valid_dev(dev), seq.as_u64()) {
                seen.insert(dev.clone(), seq);
            }
        }
    }
    Ok(LogPage {
        records: records.clone(),
        next: answer.get("next").and_then(Value::as_u64).unwrap_or(since),
        more: answer.get("more").and_then(Value::as_bool) == Some(true),
        seen,
    })
}

/// `POST /sync/v1/ack {acks:[{tag, seq}]}` (at most 64).
pub(crate) fn ack(core: &Core, acks: &[(String, u64)]) -> Result<(), SvcError> {
    let list: Vec<Value> = acks
        .iter()
        .take(64)
        .map(|(tag, seq)| json!({"tag": tag, "seq": seq}))
        .collect();
    let body = json!({"acks": list});
    json_call(core, "POST", "/sync/v1/ack", None, Some(body))?;
    Ok(())
}

/// `GET /sync/v1/usage` (also cached for `sync.status`).
pub(crate) fn usage(core: &Core) -> Result<Value, SvcError> {
    let answer = json_call(core, "GET", "/sync/v1/usage", None, None)?;
    crate::syncstore::note_usage(core, &answer);
    Ok(answer)
}

/// `POST /sync/v1/reset {epoch}` → the new epoch.
pub(crate) fn reset(core: &Core, epoch: &str) -> Result<String, SvcError> {
    let body = json!({"epoch": epoch});
    let answer = match json_call(core, "POST", "/sync/v1/reset", None, Some(body)) {
        Ok(answer) => answer,
        // 409 E_STALE here: the relay was reset meanwhile (its epoch moved on).
        Err(e) if e.code == "E_STALE" => {
            let message = "your server was reset meanwhile: try again";
            return Err(SvcError::new("E_CONFLICT", message));
        }
        Err(e) => return Err(e),
    };
    let next = str_of(&answer, "epoch");
    if next.is_empty() {
        return Err(bad_answer());
    }
    Ok(next.to_string())
}

/// `POST /sync/v1/devices/self {kid}`: the relay's device list shows which key it uses.
pub(crate) fn devices_self(core: &Core, kid: &str) -> Result<(), SvcError> {
    let body = json!({"kid": kid});
    json_call(core, "POST", "/sync/v1/devices/self", None, Some(body))?;
    Ok(())
}

/// `GET /sync/v1/devices` → `[{id, machineId, name, kid, …}]` (names of devices whose records
/// this computer cannot read).
pub(crate) fn devices(core: &Core) -> Result<Vec<Value>, SvcError> {
    let answer = json_call(core, "GET", "/sync/v1/devices", None, None)?;
    let list = answer.get("devices").and_then(Value::as_array);
    Ok(list.cloned().unwrap_or_default())
}

// ---- the vault (relay 1.3) --------------------------------------------------------------------

/// Object ids per vault ref, and pin sets per ref (relay limits).
const VAULT_OBJS_MAX: usize = 256;
const VAULT_PINS_MAX: usize = 16;
/// Ids per pin set.
const PIN_IDS_MAX: usize = 65_536;

/// One vault ref as `GET /sync/v1/vault/<tag>` returns it (`body` decoded: the sealed bytes).
#[cfg_attr(not(test), allow(dead_code))] // objs / pins: read by the terminal shelf (C4)
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VaultRef {
    pub tag: String,
    pub ver: u64,
    pub at: u64,
    pub dev: String,
    pub body: Vec<u8>,
    pub objs: Vec<String>,
    pub pins: Vec<String>,
}

/// A vault tag: 32 lowercase hex.
pub(crate) fn valid_tag(tag: &str) -> bool {
    tag.len() == 32 && tag.bytes().all(is_lower_hex)
}

fn relay_old() -> SvcError {
    SvcError::new(
        "E_RELAY_OLD",
        "your server does not keep copies for your other computers yet: update the relay to 1.3 \
         (docs/relay.md)",
    )
}

/// A relay older than 1.3 answers 404 without `E_NOREF`; an engine without the vault routes
/// refuses them ("not allowed"). Both are `E_RELAY_OLD`. A full vault share (507 `{vault:true}`)
/// is not the Upload/Get space being full (that one stays as it was); the rest maps as usual.
fn vault_error(core: &Core, res: &NetRes) -> SvcError {
    let unknown = res.status == 404 && res.relay_code() != "E_NOREF";
    let refused = res.status == 0 && res.e == "not allowed";
    if unknown || refused {
        return relay_old();
    }
    let body = res.json.as_ref();
    let vault = body.and_then(|b| b.get("vault")).and_then(Value::as_bool) == Some(true);
    if res.status == 507 && vault {
        return vault_full(body);
    }
    map_error(core, res)
}

/// 507 `{code:"E_FULL", vault:true, used, quota}`: the relay's share for copies is full.
fn vault_full(body: Option<&Value>) -> SvcError {
    let get = |k: &str| body.and_then(|b| b.get(k)).and_then(Value::as_u64);
    let (used, quota) = (get("used").unwrap_or(0), get("quota").unwrap_or(0));
    let message = format!(
        "the space for copies on your server is full ({} of {} MB): raise VAULT_QUOTA_MB on the \
         relay",
        used / MIB,
        quota / MIB
    );
    let data = json!({"used": used, "quota": quota, "vault": true});
    SvcError::new("E_SYNC_FULL", message).with_data(data)
}

/// `ver` of a 2xx or 409 answer.
fn ver_of(res: &NetRes) -> Option<u64> {
    res.json.as_ref()?.get("ver")?.as_u64()
}

/// `GET /sync/v1/vault` → `{epoch, gen, web?, refs:[{tag, ver, at, dev, bytes}], machines}`.
pub(crate) fn vault_list(core: &Core) -> Result<Value, SvcError> {
    let res = call(core, "GET", "/sync/v1/vault", None, None, None);
    if !(200..300).contains(&res.status) {
        return Err(vault_error(core, &res));
    }
    match res.json {
        Some(answer) if answer.get("refs").is_some_and(Value::is_array) => Ok(answer),
        _ => Err(bad_answer()),
    }
}

/// One ref of `GET /sync/v1/vault`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct VaultEntry {
    pub tag: String,
    pub ver: u64,
    #[cfg_attr(not(test), allow(dead_code))] // listed by the relay; nothing reads it yet
    pub at: u64,
    pub dev: String,
    #[cfg_attr(not(test), allow(dead_code))] // listed by the relay; nothing reads it yet
    pub bytes: u64,
}

/// One computer of `GET /sync/v1/vault` (`dev`, its sync device id: relay 1.4).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct VaultMachine {
    pub machine_id: String,
    pub online: bool,
    #[cfg_attr(not(test), allow(dead_code))] // listed by the relay; nothing reads it yet
    pub last_seen: u64,
    pub dev: String,
}

/// `GET /sync/v1/vault` read: `web` is relay 1.4's `web:1` (browser devices, `machines[].dev`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct VaultListing {
    #[cfg_attr(not(test), allow(dead_code))] // listed by the relay; nothing reads it yet
    pub epoch: String,
    pub gen: u64,
    pub web: bool,
    pub refs: Vec<VaultEntry>,
    pub machines: Vec<VaultMachine>,
}

impl VaultListing {
    /// The sync device id of computer `machine` (relay 1.4), if the relay lists one.
    pub(crate) fn dev_of(&self, machine: &str) -> Option<&str> {
        let found = self.machines.iter().find(|m| m.machine_id == machine);
        found.map(|m| m.dev.as_str()).filter(|d| !d.is_empty())
    }
}

/// [`vault_list`], read: refs with a bad tag and machines without an id are left out.
pub(crate) fn vault_listing(core: &Core) -> Result<VaultListing, SvcError> {
    vault_list(core).map(|v| parse_listing(&v))
}

pub(crate) fn parse_listing(v: &Value) -> VaultListing {
    let num = |x: &Value, k: &str| x.get(k).and_then(Value::as_u64).unwrap_or(0);
    let dev = |x: &Value| -> String { str_of(x, "dev").chars().take(64).collect() };
    let mut refs = Vec::new();
    for r in v["refs"].as_array().into_iter().flatten() {
        let tag = str_of(r, "tag");
        if !valid_tag(tag) {
            continue;
        }
        refs.push(VaultEntry {
            tag: tag.to_string(),
            ver: num(r, "ver"),
            at: num(r, "at"),
            dev: dev(r),
            bytes: num(r, "bytes"),
        });
    }
    let mut machines = Vec::new();
    for m in v["machines"].as_array().into_iter().flatten() {
        let id = str_of(m, "machineId");
        if id.is_empty() || id.len() > 64 {
            continue;
        }
        machines.push(VaultMachine {
            machine_id: id.to_string(),
            online: m.get("online").and_then(Value::as_bool) == Some(true),
            last_seen: num(m, "lastSeen"),
            dev: dev(m),
        });
    }
    let web = match v.get("web") {
        Some(Value::Bool(b)) => *b,
        Some(x) => x.as_u64().is_some_and(|n| n >= 1),
        None => false,
    };
    VaultListing {
        epoch: str_of(v, "epoch").chars().take(64).collect(),
        gen: num(v, "gen"),
        web,
        refs,
        machines,
    }
}

/// `GET /sync/v1/vault/<tag>` → the ref, or `None` when there is none (404 `E_NOREF`).
pub(crate) fn vault_get(core: &Core, tag: &str) -> Result<Option<VaultRef>, SvcError> {
    if !valid_tag(tag) {
        return Err(SvcError::bad_param("tag"));
    }
    let path = format!("/sync/v1/vault/{tag}");
    let res = call(core, "GET", &path, None, None, None);
    if res.status == 404 && res.relay_code() == "E_NOREF" {
        return Ok(None);
    }
    if !(200..300).contains(&res.status) {
        return Err(vault_error(core, &res));
    }
    let parsed = res.json.as_ref().and_then(|v| parse_ref(tag, v));
    let found = parsed.ok_or_else(bad_answer)?;
    crate::syncpace::pace_down(core, found.body.len());
    Ok(Some(found))
}

/// A list of object (or pin set) ids; absent is empty.
fn id_list(v: Option<&Value>) -> Option<Vec<String>> {
    let Some(v) = v else {
        return Some(Vec::new());
    };
    let mut out = Vec::new();
    for item in v.as_array()? {
        let id = item.as_str().filter(|id| valid_obj_id(id))?;
        out.push(id.to_string());
    }
    Some(out)
}

fn parse_ref(tag: &str, v: &Value) -> Option<VaultRef> {
    if str_of(v, "tag") != tag {
        return None;
    }
    let text = str_of(v, "body").trim_end_matches('=');
    let body = URL_SAFE_NO_PAD.decode(text).ok()?;
    if body.len() > VAULT_BODY_MAX {
        return None;
    }
    Some(VaultRef {
        tag: tag.to_string(),
        ver: v.get("ver")?.as_u64()?,
        at: v.get("at").and_then(Value::as_u64).unwrap_or(0),
        dev: str_of(v, "dev").chars().take(64).collect(),
        body,
        objs: id_list(v.get("objs"))?,
        pins: id_list(v.get("pins"))?,
    })
}

/// `PUT /sync/v1/vault/<tag> {expect, body, objs, pins}` (`expect` 0: the ref must not exist).
/// `Ok(Ok(ver))` stored; `Ok(Err(ver))` when the ref is at another version (`E_STALE`);
/// `E_MISSING {missing}` when a listed object or pin set is not on the relay.
pub(crate) fn vault_put(
    core: &Core,
    tag: &str,
    expect: u64,
    body: &[u8],
    objs: &[String],
    pins: &[String],
) -> Result<Result<u64, u64>, SvcError> {
    put_ref(core, tag, expect, body, objs, pins, false)
}

/// [`vault_put`] of a short ref (relay 1.5): the conversations', the hand-over requests' and the
/// terminal shelf's, whose pieces no log record lists (C13). `short: true` goes only to a relay
/// that says `short: 1`; an older one keeps the ref as any other.
pub(crate) fn vault_put_short(
    core: &Core,
    tag: &str,
    expect: u64,
    body: &[u8],
    objs: &[String],
    pins: &[String],
) -> Result<Result<u64, u64>, SvcError> {
    let short = crate::syncpub::relay_short(core);
    put_ref(core, tag, expect, body, objs, pins, short)
}

fn put_ref(
    core: &Core,
    tag: &str,
    expect: u64,
    body: &[u8],
    objs: &[String],
    pins: &[String],
    short: bool,
) -> Result<Result<u64, u64>, SvcError> {
    if !valid_tag(tag) {
        return Err(SvcError::bad_param("tag"));
    }
    let ids_ok = objs.iter().chain(pins).all(|id| valid_obj_id(id));
    if !ids_ok {
        return Err(SvcError::bad_param("objs"));
    }
    if body.len() > VAULT_BODY_MAX || objs.len() > VAULT_OBJS_MAX || pins.len() > VAULT_PINS_MAX {
        let message = "a copy is larger than your server keeps";
        return Err(SvcError::new("E_TOOBIG", message));
    }
    let path = format!("/sync/v1/vault/{tag}");
    let encoded = URL_SAFE_NO_PAD.encode(body);
    crate::syncpace::pace(core, encoded.len());
    let mut json = json!({"expect": expect, "body": encoded, "objs": objs, "pins": pins});
    if short {
        crate::fs::set_field(&mut json, "short", Value::Bool(true));
    }
    let res = call(core, "PUT", &path, None, Some(json), None);
    if (200..300).contains(&res.status) {
        return ver_of(&res).map(Ok).ok_or_else(bad_answer);
    }
    if res.status == 409 && res.relay_code() == "E_STALE" {
        return Ok(Err(ver_of(&res).unwrap_or(0)));
    }
    Err(vault_error(core, &res))
}

/// `DELETE /sync/v1/vault/<tag> {expect}`; a ref that is not there is fine. `E_STALE {ver}` when
/// it is at another version.
#[cfg_attr(not(test), allow(dead_code))] // the terminal shelf (C4) removes its refs
pub(crate) fn vault_delete(core: &Core, tag: &str, expect: u64) -> Result<(), SvcError> {
    if !valid_tag(tag) {
        return Err(SvcError::bad_param("tag"));
    }
    let path = format!("/sync/v1/vault/{tag}");
    let body = json!({"expect": expect});
    let res = call(core, "DELETE", &path, None, Some(body), None);
    let gone = res.status == 404 && res.relay_code() == "E_NOREF";
    if (200..300).contains(&res.status) || gone {
        return Ok(());
    }
    if res.status == 409 && res.relay_code() == "E_STALE" {
        let data = json!({"ver": ver_of(&res).unwrap_or(0)});
        let message = "the copy on your server changed meanwhile";
        return Err(SvcError::new("E_STALE", message).with_data(data));
    }
    Err(vault_error(core, &res))
}

/// `PUT /sync/v1/pins/<id>`: the sorted, unique object ids, each followed by `"\n"` (so the text
/// is 65 bytes per id, as the relay checks); the pin set id is the sha256 hex of that text.
/// `E_MISSING {missing}` when one is absent.
pub(crate) fn put_pins(core: &Core, ids: &[String]) -> Result<String, SvcError> {
    let Some(text) = pins_text(ids) else {
        return Err(SvcError::bad_param("ids"));
    };
    let id = hex(&sha256(text.as_bytes()));
    crate::syncpace::pace(core, text.len());
    let path = format!("/sync/v1/pins/{id}");
    let res = call(core, "PUT", &path, None, None, Some(text.as_bytes()));
    if (200..300).contains(&res.status) {
        return Ok(id);
    }
    Err(vault_error(core, &res))
}

/// A pin set's text: the sorted, unique ids, each followed by `"\n"`; None when the list is empty,
/// too long or has a bad id.
pub(crate) fn pins_text(ids: &[String]) -> Option<String> {
    let mut sorted: Vec<&str> = ids.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    sorted.dedup();
    let ok = !sorted.is_empty() && sorted.len() <= PIN_IDS_MAX;
    if !ok || !sorted.iter().all(|id| valid_obj_id(id)) {
        return None;
    }
    Some(sorted.iter().map(|id| format!("{id}\n")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svccore::test_core;
    use tokio::sync::mpsc::unbounded_channel;

    /// A fake engine: answers every `net` line with `answer(req)` (None: no answer).
    fn fake_engine(
        core: &Arc<Core>,
        link: u64,
        answer: fn(&Value) -> Option<Value>,
    ) -> std::thread::JoinHandle<Vec<Value>> {
        let (tx, mut rx) = unbounded_channel::<String>();
        attach(core, link, tx);
        let core = Arc::clone(core);
        std::thread::spawn(move || {
            let mut seen = Vec::new();
            while let Some(line) = rx.blocking_recv() {
                let frame: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(frame["t"], "net");
                if let Some(mut res) = answer(&frame["req"]) {
                    res["op"] = json!("net.res");
                    res["id"] = frame["id"].clone();
                    on_response(&core, &res);
                }
                seen.push(frame["req"].clone());
            }
            seen
        })
    }

    fn relay(req: &Value) -> Option<Value> {
        let path = req["path"].as_str().unwrap();
        match (req["method"].as_str().unwrap(), path) {
            ("POST", "/sync/v1/obj/have") => {
                let first = req["json"]["ids"][0].clone();
                Some(json!({"status": 200, "json": {"ok": true, "missing": [first]}}))
            }
            ("GET", p) if p.ends_with(&"a".repeat(64)) => {
                Some(json!({"status": 200, "b64": STANDARD.encode(b"cipher")}))
            }
            ("GET", p) if p.starts_with("/sync/v1/obj/") => Some(json!({"status": 404})),
            ("PUT", _) => Some(json!({"status": 201, "json": {"ok": true, "stored": true}})),
            ("POST", "/sync/v1/log") => {
                let n = req["json"]["records"].as_array().unwrap().len() as u64;
                let seqs: Vec<u64> = (0..n).map(|i| 100 + i).collect();
                Some(json!({"status": 200, "json": {"ok": true, "seqs": seqs, "head": 101}}))
            }
            ("GET", "/sync/v1/usage") => {
                Some(json!({"status": 200, "json": {"ok": true, "used": 5, "quota": 9}}))
            }
            ("GET", "/sync/v1/log") => None,
            _ => Some(json!({"status": 0, "e": "not allowed"})),
        }
    }

    #[test]
    fn requests_go_through_the_engine() {
        let (core, base) = test_core("syncnet-bridge");
        let engine = fake_engine(&core, 7, relay);
        let ids = vec!["b".repeat(64), "c".repeat(64)];
        assert_eq!(have(&core, &ids).unwrap(), vec!["b".repeat(64)]);
        assert_eq!(get_obj(&core, &"a".repeat(64)).unwrap().unwrap(), b"cipher");
        assert_eq!(get_obj(&core, &"d".repeat(64)).unwrap(), None);
        assert_eq!(get_obj(&core, "../x").unwrap_err().code, "E_BADPARAM");
        put_obj(&core, &"e".repeat(64), b"bytes").unwrap();
        let sealed = Sealed {
            dseq: 5,
            tags: vec!["f".repeat(32)],
            objs: Vec::new(),
            body: "VFBSMQ".to_string(),
        };
        let recs = vec![sealed.clone(), sealed];
        assert_eq!(post_log(&core, &recs).unwrap(), vec![100, 101]);
        assert_eq!(usage(&core).unwrap()["used"], 5);
        // No answer: the waiter gives up.
        core.sync.net_wait_ms.store(200, Ordering::Relaxed);
        let e = get_log(&core, &["f".repeat(32)], 0, 500).err().unwrap();
        assert_eq!(e.code, "E_SYNC_OFFLINE");
        assert!(e.message.contains("timeout"));
        assert!(lock(&core.sync.net).pending.is_empty());
        detach(&core, 7);
        let seen = engine.join().unwrap();
        assert_eq!(seen[3]["method"], "PUT");
        let sent = STANDARD.decode(seen[3]["b64"].as_str().unwrap()).unwrap();
        assert_eq!(sent, b"bytes");
        assert_eq!(seen[6]["query"]["tag"], json!(["f".repeat(32)]));
        assert_eq!(seen[6]["query"]["since"], "0");
        // Without a link nothing is sent.
        let e = usage(&core).unwrap_err();
        assert_eq!(e.code, "E_SYNC_OFFLINE");
        assert!(e.message.contains("engine disconnected"));
        let _ = std::fs::remove_dir_all(&base);
    }

    fn silent(_: &Value) -> Option<Value> {
        None
    }

    #[test]
    fn link_removal_fails_the_waiters() {
        let (core, base) = test_core("syncnet-detach");
        let engine = fake_engine(&core, 3, silent);
        let worker = Arc::clone(&core);
        let waiting = std::thread::spawn(move || usage(&worker));
        for _ in 0..200 {
            if !lock(&core.sync.net).pending.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        core.remove_link(3);
        let e = waiting.join().unwrap().unwrap_err();
        assert_eq!(e.code, "E_SYNC_OFFLINE");
        assert!(e.message.contains("engine disconnected"));
        assert_eq!(net_state(&core).state, "unreachable");
        drop(engine);
        let _ = std::fs::remove_dir_all(&base);
    }

    fn res(status: u64, json: Value) -> NetRes {
        NetRes {
            status,
            json: Some(json),
            ..NetRes::default()
        }
    }

    #[test]
    fn status_mapping() {
        let (core, base) = test_core("syncnet-map");
        let nocred = NetRes {
            code: "nocred".to_string(),
            ..NetRes::fail("no sync credential")
        };
        assert_eq!(map_error(&core, &nocred).code, "E_SYNC_NOSERVER");
        let down = map_error(&core, &NetRes::fail("getaddrinfo ENOTFOUND pc.example.com"));
        assert_eq!(down.code, "E_SYNC_OFFLINE");
        assert!(down.message.contains("ENOTFOUND"));
        let refused = map_error(&core, &res(401, json!({"code": "E_AUTH"})));
        assert!(refused.message.contains("removed from Upload/Get"));
        let old = map_error(&core, &res(404, json!({})));
        assert_eq!(old.code, "E_SYNC_NOSERVER");
        assert!(old.message.contains("1.2"));
        let stale = map_error(&core, &res(409, json!({"code": "E_STALE", "lastDseq": 42})));
        assert_eq!(stale.code, "E_STALE");
        assert_eq!(stale.data.unwrap()["lastDseq"], 42);
        let body = json!({"code": "E_MISSING", "missing": ["x"]});
        let missing = map_error(&core, &res(409, body));
        assert_eq!(missing.data.unwrap()["missing"], json!(["x"]));
        assert_eq!(map_error(&core, &res(413, json!({}))).code, "E_TOOBIG");
        let rate = map_error(&core, &res(429, json!({"code": "E_RATE"})));
        assert!(rate.message.contains("busy"));
        let busy = map_error(&core, &res(503, json!({"code": "E_BUSY"})));
        assert!(busy.message.contains("busy"));
        let off = map_error(&core, &res(503, json!({"code": "E_SYNC_OFF"})));
        assert_eq!(off.code, "E_SYNC_NOSERVER");
        let body = json!({"code": "E_FULL", "used": 600 * MIB, "quota": 512 * MIB, "ttlDays": 30});
        let full = map_error(&core, &res(507, body));
        assert_eq!(full.code, "E_SYNC_FULL");
        assert!(full.message.contains("(600 of 512 MB)"));
        assert_eq!(crate::syncstore::server_value(&core)["state"], "full");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn states_and_limits_are_checked() {
        let dev = format!("s_{}", "3f".repeat(12));
        let limits = json!({"obj": 10, "log": 1_000_000, "have": 5000, "records": 0, "objs": 300});
        let epoch = "9c1d000000000000";
        let mut msg = json!({"state": "ok", "dev": dev, "epoch": epoch, "limits": limits});
        msg["push"] = json!(true);
        let s = parse_state(&msg);
        assert_eq!(s.state, "ok");
        assert!(s.push);
        assert_eq!(s.epoch, "9c1d000000000000");
        let want = Limits {
            obj: 65_536,
            log: 65_536,
            have: 1024,
            records: 1,
            objs: 256,
        };
        assert_eq!(s.limits, want);
        let odd = parse_state(&json!({"state": "weird", "dev": "s_X", "epoch": "zz"}));
        assert_eq!(odd.state, "unreachable");
        assert_eq!(odd.dev, "");
        assert_eq!(odd.epoch, "");
        assert_eq!(odd.limits, Limits::defaults());
        assert!(!odd.push);
    }

    /// A fake relay 1.3 vault: ref `a…a` at ver 4, nothing else.
    fn vault_relay(req: &Value) -> Option<Value> {
        let tag = "a".repeat(32);
        let path = req["path"].as_str().unwrap();
        let mine = format!("/sync/v1/vault/{tag}");
        let ok = |json: Value| Some(json!({"status": 200, "json": json}));
        match (req["method"].as_str().unwrap(), path) {
            ("GET", "/sync/v1/vault") => {
                ok(json!({"epoch": "e", "gen": 3, "refs": [], "machines": []}))
            }
            ("GET", p) if p == mine => {
                let body = URL_SAFE_NO_PAD.encode(b"sealed");
                let pins = ["f".repeat(64)];
                ok(
                    json!({"tag": tag, "ver": 4, "prev": 3, "at": 9, "dev": "s_x", "body": body,
                          "objs": [], "pins": pins}),
                )
            }
            ("GET", p) if p.starts_with("/sync/v1/vault/") => {
                Some(json!({"status": 404, "json": {"ok": false, "code": "E_NOREF"}}))
            }
            ("PUT", p) if p == mine => match req["json"]["expect"].as_u64() {
                Some(4) => ok(json!({"ok": true, "ver": 5})),
                _ => Some(json!({"status": 409, "json": {"code": "E_STALE", "ver": 4}})),
            },
            ("DELETE", p) if p == mine => ok(json!({"ok": true})),
            ("PUT", p) if p.starts_with("/sync/v1/pins/") => ok(json!({"ok": true})),
            _ => Some(json!({"status": 0, "e": "not allowed"})),
        }
    }

    #[test]
    fn vault_calls() {
        let (core, base) = test_core("syncnet-vault");
        let engine = fake_engine(&core, 9, vault_relay);
        let tag = "a".repeat(32);
        assert_eq!(vault_list(&core).unwrap()["gen"], 3);
        let got = vault_get(&core, &tag).unwrap().unwrap();
        assert_eq!((got.tag.as_str(), got.ver, got.at), (tag.as_str(), 4, 9));
        assert_eq!(got.body, b"sealed");
        assert_eq!(got.dev, "s_x");
        assert!(got.objs.is_empty());
        assert_eq!(got.pins, vec!["f".repeat(64)]);
        assert_eq!(vault_get(&core, &"b".repeat(32)).unwrap(), None);
        assert_eq!(vault_get(&core, "../x").unwrap_err().code, "E_BADPARAM");
        let objs = vec!["c".repeat(64)];
        let put = vault_put(&core, &tag, 4, b"next", &objs, &[]).unwrap();
        assert_eq!(put, Ok(5));
        let put = vault_put(&core, &tag, 1, b"next", &[], &[]).unwrap();
        assert_eq!(put, Err(4));
        let big = vec![0u8; VAULT_BODY_MAX + 1];
        let e = vault_put(&core, &tag, 4, &big, &[], &[]).unwrap_err();
        assert_eq!(e.code, "E_TOOBIG");
        vault_delete(&core, &tag, 5).unwrap();
        // A relay without the vault: E_RELAY_OLD.
        let e = vault_delete(&core, &"c".repeat(32), 1).unwrap_err();
        assert_eq!(e.code, "E_RELAY_OLD");
        let old = vault_error(&core, &res(404, json!({"code": "E_NOTFOUND"})));
        assert_eq!(old.code, "E_RELAY_OLD");
        let down = vault_error(&core, &NetRes::fail("timeout"));
        assert_eq!(down.code, "E_SYNC_OFFLINE");
        // The vault's share is full: said as such.
        let body = json!({"code": "E_FULL", "vault": true, "used": 3 * MIB, "quota": 2 * MIB});
        let full = vault_error(&core, &res(507, body));
        assert_eq!(full.code, "E_SYNC_FULL");
        assert!(full.message.contains("copies") && full.message.contains("3 of 2 MB"));
        // Pin sets: sorted, unique, every id followed by a newline (65 bytes per id).
        let ids = vec!["d".repeat(64), "c".repeat(64), "d".repeat(64)];
        let text = format!("{}\n{}\n", "c".repeat(64), "d".repeat(64));
        assert_eq!(text.len() % 65, 0);
        assert_eq!(pins_text(&ids).as_deref(), Some(text.as_str()));
        let id = put_pins(&core, &ids).unwrap();
        assert_eq!(id, hex(&sha256(text.as_bytes())));
        assert_eq!(put_pins(&core, &[]).unwrap_err().code, "E_BADPARAM");
        detach(&core, 9);
        let seen = engine.join().unwrap();
        let first_put = |r: &&Value| r["method"] == "PUT" && r["json"]["expect"] == 4;
        let put = seen.iter().find(first_put).unwrap();
        assert_eq!(put["json"]["body"], URL_SAFE_NO_PAD.encode(b"next"));
        assert_eq!(put["json"]["objs"], json!(objs));
        let pins = seen.last().unwrap();
        assert_eq!(pins["path"], format!("/sync/v1/pins/{id}"));
        let sent = STANDARD.decode(pins["b64"].as_str().unwrap()).unwrap();
        assert_eq!(sent, text.as_bytes());
        assert_eq!(sent.len() % 65, 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_relay_14_listing_has_web_and_machine_devices() {
        let v = json!({
            "ok": true, "epoch": "e1", "gen": 7, "web": 1,
            "refs": [
                {"tag": "a".repeat(32), "ver": 3, "at": 9, "dev": "s_pc", "bytes": 120},
                {"tag": "../x", "ver": 1}
            ],
            "machines": [
                {"machineId": "01PC", "online": false, "lastSeen": 5, "dev": "s_pc"},
                {"online": true}
            ]
        });
        let l = parse_listing(&v);
        assert!(l.web);
        assert_eq!((l.epoch.as_str(), l.gen), ("e1", 7));
        assert_eq!(l.refs.len(), 1);
        assert_eq!(l.refs[0].bytes, 120);
        assert_eq!(l.machines.len(), 1);
        assert_eq!(l.dev_of("01PC"), Some("s_pc"));
        assert_eq!(l.dev_of("01MAC"), None);
        // Relay 1.3: no `web`, no `dev`.
        let old = parse_listing(&json!({"refs": [], "machines": [{"machineId": "01PC"}]}));
        assert!(!old.web);
        assert_eq!(old.dev_of("01PC"), None);
    }

    #[test]
    fn preempted_work_puts_no_object() {
        let (core, base) = test_core("syncnet-preempt");
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let id = "a".repeat(64);
        // No engine is attached: the request would fail as offline if it were sent.
        let e = crate::syncpace::with_cancel(flag, || put_obj(&core, &id, b"x")).unwrap_err();
        assert_eq!(e.code, "E_BUSY");
        assert!(e.message.contains("preempted"));
        let e = put_obj(&core, &id, b"x").unwrap_err();
        assert_ne!(e.code, "E_BUSY");
        let _ = std::fs::remove_dir_all(&base);
    }
}
