//! Paired devices (m67 §6.8; devices.js, server.js:1378-1467): `devices.json` next to config.json,
//! one device token per device (only `b64url(sha256(token))` is stored), the legacy-pairing switch,
//! and the `devices.*` methods. A missing file means "legacy on, no devices" and is written on the
//! first change only; a damaged one is moved to `devices.json.corrupt` and the store starts over
//! with legacy ON, reported by [`Devices::warning`] until the next successful write.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{json, Number, Value};

use crate::clients::Clients;
use crate::config::Clock;
use crate::door::{Caller, DoorError, Reply};
use crate::jsonfile::{self, OValue};
use crate::log::Log;
use crate::util::{b64url, ct_eq, js_len, js_slice, js_trim, lock, random_bytes, sha256};

pub(crate) const KINDS: [&str; 3] = ["computer", "phone", "browser"];
pub(crate) const VIAS: [&str; 4] = ["local", "direct", "tailscale", "relay"];
/// At most this many paired devices.
pub(crate) const MAX_DEVICES: usize = 64;
pub(crate) const CORRUPT_WARNING: &str =
    "devices.json was damaged: paired devices were reset and legacy pairing is on";
/// Close reason of master-token sockets of other devices while legacy pairing is off.
pub(crate) const LEGACY_OFF: &str = "legacy pairing turned off";
pub(crate) const CLOSE_UNAUTHORIZED: u16 = 4401;
/// `seen()` updates are written this often (at most).
pub(crate) const FLUSH_MS: u64 = 300_000;
const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Who a device token belongs to (`auth` with a device token).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeviceAuth {
    pub device_id: String,
    pub scope: String,
    pub name: String,
    pub kind: String,
}

/// A stored device.
#[derive(Debug, Clone, PartialEq)]
struct Entry {
    id: String,
    name: String,
    kind: String,
    token_hash: String,
    created_at: Number,
    last_seen: Option<Number>,
    via: Option<String>,
    relay_key_shared: bool,
}

impl Entry {
    /// devices.js `publicCopy` (no token hash).
    fn public(&self) -> Value {
        json!({
            "id": self.id, "name": self.name, "kind": self.kind, "scope": "full",
            "createdAt": self.created_at, "lastSeen": self.last_seen, "via": self.via,
            "relayKeyShared": self.relay_key_shared,
        })
    }
}

#[derive(Default)]
struct Store {
    devices: Vec<Entry>,
    legacy_enabled: bool,
    legacy_last_seen: Option<Number>,
    warning: Option<String>,
    /// The file exists (loaded or written): `seen()` updates are only persisted then.
    on_disk: bool,
    /// A change that is not on disk yet.
    dirty: bool,
    disposed: bool,
}

/// What `devices.list` shows of the pending pairing requests (set by the door: pairing's list).
pub(crate) type PendingFn = Arc<dyn Fn() -> Vec<Value> + Send + Sync>;
/// Called with the id of a revoked paired device (its browser sync device goes too).
pub(crate) type RevokeFn = Arc<dyn Fn(&str) + Send + Sync>;

/// `^d_[0-9A-HJKMNP-TV-Z]{26}$`.
pub(crate) fn device_id_ok(id: &str) -> bool {
    crate::relayadmin::device_id_ok(id)
}

/// `^d_[0-9A-HJKMNP-TV-Z]{26}\.[A-Za-z0-9_-]{43}$`.
pub(crate) fn device_token_ok(token: &str) -> bool {
    match token.split_once('.') {
        Some((id, secret)) => device_id_ok(id) && b64url_43(secret),
        None => false,
    }
}

