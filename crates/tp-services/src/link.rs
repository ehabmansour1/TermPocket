//! One engine link: the svc line protocol after `auth` (PROTOCOL.md §10.12), in-process.
//!
//! A [`LocalLink`] (the front door's, tp-door) feeds the engine's lines in here without a pipe,
//! handshake or secret: calls, `client.closed`, `engine`, `pty.mirror`, `net.res`, `sync.net`,
//! `sync.push`. It gets the services' lines (`t:"res"`, `t:"evt"`, `t:"net"`, `t:"features"`)
//! through the link's channel, in emission order.

use std::collections::HashMap;
use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;

use serde_json::{json, Map, Value};
use tokio::runtime::Handle;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

use crate::error::{SvcError, SvcResult};
use crate::ptysess::Responder;
use crate::rpc;
use crate::svccore::{to_line, touch_recent, Caller, Core};
use crate::util::{is_id_byte, lock, str_of};

/// At most this many calls run at once per link.
pub(crate) const MAX_INFLIGHT: usize = 64;
/// The features of the `ready` line (plus `pty2` while the terminal host is termpocket-ptyd, and
/// `ptyTitle`), then [`LAST_FEATURES`].
pub(crate) const FEATURES: [&str; 8] = [
    "fs",
    "git",
    "workspace",
    "state",
    "buffer",
    "sync",
    "syncAuto",
    "gitClone",
];
/// Advertised after the terminal host's features, so no earlier feature changes its place
/// (`wsFocus`: `workspace.focus` / `workspace.focused`, the machine's focus; `syncMirror`:
/// `sync.mirror.get` / `sync.mirror.set`, PROTOCOL §10.15; `syncShelf`: `sync.shelf.*`, the
/// terminal shelf of PROTOCOL.md §10.15.1; `syncWeb`: `sync.web.*`, the server copy for the
/// website of PROTOCOL.md §10.15.2; `handoff`: `sync.handoff.*`, continuing on the other
/// computer, PROTOCOL.md §10.15.3).
const LAST_FEATURES: [&str; 5] = ["wsFocus", "syncMirror", "syncShelf", "syncWeb", "handoff"];
/// A client id is at most this long: a phone ("c12") or a VS Code window's pseudo client
/// `vs:<windowId>` (a UUID; the engine caps window ids at 200 characters), never cut.
const CLIENT_ID_MAX: usize = 256;
/// The engine's pre-M5 `pty.link` / `pty.unlink` / `pty.live` / `pty.attention` ops were
/// reported once.
static OLD_PTY_OPS: AtomicBool = AtomicBool::new(false);

/// Per client of a link: (calls in flight, the client closed meanwhile).
type ClientCalls = HashMap<String, (usize, bool)>;

/// How a link is used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LinkOptions {
    /// The services' `{"t":"net"}` requests (Upload/Get, M4) go to this link: the door's own
    /// link true, its bus link false.
    pub serves_net: bool,
}

/// One authenticated link.
pub(crate) struct LinkCtx {
    pub(crate) core: Arc<Core>,
    pub(crate) link: u64,
    pub(crate) tx: UnboundedSender<String>,
    pub(crate) inflight: Arc<AtomicUsize>,
    pub(crate) clients: Arc<Mutex<ClientCalls>>,
    /// A local link that was dropped: later lines are ignored.
    pub(crate) closed: AtomicBool,
}

/// Registers a link (and, with `serves_net`, makes it the net link). Returns the context and
/// the `ready` frame the engine gets first; a `features` line is queued on `tx` when the
/// terminal host changed while the link was being registered.
pub(crate) fn open_link(
    core: &Arc<Core>,
    tx: UnboundedSender<String>,
    opts: LinkOptions,
) -> (LinkCtx, Value) {
    let shown = host_view(core);
    let ready = ready_frame(core);
    let link = core.add_link(tx.clone());
    // A terminal host that changed before the link was registered was announced without it.
    let changed = host_view(core) != shown;
    if let Some(line) = features_line(core).filter(|_| changed) {
        let _ = tx.send(line);
    }
    if opts.serves_net {
        crate::syncnet::attach(core, link, tx.clone());
    }
    let ctx = LinkCtx {
        core: Arc::clone(core),
        link,
        tx,
        inflight: Arc::new(AtomicUsize::new(0)),
        clients: Arc::default(),
        closed: AtomicBool::new(false),
    };
    (ctx, ready)
}

