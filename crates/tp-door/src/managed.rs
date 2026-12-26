//! Serve mode (m67 §6.14, §6.16, M7): the door is the front door. This is the orchestration of
//! index.js: config and identity, the device store, pairing, the monitor, the helper part, the
//! door's link to tp-services (bus, pty facade, VS Code hub), the method table, the listener and
//! the managed lines, the relay client and the sync transport, Tailscale, stdin control and the
//! stop sequence. The transport (listener, sockets, auth, dispatch, relay bridge) is the front
//! door's (`http.rs`, `clients.rs`, `methods.rs`, `bus.rs`, `relaybridge.rs`).
//!
//! Locks are never held while calling out (lines, sockets, the relay client, tp-services).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::runtime::Runtime;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::bus::{Bus, BusTap};
use crate::clients::Clients;
use crate::config::{self, Clock, Env, RuntimeConfig, ServeKnobs};
use crate::demo;
use crate::devices::{self, Devices};
use crate::door::{self, unknown, Caller, DoorError, HelperPart, LineFn, ReplyFuture};
use crate::helper::{DryRun, Helper, Launch};
use crate::http::{FrontDoor, FrontDoorDeps};
use crate::input::{self, Client, Input};
use crate::lines;
use crate::log::Log;
use crate::methods::{Handler, MethodTable};
use crate::monitor::{Monitor, StatusSources};
use crate::pairing::{self, Pairing};
use crate::ptyfacade::{self, PtyBus, PtyFacade};
use crate::relay::{RelayClient, RelayEnv, RelayOpen, RelaySink, Timings};
use crate::relayadmin::{self, FirstState, RelayHost};
use crate::relaybridge::relaybridge_accept;
use crate::relaycfg::{self, RelayCfg};
use crate::routes::{loopback_url, Routes};
use crate::screen::{self, Screen};
use crate::syncnet::{self, SyncNet};
use crate::system::{self, PidsFn, System};
use crate::tailscale;
use crate::tls::{self, WsClient};
use crate::util::lock;
use crate::vscodehub::{self, ClipFn, Hub, HubHandler};

/// Every `/ws` client of the front door is on this one link of the helper part (the screen and
/// input key their clients by `(link, id)`; M6 had one link per Node engine).
const LINK: u64 = 0;
/// A socket with more queued than this is backed up: the screen skips frames (screen.js
/// `MAX_BUFFERED_BYTES`).
const BACKED_UP_BYTES: usize = 4 * 1024 * 1024;
/// `test.clock` moves at most a year (index.js).
const MAX_ADVANCE_MS: f64 = 366.0 * 24.0 * 3_600_000.0;

/// What the Serve door is built from (door.rs).
pub(crate) struct ServeSetup {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub version: String,
    pub services: tp_services::Services,
    /// `--web-root` (or `--test-web-root`): the PWA.
    pub web_root: Option<PathBuf>,
    pub helper_dir: Option<PathBuf>,
    pub demo_dir: Option<PathBuf>,
    pub on_line: LineFn,
    pub log: Log,
    pub host_pid: u32,
    pub knobs: ServeKnobs,
    pub tls: Result<Arc<rustls::ClientConfig>, String>,
    pub timings: Timings,
    pub sync_retry_ms: Option<u64>,
    /// `--fake-helper` (test-knobs).
    pub fake: Option<Launch>,
}

/// The relay client and what it runs with (§4.4 without a Node owner).
struct RelayState {
    /// Bumped on every (re)start and stop: callbacks of older clients are ignored.
    gen: u64,
    client: Option<Arc<RelayClient>>,
    cfg: Option<RelayCfg>,
    /// relay.json is invalid: the message after `relay disabled: `.
    disabled: Option<String>,
    was_up: bool,
    ensured: bool,
    first: watch::Sender<Option<(String, Option<String>)>>,
}

/// The Serve door.
pub(crate) struct Serve {
    me: Weak<Serve>,
    cfg: Arc<RuntimeConfig>,
    log: Log,
    tls: Result<Arc<rustls::ClientConfig>, String>,
    timings: Timings,
    sync_retry_ms: Option<u64>,
    devices: Arc<Devices>,
    pairing: Arc<Pairing>,
    monitor: Arc<Monitor>,
    parts: HelperPart,
    pty: Arc<PtyFacade>,
    hub: Arc<Hub>,
    /// The front door's link to tp-services (calls, events; bus.rs).
    bus: Arc<Bus>,
    /// The door's own link (`serves_net`): `engine`, the sync transport's `net` requests and
    /// its `sync.net` / `sync.push` / `net.res` lines.
    door_link: tp_services::LinkSender,
    sync: Mutex<Option<Arc<SyncNet>>>,
    sync_state: Mutex<String>,
    relay: Mutex<RelayState>,
    front: OnceLock<Arc<FrontDoor>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    stopping: AtomicBool,
    /// `None` until listening (or failed).
    ready: Mutex<Option<Result<(), String>>>,
    ready_cv: Condvar,
}

fn emit(on_line: &LineFn, v: &Value) {
    on_line(&v.to_string());
}

