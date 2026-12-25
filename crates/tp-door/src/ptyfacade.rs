//! The door's side of the terminals (m67 §6.12; ptyFacade.js, shellSetting.js, m5 §8): the
//! terminals live in termpocket-ptyd behind tp-services, which own everything phones see. What is
//! left here:
//!
//! * `pty.*` from phones go to tp-services through the bus: `pty.create` and `pty.kill` through
//!   [`PtyFacade::call`], every other one by the front door's ordered forward (m5 D21: the reply is
//!   queued in the bus reader step, before any later event), which then calls
//!   [`PtyFacade::on_forwarded`] in that same step;
//! * `pty.list` is answered from a cache fed by `pty.changed` / `pty.exit`, fast even while
//!   tp-services are busy or down;
//! * the VS Code mirror plumbing: every window is a pseudo client `vs:<windowId>` of tp-services;
//!   the output they route to it goes to the window as `mirror.data` ([`MirrorSink`], the hub);
//! * `/status.terminals` and `/status.ptyHost`;
//! * `pty.setDefaultShell` (config.json `defaultShell`).
//!
//! Output routed to a window while its `pty.attach` is in flight is held and sent right after
//! `mirror.open` (m5 D21: no output may overtake the open, none may be lost).

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Waker};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::config;
use crate::door::{Caller, DoorError, Reply};
use crate::log::Log;
use crate::util::{js_slice, lock};

pub(crate) const PTY_RECONNECTING: &str = "terminal host is reconnecting; try again in a moment";
pub(crate) const PTY_NEEDS_APP: &str = "terminals need the TermPocket app";

/// The methods [`PtyFacade::call`] answers (registered in the front door's method table); every
/// other `pty.*` is forwarded by the front door itself.
pub(crate) const METHODS: [&str; 4] = ["pty.list", "pty.create", "pty.kill", "pty.setDefaultShell"];

/// A mirrored terminal that left the list: its `mirror.exit` is due after this unless `pty.exit`
/// comes first.
const MIRROR_EXIT_FALLBACK: Duration = Duration::from_millis(3000);
/// `pty.list` right after tp-services (re)connected waits at most this long for their list.
const LIST_LOAD_WAIT: Duration = Duration::from_millis(2000);
/// `mirror.rebind` from a window that reconnected to a new door waits at most this long.
const REBIND_LOAD_WAIT: Duration = Duration::from_millis(10_000);
/// A re-bound terminal missing from the list: how long to wait for the terminal host to connect
/// before asking tp-services again (an app that has just started).
const REBIND_HOST_WAIT: Duration = Duration::from_millis(5_000);
/// The services already wait up to 3 s for the pid of a new terminal.
const PID_WAIT: Duration = Duration::from_millis(3000);
const PSEUDO_PREFIX: &str = "vs:";

/// A call to tp-services under way.
pub(crate) type BoxReply = Pin<Box<dyn Future<Output = Reply> + Send>>;
/// A `mirror.open` request under way (already queued on the window's socket).
pub(crate) type OpenFuture = Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>;
/// `(event, payload)` to every `/ws` client, or `(client, event, payload)` to one.
pub(crate) type BroadcastFn = Arc<dyn Fn(&str, Value) + Send + Sync>;
pub(crate) type SendToFn = Arc<dyn Fn(&str, &str, Value) + Send + Sync>;
/// The name of a VS Code window (the `device` of its pseudo client).
pub(crate) type NameFn = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// tp-services as the facade uses them (svcClient.js: `call`, `send`, `connected`, `features`,
/// `ptyInfo`, `onClientClose`).
pub(crate) trait PtyBus: Send + Sync {
    /// A call as `client` (`None`: the door itself).
    fn call(&self, m: &str, p: Value, client: Option<&Caller>) -> BoxReply;
    /// A notification (`{"op":"pty.mirror",…}`); false while disconnected.
    fn send(&self, op: Value) -> bool;
    fn connected(&self) -> bool;
    fn features(&self) -> Vec<String>;
    /// `{mode, pid, startedAt, version}` of the terminal host, when known.
    fn pty_info(&self) -> Option<Value>;
    /// `client.closed` for a pseudo client.
    fn client_closed(&self, client: &str);
}

/// The VS Code windows as the facade uses them (the hub).
pub(crate) trait MirrorSink: Send + Sync {
    fn has_window(&self, window: &str) -> bool;
    /// Queues `mirror.open {session, buffer}` on the window's socket now; the future is its answer.
    fn open(&self, window: &str, session: Value, buffer: String) -> Result<OpenFuture, String>;
    fn data(&self, window: &str, id: &str, d: &str);
    fn exit(&self, window: &str, id: &str, exit_code: Option<i64>);
}

struct Mirror {
    /// Identifies this mirror (a later one for the same terminal is another).
    seq: u64,
    window: String,
    open: bool,
    exit_sent: bool,
    /// `pty.attach` as the window is in flight: output is held in `held`.
    attaching: bool,
    held: Vec<String>,
}

#[derive(Default)]
struct St {
    /// The sessions as tp-services last described them, in their order.
    cache: Vec<Value>,
    mirrors: HashMap<String, Mirror>,
    /// pty id → the window it was last mirrored into (kept when the window goes away).
    hints: HashMap<String, String>,
    /// pty id → the `/ws` clients attached through this door (for `/status` only).
    attachments: HashMap<String, Vec<String>>,
    removal: HashMap<String, JoinHandle<()>>,
    next_seq: u64,
    disposed: bool,
    changed_pending: bool,
    changed_seen: u64,
    conn_gen: u64,
    host_reachable: bool,
    list_settled: bool,
    ever_connected: bool,
}

impl St {
    fn find(&self, id: &str) -> Option<&Value> {
        self.cache.iter().find(|s| s["id"] == id)
    }

    fn upsert(&mut self, s: &Value) {
        if !is_session(s) {
            return;
        }
        match self.cache.iter_mut().find(|x| x["id"] == s["id"]) {
            Some(slot) => *slot = s.clone(),
            None => self.cache.push(s.clone()),
        }
    }

    /// The Session a client sees, with this door's mirror state.
    fn to_json(&self, s: &Value) -> Value {
        if !is_session(s) {
            return s.clone();
        }
        let id = s["id"].as_str().unwrap_or_default();
        let mirror = match self.mirrors.get(id) {
            Some(m) => json!({"windowId": m.window}),
            None => match s.pointer("/mirror/windowId").and_then(Value::as_str) {
                Some(w) => json!({ "windowId": w }),
                None => Value::Null,
            },
        };
        let mut out = s.clone();
        out["mirror"] = mirror;
        out
    }

    fn cancel_removal(&mut self, id: &str) {
        if let Some(t) = self.removal.remove(id) {
            t.abort();
        }
    }