/// The link went away (a dropped [`LocalLink`]).
pub(crate) fn close_link(ctx: &LinkCtx) {
    if ctx.closed.swap(true, Ordering::SeqCst) {
        return;
    }
    let core = &ctx.core;
    if core.remove_link(ctx.link) {
        touch_recent(core);
    }
    crate::ptysess::on_link_closed(core, ctx.link);
    crate::syncauto::forget_holds(core, ctx.link, None);
}

/// The `ready` frame of a new link.
pub(crate) fn ready_frame(core: &Core) -> Value {
    json!({
        "t": "ready",
        "protocol": 1,
        "version": core.version,
        "features": features(core),
        "pty": pty_info(core),
    })
}

/// The features of the `ready` and `features` lines.
pub(crate) fn features(core: &Core) -> Vec<&'static str> {
    let mut all = FEATURES.to_vec();
    if core.host.pty2() {
        all.push("pty2");
    }
    if core.host.titles() {
        all.push("ptyTitle");
    }
    all.extend(LAST_FEATURES);
    all
}

/// The terminal host as the engine shows it: `{mode, pid, version, startedAt}`.
fn pty_info(core: &Core) -> Value {
    let status = core.host.status();
    let pid = (status.pid > 0).then_some(status.pid);
    let started = (status.started_at > 0).then_some(status.started_at);
    let version = (!status.version.is_empty()).then_some(status.version);
    json!({"mode": status.mode, "pid": pid, "version": version, "startedAt": started})
}

/// Tells every engine link that the features or the terminal host changed
/// (`{"t":"features","features","pty"}`); nothing when the line would repeat the last one.
pub(crate) fn announce(core: &Core) {
    let Some(line) = features_line(core) else {
        return;
    };
    if core.host.mark_announced(&line) {
        core.broadcast_line(&line);
    }
}

pub(crate) fn features_line(core: &Core) -> Option<String> {
    let frame = json!({"t": "features", "features": features(core), "pty": pty_info(core)});
    to_line(&frame)
}

/// The features and the terminal host as an engine is told them.
fn host_view(core: &Core) -> (Vec<&'static str>, Value) {
    (features(core), pty_info(core))
}

/// One engine line (already parsed).
pub(crate) fn on_message(ctx: &LinkCtx, msg: &Value) {
    match str_of(msg, "op") {
        "call" => on_call(ctx, msg),
        "client.closed" => on_client_closed(ctx, msg),
        "engine" => on_engine(&ctx.core, msg),
        "pty.mirror" => on_mirror(&ctx.core, msg),
        "pty.link" | "pty.unlink" | "pty.live" | "pty.attention" => on_old_pty_op(&ctx.core),
        "net.res" => crate::syncnet::on_response(&ctx.core, msg),
        "sync.net" => crate::syncnet::on_state(&ctx.core, msg),
        "sync.push" => crate::syncstore::on_push(&ctx.core, msg),
        "sync.vault" => {
            crate::syncmirror::on_vault_push(&ctx.core, msg);
            crate::syncshelf::on_vault(&ctx.core, msg);
            crate::syncclaude::on_vault(&ctx.core, msg);
            crate::syncweb::on_vault(&ctx.core, msg);
        }
        _ => {}
    }
}

