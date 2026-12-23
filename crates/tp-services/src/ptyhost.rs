//! The one connection from the services to the terminal host (PROTOCOL.md §7.1 v1, §10.18 v2).
//!
//! **Ensure** (at start and when a connection is lost for good): the highest live
//! termpocket-ptyd whose version is at least the bundled one is used; otherwise the bundled one
//! is launched outside every job (ptylaunch.rs) and polled for up to 30 s. When ptyd cannot run
//! (launch error, exit code 1, no ready, or 3 unexpected disconnects within 10 minutes), the
//! Node ptyhost of the bundled engine is used instead, over pipe v1 (D3). A lost connection is
//! retried with a 250 ms → 5 s backoff; after 30 s the ensure runs again. While no host is
//! connected every `pty.*` call fails with E_PTYHOST.
//!
//! The connection: requests carry an id and complete through a callback that runs on the reader
//! task, before the next line of the host is handled (so a reply and the events behind it keep
//! their order); `send` writes a request without an id, in order. Events go to ptysess.rs.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, RecvTimeoutError};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tokio::io::{AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
use tokio::runtime::Handle;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tp_ipc::client::{handshake, ClientErr, Session};
use tp_ipc::frame::{read_line, scrub_lone_surrogates, LINE_CAP};
use tp_ipc::info::{list_ptyd, read_legacy, version_cmp, PtydInfo};
use tp_ipc::pipe::Stream;

use crate::error::SvcError;
use crate::ptylaunch::{launch_child, launch_detached, Launched};
use crate::svccore::{Core, LogFn};
use crate::util::{display, lock, read_json, same_path};

/// The E_PTYHOST text (PROTOCOL.md §10.17).
pub const RECONNECTING: &str = "terminal host is reconnecting; try again in a moment";
/// A connect (handshake included) may take this long.
const CONNECT_MS: u64 = 3000;
/// A launched host must be ready within this time.
const LAUNCH_WAIT: Duration = Duration::from_secs(20);
/// A launched ptyd writes its info file only after its first adoption scan, which may take up to
/// 20 s (ptyd adopt.rs `FIRST_SCAN_WAIT`, an upgrade that adopts the running older ptyd): wait
/// longer than that, or a slow adoption falls back to the Node host.
const PTYD_LAUNCH_WAIT: Duration = Duration::from_secs(30);
/// The poll steps while a launched host starts (the last one repeats).
const POLL_STEPS_MS: [u64; 4] = [100, 200, 400, 500];
/// Reconnect backoff.
const BACKOFF_MIN: Duration = Duration::from_millis(250);
const BACKOFF_MAX: Duration = Duration::from_secs(5);
/// Reconnecting this long without success runs the ensure again.
const RECONNECT_FOR: Duration = Duration::from_secs(30);
/// This many unexpected disconnects within [`LOSS_WINDOW`] switch to the Node host.
const MAX_LOSSES: usize = 3;
const LOSS_WINDOW: Duration = Duration::from_secs(600);
/// With no host at all, the ensure runs again after this time.
const RETRY_NONE: Duration = Duration::from_secs(30);
/// The Node host keeps this many bytes per terminal (as the engine always did).
const NODE_SCROLLBACK: &str = "262144";
/// `end_all_terminals` waits this long for each host to answer `shutdown` and to exit.
const END_WAIT: Duration = Duration::from_secs(5);

/// How the services find or start their terminal host ([`crate::Services::set_ptyd`]).
#[derive(Clone, Debug)]
pub struct PtydConfig {
    /// The staged `termpocket-ptyd(.exe)`; `None` when staging failed (a live ptyd is still
    /// used, nothing is launched).
    pub exe: Option<PathBuf>,
    /// The bundled ptyd version (`2.0.0`).
    pub version: String,
    /// `<config>`: the Node host's `ptyhost.json` lives there.
    pub config_dir: PathBuf,
    /// `(node(.exe), agent/src/ptyhost.js)` of the staged engine: the fallback (D3).
    pub node_fallback: Option<(PathBuf, PathBuf)>,
    /// Start hosts as plain child processes (tp-svc with `TERMPOCKET_PTYD_SPAWN=child`, for
    /// tests that clean up after themselves). The app leaves it false.
    pub plain_child: bool,
}

/// What the tray shows about the terminals.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PtyStatus {
    /// "ptyd", "node" (the fallback) or "none".
    pub mode: &'static str,
    pub version: String,
    /// Running terminals.
    pub live: usize,
    /// Terminals that ended with a reboot and wait to be restarted.
    pub dormant: usize,
}

/// What `end_all_terminals` needs (it runs without the services).
pub struct EndCfg {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub log: Option<LogFn>,
}

/// Why a request to the host failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HostErr {
    /// No connection (or it was lost before the answer).
    Gone,
    /// The host did not answer in time.
    Timeout,
    /// The host answered with an error (its text, e.g. `no such session: p3`).
    Failed(String),
}

impl HostErr {
    /// The error a `pty.*` call returns.
    pub(crate) fn svc(&self) -> SvcError {
        match self {
            HostErr::Gone => SvcError::new("E_PTYHOST", RECONNECTING),
            HostErr::Timeout => SvcError::new("E_TIMEOUT", "the terminal host did not answer"),
            HostErr::Failed(e) => SvcError::new("E_PTY", e.clone()),
        }
    }
}

