//! The front door: tp-door in its Serve mode, in this process on its own runtime (m67 §2.7 M7,
//! D3). It serves the phone app, `/ws`, `/vscode`, pairing, devices and the monitor on the port
//! of config.json (8765 by default), and runs the relay client, the Upload/Get transport and the
//! windows helper. No Node runs any more.
//!
//! - [`DoorControl`] starts it (after the terminal host: §2.7 order), folds its managed lines into
//!   the host status ([`crate::hoststatus::parse_line`]), starts it again after a failed start (the
//!   port is in use, config.json is damaged: the `fatal` line says why) after 1, 2, 5 and then
//!   every 30 s, hands it the pairing answers ([`DoorControl::control`]) and stops it (Quit,
//!   Revert). migrate.rs drives it through [`crate::migrate::EngineControl`].
//! - [`parse_engine_args`]: the flags of the hidden `TermPocket engine --managed …` subcommand
//!   (headless.rs), the `tp-door` bin's (review RC11).
//! - [`web_root`], [`helper_dir`], [`exe_resource_dir`]: where the bundled files are.
//! - [`gc_engine_runtimes`]: the Node engine copies of older builds (`<runtime>/engine-*`) go at
//!   every start, unless a terminal host still runs from one (D13, review RC6).

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread;
use std::time::{Duration, Instant};

use tp_door::opts::Opts;
use tp_ipc::info::read_legacy;
use tp_ipc::util::{pid_alive, process_image};

use crate::append_log;
use crate::hoststatus::{parse_line, EngineEvent, EngineState, EngineStatus};
use crate::paths::Paths;
use crate::ptyd;

/// A development override of the phone app's folder (an absolute path, e.g. `<repo>/web`).
pub const WEB_DIR_ENV: &str = "TERMPOCKET_WEB_DIR";
/// The bundled phone app: `<resources>/web` (a web root holds `index.html`).
pub const WEB_DIR: &str = "web";
/// The bundled windows helper: `<resources>/helper` (winhelper.ps1, winhelper.cs; M6b).
pub const HELPER_DIR: &str = "helper";
/// host.log, when the build has no web folder.
pub const NO_WEB: &str =
    "the app pages are not served: no web folder in this build (set TERMPOCKET_WEB_DIR)";

/// The runtime copies of the Node engine (M1 to M6).
const ENGINE_PREFIX: &str = "engine-";
/// One start: how long the listener may take to bind.
const READY_WAIT: Duration = Duration::from_secs(60);
/// Delays before attempts 2, 3, 4 and every later one after a failed start.
const BACKOFF: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(30),
];
/// How long [`DoorControl::stop`] waits for the supervision thread (the door stops within 5 s).
const STOP_WAIT: Duration = Duration::from_secs(8);
const NO_SERVICES: &str = "File services are not running. Restart TermPocket from the tray.";
const NOT_RUNNING: &str = "The front door is not running";
const STOPPED: &str = "The front door stopped";
const NOT_IN_TIME: &str = "The front door did not start in time";
/// host.log: a live terminal host's program cannot be read, so nothing is removed.
const UNREADABLE: &str =
    "runtime: a live terminal host's program could not be read; engine copies kept";

/// What the front door is started with.
pub struct DoorSetup {
    pub paths: Paths,
    /// The app version (`ready`, `/healthz`; display only).
    pub version: String,
    /// The file services; None when they could not start (then neither can the door).
    pub services: Option<tp_services::Services>,
    /// The phone app's files ([`web_root`]); None: the app pages are not served.
    pub web_root: Option<PathBuf>,
    /// `<resources>/helper` (the windows helper).
    pub helper_dir: Option<PathBuf>,
    /// The door's log lines (`<logs>/engine.log`, D22).
    pub log: tp_door::LogFn,
}

/// Called with the new status after every change (never with a lock held).
pub type Listener = Box<dyn Fn(&EngineStatus) + Send + Sync>;

/// Starts, watches, restarts and stops the front door. Cheap to clone (shared state).
#[derive(Clone)]
pub struct DoorControl {
    inner: Arc<Inner>,
}