fn shutting_down() -> DoorError {
    DoorError {
        code: None,
        message: "agent is shutting down".to_string(),
        data: None,
    }
}

/// `^r_[A-Za-z0-9_-]{8,40}$` (a pairing request id from the host).
fn request_id_ok(req: &str) -> bool {
    let Some(rest) = req.strip_prefix("r_") else {
        return false;
    };
    let ok = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    (8..=40).contains(&rest.len()) && rest.bytes().all(ok)
}

/// `test.clock` `advanceMs`: a safe integer from 0 to a year.
fn advance_ms(v: Option<&Value>) -> Option<u64> {
    let f = v.and_then(Value::as_f64)?;
    let whole = f.fract() == 0.0 && (0.0..=MAX_ADVANCE_MS).contains(&f);
    whole.then_some(f as u64)
}

/// Starts the Serve door on `rt`: config (a bad one is a `fatal` line with `ECONFIG`), the parts,
/// then the listener in the background (`ready`, or a `fatal` line). Every failure before
/// `ready` has sent its `fatal` line when this returns `Err`.
pub(crate) fn start(s: ServeSetup, rt: &Runtime) -> Result<Arc<Serve>, String> {
    let log = s.log.clone();
    let env = Env::capture();
    let loaded = match config::load(&s.config_dir, &env) {
        Ok(loaded) => loaded,
        Err(e) => {
            let message = format!("cannot load config: {e}");
            log.error(&message);
            emit(
                &s.on_line,
                &lines::fatal_with(&message, Some("ECONFIG"), None),
            );
            return Err(message);
        }
    };
    log.add_secret(&loaded.token);
    if loaded.node_fallback {
        log.info("config.json nodeFallback has no effect any more: the app runs every part");
    }
    let (hostname, user) = demo::identity();
    if demo::is_demo() {
        log.warn(&format!(
            "DEMO MODE (TERMPOCKET_DEMO=1): this PC is shown as \"{hostname}\", the screen as the \
             bundled demo desktop; input and power actions are dry-run"
        ));
    }
    let routes = Arc::new(Routes::new(
        loaded.public_url.clone(),
        &loaded.host,
        loaded.port,
    ));
    let cfg = Arc::new(RuntimeConfig {
        config_dir: s.config_dir.clone(),
        config_path: loaded.config_path.clone(),
        data_dir: s.data_dir.clone(),
        port: loaded.port,
        host: loaded.host.clone(),
        token: loaded.token.clone(),
        machine_id: loaded.machine_id.clone(),
        allowed_hosts: loaded.allowed_hosts.clone(),
        user_public_url: loaded.public_url.clone(),
        version: s.version.clone(),
        hostname,
        user,
        platform: config::platform(),
        knobs: s.knobs.clone(),
        routes,
        on_line: Arc::clone(&s.on_line),
        clock: Clock::default(),
    });
    let opts = tp_services::LinkOptions { serves_net: true };
    let (link, _ready) = match s.services.attach_local(opts) {
        Ok(attached) => attached,
        Err(e) => {
            let message = format!("cannot reach the app services: {e}");
            emit(&s.on_line, &lines::fatal_line(&message));
            return Err(message);
        }
    };
    let engine = json!({"op": "engine", "hostname": cfg.hostname, "machineId": cfg.machine_id});
    link.send(&engine.to_string());
    let door_link = link.sender();
    let bus = Bus::new(log.scope("svc"));
    let started = {
        let _entered = rt.enter();
        bus.start(&s.services)
    };
    if let Err(e) = started {
        let message = format!("cannot reach the app services: {e}");
        emit(&s.on_line, &lines::fatal_line(&message));
        return Err(message);
    }
    let screen_settings = screen::screen_defaults(&loaded.screen);
    let web_root = match s.web_root.clone() {
        Some(dir) => dir,
        None => {
            log.warn("no --web-root: the app pages are not served");
            PathBuf::new()
        }
    };
    let serve = {
        // The helper part and the hub start tasks.
        let _entered = rt.enter();
        let devices = Devices::new(
            Some(s.config_dir.join("devices.json")),
            log.scope("devices"),
            cfg.clock.clone(),
        );
        let pairing = Pairing::new(Arc::clone(&cfg), Arc::clone(&devices), log.scope("pairing"));
        let tls_ok = s.tls.as_ref().ok().map(Arc::clone);
        let monitor = Monitor::new(
            Arc::clone(&cfg),
            log.clone(),
            Arc::clone(&devices),
            Arc::clone(&pairing),
            s.host_pid,
            tls_ok,
        );
        Arc::new_cyclic(|me: &Weak<Serve>| {
            let parts = helper_part(me, &s, screen_settings, &log);
            let pty_bus: Arc<dyn PtyBus> = bus.clone();
            let config_path = Some(cfg.config_path.clone());
            let pty = PtyFacade::new(Some(pty_bus), log.scope("pty"), config_path);
            let call_timeout = cfg.knobs.vsc_call_timeout_ms.map(Duration::from_millis);
            let hub = Hub::new(
                log.scope("vscode"),
                Arc::clone(&pty),
                &cfg.version,
                call_timeout,
            );
            let (first, _) = watch::channel(None);
            Serve {
                me: me.clone(),
                cfg: Arc::clone(&cfg),
                log: log.clone(),
                tls: s.tls.clone(),
                timings: s.timings,
                sync_retry_ms: s.sync_retry_ms,
                devices,
                pairing,
                monitor,
                parts,
                pty,
                hub,
                bus,
                door_link,
                sync: Mutex::new(None),
                sync_state: Mutex::new(String::new()),
                relay: Mutex::new(RelayState {
                    gen: 0,
                    client: None,
                    cfg: None,
                    disabled: None,
                    was_up: false,
                    ensured: false,
                    first,
                }),
                front: OnceLock::new(),
                tasks: Mutex::new(Vec::new()),
                stopping: AtomicBool::new(false),
                ready: Mutex::new(None),
                ready_cv: Condvar::new(),
            }
        })
    };
    {
        let _entered = rt.enter();
        serve.wire();
        serve.start_sync();
        // Told `connected` at once: the facade loads the terminal list.
        let tap: Arc<dyn BusTap> = serve.pty.clone();
        serve.bus.set_tap(Some(tap));
        let reader = tokio::spawn(read_door_link(Arc::downgrade(&serve), link));
        lock(&serve.tasks).push(reader);
        let deps = FrontDoorDeps {
            cfg: Arc::clone(&serve.cfg),
            log: log.scope("server"),
            web_root,
            devices: Arc::clone(&serve.devices),
            pairing: Arc::clone(&serve.pairing),
            monitor: Arc::clone(&serve.monitor),
            bus: Arc::clone(&serve.bus),
            methods: method_table(&serve.me),
            vscode: Arc::new(HubHandler(Arc::clone(&serve.hub))),
        };
        let flush = tokio::spawn(flush_loop(Arc::downgrade(&serve.devices)));
        let listen = tokio::spawn(Arc::clone(&serve).listen(deps));
        lock(&serve.tasks).extend([flush, listen]);
    }
    Ok(serve)
}