fn b64url_43(s: &str) -> bool {
    s.len() == 43
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// devices.js `cleanDevice`: control characters (C0, DEL, C1) removed, trimmed, at most 64
/// UTF-16 units without cutting a pair; a non-string gives `""`.
pub(crate) fn clean_device(v: Option<&Value>) -> String {
    let Some(Value::String(s)) = v else {
        return String::new();
    };
    clean_name(s)
}

pub(crate) fn clean_name(s: &str) -> String {
    let kept: String = s
        .chars()
        .filter(|c| !matches!(*c as u32, 0..=0x1f | 0x7f..=0x9f))
        .collect();
    js_trim(js_slice(js_trim(&kept), 64)).to_string()
}

/// base64url(sha256(token)).
pub(crate) fn hash_token(token: &str) -> String {
    b64url(&sha256(token.as_bytes()))
}

fn dummy_hash() -> String {
    hash_token("termpocket-no-such-device")
}

fn new_device_id() -> Result<String, String> {
    let bytes = random_bytes(26)?;
    let mut id = String::from("d_");
    id.extend(
        bytes
            .iter()
            .map(|b| char::from(CROCKFORD[usize::from(b & 31)])),
    );
    Ok(id)
}

fn finite(v: Option<&OValue>) -> Option<Number> {
    match v {
        Some(OValue::Num(n)) if n.as_f64().is_some_and(f64::is_finite) => Some(n.clone()),
        _ => None,
    }
}

/// devices.js `sanitizeEntry`; `None` when the entry must be dropped.
fn sanitize(e: &OValue) -> Option<Entry> {
    let OValue::Obj(_) = e else {
        return None;
    };
    let id = e
        .get("id")
        .and_then(OValue::as_str)
        .filter(|i| device_id_ok(i))?;
    let hash = e
        .get("tokenHash")
        .and_then(OValue::as_str)
        .filter(|h| b64url_43(h))?;
    let name = match e.get("name").and_then(OValue::as_str) {
        Some(n) => clean_name(n),
        None => String::new(),
    };
    let kind = e
        .get("kind")
        .and_then(OValue::as_str)
        .filter(|k| KINDS.contains(k));
    let via = e
        .get("via")
        .and_then(OValue::as_str)
        .filter(|v| VIAS.contains(v));
    Some(Entry {
        id: id.to_string(),
        name: if name.is_empty() {
            "Unnamed device".to_string()
        } else {
            name
        },
        kind: kind.unwrap_or("browser").to_string(),
        token_hash: hash.to_string(),
        created_at: finite(e.get("createdAt")).unwrap_or_else(|| Number::from(0)),
        last_seen: finite(e.get("lastSeen")),
        via: via.map(String::from),
        relay_key_shared: e.get("relayKeyShared") == Some(&OValue::Bool(true)),
    })
}

fn num_or_null(n: &Option<Number>) -> OValue {
    n.clone().map_or(OValue::Null, OValue::Num)
}

fn text(s: &str) -> OValue {
    OValue::Str(s.to_string())
}

/// The file's shape and field order (devices.js:170-180).
fn snapshot(st: &Store) -> OValue {
    let legacy = OValue::Obj(vec![
        ("enabled".into(), OValue::Bool(st.legacy_enabled)),
        ("lastSeen".into(), num_or_null(&st.legacy_last_seen)),
    ]);
    let devices = st
        .devices
        .iter()
        .map(|d| {
            let mut f = vec![
                ("id".to_string(), text(&d.id)),
                ("name".to_string(), text(&d.name)),
                ("kind".to_string(), text(&d.kind)),
                ("scope".to_string(), text("full")),
                ("tokenHash".to_string(), text(&d.token_hash)),
                ("createdAt".to_string(), OValue::Num(d.created_at.clone())),
                ("lastSeen".to_string(), num_or_null(&d.last_seen)),
                (
                    "via".to_string(),
                    d.via.as_deref().map_or(OValue::Null, text),
                ),
            ];
            if d.relay_key_shared {
                f.push(("relayKeyShared".to_string(), OValue::Bool(true)));
            }
            OValue::Obj(f)
        })
        .collect();
    OValue::Obj(vec![
        ("version".into(), OValue::Num(Number::from(1))),
        ("legacy".into(), legacy),
        ("devices".into(), OValue::Arr(devices)),
    ])
}

fn coded(code: &'static str, message: impl Into<String>) -> DoorError {
    DoorError {
        code: Some(code),
        message: message.into(),
        data: None,
    }
}

fn bad_param(name: &str) -> DoorError {
    coded(
        "E_BADPARAM",
        format!("missing or invalid parameter: {name}"),
    )
}

fn require_local(c: &Caller) -> Result<(), DoorError> {
    if c.local {
        Ok(())
    } else {
        Err(coded(
            "E_FORBIDDEN",
            "only TermPocket on this PC can do that",
        ))
    }
}

fn id_param(v: Option<&Value>) -> Result<String, DoorError> {
    match v.and_then(Value::as_str) {
        Some(id) if !id.is_empty() && js_len(id) <= 64 => Ok(id.to_string()),
        _ => Err(bad_param("id")),
    }
}

/// The device store.
pub(crate) struct Devices {
    file: Option<PathBuf>,
    log: Log,
    clock: Clock,
    st: Mutex<Store>,
    pending: Mutex<Option<PendingFn>>,
    on_revoke: Mutex<Option<RevokeFn>>,
}

/// The `devices.*` methods (pair.* are pairing's).
pub(crate) const METHODS: [&str; 5] = [
    "devices.list",
    "devices.rename",
    "devices.revoke",
    "devices.kick",
    "devices.legacy",
];

impl Devices {
    /// Loads `file` (`None`: memory only).
    pub(crate) fn new(file: Option<PathBuf>, log: Log, clock: Clock) -> Arc<Devices> {
        let mut st = Store {
            legacy_enabled: true,
            ..Store::default()
        };
        if let Some(file) = &file {
            load(file, &log, &mut st);
        }
        Arc::new(Devices {
            file,
            log,
            clock,
            st: Mutex::new(st),
            pending: Mutex::new(None),
            on_revoke: Mutex::new(None),
        })
    }

    /// Where `devices.list` gets this PC's pending pairing requests.
    pub(crate) fn set_pending_source(&self, f: Option<PendingFn>) {
        *lock(&self.pending) = f;
    }

    /// What runs after `devices.revoke` (the sync transport removes the device's browser sync
    /// device, PROTOCOL.md §10.13).
    pub(crate) fn set_revoke_hook(&self, f: Option<RevokeFn>) {
        *lock(&self.on_revoke) = f;
    }

    /// Writes the file now; a failure is logged, kept dirty and retried by the next flush.
    fn persist(&self, st: &mut Store, why: &str) -> bool {
        let Some(file) = &self.file else {
            st.dirty = false;
            st.warning = None;
            return true;
        };
        match jsonfile::write_atomic(file, &snapshot(st)) {
            Ok(()) => {
                st.on_disk = true;
                st.dirty = false;
                st.warning = None;
                true
            }
            Err(e) => {
                st.dirty = true;
                let shown = file.display();
                self.log
                    .error(&format!("cannot write {shown} ({why}): {e}"));
                false
            }
        }
    }

    /// A change that must be on disk now (kept in memory even if the write fails).
    fn change(&self, st: &mut Store, why: &str) {
        st.dirty = true;
        self.persist(st, why);
    }

    /// Writes pending `seen()` updates (only once the file exists or devices exist).
    pub(crate) fn flush(&self) {
        let mut st = lock(&self.st);
        if st.dirty && (st.on_disk || !st.devices.is_empty()) {
            self.persist(&mut st, "flush");
        }
    }

    /// The last flush (door stop).
    pub(crate) fn dispose(&self) {
        let first = {
            let mut st = lock(&self.st);
            !std::mem::replace(&mut st.disposed, true)
        };
        if first {
            self.flush();
        }
    }

    pub(crate) fn legacy_enabled(&self) -> bool {
        lock(&self.st).legacy_enabled
    }

    pub(crate) fn set_legacy(&self, enabled: bool) {
        let mut st = lock(&self.st);
        if st.legacy_enabled == enabled {
            return;
        }
        st.legacy_enabled = enabled;
        let why = if enabled {
            "legacy pairing on"
        } else {
            "legacy pairing off"
        };
        self.change(&mut st, why);
    }

    /// `{enabled, lastSeen}`.
    fn legacy(&self) -> (bool, Option<Number>) {
        let st = lock(&self.st);
        (st.legacy_enabled, st.legacy_last_seen.clone())
    }

    /// The devices without their token hashes.
    pub(crate) fn list(&self) -> Vec<Value> {
        lock(&self.st).devices.iter().map(Entry::public).collect()
    }

    fn get(&self, id: &str) -> Option<Entry> {
        lock(&self.st).devices.iter().find(|d| d.id == id).cloned()
    }

    /// The number of paired devices.
    pub(crate) fn count(&self) -> usize {
        lock(&self.st).devices.len()
    }

    /// A paired device's stored kind.
    pub(crate) fn kind_of(&self, id: &str) -> Option<String> {
        self.get(id).map(|d| d.kind)
    }

    /// A paired device's stored name (server-authoritative: a rename shows on its open sockets).
    pub(crate) fn name_of(&self, id: &str) -> Option<String> {
        self.get(id).map(|d| d.name)
    }

    /// Pairs a new device: `(device, token)`. The token is returned once and never stored.
    pub(crate) fn mint(
        &self,
        name: &str,
        kind: &str,
        via: &str,
    ) -> Result<(Value, String), DoorError> {
        let clean = clean_name(name);
        if clean.is_empty() {
            return Err(bad_param("name"));
        }
        let random = |e: String| coded("E_IO", e);
        let mut st = lock(&self.st);
        if st.devices.len() >= MAX_DEVICES {
            let msg = format!("too many paired devices ({MAX_DEVICES}): revoke one first");
            return Err(coded("E_BUSY", msg));
        }
        let mut id = new_device_id().map_err(random)?;
        while st.devices.iter().any(|d| d.id == id) {
            id = new_device_id().map_err(random)?;
        }
        let token = format!("{id}.{}", b64url(&random_bytes(32).map_err(random)?));
        let entry = Entry {
            id: id.clone(),
            name: clean,
            kind: if KINDS.contains(&kind) {
                kind
            } else {
                "browser"
            }
            .to_string(),
            token_hash: hash_token(&token),
            created_at: Number::from(self.clock.now()),
            last_seen: None,
            via: VIAS.contains(&via).then(|| via.to_string()),
            relay_key_shared: false,
        };
        let public = entry.public();
        st.devices.push(entry);
        if !self.persist(&mut st, "pair") {
            st.devices.retain(|d| d.id != id);
            let msg = "cannot save the new device: devices.json could not be written";
            return Err(coded("E_IO", msg));
        }
        let (name, kind) = (&public["name"], &public["kind"]);
        let name = name.as_str().unwrap_or_default();
        let kind = kind.as_str().unwrap_or_default();
        self.log
            .info(&format!("device paired: {name} ({kind}, {id})"));
        Ok((public, token))
    }

    /// The device a token belongs to; constant time with respect to the stored hashes (an unknown
    /// id is compared against a dummy hash).
    pub(crate) fn verify(&self, token: &str) -> Option<DeviceAuth> {
        if !device_token_ok(token) {
            return None;
        }
        let id = &token[..28];
        let found = self.get(id);
        let given = hash_token(token);
        let expected = found
            .as_ref()
            .map_or_else(dummy_hash, |d| d.token_hash.clone());
        let ok = ct_eq(expected.as_bytes(), given.as_bytes());
        let d = found.filter(|_| ok)?;
        Some(DeviceAuth {
            device_id: d.id,
            scope: "full".to_string(),
            name: d.name,
            kind: d.kind,
        })
    }

    fn rename(&self, id: &str, name: &str) -> bool {
        let clean = clean_name(name);
        let mut st = lock(&self.st);
        let Some(d) = st.devices.iter_mut().find(|d| d.id == id) else {
            return false;
        };
        if clean.is_empty() {
            return false;
        }
        if d.name != clean {
            d.name = clean;
            self.change(&mut st, "rename");
        }
        true
    }

    fn remove(&self, id: &str) -> Option<Entry> {
        let mut st = lock(&self.st);
        let at = st.devices.iter().position(|d| d.id == id)?;
        let d = st.devices.remove(at);
        self.change(&mut st, "revoke");
        drop(st);
        self.log.info(&format!("device revoked: {} ({id})", d.name));
        Some(d)
    }

    /// `relay.share` to a paired computer succeeded: remembered (written at once).
    pub(crate) fn mark_relay_shared(&self, id: &str) -> bool {
        let mut st = lock(&self.st);
        let Some(d) = st.devices.iter_mut().find(|d| d.id == id) else {
            return false;
        };
        if !d.relay_key_shared {
            d.relay_key_shared = true;
            self.change(&mut st, "relay key shared");
        }
        true
    }

    pub(crate) fn warning(&self) -> Option<String> {
        lock(&self.st).warning.clone()
    }

    /// A device (or `legacy`) connected: `lastSeen`/`via` in memory, written by the next flush.
    pub(crate) fn seen(&self, id: &str, via: &str) {
        let t = Number::from(self.clock.now());
        let mut st = lock(&self.st);
        if id == "legacy" {
            st.legacy_last_seen = Some(t);
            st.dirty = true;
            return;
        }
        let Some(d) = st.devices.iter_mut().find(|d| d.id == id) else {
            return;
        };
        d.last_seen = Some(t);
        if VIAS.contains(&via) {
            d.via = Some(via.to_string());
        }
        st.dirty = true;
    }

    fn row(&self, d: &Value, c: &Caller, cl: &Clients) -> Value {
        let id = d["id"].as_str().unwrap_or_default();
        let mut row = json!({
            "id": d["id"], "name": d["name"], "kind": d["kind"], "scope": d["scope"],
            "createdAt": d["createdAt"], "lastSeen": d["lastSeen"], "via": d["via"],
            "online": online(cl, id) > 0, "current": c.device_id == id,
        });
        if c.local {
            row["relayKeyShared"] = d["relayKeyShared"].clone();
        }
        row
    }

    /// `devices.*` for a caller; `None` for a method that is not one of them.
    pub(crate) async fn call(&self, m: &str, p: Value, c: &Caller, cl: &Clients) -> Option<Reply> {
        let reply = match m {
            "devices.list" => Ok(self.list_for(c, cl)),
            "devices.rename" => self.rename_call(&p, c, cl),
            "devices.revoke" => self.revoke_call(&p, c, cl),
            "devices.kick" => self.kick_call(&p, c, cl),
            "devices.legacy" => self.legacy_call(&p, c, cl),
            _ => return None,
        };
        Some(reply)
    }

    fn list_for(&self, c: &Caller, cl: &Clients) -> Value {
        let (enabled, last_seen) = self.legacy();
        let rows: Vec<Value> = self.list().iter().map(|d| self.row(d, c, cl)).collect();
        let pending = match (c.local, lock(&self.pending).clone()) {
            (true, Some(f)) => f(),
            _ => Vec::new(),
        };
        let you = (!c.device_id.is_empty()).then(|| c.device_id.clone());
        let mut out = json!({
            "devices": rows,
            "legacy": {"enabled": enabled, "lastSeen": last_seen, "online": online(cl, "legacy")},
            "pending": pending,
            "you": you,
        });
        if let Some(w) = self.warning().filter(|_| c.local) {
            out["warning"] = Value::from(w);
        }
        out
    }

    fn rename_call(&self, p: &Value, c: &Caller, cl: &Clients) -> Reply {
        require_local(c)?;
        let id = id_param(p.get("id"))?;
        if self.get(&id).is_none() {
            return Err(no_device(&id));
        }
        let name = clean_device(p.get("name"));
        if name.is_empty() {
            return Err(bad_param("name"));
        }
        self.rename(&id, &name);
        cl.notify_local("devices.changed", json!({}));
        let d = self.get(&id).map(|d| d.public()).unwrap_or(Value::Null);
        Ok(self.row(&d, c, cl))
    }

    fn revoke_call(&self, p: &Value, c: &Caller, cl: &Clients) -> Reply {
        let id = id_param(p.get("id"))?;
        if !c.local && c.device_id != id {
            let msg = "only this PC or that device itself can do that";
            return Err(coded("E_FORBIDDEN", msg));
        }
        let Some(d) = self.remove(&id) else {
            return Err(no_device(&id));
        };
        let hook = lock(&self.on_revoke).clone();
        if let Some(f) = hook {
            f(&id);
        }
        let closed = cl.close_device(&id, CLOSE_UNAUTHORIZED, "revoked", Some(c.client.as_str()));
        let by = if c.device_id == id {
            "itself"
        } else {
            "this PC"
        };
        let name = &d.name;
        self.log.info(&format!(
            "device revoked: {name} ({id}) by {by}; {closed} socket(s) closed"
        ));
        cl.notify_local("devices.changed", json!({}));
        let shared = d.relay_key_shared;
        Ok(json!({"revoked": true, "closed": closed, "relayKeyShared": shared}))
    }

    fn kick_call(&self, p: &Value, c: &Caller, cl: &Clients) -> Reply {
        require_local(c)?;
        let id = id_param(p.get("id"))?;
        if id != "legacy" && self.get(&id).is_none() {
            return Err(no_device(&id));
        }
        let closed = cl.close_device(&id, 1000, "kicked", Some(c.client.as_str()));
        self.log
            .info(&format!("kicked {id}: {closed} socket(s) closed"));
        cl.notify_local("devices.changed", json!({}));
        Ok(json!({ "closed": closed }))
    }

    fn legacy_call(&self, p: &Value, c: &Caller, cl: &Clients) -> Reply {
        require_local(c)?;
        let Some(enabled) = p.get("enabled").and_then(Value::as_bool) else {
            return Err(bad_param("enabled"));
        };
        self.set_legacy(enabled);
        let closed = if enabled {
            0
        } else {
            cl.close_legacy(CLOSE_UNAUTHORIZED, LEGACY_OFF)
        };
        let state = if enabled { "on" } else { "off" };
        let tail = if closed > 0 {
            format!("; {closed} connection(s) closed")
        } else {
            String::new()
        };
        self.log
            .info(&format!("legacy pairing turned {state}{tail}"));
        cl.notify_local("devices.changed", json!({}));
        Ok(json!({"enabled": self.legacy_enabled(), "closed": closed}))
    }
}

fn no_device(id: &str) -> DoorError {
    coded("E_NODEVICE", format!("unknown device {id}"))
}

/// The open sockets of a device (`legacy`: master-token sockets of other devices), the self-test
/// excluded.
fn online(cl: &Clients, id: &str) -> usize {
    let list = cl.list();
    list.iter()
        .filter(|c| c.device_id == id && !c.selftest)
        .count()
}

/// devices.js `load`.
fn load(file: &Path, log: &Log, st: &mut Store) {
    let shown = file.display();
    let text = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            st.warning = Some(CORRUPT_WARNING.to_string());
            log.error(&format!(
                "cannot read {shown}: {e}; paired devices are not available and legacy pairing is on"
            ));
            return;
        }
    };
    let doc = String::from_utf8(text)
        .ok()
        .and_then(|t| jsonfile::parse(&t).ok());
    let valid = doc.as_ref().is_some_and(|d| {
        matches!(d, OValue::Obj(_))
            && d.get("version").and_then(as_num) == Some(1.0)
            && matches!(d.get("devices"), Some(OValue::Arr(_)))
    });
    let Some(doc) = doc.filter(|_| valid) else {
        let aside = PathBuf::from(format!("{}.corrupt", file.display()));
        if let Err(e) = std::fs::rename(file, &aside) {
            log.warn(&format!("cannot move the damaged {shown} aside: {e}"));
        }
        st.warning = Some(CORRUPT_WARNING.to_string());
        log.error(&format!(
            "{shown} is damaged (moved to {}): paired devices were reset, legacy pairing is on; \
             computers paired by code must pair again",
            aside.display()
        ));
        return;
    };
    st.on_disk = true;
    let legacy = doc.get("legacy").filter(|l| matches!(l, OValue::Obj(_)));
    st.legacy_enabled = legacy.and_then(|l| l.get("enabled")) != Some(&OValue::Bool(false));
    st.legacy_last_seen = finite(legacy.and_then(|l| l.get("lastSeen")));
    let mut dropped = 0usize;
    if let Some(OValue::Arr(items)) = doc.get("devices") {
        for raw in items {
            match sanitize(raw) {
                Some(d) if !st.devices.iter().any(|x| x.id == d.id) => st.devices.push(d),
                _ => dropped += 1,
            }
        }
    }
    if dropped > 0 {
        let what = if dropped == 1 { "entry" } else { "entries" };
        log.warn(&format!("{shown}: {dropped} invalid device {what} ignored"));
    }
}