struct Inner {
    setup: DoorSetup,
    shared: Mutex<Shared>,
    changed: Condvar,
    listener: Listener,
}

#[derive(Default)]
struct Shared {
    status: EngineStatus,
    /// The host wants the front door running.
    wanted: bool,
    /// The supervision thread is alive.
    running: bool,
    /// The current door, once `tp_door::start` returned it. Never stopped or dropped while this
    /// lock is held: its stop waits for door tasks, which may be waiting for this lock.
    door: Option<tp_door::Door>,
    /// Failed starts since the last [`DoorControl::start`].
    crashes: u32,
    /// The `fatal` message of the current attempt.
    fatal: Option<String>,
    /// The current attempt: the lines of an earlier door are ignored.
    generation: u64,
    /// [`DoorControl::stop`] calls so far: a door one of them stopped is not waited on again,
    /// even when a start right after it made the door wanted again.
    stops: u64,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl DoorControl {
    pub fn new(setup: DoorSetup, listener: Listener) -> DoorControl {
        let inner = Inner {
            setup,
            shared: Mutex::new(Shared::default()),
            changed: Condvar::new(),
            listener,
        };
        DoorControl {
            inner: Arc::new(inner),
        }
    }

    pub fn status(&self) -> EngineStatus {
        self.shared().status.clone()
    }

    /// The host wants the front door running (it may be starting, or waiting to try again).
    pub fn is_wanted(&self) -> bool {
        self.shared().wanted
    }

    fn shared(&self) -> MutexGuard<'_, Shared> {
        lock(&self.inner.shared)
    }

    /// Wakes waiters, then tells the listener (without holding the lock).
    fn publish(&self, shared: MutexGuard<'_, Shared>) {
        let status = shared.status.clone();
        self.inner.changed.notify_all();
        drop(shared);
        (self.inner.listener)(&status);
    }

    fn log(&self, line: &str) {
        let file = self.inner.setup.paths.logs_dir.join("engine.log");
        append_log(&file, line);
    }

    /// Runs the front door (and keeps it running) until [`DoorControl::stop`].
    pub fn start(&self) -> Result<(), String> {
        if self.inner.setup.services.is_none() {
            return Err(NO_SERVICES.into());
        }
        let mut shared = self.shared();
        shared.wanted = true;
        shared.crashes = 0;
        if shared.running {
            return Ok(());
        }
        shared.running = true;
        shared.status.state = EngineState::Starting;
        self.publish(shared);
        let me = self.clone();
        // Not a `tp-door*` name: a panic here aborts the process (m67 D4), as on every host thread.
        let spawned = thread::Builder::new()
            .name("door-supervisor".into())
            .spawn(move || me.supervise());
        if let Err(e) = spawned {
            let mut shared = self.shared();
            shared.running = false;
            shared.wanted = false;
            shared.status.reset(EngineState::Stopped);
            self.publish(shared);
            return Err(format!("Cannot start the front door: {e}"));
        }
        Ok(())
    }

    /// One control line for the front door: the answer to a pairing request
    /// (`hoststatus::decide_line`).
    pub fn control(&self, line: &str) -> Result<(), String> {
        let door = self.shared().door.clone();
        let Some(door) = door else {
            return Err(NOT_RUNNING.into());
        };
        door.control(line);
        Ok(())
    }