/// Runs a call on the blocking pool; more than [`MAX_INFLIGHT`] at once → E_BUSY.
fn on_call(ctx: &LinkCtx, msg: &Value) {
    let id = msg.get("id").cloned().unwrap_or_default();
    if on_inline_call(ctx, msg, &id) {
        return;
    }
    if ctx.inflight.load(Ordering::SeqCst) >= MAX_INFLIGHT {
        let busy = SvcError::new("E_BUSY", "too many requests");
        send(&ctx.tx, &response(&id, Err(busy)));
        return;
    }
    ctx.inflight.fetch_add(1, Ordering::SeqCst);
    let m = str_of(msg, "m").to_string();
    let p = msg.get("p").cloned().unwrap_or_default();
    let client = msg.get("client").cloned().unwrap_or_default();
    let caller = caller_from(&ctx.core, ctx.link, &client);
    let who = caller.client.clone();
    begin_call(&ctx.clients, &who);
    let core = Arc::clone(&ctx.core);
    let tx = ctx.tx.clone();
    let inflight = Arc::clone(&ctx.inflight);
    let clients = Arc::clone(&ctx.clients);
    let link = ctx.link;
    tokio::spawn(async move {
        let worker = Arc::clone(&core);
        let work = move || rpc::dispatch(&worker, &m, &p, &caller);
        let joined = tokio::task::spawn_blocking(work).await;
        inflight.fetch_sub(1, Ordering::SeqCst);
        end_call(&core, link, &clients, &who);
        let result = joined.unwrap_or_else(|_| Err(internal_error()));
        send(&tx, &response(&id, result));
    });
}

/// The `pty.*` calls that run in order on this task (§7.1): no E_BUSY, no room, no wait for the
/// terminal host. True when `msg` was one of them.
fn on_inline_call(ctx: &LinkCtx, msg: &Value, id: &Value) -> bool {
    let m = str_of(msg, "m");
    if !m.starts_with("pty.") {
        return false;
    }
    let empty = Value::Object(Map::new());
    let p = msg.get("p").filter(|p| p.is_object()).unwrap_or(&empty);
    let client = msg.get("client").cloned().unwrap_or_default();
    let caller = caller_from(&ctx.core, ctx.link, &client);
    let out = Responder::link(id.clone(), ctx.tx.clone());
    crate::ptyrpc::inline(&ctx.core, m, p, &caller, out)
}

/// Counts a call of client `who` as in flight.
pub(crate) fn begin_call(clients: &Mutex<ClientCalls>, who: &str) {
    if who.is_empty() {
        return;
    }
    let mut map = lock(clients);
    map.entry(who.to_string()).or_insert((0, false)).0 += 1;
}

/// A call ended. The call joined a room after it succeeded, so a client that closed meanwhile,
/// or a link that went away meanwhile, leaves again (no member stays behind for good).
pub(crate) fn end_call(core: &Arc<Core>, link: u64, clients: &Mutex<ClientCalls>, who: &str) {
    let mut removed = false;
    if !who.is_empty() && finish_call(clients, who) {
        removed |= lock(&core.rooms).leave_client(link, who);
    }
    if !core.has_link(link) {
        removed |= lock(&core.rooms).drop_link(link);
    }
    if removed {
        touch_recent(core);
    }
}

/// True when this was the last call of `who` in flight and the client has closed.
fn finish_call(clients: &Mutex<ClientCalls>, who: &str) -> bool {
    let mut map = lock(clients);
    let Some(entry) = map.get_mut(who) else {
        return false;
    };
    entry.0 = entry.0.saturating_sub(1);
    if entry.0 > 0 {
        return false;
    }
    let closed = entry.1;
    map.remove(who);
    closed
}

fn internal_error() -> SvcError {
    SvcError::new("E_IO", "internal error")
}

/// The `res` line of request `id`.
pub(crate) fn response_line(id: &Value, result: SvcResult) -> Option<String> {
    to_line(&response(id, result))
}

fn response(id: &Value, result: SvcResult) -> Value {
    match result {
        Ok(r) => json!({"t": "res", "id": id, "ok": true, "r": r}),
        Err(e) => error_frame(id, e),
    }
}

/// `{"t":"res","id","ok":false,"e","code"[,"data"]}`.
fn error_frame(id: &Value, e: SvcError) -> Value {
    let mut frame = json!({"t": "res", "id": id, "ok": false, "e": e.message, "code": e.code});
    if let (Some(data), Value::Object(map)) = (e.data, &mut frame) {
        map.insert("data".to_string(), data);
    }
    frame
}

fn send(tx: &UnboundedSender<String>, frame: &Value) {
    if let Some(line) = to_line(frame) {
        let _ = tx.send(line);
    }
}

