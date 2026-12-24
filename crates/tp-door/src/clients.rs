//! The registry of authenticated `/ws` clients and `/vscode` connections (m67 §6.7;
//! server.js `createPhoneRegistry`, `notifyLocal`, `closeDevice`, `closeRemoteVscode`): events to
//! everyone, to some clients or to this PC's own windows, the device sockets the devices methods
//! close, and every open socket for the shutdown.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use bytes::Bytes;
use serde_json::{json, Value};

use crate::conn::{evt_text, ConnHandle};
use crate::door::Caller;
use crate::log::Log;
use crate::util::lock;

/// `devices.changed` to this PC's windows at most once per this long.
const DEVICES_CHANGED_MS: u64 = 500;
/// The close code that also stops serving a socket (revoked device, legacy turned off).
const CLOSE_UNAUTHORIZED: u16 = 4401;

/// A `/ws` client as the rest of the door sees it (server.js `client`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // a full snapshot: /status and devices.* read only some fields (M7 reads more)
pub(crate) struct ClientInfo {
    /// `c<n>`.
    pub id: String,
    /// The remote IP (`remoteIpOf`).
    pub remote: String,
    /// `relay`, `tailscale` or `direct` (this PC: see `local`).
    pub via: &'static str,
    /// `auth.p.client` (≤ 40 UTF-16 units), `selftest` or `unknown`.
    pub client_name: String,
    /// The display name (a paired device's stored name, else `auth.p.device` cleaned).
    pub device: String,
    /// `local`, `legacy` or a paired device's `d_…` id.
    pub device_id: String,
    pub scope: String,
    pub device_kind: Option<String>,
    /// A short status socket: no `device.connected`, no `devices.changed`.
    pub probe: bool,
    /// This PC itself (m3 D7).
    pub local: bool,
    /// The monitor's self-test.
    pub selftest: bool,
    /// Wall-clock ms of the accept.
    pub connected_at: u64,
    pub revoked: bool,
    /// Bytes queued on the socket (`bufferedAmount`).
    pub buffered: usize,
}

/// What an accepted client is made of (gate.rs).
pub(crate) struct NewClient {
    pub remote: String,
    pub via: &'static str,
    pub client_name: String,
    pub device: String,
    pub device_id: String,
    pub scope: String,
    pub device_kind: Option<String>,
    pub probe: bool,
    pub local: bool,
    pub selftest: bool,
    pub connected_at: u64,
}

/// One registered client.
pub(crate) struct Client {
    pub id: String,
    pub conn: ConnHandle,
    base: NewClient,
    device: Mutex<String>,
    revoked: AtomicBool,
}

impl Client {
    pub(crate) fn device_id(&self) -> &str {
        &self.base.device_id
    }

    pub(crate) fn local(&self) -> bool {
        self.base.local
    }

    pub(crate) fn selftest(&self) -> bool {
        self.base.selftest
    }

    pub(crate) fn probe(&self) -> bool {
        self.base.probe
    }

    pub(crate) fn via(&self) -> &'static str {
        self.base.via
    }

    pub(crate) fn remote(&self) -> &str {
        &self.base.remote
    }

    pub(crate) fn kind(&self) -> Option<&str> {
        self.base.device_kind.as_deref()
    }

    pub(crate) fn scope(&self) -> &str {
        &self.base.scope
    }

    pub(crate) fn client_name(&self) -> &str {
        &self.base.client_name
    }

    pub(crate) fn connected_at(&self) -> u64 {
        self.base.connected_at
    }

    pub(crate) fn device(&self) -> String {
        lock(&self.device).clone()
    }

    pub(crate) fn revoked(&self) -> bool {
        self.revoked.load(Ordering::SeqCst)
    }

    /// The caller of this client's requests (and of the calls forwarded for it).
    pub(crate) fn caller(&self) -> Caller {
        Caller {
            client: self.id.clone(),
            via: self.base.via.to_string(),
            name: self.base.client_name.clone(),
            device: self.device(),
            local: self.base.local,
            device_id: self.base.device_id.clone(),
            kind: self.base.device_kind.clone().unwrap_or_default(),
        }
    }

    fn info(&self) -> ClientInfo {
        let b = &self.base;
        ClientInfo {
            id: self.id.clone(),
            remote: b.remote.clone(),
            via: b.via,
            client_name: b.client_name.clone(),
            device: self.device(),
            device_id: b.device_id.clone(),
            scope: b.scope.clone(),
            device_kind: b.device_kind.clone(),
            probe: b.probe,
            local: b.local,
            selftest: b.selftest,
            connected_at: b.connected_at,
            revoked: self.revoked(),
            buffered: self.conn.buffered(),
        }
    }

    /// `closeDevice`'s match: `legacy` = the master-token sockets of other devices, never the
    /// self-test.
    fn is_device(&self, device_id: &str) -> bool {
        if device_id == "legacy" {
            self.base.device_id == "legacy" && !self.base.selftest
        } else {
            self.base.device_id == device_id
        }
    }
}