/// A host answer.
pub(crate) type Reply = Result<Value, HostErr>;
/// Runs on the reader task when the answer arrives (no lock held).
pub(crate) type Pending = Box<dyn FnOnce(&Arc<Core>, Reply) + Send>;
/// Runs on the reader task with the answer, before a blocking [`HostLink::call`] returns.
pub(crate) type Hook = Box<dyn FnOnce(&Arc<Core>, &Reply) + Send>;

/// The terminal host as the services see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Status {
    /// "ptyd", "node" or "none".
    pub(crate) mode: &'static str,
    pub(crate) version: String,
    pub(crate) pid: u64,
    pub(crate) started_at: u64,
}

impl Default for Status {
    fn default() -> Status {
        Status {
            mode: "none",
            version: String::new(),
            pid: 0,
            started_at: 0,
        }
    }
}

struct Conn {
    gen: u64,
    tx: UnboundedSender<String>,
    next_id: u64,
    pending: HashMap<u64, Pending>,
}

#[derive(Default)]
struct LinkState {
    conn: Option<Conn>,
    status: Status,
    gen: u64,
    /// The ensure task runs (set_ptyd was called).
    started: bool,
    /// Wakes the ensure task when the connection is lost.
    wake: Option<UnboundedSender<u64>>,
    /// The last `{"t":"features"}` line sent to the engines.
    announced: String,
    /// The host sends program titles and takes `resetTitle` (feature `ptyTitle`).
    titles: bool,
}

/// The connection to the terminal host. Its lock is a leaf: nothing else is locked while it is
/// held, and callbacks run after it is released.
#[derive(Default)]
pub(crate) struct HostLink {
    state: Mutex<LinkState>,
}

impl HostLink {
    /// A host is connected.
    pub(crate) fn is_up(&self) -> bool {
        lock(&self.state).conn.is_some()
    }

    pub(crate) fn status(&self) -> Status {
        lock(&self.state).status.clone()
    }

    /// The host is termpocket-ptyd (pipe v2): the engine advertises `pty2`. It stays set while a
    /// lost ptyd connection is being restored.
    pub(crate) fn pty2(&self) -> bool {
        lock(&self.state).status.mode == "ptyd"
    }

    /// The host has program titles (PROTOCOL §10.17): the engine advertises `ptyTitle`. Like
    /// [`HostLink::pty2`] it stays set while a lost connection is being restored.
    pub(crate) fn titles(&self) -> bool {
        lock(&self.state).titles
    }

    pub(crate) fn set_titles(&self, on: bool) {
        lock(&self.state).titles = on;
    }

    /// A new connection; returns its generation.
    pub(crate) fn connect(&self, tx: UnboundedSender<String>, status: Status) -> u64 {
        let mut st = lock(&self.state);
        st.gen += 1;
        let gen = st.gen;
        let conn = Conn {
            gen,
            tx,
            next_id: 1,
            pending: HashMap::new(),
        };
        st.conn = Some(conn);
        st.status = status;
        st.titles = false;
        gen
    }

    /// No host at all.
    fn set_none(&self) {
        let mut st = lock(&self.state);
        st.status = Status::default();
        st.titles = false;
    }

    /// `line` differs from the last one announced (and is now the last one).
    pub(crate) fn mark_announced(&self, line: &str) -> bool {
        let mut st = lock(&self.state);
        if st.announced == line {
            return false;
        }
        st.announced = line.to_string();
        true
    }

    /// Generation `gen` is the current connection.
    fn is_current(&self, gen: u64) -> bool {
        let st = lock(&self.state);
        st.conn.as_ref().is_some_and(|c| c.gen == gen)
    }

    /// Ends connection `gen`: its waiting callbacks and the ensure task's wake-up.
    fn drop_conn(&self, gen: u64) -> Option<(Vec<Pending>, Option<UnboundedSender<u64>>)> {
        let mut st = lock(&self.state);
        if !st.conn.as_ref().is_some_and(|c| c.gen == gen) {
            return None;
        }
        let conn = st.conn.take()?;
        let pending = conn.pending.into_values().collect();
        Some((pending, st.wake.clone()))
    }

    fn take_pending(&self, gen: u64, id: u64) -> Option<Pending> {
        let mut st = lock(&self.state);
        let conn = st.conn.as_mut().filter(|c| c.gen == gen)?;
        conn.pending.remove(&id)
    }

    /// Writes `{…args, "op"}` without an id (no answer), after everything written before.
    pub(crate) fn send(&self, op: &str, args: Map<String, Value>) -> Result<(), HostErr> {
        let mut args = args;
        args.insert("op".to_string(), Value::from(op));
        let line = frame_line(args);
        let st = lock(&self.state);
        let Some(conn) = st.conn.as_ref() else {
            return Err(HostErr::Gone);
        };
        conn.tx.send(line).map_err(|_| HostErr::Gone)
    }

    /// Writes `{…args, "id", "op"}`; `cb` runs with the answer, or with [`HostErr::Gone`] when
    /// the connection is lost first. Without a connection `cb` comes back unrun (see [`ask`]).
    pub(crate) fn request_with(
        &self,
        op: &str,
        args: Map<String, Value>,
        cb: Pending,
    ) -> Result<(), Pending> {
        let mut st = lock(&self.state);
        let Some(conn) = st.conn.as_mut() else {
            return Err(cb);
        };
        let id = conn.next_id;
        conn.next_id += 1;
        let mut args = args;
        args.insert("id".to_string(), Value::from(id));
        args.insert("op".to_string(), Value::from(op));
        if conn.tx.send(frame_line(args)).is_err() {
            return Err(cb);
        }
        conn.pending.insert(id, cb);
        Ok(())
    }

