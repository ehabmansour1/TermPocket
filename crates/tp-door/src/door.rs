//! The door (m67 §2.3, §2.6, §4.4, §5): its runtime, the API the host calls, task supervision,
//! and the M6 orchestration of the parts it runs on behalf of the Node engine that delegated
//! them over the door pipe (doorpipe.rs): `relay` (relay client, sync transport, relay admin)
//! and `helper` (the windows helper and the system, screen and input methods, M6b). Serve mode
//! (M7, the door is the front door) is managed.rs; this file starts it and routes the API to it.

use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde_json::{json, Value};
use tokio::runtime::Runtime;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::helper::{DryRun, Helper};
use crate::input::{self, Client, Input};
use crate::jsonfile::{self, OValue};
use crate::lines;
use crate::log::Log;
use crate::managed::{self, Serve, ServeSetup};
use crate::relay::{RelayClient, RelayEnv, RelayOpen, RelaySink, Timings};
use crate::relayadmin::{self, FirstState, RelayHost};
use crate::relaycfg::{self, RelayCfg};
use crate::relaysplice;
use crate::screen::{self, Screen};
use crate::syncnet::SyncNet;
use crate::system::{self, PidsFn, System};
use crate::tls::{self, WsClient};
use crate::util::{lock, panic_message};

/// One managed line (D10), compact JSON without the newline; never called with a lock held.
pub type LineFn = Arc<dyn Fn(&str) + Send + Sync>;
/// One formatted log line (D22).
pub type LogFn = tp_services::LogFn;

/// How to start the door.
pub struct DoorConfig {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    /// The app version (display only).
    pub version: String,
    pub services: tp_services::Services,
    pub mode: DoorMode,
    /// Serve (M7): `resource_dir()/web`.
    pub web_root: Option<PathBuf>,
    /// Windows: `resource_dir()/helper` (M6b).
    pub helper_dir: Option<PathBuf>,
    /// Tests only (agent/demo).
    pub demo_dir: Option<PathBuf>,
    pub on_line: LineFn,
    pub log: LogFn,
    pub host_pid: u32,
    #[cfg(feature = "test-knobs")]
    pub knobs: Knobs,
}

/// Proxy (M6): Node is the front door and reaches the door over its pipe. Serve (M7): the door
/// is the front door.
pub enum DoorMode {
    Proxy { pipe: Option<String> },
    Serve,
}

/// Test knobs (m67 §11.6), only with the `test-knobs` feature.
#[cfg(feature = "test-knobs")]
#[derive(Debug, Clone, Default)]
pub struct Knobs {
    /// `--test`: stdin `test.clock` lines are honoured (M7).
    pub test: bool,
    /// `--test-extra-root PEM`: an extra trust anchor for a TLS test relay.
    pub extra_root: Option<PathBuf>,
    /// `--test-relay-retry-ms N`.
    pub relay_retry_ms: Option<u64>,
    /// `--test-sync-retry-ms N`.
    pub sync_retry_ms: Option<u64>,
    /// `--fake-helper`: the helper is this binary's scripted fake (`--as-fake-helper`).
    pub fake_helper: bool,
    /// `--test-helper-start-delay-ms N`: the fake helper (implied) answers its handshake this late.
    pub helper_start_delay_ms: Option<u64>,
    /// Serve: `--test-auth-timeout-ms N`.
    pub auth_timeout_ms: Option<u64>,
    /// Serve: `--test-rate-limit max,windowMs`.
    pub rate_limit: Option<(u32, u64)>,
    /// Serve: `--test-web-root DIR` (replaces `web_root`).
    pub web_root: Option<PathBuf>,
    /// Serve: `--test-vsc-call-timeout-ms N`.
    pub vsc_call_timeout_ms: Option<u64>,
    /// Serve: `--test-pair-approval-ms N`.
    pub pair_approval_ms: Option<u64>,
    /// Serve: `--test-echo` (the `/__echo` endpoint, Autobahn).
    pub test_echo: bool,
}

/// A door method's error: `{e, code?, data?}` on the wire (`code` only when `^E_[A-Z_]+$`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DoorError {
    pub code: Option<&'static str>,
    pub message: String,
    pub data: Option<Value>,
}

pub(crate) type Reply = Result<Value, DoorError>;
/// A door call under way (its order among one client's input calls is already reserved).
pub(crate) type ReplyFuture = Pin<Box<dyn Future<Output = Reply> + Send + 'static>>;

/// Who calls (the `client` Node forwards with a call, §4.7).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Caller {
    pub client: String,
    #[allow(dead_code)] // M7
    pub via: String,
    #[allow(dead_code)] // M7
    pub name: String,
    pub device: String,
    pub local: bool,
    pub device_id: String,
    pub kind: String,
}

/// The forwarded `client` object as a [`Caller`] (svcClient.js `clientInfo`).
pub(crate) fn caller_from(client: &Value) -> Caller {
    let text = |k: &str| {
        client
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let via = match client.get("via").and_then(Value::as_str) {
        Some("relay") => "relay",
        Some("tailscale") => "tailscale",
        _ => "direct",
    };
    let kind = client
        .get("kind")
        .and_then(Value::as_str)
        .filter(|k| matches!(*k, "computer" | "phone" | "browser"))
        .unwrap_or_default();
    Caller {
        client: text("id"),
        via: via.to_string(),
        name: text("name"),
        device: text("device"),
        local: client.get("local") == Some(&Value::Bool(true)),
        device_id: text("deviceId"),
        kind: kind.to_string(),
    }
}

/// `unknown method: <m>`.
pub(crate) fn unknown(m: &str) -> DoorError {
    DoorError {
        code: None,
        message: format!("unknown method: {m}"),
        data: None,
    }
}

/// Aborts the task when dropped (a supervisor that is itself aborted takes its task along).
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Runs a long-lived task and restarts it after a panic (review RC5): `ERROR [door] <name>
/// crashed: <message>; restarting`, after 1 s doubling to 30 s (reset after 60 s alive). Ends when
/// the task returns or is cancelled. Call it inside a tokio runtime.
pub(crate) fn supervise<F, Fut>(name: &'static str, log: &Log, factory: F) -> JoinHandle<()>
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let log = log.root().scope("door");
    tokio::spawn(async move {
        let mut backoff = 1000u64;
        loop {
            let started = tokio::time::Instant::now();
            let mut task = AbortOnDrop(tokio::spawn(factory()));
            let result = (&mut task.0).await;
            let e = match result {
                Ok(()) => return,
                Err(e) => e,
            };
            if !e.is_panic() {
                return;
            }
            let payload = e.into_panic();
            let why = panic_message(&*payload);
            log.error(&format!("{name} crashed: {why}; restarting"));
            if started.elapsed() >= Duration::from_secs(60) {
                backoff = 1000;
            }
            tokio::time::sleep(Duration::from_millis(backoff)).await;
            backoff = backoff.saturating_mul(2).min(30_000);
        }
    })
}

/// `config.json` as JSON (null when missing or invalid).
fn read_config(config_dir: &Path) -> Value {
    let read = jsonfile::read(&config_dir.join("config.json"));
    let doc = read.ok().flatten();
    doc.map_or(Value::Null, |d| jsonfile::to_value(&d))
}

/// The strings of a JSON array (anything else: none).
fn strings(v: Option<&Value>) -> Vec<String> {
    let Some(items) = v.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|t| t.as_str().map(String::from))
        .collect()
}