struct VscodeConn {
    conn: ConnHandle,
    local: bool,
}

/// `FrontDoor::clients()`.
pub(crate) struct Clients {
    me: Weak<Clients>,
    log: Log,
    next_num: AtomicU64,
    /// In accept order (Node's `Set` order).
    clients: Mutex<Vec<Arc<Client>>>,
    vscode: Mutex<Vec<VscodeConn>>,
    /// Every upgraded socket, authenticated or not (liveness is the codec's; this is for stop).
    sockets: Mutex<HashMap<u64, ConnHandle>>,
    closing: AtomicBool,
    changed_queued: AtomicBool,
    rt: tokio::runtime::Handle,
}

impl Clients {
    /// A registry; call inside the door's runtime (the coalescing timer runs there).
    pub(crate) fn new(log: Log) -> Arc<Clients> {
        Arc::new_cyclic(|me: &Weak<Clients>| Clients {
            me: me.clone(),
            log,
            next_num: AtomicU64::new(1),
            clients: Mutex::new(Vec::new()),
            vscode: Mutex::new(Vec::new()),
            sockets: Mutex::new(HashMap::new()),
            closing: AtomicBool::new(false),
            changed_queued: AtomicBool::new(false),
            rt: tokio::runtime::Handle::current(),
        })
    }

    /// Tracks an upgraded socket until it closes.
    pub(crate) fn track(self: &Arc<Self>, conn: &ConnHandle) {
        lock(&self.sockets).insert(conn.id(), conn.clone());
        let weak = Arc::downgrade(self);
        let id = conn.id();
        conn.on_close(Box::new(move |_, _| {
            if let Some(me) = weak.upgrade() {
                lock(&me.sockets).remove(&id);
            }
        }));
    }

    /// Registers an accepted client (`c<n>`); it leaves the registry when its socket closes.
    pub(crate) fn add(self: &Arc<Self>, conn: &ConnHandle, base: NewClient) -> Arc<Client> {
        let num = self.next_num.fetch_add(1, Ordering::SeqCst);
        let device = Mutex::new(base.device.clone());
        let client = Arc::new(Client {
            id: format!("c{num}"),
            conn: conn.clone(),
            base,
            device,
            revoked: AtomicBool::new(false),
        });
        lock(&self.clients).push(Arc::clone(&client));
        client
    }

    pub(crate) fn remove(&self, id: &str) {
        lock(&self.clients).retain(|c| c.id != id);
    }

    /// An authenticated `/vscode` connection (legacy turned off closes the non-local ones).
    pub(crate) fn add_vscode(self: &Arc<Self>, conn: &ConnHandle, local: bool) {
        lock(&self.vscode).push(VscodeConn {
            conn: conn.clone(),
            local,
        });
        let weak = Arc::downgrade(self);
        let id = conn.id();
        conn.on_close(Box::new(move |_, _| {
            if let Some(me) = weak.upgrade() {
                lock(&me.vscode).retain(|v| v.conn.id() != id);
            }
        }));
    }

    fn snapshot(&self) -> Vec<Arc<Client>> {
        lock(&self.clients).clone()
    }

    /// The registered client `id`.
    pub(crate) fn get(&self, id: &str) -> Option<Arc<Client>> {
        lock(&self.clients).iter().find(|c| c.id == id).cloned()
    }

    fn send_all(&self, text: Bytes, only_local: bool) {
        for c in self.snapshot() {
            if !only_local || c.local() {
                c.conn.out().text(text.clone());
            }
        }
    }

    /// An event to every `/ws` client (serialised once).
    pub(crate) fn broadcast(&self, ev: &str, p: Value) {
        self.send_all(Bytes::from(evt_text(ev, &p)), false);
    }

