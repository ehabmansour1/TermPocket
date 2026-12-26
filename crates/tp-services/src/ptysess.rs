//! The terminals as the engines see them (PROTOCOL.md §10.17): the host's sessions, the
//! engines' attachments with their visibility, the size owner, the routing of `pty.data`, and
//! the `pty.changed` / `pty.exit` / `pty.resync` events.
//!
//! Lock rules: `core.pty` is taken alone, or before the host link's lock (a leaf). Lines for one
//! engine link are queued while it is held, so an attach reply and the data behind it keep their
//! order (§7.2); broadcasts, ptylinks and Recent are updated after it is released.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tokio::sync::mpsc::UnboundedSender;

use crate::error::{SvcError, SvcResult};
use crate::ptyhost::{args, ask, HostErr, HostLink, Pending, Reply};
use crate::ptylinks::LiveKey;
use crate::svccore::{to_line, touch_recent, Caller, Core};
use crate::util::{lock, str_of};

/// Bursts of changes become one `pty.changed`.
const CHANGED_COALESCE: Duration = Duration::from_millis(50);
/// A batch that only changes program titles waits this long: every `pty.changed` carries the
/// whole list to every phone over the relay, and a spinner in a title changes every second.
const TITLE_COALESCE: Duration = Duration::from_secs(1);
/// The title keys of a pty2 Session (PROTOCOL §10.17), kept from the last value when a v1 `meta`
/// (the Node host's Meta1) has none.
const TITLE_KEYS: [&str; 2] = ["titleSet", "programTitle"];
/// A session nobody shows any more stays subscribed this long.
const UNSUB_LINGER: Duration = Duration::from_secs(5);
/// A killed terminal's `pty.exit` goes out after this time when the host never reports it.
const KILL_EXIT_FALLBACK: Duration = Duration::from_secs(3);
/// `pty.input` takes at most this many UTF-16 units (as the Node agent counted).
const MAX_INPUT_UNITS: usize = 1_048_576;
/// A title is cut to this many UTF-16 units.
const TITLE_MAX: usize = 200;
/// The prefix of the engine's VS Code pseudo clients.
const PSEUDO_PREFIX: &str = "vs:";
/// A Session's `claude.args`: at most this many strings.
const CLAUDE_ARGS_MAX: usize = 32;

/// Who owns a terminal's size (§7.2), with the rank it claimed with (policy "rank").
#[derive(Clone, Debug, PartialEq)]
struct Owner {
    link: u64,
    client: String,
    json: Value,
    rank: u8,
    /// [`device_key`] of the owner.
    device: String,
}

impl Owner {
    fn of(caller: &Caller, rank: u8) -> Owner {
        let json = match caller.client.strip_prefix(PSEUDO_PREFIX) {
            Some(window) => json!({
                "kind": "vscode",
                "windowId": window,
                "device": caller.device,
                "rank": rank,
            }),
            None => json!({
                "kind": "client",
                "clientId": caller.client,
                "device": caller.device,
                "deviceId": caller.device_id,
                "rank": rank,
            }),
        };
        Owner {
            link: caller.link,
            client: caller.client.clone(),
            json,
            rank,
            device: device_key(caller),
        }
    }
}

/// The device that created a terminal (`pty.create`'s caller). Not kept across a host restart.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Creator {
    /// [`device_key`] of the creator.
    device: String,
    /// `{deviceId, device}`, as the Session shows it.
    json: Value,
}

impl Creator {
    pub(crate) fn of(caller: &Caller) -> Creator {
        Creator {
            device: device_key(caller),
            json: json!({"deviceId": caller.device_id, "device": caller.device}),
        }
    }
}

/// How a claim takes the size: `Take` always (an explicit fit, the legacy `pty.resize`), `Auto`
/// only when the caller's rank allows it ([`may_auto`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Claim {
    Take,
    Auto,
}

/// A device as the size rule tells devices apart: a paired device by its id, others (this PC's
/// own "local", a legacy token) by id and name, as workspace members are keyed.
fn device_key(c: &Caller) -> String {
    if c.device_id.starts_with("d_") {
        return c.device_id.clone();
    }
    format!("{}\n{}", c.device_id, c.device)
}

/// The caller's size rank for a terminal: 2 = a client on this PC (loopback, VS Code windows
/// included), 1 = the device that created it, 0 = any other.
fn rank(caller: &Caller, s: &Sess) -> u8 {
    if caller.local {
        return 2;
    }
    let key = device_key(caller);
    if s.creator.as_ref().is_some_and(|c| c.device == key) {
        return 1;
    }
    0
}

/// Whether an automatic claim (show, focus, a pane resize) may take the size. The current owner
/// may always follow its own pane. Otherwise it needs rank 1 or more and: no owner, a higher
/// rank than the owner's, or the same rank from the same device. A hidden owner keeps the size;
/// a dormant terminal is never owned.
fn may_auto(s: &Sess, caller: &Caller) -> bool {
    if s.dormant() {
        return false;
    }
    let same = |o: &Owner| o.link == caller.link && o.client == caller.client;
    if s.owner.as_ref().is_some_and(same) {
        return true;
    }
    let r = rank(caller, s);
    if r == 0 {
        return false;
    }
    match &s.owner {
        None => true,
        Some(o) => r > o.rank || (r == o.rank && o.device == device_key(caller)),
    }
}

/// One terminal of the host.
struct Sess {
    /// Meta1 (pipe v1) or Meta2 (v2), as the host last described it.
    meta: Map<String, Value>,
    ws: Option<String>,
    /// The VS Code window that mirrors it (the engine's `pty.mirror`).
    mirror: Option<String>,
    owner: Option<Owner>,
    creator: Option<Creator>,
    /// The bell rang since the last input (computed here on pipe v1 only).
    attention: bool,
    /// This connection is subscribed to its data (v2).
    subbed: bool,
    /// Bumped to cancel a pending unsubscribe.
    linger: u64,
    /// The highest `seq` seen from the host.
    fwd: Option<u64>,
}

impl Sess {
    fn new(meta: Map<String, Value>) -> Sess {
        Sess {
            meta,
            ws: None,
            mirror: None,
            owner: None,
            creator: None,
            attention: false,
            subbed: false,
            linger: 0,
            fwd: None,
        }
    }

    fn created_at(&self) -> u64 {
        created_at_of(&self.meta)
    }

    fn exited(&self) -> bool {
        self.meta.get("exited").and_then(Value::as_bool) == Some(true)
    }

    fn dormant(&self) -> bool {
        self.meta.get("dormant").is_some_and(Value::is_object)
    }

    fn has_pid(&self) -> bool {
        let pid = self.meta.get("pid").and_then(Value::as_u64);
        pid.is_some_and(|p| p > 0)
    }

    fn size(&self) -> (i64, i64) {
        let cols = self.meta.get("cols").and_then(Value::as_i64);
        let rows = self.meta.get("rows").and_then(Value::as_i64);
        (cols.unwrap_or(0), rows.unwrap_or(0))
    }

    fn attention(&self) -> bool {
        self.attention || self.meta.get("attention").and_then(Value::as_bool) == Some(true)
    }

    fn seq(&self) -> Option<u64> {
        let host = self.meta.get("seq").and_then(Value::as_u64);
        match (host, self.fwd) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }

    /// The Session object of §10.17.
    fn json(&self) -> Value {
        let m = &self.meta;
        let get = |k: &str| m.get(k).cloned().unwrap_or(Value::Null);
        let created = get("createdAt");
        let started = m.get("startedAt").cloned();
        let started = started.unwrap_or_else(|| created.clone());
        let mirror = self.mirror.as_ref().map(|w| json!({"windowId": w}));
        let owner = self.owner.as_ref().map(|o| o.json.clone());
        let creator = self.creator.as_ref().map(|c| c.json.clone());
        let profile = m.get("profile").cloned().unwrap_or_else(|| json!("shell"));
        let busy = m.get("busy").and_then(Value::as_bool) == Some(true);
        let claude = m.get("claude").filter(|c| c.is_object()).map(claude_json);
        let title_set = m.get("titleSet").and_then(Value::as_bool) == Some(true);
        let program_title = m.get("programTitle").filter(|t| t.is_string()).cloned();
        let conpty = m.get("conpty").filter(|t| t.is_string()).cloned();
        json!({
            "id": get("id"),
            "title": get("title"),
            "shell": get("shell"),
            "cwd": get("cwd"),
            "cols": get("cols"),
            "rows": get("rows"),
            "pid": get("pid"),
            "createdAt": created,
            "exited": self.exited(),
            "exitCode": get("exitCode"),
            "mirror": mirror,
            "attention": self.attention(),
            "ws": self.ws,
            "uid": get("uid"),
            "startedAt": started,
            "seq": self.seq(),
            "mirrorWindowId": get("mirrorWindowId"),
            "size": {
                "cols": get("cols"),
                "rows": get("rows"),
                "owner": owner,
                "creator": creator,
                "policy": "rank",
            },
            "dormant": get("dormant"),
            "restored": get("restored"),
            "profile": profile,
            "cwdNow": get("cwdNow"),
            "busy": busy,
            "claude": claude,
            "titleSet": title_set,
            "programTitle": program_title,
            "conpty": conpty,
        })
    }
}

/// The Session's `claude`: what the host knows, without its source. 2.4 (handoff, C7) also passes
/// `cwd`, `configDir`, `resumeWaiting` and the carried `args` (strings, at most 32) when the host
/// has them.
fn claude_json(c: &Value) -> Value {
    let mut out = Map::new();
    for key in ["running", "sessionId"] {
        let v = c.get(key).cloned().unwrap_or(Value::Null);
        out.insert(key.to_string(), v);
    }
    for key in ["cwd", "configDir"] {
        if let Some(v) = c.get(key).filter(|v| v.is_string()) {
            out.insert(key.to_string(), v.clone());
        }
    }
    if let Some(v) = c.get("resumeWaiting").filter(|v| v.is_boolean()) {
        out.insert("resumeWaiting".to_string(), v.clone());
    }
    if let Some(list) = c.get("args").and_then(Value::as_array) {
        let strings = list.iter().filter(|a| a.is_string()).take(CLAUDE_ARGS_MAX);
        out.insert("args".to_string(), Value::Array(strings.cloned().collect()));
    }
    Value::Object(out)
}