/// The door link's lines, in order, until it closes or the door goes.
async fn read_door_link(serve: Weak<Serve>, mut link: tp_services::LocalLink) {
    while let Some(line) = link.recv().await {
        let Some(serve) = serve.upgrade() else {
            return;
        };
        serve.on_door_line(&line);
    }
}

/// The helper part of the front door: the windows helper (lazy), input, screen (frames go to
/// the `/ws` sockets) and the system methods.
fn helper_part(
    me: &Weak<Serve>,
    s: &ServeSetup,
    settings: screen::Settings,
    log: &Log,
) -> HelperPart {
    let helper = match s.fake.clone() {
        Some(launch) => door::fake_helper(launch, log),
        None => Helper::new(s.helper_dir.clone(), s.demo_dir.clone(), log.clone()),
    };
    let dry = Arc::new(DryRun::new(log));
    let input = Input::new(Arc::clone(&helper), Arc::clone(&dry), log);
    let weak = me.clone();
    let sink: screen::FrameSink =
        Arc::new(move |c: &Client, meta: &Value, frame: Option<&[u8]>| {
            let clients = weak.upgrade().and_then(|serve| serve.clients());
            clients.is_some_and(|cl| cl.send_frame(&c.id, meta.clone(), frame.map(<[u8]>::to_vec)))
        });
    let weak = me.clone();
    let backed_up: screen::BackedUp = Arc::new(move |c: &Client| {
        let clients = weak.upgrade().and_then(|serve| serve.clients());
        clients.is_some_and(|cl| cl.buffered(&c.id) > BACKED_UP_BYTES)
    });
    let (h, i) = (Arc::clone(&helper), Arc::clone(&input));
    let screen = Screen::new(h, i, log, settings, sink, backed_up);
    let host_pid = s.host_pid;
    let agent_pids: PidsFn = Arc::new(move || vec![host_pid]);
    let services = s.services.clone();
    let terminal_pids: PidsFn = Arc::new(move || services.ptyd_pids());
    let system = System::new(Arc::clone(&helper), dry, log, agent_pids, terminal_pids);
    HelperPart {
        helper,
        input,
        screen,
        system,
    }
}

/// devices.json `lastSeen` is written every 300 s (only when there is something to write).
async fn flush_loop(devices: Weak<Devices>) {
    let mut tick = tokio::time::interval(Duration::from_millis(devices::FLUSH_MS));
    tick.tick().await;
    loop {
        tick.tick().await;
        match devices.upgrade() {
            Some(devices) => devices.flush(),
            None => return,
        }
    }
}

// ---- the method table (server.js order; the first registration of a name wins) --------------