/// The engine's client closed: it leaves every room of this link (again when its calls still
/// in flight end, see [`end_call`]).
fn on_client_closed(ctx: &LinkCtx, msg: &Value) {
    let client = msg.get("client").cloned().unwrap_or_default();
    let id = client_id(&client);
    if id.is_empty() {
        return;
    }
    if let Some(entry) = lock(&ctx.clients).get_mut(&id) {
        entry.1 = true;
    }
    let removed = lock(&ctx.core.rooms).leave_client(ctx.link, &id);
    if removed {
        touch_recent(&ctx.core);
    }
    crate::ptysess::on_client_closed(&ctx.core, ctx.link, &id);
    crate::syncauto::forget_holds(&ctx.core, ctx.link, Some(id.as_str()));
}

/// The engine's client id ("c12", "vs:<windowId>"), cut to [`CLIENT_ID_MAX`] characters.
fn client_id(client: &Value) -> String {
    str_of(client, "id").chars().take(CLIENT_ID_MAX).collect()
}

fn on_engine(core: &Core, msg: &Value) {
    core.set_engine(str_of(msg, "hostname"), str_of(msg, "machineId"));
}

/// `pty.mirror {id, windowId|null}`: the VS Code window that mirrors a terminal.
fn on_mirror(core: &Arc<Core>, msg: &Value) {
    let window = msg.get("windowId").and_then(Value::as_str);
    let window = window.filter(|w| !w.is_empty());
    crate::ptysess::mirror(core, str_of(msg, "id"), window);
}

/// The services keep the terminals' workspaces and attention themselves now: the old engine ops
/// are ignored (reported once).
fn on_old_pty_op(core: &Core) {
    if !OLD_PTY_OPS.swap(true, Ordering::Relaxed) {
        core.log("debug: ignoring the engine's old pty link ops");
    }
}

/// The caller of a forwarded call, from the engine's `client`.
pub(crate) fn caller_from(core: &Core, link: u64, client: &Value) -> Caller {
    let id = client_id(client);
    let via = match str_of(client, "via") {
        "relay" => "relay",
        "tailscale" => "tailscale",
        _ => "direct",
    };
    let local = client.get("local").and_then(Value::as_bool) == Some(true);
    let device = device_name(core, client, via, local);
    Caller {
        link,
        client: id,
        via: via.to_string(),
        device,
        device_id: device_id_of(client),
        local,
    }
}

/// The engine's `deviceId` ("local", "legacy", "d_…"): `^[A-Za-z0-9_-]{1,64}$`, else "".
fn device_id_of(client: &Value) -> String {
    let id = str_of(client, "deviceId");
    let valid = (1..=64).contains(&id.len()) && id.bytes().all(is_id_byte);
    if !valid {
        return String::new();
    }
    id.to_string()
}

/// The name other devices see: the client's own, the PC's for a local one, else a generic one.
fn device_name(core: &Core, client: &Value, via: &str, local: bool) -> String {
    let own = str_of(client, "device").trim();
    if !own.is_empty() {
        return own.chars().take(64).collect();
    }
    if local {
        let host = core.engine_host();
        if host.is_empty() {
            return "this PC".to_string();
        }
        return host;
    }
    match via {
        "relay" => "a device via the relay".to_string(),
        "tailscale" => "a device over Tailscale".to_string(),
        _ => "another device".to_string(),
    }
}

// ---- the in-process link (M6, the app host's door) ----

/// An in-process engine link (D5): the svc line protocol after `auth`, without a pipe. Dropping it
/// is a disconnect: its clients leave every room, its net requests fail.
pub struct LocalLink {
    ctx: Arc<LinkCtx>,
    rx: UnboundedReceiver<String>,
    handle: Handle,
}

/// Sends engine lines into a [`LocalLink`] from anywhere (it is cheap to clone). Lines sent after
/// the link was dropped are ignored.
#[derive(Clone)]
pub struct LinkSender {
    ctx: Arc<LinkCtx>,
    handle: Handle,
}

impl LocalLink {
    pub(crate) fn attach(
        core: &Arc<Core>,
        handle: Handle,
        opts: LinkOptions,
    ) -> (LocalLink, Value) {
        let (tx, rx) = unbounded_channel::<String>();
        let (ctx, ready) = {
            let _entered = handle.enter();
            open_link(core, tx, opts)
        };
        core.log(&format!("engine link {} attached in-process", ctx.link));
        let link = LocalLink {
            ctx: Arc::new(ctx),
            rx,
            handle,
        };
        (link, ready)
    }