fn created_at_of(meta: &Map<String, Value>) -> u64 {
    meta.get("createdAt").and_then(Value::as_u64).unwrap_or(0)
}

/// One engine client showing (or having shown) a terminal.
struct Att {
    link: u64,
    client: String,
    id: String,
    tx: UnboundedSender<String>,
    visible: bool,
    /// Routing: `pty.data` with a `seq` above this goes to the client (v1: any, once set).
    from: Option<u64>,
    /// Which attach request this attachment waits for.
    epoch: u64,
}

impl Att {
    fn is(&self, link: u64, client: &str, id: &str) -> bool {
        self.link == link && self.client == client && self.id == id
    }

    /// The attachment that waits for attach request `epoch`.
    fn waits(&self, key: &AttKey, epoch: u64) -> bool {
        self.is(key.link, &key.client, &key.id) && self.epoch == epoch
    }

    /// Another client's visible attachment of `id`.
    fn other_viewer(&self, id: &str, link: u64, client: &str) -> bool {
        let mine = self.link == link && self.client == client;
        self.id == id && self.visible && !mine
    }
}

/// `(link, client, session id)` of an attachment.
struct AttKey {
    link: u64,
    client: String,
    id: String,
}

/// The terminals and their attachments.
#[derive(Default)]
pub(crate) struct State {
    sess: HashMap<String, Sess>,
    atts: Vec<Att>,
    /// The host speaks pipe v2 (termpocket-ptyd).
    v2: bool,
    /// A host is connected (else the list is the last one known).
    up: bool,
    host_pid: u64,
    /// When the pending `pty.changed` goes out (None: none pending).
    changed_due: Option<Instant>,
    /// Removed with `pty.kill`; their `pty.exit` is still to be reported.
    killed: HashSet<String>,
    epoch: u64,
    /// A `list` refresh is running.
    listing: bool,
}

/// What to do once `core.pty` is released.
#[derive(Default)]
struct Fx {
    changed: bool,
    /// The change is a program title only (`pty.changed` may wait `TITLE_COALESCE`).
    title_only: bool,
    exits: Vec<Value>,
    link: Option<(String, String, u64)>,
    unlink: Option<String>,
    sync: Option<LinkSync>,
    /// Sessions that appeared on their own: look up their workspace.
    found: Vec<(String, u64)>,
    refresh: bool,
    linger: Vec<(String, u64)>,
}

/// The sets ptylinks keeps in step with the sessions.
struct LinkSync {
    attention: Vec<String>,
    dormant: Vec<String>,
    keys: Vec<LiveKey>,
}

impl State {
    fn sync(&self) -> Option<LinkSync> {
        if !self.up {
            return None;
        }
        let mut attention = Vec::new();
        let mut dormant = Vec::new();
        let mut keys = Vec::new();
        for (id, s) in &self.sess {
            if s.attention() {
                attention.push(id.clone());
            }
            if s.dormant() {
                dormant.push(id.clone());
            }
            keys.push(LiveKey {
                id: id.clone(),
                created_at: s.created_at(),
                exited: s.exited(),
                dormant: s.dormant(),
            });
        }
        Some(LinkSync {
            attention,
            dormant,
            keys,
        })
    }

    /// Every session, oldest first (optionally only those of `ws`).
    fn list(&self, ws: Option<&str>) -> Vec<Value> {
        let mut all: Vec<&Sess> = self.sess.values().collect();
        all.sort_by_key(|s| (s.created_at(), id_number(&s.meta)));
        let wanted = all.into_iter();
        let wanted = wanted.filter(|s| ws.is_none() || s.ws.as_deref() == ws);
        wanted.map(Sess::json).collect()
    }

    fn visible(&self, id: &str) -> bool {
        self.atts.iter().any(|a| a.id == id && a.visible)
    }

    /// Schedules the unsubscribe of `id` when nobody shows it any more (v2).
    fn linger(&mut self, id: &str, fx: &mut Fx) {
        if !self.v2 || self.visible(id) {
            return;
        }
        let Some(s) = self.sess.get_mut(id) else {
            return;
        };
        if s.subbed {
            s.linger += 1;
            fx.linger.push((id.to_string(), s.linger));
        }
    }

    /// The owner left: the size stays, nobody owns it.
    fn release(&mut self, link: u64, client: Option<&str>, fx: &mut Fx) {
        for s in self.sess.values_mut() {
            let Some(owner) = &s.owner else {
                continue;
            };
            if owner.link == link && client.is_none_or(|c| owner.client == c) {
                s.owner = None;
                fx.changed = true;
            }
        }
    }

    /// The claim of §7.2: `caller` owns the size (not of a dormant terminal), and the host
    /// resizes when it differs. An `Auto` claim that the caller's rank does not allow changes
    /// nothing. True when the session changed.
    fn claim(
        &mut self,
        host: &HostLink,
        id: &str,
        caller: &Caller,
        size: (i64, i64),
        mode: Claim,
    ) -> bool {
        let Some(s) = self.sess.get_mut(id) else {
            return false;
        };
        if mode == Claim::Auto && !may_auto(s, caller) {
            return false;
        }
        let rank = rank(caller, s);
        let owner = (!s.dormant()).then(|| Owner::of(caller, rank));
        let mut changed = s.owner != owner;
        s.owner = owner;
        if s.size() != size {
            s.meta.insert("cols".to_string(), Value::from(size.0));
            s.meta.insert("rows".to_string(), Value::from(size.1));
            if !s.exited() || s.dormant() {
                let resize = json!({"sid": id, "cols": size.0, "rows": size.1});
                let _ = host.send("resize", args(resize));
            }
            changed = true;
        }
        changed
    }

    /// Replaces a session's meta; a different `createdAt` is another terminal under the same id.
    fn put_meta(&mut self, id: &str, meta: &Map<String, Value>) {
        match self.sess.get_mut(id) {
            Some(s) if s.created_at() == created_at_of(meta) => {
                let mut next = meta.clone();
                for k in TITLE_KEYS {
                    if let (false, Some(v)) = (next.contains_key(k), s.meta.get(k)) {
                        next.insert(k.to_string(), v.clone());
                    }
                }
                s.meta = next;
            }
            _ => {
                self.sess.insert(id.to_string(), Sess::new(meta.clone()));
                self.atts.retain(|a| a.id != id);
            }
        }
    }

    fn on_data(&mut self, sid: &str, msg: &Value) -> Fx {
        let mut fx = Fx::default();
        let Some(d) = msg.get("d").and_then(Value::as_str) else {
            return fx;
        };
        let seq = msg.get("seq").and_then(Value::as_u64);
        let v2 = self.v2;
        let Some(s) = self.sess.get_mut(sid) else {
            fx.refresh = !self.killed.contains(sid);
            return fx;
        };
        if let Some(seq) = seq {
            s.fwd = Some(s.fwd.map_or(seq, |f| f.max(seq)));
        }
        let rang = !v2 && !s.attention && has_bell(d);
        if rang {
            s.attention = true;
            fx.changed = true;
            fx.sync = self.sync();
        }
        route(self, sid, d, seq);
        fx
    }

    fn on_exit(&mut self, sid: &str, msg: &Value) -> Fx {
        let mut fx = Fx::default();
        let code = msg.get("exitCode").filter(|c| c.is_i64() || c.is_u64());
        let code = code.cloned().unwrap_or(Value::Null);
        if self.killed.remove(sid) {
            fx.exits.push(json!({"id": sid, "exitCode": code}));
            return fx;
        }
        let Some(s) = self.sess.get_mut(sid) else {
            return fx;
        };
        if s.exited() {
            return fx;
        }
        s.meta.insert("exited".to_string(), Value::Bool(true));
        s.meta.insert("exitCode".to_string(), code.clone());
        if let Some(signal) = msg.get("signal") {
            s.meta.insert("signal".to_string(), signal.clone());
        }
        s.attention = false;
        fx.exits.push(json!({"id": sid, "exitCode": code}));
        fx.changed = true;
        fx.sync = self.sync();
        fx
    }

    fn on_pid(&mut self, sid: &str, msg: &Value) -> Fx {
        let mut fx = Fx::default();
        let pid = msg.get("pid").filter(|p| p.is_u64());
        if let (Some(s), Some(pid)) = (self.sess.get_mut(sid), pid) {
            s.meta.insert("pid".to_string(), pid.clone());
            fx.changed = true;
        }
        fx
    }

    fn on_meta(&mut self, sid: &str, msg: &Value) -> Fx {
        let mut fx = Fx::default();
        let Some(meta) = msg.get("session").and_then(Value::as_object) else {
            return fx;
        };
        if self.killed.contains(sid) {
            return fx;
        }
        if !self.sess.contains_key(sid) {
            // A late `meta` of a terminal that ended and left (a kill, then the host's
            // coalesced meta after its `removed`) must not bring it back.
            let ended = meta.get("exited").and_then(Value::as_bool) == Some(true);
            let dormant = meta.get("dormant").is_some_and(Value::is_object);
            if ended && !dormant {
                return fx;
            }
            fx.found.push((sid.to_string(), created_at_of(meta)));
        }
        let before = self.sess.get(sid).map(|s| s.meta.clone());
        self.put_meta(sid, meta);
        let after = self.sess.get(sid).map(|s| &s.meta);
        fx.title_only = match (before, after) {
            (Some(b), Some(a)) => only_program_title(&b, a),
            _ => false,
        };
        fx.changed = true;
        fx.sync = self.sync();
        fx
    }

    /// The Node host's `title` event (PROTOCOL §10.17; it sends it only after `titles`).
    fn on_title(&mut self, sid: &str, msg: &Value) -> Fx {
        let mut fx = Fx::default();
        if let Some(s) = self.sess.get_mut(sid) {
            fx.title_only = set_titles(&mut s.meta, msg);
            fx.changed = true;
        }
        fx
    }

    fn on_removed(&mut self, sid: &str) -> Fx {
        let mut fx = Fx::default();
        if self.sess.remove(sid).is_some() {
            self.atts.retain(|a| a.id != sid);
            fx.changed = true;
            fx.sync = self.sync();
        }
        fx
    }
}

/// The number part of `pN` (for the list order).
fn id_number(meta: &Map<String, Value>) -> u64 {
    let id = meta.get("id").and_then(Value::as_str).unwrap_or_default();
    let digits = id.trim_start_matches(|c: char| !c.is_ascii_digit());
    digits.parse().unwrap_or(0)
}