    /// A request that blocks until the answer (never call it on the runtime's workers). `hook`
    /// runs on the reader task with the answer, before any later event of the host is handled.
    pub(crate) fn call(
        &self,
        op: &str,
        args: Map<String, Value>,
        timeout: Duration,
        hook: Option<Hook>,
    ) -> Reply {
        let (tx, rx) = sync_channel::<Reply>(1);
        let cb: Pending = Box::new(move |core: &Arc<Core>, reply: Reply| {
            if let Some(hook) = hook {
                hook(core, &reply);
            }
            let _ = tx.send(reply);
        });
        if self.request_with(op, args, cb).is_err() {
            return Err(HostErr::Gone);
        }
        match rx.recv_timeout(timeout) {
            Ok(reply) => reply,
            Err(RecvTimeoutError::Timeout) => Err(HostErr::Timeout),
            Err(RecvTimeoutError::Disconnected) => Err(HostErr::Gone),
        }
    }
}

/// [`HostLink::request_with`] whose callback always runs: at once with [`HostErr::Gone`] when
/// there is no connection. Never call it while holding `core.pty`.
pub(crate) fn ask(core: &Arc<Core>, op: &str, args: Map<String, Value>, cb: Pending) {
    if let Err(cb) = core.host.request_with(op, args, cb) {
        cb(core, Err(HostErr::Gone));
    }
}

/// One JSON line for the host.
fn frame_line(map: Map<String, Value>) -> String {
    tp_ipc::frame::to_line(&Value::Object(map))
}

/// An argument map from a JSON object literal.
pub(crate) fn args(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

// ---- the connection's tasks ----------------------------------------------------------------

/// Writes the lines of the connection in order.
async fn write_task(mut writer: WriteHalf<Stream>, mut rx: UnboundedReceiver<String>) {
    while let Some(line) = rx.recv().await {
        if writer.write_all(line.as_bytes()).await.is_err() {
            return;
        }
        if writer.flush().await.is_err() {
            return;
        }
    }
    let _ = writer.shutdown().await;
}

/// Reads the host's lines until the connection ends: answers complete their requests, events go
/// to ptysess.rs.
async fn pump(core: Arc<Core>, gen: u64, reader: ReadHalf<Stream>) {
    let mut reader = BufReader::new(reader);
    loop {
        if !core.host.is_current(gen) {
            break;
        }
        let line = match read_line(&mut reader, LINE_CAP).await {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(e) => {
                core.log(&format!("terminals: reading from the host failed: {e}"));
                break;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let text = scrub_lone_surrogates(&line);
        let Ok(msg) = serde_json::from_str::<Value>(&text) else {
            core.log("terminals: the terminal host sent a malformed line");
            break;
        };
        on_line(&core, gen, &msg);
    }
    lost(&core, gen);
}

/// One line of connection `gen`.
pub(crate) fn on_line(core: &Arc<Core>, gen: u64, msg: &Value) {
    match msg.get("t").and_then(Value::as_str) {
        Some("res") => on_res(core, gen, msg),
        Some("evt") => crate::ptysess::on_host_event(core, msg),
        _ => {}
    }
}

fn on_res(core: &Arc<Core>, gen: u64, msg: &Value) {
    let Some(id) = msg.get("id").and_then(Value::as_u64) else {
        return;
    };
    let Some(cb) = core.host.take_pending(gen, id) else {
        return;
    };
    let reply = if msg.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(msg.get("r").cloned().unwrap_or(Value::Null))
    } else {
        let e = msg.get("e").and_then(Value::as_str);
        let e = e.unwrap_or("the terminal host refused the request");
        Err(HostErr::Failed(e.to_string()))
    };
    cb(core, reply);
}

/// Connection `gen` ended: its requests fail, the sessions learn it, the ensure task wakes.
pub(crate) fn lost(core: &Arc<Core>, gen: u64) {
    let Some((pending, wake)) = core.host.drop_conn(gen) else {
        return;
    };
    for cb in pending {
        cb(core, Err(HostErr::Gone));
    }
    crate::ptysess::on_host_lost(core);
    if !core.is_stopping() {
        core.log("terminals: the connection to the terminal host was lost");
    }
    if let Some(wake) = wake {
        let _ = wake.send(gen);
    }
}

// ---- ensure ----------------------------------------------------------------------------------

/// Starts the ensure task on the services' runtime. Fails when it runs already.
pub(crate) fn start(core: &Arc<Core>, handle: &Handle, cfg: PtydConfig) -> Result<(), String> {
    let (tx, rx) = unbounded_channel::<u64>();
    {
        let mut st = lock(&core.host.state);
        if st.started {
            return Err("the terminal host is already configured".to_string());
        }
        st.started = true;
        st.wake = Some(tx);
    }
    let sup = Supervisor {
        cfg,
        wake: rx,
        losses: Vec::new(),
        fallback: false,
        target: None,
        connected: false,
    };
    handle.spawn(sup.run(Arc::downgrade(core)));
    Ok(())
}

/// What the ensure does with the live ptyds (highest first) and the bundled version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Choice {
    /// Use this one (its version is at least the bundled one, or nothing can be launched).
    Connect(PtydInfo),
    /// Launch the bundled ptyd.
    Launch,
    /// No ptyd: use the fallback.
    Nothing,
}

/// §6.3 steps 1–3: the highest live version H ≥ V is used; otherwise V is launched when it
/// can be; otherwise any live one is better than none.
pub(crate) fn choose(live: &[PtydInfo], version: &str, can_launch: bool) -> Choice {
    if let Some(h) = live.first() {
        if at_least(&h.version, version) || !can_launch {
            return Choice::Connect(h.clone());
        }
    }
    if can_launch {
        return Choice::Launch;
    }
    Choice::Nothing
}

/// After a failed connect to a chosen ptyd: launching on the same name is never tried when the
/// pipe belongs to someone else (EAUTH) or the host is alive but does not answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Next {
    Stop,
    Launch,
}