    /// The link's id (the services' engine link number).
    pub fn id(&self) -> u64 {
        self.ctx.link
    }

    /// One engine → services line (`op:call`, `client.closed`, `engine`, `net.res`, `sync.net`,
    /// `sync.push`, `pty.mirror`, …). Dispatch enters the services runtime, so blocking handlers
    /// run on its pool. A line that is not JSON is logged and ignored.
    pub fn send(&self, line: &str) {
        dispatch_line(&self.ctx, &self.handle, line);
    }

    /// A sender for this link that other tasks can keep.
    pub fn sender(&self) -> LinkSender {
        LinkSender {
            ctx: Arc::clone(&self.ctx),
            handle: self.handle.clone(),
        }
    }

    /// Services → engine lines (`t:res`, `t:evt`, `t:net`, `t:features`, each ending in a
    /// newline) in emission order; None once the services stopped.
    pub async fn recv(&mut self) -> Option<String> {
        let core = Arc::clone(&self.ctx.core);
        let mut stopped = pin!(core.stop_notify.notified());
        if core.is_stopping() {
            return None;
        }
        let rx = &mut self.rx;
        std::future::poll_fn(move |cx| {
            if let Poll::Ready(line) = rx.poll_recv(cx) {
                return Poll::Ready(line);
            }
            if stopped.as_mut().poll(cx).is_ready() {
                return Poll::Ready(None);
            }
            Poll::Pending
        })
        .await
    }
}

impl LinkSender {
    /// As [`LocalLink::send`].
    pub fn send(&self, line: &str) {
        dispatch_line(&self.ctx, &self.handle, line);
    }

    /// The link's id.
    pub fn id(&self) -> u64 {
        self.ctx.link
    }
}

impl Drop for LocalLink {
    fn drop(&mut self) {
        let _entered = self.handle.enter();
        close_link(&self.ctx);
        let link = self.ctx.link;
        self.ctx.core.log(&format!("engine link {link} detached"));
    }
}