    /// Stops the front door (its sockets close with 1001, the relay client and the helper stop;
    /// at most 5 s) and waits for the supervision thread. Terminals keep running.
    pub fn stop(&self) {
        let door = {
            let mut shared = self.shared();
            shared.wanted = false;
            shared.stops += 1;
            self.inner.changed.notify_all();
            shared.door.clone()
        };
        // Without the lock: the door's stop waits for its tasks, which may be in a line callback.
        // It also ends the supervision thread's wait for `ready`.
        if let Some(door) = door {
            door.stop();
        }
        let deadline = Instant::now() + STOP_WAIT;
        let mut shared = self.shared();
        while shared.running {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let waited = self.inner.changed.wait_timeout(shared, deadline - now);
            shared = waited.unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// Waits until the front door listens. Fails when a start fails or the door stops first, or
    /// on timeout.
    pub fn wait_ready(&self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        let mut shared = self.shared();
        loop {
            if shared.status.state == EngineState::Running {
                return Ok(());
            }
            if shared.crashes > 0 {
                let detail = shared.status.detail.clone();
                return Err(detail.unwrap_or_else(|| STOPPED.into()));
            }
            if !shared.wanted {
                return Err(NOT_RUNNING.into());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(NOT_IN_TIME.into());
            }
            let waited = self.inner.changed.wait_timeout(shared, deadline - now);
            shared = waited.unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// The supervision thread: one door at a time, a new one after a failed start.
    fn supervise(&self) {
        let mut attempt: usize = 0;
        loop {
            let ended = self.run_once();
            let mut shared = self.shared();
            // What the stopped door still sends is no longer this host's status.
            shared.generation += 1;
            if !shared.wanted {
                self.finish(shared);
                return;
            }
            let reason = match ended {
                Ok(()) => {
                    // Stopped, then wanted again at once (stop, then start): start over, with the
                    // short delays again.
                    attempt = 0;
                    shared.status.reset(EngineState::Starting);
                    self.publish(shared);
                    continue;
                }
                Err(reason) => reason,
            };
            shared.crashes += 1;
            let detail = shared.fatal.take().unwrap_or(reason);
            shared.status.reset(EngineState::Crashed);
            shared.status.detail = Some(detail.clone());
            let delay = BACKOFF[attempt.min(BACKOFF.len() - 1)];
            attempt += 1;
            self.publish(shared);
            self.log(&format!("front door stopped: {detail}"));
            let deadline = Instant::now() + delay;
            let mut shared = self.shared();
            while shared.wanted {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let waited = self.inner.changed.wait_timeout(shared, deadline - now);
                shared = waited.unwrap_or_else(PoisonError::into_inner).0;
            }
            if !shared.wanted {
                self.finish(shared);
                return;
            }
            shared.status.state = EngineState::Starting;
            self.publish(shared);
        }
    }

    /// The supervision thread ends: the front door is stopped.
    fn finish(&self, mut shared: MutexGuard<'_, Shared>) {
        shared.running = false;
        shared.status.reset(EngineState::Stopped);
        self.publish(shared);
    }

    /// One door, from start to stop. Ok: it stopped because it is no longer wanted; Err: why it
    /// did not start (its `fatal` line, kept in `Shared::fatal`, has the details).
    fn run_once(&self) -> Result<(), String> {
        let generation = {
            let mut shared = self.shared();
            if !shared.wanted {
                return Ok(());
            }
            shared.fatal = None;
            shared.generation += 1;
            shared.generation
        };
        let config = self.door_config(generation)?;
        // Without the lock: a damaged config.json sends its `fatal` line from this call.
        let door = tp_door::start(config)?;
        // Every stop from here on finds this door in the slot and stops it.
        let stops = {
            let mut shared = self.shared();
            if !shared.wanted {
                drop(shared);
                door.stop();
                return Ok(());
            }
            shared.door = Some(door.clone());
            shared.stops
        };
        // `ready` (and so the Running state) went out before this returns Ok; a failed bind sent
        // its `fatal` line before this returns Err.
        let ready = door.wait_ready(READY_WAIT);
        let mut shared = self.shared();
        if ready.is_ok() {
            while shared.wanted && shared.stops == stops {
                let waited = self.inner.changed.wait(shared);
                shared = waited.unwrap_or_else(PoisonError::into_inner);
            }
        }
        let slot = shared.door.take();
        // A stop ended this door (its wait then fails too): no failed start, even when a start
        // right after that stop made the door wanted again (the supervision starts a new one).
        let failed = shared.wanted && shared.stops == stops;
        drop(shared);
        door.stop();
        drop(slot);
        match ready {
            Err(reason) if failed => Err(reason),
            _ => Ok(()),
        }
    }

    /// The door's configuration: Serve mode, its lines into this status.
    fn door_config(&self, generation: u64) -> Result<tp_door::DoorConfig, String> {
        let setup = &self.inner.setup;
        let Some(services) = setup.services.clone() else {
            return Err(NO_SERVICES.into());
        };
        // Weak: the door holds its callback, and this status must not hold the door alive.
        let weak = Arc::downgrade(&self.inner);
        let on_line: tp_door::LineFn =
            Arc::new(move |line: &str| apply_line(&weak, generation, line));
        Ok(tp_door::DoorConfig {
            config_dir: setup.paths.config_dir.clone(),
            data_dir: setup.paths.data_dir.clone(),
            version: setup.version.clone(),
            services,
            web_root: setup.web_root.clone(),
            helper_dir: setup.helper_dir.clone(),
            demo_dir: None,
            on_line,
            log: Arc::clone(&setup.log),
            host_pid: std::process::id(),
        })
    }
}

/// A managed line of the door started as attempt `generation` (on one of its threads, or on the
/// supervision thread inside `tp_door::start`).
fn apply_line(inner: &Weak<Inner>, generation: u64, line: &str) {
    let Some(inner) = inner.upgrade() else {
        return;
    };
    let Some(event) = parse_line(line) else {
        return;
    };
    let control = DoorControl { inner };
    let mut shared = control.shared();
    if shared.generation != generation {
        return;
    }
    if let EngineEvent::Fatal(message) = &event {
        shared.fatal = Some(message.clone());
    }
    shared.status.apply(event);
    control.publish(shared);
}

/// migrate.rs drives the front door through this during a move and its health check.
impl crate::migrate::EngineControl for DoorControl {
    fn start(&self) -> Result<(), String> {
        DoorControl::start(self)
    }

    fn wait_ready(&self, timeout: Duration) -> Result<(), String> {
        DoorControl::wait_ready(self, timeout)
    }

    fn stop(&self) {
        DoorControl::stop(self)
    }
}

// ------------------------------------------------------------------------------------------------
// The `engine` subcommand and the bundled files
// ------------------------------------------------------------------------------------------------

/// The arguments after `engine` (headless.rs): `--managed` (anywhere) and the `tp-door` bin's
/// flags (`tp_door::opts`: absolute paths; `--home` (or `--config`) and `--data` required).
/// None: print the usage (no `--managed`, an unknown flag such as M6's `--engine-dir`, a
/// relative path).
pub fn parse_engine_args(raw: &[OsString]) -> Option<Opts> {
    if !raw.iter().any(|a| a == "--managed") {
        return None;
    }
    let rest: Vec<OsString> = raw.iter().filter(|a| *a != "--managed").cloned().collect();
    tp_door::opts::parse(&rest)
}

/// A test knob other than `--test` was given. This build has no cargo feature `test-knobs`: the
/// knobs change nothing (m67 D19), which is said once on stderr.
pub fn has_knobs(o: &Opts) -> bool {
    let back = o.extra_root.is_some() || o.relay_retry_ms.is_some() || o.sync_retry_ms.is_some();
    let helper = o.fake_helper || o.helper_start_delay_ms.is_some();
    let front = o.auth_timeout_ms.is_some()
        || o.rate_limit.is_some()
        || o.test_web_root.is_some()
        || o.vsc_call_timeout_ms.is_some()
        || o.pair_approval_ms.is_some()
        || o.test_echo;
    back || helper || front
}

/// The phone app's folder: `TERMPOCKET_WEB_DIR` (`env`) when it is an absolute path, else
/// `<resources>/web` when its `index.html` is there, else None (the door serves no app pages).
pub fn web_root(env: Option<OsString>, resource_dir: Option<&Path>) -> Option<PathBuf> {
    let dev = env.map(PathBuf::from).filter(|dir| dir.is_absolute());
    if dev.is_some() {
        return dev;
    }
    let dir = resource_dir?.join(WEB_DIR);
    dir.join("index.html").is_file().then_some(dir)
}

/// The app's resource folder (the install folder on Windows, `TermPocket.app/Contents/Resources`
/// on macOS) without the `\\?\` prefix Tauri gives it on Windows: PowerShell's Join-Path refuses
/// such a path, so the window app's helper (screen, battery, clipboard) never started (0.8.0 to
/// 0.9.0; the `engine` subcommand, which the release gate runs, finds it from current_exe).
pub fn resource_dir<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Option<PathBuf> {
    use tauri::Manager;
    let dir = app.path().resource_dir().ok()?;
    Some(dunce::simplified(&dir).to_path_buf())
}

/// `<resources>/helper` when it is there.
pub fn helper_dir(resource_dir: Option<&Path>) -> Option<PathBuf> {
    let dir = resource_dir?.join(HELPER_DIR);
    dir.is_dir().then_some(dir)
}

/// Where the installer puts `web/`, `helper/` and `ptyd/`, found from this program's path (the
/// `engine` subcommand has no Tauri): the program's folder on Windows,
/// `TermPocket.app/Contents/Resources` on macOS.
pub fn exe_resource_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    if cfg!(target_os = "macos") {
        return Some(dir.parent()?.join("Resources"));
    }
    Some(dir.to_path_buf())
}

// ------------------------------------------------------------------------------------------------
// The Node engine's runtime copies
// ------------------------------------------------------------------------------------------------

/// Removes the Node engine copies of older builds (`<runtime>/engine-*`, m67 D13) and staging
/// leftovers (`.engine-*`, `.trash-*`); never `ptyd-*` or anything else. A copy a live terminal
/// host runs from is kept (review RC6): the Node terminal host of a build before M5 that ptyd
/// adopted (`<config>/ptyhost.json`), or a saved terminal's holder
/// (`<data>/sessions/*/meta.json`). When the program of a live one cannot be read, nothing is
/// removed. Runs at every start, so a kept copy goes once its last terminal has ended. Returns the
/// lines for host.log.
pub fn gc_engine_runtimes(runtime_dir: &Path, data_dir: &Path, config_dir: &Path) -> Vec<String> {
    if !has_engine_folders(runtime_dir) {
        return Vec::new();
    }
    match live_images(data_dir, config_dir) {
        Some(busy) => gc_with(runtime_dir, &busy),
        None => vec![UNREADABLE.to_string()],
    }
}

/// An engine copy or a staging leftover is there (else no process is looked at).
fn has_engine_folders(runtime_dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(runtime_dir) else {
        return false;
    };
    entries
        .map_while(Result::ok)
        .any(|entry| engine_entry(&entry.file_name().to_string_lossy()))
}

fn engine_entry(name: &str) -> bool {
    name.starts_with(ENGINE_PREFIX) || leftover(name)
}

/// A temp folder of a staging, or a folder renamed to be deleted (as the engine's gc did in M6).
fn leftover(name: &str) -> bool {
    name.starts_with(".engine-") || name.starts_with(".trash-")
}

/// The programs live terminal hosts run from: ptyd's and every saved terminal's holder (ptyd.rs),
/// and the Node terminal host of `<config>/ptyhost.json`. None when a live one cannot be read.
fn live_images(data_dir: &Path, config_dir: &Path) -> Option<Vec<PathBuf>> {
    let mut busy = ptyd::busy_exes(data_dir)?;
    let legacy = read_legacy(&config_dir.join("ptyhost.json"));
    let pid = legacy.map_or(0, |info| info.pid);
    if pid != 0 && pid_alive(pid) {
        busy.push(process_image(pid)?);
    }
    Some(busy)
}

/// [`gc_engine_runtimes`] once the programs of the live terminal hosts (`busy`) are known.
fn gc_with(runtime_dir: &Path, busy: &[PathBuf]) -> Vec<String> {
    let mut lines = Vec::new();
    let Ok(entries) = fs::read_dir(runtime_dir) else {
        return lines;
    };
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.map_while(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        found.push((name, entry.path()));
    }
    found.sort();
    for (name, path) in found {
        if leftover(&name) {
            let _ = fs::remove_dir_all(&path);
            continue;
        }
        if !name.starts_with(ENGINE_PREFIX) || !path.is_dir() {
            continue;
        }
        if busy.iter().any(|exe| ptyd::inside(exe, &path)) {
            lines.push(format!(
                "runtime: kept {name} (a terminal host still runs from it)"
            ));
            continue;
        }
        match remove_copy(&path) {
            Ok(()) => lines.push(format!("runtime: removed {name}")),
            Err(why) => lines.push(format!("runtime: kept {name} ({why})")),
        }
    }
    lines
}

/// Windows: renamed to a trash name first; a folder a program runs from cannot be renamed (its
/// files are in use) and stays.
#[cfg(windows)]
fn remove_copy(dir: &Path) -> Result<(), String> {
    let trash = crate::hoststatus::trash_name(dir);
    if fs::rename(dir, &trash).is_err() {
        return Err("in use".into());
    }
    let _ = fs::remove_dir_all(trash);
    Ok(())
}

/// macOS: deleted (only the live-image rule protects a running program here).
#[cfg(not(windows))]
fn remove_copy(dir: &Path) -> Result<(), String> {
    fs::remove_dir_all(dir).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let unique = format!("termpocket-frontdoor-test-{name}-{}", std::process::id());
        let dir = std::env::temp_dir().join(unique);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn backoff_is_short_then_long() {
        let secs: Vec<u64> = BACKOFF.iter().map(Duration::as_secs).collect();
        assert_eq!(secs, [1, 2, 5, 30]);
        assert!(STOP_WAIT > Duration::from_secs(5));
    }

    #[test]
    fn parses_the_engine_subcommand() {
        let tmp = std::env::temp_dir();
        let path = |name: &str| tmp.join(name).to_string_lossy().into_owned();
        let (home, data, web) = (path("home"), path("data"), path("web"));
        let (helper, demo, ptyd, key) = (path("helper"), path("demo"), path("ptyd"), path("key"));
        // target.mjs's release-binary gate: ENGINE_ARGS after `engine`, then rustArgs().
        let raw = args(&[
            "--managed",
            "--test",
            "--home",
            &home,
            "--data",
            &data,
            "--sync-key-file",
            &key,
            "--ptyd",
            &ptyd,
            "--helper-dir",
            &helper,
            "--demo-dir",
            &demo,
            "--web-root",
            &web,
        ]);
        let o = parse_engine_args(&raw).unwrap();
        assert_eq!(o.config_dir, PathBuf::from(&home));
        assert_eq!(o.data_dir, PathBuf::from(&data));
        assert_eq!(o.sync_key_file, Some(PathBuf::from(&key)));
        assert_eq!(o.ptyd, Some(PathBuf::from(&ptyd)));
        assert_eq!(o.helper_dir, Some(PathBuf::from(&helper)));
        assert_eq!(o.demo_dir, Some(PathBuf::from(&demo)));
        assert_eq!(o.web_root, Some(PathBuf::from(&web)));
        assert!(o.test);
        // `--test` alone is no knob (D19: accepted, changes nothing, no warning).
        assert!(!has_knobs(&o));

        // `--managed` may come anywhere; `--config` is `--home`; `--serve` is ignored.
        let raw = args(&["--config", &home, "--managed", "--data", &data]);
        let o = parse_engine_args(&raw).unwrap();
        assert_eq!(o.config_dir, PathBuf::from(&home));
        assert!(!has_knobs(&o));
        let raw = args(&["--managed", "--serve", "--home", &home, "--data", &data]);
        assert!(!has_knobs(&parse_engine_args(&raw).unwrap()));

        // Usage errors.
        assert!(parse_engine_args(&args(&["--home", &home, "--data", &data])).is_none());
        assert!(parse_engine_args(&args(&["--managed", "--home", &home])).is_none());
        let relative = args(&["--managed", "--home", "home", "--data", &data]);
        assert!(parse_engine_args(&relative).is_none());
        let m6 = args(&[
            "--managed",
            "--home",
            &home,
            "--data",
            &data,
            "--engine-dir",
            &web,
        ]);
        assert!(
            parse_engine_args(&m6).is_none(),
            "--engine-dir is gone (M7)"
        );
        let pipe = args(&[
            "--managed",
            "--home",
            &home,
            "--data",
            &data,
            "--pipe",
            "p1",
        ]);
        assert!(
            parse_engine_args(&pipe).is_none(),
            "--pipe is gone (WP7 Phase C)"
        );
        assert!(parse_engine_args(&args(&[])).is_none());
    }

    #[test]
    fn knobs_are_noticed() {
        let tmp = std::env::temp_dir();
        let home = tmp.join("home").to_string_lossy().into_owned();
        let data = tmp.join("data").to_string_lossy().into_owned();
        let dirs: [&str; 4] = ["--home", &home, "--data", &data];
        let knobs: [&[&str]; 4] = [
            &["--test-echo"],
            &["--fake-helper"],
            &["--test-auth-timeout-ms", "1500"],
            &["--test-relay-retry-ms", "200"],
        ];
        for knob in knobs {
            let mut list = vec!["--managed", "--test"];
            list.extend_from_slice(&dirs);
            list.extend_from_slice(knob);
            let o = parse_engine_args(&args(&list)).unwrap();
            assert!(has_knobs(&o), "{knob:?}");
        }
    }

    #[test]
    fn finds_the_bundled_folders() {
        let root = temp_dir("web");
        let resources = root.join("resources");
        let web = resources.join(WEB_DIR);
        fs::create_dir_all(&web).unwrap();
        let res = Some(resources.as_path());
        // A web root holds index.html.
        assert_eq!(web_root(None, res), None);
        fs::write(web.join("index.html"), "<!doctype html>").unwrap();
        assert_eq!(web_root(None, res), Some(web.clone()));
        assert_eq!(web_root(None, None), None);
        // The development override wins when it is absolute; a relative or empty one is ignored.
        let dev = root.join("repo").join("web");
        let given = Some(dev.clone().into_os_string());
        assert_eq!(web_root(given, res), Some(dev));
        let relative = Some(OsString::from("web"));
        assert_eq!(web_root(relative, res), Some(web.clone()));
        assert_eq!(web_root(Some(OsString::new()), res), Some(web));

        assert_eq!(helper_dir(res), None);
        let helper = resources.join(HELPER_DIR);
        fs::create_dir_all(&helper).unwrap();
        assert_eq!(helper_dir(res), Some(helper));
        assert_eq!(helper_dir(None), None);

        let exe = std::env::current_exe().unwrap();
        let found = exe_resource_dir().unwrap();
        if cfg!(windows) {
            assert_eq!(Some(found.as_path()), exe.parent());
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn collects_engine_copies_nothing_runs_from() {
        let root = temp_dir("gc");
        let runtime = root.join("runtime");
        let names = [
            "engine-0.1.0",
            "engine-0.2.0",
            ".engine-0.3.0.tmp-1",
            ".trash-engine-0.0.9-1-0",
            "ptyd-2.0.0",
            ".ptyd-2.0.0.tmp-1",
            "other",
        ];
        for name in names {
            fs::create_dir_all(runtime.join(name).join("agent")).unwrap();
        }
        let node = if cfg!(windows) { "node.exe" } else { "node" };
        // A terminal host runs from engine-0.2.0 (its program lies inside it).
        let busy = [
            runtime.join("engine-0.2.0").join(node),
            root.join("elsewhere").join(node),
        ];
        let lines = gc_with(&runtime, &busy);
        let want = [
            "runtime: removed engine-0.1.0",
            "runtime: kept engine-0.2.0 (a terminal host still runs from it)",
        ];
        assert_eq!(lines, want);
        assert!(!runtime.join("engine-0.1.0").exists());
        assert!(runtime.join("engine-0.2.0").exists());
        assert!(!runtime.join(".engine-0.3.0.tmp-1").exists());
        assert!(!runtime.join(".trash-engine-0.0.9-1-0").exists());
        // The terminal host's copies have their own gc (ptyd.rs); nothing else is touched.
        assert!(runtime.join("ptyd-2.0.0").exists());
        assert!(runtime.join(".ptyd-2.0.0.tmp-1").exists());
        assert!(runtime.join("other").exists());

        // Nothing runs from it any more: the next start removes it.
        let lines = gc_with(&runtime, &[]);
        assert_eq!(lines, ["runtime: removed engine-0.2.0"]);
        assert!(!runtime.join("engine-0.2.0").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn gc_reads_the_live_terminal_hosts() {
        let root = temp_dir("gc-live");
        let (config, data) = (root.join("config"), root.join("data"));
        let runtime = data.join("runtime");
        fs::create_dir_all(&config).unwrap();
        // Nothing to collect: no process is looked at, nothing is logged.
        assert!(gc_engine_runtimes(&runtime, &data, &config).is_empty());
        fs::create_dir_all(runtime.join("ptyd-2.0.0")).unwrap();
        assert!(gc_engine_runtimes(&runtime, &data, &config).is_empty());

        // A live Node terminal host (this test process stands in for it): its program is read.
        let info = serde_json::json!({"pid": std::process::id(), "pipe": "x", "secret": "s"});
        fs::write(config.join("ptyhost.json"), info.to_string()).unwrap();
        let busy = live_images(&data, &config).unwrap();
        let exe = std::env::current_exe().unwrap();
        let this_program = |p: &PathBuf| p.file_name() == exe.file_name();
        assert!(busy.iter().any(this_program), "{busy:?}");

        // It runs from elsewhere: the old copy goes.
        fs::create_dir_all(runtime.join("engine-0.5.0")).unwrap();
        let lines = gc_engine_runtimes(&runtime, &data, &config);
        assert_eq!(lines, ["runtime: removed engine-0.5.0"]);
        assert!(runtime.join("ptyd-2.0.0").exists());
        let _ = fs::remove_dir_all(root);
    }

    /// A front door without file services: it can never start (no real door in unit tests).
    fn no_services(root: &Path) -> DoorSetup {
        DoorSetup {
            paths: Paths::under(root),
            version: "0.0.0".into(),
            services: None,
            web_root: None,
            helper_dir: None,
            log: Arc::new(|_: &str| {}),
        }
    }

    #[test]
    fn a_door_without_services_never_starts() {
        let root = temp_dir("no-services");
        let setup = no_services(&root);
        let changes = Arc::new(Mutex::new(0_u32));
        let counted = Arc::clone(&changes);
        let door = DoorControl::new(setup, Box::new(move |_| *lock(&counted) += 1));
        assert!(door.start().is_err());
        assert!(!door.is_wanted());
        assert_eq!(door.status().state, EngineState::Stopped);
        let line = crate::hoststatus::decide_line("r_12345678", true);
        assert!(door.control(&line).is_err());
        assert!(door.wait_ready(Duration::from_millis(10)).is_err());
        door.stop();
        assert_eq!(door.status().state, EngineState::Stopped);
        assert_eq!(*lock(&changes), 0, "nothing changed");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn lines_of_an_earlier_door_are_ignored() {
        let root = temp_dir("lines");
        let door = DoorControl::new(no_services(&root), Box::new(|_| {}));
        let weak = Arc::downgrade(&door.inner);
        let ready = r#"{"t":"ready","machineId":"01J","port":8765,"host":"127.0.0.1"}"#;
        // Attempt 0 is the current one until a door starts.
        apply_line(&weak, 0, "INFO not a managed line");
        assert_eq!(door.status().state, EngineState::Stopped);
        apply_line(&weak, 0, ready);
        assert_eq!(door.status().state, EngineState::Running);
        assert_eq!(door.status().port, Some(8765));
        apply_line(&weak, 0, r#"{"t":"fatal","message":"port in use"}"#);
        let fatal = lock(&door.inner.shared).fatal.clone();
        assert_eq!(fatal.as_deref(), Some("port in use"));
        // A newer attempt: the earlier door's lines no longer count.
        lock(&door.inner.shared).generation = 1;
        let relay = r#"{"t":"relay","state":"connected"}"#;
        apply_line(&weak, 0, relay);
        assert_eq!(door.status().relay.state, "off");
        apply_line(&weak, 1, relay);
        assert_eq!(door.status().relay.state, "connected");
        let _ = fs::remove_dir_all(root);
    }
}