/// `config.json` `nodeFallback`: the door parts Node keeps (M6; read, never written).
fn node_fallback(config_dir: &Path) -> Vec<String> {
    let read = jsonfile::read(&config_dir.join("config.json"));
    let doc = read.ok().flatten();
    match doc.as_ref().and_then(|d| d.get("nodeFallback")) {
        Some(OValue::Arr(items)) => items
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        _ => Vec::new(),
    }
}

/// A helper-part method (`sys.* proc.* power clip.* screen.* input.*`, `door.clipFormats`).
pub(crate) fn is_helper_method(m: &str) -> bool {
    let lists = [system::METHODS, screen::METHODS, input::METHODS];
    lists.iter().any(|list| list.contains(&m))
}

/// The parts this door offers (`ready.door`), minus those `nodeFallback` keeps in Node.
fn offer(config_dir: &Path) -> Vec<String> {
    let fallback = node_fallback(config_dir);
    ["relay", "helper"]
        .iter()
        .filter(|p| !fallback.iter().any(|f| f == *p))
        .map(|p| (*p).to_string())
        .collect()
}

/// A Node engine on the door pipe.
struct NodeEntry {
    id: u64,
    out: mpsc::UnboundedSender<String>,
    /// It delegated `relay` (its last `engine` op).
    relay: bool,
    /// Its process (the `engine` op's `pid`): `proc.kill` refuses it.
    pid: Option<u32>,
}

/// The helper part (M6b): the windows helper and the methods it serves. Built with the door;
/// the helper process starts with the first call that needs it.
pub(crate) struct HelperPart {
    pub(crate) helper: Arc<Helper>,
    pub(crate) input: Arc<Input>,
    pub(crate) screen: Arc<Screen>,
    pub(crate) system: System,
}

/// What the helper part is built from.
struct HelperSetup {
    helper_dir: Option<PathBuf>,
    demo_dir: Option<PathBuf>,
    screen: screen::Settings,
    host_pid: u32,
    fake: Option<crate::helper::Launch>,
}

impl HelperPart {
    /// Inside the door runtime (the screen starts its sending task).
    fn new(
        core: &Weak<Core>,
        services: &tp_services::Services,
        setup: HelperSetup,
        log: &Log,
    ) -> HelperPart {
        let helper = match setup.fake {
            Some(launch) => fake_helper(launch, log),
            None => Helper::new(setup.helper_dir, setup.demo_dir, log.clone()),
        };
        let dry = Arc::new(DryRun::new(log));
        let input = Input::new(Arc::clone(&helper), Arc::clone(&dry), log);
        let weak = core.clone();
        let sink = move |c: &Client, meta: &Value, frame: Option<&[u8]>| {
            let core = weak.upgrade();
            core.is_some_and(|core| core.send_to_client(c, meta, frame))
        };
        let sink: screen::FrameSink = Arc::new(sink);
        let weak = core.clone();
        let backed_up = move |c: &Client| weak.upgrade().is_some_and(|core| core.is_backed_up(c));
        let backed_up: screen::BackedUp = Arc::new(backed_up);
        let (h, i) = (Arc::clone(&helper), Arc::clone(&input));
        let screen = Screen::new(h, i, log, setup.screen, sink, backed_up);
        let weak = core.clone();
        let host_pid = setup.host_pid;
        let agent_pids: PidsFn = Arc::new(move || {
            let mut pids = vec![host_pid];
            if let Some(core) = weak.upgrade() {
                pids.extend(core.engine_pids());
            }
            pids
        });
        let services = services.clone();
        let terminal_pids: PidsFn = Arc::new(move || services.ptyd_pids());
        let system = System::new(Arc::clone(&helper), dry, log, agent_pids, terminal_pids);
        HelperPart {
            helper,
            input,
            screen,
            system,
        }
    }

    /// Stops the streams, releases what clients hold, then ends the helper (bounded).
    async fn dispose(&self) {
        self.screen.dispose();
        self.input.dispose().await;
        self.helper.dispose().await;
    }
}

#[cfg(feature = "test-knobs")]
pub(crate) fn fake_helper(launch: crate::helper::Launch, log: &Log) -> Arc<Helper> {
    Helper::with_launch(launch, log.clone())
}

#[cfg(not(feature = "test-knobs"))]
pub(crate) fn fake_helper(_launch: crate::helper::Launch, log: &Log) -> Arc<Helper> {
    Helper::new(None, None, log.clone())
}

/// `--fake-helper`, or `--test-helper-start-delay-ms N`, which implies it (conformance 86 #13
/// gives only the delay): this binary again, as
/// `--as-fake-helper [--test-helper-start-delay-ms N]`.
#[cfg(feature = "test-knobs")]
fn fake_launch(knobs: &Knobs) -> Option<crate::helper::Launch> {
    if !knobs.fake_helper && knobs.helper_start_delay_ms.is_none() {
        return None;
    }
    let program = std::env::current_exe().ok()?;
    let mut args = vec![std::ffi::OsString::from("--as-fake-helper")];
    if let Some(ms) = knobs.helper_start_delay_ms {
        args.push("--test-helper-start-delay-ms".into());
        args.push(ms.to_string().into());
    }
    Some(crate::helper::Launch {
        program,
        args,
        envs: Vec::new(),
    })
}

