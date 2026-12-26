//! The bus to tp-services (m67 §6.12; svcClient.js): one in-process link (`serves_net: false`;
//! the door link keeps the `net` requests) used as the Node engine's svcClient used its pipe.
//! Calls carry the caller (`client`), have per-client caps (16, plus 256 for the terminal input
//! methods) and `timeoutFor` deadlines; events go to the listed clients or to everyone (the pty
//! facade's tap first); `features` lines become `features.changed`.
//!
//! Ordering (m5 D21): the reader task handles the link's lines strictly in order and a call's
//! completion (the `/ws` reply frame of a forwarded call) runs inside the step that handles its
//! `res`, so no later `evt` can overtake it.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use bytes::Bytes;
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tokio::time::Instant;

use crate::clients::Clients;
use crate::conn::{res_text, ConnOut};
use crate::door::{Caller, DoorError, Reply};
use crate::lines::code_ok;
use crate::log::Log;
use crate::ptyfacade::{BoxReply, PtyBus, PtyFacade};
use crate::util::lock;

/// The namespaces forwarded to tp-services (svcClient `SVC_NS`).
const SVC_NS: [&str; 7] = ["workspace", "fs", "git", "state", "buffer", "sync", "pty"];
/// Answered by the door itself even though their namespace is forwarded (`SVC_LOCAL`).
const SVC_LOCAL: [&str; 1] = ["pty.list"];
/// The features of a connected tp-services.
const SVC_FEATURES: [&str; 5] = ["fs", "git", "workspace", "state", "buffer"];
/// The features passed on when tp-services advertises them (`wsFocus`: the machine's focus,
/// `workspace.focus` / `workspace.focused`, PROTOCOL.md §10.7).
const SVC_DYNAMIC: [&str; 10] = [
    "sync",
    "syncAuto",
    "gitClone",
    "pty2",
    "ptyTitle",
    "wsFocus",
    "syncMirror",
    "syncShelf",
    "syncWeb",
    "handoff",
];
/// Forwarded methods only the door itself may call, never a `/ws` socket: the browser proof is
/// checked by `syncnet.enrollWeb` (PROTOCOL.md §10.15.2).
const DOOR_ONLY: [&str; 1] = ["sync.web.proof"];
/// Terminal input methods with their own, larger cap.
const SVC_EXEMPT: [&str; 5] = [
    "pty.input",
    "pty.resize",
    "pty.claimSize",
    "pty.setVisible",
    "pty.detach",
];
const MAX_INFLIGHT: usize = 16;
const MAX_EXEMPT_INFLIGHT: usize = 256;
/// The `sync.*` calls with 150 s instead of 30 s. 2.4 handoff: Continue and Take back wait for the
/// catch-up and the conversation download; the services answer them within 140 s (the catch-up
/// gets what the rest leaves, the download the user waits for is not limited, and a retry waits
/// for the call still running and gets its terminal); a flush may take 15 s.
const SYNC_LONG: [&str; 9] = [
    "sync.upload",
    "sync.apply",
    "sync.undo",
    "sync.export",
    "sync.import",
    "sync.auto",
    "sync.handoff.continue",
    "sync.handoff.takeBack",
    "sync.handoff.flush",
];
/// The services' events (without `to`) that only this computer's own clients get, never a
/// paired device: the handoff setup's prompt opens the setup in a local window (2.4, C2).
const LOCAL_EVENTS: [&str; 1] = ["sync.handoff.prompt"];
/// The ids of a VS Code window's pseudo client (`vs:<windowId>`).
const PSEUDO_PREFIX: &str = "vs:";
/// How often expired calls are failed.
const SWEEP_EVERY: Duration = Duration::from_millis(200);
/// Distinct error codes kept as `&'static str`.
const MAX_CODES: usize = 256;

/// A method whose namespace goes to tp-services (svcClient `forward(m)`).
pub(crate) fn forwards(m: &str) -> bool {
    if SVC_LOCAL.contains(&m) {
        return false;
    }
    match m.split_once('.') {
        Some((ns, rest)) => !ns.is_empty() && !rest.is_empty() && SVC_NS.contains(&ns),
        None => false,
    }
}

