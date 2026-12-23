//! Proxy-adopt (spec §6.4, §6.5, D10): ptyd takes over the live terminals of a Node ptyhost and of
//! older ptyd versions without ending them. It connects as a client, imports every session with the
//! same id, `createdAt` and (for ptyd) `seq`, forwards input/resize/kill/meta upstream and relays
//! the upstream events into its own pipeline. When the upstream has no live session left, it is
//! drained: Node gets `shutdown` only when its own `status` says `live == 0` and `clients == 1`;
//! an older ptyd gets the atomic `shutdown {keepStore, ifIdle}`.
//!
//! The receiving side (`adoptedBy`) puts an older ptyd into **drain** (§6.5-2).
//! ptyd never writes, renames or deletes `ptyhost.json` while a Node host lives.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tp_ipc::{client, frame, info, proto, util};

use crate::registry::{Ctx, MetaUpdate};

/// After an unclean end, `seq` jumps this far past what was persisted (D7).
pub(crate) const SEQ_JUMP: u64 = 8 * 1024 * 1024;
const HANDSHAKE_MS: u64 = 5000;
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
const RESCAN: Duration = Duration::from_secs(60);
const FIRST_SCAN_WAIT: Duration = Duration::from_secs(20);
/// The adopter's connection may be gone this long before a draining ptyd is primary again.
const ADOPTER_GRACE_MS: u64 = 30_000;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------------------------
// Upstream connection
// ---------------------------------------------------------------------------------------------

/// What to do with the reply to a request this module sent.
enum Pending {
    /// A `kill` the user asked for (upstream sid). Its `exit` event ends the session; a refused
    /// kill or a lost connection ends it here, so it never waits for an exit that cannot come.
    Kill(String),
    /// An async caller (`adoptedBy`) waits for it.
    Async(tokio::sync::oneshot::Sender<Result<Value, String>>),
    /// `buffer` (Node) or `sub {adopt:true}` (ptyd) of this upstream sid: import the session.
    Import(String),
    /// `list` after data of an unknown sid: import the new sessions.
    List,
    /// Node drain step 1: `status` (§6.4-7).
    DrainStatus,
    /// Older-ptyd drain: `shutdown {keepStore, ifIdle}` (§6.5-5).
    DrainShutdown,
    /// Nothing to do with the reply.
    Ignore,
}

/// One upstream host: a Node ptyhost or an older ptyd.
struct UpHost {
    /// `"node"` or `"ptyd:<V>"`.
    kind: String,
    version: String,
    pid: u32,
    start: Option<String>,
    tx: mpsc::UnboundedSender<String>,
    pending: Mutex<HashMap<u64, Pending>>,
    next: AtomicU64,
    /// upstream sid → local sid
    map: Mutex<HashMap<String, String>>,
    importing: Mutex<HashSet<String>>,
    /// Every session of `ready` was asked for: only then may an empty mirror mean "drain".
    imported: AtomicBool,
    /// A `list` is in flight (data of an unknown sid asks for one at most once at a time).
    listing: AtomicBool,
    /// We closed it on purpose (drained); its end is not a crash.
    closing: AtomicBool,
}

impl UpHost {
    fn is_node(&self) -> bool {
        self.kind == "node"
    }

    fn send(&self, v: &Value) {
        let _ = self.tx.send(frame::to_line(v));
    }

    fn request(&self, mut v: Value, p: Pending) {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        lock(&self.pending).insert(id, p);
        if let Some(o) = v.as_object_mut() {
            o.insert("id".into(), Value::from(id));
        }
        self.send(&v);
    }

    /// A request awaited on the runtime.
    async fn call_async(&self, v: Value) -> Result<Value, String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.request(v, Pending::Async(tx));
        tokio::time::timeout(CALL_TIMEOUT, rx)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_else(|| Err("terminal host did not answer".into()))
    }

    /// Close our side; the reader ends when the upstream closes too.
    fn close(&self) {
        self.closing.store(true, Ordering::SeqCst);
        let _ = self.tx.send(String::new());
    }

    fn local_of(&self, up_sid: &str) -> Option<String> {
        lock(&self.map).get(up_sid).cloned()
    }
}

/// The handle a proxied session keeps in the registry (`Backend::Proxy`).
pub(crate) struct Upstream {
    host: Arc<UpHost>,
    /// The session's id on the upstream host.
    pub(crate) sid: String,
    /// The session's `uid` on an older ptyd (its folder): kept, so clients keep their `since`
    /// (R15b) and a restore after that ptyd dies writes the same folder.
    uid: Option<String>,
    /// The upstream session's ConPTY (`meta2.conpty`, see `conpty_of`): an adopted terminal
    /// keeps the ConPTY it was started on.
    pub(crate) conpty: Option<&'static str>,
}

impl Upstream {
    /// `"node"` or `"ptyd:<V>"` (the `proxied` value of Meta2 and `meta.proxyOf.kind`).
    pub(crate) fn kind(&self) -> &str {
        &self.host.kind
    }

    /// The upstream host's pid and OS start (the `holder` of a Node-proxied session folder).
    pub(crate) fn host_process(&self) -> (u32, Option<String>) {
        (self.host.pid, self.host.start.clone())
    }

    /// Forwarded without an id (order is kept by the single writer).
    pub(crate) fn input(&self, d: &str) {
        self.host
            .send(&json!({"op": "input", "sid": self.sid, "d": d}));
    }

    /// Forwarded without an id; the upstream `meta` event updates cols and rows.
    pub(crate) fn resize(&self, c: u16, r: u16) {
        self.host
            .send(&json!({"op": "resize", "sid": self.sid, "cols": c, "rows": r}));
    }

