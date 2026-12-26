//! The services' shared state: loaded workspaces, rooms, engine links, pty links, the machine
//! id, event emitters and the maintenance thread.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedSender;

use crate::error::SvcError;
use crate::ptylinks::PtyLinks;
use crate::rooms::Rooms;
use crate::util::{is_id_byte, lock, read_json};

/// Where log lines go (the host appends them to services.log).
pub type LogFn = Arc<dyn Fn(&str) + Send + Sync>;

/// A watcher stops this long after its room became empty.
const IDLE_STOP: Duration = Duration::from_secs(60);
/// The maintenance thread runs every this many seconds.
const TICK_SECS: u64 = 15;
/// Above this many loaded workspaces, idle ones are unloaded.
const MAX_LOADED: usize = 64;
/// Presence changes within this time become one `workspace.changed {reason:"recent"}`.
const RECENT_COALESCE: Duration = Duration::from_secs(1);

/// Who is calling: a `/ws` client of the engine, or the host itself.
pub struct Caller {
    /// The engine link; 0 for host-internal calls.
    pub link: u64,
    /// The engine's client id ("c12"); "" for host-internal calls (never joins a room).
    pub client: String,
    /// "direct", "relay", "tailscale" or "host".
    pub via: String,
    /// The display name other devices see.
    pub device: String,
    /// The engine's device id: "local", "legacy", "d_…", or "" when unknown.
    pub device_id: String,
    /// A client on this PC (loopback, no proxy).
    pub local: bool,
}

/// One connected engine: every line for it goes through `tx` (responses and events never
/// interleave).
pub struct Link {
    pub id: u64,
    pub tx: UnboundedSender<String>,
}

/// One workspace (a folder) and its lazily loaded state.
pub struct Workspace {
    pub ws: String,
    /// Canonical (dunce), native separators, no trailing separator.
    pub roots: Vec<PathBuf>,
    pub name: String,
    pub machine_id: String,
    /// Serialises fs.write / rename / delete in this workspace.
    pub write_gate: Mutex<()>,
    pub state: Mutex<Option<crate::state::StateDoc>>,
    pub buffers: Mutex<Option<crate::buffer::BufferIndex>>,
    pub index: Mutex<crate::search::FileIndex>,
    pub git: Mutex<crate::git::GitCache>,
    pub watch: Mutex<Option<crate::watch::Watching>>,
    /// `<data>/workspaces/<ws>`.
    pub dir: PathBuf,
}

impl Workspace {
    pub fn new(
        ws: String,
        roots: Vec<PathBuf>,
        name: String,
        machine_id: String,
        dir: PathBuf,
    ) -> Workspace {
        Workspace {
            ws,
            roots,
            name,
            machine_id,
            write_gate: Mutex::new(()),
            state: Mutex::new(None),
            buffers: Mutex::new(None),
            index: Mutex::default(),
            git: Mutex::default(),
            watch: Mutex::new(None),
            dir,
        }
    }
}

/// Lock order where two are held together: registry, then a workspace's fields, then rooms,
/// then links, then ptylinks. `pty` is held alone, or before the host link's own lock (a leaf);
/// never together with any other. `focus` is a leaf, held while focus.json is written. No lock is
/// held while emitting, running git or walking a tree.
pub struct Core {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub version: String,
    pub(crate) log: LogFn,
    pub(crate) machine: Mutex<Option<String>>,
    pub(crate) engine_host: Mutex<String>,
    pub(crate) registry: Mutex<HashMap<String, Arc<Workspace>>>,
    pub(crate) rooms: Mutex<Rooms>,
    pub(crate) links: Mutex<Vec<Link>>,
    pub(crate) ptylinks: Mutex<PtyLinks>,
    /// The terminals, their attachments and their routing (ptysess.rs).
    pub(crate) pty: Mutex<crate::ptysess::State>,
    /// The connection to the terminal host (ptyhost.rs).
    pub(crate) host: crate::ptyhost::HostLink,
    pub(crate) next_link: AtomicU64,
    /// Serialises read-modify-write cycles of recent.json.
    pub(crate) recent_gate: Mutex<()>,
    /// A presence push is scheduled (see [`touch_recent`]).
    pub(crate) recent_pending: AtomicBool,
    /// The machine-level focus (focus.rs); None until focus.json was read.
    pub(crate) focus: Mutex<Option<crate::focus::Focus>>,
    pub(crate) stopping: AtomicBool,
    /// Wakes the in-process links (link.rs) when the services stop.
    pub(crate) stop_notify: tokio::sync::Notify,
    /// Upload / Get (M4): the sync key, the net bridge, the local sync store.
    pub(crate) sync: crate::syncstore::SyncCore,
    /// GitHub (git.github.*): the host's keychain, the saved token, the last status.
    pub(crate) github: crate::github::GhState,
    /// Auto-sync (syncauto.rs): the links, the unsaved-editor holds, the worker state (a leaf
    /// lock), and the worker's wake-up.
    pub(crate) auto: Mutex<crate::syncauto::AutoState>,
    pub(crate) auto_wake: Condvar,
    /// The speed caps (syncpace.rs, 2.4): the upload and download buckets, the proxy's port.
    pub(crate) pace: crate::syncpace::Pacer,
    /// One flush at a time: the host's (Quit, sleep) and `sync.handoff.flush` (2.4, C4.4).
    pub(crate) flush: crate::FlushGate,
}