/// svcClient `timeoutFor`.
pub(crate) fn timeout_for(m: &str) -> Duration {
    let ms = if m == "git.clone" {
        31 * 60_000
    } else if m.starts_with("git.") {
        70_000
    } else if m == "pty.create" || m == "pty.restore" {
        25_000
    } else if SYNC_LONG.contains(&m) {
        150_000
    } else if m == "sync.status" || m == "sync.preview" {
        60_000
    } else {
        30_000
    };
    Duration::from_millis(ms)
}

fn coded(message: &str, code: &'static str) -> DoorError {
    DoorError {
        code: Some(code),
        message: message.to_string(),
        data: None,
    }
}

fn no_svc() -> DoorError {
    let message = "file services are starting; try again in a moment";
    coded(message, "E_NOSVC")
}

/// A wire error code as `&'static str` (the set of codes tp-services uses is small).
fn intern(code: &str) -> Option<&'static str> {
    static CODES: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    if !code_ok(code) {
        return None;
    }
    let mut set = lock(CODES.get_or_init(Mutex::default));
    if let Some(c) = set.get(code) {
        return Some(*c);
    }
    if set.len() >= MAX_CODES {
        return None;
    }
    let leaked: &'static str = Box::leak(code.to_string().into_boxed_str());
    set.insert(leaked);
    Some(leaked)
}

/// svcClient `clientInfo`.
fn client_info(c: Option<&Caller>) -> Value {
    let Some(c) = c else {
        return json!({"id": "", "via": "direct", "name": "", "device": "", "local": false,
            "deviceId": "", "kind": ""});
    };
    let via = if c.via == "relay" || c.via == "tailscale" {
        c.via.as_str()
    } else {
        "direct"
    };
    let kind = if matches!(c.kind.as_str(), "computer" | "phone" | "browser") {
        c.kind.as_str()
    } else {
        ""
    };
    json!({"id": c.client, "via": via, "name": c.name, "device": c.device, "local": c.local,
        "deviceId": c.device_id, "kind": kind})
}

/// svcClient `ptyInfoOf`.
fn pty_info_of(x: Option<&Value>) -> Option<Value> {
    fn text<'a>(x: &'a Value, k: &str) -> Option<&'a str> {
        x.get(k).and_then(Value::as_str)
    }
    let x = x.filter(|x| x.is_object())?;
    let mode = text(x, "mode").filter(|m| matches!(*m, "ptyd" | "node" | "none"));
    let pid = x.get("pid").and_then(Value::as_u64).filter(|p| *p > 0);
    let version = text(x, "version").filter(|v| !v.is_empty());
    let version = version.map(|v| crate::util::js_slice(v, 64).to_string());
    let started = x.get("startedAt").filter(|v| v.is_number()).cloned();
    Some(json!({"mode": mode, "pid": pid, "version": version, "startedAt": started}))
}

/// svcClient `dynamicFeatures`, in `SVC_DYNAMIC` order.
fn dynamic_features(list: Option<&Value>) -> Vec<String> {
    let given: Vec<&str> = list
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let known = SVC_DYNAMIC.iter().filter(|f| given.contains(f));
    known.map(|f| f.to_string()).collect()
}

/// What the pty facade hears from the bus (svcClient `setPtyTap`).
pub(crate) trait BusTap: Send + Sync {
    /// Every broadcast event, before the phones get it.
    fn event(&self, ev: &str, p: &Value);
    /// An event addressed to a `vs:<windowId>` pseudo client.
    fn pseudo(&self, client: &str, ev: &str, p: &Value);
    fn svc_connected(&self);
    fn svc_disconnected(&self);
    /// A forwarded `pty.*` call of `client` succeeded with `r` (run in the reader step that
    /// queues its reply, ptyFacade.js `learn` / `attach` / `detach`).
    fn forwarded(&self, m: &str, p: &Value, client: &str, r: &Value);
}

impl BusTap for PtyFacade {
    fn forwarded(&self, m: &str, p: &Value, client: &str, r: &Value) {
        self.on_forwarded(m, p, client, r);
    }

    fn event(&self, ev: &str, p: &Value) {
        self.on_svc_event(ev, p);
    }

    fn pseudo(&self, client: &str, ev: &str, p: &Value) {
        self.on_pseudo(client, ev, p);
    }

    fn svc_connected(&self) {
        self.on_svc_connected();
    }

    fn svc_disconnected(&self) {
        self.on_svc_disconnected();
    }
}