/// The relay part (§4.4).
struct RelayPart {
    /// Bumped on every (re)start and stop: callbacks of older clients are ignored.
    gen: u64,
    /// The Node link it runs for, with that engine's port and machine id.
    owner: Option<u64>,
    port: u16,
    machine: Option<String>,
    client: Option<Arc<RelayClient>>,
    /// The valid relay.json in use.
    cfg: Option<RelayCfg>,
    /// relay.json is invalid: the message after `relay disabled: `.
    disabled: Option<String>,
    was_up: bool,
    ensured: bool,
    pair_tags: Vec<String>,
    first: watch::Sender<Option<(String, Option<String>)>>,
}

impl RelayPart {
    fn new() -> RelayPart {
        let (first, _) = watch::channel(None);
        RelayPart {
            gen: 0,
            owner: None,
            port: 0,
            machine: None,
            client: None,
            cfg: None,
            disabled: None,
            was_up: false,
            ensured: false,
            pair_tags: Vec::new(),
            first,
        }
    }
}

/// The door's shared state. Locks are never held while calling out (lines, sends, the relay
/// client, the sync transport, tp-services).
pub(crate) struct Core {
    me: Weak<Core>,
    pub(crate) config_dir: PathBuf,
    pub(crate) services: tp_services::Services,
    pub(crate) log: Log,
    /// The door pipe's secret (redacted from every log line).
    pub(crate) secret: String,
    /// `ready.door`.
    pub(crate) offer: Vec<String>,
    on_line: LineFn,
    tls: Result<Arc<rustls::ClientConfig>, String>,
    timings: Timings,
    sync_retry_ms: Option<u64>,
    next_link: AtomicU64,
    stopping: AtomicBool,
    links: Mutex<Vec<NodeEntry>>,
    door_link: Mutex<Option<tp_services::LinkSender>>,
    sync: Mutex<Option<Arc<SyncNet>>>,
    /// The sync transport's last reported state (`sync.net` `state`).
    sync_state: Mutex<String>,
    relay: Mutex<RelayPart>,
    /// The helper part (M6b).
    pub(crate) parts: HelperPart,
    /// The clients whose last `client.buffered` said `high`.
    buffered: Mutex<HashSet<Client>>,
}

impl Core {
    pub(crate) fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    fn tls_cfg(&self) -> Option<Arc<rustls::ClientConfig>> {
        self.tls.as_ref().ok().map(Arc::clone)
    }

    /// Sends a line to every Node link.
    pub(crate) fn broadcast(&self, v: &Value) {
        let text = lines::to_line(v);
        let outs: Vec<_> = lock(&self.links).iter().map(|l| l.out.clone()).collect();
        for out in outs {
            let _ = out.send(text.clone());
        }
    }

    /// A line to tp-services on the door's own link.
    pub(crate) fn to_door_link(&self, line: &str) {
        let link = lock(&self.door_link).clone();
        if let Some(link) = link {
            link.send(line);
        }
    }

    /// A relay line: to the host and to Node.
    fn emit_relay(&self, line: &Value) {
        (self.on_line)(&line.to_string());
        self.broadcast(line);
    }

    /// The `door` line of a Node link (its own clients in `streaming`).
    fn door_line_for(&self, link: u64) -> Value {
        let mut door = lines::door_line(self.relay_status());
        if self.offers("helper") {
            door["helper"] = self.parts.helper.status();
        }
        door["screen"] = self.parts.screen.status()["screen"].clone();
        door["streaming"] = Value::from(self.parts.screen.streaming(link));
        door
    }

    /// The `door` line to every Node link.
    pub(crate) fn send_door_line(&self) {
        let outs: Vec<_> = lock(&self.links)
            .iter()
            .map(|l| (l.id, l.out.clone()))
            .collect();
        for (id, out) in outs {
            let _ = out.send(lines::to_line(&self.door_line_for(id)));
        }
    }

    /// This door offers `part` (`ready.door`).
    pub(crate) fn offers(&self, part: &str) -> bool {
        self.offer.iter().any(|p| p == part)
    }

    /// `/status.relay`: the client's status, the stub of an invalid relay.json, or `None`.
    pub(crate) fn relay_status(&self) -> Option<Value> {
        let (client, disabled) = {
            let r = lock(&self.relay);
            (r.client.clone(), r.disabled.clone())
        };
        if let Some(client) = client {
            return Some(client.status());
        }
        disabled.map(|m| lines::relay_disabled_status(&m))
    }

    // ---- Node links ----------------------------------------------------------------------

    /// A new Node link (after its `ready`): it gets the `door` line now.
    pub(crate) fn add_link(&self, out: mpsc::UnboundedSender<String>) -> u64 {
        let id = self.next_link.fetch_add(1, Ordering::SeqCst) + 1;
        let door = self.door_line_for(id);
        let _ = out.send(lines::to_line(&door));
        let entry = NodeEntry {
            id,
            out,
            relay: false,
            pid: None,
        };
        lock(&self.links).push(entry);
        id
    }

    pub(crate) fn remove_link(self: &Arc<Self>, id: u64) {
        lock(&self.links).retain(|l| l.id != id);
        let owner = lock(&self.relay).owner == Some(id);
        if owner {
            self.owner_lost();
        }
        // Its clients are gone with it: their streams stop and what they hold is released.
        lock(&self.buffered).retain(|c| c.link != id);
        self.parts.screen.forget_link(id);
    }

    /// The engines' pids (`proc.kill` refuses them).
    fn engine_pids(&self) -> Vec<u32> {
        lock(&self.links).iter().filter_map(|l| l.pid).collect()
    }

    /// `client.closed` of a Node link: its stream stops, its queued input is dropped and what
    /// it holds is released (the line is forwarded to the services too).
    pub(crate) fn on_client_closed(&self, link: u64, id: &str) {
        let client = Client {
            link,
            id: id.to_string(),
        };
        lock(&self.buffered).remove(&client);
        self.parts.screen.on_client_closed(&client);
    }

    /// `{"op":"client.buffered","client":{"id"},"high":bool}` (§5.5).
    pub(crate) fn on_client_buffered(&self, link: u64, msg: &Value) {
        let id = msg.pointer("/client/id").and_then(Value::as_str);
        let Some(id) = id.filter(|id| !id.is_empty()) else {
            return;
        };
        let client = Client {
            link,
            id: id.to_string(),
        };
        let high = msg.get("high") == Some(&Value::Bool(true));
        let mut buffered = lock(&self.buffered);
        if high {
            buffered.insert(client);
        } else {
            buffered.remove(&client);
        }
    }