    fn drop_mirror(&mut self, id: &str, seq: u64) {
        if self.mirrors.get(id).is_some_and(|m| m.seq == seq) {
            self.mirrors.remove(id);
        }
        self.hints.remove(id);
        self.cancel_removal(id);
    }

    /// The services' copy says `window` shows `id`: cleared until their next `pty.changed`.
    fn forget_shown(&mut self, id: &str, window: &str) {
        if let Some(s) = self.cache.iter_mut().find(|s| s["id"] == id) {
            if s.pointer("/mirror/windowId").and_then(Value::as_str) == Some(window) {
                s["mirror"] = Value::Null;
            }
        }
    }

    fn new_mirror(&mut self, id: &str, window: &str) -> u64 {
        self.next_seq += 1;
        let m = Mirror {
            seq: self.next_seq,
            window: window.to_string(),
            open: false,
            exit_sent: false,
            attaching: false,
            held: Vec::new(),
        };
        self.mirrors.insert(id.to_string(), m);
        self.hints.insert(id.to_string(), window.to_string());
        self.next_seq
    }
}

fn is_session(s: &Value) -> bool {
    s.get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty())
}

fn coded(code: &'static str, message: impl Into<String>) -> DoorError {
    DoorError {
        code: Some(code),
        message: message.into(),
        data: None,
    }
}

fn plain(message: impl Into<String>) -> DoorError {
    DoorError {
        code: None,
        message: message.into(),
        data: None,
    }
}

fn object(p: Value) -> Value {
    if p.is_object() {
        p
    } else {
        Value::Object(Map::new())
    }
}

/// The terminals facade.
pub(crate) struct PtyFacade {
    me: Weak<PtyFacade>,
    bus: Option<Arc<dyn PtyBus>>,
    log: Log,
    config_path: Option<PathBuf>,
    st: Mutex<St>,
    listed: Notify,
    sink: Mutex<Option<Arc<dyn MirrorSink>>>,
    broadcast: Mutex<Option<BroadcastFn>>,
    send_to: Mutex<Option<SendToFn>>,
    window_name: Mutex<Option<NameFn>>,
}

impl PtyFacade {
    /// `bus`: tp-services (`None`: no terminals); `config_path`: where `pty.setDefaultShell`
    /// writes.
    pub(crate) fn new(
        bus: Option<Arc<dyn PtyBus>>,
        log: Log,
        config_path: Option<PathBuf>,
    ) -> Arc<PtyFacade> {
        Arc::new_cyclic(|me| PtyFacade {
            me: me.clone(),
            bus,
            log,
            config_path,
            st: Mutex::new(St::default()),
            listed: Notify::new(),
            sink: Mutex::new(None),
            broadcast: Mutex::new(None),
            send_to: Mutex::new(None),
            window_name: Mutex::new(None),
        })
    }

    pub(crate) fn set_mirror_sink(&self, sink: Option<Arc<dyn MirrorSink>>) {
        *lock(&self.sink) = sink;
    }

    /// `pty.changed` to every `/ws` client, `pty.resync` to one.
    pub(crate) fn set_clients(&self, broadcast: Option<BroadcastFn>, send_to: Option<SendToFn>) {
        *lock(&self.broadcast) = broadcast;
        *lock(&self.send_to) = send_to;
    }

    pub(crate) fn set_window_name(&self, f: Option<NameFn>) {
        *lock(&self.window_name) = f;
    }

    fn sink(&self) -> Option<Arc<dyn MirrorSink>> {
        lock(&self.sink).clone()
    }

    fn managed(&self) -> bool {
        self.bus.is_some()
    }

    fn connected(&self) -> bool {
        self.bus.as_ref().is_some_and(|b| b.connected())
    }

    fn has_pty2(&self) -> bool {
        let pty2 = |b: &Arc<dyn PtyBus>| b.features().iter().any(|f| f == "pty2");
        self.connected() && self.bus.as_ref().is_some_and(pty2)
    }

    fn unavailable(&self) -> DoorError {
        let text = if self.managed() {
            PTY_RECONNECTING
        } else {
            PTY_NEEDS_APP
        };
        coded("E_NOSVC", text)
    }