    /// Forwarded with an id (a kill the user asked for). Never blocks the caller: the upstream
    /// `exit` event ends the session; a refused kill or a lost connection ends it in the reader.
    pub(crate) fn kill(&self) -> Result<(), String> {
        if self.host.tx.is_closed() {
            return Err("terminal host connection closed".into());
        }
        let req = json!({"op": "kill", "sid": self.sid});
        self.host.request(req, Pending::Kill(self.sid.clone()));
        Ok(())
    }

    /// `meta` (title, mirrorWindowId); `mirror: Some(None)` clears the mirror.
    pub(crate) fn set_meta(&self, title: Option<&str>, mirror: Option<Option<&str>>) {
        let mut v = json!({"op": "meta", "sid": self.sid});
        if let Some(o) = v.as_object_mut() {
            if let Some(t) = title {
                o.insert("title".into(), Value::from(t));
            }
            if let Some(m) = mirror {
                o.insert("mirrorWindowId".into(), m.map_or(Value::Null, Value::from));
            }
        }
        self.host.send(&v);
    }
}

/// Every upstream this ptyd proxies.
static HOSTS: Mutex<Vec<Arc<UpHost>>> = Mutex::new(Vec::new());
/// Upstreams drained and let go (pid, start): never adopted again (their exited sessions are
/// already mirrored).
static DONE: Mutex<Vec<(u32, Option<String>)>> = Mutex::new(Vec::new());
/// Rescan within a second (an upstream that still lives dropped its connection).
static RESCAN_SOON: AtomicBool = AtomicBool::new(false);

fn known(pid: u32, start: &Option<String>) -> bool {
    lock(&HOSTS)
        .iter()
        .any(|h| h.pid == pid && &h.start == start)
        || lock(&DONE).iter().any(|(p, s)| *p == pid && s == start)
}

fn forget_host(host: &Arc<UpHost>) {
    lock(&HOSTS).retain(|h| !Arc::ptr_eq(h, host));
    lock(&DONE).push((host.pid, host.start.clone()));
}

/// `ready.host.upstreams` / `status.upstreams`: `[{kind:"node",pid,live},{kind:"ptyd",version,pid,live}]`.
pub(crate) fn upstreams_json(ctx: &Ctx) -> Value {
    let live: HashSet<String> = ctx.reg.live().into_iter().map(|l| l.sid).collect();
    let hosts: Vec<Arc<UpHost>> = lock(&HOSTS).clone();
    let list: Vec<Value> = hosts
        .iter()
        .map(|h| {
            let n = lock(&h.map).values().filter(|l| live.contains(*l)).count();
            if h.is_node() {
                json!({"kind": "node", "pid": h.pid, "live": n})
            } else {
                json!({"kind": "ptyd", "version": h.version, "pid": h.pid, "live": n})
            }
        })
        .collect();
    Value::from(list)
}

// ---------------------------------------------------------------------------------------------
// Discovery and import (adopter side)
// ---------------------------------------------------------------------------------------------

/// §6.4/§6.5: discover and import every live Node ptyhost and older ptyd, then rescan every 60 s
/// while primary. Returns after the first scan's imports (or 20 s), so the info file written
/// next lists the adopted sessions.
pub(crate) fn start(ctx: &Arc<Ctx>) {
    if ctx.opts.no_adopt {
        return;
    }
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let ctx2 = Arc::clone(ctx);
    ctx.rt.spawn(async move {
        let mut first = Some(done_tx);
        loop {
            if !draining() {
                scan_node(&ctx2).await;
                scan_older(&ctx2).await;
            }
            if let Some(tx) = first.take() {
                let _ = tx.send(());
            }
            // 60 s, or sooner when a host that still lives dropped its connection.
            let mut waited = Duration::ZERO;
            while waited < RESCAN && !RESCAN_SOON.swap(false, Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_secs(1)).await;
                waited += Duration::from_secs(1);
            }
        }
    });
    if done_rx.recv_timeout(FIRST_SCAN_WAIT).is_err() {
        ctx.log.warn("adopt: the first scan did not finish in time");
    }
}

/// Is `pid` a Node ptyhost (Windows: `node.exe` running `ptyhost.js`, as migrate.rs classifies)?
fn is_node_ptyhost(pid: u32) -> bool {
    let argv = crate::procs::command_line(pid).unwrap_or_default();
    let runs_host = argv
        .iter()
        .any(|a| a.replace('\\', "/").ends_with("ptyhost.js"));
    if !cfg!(windows) {
        return runs_host;
    }
    let image = util::process_image(pid)
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()));
    runs_host && image.as_deref() == Some("node.exe")
}

async fn scan_node(ctx: &Arc<Ctx>) {
    let file = ctx.opts.home.join("ptyhost.json");
    let Some(li) = info::read_legacy(&file) else {
        return;
    };
    if li.pid == std::process::id() || !util::pid_alive(li.pid) {
        return;
    }
    let start = util::process_start(li.pid);
    if known(li.pid, &start) || !is_node_ptyhost(li.pid) {
        return;
    }
    // The secret stays in memory and is never logged.
    let sess = match client::handshake(&li.pipe, &li.secret, 1, HANDSHAKE_MS).await {
        Ok(s) => s,
        Err(e) => {
            ctx.log.warn(&format!(
                "adopt: cannot connect to the Node terminal host {}: {}",
                li.pid,
                conn_err(&e)
            ));
            return;
        }
    };
    ctx.log.info(&format!(
        "adopt: Node terminal host {} on {}",
        li.pid, li.pipe
    ));
    let host = connect_host(
        ctx,
        sess.stream,
        "node".into(),
        li.version.clone(),
        li.pid,
        start,
    );
    import_ready(ctx, &host, &sess.ready).await;
}