    fn is_backed_up(&self, client: &Client) -> bool {
        lock(&self.buffered).contains(client)
    }

    /// A `screen.meta` event and, when given, its binary frame right after it, to one client
    /// (false: its Node link is gone).
    fn send_to_client(&self, client: &Client, meta: &Value, frame: Option<&[u8]>) -> bool {
        let out = lock(&self.links)
            .iter()
            .find(|l| l.id == client.link)
            .map(|l| l.out.clone());
        let Some(out) = out else {
            return false;
        };
        let to = [client.id.as_str()];
        let evt = json!({"t": "evt", "ev": "screen.meta", "p": meta, "to": to});
        if out.send(lines::to_line(&evt)).is_err() {
            return false;
        }
        let Some(frame) = frame else {
            return true;
        };
        let bin = json!({"t": "bin", "to": to, "b64": STANDARD.encode(frame)});
        out.send(lines::to_line(&bin)).is_ok()
    }

    pub(crate) fn link_delegates_relay(&self, id: u64) -> bool {
        lock(&self.links).iter().any(|l| l.id == id && l.relay)
    }

    /// `{"op":"engine",machineId,hostname,port?,host?,pid?,delegate}`.
    pub(crate) fn on_engine(self: &Arc<Self>, id: u64, msg: &Value) {
        let offered = self.offer.iter().any(|p| p == "relay");
        let asked = msg
            .get("delegate")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|v| v == "relay"));
        let delegated = offered && asked;
        let port = msg
            .get("port")
            .and_then(Value::as_u64)
            .and_then(|p| u16::try_from(p).ok())
            .filter(|p| *p > 0);
        let machine = msg
            .get("machineId")
            .and_then(Value::as_str)
            .map(String::from);
        let hostname = msg
            .get("hostname")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let pid = msg
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|p| u32::try_from(p).ok())
            .filter(|p| *p > 0);
        {
            let mut links = lock(&self.links);
            if let Some(l) = links.iter_mut().find(|l| l.id == id) {
                l.relay = delegated;
                l.pid = pid;
            }
        }
        if delegated {
            if let Some(sync) = self.ensure_sync() {
                sync.set_identity(machine.as_deref().unwrap_or_default(), &hostname);
            }
            let Some(port) = port else {
                return;
            };
            let restart = {
                let r = lock(&self.relay);
                r.owner != Some(id) || r.port != port || r.machine != machine
            };
            if restart {
                let loaded = relaycfg::load(&self.config_dir);
                self.start_relay((id, port, machine), loaded);
            }
            return;
        }
        let owner = lock(&self.relay).owner == Some(id);
        if owner {
            self.owner_lost();
        }
        let anyone = lock(&self.links).iter().any(|l| l.relay);
        if !anyone {
            self.stop_sync();
        }
    }

    /// `{"op":"relay.tags","tags"}` from the engine that runs pairing.
    pub(crate) fn on_relay_tags(&self, id: u64, msg: &Value) {
        let tags = strings(msg.get("tags"));
        let client = {
            let mut r = lock(&self.relay);
            if r.owner.is_some_and(|o| o != id) {
                return;
            }
            r.pair_tags = tags.clone();
            r.client.clone()
        };
        if let Some(client) = client {
            client.set_pair_tags(tags);
        }
    }

    // ---- the sync transport --------------------------------------------------------------

    fn ensure_sync(self: &Arc<Self>) -> Option<Arc<SyncNet>> {
        let running = lock(&self.sync).clone();
        if running.is_some() {
            return running;
        }
        let tls_cfg = self.tls_cfg()?;
        let weak = Arc::downgrade(self);
        let to_services: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |line: &str| {
            if let Some(core) = weak.upgrade() {
                core.sync_line(line);
            }
        });
        let sync = SyncNet::start(
            &self.config_dir,
            self.log.scope("sync"),
            tls_cfg,
            to_services,
        );
        apply_sync_retry(&sync, self.sync_retry_ms);
        let sync = Arc::new(sync);
        let existing = {
            let mut slot = lock(&self.sync);
            match slot.as_ref() {
                Some(e) => Some(Arc::clone(e)),
                None => {
                    *slot = Some(Arc::clone(&sync));
                    None
                }
            }
        };
        match existing {
            Some(e) => {
                drop(sync);
                Some(e)
            }
            None => Some(sync),
        }
    }

    fn stop_sync(&self) {
        let sync = lock(&self.sync).take();
        drop(sync);
        lock(&self.sync_state).clear();
    }

    /// A line from the sync transport (`sync.net`, `net.res`) to tp-services.
    fn sync_line(&self, line: &str) {
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            if v.get("op").and_then(Value::as_str) == Some("sync.net") {
                if let Some(state) = v.get("state").and_then(Value::as_str) {
                    *lock(&self.sync_state) = state.to_string();
                }
            }
        }
        self.to_door_link(line);
    }

    /// A line tp-services sent on the door link: `t:"net"` requests (§2.5, review RC1).
    fn on_door_link_line(&self, line: &str) {
        let text = line.trim();
        let scrubbed = tp_ipc::frame::scrub_lone_surrogates(text);
        let Ok(v) = serde_json::from_str::<Value>(&scrubbed) else {
            return;
        };
        if v.get("t").and_then(Value::as_str) != Some("net") {
            return;
        }
        let sync = lock(&self.sync).clone();
        if let Some(sync) = sync {
            sync.on_net_request(&v);
            return;
        }
        // relay not delegated: the engine's own transport answers.
        let node = lock(&self.links).last().map(|l| l.out.clone());
        let sent = node.is_some_and(|out| out.send(format!("{text}\n")).is_ok());
        if !sent {
            let id = v.get("id").cloned().unwrap_or(Value::Null);
            let res = json!({"op": "net.res", "id": id, "status": 0, "e": "engine disconnected"});
            self.to_door_link(&res.to_string());
        }
    }

    // ---- the relay part ------------------------------------------------------------------

    /// (Re)starts the relay part for `owner` = (link, port, machine id) with relay.json as
    /// loaded; the receiver gets the new client's first `connected`/`error` state.
    fn start_relay(
        self: &Arc<Self>,
        owner: (u64, u16, Option<String>),
        loaded: Result<Option<RelayCfg>, String>,
    ) -> FirstState {
        let (id, port, machine) = owner;
        let (first_tx, first_rx) = watch::channel(None);
        let (old, gen, tags) = {
            let mut r = lock(&self.relay);
            r.gen += 1;
            r.owner = Some(id);
            r.port = port;
            r.machine = machine.clone();
            r.cfg = None;
            r.disabled = None;
            r.was_up = false;
            r.ensured = false;
            r.first = first_tx;
            if let Ok(Some(cfg)) = &loaded {
                r.cfg = Some(cfg.clone());
            }
            if let Err(msg) = &loaded {
                r.disabled = Some(msg.clone());
            }
            (r.client.take(), r.gen, r.pair_tags.clone())
        };
        if let Some(old) = old {
            tokio::spawn(async move { old.stop().await });
        }
        let sync = lock(&self.sync).clone();
        match loaded {
            Ok(None) => {
                if let Some(sync) = &sync {
                    sync.set_relay(None);
                    sync.ensure(false);
                }
                self.emit_relay(&lines::relay_off());
                // No client will report: relay.set {url:null} answers at once (index.js
                // restartRelay resolves {state:"off"}), not after its 5 s wait.
                self.settle_first(gen, "off", None);
            }
            Err(msg) => {
                self.log.error(&format!("relay disabled: {msg}"));
                if let Some(sync) = &sync {
                    sync.set_relay(None);
                    sync.ensure(false);
                }
                self.emit_relay(&lines::relay_disabled(&msg));
                let detail = format!("relay disabled: {msg}");
                self.settle_first(gen, "error", Some(detail));
            }
            Ok(Some(cfg)) => {
                self.log.add_secret(&cfg.key);
                if let Some(sync) = &sync {
                    sync.set_relay(Some((cfg.url.clone(), cfg.key.clone())));
                }
                let env = RelayEnv {
                    tls: self.tls.clone(),
                    log: self.log.scope("relay"),
                    timings: self.timings,
                };
                let sink = self.relay_sink(gen);
                let client = Arc::new(RelayClient::start_with(cfg, machine, sink, env));
                if !tags.is_empty() {
                    client.set_pair_tags(tags);
                }
                let stale = {
                    let mut r = lock(&self.relay);
                    if r.gen == gen {
                        r.client = Some(Arc::clone(&client));
                        None
                    } else {
                        Some(client)
                    }
                };
                if let Some(stale) = stale {
                    tokio::spawn(async move { stale.stop().await });
                }
            }
        }
        self.send_door_line();
        first_rx
    }

    /// The first state of relay part `gen` when no client runs to report one.
    fn settle_first(&self, gen: u64, state: &str, detail: Option<String>) {
        let r = lock(&self.relay);
        if r.gen == gen {
            r.first.send_replace(Some((state.to_string(), detail)));
        }
    }

    /// The owner engine went away (or stopped delegating): stop the client; `off` when no relay
    /// is configured, else `connecting` (§4.4).
    fn owner_lost(&self) {
        let (client, line) = {
            let mut r = lock(&self.relay);
            r.gen += 1;
            r.owner = None;
            r.was_up = false;
            let line = match (&r.cfg, &r.disabled) {
                (Some(cfg), _) => {
                    let origin = relaycfg::http_origin(&cfg.url);
                    lines::relay_line("connecting", None, &json!({}), origin.as_deref(), cfg.app)
                }
                (None, Some(msg)) => lines::relay_disabled(msg),
                (None, None) => lines::relay_off(),
            };
            (r.client.take(), line)
        };
        if let Some(client) = client {
            tokio::spawn(async move { client.stop().await });
        }
        let sync = lock(&self.sync).clone();
        if let Some(sync) = sync {
            sync.set_push(false);
        }
        self.emit_relay(&line);
        self.send_door_line();
    }

    fn relay_sink(self: &Arc<Self>, gen: u64) -> RelaySink {
        let w1 = Arc::downgrade(self);
        let w2 = Weak::clone(&w1);
        let w3 = Weak::clone(&w1);
        RelaySink {
            on_state: Arc::new(move |state: &str, detail: Option<&str>, info: &Value| {
                if let Some(core) = w1.upgrade() {
                    core.on_relay_state(gen, state, detail, info);
                }
            }),
            on_sync: Arc::new(move |msg: Value| {
                if let Some(core) = w2.upgrade() {
                    core.on_relay_sync(gen, &msg);
                }
            }),
            on_open: Arc::new(move |open: RelayOpen, ws: WsClient| match w3.upgrade() {
                Some(core) => core.on_relay_open(gen, open, ws),
                None => open.session.finish(),
            }),
        }
    }

    /// A state report: sync triggers (index.js:466-477), the `relay` line, the `door` line.
    fn on_relay_state(&self, gen: u64, state: &str, detail: Option<&str>, info: &Value) {
        let sync = lock(&self.sync).clone();
        let sync_ok = lock(&self.sync_state).as_str() == "ok";
        let up = state == "connected";
        let (line, ensure) = {
            let mut r = lock(&self.relay);
            if r.gen != gen {
                return;
            }
            let mut ensure = false;
            if sync.is_some() {
                ensure = up && !r.was_up && (!r.ensured || !sync_ok);
                if ensure {
                    r.ensured = true;
                }
                r.was_up = up;
            }
            if state == "connected" || state == "error" {
                let first = Some((state.to_string(), detail.map(String::from)));
                r.first.send_if_modified(|v| {
                    if v.is_some() {
                        return false;
                    }
                    *v = first;
                    true
                });
            }
            let origin = r.cfg.as_ref().and_then(|c| relaycfg::http_origin(&c.url));
            let app = r.cfg.as_ref().is_some_and(|c| c.app);
            let line = lines::relay_line(state, detail, info, origin.as_deref(), app);
            (line, ensure)
        };
        if let Some(sync) = &sync {
            sync.set_push(up);
            if ensure {
                sync.ensure(false);
            }
        }
        self.emit_relay(&line);
        self.send_door_line();
    }

    /// The relay pushed `{t:"sync"}` (or its hello carried `sync`): a new epoch is checked
    /// first, then tp-services fetch (index.js:500-506, svcClient.js `pushSync`).
    fn on_relay_sync(&self, gen: u64, msg: &Value) {
        if lock(&self.relay).gen != gen {
            return;
        }
        let sync = lock(&self.sync).clone();
        if let (Some(sync), Some(epoch)) = (sync, msg.get("epoch").and_then(Value::as_str)) {
            if sync.epoch().as_deref() != Some(epoch) {
                sync.ensure(false);
            }
        }
        let op = if msg.get("reset") == Some(&Value::Bool(true)) {
            json!({"op": "sync.push", "reset": true, "epoch": msg.get("epoch")})
        } else {
            let tags = msg
                .get("tags")
                .filter(|t| t.is_array())
                .cloned()
                .unwrap_or(Value::Null);
            let mut op = json!({"op": "sync.push", "seq": msg.get("seq"), "tags": tags});
            if let Some(epoch) = msg.get("epoch").filter(|e| e.is_string()) {
                op["epoch"] = epoch.clone();
            }
            op
        };
        self.to_door_link(&op.to_string());
    }

    /// A relayed client: spliced to the owner engine's `/ws` (M6).
    fn on_relay_open(&self, gen: u64, open: RelayOpen, ws: WsClient) {
        let port = {
            let r = lock(&self.relay);
            (r.gen == gen && r.owner.is_some()).then_some(r.port)
        };
        let (Some(port), Some(tls_cfg)) = (port, self.tls_cfg()) else {
            drop(ws);
            open.session.finish();
            return;
        };
        relaysplice::splice_local(open, ws, port, tls_cfg, self.log.scope("relay"));
    }

    // ---- door calls ----------------------------------------------------------------------

    /// A door call of Node link `link`, started now: the helper part's methods take their
    /// place in the caller's input queue (and stops and acks act) before this returns; the
    /// rest run in the future.
    pub(crate) fn dispatch(
        self: &Arc<Self>,
        link: u64,
        m: &str,
        p: Value,
        c: Caller,
    ) -> ReplyFuture {
        let client = (!c.client.is_empty()).then(|| Client {
            link,
            id: c.client.clone(),
        });
        let parts = &self.parts;
        if input::METHODS.contains(&m) {
            let fut = parts.input.dispatch(m, p, client);
            return fut.unwrap_or_else(|| input::ready(Err(unknown(m))));
        }
        if screen::METHODS.contains(&m) {
            let fut = parts.screen.dispatch(m, p, client);
            return fut.unwrap_or_else(|| input::ready(Err(unknown(m))));
        }
        let core = Arc::clone(self);
        let m = m.to_string();
        if system::METHODS.contains(&m.as_str()) {
            return Box::pin(async move {
                let reply = core.parts.system.call(&m, p).await;
                reply.unwrap_or_else(|| Err(unknown(&m)))
            });
        }
        Box::pin(async move { core.door_call(&m, p, &c).await })
    }

    /// `relay.*`, `syncnet.*` and `door.*` calls of a Node link.
    pub(crate) async fn door_call(self: &Arc<Self>, m: &str, p: Value, c: &Caller) -> Reply {
        if m.starts_with("relay.") {
            let host: &dyn RelayHost = &**self;
            let reply = relayadmin::call(host, m, &p, c).await;
            return reply.unwrap_or_else(|| Err(unknown(m)));
        }
        if m.starts_with("syncnet.") {
            let sync = lock(&self.sync).clone();
            let Some(sync) = sync else {
                return Err(DoorError {
                    code: None,
                    message: "the sync transport is not running".to_string(),
                    data: None,
                });
            };
            let reply = sync.call(m, p, c).await;
            return reply.unwrap_or_else(|| Err(unknown(m)));
        }
        Err(unknown(m))
    }

    /// The stop sequence on the door runtime: relay client and the helper part side by side
    /// (each bounded), the sync transport, links.
    async fn shutdown(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        let client = {
            let mut r = lock(&self.relay);
            r.gen += 1;
            r.owner = None;
            r.client.take()
        };
        let relay = async {
            if let Some(client) = client {
                client.stop().await;
            }
        };
        tokio::join!(relay, self.parts.dispose());
        self.stop_sync();
        lock(&self.links).clear();
        *lock(&self.door_link) = None;
    }
}