    fn spawn<F>(&self, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(fut);
        }
    }

    // ---- sessions ------------------------------------------------------------------------

    /// The cached sessions as clients see them.
    pub(crate) fn list(&self) -> Vec<Value> {
        let st = lock(&self.st);
        st.cache.iter().map(|s| st.to_json(s)).collect()
    }

    /// One cached session as clients see it.
    pub(crate) fn get(&self, id: &str) -> Option<Value> {
        let st = lock(&self.st);
        st.find(id).map(|s| st.to_json(s))
    }

    /// Is `id` mirrored into `window` (extensions may only drive their own mirrors)?
    pub(crate) fn owned(&self, window: &str, id: &str) -> Option<Value> {
        let st = lock(&self.st);
        let mine = st.mirrors.get(id).is_some_and(|m| m.window == window);
        let s = st.find(id)?;
        mine.then(|| st.to_json(s))
    }

    /// Remembers the session a reply carried (a Session, or `{session, …}`).
    fn learn(&self, r: &Value) {
        let mut st = lock(&self.st);
        let created = r
            .get("createdAt")
            .and_then(Value::as_f64)
            .is_some_and(f64::is_finite);
        if is_session(r) && created {
            st.upsert(r);
        } else if let Some(s) = r.get("session").filter(|s| is_session(s)) {
            st.upsert(s);
        }
    }

    /// A terminal left the list (killed, pruned, gone with its host).
    fn on_removed(&self, id: &str) {
        let mut st = lock(&self.st);
        st.cache.retain(|s| s["id"] != id);
        st.attachments.remove(id);
        let Some(m) = st.mirrors.get(id) else {
            st.hints.remove(id);
            return;
        };
        let seq = m.seq;
        if m.exit_sent {
            st.drop_mirror(id, seq);
            return;
        }
        if st.removal.contains_key(id) {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let me = self.me.clone();
        let key = id.to_string();
        let task = rt.spawn(async move {
            tokio::time::sleep(MIRROR_EXIT_FALLBACK).await;
            if let Some(me) = me.upgrade() {
                me.removal_due(&key);
            }
        });
        st.removal.insert(id.to_string(), task);
    }

    fn removal_due(&self, id: &str) {
        let seq = {
            let mut st = lock(&self.st);
            st.removal.remove(id);
            st.mirrors.get(id).map(|m| m.seq)
        };
        let Some(seq) = seq else {
            return;
        };
        self.mirror_exit(id, None);
        lock(&self.st).drop_mirror(id, seq);
    }

    /// The services' complete list.
    fn replace_all(&self, sessions: &[Value]) {
        let gone: Vec<String> = {
            let mut st = lock(&self.st);
            let mut seen: Vec<&str> = Vec::new();
            for s in sessions.iter().filter(|s| is_session(s)) {
                st.upsert(s);
                let id = s["id"].as_str().unwrap_or_default();
                st.cancel_removal(id);
                seen.push(id);
            }
            st.cache
                .iter()
                .filter_map(|s| s["id"].as_str())
                .filter(|id| !seen.contains(id))
                .map(String::from)
                .collect()
        };
        for id in gone {
            self.on_removed(&id);
        }
    }

    /// `pty.changed` with the cached list (coalesced).
    pub(crate) fn emit_changed(&self) {
        {
            let mut st = lock(&self.st);
            if st.changed_pending || st.disposed {
                return;
            }
            st.changed_pending = true;
        }
        let me = self.me.clone();
        self.spawn(async move {
            tokio::task::yield_now().await;
            let Some(me) = me.upgrade() else {
                return;
            };
            lock(&me.st).changed_pending = false;
            let f = lock(&me.broadcast).clone();
            if let Some(f) = f {
                f("pty.changed", json!({ "sessions": me.list() }));
            }
        });
    }

    // ---- tp-services ---------------------------------------------------------------------

    fn settle_list(&self) {
        lock(&self.st).list_settled = true;
        self.listed.notify_waiters();
    }

    fn list_ready(&self, while_down: bool) -> bool {
        let (disposed, settled) = {
            let st = lock(&self.st);
            (st.disposed, st.list_settled)
        };
        disposed || settled || !self.managed() || (!while_down && !self.connected())
    }

    /// Waits until the cache holds the services' list of this connection, at most `timeout`.
    async fn when_listed(&self, timeout: Duration, while_down: bool) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.listed.notified();
            if self.list_ready(while_down) {
                return;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return;
            }
        }
    }

    /// `m` to tp-services as `client`; an `E_NOSVC` reads as the terminal text.
    async fn forward(&self, m: &str, p: Value, client: Option<&Caller>) -> Reply {
        if lock(&self.st).disposed {
            return Err(plain("agent is shutting down"));
        }
        let Some(bus) = self.bus.as_ref().filter(|b| b.connected()) else {
            return Err(self.unavailable());
        };
        match bus.call(m, object(p), client).await {
            Err(e) if e.code == Some("E_NOSVC") => Err(self.unavailable()),
            other => other,
        }
    }

    fn send_mirror(&self, id: &str, window: Option<&str>) {
        if let Some(bus) = self.bus.as_ref().filter(|b| b.connected()) {
            bus.send(json!({"op": "pty.mirror", "id": id, "windowId": window}));
        }
    }

    /// The pseudo client of a VS Code window.
    fn vs_client(&self, window: &str) -> Caller {
        let f = lock(&self.window_name).clone();
        let name = f.map(|f| f(window)).unwrap_or_default();
        Caller {
            client: format!("{PSEUDO_PREFIX}{window}"),
            via: "direct".to_string(),
            name: "VS Code".to_string(),
            device: js_slice(&name, 64).to_string(),
            local: true,
            device_id: String::new(),
            kind: String::new(),
        }
    }

    /// tp-services connected (or reconnected): the list is loaded, mirrors attach again and
    /// attached phones are told to resync.
    pub(crate) fn on_svc_connected(&self) {
        let (gen, changed_before, again) = {
            let mut st = lock(&self.st);
            st.conn_gen += 1;
            st.host_reachable = false;
            st.list_settled = false;
            let again = st.ever_connected;
            st.ever_connected = true;
            (st.conn_gen, st.changed_seen, again)
        };
        let me = self.me.clone();
        if let Some(bus) = self.bus.clone() {
            let call = bus.call("pty.list", json!({}), None);
            self.spawn(async move {
                let r = call.await;
                let Some(me) = me.upgrade() else {
                    return;
                };
                me.list_loaded(gen, changed_before, r);
            });
        }
        if !again {
            return;
        }
        let open: Vec<(String, String, u64)> = {
            let st = lock(&self.st);
            st.mirrors
                .iter()
                .filter(|(_, m)| m.open)
                .map(|(id, m)| (id.clone(), m.window.clone(), m.seq))
                .collect()
        };
        for (id, window, seq) in open {
            let me = self.me.clone();
            self.spawn(async move {
                let Some(me) = me.upgrade() else {
                    return;
                };
                let client = me.vs_client(&window);
                match me
                    .forward("pty.attach", json!({ "id": id }), Some(&client))
                    .await
                {
                    Ok(_) => {
                        let same = lock(&me.st).mirrors.get(&id).is_some_and(|m| m.seq == seq);
                        if same {
                            me.send_mirror(&id, Some(&window));
                        }
                    }
                    Err(e) => {
                        let msg = e.message;
                        me.log
                            .debug(&format!("pty {id}: mirror re-attach failed: {msg}"));
                    }
                }
            });
        }
        let attached: Vec<(String, Vec<String>)> = {
            let st = lock(&self.st);
            st.attachments
                .iter()
                .map(|(id, c)| (id.clone(), c.clone()))
                .collect()
        };
        let send_to = lock(&self.send_to).clone();
        if let Some(send_to) = send_to {
            for (id, clients) in attached {
                for c in clients {
                    send_to(&c, "pty.resync", json!({ "id": id }));
                }
            }
        }
    }

    fn list_loaded(&self, gen: u64, changed_before: u64, r: Reply) {
        let (current, unchanged) = {
            let st = lock(&self.st);
            (
                st.conn_gen == gen && !st.disposed,
                st.changed_seen == changed_before,
            )
        };
        match r {
            Ok(Value::Array(sessions)) if current => {
                lock(&self.st).host_reachable = true;
                if unchanged {
                    self.replace_all(&sessions);
                    self.emit_changed();
                }
                self.settle_list();
            }
            Ok(_) if current => {
                lock(&self.st).host_reachable = true;
                self.settle_list();
            }
            Ok(_) => {}
            Err(e) => {
                let msg = e.message;
                self.log
                    .debug(&format!("terminal list after connecting: {msg}"));
                if lock(&self.st).conn_gen == gen {
                    self.settle_list();
                }
            }
        }
    }

    /// tp-services went away: calls wait for the list of the next connection.
    pub(crate) fn on_svc_disconnected(&self) {
        {
            let mut st = lock(&self.st);
            st.conn_gen += 1;
            st.host_reachable = false;
            st.list_settled = false;
        }
        self.listed.notify_waiters();
    }

    /// A broadcast from tp-services (every phone gets it too).
    pub(crate) fn on_svc_event(&self, ev: &str, p: &Value) {
        if lock(&self.st).disposed || !p.is_object() {
            return;
        }
        if ev == "pty.changed" {
            if let Some(sessions) = p.get("sessions").and_then(Value::as_array) {
                {
                    let mut st = lock(&self.st);
                    st.changed_seen += 1;
                    st.host_reachable = true;
                }
                self.replace_all(sessions);
                self.settle_list();
            }
            return;
        }
        if ev == "pty.exit" {
            if let Some(id) = p.get("id").and_then(Value::as_str) {
                let exit_code = p.get("exitCode").and_then(Value::as_i64);
                {
                    let mut st = lock(&self.st);
                    if let Some(s) = st.cache.iter_mut().find(|s| s["id"] == id) {
                        s["exited"] = Value::Bool(true);
                        s["exitCode"] = exit_code.map_or(Value::Null, Value::from);
                    }
                }
                self.mirror_exit(id, exit_code);
            }
        }
    }

    /// An event tp-services addressed to a pseudo client `vs:<windowId>`.
    pub(crate) fn on_pseudo(&self, client: &str, ev: &str, p: &Value) {
        let Some(window) = client.strip_prefix(PSEUDO_PREFIX) else {
            return;
        };
        let Some(id) = p.get("id").and_then(Value::as_str) else {
            return;
        };
        match ev {
            "pty.data" => {
                let Some(d) = p.get("d").and_then(Value::as_str) else {
                    return;
                };
                {
                    let mut st = lock(&self.st);
                    if st.disposed {
                        return;
                    }
                    let Some(m) = st.mirrors.get_mut(id).filter(|m| m.window == window) else {
                        return;
                    };
                    if !m.open {
                        // Held while the attach is in flight; earlier output is in its buffer.
                        if m.attaching {
                            m.held.push(d.to_string());
                        }
                        return;
                    }
                }
                if let Some(sink) = self.sink() {
                    sink.data(window, id, d);
                }
            }
            "pty.exit" => {
                let mine = lock(&self.st)
                    .mirrors
                    .get(id)
                    .is_some_and(|m| m.window == window);
                if mine {
                    self.mirror_exit(id, p.get("exitCode").and_then(Value::as_i64));
                }
            }
            "pty.resync" => {
                let msg = format!(
                    "pty {id}: the terminal host reconnected; the VS Code window may miss some \
                     output"
                );
                self.log.debug(&msg);
            }
            _ => {}
        }
    }

    fn mirror_exit(&self, id: &str, exit_code: Option<i64>) {
        let window = {
            let mut st = lock(&self.st);
            match st.mirrors.get_mut(id) {
                Some(m) if !m.exit_sent => {
                    m.exit_sent = true;
                    m.window.clone()
                }
                _ => return,
            }
        };
        if let Some(sink) = self.sink() {
            sink.exit(&window, id, exit_code);
        }
    }

    // ---- operations ----------------------------------------------------------------------

    /// `pty.create`; with `vscodeWindowId` the terminal is mirrored into that window (the caller
    /// then opens the mirror).
    pub(crate) async fn create(&self, p: Value, client: Option<&Caller>) -> Reply {
        if lock(&self.st).disposed {
            return Err(plain("agent is shutting down"));
        }
        let p = object(p);
        let window = p
            .get("vscodeWindowId")
            .and_then(Value::as_str)
            .filter(|w| !w.is_empty())
            .map(String::from);
        if let Some(w) = &window {
            if !self.sink().is_some_and(|s| s.has_window(w)) {
                return Err(plain("vscode window not connected"));
            }
        }
        let pseudo = window.as_deref().map(|w| self.vs_client(w));
        let caller = client.or(pseudo.as_ref());
        let s = self.forward("pty.create", p, caller).await?;
        if !is_session(&s) {
            return Err(plain("the terminal host returned no session"));
        }
        let id = s["id"].as_str().unwrap_or_default().to_string();
        let out = {
            let mut st = lock(&self.st);
            st.upsert(&s);
            if let Some(w) = &window {
                st.new_mirror(&id, w);
            }
            let current = st.find(&id).cloned().unwrap_or_else(|| s.clone());
            st.to_json(&current)
        };
        let tail = window
            .as_deref()
            .map(|w| format!(" (mirrored to {w})"))
            .unwrap_or_default();
        self.log.info(&format!("pty {id} started{tail}"));
        Ok(out)
    }

    /// The session once it has a pid (or exited, or left the list, or 3 s passed).
    pub(crate) async fn wait_for_pid(&self, s: &Value) -> Value {
        let id = s["id"].as_str().unwrap_or_default().to_string();
        let deadline = tokio::time::Instant::now() + PID_WAIT;
        loop {
            let done = {
                let st = lock(&self.st);
                match st.find(&id) {
                    None => true,
                    Some(x) => {
                        let pid = x.get("pid").and_then(Value::as_i64).is_some_and(|p| p > 0);
                        pid || x.get("exited") == Some(&Value::Bool(true))
                    }
                }
            };
            if done || tokio::time::Instant::now() >= deadline {
                return self.get(&id).unwrap_or_else(|| s.clone());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Opens the VS Code terminal of a mirrored session (in the background): attach as the
    /// window, then `pty.mirror` to tp-services and `mirror.open` to the window, then the output
    /// held meanwhile.
    pub(crate) fn open_mirror(&self, id: &str, window: Option<&str>) {
        if self.sink().is_none() || self.bus.is_none() {
            return;
        }
        let (window, seq) = {
            let mut st = lock(&self.st);
            let current = st.mirrors.get(id).map(|m| (m.window.clone(), m.seq));
            let window = match (window.filter(|w| !w.is_empty()), &current) {
                (Some(w), _) => w.to_string(),
                (None, Some((w, _))) => w.clone(),
                (None, None) => return,
            };
            let seq = match current {
                Some((w, seq)) if w == window => seq,
                _ => st.new_mirror(id, &window),
            };
            if let Some(m) = st.mirrors.get_mut(id) {
                m.attaching = true;
            }
            (window, seq)
        };
        let me = self.me.clone();
        let id = id.to_string();
        self.spawn(async move {
            if let Some(me) = me.upgrade() {
                me.open_mirror_run(&id, &window, seq).await;
            }
        });
    }

    async fn open_mirror_run(&self, id: &str, window: &str, seq: u64) {
        let client = self.vs_client(window);
        let attached = self
            .forward("pty.attach", json!({ "id": id }), Some(&client))
            .await;
        let failure = match attached {
            Ok(r) => match self.opened(id, window, seq, &r) {
                Some(Ok(open)) => open.await.err(),
                Some(Err(e)) => Some(e),
                None => None,
            },
            Err(e) => Some(e.message),
        };
        if let Some(e) = failure {
            self.log
                .warn(&format!("pty {id}: mirror.open in {window} failed: {e}"));
            let mine = lock(&self.st).mirrors.get(id).is_some_and(|m| m.seq == seq);
            if mine {
                lock(&self.st).drop_mirror(id, seq);
                self.send_mirror(id, None);
            }
        }
    }

    /// The attach answer's continuation: the mirror is open; `pty.mirror`, then `mirror.open`,
    /// then the held output. `None`: the mirror was replaced meanwhile.
    fn opened(
        &self,
        id: &str,
        window: &str,
        seq: u64,
        r: &Value,
    ) -> Option<Result<OpenFuture, String>> {
        self.learn(r);
        let session = {
            let st = lock(&self.st);
            if !st.mirrors.get(id).is_some_and(|m| m.seq == seq) {
                return None;
            }
            let base = match r.get("session").filter(|s| is_session(s)) {
                Some(s) => s.clone(),
                None => st.find(id).cloned().unwrap_or_else(|| json!({ "id": id })),
            };
            st.to_json(&base)
        };
        self.send_mirror(id, Some(window));
        let buffer = r
            .get("buffer")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let Some(sink) = self.sink() else {
            self.release_held(id, window, seq);
            return None;
        };
        // Output stays held until `mirror.open` is queued: nothing may overtake it.
        let open = sink.open(window, session, buffer);
        if open.is_ok() {
            self.release_held(id, window, seq);
        }
        Some(open)
    }

    /// Sends the output held while the mirror opened, then lets new output through. Output that
    /// arrives meanwhile joins `held` and goes out in the next round, so none overtakes older
    /// output (m5 D21).
    fn release_held(&self, id: &str, window: &str, seq: u64) {
        let sink = self.sink();
        loop {
            let held = {
                let mut st = lock(&self.st);
                let Some(m) = st.mirrors.get_mut(id).filter(|m| m.seq == seq) else {
                    return;
                };
                let held = std::mem::take(&mut m.held);
                if held.is_empty() {
                    m.open = true;
                    m.attaching = false;
                    return;
                }
                held
            };
            if let Some(sink) = &sink {
                for d in held {
                    sink.data(window, id, &d);
                }
            }
        }
    }

    /// A window re-binds one of its mirror terminals after (re)connecting: `{ptyId, ok:true,
    /// session, buffer}` or `{ptyId, ok:false, gone, e}`; an error while tp-services are down.
    pub(crate) async fn rebind_mirror(&self, window: &str, id: &str) -> Reply {
        self.when_listed(REBIND_LOAD_WAIT, true).await;
        if lock(&self.st).find(id).is_none() {
            self.refresh_for(id, REBIND_HOST_WAIT).await;
        }
        let owner = {
            let st = lock(&self.st);
            let Some(s) = st.find(id) else {
                return Ok(gone(id));
            };
            let local = st.mirrors.get(id).map(|m| m.window.clone());
            let shown = s.pointer("/mirror/windowId").and_then(Value::as_str);
            let hint = s
                .get("mirrorWindowId")
                .and_then(Value::as_str)
                .filter(|h| !h.is_empty());
            local
                .or_else(|| shown.map(String::from))
                .or_else(|| hint.map(String::from))
                .or_else(|| st.hints.get(id).cloned())
        };
        if owner.as_deref() != Some(window) {
            let e = if owner.is_some() {
                "shown in another VS Code window"
            } else {
                "not a mirrored terminal of this window"
            };
            return Ok(json!({"ptyId": id, "ok": false, "gone": false, "e": e}));
        }
        let seq = {
            let mut st = lock(&self.st);
            let seq = st.new_mirror(id, window);
            if let Some(m) = st.mirrors.get_mut(id) {
                m.attaching = true;
            }
            seq
        };
        let client = self.vs_client(window);
        let r = match self
            .forward("pty.attach", json!({ "id": id }), Some(&client))
            .await
        {
            Ok(r) => r,
            Err(e) => {
                {
                    let mut st = lock(&self.st);
                    if st.mirrors.get(id).is_some_and(|m| m.seq == seq) {
                        st.mirrors.remove(id);
                    }
                }
                if e.message.contains("no such session") {
                    return Ok(gone(id));
                }
                return Err(e);
            }
        };
        self.learn(&r);
        let session = {
            let st = lock(&self.st);
            if !st.mirrors.get(id).is_some_and(|m| m.seq == seq) {
                let e = "shown in another VS Code window";
                return Ok(json!({"ptyId": id, "ok": false, "gone": false, "e": e}));
            }
            let base = match r.get("session").filter(|s| is_session(s)) {
                Some(s) => s.clone(),
                None => st.find(id).cloned().unwrap_or_else(|| json!({ "id": id })),
            };
            st.to_json(&base)
        };
        self.send_mirror(id, Some(window));
        self.release_held(id, window, seq);
        let buffer = r.get("buffer").and_then(Value::as_str).unwrap_or_default();
        Ok(json!({"ptyId": id, "ok": true, "session": session, "buffer": buffer}))
    }

    /// A terminal the cached list does not hold: right after a start that list can predate the
    /// terminal host (tp-services answered before termpocket-ptyd was connected, and the
    /// `pty.changed` that brings the terminals back is still coalescing). Waits up to `wait` for
    /// the host (`pty2`), then asks tp-services again and takes their list when it has `id` and
    /// no `pty.changed` came meanwhile (that one is at least as new).
    async fn refresh_for(&self, id: &str, wait: Duration) {
        let deadline = tokio::time::Instant::now() + wait;
        while !self.has_pty2() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let before = lock(&self.st).changed_seen;
        let Ok(Value::Array(sessions)) = self.forward("pty.list", json!({}), None).await else {
            return;
        };
        let unchanged = lock(&self.st).changed_seen == before;
        if unchanged && sessions.iter().any(|s| s["id"] == id) {
            self.replace_all(&sessions);
            self.emit_changed();
        }
    }

    /// The caller of a mirror call: the window's pseudo client, else the door itself.
    fn mirror_caller(&self, id: &str) -> Option<Caller> {
        let window = lock(&self.st).mirrors.get(id).map(|m| m.window.clone());
        window.map(|w| self.vs_client(&w))
    }

    /// Forwards `m` as the mirror's window in the background (errors are only logged).
    /// Input and size calls go out now, in the order the window sent them (bus.call sends on its
    /// first poll, as gate::run does): spawned first, a window's keystrokes could reach the
    /// terminal out of order. Only the wait for the reply runs on its own task. `pty.kill` stays
    /// wholly on a task (its reply removes the session from the cache).
    fn forward_later(&self, m: &'static str, p: Value, id: &str, learn: bool) {
        let me = self.me.clone();
        let caller = self.mirror_caller(id);
        let id = id.to_string();
        let mut fut: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(async move {
            let Some(me) = me.upgrade() else {
                return;
            };
            match me.forward(m, p, caller.as_ref()).await {
                Ok(_) if m == "pty.kill" => me.on_removed(&id),
                Ok(r) if learn => me.learn(&r),
                Ok(_) => {}
                Err(e) => {
                    let msg = e.message;
                    me.log.debug(&format!("pty {id}: {m} failed: {msg}"));
                }
            }
        });
        if m == "pty.kill" {
            self.spawn(fut);
            return;
        }
        let mut cx = Context::from_waker(Waker::noop());
        if fut.as_mut().poll(&mut cx).is_pending() {
            self.spawn(fut);
        }
    }

    /// `mirror.input`: `pty.input` as the window.
    pub(crate) fn input(&self, id: &str, d: Option<&Value>) -> Result<(), DoorError> {
        let Some(d) = d.and_then(Value::as_str) else {
            return Err(plain("d must be a string"));
        };
        if !self.connected() {
            return Err(self.unavailable());
        }
        self.forward_later("pty.input", json!({"id": id, "d": d}), id, false);
        Ok(())
    }

    /// `mirror.resize`: a size claim by the window (`pty.resize` on a basic terminal host).
    pub(crate) fn resize(
        &self,
        id: &str,
        cols: Option<&Value>,
        rows: Option<&Value>,
    ) -> Result<(), DoorError> {
        if !self.connected() {
            return Err(self.unavailable());
        }
        let m = if self.has_pty2() {
            "pty.claimSize"
        } else {
            "pty.resize"
        };
        let p = json!({"id": id, "cols": cols, "rows": rows});
        self.forward_later(m, p, id, true);
        Ok(())
    }

    /// `mirror.closed` (after [`Self::clear_mirror`]): the terminal ends.
    pub(crate) fn kill(&self, id: &str) -> Result<(), DoorError> {
        if !self.connected() {
            return Err(self.unavailable());
        }
        self.forward_later("pty.kill", json!({ "id": id }), id, false);
        Ok(())
    }

    /// Stops mirroring one session (no `mirror.exit` follows).
    pub(crate) fn clear_mirror(&self, id: &str) {
        {
            let mut st = lock(&self.st);
            let Some((seq, window)) = st.mirrors.get(id).map(|m| (m.seq, m.window.clone())) else {
                return;
            };
            st.drop_mirror(id, seq);
            st.forget_shown(id, &window);
        }
        self.send_mirror(id, None);
    }

    /// A VS Code window went away: its mirrors keep running unmirrored (it may re-bind them).
    pub(crate) fn clear_mirrors_for_window(&self, window: &str) {
        if let Some(bus) = &self.bus {
            bus.client_closed(&format!("{PSEUDO_PREFIX}{window}"));
        }
        let ids: Vec<String> = {
            let mut st = lock(&self.st);
            let ids: Vec<String> = st
                .mirrors
                .iter()
                .filter(|(_, m)| m.window == window)
                .map(|(id, _)| id.clone())
                .collect();
            for id in &ids {
                st.mirrors.remove(id);
                st.cancel_removal(id);
            }
            let all: Vec<String> = st
                .cache
                .iter()
                .filter_map(|s| s["id"].as_str().map(String::from))
                .collect();
            for id in all {
                st.forget_shown(&id, window);
            }
            ids
        };
        for id in ids {
            self.send_mirror(&id, None);
        }
    }

    fn attach(&self, id: &str, client: &str) {
        let mut st = lock(&self.st);
        let set = st.attachments.entry(id.to_string()).or_default();
        if !set.iter().any(|c| c == client) {
            set.push(client.to_string());
        }
    }

    fn detach(&self, id: &str, client: &str) {
        let mut st = lock(&self.st);
        let Some(set) = st.attachments.get_mut(id) else {
            return;
        };
        set.retain(|c| c != client);
        if set.is_empty() {
            st.attachments.remove(id);
        }
    }

    /// A `/ws` client closed.
    pub(crate) fn on_client_close(&self, client: &str) {
        let mut st = lock(&self.st);
        st.attachments.retain(|_, set| {
            set.retain(|c| c != client);
            !set.is_empty()
        });
    }

    /// `/status.phones[].attached`.
    pub(crate) fn describe_client(&self, client: &str) -> Vec<String> {
        let st = lock(&self.st);
        st.attachments
            .iter()
            .filter(|(_, set)| set.iter().any(|c| c == client))
            .map(|(id, _)| id.clone())
            .collect()
    }

    // ---- /ws methods ---------------------------------------------------------------------

    /// [`METHODS`] for a `/ws` caller; `None` for other methods.
    pub(crate) async fn call(&self, m: &str, p: Value, c: &Caller) -> Option<Reply> {
        let client = (!c.client.is_empty()).then_some(c);
        let reply = match m {
            "pty.list" => {
                self.when_listed(LIST_LOAD_WAIT, false).await;
                let all = self.list();
                let ws = p
                    .get("ws")
                    .and_then(Value::as_str)
                    .filter(|w| !w.is_empty());
                match ws {
                    Some(ws) => Ok(all.into_iter().filter(|s| s["ws"] == ws).collect()),
                    None => Ok(Value::Array(all)),
                }
            }
            "pty.create" => self.create_for(p, client).await,
            "pty.kill" => {
                let id = p.get("id").and_then(Value::as_str).map(String::from);
                let r = self.forward(m, p, client).await;
                if let (Ok(_), Some(id)) = (&r, id) {
                    self.on_removed(&id);
                }
                r
            }
            "pty.setDefaultShell" => self.set_default_shell(&p),
            _ => return None,
        };
        Some(reply)
    }

    /// The continuation of a `pty.*` call the front door forwarded for `client` (run in the bus
    /// reader step that queued its successful reply `r`): the cache learns the session; `/status`
    /// learns who is attached.
    pub(crate) fn on_forwarded(&self, m: &str, p: &Value, client: &str, r: &Value) {
        if !m.starts_with("pty.") {
            return;
        }
        self.learn(r);
        if client.is_empty() {
            return;
        }
        match m {
            "pty.attach" | "pty.setVisible" => {
                let sid = r.pointer("/session/id").and_then(Value::as_str);
                if let Some(sid) = sid.filter(|s| !s.is_empty()) {
                    self.attach(sid, client);
                }
            }
            "pty.detach" => {
                if let Some(id) = p.get("id").and_then(Value::as_str) {
                    self.detach(id, client);
                }
            }
            _ => {}
        }
    }

    async fn create_for(&self, p: Value, client: Option<&Caller>) -> Reply {
        let s = self.create(p, client).await?;
        let id = s["id"].as_str().unwrap_or_default().to_string();
        let mirrored = lock(&self.st).mirrors.contains_key(&id);
        if mirrored {
            self.open_mirror(&id, None);
        }
        Ok(self.get(&id).unwrap_or(s))
    }

    /// `pty.setDefaultShell {shell}` → `{defaultShell}` (`null` → the factory default).
    fn set_default_shell(&self, p: &Value) -> Reply {
        let Some(shell) = config::clean_shell(p.get("shell")) else {
            return Err(coded("E_BADPARAM", "missing or invalid parameter: shell"));
        };
        let Some(file) = &self.config_path else {
            return Err(coded(
                "E_UNSUPPORTED",
                "this engine has no config file to write",
            ));
        };
        config::write_default_shell(file, &shell).map_err(|e| coded("E_IO", e))?;
        self.log
            .info(&format!("default shell for new terminals: {shell}"));
        Ok(json!({ "defaultShell": shell }))
    }

    // ---- monitor -------------------------------------------------------------------------

    /// `/status.ptyHost`.
    pub(crate) fn host_status(&self) -> Value {
        let connected = self.connected();
        let info = if connected {
            self.bus.as_ref().and_then(|b| b.pty_info())
        } else {
            None
        };
        let reachable = lock(&self.st).host_reachable;
        let mut mode = "none";
        if connected {
            let given = info
                .as_ref()
                .and_then(|i| i.get("mode"))
                .and_then(Value::as_str);
            mode = match given {
                Some(m @ ("ptyd" | "node" | "none")) => m,
                _ if self.has_pty2() => "ptyd",
                _ if reachable => "node",
                _ => "none",
            };
        }
        let get = |k: &str| info.as_ref().and_then(|i| i.get(k));
        let pid = get("pid").and_then(Value::as_i64).filter(|p| *p > 0);
        let started = get("startedAt").filter(|v| v.as_f64().is_some_and(f64::is_finite));
        let version = get("version")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty());
        let (sessions, live, dormant) = {
            let st = lock(&self.st);
            let live = st
                .cache
                .iter()
                .filter(|s| s["exited"] != Value::Bool(true))
                .count();
            let dormant = st.cache.iter().filter(|s| truthy(&s["dormant"])).count();
            (st.cache.len(), live, dormant)
        };
        let last_error = if !self.managed() {
            Value::from(PTY_NEEDS_APP)
        } else if connected {
            Value::Null
        } else {
            Value::from("the app services are not connected")
        };
        json!({
            "mode": mode, "running": mode != "none", "pid": pid, "sessions": sessions,
            "live": live, "dormant": dormant, "startedAt": started.cloned(), "version": version,
            "lastError": last_error,
        })
    }

    /// `/status.terminals`.
    pub(crate) fn terminals(&self) -> Value {
        let st = lock(&self.st);
        let list: Vec<Value> = st
            .cache
            .iter()
            .map(|s| {
                let id = s["id"].as_str().unwrap_or_default();
                let mirror = st.mirrors.contains_key(id) || s["mirror"].is_object();
                let attached = st.attachments.get(id).map_or(0, Vec::len);
                json!({
                    "id": id, "title": s.get("title"),
                    "pid": s.get("pid").filter(|p| p.is_i64() || p.is_u64()),
                    "exited": s["exited"] == Value::Bool(true), "dormant": truthy(&s["dormant"]),
                    "mirror": mirror, "attachedClients": attached,
                })
            })
            .collect();
        Value::Array(list)
    }

    /// Door stop: the terminals keep running in their host; only local state goes.
    pub(crate) fn dispose(&self) {
        {
            let mut st = lock(&self.st);
            st.disposed = true;
            let removal = std::mem::take(&mut st.removal);
            for task in removal.into_values() {
                task.abort();
            }
            st.mirrors.clear();
            st.hints.clear();
            st.attachments.clear();
            st.cache.clear();
        }
        self.listed.notify_waiters();
    }
}

/// `mirror.rebind` of a terminal that no longer exists.
fn gone(id: &str) -> Value {
    json!({"ptyId": id, "ok": false, "gone": true, "e": "no such session"})
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    type Calls = Arc<Mutex<Vec<(String, Value, String)>>>;
    type Sent = Arc<Mutex<Vec<Value>>>;

    /// A scripted tp-services: `pty.create` makes `t1`, `pty.attach` answers a buffer.
    struct FakeBus {
        up: AtomicBool,
        calls: Calls,
        sent: Sent,
    }

    impl PtyBus for FakeBus {
        fn call(&self, m: &str, p: Value, client: Option<&Caller>) -> BoxReply {
            let who = client.map(|c| c.client.clone()).unwrap_or_default();
            self.calls
                .lock()
                .unwrap()
                .push((m.to_string(), p.clone(), who));
            let r = match m {
                "pty.list" => Ok(json!([{"id": "t0", "title": "old", "pid": 7}])),
                "pty.create" => Ok(json!({"id": "t1", "title": "x", "pid": 9, "createdAt": 1})),
                "pty.attach" => Ok(json!({"session": {"id": p["id"], "pid": 9}, "buffer": "BUF"})),
                "pty.kill" => Ok(json!({})),
                _ => Err(coded("E_NOSVC", "down")),
            };
            Box::pin(async move { r })
        }
        fn send(&self, op: Value) -> bool {
            self.sent.lock().unwrap().push(op);
            true
        }
        fn connected(&self) -> bool {
            self.up.load(Ordering::SeqCst)
        }
        fn features(&self) -> Vec<String> {
            vec!["pty2".to_string()]
        }
        fn pty_info(&self) -> Option<Value> {
            Some(json!({"mode": "ptyd", "pid": 77, "version": "1.0.0"}))
        }
        fn client_closed(&self, _client: &str) {}
    }

    type Opened = Arc<Mutex<Vec<String>>>;

    /// A window that records what it gets, in order.
    struct FakeSink {
        events: Opened,
    }

    impl MirrorSink for FakeSink {
        fn has_window(&self, window: &str) -> bool {
            window == "w1"
        }
        fn open(&self, window: &str, session: Value, buffer: String) -> Result<OpenFuture, String> {
            let id = session["id"].as_str().unwrap_or_default().to_string();
            self.events
                .lock()
                .unwrap()
                .push(format!("open {window} {id} {buffer}"));
            Ok(Box::pin(async { Ok(json!({"tid": 3})) }))
        }
        fn data(&self, window: &str, id: &str, d: &str) {
            self.events
                .lock()
                .unwrap()
                .push(format!("data {window} {id} {d}"));
        }
        fn exit(&self, window: &str, id: &str, exit_code: Option<i64>) {
            self.events
                .lock()
                .unwrap()
                .push(format!("exit {window} {id} {exit_code:?}"));
        }
    }

    fn quiet() -> Log {
        Log::with_debug(Arc::new(|_l: &str| {}), false)
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    fn phone() -> Caller {
        Caller {
            client: "c1".to_string(),
            ..Caller::default()
        }
    }

    #[test]
    fn without_tp_services() {
        rt().block_on(async {
            let f = PtyFacade::new(None, quiet(), None);
            let r = f.call("pty.list", json!({}), &phone()).await.unwrap();
            assert_eq!(r.unwrap(), json!([]));
            let r = f.call("pty.create", json!({}), &phone()).await.unwrap();
            let e = r.unwrap_err();
            assert_eq!(
                (e.code, e.message.as_str()),
                (Some("E_NOSVC"), PTY_NEEDS_APP)
            );
            assert!(f.call("sys.info", json!({}), &phone()).await.is_none());
            assert_eq!(f.host_status()["lastError"], PTY_NEEDS_APP);
            let e = f
                .call("pty.setDefaultShell", json!({"shell": 1}), &phone())
                .await;
            assert_eq!(e.unwrap().unwrap_err().code, Some("E_BADPARAM"));
        });
    }

    #[test]
    fn list_cache_mirrors_and_held_output() {
        rt().block_on(async {
            let calls: Calls = Arc::new(Mutex::new(Vec::new()));
            let sent: Sent = Arc::new(Mutex::new(Vec::new()));
            let bus = Arc::new(FakeBus {
                up: AtomicBool::new(true),
                calls: Arc::clone(&calls),
                sent: Arc::clone(&sent),
            });
            let f = PtyFacade::new(Some(bus.clone()), quiet(), None);
            let events: Opened = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::new(FakeSink {
                events: Arc::clone(&events),
            });
            f.set_mirror_sink(Some(sink));
            f.on_svc_connected();
            let r = f
                .call("pty.list", json!({}), &phone())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(r[0]["id"], "t0");
            assert_eq!(r[0]["mirror"], Value::Null);
            // A mirrored create from the phone: the window must exist.
            let bad = json!({"vscodeWindowId": "w9"});
            let e = f
                .call("pty.create", bad, &phone())
                .await
                .unwrap()
                .unwrap_err();
            assert_eq!(e.message, "vscode window not connected");
            let p = json!({"vscodeWindowId": "w1"});
            let s = f.call("pty.create", p, &phone()).await.unwrap().unwrap();
            assert_eq!(s["mirror"], json!({"windowId": "w1"}));
            // Output while the attach is in flight is held, then follows mirror.open.
            f.on_pseudo("vs:w1", "pty.data", &json!({"id": "t1", "d": "early"}));
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
            f.on_pseudo("vs:w1", "pty.data", &json!({"id": "t1", "d": "late"}));
            f.on_pseudo(
                "vs:w2",
                "pty.data",
                &json!({"id": "t1", "d": "other window"}),
            );
            let got = events.lock().unwrap().clone();
            assert_eq!(
                got,
                ["open w1 t1 BUF", "data w1 t1 early", "data w1 t1 late"]
            );
            let ops = sent.lock().unwrap().clone();
            assert_eq!(
                ops,
                [json!({"op": "pty.mirror", "id": "t1", "windowId": "w1"})]
            );
            let attach = calls
                .lock()
                .unwrap()
                .iter()
                .find(|c| c.0 == "pty.attach")
                .cloned();
            assert_eq!(attach.unwrap().2, "vs:w1");
            // The terminal leaves the list: mirror.exit after pty.exit, once.
            f.on_svc_event("pty.exit", &json!({"id": "t1", "exitCode": 0}));
            f.on_svc_event("pty.exit", &json!({"id": "t1", "exitCode": 0}));
            let got = events.lock().unwrap().clone();
            assert_eq!(got.last().unwrap(), "exit w1 t1 Some(0)");
            assert_eq!(got.len(), 4);
            f.on_svc_event("pty.changed", &json!({"sessions": []}));
            assert!(f.list().is_empty());
            let status = f.host_status();
            assert_eq!(
                (status["mode"].as_str(), status["pid"].as_i64()),
                (Some("ptyd"), Some(77))
            );
            // A forwarded attach and detach (the front door's ordered forward).
            let r = json!({"session": {"id": "t5", "pid": 3}, "buffer": ""});
            f.on_forwarded("pty.attach", &json!({"id": "t5"}), "c1", &r);
            assert_eq!(f.describe_client("c1"), ["t5"]);
            assert_eq!(f.terminals()[0]["attachedClients"], 1);
            f.on_forwarded("pty.detach", &json!({"id": "t5"}), "c1", &json!({}));
            assert!(f.describe_client("c1").is_empty());
            // Rebind: only the owner window, and only known terminals.
            let r = f.rebind_mirror("w1", "nope").await.unwrap();
            assert_eq!(r["gone"], true);
            let t2 = json!({"id": "t2", "mirror": {"windowId": "w2"}});
            f.on_svc_event("pty.changed", &json!({ "sessions": [t2] }));
            let r = f.rebind_mirror("w1", "t2").await.unwrap();
            assert_eq!(r["e"], "shown in another VS Code window");
            let r = f.rebind_mirror("w2", "t2").await.unwrap();
            assert_eq!(
                (r["ok"].as_bool(), r["buffer"].as_str()),
                (Some(true), Some("BUF"))
            );
        });
    }

    #[test]
    fn the_default_shell_is_written() {
        rt().block_on(async {
            let pid = std::process::id();
            let dir = std::env::temp_dir().join(format!("tp-door-shell-{pid}"));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join("config.json");
            std::fs::write(&file, "{\"port\":1}").unwrap();
            let f = PtyFacade::new(None, quiet(), Some(file.clone()));
            let p = json!({"shell": "\"C:\\x\\pwsh.exe\""});
            let r = f
                .call("pty.setDefaultShell", p, &phone())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(r, json!({"defaultShell": "C:\\x\\pwsh.exe"}));
            let text = std::fs::read_to_string(&file).unwrap();
            assert!(
                text.contains("\"defaultShell\": \"C:\\\\x\\\\pwsh.exe\""),
                "{text}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// A window's keystrokes (mirror.input) reach tp-services in the order it typed them: each used
    /// to be spawned on its own task first, so a multi-thread runtime could reorder them.
    #[test]
    fn window_input_keeps_its_order() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let calls: Calls = Arc::new(Mutex::new(Vec::new()));
            let bus = Arc::new(FakeBus {
                up: AtomicBool::new(true),
                calls: Arc::clone(&calls),
                sent: Arc::new(Mutex::new(Vec::new())),
            });
            let f = PtyFacade::new(Some(bus), quiet(), None);
            f.on_svc_connected();
            let typed: Vec<String> = (0..300).map(|i| format!("k{i}")).collect();
            for d in &typed {
                assert!(f.input("t0", Some(&json!(d))).is_ok());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            let got: Vec<String> = calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(m, _, _)| m == "pty.input")
                .map(|(_, p, _)| p["d"].as_str().unwrap_or_default().to_string())
                .collect();
            assert_eq!(got, typed);
        });
    }
}