    /// An event to one client.
    pub(crate) fn send_to(&self, client: &str, ev: &str, p: Value) {
        if let Some(c) = self.get(client) {
            c.conn.notify(ev, p);
        }
    }

    /// An event to the listed clients (a tp-services event with `to`).
    pub(crate) fn send_event_to(&self, ids: &[&str], ev: &str, p: &Value) {
        let mut text: Option<Bytes> = None;
        for c in self.snapshot() {
            if !ids.contains(&c.id.as_str()) {
                continue;
            }
            let t = text.get_or_insert_with(|| Bytes::from(evt_text(ev, p)));
            c.conn.out().text(t.clone());
        }
    }

    /// `screen.meta` and its frame to one client, back to back (the screen's `FrameSink`).
    pub(crate) fn send_frame(&self, client: &str, meta: Value, frame: Option<Vec<u8>>) -> bool {
        let Some(c) = self.get(client) else {
            return false;
        };
        let text = Bytes::from(evt_text("screen.meta", &meta));
        c.conn.out().text_then_binary(text, frame.map(Bytes::from))
    }

    /// An event to this PC's own clients only; `devices.changed` is coalesced (500 ms).
    pub(crate) fn notify_local(&self, ev: &str, p: Value) {
        if self.closing.load(Ordering::SeqCst) {
            return;
        }
        if ev != "devices.changed" {
            self.send_all(Bytes::from(evt_text(ev, &p)), true);
            return;
        }
        if self.changed_queued.swap(true, Ordering::SeqCst) {
            return;
        }
        let weak = self.me.clone();
        self.rt.spawn(async move {
            tokio::time::sleep(Duration::from_millis(DEVICES_CHANGED_MS)).await;
            let Some(me) = weak.upgrade() else {
                return;
            };
            me.changed_queued.store(false, Ordering::SeqCst);
            if !me.closing.load(Ordering::SeqCst) {
                me.send_all(Bytes::from(evt_text("devices.changed", &json!({}))), true);
            }
        });
    }

    /// Closes every socket of a device (`legacy`: other devices' master-token sockets, never
    /// the self-test); with 4401 nothing more is served on them. `except` (a client id) closes
    /// right after its current reply. Returns the count.
    pub(crate) fn close_device(
        &self,
        device_id: &str,
        code: u16,
        reason: &str,
        except: Option<&str>,
    ) -> usize {
        let mut n = 0;
        for c in self.snapshot() {
            if !c.is_device(device_id) {
                continue;
            }
            n += 1;
            if code == CLOSE_UNAUTHORIZED {
                c.revoked.store(true, Ordering::SeqCst);
            }
            if except == Some(c.id.as_str()) {
                c.conn.close_after_reply(code, reason);
            } else {
                c.conn.close(code, reason);
            }
        }
        n
    }

    /// Legacy pairing turned off: the `legacy` sockets and the `/vscode` connections of other
    /// devices close. Returns the count.
    pub(crate) fn close_legacy(&self, code: u16, reason: &str) -> usize {
        let mut n = self.close_device("legacy", code, reason, None);
        let remote: Vec<ConnHandle> = {
            let vscode = lock(&self.vscode);
            let remote = vscode.iter().filter(|v| !v.local);
            remote.map(|v| v.conn.clone()).collect()
        };
        for conn in remote {
            n += 1;
            conn.close(code, reason);
        }
        n
    }

    /// The open clients, in accept order.
    pub(crate) fn list(&self) -> Vec<ClientInfo> {
        let all = self.snapshot();
        let open = all.iter().filter(|c| c.conn.is_open());
        open.map(|c| c.info()).collect()
    }

    /// Bytes queued on a client's socket (0 when it is unknown).
    pub(crate) fn buffered(&self, client: &str) -> usize {
        self.get(client).map_or(0, |c| c.conn.buffered())
    }

    /// `devices.rename`: the open sockets of that device show the new name.
    pub(crate) fn set_device_name(&self, device_id: &str, name: &str) {
        for c in self.snapshot() {
            if c.base.device_id == device_id {
                *lock(&c.device) = name.to_string();
            }
        }
    }

    /// The registry stops sending local events (shutdown).
    pub(crate) fn set_closing(&self) {
        self.closing.store(true, Ordering::SeqCst);
    }