impl RelayHost for Core {
    fn config_dir(&self) -> Option<PathBuf> {
        Some(self.config_dir.clone())
    }

    fn current(&self) -> Option<RelayCfg> {
        lock(&self.relay).cfg.clone()
    }

    fn restart(&self, cfg: Option<RelayCfg>) -> Option<FirstState> {
        let core = self.me.upgrade()?;
        let owner = {
            let r = lock(&self.relay);
            r.owner.map(|id| (id, r.port, r.machine.clone()))
        }?;
        Some(core.start_relay(owner, Ok(cfg)))
    }

    fn make_default(&self) -> bool {
        let client = lock(&self.relay).client.clone();
        client.is_some_and(|c| c.make_default())
    }

    fn http(&self) -> Result<reqwest::Client, String> {
        let cfg = self.tls.clone()?;
        tls::http_client(&cfg)
    }

    fn log(&self) -> Log {
        self.log.scope("relay")
    }
}

/// `--test-sync-retry-ms` (test-knobs builds only).
#[cfg(feature = "test-knobs")]
pub(crate) fn apply_sync_retry(sync: &SyncNet, ms: Option<u64>) {
    if let Some(ms) = ms {
        sync.set_retry_ms(ms);
    }
}

#[cfg(not(feature = "test-knobs"))]
pub(crate) fn apply_sync_retry(_sync: &SyncNet, _ms: Option<u64>) {}

