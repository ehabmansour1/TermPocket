//! TermPocket file services: workspaces, files, search, git, shared state and unsaved buffers.
//!
//! The desktop host runs them in-process ([`start`]) and hands the pipe name and secret to the
//! engine ([`Services::handoff_line`]), which forwards its clients' `fs.*`, `git.*`,
//! `workspace.*`, `state.*`, `buffer.*`, `sync.*` and `pty.*` calls over that pipe. The terminals
//! run in termpocket-ptyd (or, as a fallback, the engine's Node host); the services find or start
//! it ([`Services::set_ptyd`]) and serve the engine's `pty.*` calls. `tp-svc` runs them alone,
//! for the conformance suite.
//!
//! From M6 the app host does not bind the pipe ([`Config::bind_pipe`] false): its door
//! (tp-door) attaches in-process links ([`Services::attach_local`]) and serves the engine itself.

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

mod applylog;
mod auth;
mod buffer;
mod error;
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
mod pipe;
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
mod syncfmt;
mod syncget;
mod syncgit;
mod synckey;
mod synclive;
mod syncnet;
mod syncstore;
mod syncup;
mod text;
mod trash;
mod util;
mod watch;
mod workspace;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::runtime::Runtime;

use crate::pathsafe::{resolve, Access};
use crate::svccore::{spawn_tick, to_line, Core};
use crate::util::{lock, str_of};

pub use crate::auth::default_pipe_name;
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
    /// The pipe name; `None` → the default one for this user and config folder.
    pub pipe: Option<String>,
    /// Bind the pipe and accept engines on it (`tp-svc`: true). The app host (M6) passes false:
    /// its door binds the engine's pipe and attaches in-process links instead.
    pub bind_pipe: bool,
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
    pipe: String,
    /// The pipe is bound (`Config::bind_pipe`).
    bound: bool,
    secret: String,
}

impl Drop for Inner {
    /// Never drops the runtime normally: that panics inside an async context.
    fn drop(&mut self) {
        let rt = lock(&self.rt).take();
        if let Some(rt) = rt {
            self.core.stop();
            rt.shutdown_background();
            if self.bound {
                remove_socket(&self.pipe);
            }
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

/// Creates the runtime (2 workers, threads "tp-svc"), binds the pipe (with `bind_pipe`), spawns
/// the accept loop and the maintenance thread. Never blocks on the runtime (the host may be
/// inside another one).
pub fn start(cfg: Config) -> Result<Services, String> {
    let Config {
        config_dir,
        data_dir,
        pipe,
        bind_pipe,
        version,
        log,
    } = cfg;
    let pipe = pipe.unwrap_or_else(|| auth::default_pipe_name(&config_dir));
    let log = log.unwrap_or_else(stderr_log);
    let secret = auth::new_secret()?;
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
    let listener = if bind_pipe {
        let bound = {
            let _entered = rt.enter();
            pipe::bind(&pipe)
        };
        match bound {
            Ok(listener) => Some(listener),
            Err(e) => {
                rt.shutdown_background();
                return Err(e);
            }
        }
    } else {
        None
    };
    if let Err(e) = spawn_tick(&core) {
        rt.shutdown_background();
        return Err(e);
    }
    syncauto::start(&core);
    if let Some(listener) = listener {
        let shared = Arc::new(secret.clone());
        rt.spawn(pipe::accept_loop(Arc::clone(&core), listener, shared));
        core.log(&format!("listening on {pipe}"));
    }
    let inner = Inner {
        core,
        rt: Mutex::new(Some(rt)),
        pipe,
        bound: bind_pipe,
        secret,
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
    /// The pipe name (or socket path) the engine connects to.
    pub fn pipe(&self) -> &str {
        &self.inner.pipe
    }

    /// `{"t":"svc","pipe":…,"secret":…}\n`: contains the secret, so never log it. An error when
    /// the pipe is not bound (`bind_pipe` false: the door hands its own pipe to the engine).
    pub fn handoff_line(&self) -> Result<String, String> {
        let inner = &self.inner;
        if !inner.bound {
            return Err("the services pipe is not bound (the door serves the engine)".to_string());
        }
        let frame = json!({"t": "svc", "pipe": inner.pipe, "secret": inner.secret});
        to_line(&frame).ok_or_else(|| "could not encode the handoff line".to_string())
    }

    /// An in-process engine link (M6, D5): the svc line protocol after `auth`, without a pipe.
    /// Returns the link and the `ready` frame (as the pipe sends it). Dropping the link is a
    /// pipe disconnect. An error once the services stopped.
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
    /// Without one (`tp-svc`), `setToken` gives E_GH_NOSTORE.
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
        if self.inner.bound {
            remove_socket(&self.inner.pipe);
        }
        core.log("stopped");
    }
}

/// Ends every terminal (§6.10): each live termpocket-ptyd and a live Node terminal host get
/// `shutdown`, then the saved terminals of hosts that are gone are deleted. Needs no running
/// services. Returns "stopped" or "none".
pub fn end_all_terminals(cfg: &EndCfg) -> Result<String, String> {
    ptyhost::end_all(cfg)
}

/// `tp-svc --launch-probe`: starts `exe` the way the services start termpocket-ptyd (outside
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

/// The socket file goes with the services (a named pipe vanishes by itself).
#[cfg(unix)]
fn remove_socket(pipe: &str) {
    let _ = std::fs::remove_file(pipe);
}

#[cfg(not(unix))]
fn remove_socket(_pipe: &str) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svccore::{test_pipe_name, TEST_MACHINE};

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
            pipe: Some(test_pipe_name(name)),
            bind_pipe: true,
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
        let pipe = cfg.pipe.clone();
        let services = start(cfg).unwrap();
        assert_eq!(Some(services.pipe().to_string()), pipe);
        let line = services.handoff_line().unwrap();
        assert!(line.ends_with('\n'));
        let handoff: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(handoff["t"], "svc");
        assert_eq!(handoff["pipe"], services.pipe());
        assert_eq!(handoff["secret"].as_str().unwrap().len(), 43);
        let again = Config {
            config_dir: base.join("other"),
            data_dir: base.join("other"),
            pipe,
            bind_pipe: true,
            version: "0".to_string(),
            log: None,
        };
        assert!(start(again).is_err());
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
    fn without_the_pipe_engines_attach_in_process() {
        let (mut cfg, base) = config("lib-local");
        cfg.bind_pipe = false;
        let pipe = cfg.pipe.clone().unwrap();
        let services = start(cfg).unwrap();
        assert!(services.handoff_line().is_err());
        // The name stays free for the door.
        let (mut again, other_base) = config("lib-local-2");
        again.pipe = Some(pipe);
        let other = start(again).unwrap();
        assert!(other.handoff_line().is_ok());
        other.shutdown();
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
        let _ = std::fs::remove_dir_all(&other_base);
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