impl Core {
    pub fn new(config_dir: PathBuf, data_dir: PathBuf, version: String, log: LogFn) -> Core {
        let file = data_dir.join("workspaces").join("ptyws.json");
        let (ptylinks, warning) = PtyLinks::load(file);
        let core = Core {
            config_dir,
            data_dir,
            version,
            log,
            machine: Mutex::new(None),
            engine_host: Mutex::new(String::new()),
            registry: Mutex::new(HashMap::new()),
            rooms: Mutex::new(Rooms::default()),
            links: Mutex::new(Vec::new()),
            ptylinks: Mutex::new(ptylinks),
            pty: Mutex::default(),
            host: crate::ptyhost::HostLink::default(),
            next_link: AtomicU64::new(0),
            recent_gate: Mutex::new(()),
            recent_pending: AtomicBool::new(false),
            focus: Mutex::new(None),
            stopping: AtomicBool::new(false),
            stop_notify: tokio::sync::Notify::new(),
            sync: crate::syncstore::SyncCore::new(),
            github: crate::github::GhState::default(),
            auto: Mutex::default(),
            auto_wake: Condvar::new(),
            pace: crate::syncpace::Pacer::default(),
            flush: crate::FlushGate::default(),
        };
        if let Some(line) = warning {
            core.log(&line);
        }
        core
    }

    /// Logs one line, prefixed `svc: `. Never pass secrets or file contents.
    pub fn log(&self, msg: &str) {
        (self.log)(&format!("svc: {msg}"));
    }

    /// This PC's machine id: `config.json`'s `machineId` (the agent owns that file), else the one
    /// the engine reported. Cached once known.
    pub fn machine_id(&self) -> Result<String, SvcError> {
        if let Some(id) = lock(&self.machine).clone() {
            return Ok(id);
        }
        let config = read_json(&self.config_dir.join("config.json")).unwrap_or_default();
        let found = config.get("machineId").and_then(Value::as_str);
        let Some(id) = found.filter(|id| valid_machine_id(id)) else {
            let message = "the machine id is not known yet (TermPocket is still starting)";
            return Err(SvcError::new("E_IO", message));
        };
        *lock(&self.machine) = Some(id.to_string());
        Ok(id.to_string())
    }

    /// The `engine` op: the hostname names local clients; the machine id is a fallback.
    pub fn set_engine(&self, hostname: &str, machine_id: &str) {
        let hostname = hostname.trim();
        if !hostname.is_empty() {
            *lock(&self.engine_host) = hostname.chars().take(255).collect();
        }
        if !valid_machine_id(machine_id) {
            return;
        }
        let mut cached = lock(&self.machine);
        if cached.is_none() {
            *cached = Some(machine_id.to_string());
        }
    }

    /// The engine's hostname ("" until the engine said it).
    pub fn engine_host(&self) -> String {
        lock(&self.engine_host).clone()
    }

    /// `<data>/workspaces`.
    pub fn workspaces_dir(&self) -> PathBuf {
        self.data_dir.join("workspaces")
    }

    /// The workspace named by `p.ws`.
    pub fn workspace(&self, p: &Value) -> Result<Arc<Workspace>, SvcError> {
        let ws = p.get("ws").and_then(Value::as_str).unwrap_or_default();
        self.workspace_by_id(ws)
    }