/// Queues `pty.data` to every attachment of `id` that routes it: one line per engine link.
fn route(st: &State, id: &str, d: &str, seq: Option<u64>) {
    let mut groups: Vec<(u64, &UnboundedSender<String>, Vec<&str>)> = Vec::new();
    for att in &st.atts {
        if att.id != id || !att.visible {
            continue;
        }
        let Some(from) = att.from else {
            continue;
        };
        if seq.is_some_and(|s| s <= from) {
            continue;
        }
        match groups.iter_mut().find(|g| g.0 == att.link) {
            Some(group) => group.2.push(&att.client),
            None => groups.push((att.link, &att.tx, vec![att.client.as_str()])),
        }
    }
    for (_, tx, to) in groups {
        let p = json!({"id": id, "d": d, "seq": seq});
        let frame = json!({"t": "evt", "ev": "pty.data", "p": p, "to": to});
        if let Some(line) = to_line(&frame) {
            let _ = tx.send(line);
        }
    }
}

/// Queues an event to every attachment of `id` (whatever its visibility).
fn tell_attached(st: &State, id: &str, ev: &str, p: &Value) {
    let mut groups: Vec<(u64, &UnboundedSender<String>, Vec<&str>)> = Vec::new();
    for att in st.atts.iter().filter(|a| a.id == id) {
        match groups.iter_mut().find(|g| g.0 == att.link) {
            Some(group) => group.2.push(&att.client),
            None => groups.push((att.link, &att.tx, vec![att.client.as_str()])),
        }
    }
    for (_, tx, to) in groups {
        let frame = json!({"t": "evt", "ev": ev, "p": p, "to": to});
        if let Some(line) = to_line(&frame) {
            let _ = tx.send(line);
        }
    }
}

/// Runs the effects of a change, with no lock held.
fn apply(core: &Arc<Core>, fx: Fx) {
    for exit in fx.exits {
        core.emit_all("pty.exit", exit);
    }
    let mut presence = false;
    let touches_links = fx.link.is_some() || fx.unlink.is_some() || fx.sync.is_some();
    if touches_links {
        let mut errors = Vec::new();
        {
            let mut links = lock(&core.ptylinks);
            let mut saved = Vec::new();
            if let Some((id, ws, at)) = &fx.link {
                saved.push(links.link(id, ws, *at));
            }
            if let Some(id) = &fx.unlink {
                saved.push(links.unlink(id));
            }
            if let Some(sync) = fx.sync {
                presence |= links.set_attention(sync.attention);
                presence |= links.set_dormant(sync.dormant);
                saved.push(links.retain_live(&sync.keys));
            }
            for result in saved {
                match result {
                    Ok(changed) => presence |= changed,
                    Err(line) => errors.push(line),
                }
            }
        }
        for line in &errors {
            core.log(line);
        }
        presence |= !errors.is_empty();
    }
    if !fx.found.is_empty() {
        presence |= adopt_links(core, &fx.found);
    }
    if presence {
        touch_recent(core);
    }
    for (id, token) in fx.linger {
        schedule_unsub(core, id, token);
    }
    if fx.refresh {
        refresh(core);
    }
    if fx.changed || presence {
        changed(core, fx.title_only && !presence);
    }
}

/// `a` and `b` differ in `programTitle` at most (and in `seq`, which moves with every output: a
/// ptyd `meta` that changes the program title always carries a newer one).
fn only_program_title(a: &Map<String, Value>, b: &Map<String, Value>) -> bool {
    let rest = |m: &Map<String, Value>| {
        let mut m = m.clone();
        m.remove("programTitle");
        m.remove("seq");
        m
    };
    rest(a) == rest(b)
}

/// Takes `titleSet` / `programTitle` of a Node host's `title` event or `titles` reply into
/// `meta`; true when only the program title could have changed.
fn set_titles(meta: &mut Map<String, Value>, from: &Value) -> bool {
    let title_set = from.get("titleSet").and_then(Value::as_bool) == Some(true);
    let program = from.get("programTitle").filter(|t| t.is_string()).cloned();
    let was_set = meta.get("titleSet").and_then(Value::as_bool) == Some(true);
    meta.insert("titleSet".to_string(), Value::Bool(title_set));
    meta.insert("programTitle".to_string(), program.unwrap_or(Value::Null));
    was_set == title_set
}

/// Sessions that appeared without a spawn of ours take the workspace their link names.
fn adopt_links(core: &Arc<Core>, found: &[(String, u64)]) -> bool {
    let named: Vec<(String, u64, String)> = {
        let links = lock(&core.ptylinks);
        let named = found.iter().filter_map(|(id, at)| {
            let ws = links.ws_of(id, *at)?;
            Some((id.clone(), *at, ws))
        });
        named.collect()
    };
    let mut any = false;
    let mut st = lock(&core.pty);
    for (id, at, ws) in named {
        if let Some(s) = st.sess.get_mut(&id) {
            if s.created_at() == at && s.ws.is_none() {
                s.ws = Some(ws);
                any = true;
            }
        }
    }
    any
}

/// Runs `f` after `delay` on the services' runtime; false when there is none.
fn later<F>(core: &Arc<Core>, delay: Duration, f: F) -> bool
where
    F: FnOnce(&Arc<Core>) + Send + 'static,
{
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return false;
    };
    let weak = Arc::downgrade(core);
    handle.spawn(async move {
        tokio::time::sleep(delay).await;
        if let Some(core) = weak.upgrade() {
            f(&core);
        }
    });
    true
}

/// One `pty.changed {sessions}` for a burst of changes; `slow`: the burst changes program
/// titles only and waits `TITLE_COALESCE` (any other change brings it forward to 50 ms).
fn changed(core: &Arc<Core>, slow: bool) {
    let delay = if slow {
        TITLE_COALESCE
    } else {
        CHANGED_COALESCE
    };
    let due = Instant::now() + delay;
    {
        let mut st = lock(&core.pty);
        if st.changed_due.is_some_and(|at| at <= due) {
            return;
        }
        st.changed_due = Some(due);
    }
    if !later(core, delay, move |core| flush_changed(core, Some(due))) {
        flush_changed(core, None);
    }
}

/// Sends the pending `pty.changed`: the one due at `due` (a timer that an earlier flush
/// replaced does nothing), or with `None` whatever is pending.
fn flush_changed(core: &Arc<Core>, due: Option<Instant>) {
    let sessions = {
        let mut st = lock(&core.pty);
        if due.is_some() && st.changed_due != due {
            return;
        }
        st.changed_due = None;
        st.list(None)
    };
    core.emit_all("pty.changed", json!({"sessions": sessions}));
}

fn schedule_unsub(core: &Arc<Core>, id: String, token: u64) {
    let key = id.clone();
    if !later(core, UNSUB_LINGER, move |core| unsub(core, &key, token)) {
        unsub(core, &id, token);
    }
}

/// Unsubscribes when nobody showed the session again meanwhile.
fn unsub(core: &Arc<Core>, id: &str, token: u64) {
    let mut st = lock(&core.pty);
    if st.visible(id) {
        return;
    }
    let Some(s) = st.sess.get_mut(id) else {
        return;
    };
    if s.linger != token || !s.subbed {
        return;
    }
    s.subbed = false;
    let _ = core.host.send("unsub", args(json!({"sid": id})));
}

/// Asks the host for its list (a session showed up that this cache does not know).
fn refresh(core: &Arc<Core>) {
    {
        let mut st = lock(&core.pty);
        if st.listing || !st.up {
            return;
        }
        st.listing = true;
    }
    let cb: Pending = Box::new(|core: &Arc<Core>, reply: Reply| {
        let mut fx = Fx::default();
        {
            let mut st = lock(&core.pty);
            st.listing = false;
            // `list` answers `{sessions, nextId}` on both hosts (PROTOCOL.md §7.1).
            let list = reply.ok();
            let metas = list.as_ref().and_then(|r| r.get("sessions").or(Some(r)));
            let metas = metas.and_then(Value::as_array).cloned();
            for meta in metas.unwrap_or_default() {
                let Some(meta) = meta.as_object() else {
                    continue;
                };
                let id = meta.get("id").and_then(Value::as_str).unwrap_or_default();
                if id.is_empty() || st.sess.contains_key(id) || st.killed.contains(id) {
                    continue;
                }
                fx.found.push((id.to_string(), created_at_of(meta)));
                st.put_meta(id, meta);
                fx.changed = true;
            }
            if fx.changed {
                fx.sync = st.sync();
            }
        }
        apply(core, fx);
    });
    ask(core, "list", Map::new(), cb);
}

// ---- the host connection ---------------------------------------------------------------------

/// A host event (`data`, `exit`, `pid`, `meta`, `removed`), on the reader task.
pub(crate) fn on_host_event(core: &Arc<Core>, msg: &Value) {
    let sid = str_of(msg, "sid");
    let fx = {
        let mut st = lock(&core.pty);
        match str_of(msg, "ev") {
            "data" => st.on_data(sid, msg),
            "exit" => st.on_exit(sid, msg),
            "pid" => st.on_pid(sid, msg),
            "meta" => st.on_meta(sid, msg),
            "title" => st.on_title(sid, msg),
            "removed" => st.on_removed(sid),
            _ => Fx::default(),
        }
    };
    apply(core, fx);
}

