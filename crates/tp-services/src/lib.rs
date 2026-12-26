//! TermPocket file services: workspaces, files, search, git, shared state and unsaved buffers.
//!
//! The desktop host runs them in-process ([`start`]). Its front door (tp-door) attaches
//! in-process links ([`Services::attach_local`]) and forwards its clients' `fs.*`, `git.*`,
//! `workspace.*`, `state.*`, `buffer.*`, `sync.*` and `pty.*` calls over them. The terminals run
//! in termpocket-ptyd; the services find or start it ([`Services::set_ptyd`]) and serve the
//! `pty.*` calls. The `tp-door` binary runs them without the app, for the conformance suite.

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

mod applylog;
mod buffer;
mod error;
mod focus;
mod fs;
mod git;
mod gitclone;
mod github;
mod gitlog;
mod gitnet;
mod gitnew;
mod gitparse;
mod link;
mod params;
mod pathsafe;
mod ptyhost;
mod ptylaunch;
mod ptylinks;
mod ptyrpc;
mod ptysess;
mod rooms;
mod rpc;
mod search;
mod shells;
mod state;
mod svccore;
mod sync;
mod syncauto;
mod syncclaude;
mod syncfmt;
mod syncget;
mod syncgit;
mod synchandoff;
mod synckey;
mod synclive;
mod syncmirror;
mod syncnet;
mod syncpace;
mod syncpub;
mod syncshelf;
mod syncstore;
mod syncup;
mod syncweb;
mod syncwt;
mod text;
mod trash;
mod util;
mod watch;
mod workspace;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::runtime::Runtime;

use crate::pathsafe::{resolve, Access};
use crate::svccore::{spawn_tick, Core};
use crate::util::{lock, str_of};

pub use crate::link::{LinkOptions, LinkSender, LocalLink};
pub use crate::ptyhost::{EndCfg, PtyStatus, PtydConfig};
pub use crate::svccore::LogFn;
pub use crate::synckey::{code_from_stored, generate_stored, kid_from_stored, stored_from_code};

/// Gives the sync key's stored form (`v1.<kid>.<b64url>`), `Ok(None)` when there is none, or
/// `Err` when it cannot be read now (a locked keychain). Called lazily, never with a lock held.
pub type SyncKeyFn = Arc<dyn Fn() -> Result<Option<String>, String> + Send + Sync>;

/// Secrets the host keeps in the OS keychain for the services (the GitHub token, name
/// `"github"`). Called lazily (a keychain prompt must not appear at start), never with a services
/// lock held; values are never logged.
pub trait SecretStore: Send + Sync {
    fn load(&self, name: &str) -> Result<Option<String>, String>;
    fn store(&self, name: &str, value: &str) -> Result<(), String>;
    fn forget(&self, name: &str) -> Result<(), String>;
}

/// How to start the services.
pub struct Config {
    /// Where `config.json` (the machine id) lives.
    pub config_dir: PathBuf,
    /// `<data>/workspaces/…` is created under it.
    pub data_dir: PathBuf,
    pub version: String,
    /// Where log lines go; `None` → stderr.
    pub log: Option<LogFn>,
}

/// The running services. Clones share them; the last one dropped stops them.
#[derive(Clone)]
pub struct Services {
    inner: Arc<Inner>,
}

struct Inner {
    core: Arc<Core>,
    rt: Mutex<Option<Runtime>>,
}

impl Drop for Inner {
    /// Never drops the runtime normally: that panics inside an async context.
    fn drop(&mut self) {
        let rt = lock(&self.rt).take();
        if let Some(rt) = rt {
            self.core.stop();
            rt.shutdown_background();
        }
    }
}

/// A folder opened as a workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedFolder {
    pub ws: String,
    pub name: String,
    pub root: PathBuf,
}

/// Why the host flushes ([`Services::flush_all_kind`], 2.4, C4.4): the full scrollback and the
/// server copy are put only at Quit and Exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlushKind {
    Quit,
    Exit,
    EndSession,
    Suspend,
    Sleep,
}