/// A call's completion (run in the reader step of its `res`, or by the timeout sweeper).
pub(crate) type Done = Box<dyn FnOnce(Reply) + Send>;
/// One line to tp-services.
type SendFn = Arc<dyn Fn(&str) + Send + Sync>;
/// Runs after every connect, disconnect and features change.
pub(crate) type ChangeFn = Arc<dyn Fn() + Send + Sync>;

struct Entry {
    m: String,
    deadline: Instant,
    owner: String,
    exempt: bool,
    done: Done,
}

#[derive(Default)]
struct St {
    connected: bool,
    next_id: u64,
    pending: HashMap<u64, Entry>,
    /// Per owner (client id; "" for the door itself): (calls, exempt calls) in flight.
    inflight: HashMap<String, (usize, usize)>,
    host_features: Vec<String>,
    pty: Option<Value>,
}

impl St {
    fn release(&mut self, owner: &str, exempt: bool) {
        if let Some(n) = self.inflight.get_mut(owner) {
            let slot = if exempt { &mut n.1 } else { &mut n.0 };
            *slot = slot.saturating_sub(1);
            if *n == (0, 0) {
                self.inflight.remove(owner);
            }
        }
    }
}

/// `FrontDoorDeps.bus`.
pub(crate) struct Bus {
    log: Log,
    st: Mutex<St>,
    sender: Mutex<Option<SendFn>>,
    clients: Mutex<Option<Arc<Clients>>>,
    tap: Mutex<Option<Arc<dyn BusTap>>>,
    on_change: Mutex<Option<ChangeFn>>,
}

impl Bus {
    pub(crate) fn new(log: Log) -> Arc<Bus> {
        Arc::new(Bus {
            log,
            st: Mutex::new(St {
                next_id: 1,
                ..St::default()
            }),
            sender: Mutex::new(None),
            clients: Mutex::new(None),
            tap: Mutex::new(None),
            on_change: Mutex::new(None),
        })
    }

    /// Attaches the link to tp-services and starts its reader (inside the door's runtime).
    pub(crate) fn start(self: &Arc<Self>, services: &tp_services::Services) -> Result<(), String> {
        let opts = tp_services::LinkOptions { serves_net: false };
        let (link, ready) = services.attach_local(opts)?;
        let sender = link.sender();
        let send: SendFn = Arc::new(move |line: &str| sender.send(line));
        self.connect(send, &ready);
        let link = Arc::new(tokio::sync::Mutex::new(link));
        let weak = Arc::downgrade(self);
        crate::door::supervise("bus", &self.log, move || {
            let link = Arc::clone(&link);
            let weak = weak.clone();
            async move {
                let mut link = link.lock().await;
                while let Some(line) = link.recv().await {
                    let Some(bus) = weak.upgrade() else {
                        return;
                    };
                    bus.handle_line(&line);
                }
                if let Some(bus) = weak.upgrade() {
                    bus.disconnect();
                }
            }
        });
        Ok(())
    }

    /// Connected with `send` and the `ready` frame: features, the sweeper, the tap.
    fn connect(self: &Arc<Self>, send: SendFn, ready: &Value) {
        *lock(&self.sender) = Some(send);
        {
            let mut st = lock(&self.st);
            st.connected = true;
            st.host_features = dynamic_features(ready.get("features"));
            st.pty = pty_info_of(ready.get("pty"));
        }
        let weak = Arc::downgrade(self);
        tokio::spawn(sweep_loop(weak));
        if let Some(tap) = lock(&self.tap).clone() {
            tap.svc_connected();
        }
        self.changed();
    }

    fn disconnect(&self) {
        let failed: Vec<Entry> = {
            let mut st = lock(&self.st);
            st.connected = false;
            st.inflight.clear();
            st.pending.drain().map(|(_, e)| e).collect()
        };
        *lock(&self.sender) = None;
        for e in failed {
            (e.done)(Err(no_svc()));
        }
        let line = "services: the link to the file services closed";
        self.log.warn(line);
        if let Some(tap) = lock(&self.tap).clone() {
            tap.svc_disconnected();
        }
        self.changed();
    }

    fn changed(&self) {
        let f = lock(&self.on_change).clone();
        if let Some(f) = f {
            f();
        }
    }

    /// Where events go (set by the front door once it exists) and what runs on a change.
    pub(crate) fn attach(&self, clients: Arc<Clients>, on_change: ChangeFn) {
        *lock(&self.clients) = Some(clients);
        *lock(&self.on_change) = Some(on_change);
    }