async fn scan_older(ctx: &Arc<Ctx>) {
    let own = ctx.opts.version.clone();
    for (_, pi) in info::list_ptyd(&ctx.opts.data) {
        if pi.pid == std::process::id()
            || info::version_cmp(&pi.version, &own) != std::cmp::Ordering::Less
            || !util::pid_alive(pi.pid)
        {
            continue;
        }
        let start = util::process_start(pi.pid);
        if known(pi.pid, &start) {
            continue;
        }
        let sess = match client::handshake(&pi.pipe, &pi.secret, 2, HANDSHAKE_MS).await {
            Ok(s) if s.protocol >= 2 => s,
            Ok(_) => continue,
            Err(e) => {
                ctx.log.warn(&format!(
                    "adopt: cannot connect to ptyd {} ({}): {}",
                    pi.version,
                    pi.pid,
                    conn_err(&e)
                ));
                continue;
            }
        };
        ctx.log
            .info(&format!("adopt: ptyd {} ({})", pi.version, pi.pid));
        let kind = format!("ptyd:{}", pi.version);
        let host = connect_host(ctx, sess.stream, kind, pi.version.clone(), pi.pid, start);
        let req = json!({"op": "adoptedBy", "pid": std::process::id(), "version": own});
        match host.call_async(req).await {
            Ok(r) => load_released(ctx, &r),
            Err(e) => ctx.log.warn(&format!("adopt: adoptedBy failed: {e}")),
        }
        import_ready(ctx, &host, &sess.ready).await;
    }
}

fn conn_err(e: &client::ClientErr) -> String {
    match e {
        client::ClientErr::NoHost => "no host".into(),
        client::ClientErr::Auth => "authentication failed".into(),
        client::ClientErr::Timeout => "timed out".into(),
        client::ClientErr::Closed => "closed".into(),
        client::ClientErr::Io(s) => s.clone(),
    }
}

/// Start the writer and reader of an upstream connection.
fn connect_host(
    ctx: &Arc<Ctx>,
    stream: tp_ipc::pipe::Stream,
    kind: String,
    version: String,
    pid: u32,
    start: Option<String>,
) -> Arc<UpHost> {
    let (rd, mut wr) = tokio::io::split(stream);
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let host = Arc::new(UpHost {
        kind,
        version,
        pid,
        start,
        tx,
        pending: Mutex::new(HashMap::new()),
        next: AtomicU64::new(1),
        map: Mutex::new(HashMap::new()),
        importing: Mutex::new(HashSet::new()),
        imported: AtomicBool::new(false),
        listing: AtomicBool::new(false),
        closing: AtomicBool::new(false),
    });
    lock(&HOSTS).push(Arc::clone(&host));
    ctx.rt.spawn(async move {
        while let Some(line) = rx.recv().await {
            if line.is_empty() || wr.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
        let _ = wr.shutdown().await;
    });
    let ctx2 = Arc::clone(ctx);
    let host2 = Arc::clone(&host);
    ctx.rt.spawn(async move {
        let mut reader = BufReader::new(rd);
        while let Ok(Some(line)) = frame::read_line(&mut reader, frame::LINE_CAP).await {
            let line = frame::scrub_lone_surrogates(&line).into_owned();
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                on_message(&ctx2, &host2, &v);
            }
        }
        on_lost(&ctx2, &host2).await;
    });
    host
}