fn dispatch_line(ctx: &LinkCtx, handle: &Handle, line: &str) {
    if ctx.closed.load(Ordering::SeqCst) || ctx.core.is_stopping() {
        return;
    }
    let text = line.trim();
    if text.is_empty() {
        return;
    }
    let scrubbed = tp_ipc::frame::scrub_lone_surrogates(text);
    let Ok(msg) = serde_json::from_str::<Value>(&scrubbed) else {
        let (core, link) = (&ctx.core, ctx.link);
        core.log(&format!("engine link {link} sent invalid JSON"));
        return;
    };
    let _entered = handle.enter();
    on_message(ctx, &msg);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ptyhost::Status;
    use crate::svccore::test_core;

    fn ctx_for(core: &Arc<Core>, tx: UnboundedSender<String>) -> LinkCtx {
        let link = core.add_link(tx.clone());
        LinkCtx {
            core: Arc::clone(core),
            link,
            tx,
            inflight: Arc::new(AtomicUsize::new(0)),
            clients: Arc::default(),
            closed: AtomicBool::new(false),
        }
    }

    #[test]
    fn callers_get_a_device_name() {
        let (core, base) = test_core("link-device");
        let phone = "d_0123456789ABCDEFGHJKMNPQRS";
        let client = json!({"id": "c9", "device": " Phone ", "via": "relay", "deviceId": phone});
        let named = caller_from(&core, 3, &client);
        assert_eq!(named.device, "Phone");
        assert_eq!(named.via, "relay");
        assert_eq!(named.client, "c9");
        assert_eq!(named.device_id, phone);
        let client = json!({"id": "c1", "local": true, "deviceId": "local"});
        let local = caller_from(&core, 3, &client);
        assert_eq!(local.device, "this PC");
        assert_eq!(local.device_id, "local");
        core.set_engine("PC-1", "");
        let local = caller_from(&core, 3, &json!({"id": "c1", "local": true}));
        assert_eq!(local.device, "PC-1");
        assert!(local.device_id.is_empty());
        let relay = caller_from(&core, 3, &json!({"id": "c2", "via": "relay"}));
        assert_eq!(relay.device, "a device via the relay");
        let client = json!({"id": "c4", "via": "tailscale", "deviceId": "legacy"});
        let tailnet = caller_from(&core, 3, &client);
        assert_eq!(tailnet.via, "tailscale");
        assert_eq!(tailnet.device, "a device over Tailscale");
        assert_eq!(tailnet.device_id, "legacy");
        let other = caller_from(&core, 3, &json!({"id": "c3", "via": "host"}));
        assert_eq!(other.device, "another device");
        assert_eq!(other.via, "direct");
        for bad in [json!("x y"), json!(""), json!(7), json!("d".repeat(65))] {
            let client = json!({"id": "c5", "deviceId": bad});
            let caller = caller_from(&core, 3, &client);
            assert!(caller.device_id.is_empty(), "{bad}");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The `workspace.changed {reason:"recent"}` pushes received so far; with `want_one`, waits
    /// up to 5 s for the first one.
    fn presence_pushes(rx: &mut UnboundedReceiver<String>, want_one: bool) -> usize {
        let mut n = 0;
        for _ in 0..100 {
            while let Ok(line) = rx.try_recv() {
                let frame: Value = serde_json::from_str(&line).unwrap();
                if frame["ev"] == "workspace.changed" && frame["p"]["reason"] == "recent" {
                    n += 1;
                }
            }
            if n > 0 || !want_one {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        n
    }

    #[test]
    fn old_pty_ops_are_ignored_and_leaving_a_room_reaches_recent() {
        let (core, base) = test_core("link-attention");
        let ws = "0123456789abcdef";
        let (tx, mut rx) = unbounded_channel::<String>();
        let ctx = ctx_for(&core, tx);
        let linked = json!({"op": "pty.link", "id": "p1", "ws": ws, "createdAt": 5});
        on_message(&ctx, &linked);
        let ids = json!({"op": "pty.attention", "ids": ["p1", "p7"]});
        on_message(&ctx, &ids);
        assert_eq!(lock(&core.ptylinks).live_count(ws), 0);
        assert_eq!(lock(&core.ptylinks).attention_count(ws), 0);
        // A client that leaves its room is a presence change.
        lock(&core.rooms).join(ws, &Caller::test(ctx.link, "c1"));
        let closed = json!({"op": "client.closed", "client": {"id": "c1"}});
        on_message(&ctx, &closed);
        assert_eq!(core.room_size(ws), 0);
        assert_eq!(presence_pushes(&mut rx, true), 1);
        on_message(&ctx, &closed);
        std::thread::sleep(std::time::Duration::from_millis(1300));
        assert_eq!(presence_pushes(&mut rx, false), 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    fn status(mode: &'static str, version: &str, pid: u64) -> Status {
        Status {
            mode,
            version: version.to_string(),
            pid,
            started_at: 7,
        }
    }

    fn features_of(rx: &mut UnboundedReceiver<String>) -> Value {
        let line: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(line["t"], "features");
        line
    }

    /// What a link advertises without termpocket-ptyd: FEATURES, then LAST_FEATURES.
    fn plain_features() -> Value {
        let mut all = FEATURES.to_vec();
        all.extend(LAST_FEATURES);
        json!(all)
    }

    #[test]
    fn the_features_line_follows_the_terminal_host() {
        let (core, base) = test_core("link-features");
        let (tx, mut rx) = unbounded_channel::<String>();
        core.add_link(tx);
        let (host, _lines) = unbounded_channel::<String>();
        core.host.connect(host.clone(), status("ptyd", "2.0.0", 42));
        announce(&core);
        let line = features_of(&mut rx);
        assert_eq!(line["features"][8], "pty2");
        let pty = json!({"mode": "ptyd", "pid": 42, "version": "2.0.0", "startedAt": 7});
        assert_eq!(line["pty"], pty);
        // Nothing changed: nothing is sent.
        announce(&core);
        assert!(rx.try_recv().is_err());
        let ready = ready_frame(&core);
        assert_eq!(ready["features"][8], "pty2");
        assert_eq!(ready["pty"], pty);
        let all = ready["features"].as_array().unwrap();
        let tail = &all[all.len() - LAST_FEATURES.len()..];
        assert_eq!(json!(tail), json!(LAST_FEATURES), "they come last");
        // The Node host (basic mode): no pty2.
        core.host.connect(host, status("node", "1.0.0", 43));
        announce(&core);
        let line = features_of(&mut rx);
        assert_eq!(line["features"], plain_features());
        assert_eq!(line["pty"]["mode"], "node");
        assert_eq!(line["pty"]["pid"], 43);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn no_member_stays_behind_after_a_late_call() {
        let (core, base) = test_core("link-late");
        let ws = "0123456789abcdef";
        let (tx, _rx) = unbounded_channel::<String>();
        let ctx = ctx_for(&core, tx);
        let link = ctx.link;
        // The client closes while its call runs; the call joins the room when it succeeds.
        begin_call(&ctx.clients, "c1");
        let closed = json!({"op": "client.closed", "client": {"id": "c1"}});
        on_message(&ctx, &closed);
        lock(&core.rooms).join(ws, &Caller::test(link, "c1"));
        end_call(&core, link, &ctx.clients, "c1");
        assert_eq!(core.room_size(ws), 0);
        assert!(lock(&ctx.clients).is_empty());
        // A client that stays keeps its room.
        begin_call(&ctx.clients, "c2");
        lock(&core.rooms).join(ws, &Caller::test(link, "c2"));
        end_call(&core, link, &ctx.clients, "c2");
        assert_eq!(core.room_size(ws), 1);
        // The link goes away while a call runs.
        begin_call(&ctx.clients, "c3");
        core.remove_link(link);
        lock(&core.rooms).join(ws, &Caller::test(link, "c3"));
        end_call(&core, link, &ctx.clients, "c3");
        assert_eq!(core.room_size(ws), 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_local_link_answers_calls_and_detaches_on_drop() {
        let (core, base) = test_core("link-local");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let opts = LinkOptions { serves_net: false };
        let (mut link, ready) = LocalLink::attach(&core, rt.handle().clone(), opts);
        assert_eq!(ready["t"], "ready");
        assert_eq!(ready["protocol"], 1);
        assert_eq!(ready["features"], plain_features());
        let id = link.id();
        assert!(core.has_link(id));
        let client = json!({"id": "c1", "via": "direct", "local": true});
        let call = json!({"op": "call", "id": 1, "m": "fs.roots", "p": {}, "client": client});
        link.send(&call.to_string());
        link.send("not json");
        let sender = link.sender();
        assert_eq!(sender.id(), id);
        let call = json!({"op": "call", "id": "x", "m": "no.such", "client": client});
        sender.send(&call.to_string());
        let mut got = Vec::new();
        rt.block_on(async {
            for _ in 0..2 {
                let wait = std::time::Duration::from_secs(10);
                let line = tokio::time::timeout(wait, link.recv()).await.unwrap();
                let frame: Value = serde_json::from_str(&line.unwrap()).unwrap();
                got.push(frame);
            }
        });
        got.sort_by_key(|f| f["id"].is_string());
        assert_eq!(got[0]["id"], 1);
        assert_eq!(got[0]["ok"], true);
        assert_eq!(got[1]["id"], "x");
        assert_eq!(got[1]["code"], "E_NOMETHOD");
        drop(link);
        assert!(!core.has_link(id));
        // Lines after the drop are ignored.
        sender.send(&json!({"op": "engine", "hostname": "PC-9"}).to_string());
        assert_eq!(core.engine_host(), "");
        rt.shutdown_background();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn recv_ends_when_the_services_stop() {
        let (core, base) = test_core("link-stop");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let opts = LinkOptions { serves_net: true };
        let (mut link, _ready) = LocalLink::attach(&core, rt.handle().clone(), opts);
        let stopper = Arc::clone(&core);
        rt.block_on(async move {
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                stopper.stop();
            });
            let wait = std::time::Duration::from_secs(10);
            let got = tokio::time::timeout(wait, link.recv()).await.unwrap();
            assert!(got.is_none());
            assert!(link.recv().await.is_none());
        });
        let _ = std::fs::remove_dir_all(&base);
    }
}