pub(crate) fn after_connect_error(e: &ClientErr) -> Next {
    match e {
        ClientErr::Auth | ClientErr::Timeout => Next::Stop,
        ClientErr::NoHost | ClientErr::Closed | ClientErr::Io(_) => Next::Launch,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ptyd,
    Node,
}

/// The host the services were connected to (reconnects go there first).
struct Target {
    kind: Kind,
    pipe: String,
    secret: String,
    version: String,
}

struct Supervisor {
    cfg: PtydConfig,
    wake: UnboundedReceiver<u64>,
    /// When ptyd connections were lost (the last 10 minutes).
    losses: Vec<Instant>,
    /// ptyd failed: the Node host is used from now on.
    fallback: bool,
    target: Option<Target>,
    /// A connection was handed to the services since the last loss.
    connected: bool,
}

/// The services, unless they stopped.
fn alive(weak: &Weak<Core>) -> Option<Arc<Core>> {
    weak.upgrade().filter(|core| !core.is_stopping())
}

/// Sleeps `d`; false when the services stopped meanwhile.
async fn nap(core: &Core, d: Duration) -> bool {
    tokio::time::sleep(d).await;
    !core.is_stopping()
}

fn unavailable(why: &str) -> String {
    format!("ptyd: unavailable ({why}); using the Node terminal host")
}

impl Supervisor {
    async fn run(mut self, weak: Weak<Core>) {
        loop {
            let Some(core) = alive(&weak) else {
                return;
            };
            if core.host.is_up() {
                drop(core);
                if self.wake.recv().await.is_none() {
                    return;
                }
                continue;
            }
            while self.wake.try_recv().is_ok() {}
            if self.connected {
                self.connected = false;
                let ptyd = self.target.as_ref().is_some_and(|t| t.kind == Kind::Ptyd);
                if ptyd {
                    self.losses.push(Instant::now());
                }
            }
            if self.target.is_some() {
                self.recover(&core).await;
            } else {
                self.ensure(&core).await;
            }
        }
    }

    /// Reconnects to the last host (250 ms → 5 s) for 30 s, then lets the ensure run again.
    async fn recover(&mut self, core: &Arc<Core>) {
        self.losses.retain(|at| at.elapsed() < LOSS_WINDOW);
        if self.losses.len() >= MAX_LOSSES {
            self.losses.clear();
            core.log(&unavailable("it disconnected 3 times within 10 minutes"));
            self.fallback = true;
            self.target = None;
            return;
        }
        let started = Instant::now();
        let mut delay = BACKOFF_MIN;
        while started.elapsed() < RECONNECT_FOR {
            if !nap(core, delay).await {
                return;
            }
            if self.reconnect(core).await {
                return;
            }
            delay = (delay * 2).min(BACKOFF_MAX);
        }
        core.log("terminals: the terminal host did not come back within 30 s");
        self.target = None;
    }

    /// One attempt to reach the last host again.
    async fn reconnect(&mut self, core: &Arc<Core>) -> bool {
        let Some(t) = &self.target else {
            return false;
        };
        let (kind, pipe, secret) = (t.kind, t.pipe.clone(), t.secret.clone());
        let version = t.version.clone();
        let want = if kind == Kind::Ptyd { 2 } else { 1 };
        match handshake(&pipe, &secret, want, CONNECT_MS).await {
            Ok(session) => {
                self.attach(core, session, kind, &version);
                true
            }
            Err(_) => false,
        }
    }

    /// ptyd (unless it failed before), else the Node host, else nothing for 30 s.
    async fn ensure(&mut self, core: &Arc<Core>) {
        if !self.fallback {
            match self.ensure_ptyd(core).await {
                Ok(()) => return,
                Err(why) => {
                    // Quitting: no Node host is started behind the app's back.
                    if core.is_stopping() {
                        return;
                    }
                    core.log(&unavailable(&why));
                    self.fallback = true;
                }
            }
        }
        if let Err(why) = self.ensure_node(core).await {
            let line = format!("terminals: no terminal host ({why}); retrying in 30 s");
            core.log(&line);
            core.host.set_none();
            crate::pipe::announce(core);
            // The next round tries ptyd again: maybe it can start now.
            self.fallback = false;
            nap(core, RETRY_NONE).await;
        }
    }

    async fn ensure_ptyd(&mut self, core: &Arc<Core>) -> Result<(), String> {
        let live = live_ptyds(&core.data_dir);
        let can_launch = self.cfg.exe.is_some();
        match choose(&live, &self.cfg.version, can_launch) {
            Choice::Connect(info) => match self.connect_ptyd(core, &info).await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    let why = connect_failure(&info.pipe, &e);
                    core.log(&format!("ptyd: {why}"));
                    if after_connect_error(&e) == Next::Stop || !can_launch {
                        return Err(why);
                    }
                }
            },
            Choice::Launch => {}
            Choice::Nothing => return Err("no termpocket-ptyd to start".to_string()),
        }
        self.launch_ptyd(core).await
    }

    async fn connect_ptyd(&mut self, core: &Arc<Core>, info: &PtydInfo) -> Result<(), ClientErr> {
        let session = handshake(&info.pipe, &info.secret, 2, CONNECT_MS).await?;
        self.attach(core, session, Kind::Ptyd, &info.version);
        self.target = Some(Target {
            kind: Kind::Ptyd,
            pipe: info.pipe.clone(),
            secret: info.secret.clone(),
            version: info.version.clone(),
        });
        Ok(())
    }

    /// Launches the bundled ptyd and polls for its info file and a connect (§6.3 step 3).
    async fn launch_ptyd(&mut self, core: &Arc<Core>) -> Result<(), String> {
        let Some(exe) = self.cfg.exe.clone() else {
            return Err("no termpocket-ptyd to start".to_string());
        };
        let child = self.cfg.plain_child;
        let launched = Self::launch(child, core, exe, ptyd_args(core), "ptyd").await?;
        let deadline = Instant::now() + PTYD_LAUNCH_WAIT;
        let mut step = 0;
        loop {
            let delay = POLL_STEPS_MS.get(step).copied().unwrap_or(500);
            step += 1;
            if !nap(core, Duration::from_millis(delay)).await {
                return Err("the services are stopping".to_string());
            }
            // Exit code 3: another instance holds the lock (it is still starting): keep polling.
            match launched.exit.code() {
                Some(3) | None => {}
                Some(code) => return Err(format!("it exited with code {code}")),
            }
            let wanted = self.cfg.version.clone();
            let mut live = live_ptyds(&core.data_dir).into_iter();
            if let Some(info) = live.find(|i| at_least(&i.version, &wanted)) {
                match self.connect_ptyd(core, &info).await {
                    Ok(()) => return Ok(()),
                    Err(ClientErr::Auth) => {
                        return Err(connect_failure(&info.pipe, &ClientErr::Auth));
                    }
                    Err(_) => {}
                }
            }
            if Instant::now() >= deadline {
                return Err("it was not ready within 30 s".to_string());
            }
        }
    }

    /// §6.7: a live Node host (`ptyhost.json`), else the engine's one, launched.
    async fn ensure_node(&mut self, core: &Arc<Core>) -> Result<(), String> {
        if self.connect_node(core).await {
            return Ok(());
        }
        let Some((node, script)) = self.cfg.node_fallback.clone() else {
            return Err("no Node terminal host to start".to_string());
        };
        let config = display(&self.cfg.config_dir);
        let mut args = vec![display(&script), "--pipe".to_string()];
        args.push(tp_ipc::names::node_legacy_pipe(&config));
        args.extend(["--home".to_string(), config]);
        args.extend(["--scrollback".to_string(), NODE_SCROLLBACK.to_string()]);
        if let Some(n) = next_id(&core.data_dir) {
            args.extend(["--first-id".to_string(), n.to_string()]);
        }
        let what = "the Node terminal host";
        let launched = Self::launch(self.cfg.plain_child, core, node, args, what).await?;
        let deadline = Instant::now() + LAUNCH_WAIT;
        let mut step = 0;
        loop {
            let delay = POLL_STEPS_MS.get(step).copied().unwrap_or(500);
            step += 1;
            if !nap(core, Duration::from_millis(delay)).await {
                return Err("the services are stopping".to_string());
            }
            if let Some(code) = launched.exit.code() {
                return Err(format!("{what} exited with code {code}"));
            }
            if self.connect_node(core).await {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(format!("{what} was not ready within 20 s"));
            }
        }
    }

    /// Connects (v1) to the Node host `ptyhost.json` names, when its pid lives.
    async fn connect_node(&mut self, core: &Arc<Core>) -> bool {
        let Some(info) = read_legacy(&self.cfg.config_dir.join("ptyhost.json")) else {
            return false;
        };
        if info.pid == 0 || !tp_ipc::util::pid_alive(info.pid) {
            return false;
        }
        let session = match handshake(&info.pipe, &info.secret, 1, CONNECT_MS).await {
            Ok(session) => session,
            Err(e) => {
                let why = connect_failure(&info.pipe, &e);
                core.log(&format!("terminals: Node terminal host: {why}"));
                return false;
            }
        };
        let version = session.ready.get("version").and_then(Value::as_str);
        let version = version.unwrap_or_default().to_string();
        self.attach(core, session, Kind::Node, &version);
        self.target = Some(Target {
            kind: Kind::Node,
            pipe: info.pipe,
            secret: info.secret,
            version,
        });
        true
    }

    /// Starts `exe args` (off the runtime's workers: WMI and PowerShell take a while); `child`:
    /// as a plain child process.
    async fn launch(
        child: bool,
        core: &Core,
        exe: PathBuf,
        args: Vec<String>,
        what: &str,
    ) -> Result<Launched, String> {
        if core.is_stopping() {
            return Err("the services are stopping".to_string());
        }
        let cwd = home_dir();
        let job = tokio::task::spawn_blocking(move || {
            if child {
                launch_child(&exe, &args, &cwd)
            } else {
                launch_detached(&exe, &args, &cwd)
            }
        });
        let launched = match job.await {
            Ok(Ok(launched)) => launched,
            Ok(Err(e)) => return Err(format!("could not start {what}: {e}")),
            Err(e) => return Err(format!("could not start {what}: {e}")),
        };
        let line = format!(
            "{what}: launched via {} pid {} (inJob {}, same session {})",
            launched.method, launched.pid, launched.in_job, launched.same_session
        );
        core.log(&line);
        Ok(launched)
    }

    /// Takes over an authenticated connection: tasks, sessions, policy, features.
    fn attach(&mut self, core: &Arc<Core>, session: Session, kind: Kind, version: &str) {
        let v2 = kind == Kind::Ptyd && session.protocol >= 2;
        let ready = session.ready;
        let (reader, writer) = tokio::io::split(session.stream);
        let (tx, rx) = unbounded_channel::<String>();
        let pid = ready.get("pid").and_then(Value::as_u64).unwrap_or(0);
        let started_at = ready.get("startedAt").and_then(Value::as_u64);
        let mode = if kind == Kind::Ptyd { "ptyd" } else { "node" };
        let status = Status {
            mode,
            version: version.to_string(),
            pid,
            started_at: started_at.unwrap_or(0),
        };
        let gen = core.host.connect(tx, status);
        // ptyd says so in its features; the Node host when asked (ptysess::ask_titles).
        let features = ready.pointer("/host/features").and_then(Value::as_array);
        let titled = features.is_some_and(|f| f.iter().any(|x| x == "ptyTitle"));
        core.host.set_titles(v2 && titled);
        self.connected = true;
        tokio::spawn(write_task(writer, rx));
        crate::ptysess::on_host_ready(core, v2, &ready);
        if v2 {
            let history = config_flag(core, "terminalHistoryOnDisk");
            let policy = args(json!({"historyOnDisk": history}));
            let _ = core.host.send("policy", policy);
        }
        tokio::spawn(pump(Arc::clone(core), gen, reader));
        crate::pipe::announce(core);
        let protocol = if v2 { 2 } else { 1 };
        let line = format!("terminals: {mode} {version} pid {pid} (pipe v{protocol})");
        core.log(&line);
    }
}