    /// The pty facade's tap (svcClient `setPtyTap`); told `connected` at once when it is.
    pub(crate) fn set_tap(&self, tap: Option<Arc<dyn BusTap>>) {
        *lock(&self.tap) = tap.clone();
        if let Some(t) = tap.filter(|_| self.connected()) {
            t.svc_connected();
        }
    }

    pub(crate) fn connected(&self) -> bool {
        lock(&self.st).connected
    }

    /// The tp-services features while connected (svcClient `features()`).
    pub(crate) fn features(&self) -> Vec<String> {
        let st = lock(&self.st);
        if !st.connected {
            return Vec::new();
        }
        let mut all: Vec<String> = SVC_FEATURES.iter().map(|f| f.to_string()).collect();
        all.extend(st.host_features.iter().cloned());
        all
    }

    /// `{mode, pid, version, startedAt}` of the terminal host while connected.
    pub(crate) fn pty_info(&self) -> Option<Value> {
        let st = lock(&self.st);
        st.pty.clone().filter(|_| st.connected)
    }

    /// One notification line (`{op:…}`, never `call`); false while disconnected.
    pub(crate) fn send_op(&self, op: &Value) -> bool {
        let kind = op.get("op").and_then(Value::as_str);
        let ok = kind.is_some_and(|o| o != "call");
        if !ok || !self.connected() {
            return false;
        }
        let send = lock(&self.sender).clone();
        match send {
            Some(s) => {
                s(&op.to_string());
                true
            }
            None => false,
        }
    }

    /// A `/ws` socket (or a pseudo client) went away (`client.closed`).
    pub(crate) fn client_closed(&self, client: &str) {
        if !client.is_empty() {
            self.send_op(&json!({"op": "client.closed", "client": {"id": client}}));
        }
    }

    /// Calls `m` for `client` (None: the door itself); `done` runs exactly once.
    pub(crate) fn call_with(&self, m: &str, p: Value, client: Option<&Caller>, done: Done) {
        let exempt = SVC_EXEMPT.contains(&m);
        let owner = client.map(|c| c.client.clone()).unwrap_or_default();
        let (id, send) = {
            let mut st = lock(&self.st);
            let send = lock(&self.sender).clone();
            let Some(send) = send.filter(|_| st.connected) else {
                drop(st);
                done(Err(no_svc()));
                return;
            };
            let n = st.inflight.entry(owner.clone()).or_default();
            let (count, cap) = if exempt {
                (&mut n.1, MAX_EXEMPT_INFLIGHT)
            } else {
                (&mut n.0, MAX_INFLIGHT)
            };
            if *count >= cap {
                drop(st);
                done(Err(coded("too many requests", "E_BUSY")));
                return;
            }
            *count += 1;
            let id = st.next_id;
            st.next_id += 1;
            let entry = Entry {
                m: m.to_string(),
                deadline: Instant::now() + timeout_for(m),
                owner,
                exempt,
                done,
            };
            st.pending.insert(id, entry);
            (id, send)
        };
        let params = if p.is_object() { p } else { json!({}) };
        let info = client_info(client);
        let line = json!({"id": id, "op": "call", "m": m, "p": params, "client": info});
        send(&line.to_string());
    }

    /// A forwarded `/ws` request: its reply frame goes onto `out` (inside the reader step).
    pub(crate) fn call_forward(&self, m: &str, p: Value, c: &Caller, id: Value, out: ConnOut) {
        if DOOR_ONLY.contains(&m) {
            let refused = coded("only TermPocket on this PC can do that", "E_FORBIDDEN");
            out.text(Bytes::from(res_text(&id, &Err(refused))));
            return;
        }
        // The pty facade learns from a `pty.*` reply in the same step (ptyFacade.js).
        let tap = lock(&self.tap).clone().filter(|_| m.starts_with("pty."));
        let seen = tap.map(|t| (t, m.to_string(), p.clone(), c.client.clone()));
        let done: Done = Box::new(move |reply: Reply| {
            if let (Some((tap, m, p, client)), Ok(r)) = (&seen, &reply) {
                tap.forwarded(m, p, client, r);
            }
            out.text(Bytes::from(res_text(&id, &reply)));
        });
        self.call_with(m, p, Some(c), done);
    }