/// Import `ready.sessions` (one request per session) and wait for the imports to finish.
async fn import_ready(ctx: &Arc<Ctx>, host: &Arc<UpHost>, ready: &Value) {
    if let Some(n) = ready.get("nextId").and_then(Value::as_u64) {
        ctx.reg.next_id(n);
    }
    let sessions = ready
        .get("sessions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for s in &sessions {
        request_import(host, s);
    }
    host.imported.store(true, Ordering::SeqCst);
    for _ in 0..500 {
        if lock(&host.importing).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    maybe_drain(ctx, host);
}

/// Ask for a session's catch-up: Node `buffer`; ptyd `sub {adopt:true}` for live sessions
/// (dormant and exited ones were released and are loaded from their folders).
fn request_import(host: &Arc<UpHost>, s: &Value) {
    let Some(sid) = s.get("id").and_then(Value::as_str).map(str::to_string) else {
        return;
    };
    if host.local_of(&sid).is_some() || !lock(&host.importing).insert(sid.clone()) {
        return;
    }
    if host.is_node() {
        host.request(json!({"op": "buffer", "sid": sid}), Pending::Import(sid));
        return;
    }
    let live = s.get("exited").and_then(Value::as_bool) == Some(false)
        && s.get("dormant").is_none_or(Value::is_null);
    if live {
        host.request(
            json!({"op": "sub", "sid": sid, "adopt": true}),
            Pending::Import(sid),
        );
    } else {
        lock(&host.importing).remove(&sid);
    }
}

/// A uid names a folder: exactly 32 lowercase hex characters, nothing else (neither an upstream
/// nor a meta.json on disk may point ptyd at another path).
fn valid_uid(uid: &str) -> bool {
    uid.len() == 32 && uid.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The `uid` (folder) a proxied session keeps (§6.4-3, §6.5-3). A session of an older ptyd keeps
/// its upstream `uid`. A Node-held folder seen before (after a ptyd crash or upgrade) is reused,
/// and its `seq` continues past the D7 jump. Returns `(uid, stored seq)`.
pub(crate) fn reusable(ctx: &Ctx, up: &Upstream, created_at: u64) -> Option<(String, u64)> {
    if !up.host.is_node() {
        return up.uid.clone().filter(|u| valid_uid(u)).map(|u| (u, 0));
    }
    let (pid, start) = up.host_process();
    let entries = std::fs::read_dir(ctx.opts.data.join("sessions")).ok()?;
    entries.flatten().find_map(|e| {
        let text = std::fs::read_to_string(e.path().join("meta.json")).ok()?;
        let m: Value = serde_json::from_str(&text).ok()?;
        let proxy = m.get("proxyOf")?;
        let holder = m.get("holder")?;
        let same = proxy.get("kind").and_then(Value::as_str) == Some(up.kind())
            && proxy.get("sid").and_then(Value::as_str) == Some(up.sid.as_str())
            && holder.get("pid").and_then(Value::as_u64) == Some(u64::from(pid))
            && holder.get("pidStart").and_then(Value::as_str) == start.as_deref()
            && m.get("createdAt").and_then(Value::as_u64) == Some(created_at);
        if !same {
            return None;
        }
        let uid = m
            .get("uid")
            .and_then(Value::as_str)
            .filter(|u| valid_uid(u))?;
        if e.file_name().to_string_lossy() != uid {
            return None;
        }
        Some((
            uid.to_string(),
            m.get("seq").and_then(Value::as_u64).unwrap_or(0),
        ))
    })
}

/// The `seq` of an imported Node session: the buffer's UTF-8 length, or for a re-adoption the
/// stored seq plus the jump plus the buffer (the buffer is appended after the jump).
pub(crate) fn import_seq(stored: Option<u64>, buffer: &str) -> u64 {
    let len = buffer.len() as u64;
    match stored {
        Some(s) => s.saturating_add(SEQ_JUMP).saturating_add(len),
        None => len,
    }
}

fn import_reply(ctx: &Arc<Ctx>, host: &Arc<UpHost>, up_sid: &str, r: &Value) {
    let Some(session) = r.get("session") else {
        return;
    };
    let m: proto::Meta1 = match serde_json::from_value(session.clone()) {
        Ok(m) => m,
        Err(e) => {
            ctx.log.warn(&format!("adopt: bad session {up_sid}: {e}"));
            return;
        }
    };
    let uid = session
        .get("uid")
        .and_then(Value::as_str)
        .filter(|u| valid_uid(u));
    let up = Upstream {
        host: Arc::clone(host),
        sid: up_sid.to_string(),
        uid: if host.is_node() {
            None
        } else {
            uid.map(str::to_string)
        },
        conpty: conpty_of(host.is_node(), session, cfg!(windows)),
    };
    let local = if host.is_node() {
        let buffer = r.get("buffer").and_then(Value::as_str).unwrap_or("");
        let created = session
            .get("createdAt")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let stored = reusable(ctx, &up, created).map(|(_, seq)| seq);
        let seq = import_seq(stored, buffer);
        ctx.reg.insert_proxied(ctx, m, up, buffer, None, seq)
    } else {
        let d = r.get("d").and_then(Value::as_str).unwrap_or("");
        let seq = r
            .get("seq")
            .and_then(Value::as_u64)
            .unwrap_or(d.len() as u64);
        let snap: Option<proto::Snapshot> = r
            .get("snapshot")
            .and_then(|s| serde_json::from_value(s.clone()).ok());
        ctx.reg.insert_proxied(ctx, m, up, d, snap.as_ref(), seq)
    };
    ctx.log
        .info(&format!("adopt: {} {up_sid} → {local}", host.kind));
    lock(&host.map).insert(up_sid.to_string(), local);
}

/// The ConPTY of an imported session, reported as `conpty` like a local one. An older ptyd's
/// `"bundled"` / `"inbox"` is kept (`null`: unknown). A ptyd from before that key (2.0.0 builds
/// without the bundled ConPTY) could only use the ConPTY built into Windows: `"inbox"`. The Node
/// host does not report it: unknown.
fn conpty_of(node: bool, session: &Value, windows: bool) -> Option<&'static str> {
    if node {
        return None;
    }
    match session.get("conpty").map(Value::as_str) {
        None => windows.then_some("inbox"),
        Some(Some("bundled")) => Some("bundled"),
        Some(Some("inbox")) => Some("inbox"),
        Some(_) => None,
    }
}

/// The `released` dormant and exited sessions of an older ptyd: load them from their folders.
fn load_released(ctx: &Arc<Ctx>, r: &Value) {
    let released: HashSet<&str> = r
        .get("released")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if released.is_empty() {
        return;
    }
    for (id, meta) in session_metas(&ctx.opts.data) {
        if released.contains(id.as_str()) && ctx.reg.meta(&id).is_none() {
            match serde_json::from_value(meta) {
                Ok(m) => ctx.reg.insert_loaded(m),
                Err(e) => ctx.log.warn(&format!("adopt: cannot load {id}: {e}")),
            }
        }
    }
}

/// `(id, meta.json)` of every readable session folder.
fn session_metas(data: &Path) -> Vec<(String, Value)> {
    let Ok(entries) = std::fs::read_dir(data.join("sessions")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let text = std::fs::read_to_string(e.path().join("meta.json")).ok()?;
            let v: Value = serde_json::from_str(&text).ok()?;
            // The uid names the folder it was read from, and nothing else (no path from a file).
            let uid = v
                .get("uid")
                .and_then(Value::as_str)
                .filter(|u| valid_uid(u))?;
            if e.file_name().to_string_lossy() != uid {
                return None;
            }
            let id = v.get("id").and_then(Value::as_str)?.to_string();
            Some((id, v))
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Relay (upstream → ptyd)
// ---------------------------------------------------------------------------------------------

fn on_message(ctx: &Arc<Ctx>, host: &Arc<UpHost>, v: &Value) {
    match v.get("t").and_then(Value::as_str) {
        Some("res") => on_reply(ctx, host, v),
        Some("evt") => on_event(ctx, host, v),
        _ => {}
    }
}

fn on_reply(ctx: &Arc<Ctx>, host: &Arc<UpHost>, v: &Value) {
    let Some(id) = v.get("id").and_then(Value::as_u64) else {
        return;
    };
    let Some(p) = lock(&host.pending).remove(&id) else {
        return;
    };
    let ok = v.get("ok").and_then(Value::as_bool) == Some(true);
    let r = v.get("r").cloned().unwrap_or(Value::Null);
    let e = v
        .get("e")
        .and_then(Value::as_str)
        .unwrap_or("terminal host error")
        .to_string();
    match p {
        Pending::Kill(up_sid) => {
            if !ok {
                ctx.log
                    .warn(&format!("adopt: {} refused kill {up_sid}: {e}", host.kind));
                end_killed(ctx, host, &up_sid);
            }
        }
        Pending::Async(tx) => {
            let _ = tx.send(if ok { Ok(r) } else { Err(e) });
        }
        Pending::Import(sid) => {
            if ok {
                import_reply(ctx, host, &sid, &r);
            }
            lock(&host.importing).remove(&sid);
            maybe_drain(ctx, host);
        }
        Pending::List => {
            host.listing.store(false, Ordering::SeqCst);
            for s in r
                .get("sessions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                request_import(host, &s);
            }
        }
        Pending::DrainStatus => drain_node(ctx, host, ok, &r),
        Pending::DrainShutdown => {
            if ok {
                ctx.log
                    .info(&format!("adopt: ptyd {} drained and stopped", host.version));
                host.close();
                forget_host(host);
                load_left_behind(ctx, host);
            } else {
                // `pty host is busy`: try again later.
                let ctx2 = Arc::clone(ctx);
                let host2 = Arc::clone(host);
                ctx.rt.spawn(async move {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    maybe_drain(&ctx2, &host2);
                });
            }
        }
        Pending::Ignore => {}
    }
}

/// The local id of an upstream sid, or None while it is being imported (its data is in the
/// catch-up, by I2) or unknown (then the sessions are listed again and imported).
fn routed(host: &Arc<UpHost>, up_sid: &str) -> Option<String> {
    if let Some(l) = host.local_of(up_sid) {
        return Some(l);
    }
    if !lock(&host.importing).contains(up_sid) {
        if host.is_node() {
            if !host.listing.swap(true, Ordering::SeqCst) {
                host.request(json!({"op": "list"}), Pending::List);
            }
        } else {
            let s = json!({"id": up_sid, "exited": false, "dormant": null});
            request_import(host, &s);
        }
    }
    None
}

fn on_event(ctx: &Arc<Ctx>, host: &Arc<UpHost>, v: &Value) {
    let Some(up_sid) = v.get("sid").and_then(Value::as_str) else {
        return;
    };
    let ev = v.get("ev").and_then(Value::as_str).unwrap_or("");
    if ev == "removed" {
        let removed = lock(&host.map).remove(up_sid);
        if let Some(local) = removed {
            // A Node-proxied session's folder is ours; an older ptyd's folder is its own.
            ctx.reg.remove(&local, host.is_node());
        }
        maybe_drain(ctx, host);
        return;
    }
    let Some(local) = routed(host, up_sid) else {
        return;
    };
    match ev {
        "data" => {
            if let Some(d) = v.get("d").and_then(Value::as_str) {
                ctx.reg.push_output(&local, d.as_bytes());
            }
        }
        "exit" => {
            // node-pty reports a Windows exit code unsigned (3221225786): keep its 32 bits.
            let code = v
                .get("exitCode")
                .and_then(Value::as_i64)
                .and_then(proto::exit_code_of);
            let signal = v
                .get("signal")
                .and_then(Value::as_i64)
                .and_then(|c| i32::try_from(c).ok());
            ctx.reg.mark_exited(&local, code, signal, "exit");
            maybe_drain(ctx, host);
        }
        "pid" => {
            if let Some(pid) = v
                .get("pid")
                .and_then(Value::as_u64)
                .and_then(|p| u32::try_from(p).ok())
            {
                ctx.reg.update_meta(
                    &local,
                    MetaUpdate {
                        pid: Some(pid),
                        ..MetaUpdate::default()
                    },
                );
            }
        }
        "meta" => {
            if let Some(s) = v.get("session") {
                ctx.reg.update_meta(&local, meta_update_of(s));
            }
        }
        _ => {}
    }
}

/// The fields an upstream `meta` event may change.
fn meta_update_of(s: &Value) -> MetaUpdate {
    let dim = |k: &str| {
        s.get(k)
            .and_then(Value::as_u64)
            .and_then(|n| u16::try_from(n).ok())
    };
    MetaUpdate {
        title: s.get("title").and_then(Value::as_str).map(str::to_string),
        cols: dim("cols"),
        rows: dim("rows"),
        pid: s
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|p| u32::try_from(p).ok()),
        mirror_window_id: s
            .get("mirrorWindowId")
            .map(|m| m.as_str().map(str::to_string)),
        ..MetaUpdate::default()
    }
}

/// Does ptyd's mirror show no live session of this upstream (every import done)?
fn mirror_idle(ctx: &Ctx, host: &UpHost) -> bool {
    if !host.imported.load(Ordering::SeqCst) || !lock(&host.importing).is_empty() {
        return false;
    }
    let live: HashSet<String> = ctx.reg.live().into_iter().map(|l| l.sid).collect();
    let mapped: Vec<String> = lock(&host.map).values().cloned().collect();
    !mapped.iter().any(|l| live.contains(l))
}

/// When the mirror shows no live session of this upstream, drain it.
fn maybe_drain(ctx: &Arc<Ctx>, host: &Arc<UpHost>) {
    if host.closing.load(Ordering::SeqCst) || !mirror_idle(ctx, host) {
        return;
    }
    if host.is_node() {
        host.request(json!({"op": "status"}), Pending::DrainStatus);
    } else {
        host.request(
            json!({"op": "shutdown", "keepStore": true, "ifIdle": true}),
            Pending::DrainShutdown,
        );
    }
}

/// Node drain (§6.4-7): `shutdown` only if Node's own status says nothing runs and we are its
/// only client (a `shutdown` kills every live Node session); otherwise disconnect and let it idle
/// out. Either way the legacy face can take over once Node is gone.
fn drain_node(ctx: &Arc<Ctx>, host: &Arc<UpHost>, ok: bool, r: &Value) {
    // The mirror may have changed while `status` was in flight (an import, a new session).
    if host.closing.load(Ordering::SeqCst) || !mirror_idle(ctx, host) {
        return;
    }
    let live = r.get("live").and_then(Value::as_u64);
    let clients = r.get("clients").and_then(Value::as_u64);
    if ok && live == Some(0) && clients == Some(1) {
        ctx.log.info(&format!(
            "adopt: Node terminal host {} has no terminals left; stopping it",
            host.pid
        ));
        host.request(json!({"op": "shutdown"}), Pending::Ignore);
    } else if ok && live.is_some_and(|n| n > 0) {
        // Node still runs terminals the mirror does not show as live: a missed import, a spawn by
        // a reverted old agent, or a kill whose `exit` is still on its way. Stay connected (the
        // exit still has to arrive) and import whatever is new; never abandon a live terminal.
        if !host.listing.swap(true, Ordering::SeqCst) {
            host.request(json!({"op": "list"}), Pending::List);
        }
        return;
    } else {
        ctx.log.info(&format!(
            "adopt: leaving the Node terminal host {} to idle out",
            host.pid
        ));
    }
    host.close();
    forget_host(host);
}

/// The upstream connection ended. Drained on purpose → nothing. Otherwise retry for 2 s; if the
/// host process is gone, its live sessions become dormant (`crash`) and are auto-restored
/// (§6.4-6). If it still lives but cannot be reached, its sessions leave the registry (their
/// folders stay) and the next rescan adopts them again with the same uid.
async fn on_lost(ctx: &Arc<Ctx>, host: &Arc<UpHost>) {
    let pending: Vec<Pending> = lock(&host.pending).drain().map(|(_, p)| p).collect();
    for p in pending {
        match p {
            Pending::Async(tx) => {
                let _ = tx.send(Err("terminal host connection closed".to_string()));
            }
            Pending::Kill(up_sid) => end_killed(ctx, host, &up_sid),
            _ => {}
        }
    }
    if host.closing.load(Ordering::SeqCst) {
        return;
    }
    lock(&HOSTS).retain(|h| !Arc::ptr_eq(h, host));
    let mut gone = false;
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if !util::pid_alive(host.pid) || util::process_start(host.pid) != host.start {
            gone = true;
            break;
        }
    }
    let live: HashSet<String> = ctx.reg.live().into_iter().map(|l| l.sid).collect();
    let mapped: Vec<String> = lock(&host.map).drain().map(|(_, l)| l).collect();
    // Killed sessions still waiting for their `exit`: it cannot come any more. (On a session that
    // already ended this is a no-op.)
    for l in mapped.iter().filter(|l| !live.contains(*l)) {
        ctx.reg.mark_exited(l, None, None, "killed");
    }
    if gone {
        ctx.log.warn(&format!(
            "adopt: {} {} is gone; its terminals are dormant",
            host.kind, host.pid
        ));
        let mut dormant = Vec::new();
        for l in mapped.into_iter().filter(|l| live.contains(l)) {
            ctx.reg.mark_exited(&l, None, None, "crash");
            dormant.push(l);
        }
        crate::dormant::schedule_auto_restore(ctx, dormant);
    } else {
        ctx.log.warn(&format!(
            "adopt: lost {} {}; adopting it again",
            host.kind, host.pid
        ));
        for l in mapped.into_iter().filter(|l| live.contains(l)) {
            ctx.reg.remove(&l, false);
        }
        RESCAN_SOON.store(true, Ordering::SeqCst);
    }
}

/// A forwarded kill that cannot produce an `exit` (refused, or the connection is gone): end the
/// session here, so it does not wait for ever.
fn end_killed(ctx: &Arc<Ctx>, host: &Arc<UpHost>, up_sid: &str) {
    if let Some(local) = host.local_of(up_sid) {
        ctx.reg.mark_exited(&local, None, None, "killed");
    }
}

/// After an older ptyd stopped at the end of its drain (§6.5-5): once its process is gone, load
/// the session folders it held that ended while it drained (they stay visible and removable).
fn load_left_behind(ctx: &Arc<Ctx>, host: &Arc<UpHost>) {
    let ctx2 = Arc::clone(ctx);
    let (pid, start) = (host.pid, host.start.clone());
    ctx.rt.spawn(async move {
        for _ in 0..50 {
            if !util::pid_alive(pid) || util::process_start(pid) != start {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        for (id, meta) in session_metas(&ctx2.opts.data) {
            let holder = meta
                .get("holder")
                .and_then(|h| h.get("pid"))
                .and_then(Value::as_u64);
            let exited = meta.get("exited").and_then(Value::as_bool) == Some(true);
            if holder != Some(u64::from(pid)) || !exited || ctx2.reg.meta(&id).is_some() {
                continue;
            }
            match serde_json::from_value(meta) {
                Ok(m) => ctx2.reg.insert_loaded(m),
                Err(e) => ctx2.log.warn(&format!("adopt: cannot load {id}: {e}")),
            }
        }
    });
}

// ---------------------------------------------------------------------------------------------
// Drain (receiver side, §6.5-2)
// ---------------------------------------------------------------------------------------------

struct Drain {
    adopter_pid: u32,
    adopter_start: Option<String>,
}

static DRAIN: Mutex<Option<Drain>> = Mutex::new(None);
static WATCHDOG: AtomicBool = AtomicBool::new(false);

/// Is this ptyd draining (adopted by a newer one)? Then it refuses `spawn`, and auto-restore,
/// GC, the adopt scan, the heartbeat and the legacy face are off.
pub(crate) fn draining() -> bool {
    lock(&DRAIN).is_some()
}

/// `adoptedBy {pid, version}`: enter drain, release the legacy face, and unload the dormant and
/// exited sessions, whose sids are returned (`{released}`); their folders are the adopter's now.
pub(crate) fn on_adopted_by(ctx: &Arc<Ctx>, pid: u32, version: &str) -> Vec<String> {
    *lock(&DRAIN) = Some(Drain {
        adopter_pid: pid,
        adopter_start: util::process_start(pid),
    });
    ctx.log.info(&format!(
        "adopt: adopted by ptyd {version} ({pid}); draining"
    ));
    crate::legacy::release(ctx);
    let live: HashSet<String> = ctx.reg.live().into_iter().map(|l| l.sid).collect();
    let mut released = Vec::new();
    for (id, _) in session_metas(&ctx.opts.data) {
        if !live.contains(&id) && ctx.reg.meta(&id).is_some() {
            ctx.reg.remove(&id, false);
            released.push(id);
        }
    }
    start_watchdog(ctx);
    released
}

/// Leave drain when the adopter has been gone for 30 s (a newer ptyd that crashed, or a rollback):
/// a host that refuses every new terminal must not stay behind (R7).
fn start_watchdog(ctx: &Arc<Ctx>) {
    if WATCHDOG.swap(true, Ordering::SeqCst) {
        return;
    }
    let ctx2 = Arc::clone(ctx);
    let spawned = std::thread::Builder::new()
        .name("tp-ptyd-drain".into())
        .spawn(move || {
            let mut gone_since: Option<u64> = None;
            loop {
                std::thread::sleep(Duration::from_secs(2));
                let adopter = lock(&DRAIN)
                    .as_ref()
                    .map(|d| (d.adopter_pid, d.adopter_start.clone()));
                let Some((pid, start)) = adopter else {
                    gone_since = None;
                    continue;
                };
                let alive = util::pid_alive(pid) && util::process_start(pid) == start;
                if alive {
                    gone_since = None;
                    continue;
                }
                let now = util::now_ms();
                let since = *gone_since.get_or_insert(now);
                if now.saturating_sub(since) >= ADOPTER_GRACE_MS {
                    *lock(&DRAIN) = None;
                    gone_since = None;
                    ctx2.log
                        .warn("adopt: the adopting ptyd is gone; leaving drain (primary again)");
                }
            }
        });
    if spawned.is_err() {
        WATCHDOG.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seq_continuity() {
        assert_eq!(import_seq(None, "héllo"), 6);
        assert_eq!(import_seq(Some(1000), "abc"), 1000 + SEQ_JUMP + 3);
    }

    #[test]
    fn meta_event_update() {
        let s = json!({"id": "p1", "title": "T", "cols": 100, "rows": 30, "pid": 7, "mirrorWindowId": null});
        let u = meta_update_of(&s);
        assert_eq!(u.title.as_deref(), Some("T"));
        assert_eq!(u.cols, Some(100));
        assert_eq!(u.rows, Some(30));
        assert_eq!(u.pid, Some(7));
        assert_eq!(u.mirror_window_id, Some(None));
        let u = meta_update_of(&json!({"cols": 70000}));
        assert_eq!(u.cols, None);
        assert_eq!(u.mirror_window_id, None);
    }

    fn fake_host(kind: &str) -> (Arc<UpHost>, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let host = Arc::new(UpHost {
            kind: kind.into(),
            version: "1.9.0".into(),
            pid: 1,
            start: None,
            tx,
            pending: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            map: Mutex::new(HashMap::new()),
            importing: Mutex::new(HashSet::new()),
            imported: AtomicBool::new(false),
            listing: AtomicBool::new(false),
            closing: AtomicBool::new(false),
        });
        (host, rx)
    }

    /// The drop-before-buffer-reply filter: data of a sid whose import is in flight is dropped
    /// (it is in the buffer, by I2); after the reply it is routed; an unknown sid triggers `list`.
    #[test]
    fn drop_before_buffer_reply_and_id_remap() {
        let (host, mut rx) = fake_host("node");
        request_import(&host, &json!({"id": "p3", "exited": false}));
        let sent: Value = serde_json::from_str(rx.try_recv().unwrap().trim()).unwrap();
        assert_eq!(sent["op"], "buffer");
        assert_eq!(sent["sid"], "p3");
        // Scripted events: data before the reply is dropped without a re-list.
        assert_eq!(routed(&host, "p3"), None);
        assert!(rx.try_recv().is_err(), "no list while importing");
        // The reply maps p3 → a fresh local id (collision on adopt).
        lock(&host.importing).remove("p3");
        lock(&host.map).insert("p3".into(), "p12".into());
        assert_eq!(routed(&host, "p3").as_deref(), Some("p12"));
        // An unknown sid's data → list again, once while that list is in flight.
        assert_eq!(routed(&host, "p9"), None);
        let sent: Value = serde_json::from_str(rx.try_recv().unwrap().trim()).unwrap();
        assert_eq!(sent["op"], "list");
        assert_eq!(routed(&host, "p9"), None);
        assert!(rx.try_recv().is_err(), "one list at a time");
        // A second import request of a mapped sid is ignored.
        request_import(&host, &json!({"id": "p3"}));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn ptyd_import_requests_sub_adopt_for_live_sessions_only() {
        let (host, mut rx) = fake_host("ptyd:1.9.0");
        request_import(
            &host,
            &json!({"id": "p1", "exited": false, "dormant": null}),
        );
        let sent: Value = serde_json::from_str(rx.try_recv().unwrap().trim()).unwrap();
        assert_eq!(sent["op"], "sub");
        assert_eq!(sent["adopt"], true);
        request_import(
            &host,
            &json!({"id": "p2", "exited": true, "dormant": {"reason": "restart"}}),
        );
        assert!(rx.try_recv().is_err());
        assert!(!lock(&host.importing).contains("p2"));
    }

    #[test]
    fn upstream_forwarding_shapes() {
        let (host, mut rx) = fake_host("node");
        let up = Upstream {
            host: Arc::clone(&host),
            sid: "p4".into(),
            uid: None,
            conpty: None,
        };
        up.input("ls\r");
        up.resize(80, 24);
        up.set_meta(Some("T"), Some(None));
        let lines: Vec<Value> = (0..3)
            .map(|_| serde_json::from_str(rx.try_recv().unwrap().trim()).unwrap())
            .collect();
        assert_eq!(lines[0], json!({"op": "input", "sid": "p4", "d": "ls\r"}));
        assert_eq!(
            lines[1],
            json!({"op": "resize", "sid": "p4", "cols": 80, "rows": 24})
        );
        assert_eq!(
            lines[2],
            json!({"op": "meta", "sid": "p4", "title": "T", "mirrorWindowId": null})
        );
        assert!(
            lines.iter().all(|l| l.get("id").is_none()),
            "no id: no reply"
        );
        assert_eq!(up.kind(), "node");
        assert_eq!(up.host_process(), (1, None));
        // kill carries an id (its refusal must end the session) and never blocks.
        assert!(up.kill().is_ok());
        let kill: Value = serde_json::from_str(rx.try_recv().unwrap().trim()).unwrap();
        assert_eq!(kill["op"], "kill");
        assert!(kill["id"].is_u64());
        assert!(
            matches!(lock(&host.pending).get(&kill["id"].as_u64().unwrap()), Some(Pending::Kill(s)) if s == "p4")
        );
        drop(rx);
        assert!(up.kill().is_err(), "connection gone");
    }

    /// Adopted terminals keep their ConPTY: a 2.0.0 ptyd without the key ran Windows' own.
    #[test]
    fn adopted_sessions_report_their_conpty() {
        let bundled = json!({"id": "p1", "conpty": "bundled"});
        assert_eq!(conpty_of(false, &bundled, true), Some("bundled"));
        let inbox = json!({"id": "p1", "conpty": "inbox"});
        assert_eq!(conpty_of(false, &inbox, true), Some("inbox"));
        let older = json!({"id": "p1"});
        assert_eq!(conpty_of(false, &older, true), Some("inbox"));
        assert_eq!(
            conpty_of(false, &older, false),
            None,
            "no ConPTY off Windows"
        );
        let unknown = json!({"id": "p1", "conpty": null});
        assert_eq!(conpty_of(false, &unknown, true), None);
        let odd = json!({"id": "p1", "conpty": "other"});
        assert_eq!(conpty_of(false, &odd, true), None);
        assert_eq!(conpty_of(true, &older, true), None, "Node does not say");
    }

    #[test]
    fn uids_are_folder_names_only() {
        assert!(valid_uid("0123456789abcdef0123456789abcdef"));
        assert!(!valid_uid("0123456789ABCDEF0123456789abcdef"));
        assert!(!valid_uid("../../../../etc/passwd0000000000"));
        assert!(!valid_uid("0123456789abcdef"));
        let (host, _rx) = fake_host("ptyd:1.9.0");
        let up = Upstream {
            host,
            sid: "p1".into(),
            uid: Some("0123456789abcdef0123456789abcdef".into()),
            conpty: None,
        };
        assert_eq!(
            up.uid.clone().filter(|u| valid_uid(u)).as_deref(),
            Some("0123456789abcdef0123456789abcdef")
        );
        let bad = Upstream {
            uid: Some("..\\x".into()),
            ..up
        };
        assert_eq!(bad.uid.filter(|u| valid_uid(u)), None);
    }
}