    /// A loaded workspace, or the one stored in `meta.json`. The id format is checked first, so a
    /// `ws` like `../../x` never reaches a path.
    pub fn workspace_by_id(&self, ws: &str) -> Result<Arc<Workspace>, SvcError> {
        if !crate::workspace::valid_ws(ws) {
            return Err(SvcError::bad_param("ws"));
        }
        if let Some(w) = lock(&self.registry).get(ws) {
            return Ok(Arc::clone(w));
        }
        let loaded = crate::workspace::load(self, ws)?;
        Ok(self.insert_workspace(loaded))
    }

    /// Registers a workspace; one that is already loaded wins (it holds the live state).
    pub fn insert_workspace(&self, w: Workspace) -> Arc<Workspace> {
        let mut registry = lock(&self.registry);
        let entry = registry.entry(w.ws.clone());
        Arc::clone(entry.or_insert_with(|| Arc::new(w)))
    }

    /// Every loaded workspace.
    pub fn loaded(&self) -> Vec<Arc<Workspace>> {
        let registry = lock(&self.registry);
        registry.values().cloned().collect()
    }

    /// The config and data folders: watch.rs drops events under them.
    pub fn data_paths(&self) -> [&Path; 2] {
        [self.config_dir.as_path(), self.data_dir.as_path()]
    }

    /// Sends an event to the members of a room (nothing when it is empty). `ws` is added to the
    /// payload when it is missing.
    pub fn emit_ws(&self, ws: &str, ev: &str, mut payload: Value) {
        let targets = lock(&self.rooms).targets(ws);
        if targets.is_empty() {
            return;
        }
        if let Value::Object(map) = &mut payload {
            map.entry("ws").or_insert_with(|| Value::from(ws));
        }
        let senders = self.senders();
        for (link, clients) in targets {
            let Some((_, tx)) = senders.iter().find(|(id, _)| *id == link) else {
                continue;
            };
            let frame = json!({"t": "evt", "ev": ev, "p": &payload, "to": clients});
            if let Some(line) = to_line(&frame) {
                let _ = tx.send(line);
            }
        }
    }

    /// Sends an event to every engine link, for all of its clients.
    pub fn emit_all(&self, ev: &str, payload: Value) {
        let frame = json!({"t": "evt", "ev": ev, "p": payload});
        let Some(line) = to_line(&frame) else {
            return;
        };
        for (_, tx) in self.senders() {
            let _ = tx.send(line.clone());
        }
    }

    /// Sends one ready-made line to every engine link.
    pub(crate) fn broadcast_line(&self, line: &str) {
        for (_, tx) in self.senders() {
            let _ = tx.send(line.to_string());
        }
    }

    /// The number of clients that have `ws` open.
    pub fn room_size(&self, ws: &str) -> usize {
        lock(&self.rooms).members(ws).len()
    }

    fn senders(&self) -> Vec<(u64, UnboundedSender<String>)> {
        let links = lock(&self.links);
        links.iter().map(|l| (l.id, l.tx.clone())).collect()
    }

    /// Registers an authenticated engine link; returns its id.
    pub fn add_link(&self, tx: UnboundedSender<String>) -> u64 {
        let id = self.next_link.fetch_add(1, Ordering::Relaxed) + 1;
        lock(&self.links).push(Link { id, tx });
        id
    }

    /// The link is still connected.
    pub fn has_link(&self, id: u64) -> bool {
        lock(&self.links).iter().any(|l| l.id == id)
    }

    /// The link closed: its clients leave every room, its net requests fail. True when someone
    /// left a room.
    pub fn remove_link(&self, id: u64) -> bool {
        lock(&self.links).retain(|l| l.id != id);
        crate::syncnet::detach(self, id);
        lock(&self.rooms).drop_link(id)
    }

    /// Shutting down: the maintenance thread exits, the in-process links end.
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.stop_notify.notify_waiters();
    }

    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }
}

/// `^[0-9A-Za-z_-]{8,64}$`.
fn valid_machine_id(id: &str) -> bool {
    (8..=64).contains(&id.len()) && id.bytes().all(is_id_byte)
}

/// Coalesces presence changes: one `workspace.changed {reason:"recent"}` to every client at most
/// once per second. Never call it while holding `rooms` or `ptylinks`.
pub(crate) fn touch_recent(core: &Arc<Core>) {
    if core.recent_pending.swap(true, Ordering::SeqCst) {
        return;
    }
    let weak = Arc::downgrade(core);
    let spawned = std::thread::Builder::new()
        .name("tp-recent".to_string())
        .spawn(move || {
            std::thread::sleep(RECENT_COALESCE);
            if let Some(core) = weak.upgrade() {
                emit_recent(&core);
            }
        });
    if spawned.is_err() {
        emit_recent(core);
    }
}