    /// A call as `c`, awaited (m67 §13.0; the sync transport's `sync.web.*` calls).
    pub(crate) async fn call(&self, m: &str, p: Value, c: &Caller) -> Reply {
        let rx = self.call_rx(m, p, Some(c));
        rx.await.unwrap_or_else(|_| Err(no_svc()))
    }

    fn call_rx(&self, m: &str, p: Value, c: Option<&Caller>) -> oneshot::Receiver<Reply> {
        let (tx, rx) = oneshot::channel();
        let done: Done = Box::new(move |reply: Reply| {
            let _ = tx.send(reply);
        });
        self.call_with(m, p, c, done);
        rx
    }

    /// One line from tp-services (svcClient `onMessage`).
    pub(crate) fn handle_line(&self, line: &str) {
        let text = tp_ipc::frame::scrub_lone_surrogates(line.trim());
        let Ok(msg) = serde_json::from_str::<Value>(&text) else {
            self.log.warn("services: ignored a line that is not JSON");
            return;
        };
        match msg.get("t").and_then(Value::as_str) {
            Some("res") => self.on_res(&msg),
            Some("features") => self.on_features(&msg),
            Some("evt") => self.on_evt(&msg),
            _ => {}
        }
    }

    fn on_res(&self, msg: &Value) {
        let Some(id) = msg.get("id").and_then(Value::as_u64) else {
            return;
        };
        let entry = {
            let mut st = lock(&self.st);
            let Some(e) = st.pending.remove(&id) else {
                return;
            };
            st.release(&e.owner, e.exempt);
            e
        };
        let reply = if msg.get("ok") == Some(&Value::Bool(true)) {
            Ok(msg.get("r").cloned().unwrap_or(Value::Null))
        } else {
            let e = msg.get("e").and_then(Value::as_str);
            let e = e.filter(|e| !e.is_empty());
            let code = msg.get("code").and_then(Value::as_str).and_then(intern);
            Err(DoorError {
                code,
                message: e.unwrap_or("services request failed").to_string(),
                data: msg.get("data").cloned().filter(|_| code.is_some()),
            })
        };
        (entry.done)(reply);
    }

    fn on_features(&self, msg: &Value) {
        let next = dynamic_features(msg.get("features"));
        let same = {
            let mut st = lock(&self.st);
            if msg.get("pty").is_some() {
                st.pty = pty_info_of(msg.get("pty"));
            }
            let same = st.host_features == next;
            st.host_features = next.clone();
            same
        };
        if same {
            return;
        }
        let base = SVC_FEATURES.iter().map(|f| f.to_string());
        let all: Vec<String> = base.chain(next).collect();
        let line = format!("services: features now {}", all.join(", "));
        self.log.info(&line);
        self.changed();
    }

    fn on_evt(&self, msg: &Value) {
        let ev = msg.get("ev").and_then(Value::as_str);
        let Some(ev) = ev.filter(|e| !e.is_empty()) else {
            return;
        };
        let p = msg.get("p").cloned().unwrap_or_else(|| json!({}));
        let clients = lock(&self.clients).clone();
        let tap = lock(&self.tap).clone();
        if let Some(to) = msg.get("to").and_then(Value::as_array) {
            let to: Vec<&str> = to.iter().filter_map(Value::as_str).collect();
            if to.is_empty() {
                return;
            }
            if let Some(cl) = &clients {
                cl.send_event_to(&to, ev, &p);
            }
            if let Some(t) = &tap {
                for id in to.iter().filter(|id| id.starts_with(PSEUDO_PREFIX)) {
                    t.pseudo(id, ev, &p);
                }
            }
            return;
        }
        if let Some(t) = &tap {
            t.event(ev, &p);
        }
        let Some(cl) = &clients else {
            return;
        };
        if LOCAL_EVENTS.contains(&ev) {
            cl.notify_local(ev, p);
        } else {
            cl.broadcast(ev, p);
        }
    }

    /// Fails the calls whose deadline passed (`services timeout: <m>`).
    fn sweep(&self) {
        let now = Instant::now();
        let expired: Vec<Entry> = {
            let mut st = lock(&self.st);
            let due = st.pending.iter().filter(|(_, e)| e.deadline <= now);
            let ids: Vec<u64> = due.map(|(id, _)| *id).collect();
            let mut out = Vec::new();
            for id in ids {
                if let Some(e) = st.pending.remove(&id) {
                    st.release(&e.owner, e.exempt);
                    out.push(e);
                }
            }
            out
        };
        for e in expired {
            let msg = format!("services timeout: {}", e.m);
            (e.done)(Err(coded(&msg, "E_TIMEOUT")));
        }
    }
}