/// The front door's knobs: only under `--test` in a test-knobs build (`test.clock` included).
#[cfg(feature = "test-knobs")]
fn serve_knobs(k: &Knobs) -> crate::config::ServeKnobs {
    if !k.test {
        return crate::config::ServeKnobs::default();
    }
    crate::config::ServeKnobs {
        test: true,
        auth_timeout_ms: k.auth_timeout_ms,
        rate_limit: k.rate_limit,
        vsc_call_timeout_ms: k.vsc_call_timeout_ms,
        pair_approval_ms: k.pair_approval_ms,
        test_echo: k.test_echo,
    }
}

/// The door link's reader: `t:"net"` requests of tp-services.
async fn door_link_loop(core: Arc<Core>, mut link: tp_services::LocalLink) {
    while let Some(line) = link.recv().await {
        core.on_door_link_line(&line);
    }
}

/// The running door. Clones share it; [`Door::stop`] (or dropping the last clone) stops it.
#[derive(Clone)]
pub struct Door {
    inner: Arc<DoorInner>,
}

struct DoorInner {
    rt: Mutex<Option<Runtime>>,
    kind: DoorKind,
    stopped: AtomicBool,
}

/// Proxy (M6): the parts behind the door pipe. Serve (M7): the front door.
enum DoorKind {
    Proxy { core: Arc<Core>, pipe: String },
    Serve(Arc<Serve>),
}