/// `--home <config> --data <data> --log-dir <data>/logs`, plus the config.json opt-outs.
fn ptyd_args(core: &Core) -> Vec<String> {
    let data = display(&core.data_dir);
    let logs = display(&core.data_dir.join("logs"));
    let mut out = vec!["--home".to_string(), display(&core.config_dir)];
    out.extend(["--data".to_string(), data]);
    out.extend(["--log-dir".to_string(), logs]);
    if !config_flag(core, "terminalCwdProbe") {
        out.push("--no-cwd-probe".to_string());
    }
    if !config_flag(core, "terminalHistoryOnDisk") {
        out.push("--no-history".to_string());
    }
    out
}

/// A boolean key of config.json: true unless it is `false`.
pub(crate) fn config_flag(core: &Core, key: &str) -> bool {
    let config = read_json(&core.config_dir.join("config.json"));
    let value = config.as_ref().and_then(|c| c.get(key));
    value.and_then(Value::as_bool) != Some(false)
}

/// A string key of config.json, when it is a non-empty string.
pub(crate) fn config_text(core: &Core, key: &str) -> Option<String> {
    let config = read_json(&core.config_dir.join("config.json"))?;
    let text = config.get(key).and_then(Value::as_str)?.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// `nextId` of `<data>/ptyd/state.json`, so the Node host never reuses a ptyd id.
fn next_id(data_dir: &Path) -> Option<u64> {
    let state = read_json(&data_dir.join("ptyd").join("state.json"))?;
    state.get("nextId").and_then(Value::as_u64)
}

/// The user's home folder (a launched host starts there), else the temp folder.
pub(crate) fn home_dir() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    match std::env::var_os(var) {
        Some(home) if !home.is_empty() => PathBuf::from(home),
        _ => std::env::temp_dir(),
    }
}