async fn sweep_loop(weak: Weak<Bus>) {
    let mut tick = tokio::time::interval(SWEEP_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let Some(bus) = weak.upgrade() else {
            return;
        };
        if !bus.connected() {
            return;
        }
        bus.sweep();
    }
}

impl PtyBus for Bus {
    fn call(&self, m: &str, p: Value, client: Option<&Caller>) -> BoxReply {
        let rx = self.call_rx(m, p, client);
        Box::pin(async move { rx.await.unwrap_or_else(|_| Err(no_svc())) })
    }

    fn send(&self, op: Value) -> bool {
        self.send_op(&op)
    }

    fn connected(&self) -> bool {
        Bus::connected(self)
    }

    fn features(&self) -> Vec<String> {
        Bus::features(self)
    }

    fn pty_info(&self) -> Option<Value> {
        Bus::pty_info(self)
    }

    fn client_closed(&self, client: &str) {
        Bus::client_closed(self, client);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clients::NewClient;
    use crate::conn::ConnHandle;
    use crate::wscodec::{pipe, Out, PipeEnd};

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    type Lines = Arc<Mutex<Vec<Value>>>;

    fn bus_with_lines() -> (Arc<Bus>, Lines) {
        let bus = Bus::new(Log::new(Arc::new(|_: &str| {})));
        let lines: Lines = Arc::default();
        let l2 = Arc::clone(&lines);
        let send: SendFn = Arc::new(move |l: &str| {
            l2.lock().unwrap().push(serde_json::from_str(l).unwrap());
        });
        let ready = json!({"t": "ready", "features": ["fs", "pty2", "sync", "x"],
            "pty": {"mode": "ptyd", "pid": 7, "version": "", "startedAt": 5}});
        bus.connect(send, &ready);
        (bus, lines)
    }

    fn caller(id: &str) -> Caller {
        Caller {
            client: id.to_string(),
            via: "relay".to_string(),
            name: "app".to_string(),
            device: "Phone".to_string(),
            local: false,
            device_id: "d_x".to_string(),
            kind: "phone".to_string(),
        }
    }

    #[test]
    fn forwarding_rules_and_timeouts() {
        assert!(forwards("fs.read") && forwards("pty.create") && forwards("sync.status"));
        for m in ["pty.list", "sys.info", "fs", "fs.", ".x"] {
            assert!(!forwards(m), "{m}");
        }
        assert_eq!(timeout_for("git.clone"), Duration::from_secs(31 * 60));
        assert_eq!(timeout_for("git.status"), Duration::from_secs(70));
        assert_eq!(timeout_for("pty.restore"), Duration::from_secs(25));
        assert_eq!(timeout_for("sync.auto"), Duration::from_secs(150));
        assert_eq!(timeout_for("sync.preview"), Duration::from_secs(60));
        assert_eq!(timeout_for("fs.read"), Duration::from_secs(30));
    }

    #[test]
    fn handoff_calls_that_wait_get_the_long_timeout() {
        let long = [
            "sync.handoff.continue",
            "sync.handoff.takeBack",
            "sync.handoff.flush",
        ];
        for m in long {
            assert!(SYNC_LONG.contains(&m), "{m}");
            assert_eq!(timeout_for(m), Duration::from_secs(150), "{m}");
        }
        // The other handoff calls answer from caches: the default.
        for m in ["sync.handoff.get", "sync.handoff.map"] {
            assert_eq!(timeout_for(m), Duration::from_secs(30), "{m}");
        }
    }

    #[test]
    fn calls_answers_and_caps() {
        rt().block_on(async {
            let (bus, lines) = bus_with_lines();
            let more = ["sync", "pty2"];
            let want: Vec<&str> = SVC_FEATURES.iter().copied().chain(more).collect();
            assert_eq!(bus.features(), want);
            let pty = bus.pty_info().unwrap();
            let want = json!({"mode": "ptyd", "pid": 7, "version": null, "startedAt": 5});
            assert_eq!(pty, want);
            let rx = bus.call_rx("fs.read", json!([1]), Some(&caller("c1")));
            let sent = lines.lock().unwrap()[0].clone();
            assert_eq!(sent["op"], "call");
            assert_eq!(sent["p"], json!({}));
            assert_eq!(sent["client"]["via"], "relay");
            assert_eq!(sent["client"]["deviceId"], "d_x");
            let id = sent["id"].as_u64().unwrap();
            bus.handle_line(&format!(
                r#"{{"t":"res","id":{id},"ok":false,"e":"nope","code":"E_NOENT","data":1}}"#
            ));
            let err = rx.await.unwrap().unwrap_err();
            assert_eq!((err.code, err.message.as_str()), (Some("E_NOENT"), "nope"));
            assert_eq!(err.data, Some(json!(1)));
            // 16 calls in flight per client; the input methods have their own cap.
            let mut held = Vec::new();
            for _ in 0..MAX_INFLIGHT {
                held.push(bus.call_rx("fs.stat", json!({}), Some(&caller("c2"))));
            }
            let rx = bus.call_rx("fs.stat", json!({}), Some(&caller("c2")));
            let busy = rx.await.unwrap();
            assert_eq!(busy.unwrap_err().code, Some("E_BUSY"));
            let other = bus.call_rx("fs.stat", json!({}), Some(&caller("c3")));
            let input = bus.call_rx("pty.input", json!({}), Some(&caller("c2")));
            let n = lines.lock().unwrap().len();
            assert_eq!(n, 1 + MAX_INFLIGHT + 2);
            // A lost link fails everything in flight.
            bus.disconnect();
            assert_eq!(other.await.unwrap().unwrap_err().code, Some("E_NOSVC"));
            assert_eq!(input.await.unwrap().unwrap_err().code, Some("E_NOSVC"));
            let later = bus.call_rx("fs.stat", json!({}), None).await.unwrap();
            assert_eq!(later.unwrap_err().code, Some("E_NOSVC"));
            assert!(bus.features().is_empty() && bus.pty_info().is_none());
            drop(held);
        });
    }

    #[test]
    fn calls_time_out() {
        rt().block_on(async {
            let (bus, _lines) = bus_with_lines();
            let rx = bus.call_rx("fs.read", json!({}), None);
            for e in lock(&bus.st).pending.values_mut() {
                e.deadline = Instant::now();
            }
            bus.sweep();
            let err = rx.await.unwrap().unwrap_err();
            assert_eq!(err.code, Some("E_TIMEOUT"));
            assert_eq!(err.message, "services timeout: fs.read");
            assert!(lock(&bus.st).inflight.is_empty());
        });
    }

    #[test]
    fn features_lines_and_ops() {
        rt().block_on(async {
            let (bus, lines) = bus_with_lines();
            let changes = Arc::new(Mutex::new(0));
            let c2 = Arc::clone(&changes);
            *lock(&bus.on_change) = Some(Arc::new(move || *c2.lock().unwrap() += 1));
            bus.handle_line(r#"{"t":"features","features":["pty2","sync"]}"#);
            assert_eq!(*changes.lock().unwrap(), 0);
            bus.handle_line(r#"{"t":"features","features":["ptyTitle"],"pty":{"mode":"none"}}"#);
            assert_eq!(*changes.lock().unwrap(), 1);
            assert_eq!(bus.features().last().map(String::as_str), Some("ptyTitle"));
            assert_eq!(bus.pty_info().unwrap()["mode"], "none");
            assert!(!bus.send_op(&json!({"op": "call"})));
            bus.client_closed("c9");
            let last = lines.lock().unwrap().last().cloned().unwrap();
            assert_eq!(last, json!({"op": "client.closed", "client": {"id": "c9"}}));
            assert_eq!(intern("E_X"), intern("E_X"));
            assert_eq!(intern("ENOENT"), None);
        });
    }

    fn new_client(device_id: &str) -> NewClient {
        NewClient {
            remote: "10.0.0.2".to_string(),
            via: "direct",
            client_name: "pwa".to_string(),
            device: "Phone".to_string(),
            device_id: device_id.to_string(),
            scope: "full".to_string(),
            device_kind: None,
            probe: false,
            local: false,
            selftest: false,
            connected_at: 1,
        }
    }

    #[test]
    fn the_browser_proof_is_never_forwarded() {
        rt().block_on(async {
            let (bus, lines) = bus_with_lines();
            let (t, mut end) = pipe();
            let conn = ConnHandle::start(t, "a", Log::new(Arc::new(|_: &str| {})));
            let p = json!({"machineId": "web_0123456789abcdef0123"});
            bus.call_forward("sync.web.proof", p, &caller("c1"), json!(7), conn.out());
            for _ in 0..3 {
                tokio::task::yield_now().await;
            }
            assert!(lines.lock().unwrap().is_empty(), "not sent to tp-services");
            let frames = frames_of(&mut end);
            assert_eq!(frames.len(), 1, "{frames:?}");
            assert_eq!(frames[0]["id"], 7);
            assert_eq!(frames[0]["code"], "E_FORBIDDEN");
            // The door's own call goes through.
            let me = Caller {
                local: true,
                ..Caller::default()
            };
            let rx = bus.call_rx("sync.web.proof", json!({}), Some(&me));
            let sent = lines.lock().unwrap()[0].clone();
            assert_eq!(sent["m"], "sync.web.proof");
            assert_eq!(sent["client"]["local"], true);
            assert_eq!(sent["client"]["id"], "");
            drop(rx);
        });
    }

    /// The text frames a client got so far, parsed.
    fn frames_of(end: &mut PipeEnd) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(o) = end.rx.try_recv() {
            if let Out::Text(t) = o {
                out.push(serde_json::from_slice(&t).unwrap());
            }
        }
        out
    }

    #[test]
    fn ws_focus_is_passed_on_and_its_event_reaches_every_client() {
        rt().block_on(async {
            let (bus, _lines) = bus_with_lines();
            assert!(!bus.features().iter().any(|f| f == "wsFocus"));
            bus.handle_line(r#"{"t":"features","features":["sync","pty2","wsFocus"]}"#);
            let more = ["sync", "pty2", "wsFocus"];
            let want: Vec<&str> = SVC_FEATURES.iter().copied().chain(more).collect();
            assert_eq!(bus.features(), want);
            // The services' broadcast (no `to`): every /ws client, in a folder's room or not.
            let quiet = Log::new(Arc::new(|_: &str| {}));
            let clients = Clients::new(quiet.clone());
            let (t1, mut e1) = pipe();
            let (t2, mut e2) = pipe();
            let c1 = ConnHandle::start(t1, "a", quiet.clone());
            let c2 = ConnHandle::start(t2, "b", quiet);
            clients.add(&c1, new_client("local"));
            clients.add(&c2, new_client("legacy"));
            bus.attach(Arc::clone(&clients), Arc::new(|| {}));
            let p = json!({"ws": "0123456789abcdef", "rev": 2, "at": 5, "by": {"client": "c1"}});
            let line = json!({"t": "evt", "ev": "workspace.focus", "p": p});
            bus.handle_line(&line.to_string());
            let want = json!({"t": "evt", "ev": "workspace.focus", "p": p});
            for end in [&mut e1, &mut e2] {
                assert_eq!(frames_of(end), std::slice::from_ref(&want));
            }
        });
    }

    #[test]
    fn the_handoff_prompt_reaches_only_this_computers_clients() {
        rt().block_on(async {
            let (bus, _lines) = bus_with_lines();
            let quiet = Log::new(Arc::new(|_: &str| {}));
            let clients = Clients::new(quiet.clone());
            let (t1, mut e1) = pipe();
            let (t2, mut e2) = pipe();
            let c1 = ConnHandle::start(t1, "a", quiet.clone());
            let c2 = ConnHandle::start(t2, "b", quiet);
            let mut here = new_client("local");
            here.local = true;
            clients.add(&c1, here);
            clients.add(&c2, new_client("d_phone"));
            bus.attach(Arc::clone(&clients), Arc::new(|| {}));
            let p = json!({"from": {"machineId": "m_0123456789abcdef", "name": "MAC"}});
            let line = json!({"t": "evt", "ev": "sync.handoff.prompt", "p": p});
            bus.handle_line(&line.to_string());
            let want = json!({"t": "evt", "ev": "sync.handoff.prompt", "p": p});
            assert_eq!(frames_of(&mut e1), std::slice::from_ref(&want));
            assert!(
                frames_of(&mut e2).is_empty(),
                "a paired device does not get it"
            );
            // Every other event still reaches every client.
            let line = json!({"t": "evt", "ev": "sync.handoff.changed", "p": {}});
            bus.handle_line(&line.to_string());
            assert_eq!(frames_of(&mut e1).len(), 1);
            assert_eq!(frames_of(&mut e2).len(), 1);
        });
    }
}