/// Clears the flag before emitting, so a change made meanwhile schedules another push.
fn emit_recent(core: &Core) {
    core.recent_pending.store(false, Ordering::SeqCst);
    core.emit_all("workspace.changed", json!({"reason": "recent"}));
}

/// One JSON line (with the trailing newline).
pub fn to_line(v: &Value) -> Option<String> {
    let mut line = serde_json::to_string(v).ok()?;
    line.push('\n');
    Some(line)
}

/// Starts `tp-svc-tick`: every 15 s it stops the watchers of rooms that have been empty for
/// 60 s, and unloads idle workspaces above 64. It ends when the services stop.
pub fn spawn_tick(core: &Arc<Core>) -> Result<(), String> {
    let weak = Arc::downgrade(core);
    let spawned = std::thread::Builder::new()
        .name("tp-svc-tick".to_string())
        .spawn(move || tick_loop(&weak));
    if let Err(e) = spawned {
        return Err(format!("could not start the maintenance thread: {e}"));
    }
    Ok(())
}

fn tick_loop(weak: &Weak<Core>) {
    loop {
        for _ in 0..TICK_SECS {
            std::thread::sleep(Duration::from_secs(1));
            if !alive(weak) {
                return;
            }
        }
        let Some(core) = weak.upgrade() else {
            return;
        };
        tick(&core);
    }
}

fn alive(weak: &Weak<Core>) -> bool {
    weak.upgrade().is_some_and(|core| !core.is_stopping())
}

fn tick(core: &Arc<Core>) {
    for w in core.loaded() {
        let idle = lock(&core.rooms).idle_for(&w.ws);
        let watching = lock(&w.watch).is_some();
        let expired = idle.is_some_and(|d| d >= IDLE_STOP);
        // The handoff discovery keeps its watchers on the published checkouts (2.4, C3).
        if !watching || !expired || crate::syncpub::keep_watching(core, &w.ws) {
            continue;
        }
        crate::watch::stop(&w);
        // A client may have joined between the idle check and the stop: its join saw a
        // running watcher and did not start one, so start it again.
        if core.room_size(&w.ws) > 0 && !core.is_stopping() {
            crate::watch::ensure_started(core, &w);
        }
    }
    unload_idle(core);
}

/// Unloads workspaces nobody uses (no handler holds them, no watcher, empty room) while more
/// than [`MAX_LOADED`] are loaded.
fn unload_idle(core: &Core) {
    let mut registry = lock(&core.registry);
    if registry.len() <= MAX_LOADED {
        return;
    }
    let mut idle = Vec::new();
    for (ws, w) in registry.iter() {
        if Arc::strong_count(w) == 1 && lock(&w.watch).is_none() && room_empty(core, ws) {
            idle.push(ws.clone());
        }
    }
    let excess = registry.len() - MAX_LOADED;
    let mut rooms = lock(&core.rooms);
    for ws in idle.into_iter().take(excess) {
        registry.remove(&ws);
        rooms.forget_idle(&ws);
    }
}

fn room_empty(core: &Core, ws: &str) -> bool {
    lock(&core.rooms).idle_for(ws).is_some()
}

#[cfg(test)]
impl Caller {
    /// A `/ws` client for tests.
    pub fn test(link: u64, client: &str) -> Caller {
        Caller {
            link,
            client: client.to_string(),
            via: "direct".to_string(),
            device: format!("device-{client}"),
            device_id: "local".to_string(),
            local: true,
        }
    }
}

/// The machine id tests write into `config.json`.
#[cfg(test)]
pub const TEST_MACHINE: &str = "01TESTMACHINE0000000000000";