/// A host connection is ready: its `sessions` replace the cache. Workspaces, mirrors and (with
/// the same host process) owners carry over; attachments are subscribed again (v2) or told to
/// re-attach (v1).
pub(crate) fn on_host_ready(core: &Arc<Core>, v2: bool, ready: &Value) {
    let empty = Vec::new();
    let metas = ready.get("sessions").and_then(Value::as_array);
    let metas: Vec<&Map<String, Value>> = metas
        .unwrap_or(&empty)
        .iter()
        .filter_map(Value::as_object)
        .collect();
    let linked: HashMap<String, String> = {
        let links = lock(&core.ptylinks);
        let named = metas.iter().filter_map(|m| {
            let id = m.get("id").and_then(Value::as_str)?;
            let ws = links.ws_of(id, created_at_of(m))?;
            Some((id.to_string(), ws))
        });
        named.collect()
    };
    let pid = ready.get("pid").and_then(Value::as_u64).unwrap_or(0);
    let mut fx = Fx::default();
    let mut resub = Vec::new();
    {
        let mut st = lock(&core.pty);
        let same_host = st.host_pid == pid;
        let mut old = std::mem::take(&mut st.sess);
        for &meta in &metas {
            let Some(id) = meta.get("id").and_then(Value::as_str) else {
                continue;
            };
            let mut s = Sess::new(meta.clone());
            match old.remove(id) {
                Some(prev) if prev.created_at() == s.created_at() => {
                    s.ws = prev.ws.or_else(|| linked.get(id).cloned());
                    s.mirror = prev.mirror;
                    s.attention = prev.attention && !v2;
                    s.owner = if same_host { prev.owner } else { None };
                    s.creator = if same_host { prev.creator } else { None };
                    s.fwd = prev.fwd;
                }
                _ => s.ws = linked.get(id).cloned(),
            }
            st.sess.insert(id.to_string(), s);
        }
        st.v2 = v2;
        st.up = true;
        st.host_pid = pid;
        st.listing = false;
        let known: HashSet<String> = st.sess.keys().cloned().collect();
        st.atts.retain(|a| known.contains(&a.id));
        let attached: HashSet<String> = st.atts.iter().map(|a| a.id.clone()).collect();
        for id in attached {
            let visible = st.visible(&id);
            for att in st.atts.iter_mut().filter(|a| a.id == id) {
                att.from = None;
            }
            if !v2 {
                // A v1 host has no replay: the clients attach again.
                tell_attached(&st, &id, "pty.resync", &json!({"id": id}));
                continue;
            }
            if !visible {
                continue;
            }
            let since = st.sess.get_mut(&id).and_then(|s| {
                s.subbed = true;
                s.fwd
            });
            resub.push((id, since));
        }
        fx.changed = true;
        fx.sync = st.sync();
    }
    for (id, since) in resub {
        resubscribe(core, id, since);
    }
    apply(core, fx);
    if !v2 {
        ask_titles(core);
    }
}

/// The Node host (pipe v1) sends program titles only to a client that asks (`titles`, PROTOCOL
/// §10.17): its v1 output stays as it was for everyone else. An older host has no such op.
fn ask_titles(core: &Arc<Core>) {
    let cb: Pending = Box::new(|core: &Arc<Core>, reply: Reply| {
        let Some(r) = reply.ok() else {
            return;
        };
        let mut fx = Fx::default();
        {
            let mut st = lock(&core.pty);
            let list = r.get("sessions").and_then(Value::as_array);
            for t in list.into_iter().flatten() {
                if let Some(s) = st.sess.get_mut(str_of(t, "sid")) {
                    set_titles(&mut s.meta, t);
                    fx.changed = true;
                }
            }
        }
        core.host.set_titles(true);
        crate::link::announce(core);
        apply(core, fx);
    });
    ask(core, "titles", Map::new(), cb);
}

/// Subscribes again after a reconnect: a delta is forwarded as ordinary data, anything else
/// makes the attached clients re-attach (`pty.resync`).
fn resubscribe(core: &Arc<Core>, id: String, since: Option<u64>) {
    let mut sub = Map::new();
    sub.insert("sid".to_string(), Value::from(id.as_str()));
    if let Some(since) = since {
        sub.insert("since".to_string(), Value::from(since));
    }
    let cb: Pending = Box::new(move |core: &Arc<Core>, reply: Reply| {
        let mut st = lock(&core.pty);
        resubscribed(&mut st, &id, reply);
    });
    ask(core, "sub", sub, cb);
}

/// The answer to a [`resubscribe`] (under `core.pty`, on the reader task).
fn resubscribed(st: &mut State, id: &str, reply: Reply) {
    let resync = json!({"id": id});
    let Some(s) = st.sess.get_mut(id) else {
        return;
    };
    let Ok(r) = reply else {
        s.subbed = false;
        tell_attached(st, id, "pty.resync", &resync);
        return;
    };
    let seq = r.get("seq").and_then(Value::as_u64);
    if let Some(seq) = seq {
        s.fwd = Some(s.fwd.map_or(seq, |f| f.max(seq)));
    }
    if let Some(meta) = r.get("session").and_then(Value::as_object) {
        if created_at_of(meta) == s.created_at() {
            s.meta = meta.clone();
        }
    }
    let start = seq.unwrap_or(0);
    let delta = r.get("mode").and_then(Value::as_str) == Some("delta");
    let d = r.get("d").and_then(Value::as_str).unwrap_or_default();
    if delta {
        // The bytes since the last forwarded seq: ordinary data, the clients see no gap.
        for att in st.atts.iter_mut().filter(|a| a.id == id && a.visible) {
            att.from = Some(start.saturating_sub(1));
        }
        if !d.is_empty() {
            route(st, id, d, seq);
        }
    } else {
        tell_attached(st, id, "pty.resync", &resync);
    }
    for att in st.atts.iter_mut().filter(|a| a.id == id && a.visible) {
        att.from = Some(start);
    }
}

/// The host connection is gone: the list stays as it was, every call waits for a new host.
pub(crate) fn on_host_lost(core: &Arc<Core>) {
    let mut st = lock(&core.pty);
    st.up = false;
    st.listing = false;
    for s in st.sess.values_mut() {
        s.subbed = false;
    }
}

/// `(running, dormant)` terminals, for the tray.
pub(crate) fn counts(core: &Core) -> (usize, usize) {
    let st = lock(&core.pty);
    let live = st.sess.values().filter(|s| !s.exited()).count();
    let dormant = st.sess.values().filter(|s| s.dormant()).count();
    (live, dormant)
}

// ---- engine clients ---------------------------------------------------------------------------

/// An engine client closed: its attachments go, and so does its size ownership.
pub(crate) fn on_client_closed(core: &Arc<Core>, link: u64, client: &str) {
    forget(core, link, Some(client));
}

/// An engine link closed: every attachment of its clients goes.
pub(crate) fn on_link_closed(core: &Arc<Core>, link: u64) {
    forget(core, link, None);
}

fn forget(core: &Arc<Core>, link: u64, client: Option<&str>) {
    let mut fx = Fx::default();
    {
        let mut st = lock(&core.pty);
        let mut ids = HashSet::new();
        st.atts.retain(|a| {
            let gone = a.link == link && client.is_none_or(|c| a.client == c);
            if gone {
                ids.insert(a.id.clone());
            }
            !gone
        });
        st.release(link, client, &mut fx);
        for id in ids {
            st.linger(&id, &mut fx);
        }
    }
    apply(core, fx);
}

/// The engine's `pty.mirror {id, windowId}`: which VS Code window mirrors a terminal (the host
/// keeps the window as a hint for the window's re-bind).
pub(crate) fn mirror(core: &Arc<Core>, id: &str, window: Option<&str>) {
    let mut fx = Fx::default();
    {
        let mut st = lock(&core.pty);
        let Some(s) = st.sess.get_mut(id) else {
            return;
        };
        let next = window.map(str::to_string);
        if s.mirror == next {
            return;
        }
        s.mirror = next;
        fx.changed = true;
        if let Some(window) = window {
            let hint = json!({"sid": id, "mirrorWindowId": window});
            let _ = core.host.send("meta", args(hint));
        }
    }
    apply(core, fx);
}

/// Where an inline call's answer goes: the engine link that asked (under its request id), or a
/// caller that waits for it. `tx` also carries the data of an attachment the call makes.
pub(crate) struct Responder {
    tx: UnboundedSender<String>,
    answer: Answer,
}

enum Answer {
    Line(Value),
    Wait(std::sync::mpsc::Sender<SvcResult>),
}

impl Responder {
    /// The answer is the `res` line of request `id` on the link.
    pub(crate) fn link(id: Value, tx: UnboundedSender<String>) -> Responder {
        Responder {
            tx,
            answer: Answer::Line(id),
        }
    }

    /// The answer goes to `done`.
    pub(crate) fn waiting(
        tx: UnboundedSender<String>,
        done: std::sync::mpsc::Sender<SvcResult>,
    ) -> Responder {
        Responder {
            tx,
            answer: Answer::Wait(done),
        }
    }

    pub(crate) fn send(&self, result: SvcResult) {
        match &self.answer {
            Answer::Line(id) => {
                if let Some(line) = crate::link::response_line(id, result) {
                    let _ = self.tx.send(line);
                }
            }
            Answer::Wait(done) => {
                let _ = done.send(result);
            }
        }
    }
}

/// The shape of an attach reply.
#[derive(Clone, Copy)]
enum Shape {
    /// No `viewer`: the pre-M5 `{session, buffer}`.
    Legacy,
    /// `viewer` on a v1 host: `{session, seq:null, buffer}`.
    Basic,
    /// `viewer` on ptyd: delta, snapshot or raw.
    Viewer,
}

impl Shape {
    fn reply(self, session: Value, seq: Option<u64>, r: &Value) -> Value {
        // v1 `buffer` answers `{session, buffer}`; v2 `sub` / `snapshot` answer an AttachR.
        let text = r.get("buffer").or_else(|| r.get("d"));
        let text = text.cloned().unwrap_or_else(|| json!(""));
        let mode = r.get("mode").and_then(Value::as_str);
        match (self, mode) {
            (Shape::Legacy, _) => json!({"session": session, "buffer": text}),
            (Shape::Basic, _) => json!({"session": session, "seq": null, "buffer": text}),
            (Shape::Viewer, Some("delta")) => {
                let mut body = json!({"session": session, "seq": seq, "buffer": text});
                if let Value::Object(map) = &mut body {
                    map.insert("delta".to_string(), Value::Bool(true));
                }
                body
            }
            (Shape::Viewer, Some("snapshot" | "adopt")) => {
                let snapshot = r.get("snapshot").cloned().unwrap_or(Value::Null);
                json!({"session": session, "seq": seq, "snapshot": snapshot})
            }
            (Shape::Viewer, _) => json!({"session": session, "seq": seq, "buffer": text}),
        }
    }
}

/// What an attach asks for.
struct Want {
    viewer: bool,
    since: Option<u64>,
    raw: bool,
    lines: Option<i64>,
}