/// Creates the runtime (2 workers, threads "tp-svc") and starts the maintenance thread and the
/// automatic sync. Never blocks on the runtime (the host may be inside another one).
pub fn start(cfg: Config) -> Result<Services, String> {
    let Config {
        config_dir,
        data_dir,
        version,
        log,
    } = cfg;
    let log = log.unwrap_or_else(stderr_log);
    let core = Arc::new(Core::new(config_dir, data_dir, version, log));
    let built = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("tp-svc")
        .enable_all()
        .build();
    let rt = match built {
        Ok(rt) => rt,
        Err(e) => return Err(format!("could not start the services runtime: {e}")),
    };
    if let Err(e) = spawn_tick(&core) {
        rt.shutdown_background();
        return Err(e);
    }
    syncauto::start(&core);
    syncmirror::start(&core);
    syncshelf::start(&core);
    syncclaude::start(&core);
    synchandoff::start(&core);
    syncweb::start(&core);
    syncpub::start(&core);
    let inner = Inner {
        core,
        rt: Mutex::new(Some(rt)),
    };
    Ok(Services {
        inner: Arc::new(inner),
    })
}

fn stderr_log() -> LogFn {
    Arc::new(|line: &str| {
        let _ = writeln!(std::io::stderr(), "{line}");
    })
}

impl Services {
    /// An in-process engine link (M6, D5): the svc line protocol after `auth`, without a pipe.
    /// Returns the link and its `ready` frame. Dropping the link is a disconnect. An error once
    /// the services stopped.
    pub fn attach_local(&self, opts: LinkOptions) -> Result<(LocalLink, Value), String> {
        let handle = {
            let rt = lock(&self.inner.rt);
            let Some(rt) = rt.as_ref() else {
                return Err("the services are stopped".to_string());
            };
            rt.handle().clone()
        };
        if self.inner.core.is_stopping() {
            return Err("the services are stopped".to_string());
        }
        Ok(LocalLink::attach(&self.inner.core, handle, opts))
    }

    /// `workspace.open` for the host (no room).
    pub fn open_folder(&self, path: &Path) -> Result<OpenedFolder, String> {
        match workspace::open_folder(&self.inner.core, path) {
            Ok(info) => Ok(opened(&info)),
            Err(e) => Err(e.message),
        }
    }

    /// The newest Recent workspace whose root still exists.
    pub fn last_workspace(&self) -> Option<OpenedFolder> {
        let (ws, name, root) = workspace::recent_existing(&self.inner.core)?;
        Some(OpenedFolder { ws, name, root })
    }

    /// The machine's focus (`workspace.focus`, the folder every device mirrors) when it names a
    /// workspace whose root still exists.
    pub fn focused_workspace(&self) -> Option<OpenedFolder> {
        let (ws, name, root) = workspace::focused_existing(&self.inner.core)?;
        Some(OpenedFolder { ws, name, root })
    }

    /// Confines `path` to the workspace `ws` (as a read): for the host's "reveal".
    pub fn resolve_path(&self, ws: &str, path: &str) -> Result<PathBuf, String> {
        let w = match self.inner.core.workspace_by_id(ws) {
            Ok(w) => w,
            Err(e) => return Err(e.message),
        };
        match resolve(&w, path, Access::Read) {
            Ok(resolved) => Ok(resolved.path),
            Err(e) => Err(e.message),
        }
    }

    /// Where the sync key comes from: stored now, called on the first use of the key (and again
    /// at most once a minute while it fails).
    pub fn set_key_provider(&self, f: SyncKeyFn) {
        syncstore::set_provider(&self.inner.core, f);
    }

    /// Where the GitHub token is kept (`git.github.setToken`): read on its first use, not now.
    /// Without one (the `tp-door` binary), `setToken` gives E_GH_NOSTORE.
    pub fn set_secret_store(&self, store: Arc<dyn SecretStore>) {
        github::set_store(&self.inner.core, store);
    }

    /// A new sync key (stored form), or none. Returns its kid. When the kid changes, what was
    /// received with the old key is forgotten; then a fetch runs and every open window hears
    /// `sync.changed {reason:"key"}`. Blocking (file writes): call it off the async runtime.
    pub fn set_sync_key(&self, stored: Option<&str>) -> Result<Option<String>, String> {
        syncstore::set_key(&self.inner.core, stored)
    }