/// A Core on a fresh temp folder (`<temp>/tp-svc-<name>-<pid>`, with `config/config.json` and
/// `data/`). Returns the folder to remove at the end.
#[cfg(test)]
pub fn test_core(name: &str) -> (Arc<Core>, PathBuf) {
    let base = std::env::temp_dir().join(format!("tp-svc-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let config = base.join("config");
    std::fs::create_dir_all(&config).unwrap();
    let body = json!({"machineId": TEST_MACHINE}).to_string();
    std::fs::write(config.join("config.json"), body).unwrap();
    let base = dunce::canonicalize(&base).unwrap();
    let log: LogFn = Arc::new(|_: &str| {});
    let core = Core::new(base.join("config"), base.join("data"), "0".into(), log);
    // Tests are not paced (the pacer's own tests set rates).
    core.pace.set_rates(None, None);
    (Arc::new(core), base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_ws_ids_never_touch_the_disk() {
        let (core, base) = test_core("core-ids");
        let bad = [
            "../../x",
            "ABCDEF0123456789",
            "0123456789abcde",
            "0123456789abcdef0",
            "",
        ];
        for ws in bad {
            let e = core.workspace_by_id(ws).err().unwrap();
            assert_eq!(e.code, "E_BADPARAM", "{ws}");
            let e = core.workspace(&json!({"ws": ws})).err().unwrap();
            assert_eq!(e.code, "E_BADPARAM", "{ws}");
        }
        assert!(!core.data_dir.exists());
        let e = core.workspace_by_id("0123456789abcdef").err().unwrap();
        assert_eq!(e.code, "E_NOWS");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn machine_id_comes_from_config_then_the_engine() {
        let (core, base) = test_core("core-machine");
        assert_eq!(core.machine_id().unwrap(), TEST_MACHINE);
        let log: LogFn = Arc::new(|_: &str| {});
        let empty = base.join("empty");
        let other = Core::new(empty.clone(), empty.join("data"), "0".into(), log);
        assert_eq!(other.machine_id().err().unwrap().code, "E_IO");
        other.set_engine("PC-1", "bad id!");
        assert!(other.machine_id().is_err());
        other.set_engine("PC-1", "01ENGINEMACHINE");
        assert_eq!(other.machine_id().unwrap(), "01ENGINEMACHINE");
        assert_eq!(other.engine_host(), "PC-1");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn events_reach_room_members_only() {
        let (core, base) = test_core("core-emit");
        let (tx1, mut rx1) = tokio::sync::mpsc::unbounded_channel();
        let (tx2, mut rx2) = tokio::sync::mpsc::unbounded_channel();
        let one = core.add_link(tx1);
        let two = core.add_link(tx2);
        lock(&core.rooms).join("0123456789abcdef", &Caller::test(one, "c1"));
        core.emit_ws("0123456789abcdef", "state.changed", json!({"rev": 1}));
        let line = rx1.try_recv().unwrap();
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["to"], json!(["c1"]));
        assert_eq!(frame["p"]["ws"], "0123456789abcdef");
        assert!(rx2.try_recv().is_err());
        core.emit_all("workspace.changed", json!({"reason": "recent"}));
        assert!(rx1.try_recv().is_ok());
        assert!(rx2.try_recv().is_ok());
        assert_eq!(core.room_size("0123456789abcdef"), 1);
        core.remove_link(one);
        assert_eq!(core.room_size("0123456789abcdef"), 0);
        assert!(two > one);
        std::fs::remove_dir_all(&base).unwrap();
    }

    type Rx = tokio::sync::mpsc::UnboundedReceiver<String>;

    /// The `workspace.changed {reason:"recent"}` frames received so far.
    fn recent_pushes(rx: &mut Rx) -> usize {
        let mut n = 0;
        while let Ok(line) = rx.try_recv() {
            let frame: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(frame["ev"], "workspace.changed");
            assert_eq!(frame["p"], json!({"reason": "recent"}));
            assert!(frame.get("to").is_none());
            n += 1;
        }
        n
    }

    /// Waits up to 5 s for the first push, then a little longer for any other.
    fn wait_pushes(rx: &mut Rx) -> usize {
        let mut n = 0;
        for _ in 0..100 {
            n += recent_pushes(rx);
            if n > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(300));
        n + recent_pushes(rx)
    }

    #[test]
    fn presence_changes_are_coalesced() {
        let (core, base) = test_core("core-recent");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        core.add_link(tx);
        touch_recent(&core);
        touch_recent(&core);
        assert_eq!(recent_pushes(&mut rx), 0, "not yet");
        assert_eq!(wait_pushes(&mut rx), 1);
        assert!(!core.recent_pending.load(Ordering::SeqCst));
        touch_recent(&core);
        assert_eq!(wait_pushes(&mut rx), 1);
        std::fs::remove_dir_all(&base).unwrap();
    }
}