fn at_least(version: &str, wanted: &str) -> bool {
    version_cmp(version, wanted) != Ordering::Less
}

fn connect_failure(pipe: &str, e: &ClientErr) -> String {
    match e {
        ClientErr::Auth => format!("{pipe} is owned by someone else"),
        ClientErr::Timeout => format!("{pipe} does not answer"),
        other => format!("could not connect to {pipe}: {other}"),
    }
}

/// The ptyd info files whose process runs (and runs the exe they name), highest first.
pub(crate) fn live_ptyds(data_dir: &Path) -> Vec<PtydInfo> {
    let all = list_ptyd(data_dir).into_iter().map(|(_, info)| info);
    all.filter(ptyd_alive).collect()
}

/// Its pid lives and (when the image can be read) runs the exe the file names.
fn ptyd_alive(info: &PtydInfo) -> bool {
    if info.pid == 0 || !tp_ipc::util::pid_alive(info.pid) {
        return false;
    }
    match tp_ipc::util::process_image(info.pid) {
        Some(image) => {
            let named = PathBuf::from(&info.exe);
            same_path(dunce::simplified(&image), dunce::simplified(&named))
        }
        None => true,
    }
}

// ---- end all terminals -----------------------------------------------------------------------

/// §6.10: every live ptyd (highest first) and a live Node host get `shutdown`; then every
/// session folder whose holder is gone is deleted. Runs on its own thread with its own runtime.
pub(crate) fn end_all(cfg: &EndCfg) -> Result<String, String> {
    let config_dir = cfg.config_dir.clone();
    let data_dir = cfg.data_dir.clone();
    let log = cfg.log.clone();
    let worker = std::thread::Builder::new()
        .name("tp-end-terminals".to_string())
        .spawn(move || end_all_now(&config_dir, &data_dir, log.as_ref()));
    let worker = match worker {
        Ok(worker) => worker,
        Err(e) => return Err(format!("could not end the terminals: {e}")),
    };
    match worker.join() {
        Ok(result) => result,
        Err(_) => Err("could not end the terminals".to_string()),
    }
}

