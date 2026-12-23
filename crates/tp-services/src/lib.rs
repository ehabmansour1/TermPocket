//! TermPocket file services: workspaces, files, search, git, shared state and unsaved buffers.
//!
//! The desktop host runs them in-process ([`start`]) and hands the pipe name and secret to the
//! engine ([`Services::handoff_line`]), which forwards its clients' `fs.*`, `git.*`,
//! `workspace.*`, `state.*` and `buffer.*` calls over that pipe. `tp-svc` runs them alone, for
//! the conformance suite.

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

mod auth;
mod buffer;
mod error;
mod fs;
mod git;
mod gitparse;
mod params;
mod pathsafe;
mod pipe;
mod ptylinks;
mod rooms;
mod rpc;
mod search;
mod state;
mod svccore;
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

pub use crate::svccore::LogFn;

/// How to start the services.
pub struct Config {
    /// Where `config.json` (the machine id) lives.
    pub config_dir: PathBuf,
    /// `<data>/workspaces/…` is created under it.
    pub data_dir: PathBuf,
    /// The pipe name; `None` → the default one for this user and config folder.
    pub pipe: Option<String>,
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
    secret: String,
}

impl Drop for Inner {
    /// Never drops the runtime normally: that panics inside an async context.
    fn drop(&mut self) {
        let rt = lock(&self.rt).take();
        if let Some(rt) = rt {
            self.core.stop();
            rt.shutdown_background();
            remove_socket(&self.pipe);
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

/// Creates the runtime (2 workers, threads "tp-svc"), binds the pipe, spawns the accept loop and
/// the maintenance thread. Never blocks on the runtime (the host may be inside another one).
pub fn start(cfg: Config) -> Result<Services, String> {
    let Config {
        config_dir,
        data_dir,
        pipe,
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
    let bound = {
        let _entered = rt.enter();
        pipe::bind(&pipe)
    };
    let listener = match bound {
        Ok(listener) => listener,
        Err(e) => {
            rt.shutdown_background();
            return Err(e);
        }
    };
    if let Err(e) = spawn_tick(&core) {
        rt.shutdown_background();
        return Err(e);
    }
    let shared = Arc::new(secret.clone());
    rt.spawn(pipe::accept_loop(Arc::clone(&core), listener, shared));
    core.log(&format!("listening on {pipe}"));
    let inner = Inner {
        core,
        rt: Mutex::new(Some(rt)),
        pipe,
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

    /// `{"t":"svc","pipe":…,"secret":…}\n`: contains the secret, so never log it.
    pub fn handoff_line(&self) -> String {
        let inner = &self.inner;
        let frame = json!({"t": "svc", "pipe": inner.pipe, "secret": inner.secret});
        to_line(&frame).unwrap_or_default()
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
        remove_socket(&self.inner.pipe);
        core.log("stopped");
    }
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
    fn start_open_resolve_and_shutdown() {
        let (cfg, base) = config("lib-start");
        let pipe = cfg.pipe.clone();
        let services = start(cfg).unwrap();
        assert_eq!(Some(services.pipe().to_string()), pipe);
        let line = services.handoff_line();
        assert!(line.ends_with('\n'));
        let handoff: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(handoff["t"], "svc");
        assert_eq!(handoff["pipe"], services.pipe());
        assert_eq!(handoff["secret"].as_str().unwrap().len(), 43);
        let again = Config {
            config_dir: base.join("other"),
            data_dir: base.join("other"),
            pipe,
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