/// `pty.attach` and `pty.setVisible {visible:true}` (§7.2): records the attachment, claims the
/// size for an owner, then `sub` / `snapshot` / `buffer` on the host. The reply is queued from
/// the host's answer, together with the start of the routing.
pub(crate) fn attach(core: &Arc<Core>, p: &Value, caller: &Caller, out: Responder) {
    let id = id_param(p);
    let viewer = p.get("viewer").filter(|v| v.is_object());
    let role = viewer.map_or("", |v| str_of(v, "role"));
    let size = viewer.and_then(|v| {
        let cols = clamp_js(v.get("cols"), 2, 1000)?;
        Some((cols, clamp_js(v.get("rows"), 1, 500)?))
    });
    let want = Want {
        viewer: viewer.is_some(),
        since: p.get("since").and_then(Value::as_u64),
        raw: p.get("raw").and_then(Value::as_bool) == Some(true),
        lines: viewer.and_then(|v| clamp_js(v.get("lines"), 100, 3000)),
    };
    let mut fx = Fx::default();
    let planned = {
        let mut st = lock(&core.pty);
        if !st.up || !core.host.is_up() {
            Err(HostErr::Gone.svc())
        } else if !st.sess.contains_key(&id) {
            Err(no_such(&id))
        } else {
            match (role, size) {
                (_, None) | ("view", _) => {}
                // A ranked client: the size follows the ranks (§7.2).
                ("auto", Some(size)) => {
                    fx.changed |= st.claim(&core.host, &id, caller, size, Claim::Auto);
                }
                // "owner" keeps its pre-rank meaning: it claims only a free size.
                (_, Some(size)) => {
                    let owner = st.sess.get(&id).and_then(|s| s.owner.as_ref());
                    let mine = |o: &Owner| o.link == caller.link && o.client == caller.client;
                    if owner.is_none_or(mine) {
                        fx.changed |= st.claim(&core.host, &id, caller, size, Claim::Take);
                    }
                }
            }
            Ok(plan_attach(&mut st, &id, caller, &out.tx, &want))
        }
    };
    apply(core, fx);
    let (op, host_args, shape, epoch) = match planned {
        Ok(plan) => plan,
        Err(e) => return out.send(Err(e)),
    };
    let key = AttKey {
        link: caller.link,
        client: caller.client.clone(),
        id,
    };
    let cb: Pending = Box::new(move |core: &Arc<Core>, reply: Reply| {
        finish_attach(core, &key, epoch, shape, reply, &out);
    });
    ask(core, op, host_args, cb);
}

/// Records the attachment and picks the host op (under `core.pty`).
fn plan_attach(
    st: &mut State,
    id: &str,
    caller: &Caller,
    tx: &UnboundedSender<String>,
    want: &Want,
) -> (&'static str, Map<String, Value>, Shape, u64) {
    let (link, client) = (caller.link, caller.client.as_str());
    let others = st.atts.iter().any(|a| a.other_viewer(id, link, client));
    st.epoch += 1;
    let epoch = st.epoch;
    match st.atts.iter_mut().find(|a| a.is(link, client, id)) {
        Some(att) => {
            att.visible = true;
            att.from = None;
            att.epoch = epoch;
        }
        None => st.atts.push(Att {
            link,
            client: client.to_string(),
            id: id.to_string(),
            tx: tx.clone(),
            visible: true,
            from: None,
            epoch,
        }),
    }
    let mut a = Map::new();
    a.insert("sid".to_string(), Value::from(id));
    if !st.v2 {
        let shape = if want.viewer {
            Shape::Basic
        } else {
            Shape::Legacy
        };
        return ("buffer", a, shape, epoch);
    }
    let Some(s) = st.sess.get_mut(id) else {
        return ("buffer", a, Shape::Legacy, epoch);
    };
    s.linger += 1;
    if !want.viewer || want.raw {
        a.insert("raw".to_string(), Value::Bool(true));
        s.subbed = true;
        let shape = if want.viewer {
            Shape::Viewer
        } else {
            Shape::Legacy
        };
        return ("sub", a, shape, epoch);
    }
    if let Some(lines) = want.lines {
        a.insert("lines".to_string(), Value::from(lines));
    }
    if others && s.subbed && want.since.is_none() {
        return ("snapshot", a, Shape::Viewer, epoch);
    }
    if let Some(since) = want.since {
        a.insert("since".to_string(), Value::from(since));
    }
    s.subbed = true;
    ("sub", a, Shape::Viewer, epoch)
}

/// The host answered an attach: the reply is queued and the routing starts, in one critical
/// section (§7.2), on the reader task (so before any later data).
fn finish_attach(
    core: &Arc<Core>,
    key: &AttKey,
    epoch: u64,
    shape: Shape,
    reply: Reply,
    out: &Responder,
) {
    let id = key.id.as_str();
    let mut st = lock(&core.pty);
    let r = match reply {
        Ok(r) => r,
        Err(e) => {
            st.atts.retain(|a| !a.waits(key, epoch));
            return out.send(Err(e.svc()));
        }
    };
    if let Some(meta) = r.get("session").and_then(Value::as_object) {
        let at = created_at_of(meta);
        if st.sess.get(id).is_some_and(|s| s.created_at() == at) {
            st.put_meta(id, meta);
        }
    }
    let seq = r.get("seq").and_then(Value::as_u64);
    let Some(s) = st.sess.get_mut(id) else {
        st.atts.retain(|a| !a.waits(key, epoch));
        return out.send(Err(no_such(id)));
    };
    if let Some(seq) = seq {
        s.fwd = Some(s.fwd.map_or(seq, |f| f.max(seq)));
    }
    let body = shape.reply(s.json(), seq, &r);
    if let Some(att) = st.atts.iter_mut().find(|a| a.waits(key, epoch)) {
        att.from = Some(seq.unwrap_or(0));
    }
    out.send(Ok(body));
}

/// `pty.setVisible {visible:false}`: routing stops; the subscription goes after a linger when
/// nobody shows the session any more.
pub(crate) fn hide(core: &Arc<Core>, p: &Value, caller: &Caller) -> SvcResult {
    let id = id_param(p);
    let mut fx = Fx::default();
    {
        let mut st = lock(&core.pty);
        if !st.sess.contains_key(&id) {
            return Err(no_such(&id));
        }
        for att in st.atts.iter_mut() {
            if att.is(caller.link, &caller.client, &id) {
                att.visible = false;
                att.from = None;
            }
        }
        st.linger(&id, &mut fx);
    }
    apply(core, fx);
    Ok(Value::Bool(true))
}

/// `pty.detach`: the attachment goes; an owner that detaches gives up the size.
pub(crate) fn detach(core: &Arc<Core>, p: &Value, caller: &Caller) -> SvcResult {
    let id = id_param(p);
    let mut fx = Fx::default();
    {
        let mut st = lock(&core.pty);
        st.atts.retain(|a| !a.is(caller.link, &caller.client, &id));
        if let Some(s) = st.sess.get_mut(&id) {
            let mine = s.owner.as_ref();
            if mine.is_some_and(|o| o.link == caller.link && o.client == caller.client) {
                s.owner = None;
                fx.changed = true;
            }
        }
        st.linger(&id, &mut fx);
    }
    apply(core, fx);
    Ok(Value::Bool(true))
}

/// `pty.claimSize {mode?}` (→ Session) and the legacy `pty.resize` (→ true): the caller owns
/// the size. `mode:"auto"` takes it only when the caller's rank allows; any other mode (and
/// `pty.resize`) takes it. The Session comes back either way, so a refused claim shows the real
/// owner.
pub(crate) fn claim_size(core: &Arc<Core>, p: &Value, caller: &Caller, legacy: bool) -> SvcResult {
    let id = id_param(p);
    let mut fx = Fx::default();
    let session = {
        let mut st = lock(&core.pty);
        if !st.sess.contains_key(&id) {
            return Err(no_such(&id));
        }
        let cols = clamp_js(p.get("cols"), 2, 1000);
        let rows = clamp_js(p.get("rows"), 1, 500);
        let (Some(cols), Some(rows)) = (cols, rows) else {
            return Err(pty_error("cols and rows must be numbers"));
        };
        if !st.up || !core.host.is_up() {
            return Err(HostErr::Gone.svc());
        }
        let auto = !legacy && str_of(p, "mode") == "auto";
        let mode = if auto { Claim::Auto } else { Claim::Take };
        fx.changed = st.claim(&core.host, &id, caller, (cols, rows), mode);
        st.sess.get(&id).map(Sess::json)
    };
    apply(core, fx);
    if legacy {
        return Ok(Value::Bool(true));
    }
    Ok(session.unwrap_or(Value::Null))
}

/// `pty.input {id, d}`: written in arrival order; clears the bell.
pub(crate) fn input(core: &Arc<Core>, p: &Value) -> SvcResult {
    let id = id_param(p);
    let mut fx = Fx::default();
    {
        let mut st = lock(&core.pty);
        let up = st.up;
        let Some(s) = st.sess.get_mut(&id) else {
            return Err(no_such(&id));
        };
        let Some(d) = p.get("d").and_then(Value::as_str) else {
            return Err(pty_error("d must be a string"));
        };
        if d.encode_utf16().count() > MAX_INPUT_UNITS {
            return Err(pty_error("input too large"));
        }
        if s.exited() || s.dormant() {
            return Err(pty_error("session has exited"));
        }
        // Nothing is written while the cache waits for a (re)connected host's list.
        if !up {
            return Err(HostErr::Gone.svc());
        }
        let sent = core.host.send("input", args(json!({"sid": id, "d": d})));
        if sent.is_err() {
            return Err(HostErr::Gone.svc());
        }
        if s.attention {
            s.attention = false;
            fx.changed = true;
        }
        if fx.changed {
            fx.sync = st.sync();
        }
    }
    apply(core, fx);
    Ok(Value::Bool(true))
}

/// `pty.list {ws?}`.
pub(crate) fn list(core: &Core, ws: Option<&str>) -> Value {
    Value::Array(lock(&core.pty).list(ws))
}

/// One Session, when it is known.
pub(crate) fn session(core: &Core, id: &str) -> Option<Value> {
    lock(&core.pty).sess.get(id).map(Sess::json)
}

/// `(createdAt, exited, dormant)` of a session, when it is known.
pub(crate) fn status_of(core: &Core, id: &str) -> Option<(u64, bool, bool)> {
    let st = lock(&core.pty);
    let s = st.sess.get(id)?;
    Some((s.created_at(), s.exited(), s.dormant()))
}

/// The host is connected and speaks pipe v2.
pub(crate) fn is_v2(core: &Core) -> bool {
    let st = lock(&core.pty);
    st.up && st.v2
}