    /// Rotates the sync key (§11.3): the server must be reachable; its sync data is reset, the
    /// new key replaces the old one and this computer's uploads and received uploads are
    /// forgotten. Returns the new kid. Blocking (network): call it off the async runtime.
    pub fn rotate_sync_key(&self, stored: &str) -> Result<String, String> {
        syncstore::rotate_key(&self.inner.core, stored)
    }

    /// Starts finding (or launching) the terminal host, and keeps it connected (§6.3). Call it
    /// once, after [`start`]; until then every `pty.*` call fails with E_PTYHOST.
    pub fn set_ptyd(&self, cfg: PtydConfig) -> Result<(), String> {
        let rt = lock(&self.inner.rt);
        let Some(rt) = rt.as_ref() else {
            return Err("the services are stopped".to_string());
        };
        ptyhost::start(&self.inner.core, rt.handle(), cfg)
    }

    /// What the tray shows: the terminal host and the running and dormant terminals.
    pub fn pty_status(&self) -> PtyStatus {
        let core = &self.inner.core;
        let status = core.host.status();
        let (live, dormant) = ptysess::counts(core);
        PtyStatus {
            mode: status.mode,
            version: status.version,
            live,
            dormant,
        }
    }

    /// The pids of the terminal hosts (D15: `proc.kill` refuses them): the connected one, and
    /// every live termpocket-ptyd of this data folder. Reads the info files: call it off the
    /// runtime's workers.
    pub fn ptyd_pids(&self) -> Vec<u32> {
        let core = &self.inner.core;
        let status = core.host.status();
        let mut pids = Vec::new();
        if status.mode != "none" {
            if let Ok(pid) = u32::try_from(status.pid) {
                if pid > 0 {
                    pids.push(pid);
                }
            }
        }
        for info in ptyhost::live_ptyds(&core.data_dir) {
            if !pids.contains(&info.pid) {
                pids.push(info.pid);
            }
        }
        pids
    }

    /// App quit, before the engine link goes away: a last copy of the terminals whose output
    /// moved goes to the terminal shelf (PROTOCOL.md §10.15.1), waiting at most `budget`.
    pub fn flush_shelf(&self, budget: std::time::Duration) {
        syncshelf::flush(&self.inner.core, budget);
    }

    /// App quit, after [`Services::flush_shelf`]: the server copy's dirty trees are put (the last
    /// manifest is reused; PROTOCOL.md §10.15.2), waiting at most `budget`.
    pub fn flush_web(&self, budget: std::time::Duration) {
        syncweb::flush(&self.inner.core, budget);
    }

    /// Every flush within `budget`, as at Quit (2.4, C4.4). Returns (done, left).
    pub fn flush_all(&self, budget: Duration) -> (u32, u32) {
        self.flush_all_kind(budget, FlushKind::Quit)
    }

    /// Every flush within `budget`, for `kind` (2.4, C4.4): the active links' uploads, the
    /// transcript tails and the shelf tails in parallel (not limited by the upload bucket
    /// meanwhile), then at Quit and Exit with 3 s left the full scrollback and the server copy.
    /// A second call while one runs waits for it and returns its result. Returns the links'
    /// (done, left).
    pub fn flush_all_kind(&self, budget: Duration, kind: FlushKind) -> (u32, u32) {
        flush_core(&self.inner.core, budget, kind)
    }

    /// Unseeded checkouts plus links with changes not uploaded yet (2.4, C2), for the Quit
    /// warning.
    pub fn handoff_pending(&self) -> u32 {
        syncpub::pending(&self.inner.core)
    }

    /// Stops the watchers and the runtime (without blocking on it). Safe to call twice.
    pub fn shutdown(&self) {
        let rt = lock(&self.inner.rt).take();
        let Some(rt) = rt else {
            return;
        };
        let core = &self.inner.core;
        core.stop();
        for w in core.loaded() {
            watch::stop(&w);
        }
        rt.shutdown_background();
        core.log("stopped");
    }
}