    pub(crate) fn is_closing(&self) -> bool {
        self.closing.load(Ordering::SeqCst)
    }

    /// Every socket still open: closed with `code`/`reason` (`terminate`: destroyed).
    pub(crate) fn close_all(&self, code: u16, reason: &str, terminate: bool) -> usize {
        let all: Vec<ConnHandle> = lock(&self.sockets).values().cloned().collect();
        for conn in &all {
            if terminate {
                conn.terminate();
            } else {
                conn.close(code, reason);
            }
        }
        if !all.is_empty() {
            let n = all.len();
            let what = if terminate { "terminated" } else { "closing" };
            self.log.debug(&format!("{n} socket(s) {what}"));
        }
        all.len()
    }

    /// Sockets not closed yet.
    pub(crate) fn open_sockets(&self) -> usize {
        lock(&self.sockets).len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wscodec::{pipe, Out, PipeEnd};

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    fn quiet() -> Log {
        Log::with_debug(Arc::new(|_: &str| {}), false)
    }

    fn base(device_id: &str, local: bool) -> NewClient {
        NewClient {
            remote: "10.0.0.2".to_string(),
            via: "direct",
            client_name: "app".to_string(),
            device: "Phone".to_string(),
            device_id: device_id.to_string(),
            scope: "full".to_string(),
            device_kind: None,
            probe: false,
            local,
            selftest: false,
            connected_at: 1,
        }
    }

    fn texts(end: &mut PipeEnd) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(o) = end.rx.try_recv() {
            match o {
                Out::Text(t) => out.push(String::from_utf8(t.to_vec()).unwrap()),
                Out::Close(code, reason) => out.push(format!("close {code} {reason}")),
                Out::Binary(b) => out.push(format!("bin {}", b.len())),
                _ => {}
            }
        }
        out
    }

    #[test]
    fn events_closes_and_the_list() {
        rt().block_on(async {
            let clients = Clients::new(quiet());
            let (t1, mut e1) = pipe();
            let (t2, mut e2) = pipe();
            let c1 = ConnHandle::start(t1, "a", quiet());
            let c2 = ConnHandle::start(t2, "b", quiet());
            clients.track(&c1);
            clients.track(&c2);
            let a = clients.add(&c1, base("local", true));
            let b = clients.add(&c2, base("legacy", false));
            assert_eq!((a.id.as_str(), b.id.as_str()), ("c1", "c2"));
            clients.broadcast("x", json!({"n": 1}));
            clients.notify_local("pair.done", json!({}));
            clients.send_event_to(&["c2"], "y", &json!({}));
            assert!(clients.send_frame("c2", json!({"w": 1}), Some(vec![1, 2, 3])));
            let one = texts(&mut e1);
            let x = r#"{"t":"evt","ev":"x","p":{"n":1}}"#;
            let done = r#"{"t":"evt","ev":"pair.done","p":{}}"#;
            assert_eq!(one, [x, done]);
            let two = texts(&mut e2);
            assert_eq!(two.len(), 4);
            assert_eq!(two[2], r#"{"t":"evt","ev":"screen.meta","p":{"w":1}}"#);
            assert_eq!(two[3], "bin 3");
            // devices.changed: coalesced, local clients only.
            clients.notify_local("devices.changed", json!({}));
            clients.notify_local("devices.changed", json!({}));
            tokio::time::sleep(Duration::from_millis(DEVICES_CHANGED_MS + 100)).await;
            let changed = [r#"{"t":"evt","ev":"devices.changed","p":{}}"#];
            assert_eq!(texts(&mut e1), changed);
            assert!(texts(&mut e2).is_empty());
            clients.set_device_name("legacy", "Renamed");
            assert_eq!(clients.list()[1].device, "Renamed");
            assert_eq!(clients.close_legacy(4401, "legacy pairing turned off"), 1);
            assert!(b.revoked() && !a.revoked());
            assert_eq!(texts(&mut e2), ["close 4401 legacy pairing turned off"]);
            assert_eq!(clients.list().len(), 1);
            assert_eq!(clients.close_device("local", 1000, "kicked", None), 1);
            assert!(!a.revoked());
            assert_eq!(clients.open_sockets(), 2);
            drop((e1, e2));
            c1.closed().await;
            c2.closed().await;
            assert_eq!(clients.open_sockets(), 0);
        });
    }
}