/// One door method: the Serve door, the method name, params, caller → the reply under way.
type MethodFn = fn(Arc<Serve>, &'static str, Value, Caller) -> ReplyFuture;

fn method(me: &Weak<Serve>, m: &'static str, f: MethodFn) -> Handler {
    let weak = me.clone();
    Arc::new(move |p: Value, c: Caller| match weak.upgrade() {
        Some(serve) if !serve.is_stopping() => f(serve, m, p, c),
        _ => input::ready(Err(shutting_down())),
    })
}

fn method_table(me: &Weak<Serve>) -> MethodTable {
    let mut table = MethodTable::new();
    let mut add = |names: &[&'static str], f: MethodFn| {
        for &m in names {
            table.add(m, method(me, m, f));
        }
    };
    add(&devices::METHODS[..], devices_method);
    add(&pairing::METHODS[..], pairing_method);
    add(&syncnet::METHODS[..], syncnet_method);
    add(&ptyfacade::METHODS[..], pty_method);
    add(&vscodehub::METHODS[..], hub_method);
    let system: Vec<&'static str> = system::METHODS
        .iter()
        .copied()
        .filter(|m| *m != "door.clipFormats")
        .collect();
    add(&system[..], system_method);
    add(screen::METHODS, screen_method);
    add(input::METHODS, input_method);
    add(&relayadmin::METHODS[..], relay_method);
    let weak = me.clone();
    table.on_client_close(Arc::new(move |client: &str| {
        if let Some(serve) = weak.upgrade() {
            serve.on_client_closed(client);
        }
    }));
    table
}

fn devices_method(s: Arc<Serve>, m: &'static str, p: Value, c: Caller) -> ReplyFuture {
    Box::pin(async move {
        let Some(clients) = s.clients() else {
            return Err(shutting_down());
        };
        let reply = s.devices.call(m, p, &c, &clients).await;
        reply.unwrap_or_else(|| Err(unknown(m)))
    })
}

fn pairing_method(s: Arc<Serve>, m: &'static str, p: Value, c: Caller) -> ReplyFuture {
    Box::pin(async move {
        let reply = s.pairing.call(m, p, &c).await;
        reply.unwrap_or_else(|| Err(unknown(m)))
    })
}

fn syncnet_method(s: Arc<Serve>, m: &'static str, p: Value, c: Caller) -> ReplyFuture {
    Box::pin(async move {
        let sync = lock(&s.sync).clone();
        let Some(sync) = sync else {
            return Err(DoorError {
                code: None,
                message: "the sync transport is not running".to_string(),
                data: None,
            });
        };
        let reply = sync.call(m, p, &c).await;
        reply.unwrap_or_else(|| Err(unknown(m)))
    })
}

fn pty_method(s: Arc<Serve>, m: &'static str, p: Value, c: Caller) -> ReplyFuture {
    Box::pin(async move {
        let reply = s.pty.call(m, p, &c).await;
        reply.unwrap_or_else(|| Err(unknown(m)))
    })
}

fn hub_method(s: Arc<Serve>, m: &'static str, p: Value, c: Caller) -> ReplyFuture {
    Box::pin(async move {
        let reply = s.hub.call(m, p, &c).await;
        reply.unwrap_or_else(|| Err(unknown(m)))
    })
}

fn system_method(s: Arc<Serve>, m: &'static str, p: Value, _c: Caller) -> ReplyFuture {
    Box::pin(async move {
        let reply = s.parts.system.call(m, p).await;
        reply.unwrap_or_else(|| Err(unknown(m)))
    })
}

/// Called in the caller's order: the screen and input take their place in its queue now.
fn screen_method(s: Arc<Serve>, m: &'static str, p: Value, c: Caller) -> ReplyFuture {
    let client = (!c.client.is_empty()).then_some(Client {
        link: LINK,
        id: c.client,
    });
    let fut = s.parts.screen.dispatch(m, p, client);
    fut.unwrap_or_else(|| input::ready(Err(unknown(m))))
}

fn input_method(s: Arc<Serve>, m: &'static str, p: Value, c: Caller) -> ReplyFuture {
    let client = (!c.client.is_empty()).then_some(Client {
        link: LINK,
        id: c.client,
    });
    let fut = s.parts.input.dispatch(m, p, client);
    fut.unwrap_or_else(|| input::ready(Err(unknown(m))))
}

fn relay_method(s: Arc<Serve>, m: &'static str, p: Value, c: Caller) -> ReplyFuture {
    Box::pin(async move {
        let host: &dyn RelayHost = &*s;
        let reply = relayadmin::call(host, m, &p, &c).await;
        reply.unwrap_or_else(|| Err(unknown(m)))
    })
}

/// `door.clipFormats` of the helper part for the hub's `clipboard.info`.
fn clip_formats(weak: Weak<Serve>) -> ptyfacade::OpenFuture {
    Box::pin(async move {
        let Some(serve) = weak.upgrade() else {
            return Err("clipboard not available".to_string());
        };
        match serve.parts.system.call("door.clipFormats", json!({})).await {
            Some(Ok(r)) => Ok(r),
            Some(Err(e)) => Err(e.message),
            None => Err("clipboard not available".to_string()),
        }
    })
}

impl Serve {
    pub(crate) fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    fn clients(&self) -> Option<Arc<Clients>> {
        self.front.get().map(|fd| fd.clients())
    }

    fn emit(&self, v: &Value) {
        emit(&self.cfg.on_line, v);
    }

    /// Hooks between the parts (all late-bound: the sockets exist once listening).
    fn wire(&self) {
        let weak = self.me.clone();
        let clip: ClipFn = Arc::new(move || clip_formats(weak.clone()));
        self.hub.set_clipboard(Some(clip));
        let weak = self.me.clone();
        let broadcast: ptyfacade::BroadcastFn = Arc::new(move |ev: &str, p: Value| {
            if let Some(cl) = weak.upgrade().and_then(|s| s.clients()) {
                cl.broadcast(ev, p);
            }
        });
        let weak = self.me.clone();
        let send_to: ptyfacade::SendToFn = Arc::new(move |client: &str, ev: &str, p: Value| {
            if let Some(cl) = weak.upgrade().and_then(|s| s.clients()) {
                cl.send_to(client, ev, p);
            }
        });
        self.pty
            .set_clients(Some(Arc::clone(&broadcast)), Some(send_to));
        self.hub.set_broadcast(Some(broadcast));
        let weak = self.me.clone();
        self.pairing
            .set_local_events(Some(Arc::new(move |ev: &str, p: Value| {
                if let Some(cl) = weak.upgrade().and_then(|s| s.clients()) {
                    cl.notify_local(ev, p);
                }
            })));
        let weak = self.me.clone();
        self.pairing
            .set_tags_sink(Some(Arc::new(move |tags: Vec<String>| {
                if let Some(serve) = weak.upgrade() {
                    serve.set_pair_tags(tags);
                }
            })));
        let pairing = Arc::downgrade(&self.pairing);
        self.devices.set_pending_source(Some(Arc::new(move || {
            pairing.upgrade().map_or_else(Vec::new, |p| p.pending())
        })));
        let sources: Arc<dyn StatusSources> = Arc::new(Sources(self.me.clone()));
        self.monitor.set_sources(Some(sources));
    }

    /// Binds, then the life of index.js after `listen`: `ready`, `pair`, `devices.warning`, the
    /// relay, Tailscale.
    async fn listen(self: Arc<Self>, deps: FrontDoorDeps) {
        let (host, port) = (self.cfg.host.clone(), self.cfg.port);
        let fd = match FrontDoor::bind(deps).await {
            Ok(fd) => Arc::new(fd),
            Err(e) => {
                let (code, cause) = (e.code, e.message);
                let message = if code == "EADDRINUSE" {
                    self.log.error(&format!(
                        "port {port} on {host} is already in use — is another agent running? (set \
                         TERMPOCKET_PORT to use another port)"
                    ));
                    format!("port {port} on {host} is already in use")
                } else {
                    let message = format!("cannot listen on {host}:{port}: {cause}");
                    self.log.error(&message);
                    message
                };
                self.emit(&lines::fatal_with(
                    &message,
                    Some(code.as_str()),
                    Some(port),
                ));
                self.set_ready(Err(message));
                return;
            }
        };
        let bound = fd.local_addr().port();
        self.cfg.routes.set_port(bound);
        if self.front.set(Arc::clone(&fd)).is_err() {
            return;
        }
        self.public_url_changed();
        self.emit(&lines::ready_line(
            &self.cfg.machine_id,
            &self.cfg.version,
            bound,
            &host,
        ));
        self.emit(&lines::pair_line(&loopback_url(&host, bound)));
        if let Some(detail) = self.devices.warning() {
            self.emit(&lines::devices_warning_line(&detail));
        }
        self.set_ready(Ok(()));
        let loaded = relaycfg::load(&self.cfg.config_dir);
        let _first = self.start_relay(loaded);
        let tailscale = tailscale::detect(bound).await;
        if self.is_stopping() {
            return;
        }
        self.cfg.routes.set_tailscale(tailscale.clone());
        if let (Some(url), None) = (&tailscale, &self.cfg.user_public_url) {
            self.log.info(&format!("tailscale serve detected: {url}"));
        }
        self.public_url_changed();
        self.emit(&lines::tailscale_line(tailscale.as_deref()));
        let config_path = self.cfg.config_path.display().to_string();
        self.log.info(&format!(
            "listening on {host}:{bound} (managed; config {config_path})"
        ));
    }

    fn set_ready(&self, r: Result<(), String>) {
        *lock(&self.ready) = Some(r);
        self.ready_cv.notify_all();
    }

    /// Blocks until the listener is bound (or failed, or `timeout` passed).
    pub(crate) fn wait_ready(&self, timeout: Duration) -> Result<(), String> {
        let guard = lock(&self.ready);
        let waited = self
            .ready_cv
            .wait_timeout_while(guard, timeout, |r| r.is_none());
        let (guard, _) = match waited {
            Ok(done) => done,
            Err(poisoned) => poisoned.into_inner(),
        };
        let state = (*guard).clone();
        state.unwrap_or_else(|| Err("the door did not start listening in time".to_string()))
    }

    /// The runtime `publicUrl` or the relay origin changed: the Host policy follows.
    fn public_url_changed(&self) {
        if let Some(fd) = self.front.get() {
            let policy = fd.policy();
            policy.set_public_url(self.cfg.routes.public_url());
            policy.invalidate();
        }
    }

    /// A `/ws` client closed: its stream stops, what it holds is released, `/status` forgets it.
    fn on_client_closed(&self, client: &str) {
        let c = Client {
            link: LINK,
            id: client.to_string(),
        };
        self.parts.screen.on_client_closed(&c);
        self.pty.on_client_close(client);
    }

    /// A stdin control line (§6.14): `pair.decide`; under `--test` also `test.clock`.
    pub(crate) fn control(&self, v: &Value) {
        match v.get("t").and_then(Value::as_str) {
            Some("pair.decide") => {
                let req = v.get("req").and_then(Value::as_str);
                let allow = v.get("allow").and_then(Value::as_bool);
                if let (Some(req), Some(allow)) = (req.filter(|r| request_id_ok(r)), allow) {
                    self.pairing.decide(req, allow, "host");
                }
            }
            Some("test.clock") if self.cfg.knobs.test => {
                let Some(ms) = advance_ms(v.get("advanceMs")) else {
                    return;
                };
                self.cfg.clock.advance(ms);
                self.log.info(&format!("test.clock: +{ms} ms"));
                self.pairing.tick();
            }
            _ => {}
        }
    }

    // ---- tp-services -------------------------------------------------------------------------

    /// A line of the door link: the sync transport's `net` requests (the bus has the rest).
    fn on_door_line(&self, line: &str) {
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            return;
        };
        if v.get("t").and_then(Value::as_str) != Some("net") {
            return;
        }
        let sync = lock(&self.sync).clone();
        match sync {
            Some(sync) => sync.on_net_request(&v),
            None => {
                let id = v.get("id").cloned().unwrap_or(Value::Null);
                let e = "the sync transport is not running";
                let res = json!({"op": "net.res", "id": id, "status": 0, "e": e});
                self.door_link.send(&res.to_string());
            }
        }
    }

    /// The sync transport (Upload/Get), with this PC's identity and the store's device kinds; its
    /// `syncnet.enrollWeb` calls tp-services as this PC, tells this PC's windows, and a revoked
    /// paired device loses its browser sync device (PROTOCOL.md §10.15.2).
    fn start_sync(&self) {
        let Some(tls) = self.tls.as_ref().ok().map(Arc::clone) else {
            return;
        };
        let weak = self.me.clone();
        let to_services: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |line: &str| {
            if let Some(serve) = weak.upgrade() {
                serve.sync_line(line);
            }
        });
        let sync = SyncNet::start(
            &self.cfg.config_dir,
            self.log.scope("sync"),
            tls,
            to_services,
        );
        door::apply_sync_retry(&sync, self.sync_retry_ms);
        sync.set_identity(&self.cfg.machine_id, &self.cfg.hostname);
        let devices = Arc::downgrade(&self.devices);
        sync.set_kind_source(Some(Arc::new(move |id: &str| {
            devices.upgrade().and_then(|d| d.kind_of(id))
        })));
        let bus = Arc::downgrade(&self.bus);
        let services: syncnet::SvcFn = Arc::new(move |m: &'static str, p: Value| {
            let bus = bus.upgrade();
            let call: syncnet::SvcFuture = Box::pin(async move {
                let Some(bus) = bus else {
                    return Err(shutting_down());
                };
                let me = syncnet::door_caller();
                bus.call(m, p, &me).await
            });
            call
        });
        sync.set_services(Some(services));
        let serve = self.me.clone();
        sync.set_notify(Some(Arc::new(move |ev: &str, p: Value| {
            if let Some(clients) = serve.upgrade().and_then(|s| s.clients()) {
                clients.notify_local(ev, p);
            }
        })));
        let sync = Arc::new(sync);
        let revoked = Arc::downgrade(&sync);
        self.devices.set_revoke_hook(Some(Arc::new(move |id: &str| {
            if let Some(sync) = revoked.upgrade() {
                sync.device_revoked(id);
            }
        })));
        *lock(&self.sync) = Some(sync);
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
        self.door_link.send(line);
    }

    // ---- the relay ---------------------------------------------------------------------------

    fn set_pair_tags(&self, tags: Vec<String>) {
        let client = lock(&self.relay).client.clone();
        if let Some(client) = client {
            client.set_pair_tags(tags);
        }
    }

    fn relay_status(&self) -> (bool, Option<Value>) {
        let (client, disabled, configured) = {
            let r = lock(&self.relay);
            let configured = r.cfg.is_some() || r.disabled.is_some();
            (r.client.clone(), r.disabled.clone(), configured)
        };
        if let Some(client) = client {
            return (configured, Some(client.status()));
        }
        (
            configured,
            disabled.map(|m| lines::relay_disabled_status(&m)),
        )
    }

    /// (Re)starts the relay client with relay.json as loaded (or stops it: `off`); the receiver
    /// gets the new client's first `connected`/`error` state.
    fn start_relay(&self, loaded: Result<Option<RelayCfg>, String>) -> FirstState {
        let (first_tx, first_rx) = watch::channel(None);
        let (old, gen) = {
            let mut r = lock(&self.relay);
            r.gen += 1;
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
            (r.client.take(), r.gen)
        };
        if let Some(old) = old {
            tokio::spawn(async move { old.stop().await });
        }
        let sync = lock(&self.sync).clone();
        match loaded {
            Ok(None) => {
                self.cfg.routes.set_relay(None);
                if let Some(sync) = &sync {
                    sync.set_relay(None);
                    sync.set_push(false);
                    sync.ensure(false);
                }
                self.emit(&lines::relay_off());
                self.settle_first(gen, "off", None);
            }
            Err(msg) => {
                self.cfg.routes.set_relay(None);
                self.log.error(&format!("relay disabled: {msg}"));
                if let Some(sync) = &sync {
                    sync.set_relay(None);
                    sync.set_push(false);
                    sync.ensure(false);
                }
                self.emit(&lines::relay_disabled(&msg));
                self.settle_first(gen, "error", Some(format!("relay disabled: {msg}")));
            }
            Ok(Some(cfg)) => {
                self.log.add_secret(&cfg.key);
                self.cfg.routes.set_relay(Some(&cfg.url));
                if let Some(sync) = &sync {
                    sync.set_relay(Some((cfg.url.clone(), cfg.key.clone())));
                }
                let env = RelayEnv {
                    tls: self.tls.clone(),
                    log: self.log.scope("relay"),
                    timings: self.timings,
                };
                let machine = Some(self.cfg.machine_id.clone());
                let sink = self.relay_sink(gen);
                let client = Arc::new(RelayClient::start_with(cfg, machine, sink, env));
                let tags = self.pairing.tags();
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
        self.public_url_changed();
        first_rx
    }

    fn settle_first(&self, gen: u64, state: &str, detail: Option<String>) {
        let r = lock(&self.relay);
        if r.gen == gen {
            r.first.send_replace(Some((state.to_string(), detail)));
        }
    }

    fn relay_sink(&self, gen: u64) -> RelaySink {
        let w1 = self.me.clone();
        let w2 = self.me.clone();
        let w3 = self.me.clone();
        let w4 = self.me.clone();
        RelaySink {
            on_state: Arc::new(move |state: &str, detail: Option<&str>, info: &Value| {
                if let Some(serve) = w1.upgrade() {
                    serve.on_relay_state(gen, state, detail, info);
                }
            }),
            on_sync: Arc::new(move |msg: Value| {
                if let Some(serve) = w2.upgrade() {
                    serve.on_relay_sync(gen, &msg);
                }
            }),
            on_open: Arc::new(move |open: RelayOpen, ws: WsClient| {
                let serve = w3.upgrade();
                let front = serve.as_ref().and_then(|s| s.front.get().cloned());
                match front {
                    Some(fd) => {
                        let public_host = open.public_host.clone();
                        relaybridge_accept(&fd, ws, open, &public_host);
                    }
                    None => open.session.finish(),
                }
            }),
            on_update: Arc::new(move |version: String| {
                if let Some(serve) = w4.upgrade() {
                    serve.on_relay_update(gen, &version);
                }
            }),
        }
    }

    /// The relay (1.5) mirrors this desktop version: the `update` line tells the host to check for
    /// updates.
    fn on_relay_update(&self, gen: u64, version: &str) {
        if lock(&self.relay).gen != gen {
            return;
        }
        self.emit(&lines::update_line(version));
    }

    /// A state report: sync triggers (index.js:466-477), the relay's version, the `relay` line.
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
        let multi = info.get("multi").and_then(Value::as_bool);
        self.cfg.routes.set_relay_multi(multi);
        if let Some(sync) = &sync {
            sync.set_push(up);
            if ensure {
                sync.ensure(false);
            }
        }
        self.emit(&line);
    }

    /// The relay pushed `{t:"sync"}`: a new epoch is checked first, then tp-services fetch.
    fn on_relay_sync(&self, gen: u64, msg: &Value) {
        if lock(&self.relay).gen != gen {
            return;
        }
        // Relay 1.3: a vault ref changed (`{tag, ver, dev}`) or the hello's vault generation.
        if msg.get("vault") == Some(&Value::Bool(true)) {
            let mut op = json!({"op": "sync.vault"});
            for k in ["tag", "ver", "dev", "gen"] {
                if let Some(v) = msg.get(k) {
                    op[k] = v.clone();
                }
            }
            self.door_link.send(&op.to_string());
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
        self.door_link.send(&op.to_string());
    }

    // ---- stop --------------------------------------------------------------------------------

    /// The stop sequence (§6.16) on the door runtime; the caller bounds it at 5 s. Terminals
    /// never end (they live in termpocket-ptyd).
    pub(crate) async fn shutdown(&self) {
        if self.stopping.swap(true, Ordering::SeqCst) {
            return;
        }
        let tasks: Vec<JoinHandle<()>> = lock(&self.tasks).drain(..).collect();
        for task in tasks {
            task.abort();
        }
        let front = self.front.get().cloned();
        if let Some(fd) = front {
            fd.stop().await;
        }
        self.pty.dispose();
        // The bus and the facade hold each other: the cycle ends here.
        self.bus.set_tap(None);
        self.hub.dispose();
        self.parts.screen.dispose();
        self.parts.input.dispose().await;
        let client = {
            let mut r = lock(&self.relay);
            r.gen += 1;
            r.client.take()
        };
        if let Some(client) = client {
            client.stop().await;
        }
        self.pairing.dispose();
        self.devices.dispose();
        let sync = lock(&self.sync).take();
        drop(sync);
        self.parts.helper.dispose().await;
        self.set_ready(Err("the door is stopped".to_string()));
    }

    /// `/status.relay`-style snapshot for the host: the relay client's status, or null.
    pub(crate) fn relay_snapshot(&self) -> Value {
        self.relay_status().1.unwrap_or(Value::Null)
    }
}

impl RelayHost for Serve {
    fn config_dir(&self) -> Option<PathBuf> {
        Some(self.cfg.config_dir.clone())
    }

    fn current(&self) -> Option<RelayCfg> {
        lock(&self.relay).cfg.clone()
    }

    fn restart(&self, cfg: Option<RelayCfg>) -> Option<FirstState> {
        if self.is_stopping() {
            return None;
        }
        Some(self.start_relay(Ok(cfg)))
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

    fn devices(&self) -> Option<Arc<Devices>> {
        Some(Arc::clone(&self.devices))
    }

    fn devices_changed(&self) {
        if let Some(cl) = self.clients() {
            cl.notify_local("devices.changed", json!({}));
        }
    }
}

/// What `/status` reads (a failing source shows its default).
struct Sources(Weak<Serve>);

impl StatusSources for Sources {
    fn listen(&self) -> (String, u16) {
        match self.0.upgrade() {
            Some(s) => (s.cfg.host.clone(), s.cfg.routes.port()),
            None => (String::new(), 0),
        }
    }

    fn relay(&self) -> (bool, Option<Value>) {
        self.0.upgrade().map_or((false, None), |s| s.relay_status())
    }

    fn phones(&self) -> Vec<Value> {
        let Some(s) = self.0.upgrade() else {
            return Vec::new();
        };
        let Some(clients) = s.clients() else {
            return Vec::new();
        };
        let streaming = s.parts.screen.streaming(LINK);
        let list = clients.list();
        list.iter()
            .filter(|c| !c.selftest)
            .map(|c| {
                // server.js describePhone: `id` is the client's number (`client.num`), not `c<n>`.
                let num = c.id.trim_start_matches('c').parse::<u64>().ok();
                json!({
                    "id": num, "ip": c.remote, "client": c.client_name, "device": c.device,
                    "deviceId": c.device_id, "via": c.via, "connectedAt": c.connected_at,
                    "attached": s.pty.describe_client(&c.id),
                    "streaming": streaming.contains(&c.id),
                })
            })
            .collect()
    }

    fn vscode(&self) -> Value {
        self.0
            .upgrade()
            .map_or_else(|| json!([]), |s| s.hub.monitor_status())
    }

    fn terminals(&self) -> Value {
        self.0
            .upgrade()
            .map_or_else(|| json!([]), |s| s.pty.terminals())
    }

    fn screen(&self) -> Value {
        let status = self.0.upgrade().map(|s| s.parts.screen.status());
        let screen = status.and_then(|v| v.get("screen").cloned());
        screen.unwrap_or_else(|| json!({"streams": 0}))
    }

    fn helper(&self) -> Option<Value> {
        self.0.upgrade().map(|s| s.parts.helper.status())
    }

    fn pty_host(&self) -> Option<Value> {
        self.0.upgrade().map(|s| s.pty.host_status())
    }

    fn security(&self) -> Value {
        let fd = self.0.upgrade().and_then(|s| s.front.get().cloned());
        let default = || json!({"authFailures": 0, "rateLimitedIps": 0, "lastAuthFailure": null});
        fd.map_or_else(default, |fd| fd.security())
    }

    fn has_system(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_line_checks() {
        assert!(request_id_ok("r_abcdEFGH_-12"));
        assert!(!request_id_ok("r_short"));
        assert!(!request_id_ok("x_abcdefghij"));
        assert!(!request_id_ok(&format!("r_{}", "a".repeat(41))));
        assert!(!request_id_ok("r_abcdefgh!"));
        assert_eq!(advance_ms(Some(&json!(1500))), Some(1500));
        assert_eq!(advance_ms(Some(&json!(2.0))), Some(2));
        assert_eq!(advance_ms(Some(&json!(0))), Some(0));
        assert_eq!(advance_ms(Some(&json!(1.5))), None);
        assert_eq!(advance_ms(Some(&json!(-1))), None);
        assert_eq!(advance_ms(Some(&json!(31_622_400_001_u64))), None);
        assert_eq!(advance_ms(Some(&json!("5"))), None);
        assert_eq!(advance_ms(None), None);
    }
}