/// Ends every terminal (§6.10): each live termpocket-ptyd and a live Node terminal host get
/// `shutdown`, then the saved terminals of hosts that are gone are deleted. Needs no running
/// services. Returns "stopped" or "none".
pub fn end_all_terminals(cfg: &EndCfg) -> Result<String, String> {
    ptyhost::end_all(cfg)
}

/// `tp-door --launch-probe`: starts `exe` the way the services start termpocket-ptyd (outside
/// every job, §6.1), with its folders under `scratch` (never the real ones), and returns
/// `{"inJob","method","pid"}`. The started process keeps running.
pub fn launch_probe(exe: &Path, scratch: &Path) -> Result<Value, String> {
    let home = scratch.join("home");
    let data = scratch.join("data");
    for dir in [&home, &data] {
        if let Err(e) = std::fs::create_dir_all(dir) {
            return Err(format!("could not create {}: {e}", util::display(dir)));
        }
    }
    let mut args = vec!["--home".to_string(), util::display(&home)];
    args.extend(["--data".to_string(), util::display(&data)]);
    args.extend(["--log-dir".to_string(), util::display(&data.join("logs"))]);
    let launched = ptylaunch::launch_detached(exe, &args, scratch)?;
    let (pid, method) = (launched.pid, launched.method);
    let found = json!({"inJob": launched.in_job, "method": method, "pid": pid});
    Ok(found)
}

/// The git the services use and its version (`<path> (git version 2.47.1)`), for host.log.
pub fn git_check() -> Result<String, String> {
    let path = git::git_path()?;
    let cwd = std::env::temp_dir();
    let timeout = std::time::Duration::from_secs(10);
    let out = git::run_git(&cwd, &["--version"], None, timeout, git::OnTimeout::Kill);
    let out = out.map_err(|e| e.message)?;
    if out.code != 0 {
        let why = out.stderr.trim();
        return Err(format!("{} --version failed: {why}", util::display(&path)));
    }
    let version = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok(format!("{} ({version})", util::display(&path)))
}

fn opened(info: &Value) -> OpenedFolder {
    let root = info["roots"][0].as_str().unwrap_or_default();
    OpenedFolder {
        ws: str_of(info, "ws").to_string(),
        name: str_of(info, "name").to_string(),
        root: PathBuf::from(root),
    }
}

// ---- flush_all (2.4, C4.4) -------------------------------------------------------------------

/// Full scrollback and the server copy need this much of the budget left.
const FULL_MIN: Duration = Duration::from_secs(3);

/// Every flush of `kind` within `budget` (C4.4): [`Services::flush_all_kind`] and
/// `sync.handoff.flush` (as Quit) share it, one at a time. Returns the links' (done, left).
pub(crate) fn flush_core(core: &Arc<Core>, budget: Duration, kind: FlushKind) -> (u32, u32) {
    run_flush(&core.flush, budget, kind, flush_steps(core, kind))
}

/// The `why` of the shelf's and the conversations' last copies for `kind`.
fn flush_why(kind: FlushKind) -> &'static str {
    match kind {
        FlushKind::Quit => "quit",
        FlushKind::Exit => "exit",
        FlushKind::EndSession => "shutdown",
        FlushKind::Suspend | FlushKind::Sleep => "sleep",
    }
}

/// One flush step: gets the time left, returns (done, left).
type Step = Box<dyn Fn(Duration) -> (u32, u32) + Send>;

/// Opens the flush window of the upload pace until a deadline (`Some`), or closes it (`None`).
type WindowFn = Box<dyn Fn(Option<Instant>) + Send>;

/// The steps of a flush.
struct FlushSteps {
    /// Only the flush that runs the steps opens and closes it: a second caller that waits for
    /// that flush leaves it alone.
    window: WindowFn,
    auto: Step,
    claude: Step,
    shelf: Step,
    full: Step,
    web: Step,
}