fn end_all_now(config_dir: &Path, data_dir: &Path, log: Option<&LogFn>) -> Result<String, String> {
    let say = |line: &str| {
        if let Some(log) = log {
            log(&format!("terminals: {line}"));
        }
    };
    let built = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let rt = match built {
        Ok(rt) => rt,
        Err(e) => return Err(format!("could not end the terminals: {e}")),
    };
    let mut stopped = Vec::new();
    for info in live_ptyds(data_dir) {
        let ended = rt.block_on(shutdown_host(&info.pipe, &info.secret, 2));
        match ended {
            Ok(()) => {
                say(&format!("ended ptyd {} (pid {})", info.version, info.pid));
                stopped.push(info.pid);
            }
            Err(e) => say(&format!("could not end ptyd {}: {e}", info.version)),
        }
    }
    if let Some(info) = read_legacy(&config_dir.join("ptyhost.json")) {
        let node = info.pid != 0 && !stopped.contains(&info.pid) && is_node(info.pid);
        if node {
            match rt.block_on(shutdown_host(&info.pipe, &info.secret, 1)) {
                Ok(()) => {
                    say(&format!("ended the Node terminal host (pid {})", info.pid));
                    stopped.push(info.pid);
                }
                Err(e) => say(&format!("could not end the Node terminal host: {e}")),
            }
        }
    }
    wait_gone(&stopped);
    let removed = remove_orphan_sessions(data_dir);
    if removed > 0 {
        let line = format!("removed {removed} saved terminal(s) of hosts that are gone");
        say(&line);
    }
    if stopped.is_empty() {
        return Ok("none".to_string());
    }
    Ok("stopped".to_string())
}

/// A live process whose image is node(.exe).
fn is_node(pid: u32) -> bool {
    if !tp_ipc::util::pid_alive(pid) {
        return false;
    }
    let Some(image) = tp_ipc::util::process_image(pid) else {
        return false;
    };
    let stem = image.file_stem().map(|s| s.to_string_lossy());
    stem.is_some_and(|s| s.eq_ignore_ascii_case("node"))
}

/// Connects, sends `shutdown` and waits for its answer (or the end of the connection).
async fn shutdown_host(pipe: &str, secret: &str, want: u8) -> Result<(), String> {
    let session = match handshake(pipe, secret, want, CONNECT_MS).await {
        Ok(session) => session,
        Err(e) => return Err(connect_failure(pipe, &e)),
    };
    let (reader, mut writer) = tokio::io::split(session.stream);
    let line = "{\"op\":\"shutdown\",\"id\":1}\n";
    if let Err(e) = writer.write_all(line.as_bytes()).await {
        return Err(e.to_string());
    }
    let _ = writer.flush().await;
    let mut reader = BufReader::new(reader);
    let answer = async {
        loop {
            match read_line(&mut reader, LINE_CAP).await {
                Ok(Some(line)) if is_answer(&line) => return,
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => return,
            }
        }
    };
    let _ = tokio::time::timeout(END_WAIT, answer).await;
    Ok(())
}

/// The answer to request 1.
fn is_answer(line: &str) -> bool {
    let text = scrub_lone_surrogates(line);
    let Ok(msg) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    msg.get("t").and_then(Value::as_str) == Some("res") && msg.get("id") == Some(&json!(1))
}