impl Drop for DoorInner {
    fn drop(&mut self) {
        stop_inner(self);
    }
}

/// Starts the door: its runtime, the door pipe (Proxy) and the door's own services link. Never
/// blocks on the runtime.
pub fn start(cfg: DoorConfig) -> Result<Door, String> {
    #[cfg(feature = "test-knobs")]
    let knobs = cfg.knobs.clone();
    #[cfg(feature = "test-knobs")]
    let (extra_root, retry_ms, sync_retry_ms) = (
        knobs.extra_root.clone(),
        knobs.relay_retry_ms,
        knobs.sync_retry_ms,
    );
    #[cfg(not(feature = "test-knobs"))]
    let (extra_root, retry_ms, sync_retry_ms): (Option<PathBuf>, Option<u64>, Option<u64>) =
        (None, None, None);
    #[cfg(feature = "test-knobs")]
    let fake = fake_launch(&knobs);
    #[cfg(not(feature = "test-knobs"))]
    let fake = None;
    #[cfg(feature = "test-knobs")]
    let (front_knobs, test_web_root) = (
        serve_knobs(&knobs),
        knobs.web_root.clone().filter(|_| knobs.test),
    );
    #[cfg(not(feature = "test-knobs"))]
    let (front_knobs, test_web_root) = (crate::config::ServeKnobs::default(), None);
    let DoorConfig {
        config_dir,
        data_dir,
        version,
        services,
        mode,
        web_root,
        helper_dir,
        demo_dir,
        on_line,
        log,
        host_pid,
        ..
    } = cfg;
    let log = Log::new(log);
    let tls_cfg = tls::client_config(extra_root.as_deref());
    if let Err(e) = &tls_cfg {
        log.scope("door").error(e);
    }
    let timings = match retry_ms {
        Some(ms) => Timings::default().with_retry_ms(ms),
        None => Timings::default(),
    };
    let built = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("tp-door")
        .enable_all()
        .build();
    let pipe = match mode {
        DoorMode::Proxy { pipe } => {
            pipe.unwrap_or_else(|| tp_services::default_pipe_name(&config_dir))
        }
        DoorMode::Serve => {
            let rt = match built {
                Ok(rt) => rt,
                Err(e) => {
                    let message = format!("could not start the door runtime: {e}");
                    on_line(&lines::fatal_line(&message).to_string());
                    return Err(message);
                }
            };
            let setup = ServeSetup {
                config_dir,
                data_dir,
                version,
                services,
                web_root: test_web_root.or(web_root),
                helper_dir,
                demo_dir,
                on_line,
                log,
                host_pid,
                knobs: front_knobs,
                tls: tls_cfg,
                timings,
                sync_retry_ms,
                fake,
            };
            return start_serve(rt, setup);
        }
    };
    let secret = tp_ipc::auth::new_secret()?;
    log.add_secret(&secret);
    let rt = built.map_err(|e| format!("could not start the door runtime: {e}"))?;
    let bound = {
        let _entered = rt.enter();
        tp_ipc::pipe::bind(&pipe)
    };
    let listener = match bound {
        Ok(listener) => listener,
        Err(e) => {
            rt.shutdown_background();
            return Err(e);
        }
    };
    let opts = tp_services::LinkOptions { serves_net: true };
    let door_link = match services.attach_local(opts) {
        Ok((link, _ready)) => link,
        Err(e) => {
            drop(listener);
            rt.shutdown_background();
            return Err(e);
        }
    };
    let offer = offer(&config_dir);
    let setup = HelperSetup {
        helper_dir,
        demo_dir,
        screen: screen::screen_defaults(&read_config(&config_dir)),
        host_pid,
        fake,
    };
    let door_sender = door_link.sender();
    let core = {
        // The helper part starts tasks.
        let _entered = rt.enter();
        Arc::new_cyclic(|me| {
            let parts = HelperPart::new(me, &services, setup, &log);
            Core {
                me: me.clone(),
                config_dir,
                services,
                log: log.clone(),
                secret,
                offer,
                on_line,
                tls: tls_cfg,
                timings,
                sync_retry_ms,
                next_link: AtomicU64::new(0),
                stopping: AtomicBool::new(false),
                links: Mutex::new(Vec::new()),
                door_link: Mutex::new(Some(door_sender)),
                sync: Mutex::new(None),
                sync_state: Mutex::new(String::new()),
                relay: Mutex::new(RelayPart::new()),
                parts,
                buffered: Mutex::new(HashSet::new()),
            }
        })
    };
    let weak = Arc::downgrade(&core);
    log.set_tap(Some(Arc::new(move |entry: &Value| {
        if let Some(core) = weak.upgrade() {
            core.broadcast(&lines::log_line(entry));
        }
    })));
    // A helper start, crash or failure and a stream start or stop re-send the `door` line.
    let weak = Arc::downgrade(&core);
    let hook: crate::helper::Hook = Arc::new(move || {
        if let Some(core) = weak.upgrade() {
            core.send_door_line();
        }
    });
    core.parts.helper.set_hook(Some(Arc::clone(&hook)));
    core.parts.screen.set_hook(Some(hook));
    rt.spawn(door_link_loop(Arc::clone(&core), door_link));
    let listener = Arc::new(tokio::sync::Mutex::new(listener));
    {
        let _entered = rt.enter();
        let accept_core = Arc::clone(&core);
        let factory =
            move || crate::doorpipe::accept_loop(Arc::clone(&accept_core), Arc::clone(&listener));
        supervise("door pipe", &log, factory);
    }
    log.scope("door").info(&format!("listening on {pipe}"));
    let inner = DoorInner {
        rt: Mutex::new(Some(rt)),
        kind: DoorKind::Proxy { core, pipe },
        stopped: AtomicBool::new(false),
    };
    Ok(Door {
        inner: Arc::new(inner),
    })
}

/// Serve (M7): the front door on the door runtime. A failure has sent its `fatal` line.
fn start_serve(rt: Runtime, setup: ServeSetup) -> Result<Door, String> {
    match managed::start(setup, &rt) {
        Ok(serve) => {
            let inner = DoorInner {
                rt: Mutex::new(Some(rt)),
                kind: DoorKind::Serve(serve),
                stopped: AtomicBool::new(false),
            };
            Ok(Door {
                inner: Arc::new(inner),
            })
        }
        Err(e) => {
            rt.shutdown_background();
            Err(e)
        }
    }
}