fn flush_steps(core: &Arc<Core>, kind: FlushKind) -> FlushSteps {
    let why = flush_why(kind);
    let c = Arc::clone(core);
    let window: WindowFn = Box::new(move |until| syncpace::flush_window(&c, until));
    let c = Arc::clone(core);
    let auto: Step = Box::new(move |budget| syncauto::flush(&c, budget));
    let c = Arc::clone(core);
    let claude: Step = Box::new(move |budget| {
        syncclaude::flush_as(&c, budget, why);
        (0, 0)
    });
    let c = Arc::clone(core);
    let shelf: Step = Box::new(move |budget| {
        syncshelf::flush_closing(&c, budget, why);
        (0, 0)
    });
    let c = Arc::clone(core);
    let full: Step = Box::new(move |budget| {
        syncshelf::flush_full(&c, budget);
        (0, 0)
    });
    let c = Arc::clone(core);
    let web: Step = Box::new(move |budget| {
        syncweb::flush(&c, budget);
        (0, 0)
    });
    FlushSteps {
        window,
        auto,
        claude,
        shelf,
        full,
        web,
    }
}

/// One flush at a time: a second caller waits for the running one and gets its result.
#[derive(Default)]
pub(crate) struct FlushGate {
    state: Mutex<GateState>,
    done: Condvar,
}

#[derive(Default)]
struct GateState {
    running: bool,
    /// Flushes finished, and the result of the last one.
    round: u64,
    last: (u32, u32),
}

/// What a flush that did not finish reports: nothing done, something left.
const NOT_DONE: (u32, u32) = (0, 1);

/// Runs `steps` within `budget` (C4.4), or waits for the flush that runs (at most `budget`)
/// and returns its result.
fn run_flush(gate: &FlushGate, budget: Duration, kind: FlushKind, steps: FlushSteps) -> (u32, u32) {
    let deadline = Instant::now() + budget;
    {
        let mut g = lock(&gate.state);
        if g.running {
            let round = g.round;
            while g.running && g.round == round {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return NOT_DONE;
                }
                let waited = gate.done.wait_timeout(g, left);
                g = waited.unwrap_or_else(PoisonError::into_inner).0;
            }
            return g.last;
        }
        g.running = true;
    }
    let out = flush_now(deadline, kind, steps);
    {
        let mut g = lock(&gate.state);
        g.running = false;
        g.round += 1;
        g.last = out;
    }
    gate.done.notify_all();
    out
}