/// A spawn reply (on the reader task, before any event of the new session): the session is
/// known, with its workspace, mirror and creator, before the `pty.changed` that announces it.
pub(crate) fn spawned(
    core: &Arc<Core>,
    meta: &Value,
    ws: Option<&str>,
    mirror: Option<&str>,
    creator: Option<Creator>,
) {
    let Some(meta) = meta.as_object() else {
        return;
    };
    let Some(id) = meta.get("id").and_then(Value::as_str) else {
        return;
    };
    let mut fx = Fx::default();
    {
        let mut st = lock(&core.pty);
        st.put_meta(id, meta);
        if let Some(s) = st.sess.get_mut(id) {
            s.ws = ws.map(str::to_string);
            s.mirror = mirror.map(str::to_string);
            if creator.is_some() {
                s.creator = creator;
            }
            if let Some(ws) = ws {
                fx.link = Some((id.to_string(), ws.to_string(), s.created_at()));
            }
        }
        fx.changed = true;
        fx.sync = st.sync();
    }
    apply(core, fx);
}

/// A reply that carries a session's Meta (`restore`): the cache takes it.
pub(crate) fn update(core: &Arc<Core>, meta: &Value) {
    let Some(meta) = meta.as_object() else {
        return;
    };
    let Some(id) = meta.get("id").and_then(Value::as_str) else {
        return;
    };
    let mut fx = Fx::default();
    {
        let mut st = lock(&core.pty);
        let at = created_at_of(meta);
        if !st.sess.get(id).is_some_and(|s| s.created_at() == at) {
            return;
        }
        st.put_meta(id, meta);
        fx.changed = true;
        fx.sync = st.sync();
    }
    apply(core, fx);
}

/// Waits (at most `limit`) until session `id` has a pid, has exited or is gone.
pub(crate) fn wait_pid(core: &Core, id: &str, limit: Duration) {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        let ready = {
            let st = lock(&core.pty);
            st.sess.get(id).is_none_or(|s| s.has_pid() || s.exited())
        };
        if ready {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `pty.kill {id}`: the session leaves the list at once; a running one reports `pty.exit` when
/// the host does (or after 3 s regardless).
pub(crate) fn kill(core: &Arc<Core>, id: &str) -> SvcResult {
    let mut fx = Fx::default();
    let running = {
        let mut st = lock(&core.pty);
        if !st.up || !core.host.is_up() {
            return Err(HostErr::Gone.svc());
        }
        let Some(s) = st.sess.remove(id) else {
            return Err(no_such(id));
        };
        st.atts.retain(|a| a.id != id);
        let running = !s.exited();
        if running {
            st.killed.insert(id.to_string());
        }
        fx.changed = true;
        fx.unlink = Some(id.to_string());
        fx.sync = st.sync();
        running
    };
    let cb: Pending = Box::new(|core: &Arc<Core>, reply: Reply| {
        if let Err(HostErr::Failed(e)) = reply {
            core.log(&format!("terminals: kill failed: {e}"));
        }
    });
    ask(core, "kill", args(json!({"sid": id})), cb);
    if running {
        let key = id.to_string();
        let due = move |core: &Arc<Core>| killed_exit(core, &key);
        if !later(core, KILL_EXIT_FALLBACK, due) {
            killed_exit(core, id);
        }
    }
    apply(core, fx);
    Ok(Value::Bool(true))
}

/// The host never reported the exit of a killed terminal: say so anyway.
fn killed_exit(core: &Arc<Core>, id: &str) {
    let gone = lock(&core.pty).killed.remove(id);
    if gone {
        core.emit_all("pty.exit", json!({"id": id, "exitCode": null}));
    }
}

/// `pty.rename {id, title}`.
pub(crate) fn rename(core: &Arc<Core>, p: &Value) -> SvcResult {
    let id = id_param(p);
    let mut fx = Fx::default();
    {
        let mut st = lock(&core.pty);
        let Some(s) = st.sess.get_mut(&id) else {
            return Err(no_such(&id));
        };
        // `reset:true` ("Reset name", feature ptyTitle): the host names the session after its
        // shell again and the program title shows; the new title comes with its `meta`.
        if p.get("reset") == Some(&Value::Bool(true)) {
            s.meta.insert("titleSet".to_string(), Value::Bool(false));
            let hint = args(json!({"sid": id, "resetTitle": true}));
            let _ = core.host.send("meta", hint);
            fx.changed = true;
        } else {
            let title = p.get("title").and_then(Value::as_str).map(str::trim);
            let Some(title) = title.filter(|t| !t.is_empty()) else {
                return Err(pty_error("title must be a non-empty string"));
            };
            let title = cut_utf16(title, TITLE_MAX);
            let hint = args(json!({"sid": id, "title": title}));
            s.meta.insert("title".to_string(), Value::from(title));
            s.meta.insert("titleSet".to_string(), Value::Bool(true));
            let _ = core.host.send("meta", hint);
            fx.changed = true;
        }
    }
    apply(core, fx);
    Ok(Value::Bool(true))
}

/// `pty.assign`: the session moves to `ws` (or out of every workspace with `None`). A running or
/// dormant terminal is linked for good; an exited one keeps the workspace until it leaves.
pub(crate) fn assign(core: &Arc<Core>, id: &str, at: u64, ws: Option<&str>) -> SvcResult {
    let mut fx = Fx::default();
    let session = {
        let mut st = lock(&core.pty);
        let Some(s) = st.sess.get_mut(id).filter(|s| s.created_at() == at) else {
            return Err(unknown_terminal(id));
        };
        s.ws = ws.map(str::to_string);
        match ws {
            Some(ws) if !s.exited() || s.dormant() => {
                fx.link = Some((id.to_string(), ws.to_string(), at));
            }
            _ => fx.unlink = Some(id.to_string()),
        }
        fx.changed = true;
        s.json()
    };
    apply(core, fx);
    Ok(session)
}

// ---- helpers ---------------------------------------------------------------------------------

/// `String(p.id)` as the Node agent used it in its error texts.
pub(crate) fn id_param(p: &Value) -> String {
    match p.get("id") {
        Some(Value::String(id)) => id.clone(),
        Some(other) => other.to_string(),
        None => "undefined".to_string(),
    }
}

pub(crate) fn pty_error(message: &str) -> SvcError {
    SvcError::new("E_PTY", message)
}

pub(crate) fn no_such(id: &str) -> SvcError {
    pty_error(&format!("no such session: {id}"))
}

pub(crate) fn unknown_terminal(id: &str) -> SvcError {
    pty_error(&format!("unknown terminal: {id}"))
}

/// JavaScript's `Number(v)` for what a JSON value can hold; `None` for NaN.
fn js_number(v: &Value) -> Option<f64> {
    match v {
        Value::Null => Some(0.0),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return Some(0.0);
            }
            // Rust also reads "inf" and "nan"; JavaScript reads neither (and ±Infinity ends
            // as the default anyway).
            if t.bytes().any(not_numeric) {
                return None;
            }
            t.parse::<f64>().ok()
        }
        Value::Array(_) | Value::Object(_) => None,
    }
}

/// A letter other than an exponent's `e`.
fn not_numeric(b: u8) -> bool {
    b.is_ascii_alphabetic() && b != b'e' && b != b'E'
}

/// The Node agent's `clampInt`: `Math.floor(Number(v))` clamped to `lo..=hi`; `None` when it
/// is not a finite number (the caller's default). A missing value is `None` too.
pub(crate) fn clamp_js(v: Option<&Value>, lo: i64, hi: i64) -> Option<i64> {
    let n = js_number(v?)?.floor();
    if !n.is_finite() {
        return None;
    }
    let clamped = n.max(lo as f64).min(hi as f64);
    Some(clamped as i64)
}

/// The first `max` UTF-16 units of `s` (whole characters).
pub(crate) fn cut_utf16(s: &str, max: usize) -> String {
    let mut units = 0;
    let mut out = String::new();
    for c in s.chars() {
        units += c.len_utf16();
        if units > max {
            break;
        }
        out.push(c);
    }
    out
}

/// BEL outside an OSC string (an OSC ends with BEL or ESC `\`), as the Node agent's `hasBell`.
pub(crate) fn has_bell(d: &str) -> bool {
    if !d.contains('\x07') {
        return false;
    }
    let b = d.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b.get(i) == Some(&0x1b) && b.get(i + 1) == Some(&b']') {
            if let Some(end) = osc_end(b, i + 2) {
                i = end;
                continue;
            }
        }
        if b.get(i) == Some(&0x07) {
            return true;
        }
        i += 1;
    }
    false
}