fn stop_inner(inner: &DoorInner) {
    if inner.stopped.swap(true, Ordering::SeqCst) {
        return;
    }
    let rt = lock(&inner.rt).take();
    let Some(rt) = rt else {
        return;
    };
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    match &inner.kind {
        DoorKind::Proxy { core, .. } => {
            let core = Arc::clone(core);
            rt.spawn(async move {
                core.shutdown().await;
                let _ = tx.send(());
            });
        }
        DoorKind::Serve(serve) => {
            let serve = Arc::clone(serve);
            rt.spawn(async move {
                serve.shutdown().await;
                let _ = tx.send(());
            });
        }
    }
    // The relay client's stop and the helper part's (releases 2 s, helper 2 s) are bounded;
    // Serve: sockets 1001 + 500 ms first (§6.16), the whole sequence within 5 s.
    let _ = rx.recv_timeout(Duration::from_secs(5));
    match &inner.kind {
        DoorKind::Proxy { core, pipe } => {
            core.log.set_tap(None);
            rt.shutdown_background();
            #[cfg(unix)]
            {
                let _ = std::fs::remove_file(pipe);
            }
            #[cfg(not(unix))]
            let _ = pipe;
        }
        DoorKind::Serve(_) => rt.shutdown_background(),
    }
}

impl Door {
    /// Proxy: `{"t":"svc","pipe","secret"}\n` for Node's stdin. Contains the secret: never log it.
    pub fn handoff_line(&self) -> Result<String, String> {
        if self.inner.stopped.load(Ordering::SeqCst) {
            return Err("the door is stopped".to_string());
        }
        let DoorKind::Proxy { core, pipe } = &self.inner.kind else {
            return Err("the front door has no door pipe".to_string());
        };
        let frame = json!({"t": "svc", "pipe": pipe, "secret": core.secret});
        Ok(tp_ipc::frame::to_line(&frame))
    }

    /// A stdin control line: Serve answers `pair.decide` (and `test.clock` under `--test`);
    /// Proxy ignores them (Node reads its own stdin).
    pub fn control(&self, line: &str) {
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            return;
        };
        match &self.inner.kind {
            DoorKind::Serve(serve) => serve.control(&v),
            DoorKind::Proxy { core, .. } => {
                if let Some(t) = v.get("t").and_then(Value::as_str) {
                    let log = core.log.scope("door");
                    log.debug(&format!("control line {t} ignored (Proxy mode)"));
                }
            }
        }
    }

    /// Proxy: ready once started. Serve: the listener is bound (`ready` went out), or its
    /// failure (the `fatal` line went out).
    pub fn wait_ready(&self, timeout: Duration) -> Result<(), String> {
        if self.inner.stopped.load(Ordering::SeqCst) {
            return Err("the door is stopped".to_string());
        }
        match &self.inner.kind {
            DoorKind::Serve(serve) => serve.wait_ready(timeout),
            DoorKind::Proxy { .. } => Ok(()),
        }
    }

    /// Stops the relay client and the sync transport, closes the pipe; idempotent. Terminals
    /// never end (they live in termpocket-ptyd).
    pub fn stop(&self) {
        stop_inner(&self.inner);
    }

    /// `/status.relay`: the relay client's status, or null.
    pub fn relay_snapshot(&self) -> Value {
        match &self.inner.kind {
            DoorKind::Proxy { core, .. } => core.relay_status().unwrap_or(Value::Null),
            DoorKind::Serve(serve) => serve.relay_snapshot(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callers_and_errors() {
        let c = caller_from(
            &json!({"id": "c3", "via": "relay", "name": "Pixel", "device": "Phone",
            "local": 1, "deviceId": "d_X", "kind": "tablet"}),
        );
        assert_eq!(c.client, "c3");
        assert_eq!(c.via, "relay");
        assert!(!c.local, "only true counts");
        assert_eq!(c.kind, "");
        let c = caller_from(&json!({"local": true, "kind": "computer", "via": "x"}));
        assert!(c.local);
        assert_eq!(c.kind, "computer");
        assert_eq!(c.via, "direct");
        assert_eq!(unknown("door.x").message, "unknown method: door.x");
    }

    #[test]
    fn the_offer_follows_node_fallback() {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("tp-door-offer-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(offer(&dir), ["relay", "helper"]);
        std::fs::write(dir.join("config.json"), "{\"nodeFallback\":[\"relay\"]}").unwrap();
        assert_eq!(offer(&dir), ["helper"]);
        let both = "{\"nodeFallback\":[\"helper\",\"relay\"]}";
        std::fs::write(dir.join("config.json"), both).unwrap();
        assert!(offer(&dir).is_empty());
        std::fs::write(dir.join("config.json"), "{\"nodeFallback\":\"relay\"}").unwrap();
        assert_eq!(offer(&dir).len(), 2);
        let screen = "{\"screen\":{\"fps\":4}}";
        std::fs::write(dir.join("config.json"), screen).unwrap();
        assert_eq!(screen::screen_defaults(&read_config(&dir)).fps, 4.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn helper_methods() {
        for m in "sys.info proc.kill power clip.set door.clipFormats".split(' ') {
            assert!(is_helper_method(m), "{m}");
        }
        for m in "screen.start screen.ack input.keyraw input.releaseAll".split(' ') {
            assert!(is_helper_method(m), "{m}");
        }
        for m in "relay.set door.x pty.open sys.nope screen".split(' ') {
            assert!(!is_helper_method(m), "{m}");
        }
    }

    #[test]
    fn a_panicking_task_is_restarted() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let lines = Arc::new(Mutex::new(Vec::<String>::new()));
            let seen = Arc::clone(&lines);
            let sink = move |l: &str| seen.lock().unwrap().push(l.to_string());
            let log = Log::with_debug(Arc::new(sink), false);
            let runs = Arc::new(AtomicU64::new(0));
            let counter = Arc::clone(&runs);
            let factory = move || {
                let counter = Arc::clone(&counter);
                async move {
                    if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                        panic!("boom");
                    }
                }
            };
            let task = supervise("test task", &log, factory);
            let ended = tokio::time::timeout(Duration::from_secs(5), task).await;
            ended.unwrap().unwrap();
            assert_eq!(runs.load(Ordering::SeqCst), 2);
            let lines = lines.lock().unwrap().clone();
            let want = "ERROR [door] test task crashed: boom; restarting";
            assert!(lines.iter().any(|l| l.ends_with(want)));
        });
    }
}