/// Waits (at most 5 s) for the stopped hosts to exit, so their session folders are free.
fn wait_gone(pids: &[u32]) {
    let end = Instant::now() + END_WAIT;
    while Instant::now() < end {
        if !pids.iter().any(|pid| tp_ipc::util::pid_alive(*pid)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Deletes `<data>/sessions/*` whose `meta.json` names no live holder; returns how many.
fn remove_orphan_sessions(data_dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(data_dir.join("sessions")) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        if holder_alive(&dir) {
            continue;
        }
        if std::fs::remove_dir_all(&dir).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// `meta.json`'s `holder.pid` is a live process.
fn holder_alive(dir: &Path) -> bool {
    let Some(meta) = read_json(&dir.join("meta.json")) else {
        return false;
    };
    let pid = meta.get("holder").and_then(|h| h.get("pid"));
    let pid = pid.and_then(Value::as_u64);
    let pid = pid.and_then(|p| u32::try_from(p).ok());
    pid.is_some_and(|p| p != 0 && tp_ipc::util::pid_alive(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(version: &str, pid: u32) -> PtydInfo {
        PtydInfo {
            pid,
            pipe: format!(r"\\.\pipe\termpocket-ptyd-test-{version}"),
            secret: "s".to_string(),
            started_at: 1,
            version: version.to_string(),
            protocol: 2,
            exe: "termpocket-ptyd".to_string(),
            data_dir: "data".to_string(),
            boot_id: "w1".to_string(),
        }
    }

    fn connect_to(version: &str, pid: u32) -> Choice {
        Choice::Connect(info(version, pid))
    }

    #[test]
    fn the_chooser_takes_the_highest_at_least_ours() {
        let newer = vec![info("2.1.0", 10), info("2.0.0", 11)];
        assert_eq!(choose(&newer, "2.0.0", true), connect_to("2.1.0", 10));
        let same = vec![info("2.0.0", 11)];
        assert_eq!(choose(&same, "2.0.0", true), connect_to("2.0.0", 11));
        // An older one only when nothing can be launched.
        let older = vec![info("1.9.0", 12)];
        assert_eq!(choose(&older, "2.0.0", true), Choice::Launch);
        assert_eq!(choose(&older, "2.0.0", false), connect_to("1.9.0", 12));
        assert_eq!(choose(&[], "2.0.0", true), Choice::Launch);
        assert_eq!(choose(&[], "2.0.0", false), Choice::Nothing);
        let numeric = vec![info("2.10.0", 13)];
        assert_eq!(choose(&numeric, "2.9.0", true), connect_to("2.10.0", 13));
    }

    #[test]
    fn eauth_stops_the_ensure() {
        assert_eq!(after_connect_error(&ClientErr::Auth), Next::Stop);
        assert_eq!(after_connect_error(&ClientErr::Timeout), Next::Stop);
        assert_eq!(after_connect_error(&ClientErr::NoHost), Next::Launch);
        assert_eq!(after_connect_error(&ClientErr::Closed), Next::Launch);
        let io = ClientErr::Io("x".to_string());
        assert_eq!(after_connect_error(&io), Next::Launch);
        let why = connect_failure("p", &ClientErr::Auth);
        assert_eq!(why, "p is owned by someone else");
    }

    fn catch() -> (Pending, std::sync::mpsc::Receiver<Reply>) {
        let (done, got) = std::sync::mpsc::channel::<Reply>();
        let cb: Pending = Box::new(move |_: &Arc<Core>, r: Reply| {
            let _ = done.send(r);
        });
        (cb, got)
    }

    #[test]
    fn requests_complete_through_their_callback() {
        let (core, base) = crate::svccore::test_core("ptyhost-req");
        assert_eq!(core.host.send("x", Map::new()), Err(HostErr::Gone));
        let (cb, got) = catch();
        ask(&core, "list", Map::new(), cb);
        assert_eq!(got.try_recv().unwrap(), Err(HostErr::Gone));
        let (tx, mut rx) = unbounded_channel::<String>();
        let gen = core.host.connect(tx, Status::default());
        let input = args(json!({"sid": "p1", "d": "x"}));
        core.host.send("input", input).unwrap();
        let line: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(line, json!({"op": "input", "sid": "p1", "d": "x"}));
        let (cb, got) = catch();
        let buffer = args(json!({"sid": "p1"}));
        assert!(core.host.request_with("buffer", buffer, cb).is_ok());
        let line: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(line["op"], "buffer");
        let id = line["id"].as_u64().unwrap();
        let res = json!({"t": "res", "id": id, "ok": false, "e": "no such session: p1"});
        on_line(&core, gen, &res);
        let failed = HostErr::Failed("no such session: p1".to_string());
        assert_eq!(failed.svc().code, "E_PTY");
        assert_eq!(got.try_recv().unwrap(), Err(failed));
        // A lost connection fails what still waits.
        let (cb, got) = catch();
        let buffer = args(json!({"sid": "p2"}));
        assert!(core.host.request_with("buffer", buffer, cb).is_ok());
        lost(&core, gen);
        assert_eq!(got.try_recv().unwrap(), Err(HostErr::Gone));
        assert!(!core.host.is_up());
        assert_eq!(HostErr::Gone.svc().code, "E_PTYHOST");
        assert_eq!(HostErr::Gone.svc().message, RECONNECTING);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn orphan_session_folders_go() {
        let name = format!("tp-svc-orphans-{}", std::process::id());
        let base = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&base);
        let sessions = base.join("sessions");
        let mine = sessions.join("a".repeat(32));
        let gone = sessions.join("b".repeat(32));
        let bare = sessions.join("c".repeat(32));
        for dir in [&mine, &gone, &bare] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let me = json!({"v": 1, "holder": {"pid": std::process::id()}}).to_string();
        std::fs::write(mine.join("meta.json"), me).unwrap();
        let dead = json!({"v": 1, "holder": {"pid": 0}}).to_string();
        std::fs::write(gone.join("meta.json"), dead).unwrap();
        assert_eq!(remove_orphan_sessions(&base), 2);
        assert!(mine.exists());
        assert!(!gone.exists());
        assert!(!bare.exists());
        let cfg = EndCfg {
            config_dir: base.join("config"),
            data_dir: base.clone(),
            log: None,
        };
        assert_eq!(end_all(&cfg).unwrap(), "none");
        assert!(mine.exists());
        let _ = std::fs::remove_dir_all(&base);
    }
}