fn as_num(v: &OValue) -> Option<f64> {
    match v {
        OValue::Num(n) => n.as_f64(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("tp-door-devices-{name}-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn quiet() -> Log {
        Log::with_debug(Arc::new(|_l: &str| {}), false)
    }

    #[test]
    fn a_missing_file_is_written_on_the_first_change_only() {
        let dir = temp("missing");
        let file = dir.join("devices.json");
        let store = Devices::new(Some(file.clone()), quiet(), Clock::default());
        assert!(store.legacy_enabled());
        store.seen("legacy", "direct");
        store.flush();
        assert!(!file.exists(), "nothing paired: the file is not created");
        let (device, token) = store.mint("  My\u{7}Phone ", "phone", "relay").unwrap();
        assert_eq!(device["name"], "MyPhone");
        assert!(device_token_ok(&token));
        let text = std::fs::read_to_string(&file).unwrap();
        // devices.js order: version, legacy {enabled, lastSeen}, then each device's keys.
        let key = |k: &str, from: usize| from + text[from..].find(&format!("\"{k}\"")).unwrap();
        assert!(key("version", 0) < key("legacy", 0) && key("legacy", 0) < key("devices", 0));
        let devices = key("devices", 0);
        let order = "id name kind scope tokenHash createdAt lastSeen via";
        let at: Vec<usize> = order.split(' ').map(|k| key(k, devices)).collect();
        assert!(at.windows(2).all(|w| w[0] < w[1]), "{text}");
        assert!(!text.contains(&token), "the token is never stored");
        let auth = store.verify(&token).unwrap();
        assert_eq!(auth.kind, "phone");
        assert_eq!(auth.name, "MyPhone");
        let wrong = format!("{}{}", &token[..29], "A".repeat(43));
        assert!(store.verify(&wrong).is_none());
        let reloaded = Devices::new(Some(file.clone()), quiet(), Clock::default());
        assert_eq!(reloaded.list(), store.list());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_file_is_moved_aside_with_a_warning() {
        let dir = temp("corrupt");
        let file = dir.join("devices.json");
        std::fs::write(&file, "{\"version\":2,\"devices\":[]}").unwrap();
        let store = Devices::new(Some(file.clone()), quiet(), Clock::default());
        assert_eq!(store.warning().as_deref(), Some(CORRUPT_WARNING));
        assert!(store.legacy_enabled());
        assert!(dir.join("devices.json.corrupt").exists());
        store.set_legacy(false);
        assert_eq!(store.warning(), None, "a successful write clears it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn entries_are_sanitised_and_bom_tolerated() {
        let dir = temp("sanitise");
        let file = dir.join("devices.json");
        let id = format!("d_{}", "A".repeat(26));
        let hash = "h".repeat(43);
        let text = format!(
            "\u{feff}{{\"version\":1,\"legacy\":{{\"enabled\":false,\"lastSeen\":5}},\"devices\":[\
             {{\"id\":\"{id}\",\"tokenHash\":\"{hash}\",\"kind\":\"tablet\",\"via\":\"x\",\
             \"createdAt\":1.5,\"relayKeyShared\":true}},{{\"id\":\"{id}\",\"tokenHash\":\"{hash}\"}},\
             {{\"id\":\"bad\",\"tokenHash\":\"{hash}\"}}]}}"
        );
        std::fs::write(&file, text).unwrap();
        let store = Devices::new(Some(file), quiet(), Clock::default());
        assert!(!store.legacy_enabled());
        let list = store.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["name"], "Unnamed device");
        assert_eq!(list[0]["kind"], "browser");
        assert_eq!(list[0]["via"], Value::Null);
        assert_eq!(list[0]["createdAt"], 1.5);
        assert_eq!(list[0]["relayKeyShared"], true);
        assert_eq!(store.kind_of(&id).as_deref(), Some("browser"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_write_rolls_a_mint_back() {
        let dir = temp("rollback");
        let file = dir.join("missing-folder").join("devices.json");
        let store = Devices::new(Some(file), quiet(), Clock::default());
        let e = store.mint("Phone", "phone", "direct").unwrap_err();
        assert_eq!(e.code, Some("E_IO"));
        assert_eq!(store.count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_revoke_and_relay_shared() {
        let store = Devices::new(None, quiet(), Clock::default());
        let (d, token) = store.mint("Laptop", "computer", "tailscale").unwrap();
        let id = d["id"].as_str().unwrap().to_string();
        assert!(store.rename(&id, " Work laptop "));
        assert_eq!(store.name_of(&id).as_deref(), Some("Work laptop"));
        assert!(!store.rename(&id, "\u{1}"));
        assert!(store.mark_relay_shared(&id));
        assert!(!store.mark_relay_shared("d_nope"));
        store.seen(&id, "relay");
        assert_eq!(store.get(&id).unwrap().via.as_deref(), Some("relay"));
        let removed = store.remove(&id).unwrap();
        assert!(removed.relay_key_shared);
        assert!(store.verify(&token).is_none());
    }

    #[test]
    fn a_revoke_runs_the_hook() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let store = Devices::new(None, quiet(), Clock::default());
            let (d, _) = store.mint("Tablet", "browser", "relay").unwrap();
            let id = d["id"].as_str().unwrap().to_string();
            let seen: Arc<Mutex<Vec<String>>> = Arc::default();
            let s2 = Arc::clone(&seen);
            let hook: RevokeFn = Arc::new(move |id: &str| {
                s2.lock().unwrap().push(id.to_string());
            });
            store.set_revoke_hook(Some(hook));
            let clients = Clients::new(quiet());
            let me = Caller {
                local: true,
                ..Caller::default()
            };
            let p = json!({ "id": id });
            let out = store.revoke_call(&p, &me, &clients).unwrap();
            assert_eq!(out["revoked"], true);
            assert_eq!(*seen.lock().unwrap(), vec![id.clone()]);
            // An unknown device: no hook.
            assert!(store.revoke_call(&p, &me, &clients).is_err());
            assert_eq!(seen.lock().unwrap().len(), 1);
        });
    }

    /// agent/test/vectors/devices.json (m67 §11.2; shared with devices.test.mjs).
    #[test]
    fn the_shared_device_vectors() {
        let text = include_str!("../../../agent/test/vectors/devices.json");
        let v: Value = serde_json::from_str(text).unwrap();
        let cases = &v["cases"];
        let k = &cases["constants"][0];
        assert_eq!(k["maxDevices"].as_u64(), Some(MAX_DEVICES as u64));
        assert_eq!(k["kinds"], json!(KINDS));
        assert_eq!(k["vias"], json!(VIAS));
        assert_eq!(k["corruptWarning"].as_str(), Some(CORRUPT_WARNING));
        for c in cases["names"].as_array().unwrap() {
            let got = clean_device(Some(&c["in"]));
            assert_eq!(Some(got.as_str()), c["out"].as_str(), "{c}");
        }
        for c in cases["tokens"].as_array().unwrap() {
            let token = c["token"].as_str().unwrap();
            assert_eq!(Some(device_token_ok(token)), c["valid"].as_bool(), "{c}");
        }
        for c in cases["ids"].as_array().unwrap() {
            let id = c["id"].as_str().unwrap();
            assert_eq!(Some(device_id_ok(id)), c["valid"].as_bool(), "{c}");
        }
        for c in cases["hashes"].as_array().unwrap() {
            let got = hash_token(c["token"].as_str().unwrap());
            assert_eq!(Some(got.as_str()), c["tokenHash"].as_str(), "{c}");
        }
    }

    #[test]
    fn names_are_cleaned_like_devices_js() {
        assert_eq!(clean_name("  a\u{9f}b\u{0}  "), "ab");
        let long = "😀".repeat(40);
        let cut = clean_name(&long);
        assert_eq!(cut.chars().count(), 32, "64 UTF-16 units, pairs kept whole");
        assert_eq!(clean_device(Some(&Value::from(5))), "");
        assert!(!device_token_ok("d_short.x"));
    }
}