/// Where an OSC string that starts at `from` ends (after its terminator), when it is closed
/// before any other ESC.
fn osc_end(b: &[u8], from: usize) -> Option<usize> {
    let mut j = from;
    while let Some(&c) = b.get(j) {
        match c {
            0x07 => return Some(j + 1),
            0x1b => return (b.get(j + 1) == Some(&b'\\')).then_some(j + 2),
            _ => j += 1,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ptyhost::{on_line, Status};
    use crate::svccore::test_core;
    use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

    /// A Meta of a running 80×24 shell.
    fn meta(id: &str, created_at: u64) -> Value {
        json!({
            "id": id, "title": "shell", "shell": "sh", "cwd": "/", "cols": 80, "rows": 24,
            "pid": 42, "createdAt": created_at, "exited": false,
        })
    }

    /// Connects a fake host (pipe v2: ptyd, v1: the Node host) that has `sessions`; returns the
    /// lines written to it and the connection's generation.
    fn fake_host(core: &Arc<Core>, v2: bool, sessions: Value) -> (UnboundedReceiver<String>, u64) {
        let (tx, rx) = unbounded_channel::<String>();
        let status = Status {
            mode: if v2 { "ptyd" } else { "node" },
            version: "2.0.0".to_string(),
            pid: 7,
            started_at: 1,
        };
        let gen = core.host.connect(tx, status);
        on_host_ready(core, v2, &json!({"pid": 7, "sessions": sessions}));
        (rx, gen)
    }

    /// Every line queued so far, parsed.
    fn drain(rx: &mut UnboundedReceiver<String>) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(line) = rx.try_recv() {
            out.push(serde_json::from_str(line.trim()).unwrap());
        }
        out
    }

    /// The `resize` ops among the lines written to the host.
    fn resizes(host: &mut UnboundedReceiver<String>) -> Vec<(i64, i64)> {
        let frames = drain(host).into_iter();
        let ops = frames.filter(|f| str_of(f, "op") == "resize");
        let size = |f: Value| (f["cols"].as_i64().unwrap(), f["rows"].as_i64().unwrap());
        ops.map(size).collect()
    }

    fn owner(core: &Core, id: &str) -> Value {
        session(core, id).unwrap()["size"]["owner"].clone()
    }

    fn size(core: &Core, id: &str) -> (i64, i64) {
        let s = session(core, id).unwrap();
        (s["cols"].as_i64().unwrap(), s["rows"].as_i64().unwrap())
    }

    fn viewer(id: &str, role: &str, cols: i64, rows: i64) -> Value {
        json!({"id": id, "viewer": {"role": role, "cols": cols, "rows": rows}})
    }

    #[test]
    fn the_size_owner_follows_the_table() {
        let (core, base) = test_core("ptysess-owner");
        let mut dormant = meta("p2", 2000);
        dormant["dormant"] = json!({"reason": "restart"});
        dormant["exited"] = json!(true);
        let (mut host, _) = fake_host(&core, true, json!([meta("p1", 1000), dormant]));
        drain(&mut host);
        let a = Caller::test(1, "c1");
        let b = Caller::test(1, "c2");
        let v = Caller::test(2, "vs:w9");
        let (tx, _lines) = unbounded_channel::<String>();
        let out = || Responder::link(json!(1), tx.clone());
        assert_eq!(owner(&core, "p1"), Value::Null);

        // claimSize: the caller owns the size; the host resizes only when it differs.
        let claim = json!({"id": "p1", "cols": 100, "rows": 30});
        let s = claim_size(&core, &claim, &a, false).unwrap();
        assert_eq!(s["size"]["owner"]["clientId"], "c1");
        assert_eq!(s["size"]["owner"]["kind"], "client");
        // The rule is announced; a client of this PC claims with rank 2; nobody created p1 here.
        assert_eq!(s["size"]["policy"], "rank");
        assert_eq!(s["size"]["owner"]["rank"], 2);
        assert_eq!(s["size"]["creator"], Value::Null);
        assert_eq!(resizes(&mut host), vec![(100, 30)]);
        claim_size(&core, &claim, &a, false).unwrap();
        assert!(resizes(&mut host).is_empty());

        // Another owner-role attach does not take a size that is owned; a viewer never resizes.
        attach(&core, &viewer("p1", "owner", 90, 20), &b, out());
        attach(&core, &viewer("p1", "view", 70, 10), &v, out());
        assert_eq!(owner(&core, "p1")["clientId"], "c1");
        assert!(resizes(&mut host).is_empty());
        assert_eq!(size(&core, "p1"), (100, 30));

        // The owner hides: kept. The owner's client closes: nobody owns it, the size stays.
        hide(&core, &json!({"id": "p1"}), &a).unwrap();
        assert_eq!(owner(&core, "p1")["clientId"], "c1");
        on_client_closed(&core, 1, "c1");
        assert_eq!(owner(&core, "p1"), Value::Null);
        assert_eq!(size(&core, "p1"), (100, 30));

        // Free again: an owner-role attach claims it.
        attach(&core, &viewer("p1", "owner", 90, 20), &b, out());
        assert_eq!(owner(&core, "p1")["clientId"], "c2");
        assert_eq!(resizes(&mut host), vec![(90, 20)]);

        // The legacy pty.resize claims too; a mirror window owns as "vscode".
        let resize = json!({"id": "p1", "cols": 120, "rows": 40});
        assert_eq!(claim_size(&core, &resize, &v, true).unwrap(), json!(true));
        let o = owner(&core, "p1");
        assert_eq!(o["kind"], "vscode");
        assert_eq!(o["windowId"], "w9");
        assert_eq!(resizes(&mut host), vec![(120, 40)]);

        // The owner detaches: nobody owns it, the size stays.
        detach(&core, &json!({"id": "p1"}), &v).unwrap();
        assert_eq!(owner(&core, "p1"), Value::Null);
        assert_eq!(size(&core, "p1"), (120, 40));

        // A dormant terminal stores the size and is never owned.
        let small = json!({"id": "p2", "cols": 50, "rows": 12});
        let s = claim_size(&core, &small, &a, false).unwrap();
        assert_eq!(s["size"]["owner"], Value::Null);
        assert_eq!(size(&core, "p2"), (50, 12));
        let unknown = json!({"id": "p9", "cols": 50, "rows": 12});
        let e = claim_size(&core, &unknown, &a, false).unwrap_err();
        assert_eq!(e.message, "no such session: p9");
        let _ = std::fs::remove_dir_all(base);
    }

    /// A client of another device (`local: false`) with the engine's device id `device_id`.
    fn remote(link: u64, client: &str, device_id: &str) -> Caller {
        Caller {
            local: false,
            device_id: device_id.to_string(),
            device: format!("device-{device_id}"),
            ..Caller::test(link, client)
        }
    }

    fn auto(id: &str, cols: i64, rows: i64) -> Value {
        json!({"id": id, "cols": cols, "rows": rows, "mode": "auto"})
    }

    #[test]
    fn auto_claims_follow_the_ranks() {
        let (core, base) = test_core("ptysess-rank");
        let (mut host, _) = fake_host(&core, true, json!([]));
        let pc = Caller::test(1, "c1");
        let mac = remote(2, "c2", "d_mac");
        let mac_again = remote(3, "c3", "d_mac");
        let phone = remote(4, "c4", "d_phone");
        spawned(
            &core,
            &meta("p1", 1000),
            None,
            None,
            Some(Creator::of(&mac)),
        );
        drain(&mut host);
        let (tx, _lines) = unbounded_channel::<String>();
        let out = || Responder::link(json!(1), tx.clone());
        let s = session(&core, "p1").unwrap();
        assert_eq!(s["size"]["creator"]["deviceId"], "d_mac");
        assert_eq!(s["size"]["creator"]["device"], "device-d_mac");

        // A viewer's auto claim is refused: nothing changes, and the reply shows the real owner.
        let s = claim_size(&core, &auto("p1", 60, 20), &phone, false).unwrap();
        assert_eq!(s["size"]["owner"], Value::Null);
        assert_eq!(size(&core, "p1"), (80, 24));
        assert!(resizes(&mut host).is_empty());

        // The creator takes a free size; the PC (rank 2) takes it from the creator.
        claim_size(&core, &auto("p1", 100, 30), &mac, false).unwrap();
        assert_eq!(owner(&core, "p1")["deviceId"], "d_mac");
        assert_eq!(owner(&core, "p1")["rank"], 1);
        assert_eq!(resizes(&mut host), vec![(100, 30)]);
        attach(&core, &viewer("p1", "auto", 120, 40), &pc, out());
        assert_eq!(owner(&core, "p1")["clientId"], "c1");
        assert_eq!(resizes(&mut host), vec![(120, 40)]);

        // The creator cannot take it back, not even while the PC's view is hidden.
        claim_size(&core, &auto("p1", 100, 30), &mac, false).unwrap();
        assert_eq!(owner(&core, "p1")["clientId"], "c1");
        hide(&core, &json!({"id": "p1"}), &pc).unwrap();
        attach(&core, &viewer("p1", "auto", 100, 30), &mac, out());
        assert_eq!(owner(&core, "p1")["clientId"], "c1");
        assert_eq!(size(&core, "p1"), (120, 40));
        assert!(resizes(&mut host).is_empty());

        // An explicit fit always wins; the owner follows its own pane with auto claims.
        let force = json!({"id": "p1", "cols": 50, "rows": 15, "mode": "force"});
        claim_size(&core, &force, &phone, false).unwrap();
        assert_eq!(owner(&core, "p1")["clientId"], "c4");
        assert_eq!(owner(&core, "p1")["rank"], 0);
        claim_size(&core, &auto("p1", 52, 16), &phone, false).unwrap();
        assert_eq!(owner(&core, "p1")["clientId"], "c4");
        assert_eq!(resizes(&mut host), vec![(50, 15), (52, 16)]);

        // The creator outranks that viewer; the same device on a new connection may take over.
        claim_size(&core, &auto("p1", 100, 30), &mac, false).unwrap();
        assert_eq!(owner(&core, "p1")["clientId"], "c2");
        claim_size(&core, &auto("p1", 110, 32), &mac_again, false).unwrap();
        assert_eq!(owner(&core, "p1")["clientId"], "c3");
        assert_eq!(resizes(&mut host), vec![(100, 30), (110, 32)]);

        // Detaching frees the size (it stays); a viewer still cannot claim a free one.
        detach(&core, &json!({"id": "p1"}), &mac_again).unwrap();
        assert_eq!(owner(&core, "p1"), Value::Null);
        assert_eq!(size(&core, "p1"), (110, 32));
        claim_size(&core, &auto("p1", 60, 20), &phone, false).unwrap();
        assert_eq!(owner(&core, "p1"), Value::Null);
        assert!(resizes(&mut host).is_empty());
        let _ = std::fs::remove_dir_all(base);
    }

    /// The host answers request `id` of the last frame written for `op`.
    fn request_id(frames: &[Value], op: &str) -> u64 {
        let frame = frames.iter().rev().find(|f| str_of(f, "op") == op).unwrap();
        frame["id"].as_u64().unwrap()
    }

    /// The host's answer to request `id`.
    fn res(id: u64, r: Value) -> Value {
        json!({"t": "res", "id": id, "ok": true, "r": r})
    }

    fn data(sid: &str, d: &str, seq: Option<u64>) -> Value {
        json!({"t": "evt", "ev": "data", "sid": sid, "d": d, "seq": seq})
    }

    #[test]
    fn the_attach_reply_comes_before_the_data_behind_it() {
        let (core, base) = test_core("ptysess-route");
        let (mut host, gen) = fake_host(&core, true, json!([meta("p1", 1000)]));
        drain(&mut host);
        let (tx, mut lines) = unbounded_channel::<String>();
        let a = Caller::test(1, "c1");
        on_line(&core, gen, &data("p1", "before", Some(5)));
        let p = viewer("p1", "owner", 80, 24);
        attach(&core, &p, &a, Responder::link(json!(9), tx));
        let sent = drain(&mut host);
        let id = request_id(&sent, "sub");
        // Data the snapshot already holds arrives before the answer: not forwarded.
        on_line(&core, gen, &data("p1", "inside", Some(6)));
        assert!(drain(&mut lines).is_empty());
        let r = json!({"session": meta("p1", 1000), "seq": 6, "mode": "snapshot",
            "snapshot": {"cols": 80, "rows": 24, "vt": "x"}});
        on_line(&core, gen, &res(id, r));
        on_line(&core, gen, &data("p1", "inside", Some(6)));
        on_line(&core, gen, &data("p1", "after", Some(7)));
        let got = drain(&mut lines);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0]["t"], "res");
        assert_eq!(got[0]["id"], 9);
        assert_eq!(got[0]["r"]["seq"], 6);
        assert_eq!(got[0]["r"]["snapshot"]["vt"], "x");
        assert_eq!(got[1]["ev"], "pty.data");
        assert_eq!(got[1]["p"], json!({"id": "p1", "d": "after", "seq": 7}));
        assert_eq!(got[1]["to"], json!(["c1"]));
        // Hidden: no more data for it.
        hide(&core, &json!({"id": "p1"}), &a).unwrap();
        on_line(&core, gen, &data("p1", "hidden", Some(8)));
        assert!(drain(&mut lines).is_empty());
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn basic_mode_attaches_over_buffer() {
        let (core, base) = test_core("ptysess-v1");
        let (mut host, gen) = fake_host(&core, false, json!([meta("p1", 1000)]));
        drain(&mut host);
        let (tx, mut lines) = unbounded_channel::<String>();
        let a = Caller::test(1, "c1");
        let b = Caller::test(1, "c2");
        // A viewer attach: {session, seq: null, buffer}.
        let p = viewer("p1", "owner", 80, 24);
        attach(&core, &p, &a, Responder::link(json!(3), tx.clone()));
        let sent = drain(&mut host);
        let id = request_id(&sent, "buffer");
        assert!(sent.iter().all(|f| str_of(f, "op") != "sub"));
        let r = json!({"session": meta("p1", 1000), "buffer": "hello"});
        on_line(&core, gen, &res(id, r));
        on_line(&core, gen, &data("p1", "more\u{7}", None));
        let got = drain(&mut lines);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0]["r"]["buffer"], "hello");
        assert_eq!(got[0]["r"]["seq"], Value::Null);
        assert!(got[0]["r"].get("seq").is_some());
        let want = json!({"id": "p1", "d": "more\u{7}", "seq": null});
        assert_eq!(got[1]["p"], want);
        // The bell is computed here on pipe v1; input clears it.
        assert_eq!(session(&core, "p1").unwrap()["attention"], true);
        input(&core, &json!({"id": "p1", "d": "ls\r"})).unwrap();
        assert_eq!(session(&core, "p1").unwrap()["attention"], false);
        // An old client (no viewer): {session, buffer}.
        let old = json!({"id": "p1"});
        attach(&core, &old, &b, Responder::link(json!(4), tx));
        let id = request_id(&drain(&mut host), "buffer");
        let r = json!({"session": meta("p1", 1000), "buffer": "again"});
        on_line(&core, gen, &res(id, r));
        let got = drain(&mut lines);
        assert_eq!(got[0]["r"]["buffer"], "again");
        assert!(got[0]["r"].get("seq").is_none());
        // The host restarts: the attached clients attach again.
        let ready = json!({"pid": 8, "sessions": [meta("p1", 1000)]});
        on_host_ready(&core, false, &ready);
        let got = drain(&mut lines);
        let resync = |f: &Value| f["ev"] == "pty.resync" && f["p"]["id"] == "p1";
        assert!(got.iter().any(resync));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn unknown_terminals_are_listed_and_ended_ones_stay_gone() {
        let (core, base) = test_core("ptysess-refresh");
        let (mut host, gen) = fake_host(&core, false, json!([meta("p1", 1000)]));
        drain(&mut host);
        // Data of a terminal another client started: the list is asked for (`{sessions, nextId}`).
        on_line(&core, gen, &data("p2", "x", None));
        let id = request_id(&drain(&mut host), "list");
        let listed = json!({"sessions": [meta("p1", 1000), meta("p2", 2000)], "nextId": 3});
        on_line(&core, gen, &res(id, listed));
        assert_eq!(session(&core, "p2").unwrap()["createdAt"], 2000);
        // A killed terminal's late meta (after its exit) does not bring it back.
        kill(&core, "p2").unwrap();
        let exit = json!({"t": "evt", "ev": "exit", "sid": "p2", "exitCode": 0});
        on_line(&core, gen, &exit);
        let mut ended = meta("p2", 2000);
        ended["exited"] = json!(true);
        let late = json!({"t": "evt", "ev": "meta", "sid": "p2", "session": ended});
        on_line(&core, gen, &late);
        assert!(session(&core, "p2").is_none());
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn program_titles_are_listed_and_batched_slowly() {
        let (core, base) = test_core("ptysess-titles");
        let mut m = meta("p1", 1000);
        m["titleSet"] = json!(false);
        m["programTitle"] = json!("vim");
        let (mut host, gen) = fake_host(&core, true, json!([m.clone()]));
        drain(&mut host);
        let s = session(&core, "p1").unwrap();
        assert_eq!(s["titleSet"], false);
        assert_eq!(s["programTitle"], "vim");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            // A batch of program titles only waits a second; another change brings it forward.
            let meta_ev = |m: &Value| json!({"t": "evt", "ev": "meta", "sid": "p1", "session": m});
            m["programTitle"] = json!("htop");
            m["seq"] = json!(10);
            on_line(&core, gen, &meta_ev(&m));
            let due = lock(&core.pty).changed_due.unwrap();
            assert!(due >= Instant::now() + Duration::from_millis(900));
            m["cwd"] = json!("/tmp");
            on_line(&core, gen, &meta_ev(&m));
            let due = lock(&core.pty).changed_due.unwrap();
            assert!(due <= Instant::now() + CHANGED_COALESCE);
        });
        assert_eq!(session(&core, "p1").unwrap()["programTitle"], "htop");
        // A rename sets titleSet here at once; a reset asks the host and clears it.
        rename(&core, &json!({"id": "p1", "title": "Build"})).unwrap();
        assert_eq!(session(&core, "p1").unwrap()["titleSet"], true);
        rename(&core, &json!({"id": "p1", "reset": true})).unwrap();
        let sent = drain(&mut host);
        let reset = |f: &Value| f["op"] == "meta" && f["resetTitle"] == true;
        assert!(sent.iter().any(reset));
        assert_eq!(session(&core, "p1").unwrap()["titleSet"], false);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn the_node_host_sends_titles_when_asked() {
        let (core, base) = test_core("ptysess-node-titles");
        let (mut host, gen) = fake_host(&core, false, json!([meta("p1", 1000)]));
        assert!(!core.host.titles());
        let id = request_id(&drain(&mut host), "titles");
        let titles = json!({"sessions": [{"sid": "p1", "titleSet": false, "programTitle": "vim"}]});
        on_line(&core, gen, &res(id, titles));
        assert!(core.host.titles());
        assert_eq!(session(&core, "p1").unwrap()["programTitle"], "vim");
        // A Meta1 `meta` (no title keys) keeps them; a `title` event changes them.
        let late = json!({"t": "evt", "ev": "meta", "sid": "p1", "session": meta("p1", 1000)});
        on_line(&core, gen, &late);
        assert_eq!(session(&core, "p1").unwrap()["programTitle"], "vim");
        let mut ev = json!({"t": "evt", "ev": "title", "sid": "p1", "titleSet": true});
        ev["programTitle"] = Value::Null;
        on_line(&core, gen, &ev);
        let s = session(&core, "p1").unwrap();
        assert_eq!(s["titleSet"], true);
        assert_eq!(s["programTitle"], Value::Null);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn input_refuses_ended_terminals() {
        let (core, base) = test_core("ptysess-input");
        let mut ended = meta("p2", 2000);
        ended["exited"] = json!(true);
        let (mut host, gen) = fake_host(&core, true, json!([meta("p1", 1000), ended]));
        drain(&mut host);
        input(&core, &json!({"id": "p1", "d": "x"})).unwrap();
        let sent = drain(&mut host);
        assert_eq!(sent[0], json!({"op": "input", "sid": "p1", "d": "x"}));
        let e = input(&core, &json!({"id": "p2", "d": "x"})).unwrap_err();
        assert_eq!(e.message, "session has exited");
        let exit = json!({"t": "evt", "ev": "exit", "sid": "p1", "exitCode": 0});
        on_line(&core, gen, &exit);
        let e = input(&core, &json!({"id": "p1", "d": "x"})).unwrap_err();
        assert_eq!(e.message, "session has exited");
        assert_eq!(counts(&core), (0, 0));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn claude_json_passes_the_new_fields() {
        let c = json!({"running": false, "sessionId": "s1", "source": "hook", "cwd": "/w",
            "configDir": "/h/.claude-a", "resumeWaiting": true, "args": ["--model", "opus", 3],
            "seenAt": 5});
        let want = json!({"running": false, "sessionId": "s1", "cwd": "/w",
            "configDir": "/h/.claude-a", "resumeWaiting": true, "args": ["--model", "opus"]});
        assert_eq!(claude_json(&c), want);
        // A 2.1 host: only what it has.
        let old = json!({"running": true, "sessionId": "s1", "source": "argv"});
        let only = json!({"running": true, "sessionId": "s1"});
        assert_eq!(claude_json(&old), only);
        let bad = json!({"cwd": 3, "configDir": null, "resumeWaiting": "yes"});
        let none = json!({"running": null, "sessionId": null});
        assert_eq!(claude_json(&bad), none);
        let many: Vec<String> = (0..40).map(|i| format!("a{i}")).collect();
        let got = claude_json(&json!({"args": many}));
        assert_eq!(got["args"].as_array().unwrap().len(), CLAUDE_ARGS_MAX);
        // pty.list and ptysess::session carry it.
        let (core, base) = test_core("ptysess-claude");
        let mut m = meta("p1", 1000);
        m["claude"] = c;
        let (mut host, _) = fake_host(&core, true, json!([m]));
        drain(&mut host);
        assert_eq!(session(&core, "p1").unwrap()["claude"], want);
        assert_eq!(list(&core, None)[0]["claude"]["resumeWaiting"], true);
        let _ = std::fs::remove_dir_all(base);
    }
}