/// The links, transcripts and shelf workers in parallel (class Flush), each with the time left;
/// then, at Quit and Exit with 3 s left, the full scrollback and the server copy. A worker still
/// running at the deadline is left to finish on its own. The flush window is open meanwhile.
fn flush_now(deadline: Instant, kind: FlushKind, steps: FlushSteps) -> (u32, u32) {
    let left = || deadline.saturating_duration_since(Instant::now());
    let FlushSteps {
        window,
        auto,
        claude,
        shelf,
        full,
        web,
    } = steps;
    window(Some(deadline));
    let (tx, rx) = std::sync::mpsc::channel::<(usize, (u32, u32))>();
    let mut started = 0;
    for (i, step) in [auto, claude, shelf].into_iter().enumerate() {
        let tx = tx.clone();
        let budget = left();
        let spawned = std::thread::Builder::new()
            .name("tp-flush".to_string())
            .spawn(move || {
                let out = syncpace::with_class(syncpace::Class::Flush, || step(budget));
                let _ = tx.send((i, out));
            });
        if spawned.is_ok() {
            started += 1;
        }
    }
    drop(tx);
    let mut links = NOT_DONE;
    for _ in 0..started {
        match rx.recv_timeout(left()) {
            Ok((0, out)) => links = out,
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let at_end = matches!(kind, FlushKind::Quit | FlushKind::Exit);
    if at_end && left() >= FULL_MIN {
        syncpace::with_class(syncpace::Class::Flush, || full(left()));
        let rest = left();
        if !rest.is_zero() {
            syncpace::with_class(syncpace::Class::Flush, || web(rest));
        }
    }
    window(None);
    links
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svccore::TEST_MACHINE;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn assert_send_sync<T: Send + Sync>() {}

    fn config(name: &str) -> (Config, PathBuf) {
        let base = std::env::temp_dir().join(format!("tp-svc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let config_dir = base.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let body = json!({"machineId": TEST_MACHINE}).to_string();
        std::fs::write(config_dir.join("config.json"), body).unwrap();
        let log: LogFn = Arc::new(|_: &str| {});
        let cfg = Config {
            config_dir,
            data_dir: base.join("data"),
            version: "0".to_string(),
            log: Some(log),
        };
        (cfg, base)
    }

    #[test]
    fn services_are_send_and_sync() {
        assert_send_sync::<Services>();
    }

    #[test]
    fn terminals_without_a_host() {
        let (cfg, base) = config("lib-pty");
        let services = start(cfg).unwrap();
        let status = services.pty_status();
        assert_eq!(status.mode, "none");
        assert_eq!((status.live, status.dormant), (0, 0));
        let none = services.ptyd_pids().is_empty();
        assert!(none, "no terminal host to protect");
        // No exe and no live host: the ensure finds nothing and retries later.
        let ptyd = PtydConfig {
            exe: None,
            version: "2.0.0".to_string(),
            config_dir: base.join("config"),
            plain_child: true,
        };
        services.set_ptyd(ptyd.clone()).unwrap();
        assert!(services.set_ptyd(ptyd.clone()).is_err());
        services.shutdown();
        assert!(services.set_ptyd(ptyd).is_err());
        let end = EndCfg {
            config_dir: base.join("config"),
            data_dir: base.join("data"),
            log: None,
        };
        assert_eq!(end_all_terminals(&end).unwrap(), "none");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn start_open_resolve_and_shutdown() {
        let (cfg, base) = config("lib-start");
        let services = start(cfg).unwrap();
        assert!(services.last_workspace().is_none());
        let proj = base.join("proj");
        std::fs::create_dir_all(proj.join("src")).unwrap();
        let opened = services.open_folder(&proj).unwrap();
        assert_eq!(opened.name, "proj");
        assert_eq!(opened.root, dunce::canonicalize(&proj).unwrap());
        assert_eq!(services.last_workspace(), Some(opened.clone()));
        let inside = services.resolve_path(&opened.ws, "src/a.txt").unwrap();
        assert_eq!(inside, opened.root.join("src").join("a.txt"));
        assert!(services.resolve_path(&opened.ws, "../x").is_err());
        assert!(services.resolve_path("../../x", "a").is_err());
        assert!(services.open_folder(&base.join("missing")).is_err());
        services.shutdown();
        services.shutdown();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_cold_start_prefers_the_focused_folder() {
        let (cfg, base) = config("lib-focus");
        let services = start(cfg).unwrap();
        let one = base.join("one");
        let two = base.join("two");
        std::fs::create_dir_all(&one).unwrap();
        std::fs::create_dir_all(&two).unwrap();
        let first = services.open_folder(&one).unwrap();
        let second = services.open_folder(&two).unwrap();
        assert!(services.focused_workspace().is_none());
        let me = svccore::Caller::test(1, "c1");
        focus::focus(&services.inner.core, &json!({"ws": first.ws}), &me).unwrap();
        assert_eq!(services.last_workspace(), Some(second));
        assert_eq!(services.focused_workspace(), Some(first));
        // A focused folder that is gone gives none: the host falls back to Recent.
        std::fs::remove_dir_all(&one).unwrap();
        assert!(services.focused_workspace().is_none());
        services.shutdown();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn sync_keys_through_the_services() {
        let (cfg, base) = config("lib-sync");
        let services = start(cfg).unwrap();
        let stored = generate_stored().unwrap();
        let kid = kid_from_stored(&stored).unwrap();
        let code = code_from_stored(&stored).unwrap();
        assert_eq!(stored_from_code(&code).unwrap(), stored);
        let given = stored.clone();
        services.set_key_provider(Arc::new(move || -> Result<Option<String>, String> {
            Ok(Some(given.clone()))
        }));
        let state = syncstore::key_state(&services.inner.core);
        assert_eq!(state, json!({"state": "set", "kid": kid}));
        assert_eq!(services.set_sync_key(None).unwrap(), None);
        assert_eq!(services.set_sync_key(Some(&stored)).unwrap(), Some(kid));
        assert!(services.set_sync_key(Some("v1.x.y")).is_err());
        let next = generate_stored().unwrap();
        let e = services.rotate_sync_key(&next).unwrap_err();
        assert!(e.contains("reachable"));
        if let Ok(line) = git_check() {
            assert!(line.contains("git version"));
        }
        services.shutdown();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn engines_attach_in_process() {
        let (cfg, base) = config("lib-local");
        let services = start(cfg).unwrap();
        let opts = LinkOptions { serves_net: false };
        let (mut link, ready) = services.attach_local(opts).unwrap();
        assert_eq!(ready["t"], "ready");
        assert!(services.inner.core.has_link(link.id()));
        let client = json!({"id": "c1", "via": "direct", "local": true});
        let call = json!({"op": "call", "id": 7, "m": "fs.roots", "p": {}, "client": client});
        link.send(&call.to_string());
        let mut builder = tokio::runtime::Builder::new_current_thread();
        let rt = builder.enable_all().build().unwrap();
        let wait = std::time::Duration::from_secs(10);
        let line = rt.block_on(async { tokio::time::timeout(wait, link.recv()).await });
        let res: Value = serde_json::from_str(&line.unwrap().unwrap()).unwrap();
        assert_eq!(res["id"], 7);
        assert_eq!(res["ok"], true);
        services.shutdown();
        assert!(rt.block_on(link.recv()).is_none());
        assert!(services.attach_local(opts).is_err());
        drop(link);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Fake flush steps: each sleeps `ms[i]` and counts its calls in `calls[i]` (auto, claude,
    /// shelf, full, web); auto returns (3, 1).
    fn fake_steps(ms: [u64; 5], calls: &Arc<[AtomicU32; 5]>) -> FlushSteps {
        let step = |i: usize| -> Step {
            let calls = Arc::clone(calls);
            let wait = Duration::from_millis(ms[i]);
            Box::new(move |_: Duration| {
                calls[i].fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(wait);
                match i {
                    0 => (3, 1),
                    _ => (0, 0),
                }
            })
        };
        FlushSteps {
            window: Box::new(|_| {}),
            auto: step(0),
            claude: step(1),
            shelf: step(2),
            full: step(3),
            web: step(4),
        }
    }

    /// Five call counters at zero.
    fn zeros() -> Arc<[AtomicU32; 5]> {
        Arc::new(std::array::from_fn(|_| AtomicU32::new(0)))
    }

    fn counts(calls: &[AtomicU32; 5]) -> Vec<u32> {
        calls.iter().map(|c| c.load(Ordering::SeqCst)).collect()
    }

    #[test]
    fn flush_all_runs_three_workers_at_once_and_the_rest_only_at_quit() {
        let calls = zeros();
        let gate = FlushGate::default();
        let started = Instant::now();
        let steps = fake_steps([300, 300, 300, 0, 0], &calls);
        let out = run_flush(&gate, Duration::from_secs(8), FlushKind::Quit, steps);
        assert_eq!(out, (3, 1));
        // In parallel.
        assert!(started.elapsed() < Duration::from_millis(800));
        assert_eq!(counts(&calls), vec![1, 1, 1, 1, 1]);
        // Not at the end of a session, at a suspend or a sleep.
        for kind in [FlushKind::EndSession, FlushKind::Suspend, FlushKind::Sleep] {
            let steps = fake_steps([0; 5], &calls);
            run_flush(&gate, Duration::from_secs(5), kind, steps);
        }
        assert_eq!(counts(&calls), vec![4, 4, 4, 1, 1]);
        // At Exit, only with 3 s left.
        let steps = fake_steps([0; 5], &calls);
        run_flush(&gate, Duration::from_secs(2), FlushKind::Exit, steps);
        assert_eq!(counts(&calls), vec![5, 5, 5, 1, 1]);
        let steps = fake_steps([0; 5], &calls);
        run_flush(&gate, Duration::from_secs(4), FlushKind::Exit, steps);
        assert_eq!(counts(&calls), vec![6, 6, 6, 2, 2]);
    }

    #[test]
    fn flush_all_keeps_its_deadline_and_a_second_call_joins() {
        let calls = zeros();
        let gate = FlushGate::default();
        // A step that overruns (a seed, a slow relay): the flush returns at its deadline.
        let started = Instant::now();
        let steps = fake_steps([3000, 0, 0, 0, 0], &calls);
        let out = run_flush(&gate, Duration::from_millis(400), FlushKind::Quit, steps);
        assert_eq!(out, NOT_DONE);
        assert!(started.elapsed() < Duration::from_millis(1500));
        let full = counts(&calls)[3];
        assert_eq!(full, 0, "no full scrollback without 3 s left");
        // Two at once: the second waits for the first and gets its result.
        let calls = zeros();
        let results = Mutex::new(Vec::new());
        std::thread::scope(|s| {
            s.spawn(|| {
                let steps = fake_steps([400, 0, 0, 0, 0], &calls);
                let out = run_flush(&gate, Duration::from_secs(2), FlushKind::Suspend, steps);
                lock(&results).push(out);
            });
            std::thread::sleep(Duration::from_millis(100));
            s.spawn(|| {
                let steps = fake_steps([0; 5], &calls);
                let out = run_flush(&gate, Duration::from_secs(2), FlushKind::Suspend, steps);
                lock(&results).push(out);
            });
        });
        assert_eq!(*lock(&results), vec![(3, 1), (3, 1)]);
        assert_eq!(counts(&calls)[0], 1, "the second call ran nothing");
        // A joiner whose own budget ends first gives up.
        let steps = fake_steps([800, 0, 0, 0, 0], &calls);
        std::thread::scope(|s| {
            s.spawn(|| run_flush(&gate, Duration::from_secs(2), FlushKind::Sleep, steps));
            std::thread::sleep(Duration::from_millis(100));
            let short = fake_steps([0; 5], &calls);
            let out = run_flush(&gate, Duration::from_millis(100), FlushKind::Sleep, short);
            assert_eq!(out, NOT_DONE);
        });
    }

    #[test]
    fn only_the_running_flush_opens_and_closes_the_window() {
        type Seen = Vec<(&'static str, Option<Instant>)>;
        let calls = zeros();
        let gate = FlushGate::default();
        let seen: Arc<Mutex<Seen>> = Arc::default();
        let window = |who: &'static str| -> WindowFn {
            let seen = Arc::clone(&seen);
            Box::new(move |until| lock(&seen).push((who, until)))
        };
        let started = Instant::now();
        std::thread::scope(|s| {
            // Quit's 8 s flush runs; a sleep (here 100 ms) joins it and gives up first.
            s.spawn(|| {
                let mut steps = fake_steps([600, 0, 0, 0, 0], &calls);
                steps.window = window("quit");
                run_flush(&gate, Duration::from_secs(8), FlushKind::Quit, steps)
            });
            for _ in 0..400 {
                if !lock(&seen).is_empty() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let mut short = fake_steps([0; 5], &calls);
            short.window = window("sleep");
            let out = run_flush(&gate, Duration::from_millis(100), FlushKind::Sleep, short);
            assert_eq!(out, NOT_DONE);
            // The flush still runs: its window is still open, until Quit's own deadline.
            let now = lock(&seen).clone();
            assert_eq!(now.len(), 1, "{now:?}");
            assert_eq!(now[0].0, "quit");
            let open = now[0].1.unwrap().saturating_duration_since(started);
            assert!(open >= Duration::from_secs(7), "shortened: {open:?}");
        });
        // Closed once, by Quit at its end; the joiner ran nothing.
        let all = lock(&seen).clone();
        let who: Vec<_> = all.iter().map(|(w, t)| (*w, t.is_some())).collect();
        assert_eq!(who, [("quit", true), ("quit", false)]);
        assert_eq!(counts(&calls)[0], 1);
    }

    #[test]
    fn the_last_clone_can_be_dropped_inside_a_runtime() {
        let (cfg, base) = config("lib-drop");
        let services = start(cfg).unwrap();
        let clone = services.clone();
        drop(services);
        let mut builder = tokio::runtime::Builder::new_current_thread();
        let rt = builder.enable_all().build().unwrap();
        rt.block_on(async move { drop(clone) });
        let _ = std::fs::remove_dir_all(&base);
    }
}
