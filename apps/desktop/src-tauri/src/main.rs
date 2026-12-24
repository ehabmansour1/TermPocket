// TermPocket: one program. `--background` (autostart) is the host: tray, the engine (the Node
// agent, hidden), the file services (tp-services, in-process, which also keep the terminal host
// termpocket-ptyd running), migration of a legacy install. A
// normal launch shows the editor window (there is one, switched in place) in the running host, or
// becomes the host and opens it; `open <folder>` switches it to that folder.
// `migrate --dry-run` / `--revert` run and exit.
// See apps/desktop/README.md.

// No console window next to the app in release builds on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod commands;
mod headless;
mod pairing;
mod tray;
mod updater;
mod wins;

use std::collections::HashSet;
use std::fs;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use tauri::{App, AppHandle, Emitter, Manager, RunEvent};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
use tauri_plugin_window_state::StateFlags;
use termpocket_desktop_core::engine::{self, EngineSetup, HostMode, HostStatus, Supervisor};
use termpocket_desktop_core::ghtoken;
use termpocket_desktop_core::machines::{self, Machine, LOCAL_ID};
use termpocket_desktop_core::paths::{self, Paths};
use termpocket_desktop_core::ptyd;
use termpocket_desktop_core::synckey;
use termpocket_desktop_core::{append_log, autostart, migrate, migration_info, Mode};
use tp_services::OpenedFolder;

/// The event every window gets when host-status changes.
pub const STATUS_EVENT: &str = "host-status";
/// Sent to every window before Quit stops the engine: the folder windows back up their unsaved
/// files (hot exit) and flush their state while the engine can still carry them to the services.
pub const BEFORE_QUIT_EVENT: &str = "tp-before-quit";
/// How long Quit waits for those backups when a folder window is open.
const BACKUP_GRACE: Duration = Duration::from_millis(1500);

pub const NO_SERVICES: &str = "File services are not running. Restart TermPocket from the tray.";
const NOT_MOVED: &str = "Move TermPocket into the app first (Welcome page) to open folders.";
const STARTING: &str = "TermPocket is still starting: try again in a moment";
/// The services' error while the engine has not written config.json's machineId yet.
const MACHINE_UNKNOWN: &str = "the machine id is not known yet";
/// Added to the result of "Revert to previous agent": the old agent knows only the master token.
const REVERT_NOTE: &str = "Computers and phones paired with a code cannot connect until \
                           TermPocket runs its own engine again; phones paired with the old QR \
                           link keep working.";
/// `open <folder>` at the first launch waits this long for the host to finish starting.
const OPEN_WAIT: Duration = Duration::from_secs(20);
const OPEN_POLL: Duration = Duration::from_millis(250);

/// The host's state, managed by Tauri.
pub struct Host {
    pub paths: Paths,
    pub engine: Supervisor,
    /// The file services (None when they could not start: folders cannot be opened then).
    pub services: Option<tp_services::Services>,
    /// The door (tp-door, M6: relay client, sync transport, relay admin), the engine's pipe.
    /// None when it could not start (then neither can the engine reach the services).
    pub door: Option<tp_door::Door>,
    mode: Mutex<HostMode>,
    machines_gate: Mutex<()>,
    /// The editor window (`wb-main`) and what it shows (wins.rs).
    pub windows: Mutex<Vec<wins::Entry>>,
    pub tray_model: Mutex<Option<tray::Model>>,
    autostart_on: Mutex<Option<bool>>,
    pc_name: String,
    /// Quitting: status changes no longer reach the tray or the windows.
    exiting: AtomicBool,
    /// Pairing requests already announced (dialog shown, or left to a focused window's toast).
    pub pair_shown: Mutex<HashSet<String>>,
}

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Host {
    fn new(
        paths: Paths,
        engine: Supervisor,
        services: Option<tp_services::Services>,
        door: Option<tp_door::Door>,
    ) -> Host {
        Host {
            paths,
            engine,
            services,
            door,
            mode: Mutex::new(HostMode::Deciding),
            machines_gate: Mutex::new(()),
            windows: Mutex::new(Vec::new()),
            tray_model: Mutex::new(None),
            autostart_on: Mutex::new(None),
            pc_name: machines::this_pc_name(),
            exiting: AtomicBool::new(false),
            pair_shown: Mutex::new(HashSet::new()),
        }
    }

    pub fn mode(&self) -> HostMode {
        *lock(&self.mode)
    }

    fn set_mode(&self, mode: HostMode) {
        *lock(&self.mode) = mode;
    }

    /// Serialises read-modify-write cycles of machines.json and the matching keychain change.
    pub fn machines_gate(&self) -> MutexGuard<'_, ()> {
        lock(&self.machines_gate)
    }

    pub fn machines_file(&self) -> PathBuf {
        self.paths.config_dir.join(machines::FILE_NAME)
    }

    /// The payload of the host-status event.
    pub fn status(&self) -> HostStatus {
        let migration = migration_info(&self.paths);
        let legacy_port = machines::local_config(&self.paths.config_dir).port;
        let mut current = self.engine.status();
        // A request the engine has already timed out is no longer offered.
        current.prune_requests(machines::now_ms());
        engine::compose(&current, self.mode(), migration, legacy_port)
    }

    /// This PC in the machines list: the engine (or the legacy agent) on loopback.
    pub fn local_machine(&self) -> Machine {
        let engine = self.engine.status();
        let mut config = machines::local_config(&self.paths.config_dir);
        if let Some(port) = engine.port {
            config.port = port;
        }
        Machine {
            id: LOCAL_ID.into(),
            name: self.pc_name.clone(),
            url: config.url(),
            machine_id: engine.machine_id,
            local: true,
            ..Machine::default()
        }
    }

    pub fn pc_name(&self) -> &str {
        &self.pc_name
    }

    /// Start at login, cached (asking the system runs schtasks / reads the plist).
    pub fn autostart_enabled(&self) -> bool {
        let mut cached = lock(&self.autostart_on);
        *cached.get_or_insert_with(autostart::is_enabled)
    }

    pub fn log(&self, line: &str) {
        host_log(&self.paths, line);
    }
}

fn host_log(paths: &Paths, line: &str) {
    append_log(&paths.logs_dir.join("host.log"), line);
}

/// The door logs to `<logs>/engine.log`, next to the Node engine it serves (m67 §2.7).
fn door_logger(paths: &Paths) -> tp_door::LogFn {
    let file = paths.logs_dir.join("engine.log");
    Arc::new(move |line: &str| append_log(&file, line))
}

/// The file services log to `<logs>/services.log` (rotated like host.log).
fn services_logger(paths: &Paths) -> tp_services::LogFn {
    let file = paths.logs_dir.join("services.log");
    Arc::new(move |line: &str| append_log(&file, line))
}

/// Tells every window and the tray about the current host status.
pub fn notify(app: &AppHandle) {
    let Some(host) = app.try_state::<Host>() else {
        return;
    };
    if host.exiting.load(Ordering::Relaxed) {
        return;
    }
    let status = host.status();
    let _ = app.emit(STATUS_EVENT, &status);
    tray::refresh(app, &host, &status);
    pairing::on_status(app, &host, &status);
}

// ------------------------------------------------------------------------------------------------
// Actions shared by the commands and the tray
// ------------------------------------------------------------------------------------------------

/// Turns start at login on or off; remembers that the user chose.
pub fn set_autostart(app: &AppHandle, enabled: bool) -> Result<(), String> {
    let host = app.state::<Host>();
    let result = if enabled {
        enable_here()
    } else {
        autostart::disable()
    };
    autostart::mark_first_run(&host.paths);
    *lock(&host.autostart_on) = None;
    if let Err(e) = &result {
        host.log(&format!("start at login: {e}"));
    }
    notify(app);
    result
}

/// Start at login for this executable.
fn enable_here() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    autostart::enable(&exe)
}

/// The first host run that owns the engine turns start at login on (release builds only).
fn first_run_autostart(host: &Host) {
    if cfg!(debug_assertions) || autostart::first_run_done(&host.paths) {
        return;
    }
    let enabled = enable_here();
    *lock(&host.autostart_on) = None;
    match enabled {
        Ok(()) => autostart::mark_first_run(&host.paths),
        Err(e) => host.log(&format!("start at login: {e}")),
    }
}

/// Moves the legacy install into the app (migrate.rs does the work and the health check).
pub fn run_migration(app: &AppHandle) -> Result<String, String> {
    let host = app.state::<Host>();
    let result = migrate::run(&host.paths, &host.engine);
    match &result {
        Ok(detail) => {
            host.log(&format!("migration done: {detail}"));
            host.set_mode(HostMode::Managed);
            start_terminals(app, &host);
            if !host.engine.is_wanted() {
                let _ = host.engine.start();
            }
            first_run_autostart(&host);
        }
        Err(e) => {
            // migrate.rs already stopped the engine it started and rolled back to the legacy
            // agent. Nothing to stop here: on a refusal (busy, nothing to move) the engine may be
            // one that runs on purpose, or the one a move in progress just started.
            host.log(&format!("migration failed: {e}"));
        }
    }
    notify(app);
    result
}

/// Goes back to the legacy agent: the engine stops first (the legacy agent needs the port).
pub fn run_revert(app: &AppHandle) -> Result<String, String> {
    let host = app.state::<Host>();
    // Never stop the engine that a move in progress has just started.
    if migrate::busy() {
        return Err(migrate::BUSY.to_string());
    }
    let declined = |paths: &Paths| migrate::state(paths).state == migrate::Phase::Declined;
    let was_declined = declined(&host.paths);
    host.engine.stop();
    let outcome = migrate::revert(&host.paths);
    let result = outcome.map(|detail| format!("{detail} {REVERT_NOTE}"));
    // A revert that got half way (problems restoring a task) still started the legacy agent and
    // left the state "declined": the engine must stay off, it would take the agent's port.
    let reverted = result.is_ok() || (!was_declined && declined(&host.paths));
    match &result {
        Ok(detail) => host.log(&format!("reverted: {detail}")),
        Err(e) => host.log(&format!("revert failed: {e}")),
    }
    if reverted {
        host.set_mode(HostMode::Legacy);
        let _ = autostart::disable();
        *lock(&host.autostart_on) = None;
    } else if host.mode() == HostMode::Managed {
        // Nothing was reverted (busy, nothing to revert): the engine that ran runs again.
        let _ = host.engine.start();
    }
    notify(app);
    result
}

/// "Not now": the engine stays off; this app is a client of the legacy agent.
pub fn decline_migration(app: &AppHandle) {
    let host = app.state::<Host>();
    migrate::decline(&host.paths);
    notify(app);
}

/// Quits the host. Terminals keep running unless `end_terminals`.
///
/// Runs off the main thread (the tray's background action, the `app_quit` command): it waits for
/// the windows' backups, then for the engine.
pub fn quit(app: &AppHandle, end_terminals: bool) -> Result<(), String> {
    prepare_exit(app, end_terminals);
    app.exit(0);
    Ok(())
}

/// Everything Quit does before the process exits: the windows back up their unsaved files, the
/// engine and the file services stop; the terminal host (and its terminals) keeps running unless
/// `end_terminals`. Also run before an update installs (updater.rs). Off the main thread.
pub fn prepare_exit(app: &AppHandle, end_terminals: bool) {
    let host = app.state::<Host>();
    // `app.exit` never fires the windows' close handlers: ask them to back up first, while the
    // engine still carries the backups to the file services.
    let _ = app.emit(BEFORE_QUIT_EVENT, ());
    let editors = app.webview_windows();
    if editors.keys().any(|label| label.starts_with("wb-")) {
        thread::sleep(BACKUP_GRACE);
    }
    host.exiting.store(true, Ordering::Relaxed);
    host.engine.stop();
    // Then the door (the engine's pipe, the relay client), then the services.
    if let Some(door) = &host.door {
        door.stop();
    }
    // The services stop first: they would otherwise start the terminal host again.
    if let Some(services) = &host.services {
        services.shutdown();
    }
    if end_terminals {
        end_all_terminals(&host);
    }
}

/// "Quit and end all terminals": every terminal host on this PC ends its terminals (tp-services
/// does it without running services).
fn end_all_terminals(host: &Host) {
    let cfg = tp_services::EndCfg {
        config_dir: host.paths.config_dir.clone(),
        data_dir: host.paths.data_dir.clone(),
        log: Some(services_logger(&host.paths)),
    };
    match tp_services::end_all_terminals(&cfg) {
        Ok(ended) => host.log(&format!("ended all terminals: {ended}")),
        Err(e) => host.log(&format!("could not end the terminals: {e}")),
    }
}

// ------------------------------------------------------------------------------------------------
// Folders of this PC (the file services)
// ------------------------------------------------------------------------------------------------

/// Why a folder could not be opened.
pub enum OpenError {
    /// The host is still starting (deciding who owns this PC, or the machine id is not known yet).
    Starting(String),
    /// A legacy agent owns this PC: it has no file services.
    Legacy,
    Failed(String),
}

impl OpenError {
    pub fn message(self) -> String {
        match self {
            OpenError::Starting(text) | OpenError::Failed(text) => text,
            OpenError::Legacy => NOT_MOVED.into(),
        }
    }
}

/// Opens `dir` in the file services (workspace.open for the host), waiting up to `wait` while the
/// host is still starting. Blocking: never call it on the main thread.
pub fn open_in_services(
    host: &Host,
    dir: &Path,
    wait: Duration,
) -> Result<OpenedFolder, OpenError> {
    let deadline = Instant::now() + wait;
    loop {
        match try_open_folder(host, dir) {
            Err(OpenError::Starting(_)) if Instant::now() < deadline => thread::sleep(OPEN_POLL),
            outcome => return outcome,
        }
    }
}

fn try_open_folder(host: &Host, dir: &Path) -> Result<OpenedFolder, OpenError> {
    let Some(services) = host.services.as_ref() else {
        return Err(OpenError::Failed(NO_SERVICES.into()));
    };
    match host.mode() {
        HostMode::Deciding => return Err(OpenError::Starting(STARTING.into())),
        HostMode::Legacy => return Err(OpenError::Legacy),
        HostMode::Managed => {}
    }
    // On a fresh install config.json gets its machineId only when the engine first starts.
    match services.open_folder(dir) {
        Ok(folder) => Ok(folder),
        Err(e) if e.contains(MACHINE_UNKNOWN) => Err(OpenError::Starting(e)),
        Err(e) => Err(OpenError::Failed(e)),
    }
}

/// `open <folder>` (the first launch or a second one): shows that folder in the editor window
/// (switched in place, or opened). Runs on its own thread, because at the first launch it races
/// the host's start.
fn open_folder_window(app: &AppHandle, dir: PathBuf) {
    let handle = app.clone();
    let spawned = thread::Builder::new()
        .name("open-folder".into())
        .spawn(move || open_folder_now(&handle, &dir));
    if let (Err(e), Some(host)) = (spawned, app.try_state::<Host>()) {
        host.log(&format!("cannot open a folder: {e}"));
    }
}

/// Waits for the host, opens the folder in the services, then shows it in the editor window on the
/// main thread. Legacy mode shows Welcome (never a folder that cannot work); an error says why and
/// leaves the window as it is (Welcome when there was none).
fn open_folder_now(app: &AppHandle, dir: &Path) {
    // A second launch can arrive before `setup` manages the host: `state()` would panic (abort).
    let Some(host) = app.try_state::<Host>() else {
        return;
    };
    let opened = open_in_services(&host, dir, OPEN_WAIT);
    let handle = app.clone();
    let shown = match opened {
        Ok(folder) => {
            let ws = folder.ws;
            let show = move || wins::open_logged(&handle, LOCAL_ID, Some(&ws));
            app.run_on_main_thread(show)
        }
        Err(OpenError::Legacy) => {
            // Welcome says "Move TermPocket into the app to open folders".
            host.log(&format!("open {}: {NOT_MOVED}", dir.display()));
            let show = move || wins::open_any(&handle);
            app.run_on_main_thread(show)
        }
        Err(e) => {
            let text = format!("Could not open {}: {}", dir.display(), e.message());
            host.log(&text);
            let show = move || {
                wins::show_or_welcome(&handle);
                tell_error(&handle, text);
            };
            app.run_on_main_thread(show)
        }
    };
    if let Err(e) = shown {
        host.log(&format!("cannot open a window: {e}"));
    }
}

fn tell_error(app: &AppHandle, text: String) {
    app.dialog()
        .message(text)
        .title("TermPocket")
        .kind(MessageDialogKind::Error)
        .show(|_| {});
}

// ------------------------------------------------------------------------------------------------
// Startup
// ------------------------------------------------------------------------------------------------

/// `<resources>/engine`, or `TERMPOCKET_ENGINE_DIR` (development), or None.
fn engine_source(app: &App) -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("TERMPOCKET_ENGINE_DIR") {
        return Some(PathBuf::from(dir));
    }
    let dir = app.path().resource_dir().ok()?.join("engine");
    dir.join(engine::MANIFEST).is_file().then_some(dir)
}

/// Copies the M0 app's saved PCs once.
fn import_m0_machines(host: &Host) {
    let Some(old) = paths::m0_config_dir() else {
        return;
    };
    let file = old.join(machines::M0_FILE_NAME);
    let _gate = host.machines_gate();
    match machines::import_m0(&host.machines_file(), &file) {
        Ok(0) => {}
        Ok(count) => host.log(&format!("imported {count} PCs from the M0 app")),
        Err(e) => host.log(&format!("M0 import: {e}")),
    }
}

fn setup(app: &mut App, mode: &Mode) -> Result<(), Box<dyn std::error::Error>> {
    let paths = Paths::detect();
    if let Err(e) = paths.ensure() {
        eprintln!("TermPocket: cannot create its folders: {e}");
    }
    let source = engine_source(app);
    let app_version = app.package_info().version.to_string();
    let services = start_services(&paths, app_version.clone());
    // The door's lines reach the supervisor once the host state exists (the engine, whose
    // delegation makes the door emit, starts after that).
    let supervisor_slot: Arc<OnceLock<Supervisor>> = Arc::new(OnceLock::new());
    let door = services
        .as_ref()
        .and_then(|s| start_door(&paths, s, app_version.clone(), &supervisor_slot));
    let version = match &source {
        Some(dir) => engine::bundled_version(dir, &app_version),
        None => app_version,
    };
    let handle = app.handle().clone();
    let listener: engine::Listener = Box::new(move |_| notify(&handle));
    let setup = EngineSetup {
        paths: paths.clone(),
        source,
        version,
        services_line: door.as_ref().and_then(|d| d.handoff_line().ok()),
    };
    let supervisor = Supervisor::new(setup, listener);
    app.manage(Host::new(paths, supervisor.clone(), services, door));
    let _ = supervisor_slot.set(supervisor);
    let host = app.state::<Host>();
    host.log(&format!("host started ({mode:?})"));
    import_m0_machines(&host);
    // An update restarted the app with the editor window open: open it again (also after
    // `--background`, the arguments the old version ran with).
    let reopen = updater::take_reopen(&host.paths.data_dir);
    updater::init(app.handle(), host.paths.data_dir.clone());
    tray::create(app.handle())?;
    match mode {
        Mode::Window => wins::open_any(app.handle()),
        Mode::Open(dir) => {
            // Relative to the directory the command was typed in.
            let cwd = std::env::current_dir().unwrap_or_default();
            open_folder_window(app.handle(), cwd.join(dir));
        }
        _ if reopen => wins::open_any(app.handle()),
        _ => {}
    }
    let handle = app.handle().clone();
    std::thread::Builder::new()
        .name("host-start".into())
        .spawn(move || start_host(&handle))?;
    Ok(())
}

/// Starts the file services (in this process, on their own runtime). Without them the app works
/// as in M1: terminals and VS Code windows, no folders.
fn start_services(paths: &Paths, version: String) -> Option<tp_services::Services> {
    let config = tp_services::Config {
        config_dir: paths.config_dir.clone(),
        data_dir: paths.data_dir.clone(),
        pipe: None,
        // The door binds the engine's pipe and attaches in-process links (m67 §2.5).
        bind_pipe: false,
        version,
        log: Some(services_logger(paths)),
    };
    match tp_services::start(config) {
        Ok(services) => {
            // The sync key is read from the keychain only on the first sync action that needs it
            // (never at start: a keychain prompt must not appear at login).
            let provider: tp_services::SyncKeyFn = Arc::new(synckey::load);
            services.set_key_provider(provider);
            // The GitHub token (git.github.*): the same rule.
            services.set_secret_store(Arc::new(ghtoken::KeychainSecrets));
            Some(services)
        }
        Err(e) => {
            eprintln!("TermPocket: file services did not start: {e}");
            host_log(paths, &format!("file services did not start: {e}"));
            None
        }
    }
}

/// Starts the door (tp-door, in this process, on its own runtime) in its Proxy mode: the Node
/// engine reaches the services through it, and it runs the relay client, the sync transport and
/// relay admin when the engine delegates them. Its `relay` lines go to the host status.
fn start_door(
    paths: &Paths,
    services: &tp_services::Services,
    version: String,
    supervisor: &Arc<OnceLock<Supervisor>>,
) -> Option<tp_door::Door> {
    let slot = Arc::clone(supervisor);
    let on_line: tp_door::LineFn = Arc::new(move |line: &str| {
        if let Some(supervisor) = slot.get() {
            supervisor.external_line(line);
        }
    });
    let config = tp_door::DoorConfig {
        config_dir: paths.config_dir.clone(),
        data_dir: paths.data_dir.clone(),
        version,
        services: services.clone(),
        mode: tp_door::DoorMode::Proxy { pipe: None },
        web_root: None,
        helper_dir: None,
        demo_dir: None,
        on_line,
        log: door_logger(paths),
        host_pid: std::process::id(),
    };
    match tp_door::start(config) {
        Ok(door) => Some(door),
        Err(e) => {
            eprintln!("TermPocket: the door did not start: {e}");
            host_log(paths, &format!("the door did not start: {e}"));
            None
        }
    }
}

/// Decides who owns this PC: the engine, or a legacy agent install that is not moved yet (or that
/// the user kept with "Not now" or a revert).
fn start_host(app: &AppHandle) {
    let host = app.state::<Host>();
    // First: it also rolls back a migration that a crash interrupted.
    migrate::deferred_cleanup(&host.paths);
    let moved = migration_info(&host.paths).state == "done";
    let legacy = !moved && termpocket_desktop_core::legacy_present(&host.paths);
    if legacy {
        host.log("legacy agent found: the engine stays off");
        host.set_mode(HostMode::Legacy);
        notify(app);
        // Copy the engine files now, so "Move" only has to start it.
        if let Err(e) = host.engine.prepare() {
            host.log(&format!("engine: {e}"));
        }
    } else {
        host.set_mode(HostMode::Managed);
        start_terminals(app, &host);
        if let Err(e) = host.engine.start() {
            host.log(&format!("engine: {e}"));
        }
        first_run_autostart(&host);
        notify(app);
    }
    log_git(&host);
}

/// Stages termpocket-ptyd and hands it to the file services, which find (or start) the terminal
/// host, with the engine's Node host as the fallback. Before the engine starts, so its first
/// terminal call finds the host. Without staged files a running ptyd is still used.
fn start_terminals(app: &AppHandle, host: &Host) {
    let Some(services) = &host.services else {
        return;
    };
    let paths = &host.paths;
    let resources = app.path().resource_dir().ok();
    let source = ptyd::ptyd_source(resources.as_deref());
    let mut version = ANY_PTYD.to_string();
    let mut exe = None;
    match &source {
        Some(source) => {
            version = engine::bundled_version(source, ANY_PTYD);
            match ptyd::stage_ptyd(source, &paths.runtime_dir, &paths.data_dir) {
                Ok(staged) => exe = Some(staged_ptyd(host, staged)),
                Err(e) => host.log(&format!("ptyd: could not copy the terminal host: {e}")),
            }
        }
        None => host.log("ptyd: this build has no terminal host files"),
    }
    let node_fallback = match host.engine.prepare() {
        Ok(dir) => {
            let script = dir.join("agent").join("src").join("ptyhost.js");
            Some((dir.join(engine::NODE_BIN), script))
        }
        Err(e) => {
            host.log(&format!("engine: {e}"));
            None
        }
    };
    let cfg = tp_services::PtydConfig {
        exe,
        version,
        config_dir: paths.config_dir.clone(),
        node_fallback,
        plain_child: false,
    };
    if let Err(e) = services.set_ptyd(cfg) {
        host.log(&format!("ptyd: {e}"));
    }
}

/// The version a build without ptyd files asks for: any running ptyd will do.
const ANY_PTYD: &str = "0.0.0";

/// A staged ptyd: logged, old copies collected; returns its exe.
fn staged_ptyd(host: &Host, staged: ptyd::StagedPtyd) -> PathBuf {
    let paths = &host.paths;
    if staged.kept {
        host.log(ptyd::KEPT_RUNNING);
    }
    let line = format!("ptyd: {} at {}", staged.version, staged.exe.display());
    host.log(&line);
    if let Some(dir) = staged.exe.parent() {
        ptyd::gc_ptyd(&paths.runtime_dir, &paths.data_dir, dir);
    }
    staged.exe
}

/// The host checks for git at start (host.log): its path and version, or why it is missing.
fn log_git(host: &Host) {
    match tp_services::git_check() {
        Ok(found) => host.log(&format!("git: {found}")),
        Err(e) => host.log(&format!("git: not available: {e}")),
    }
}

/// A second launch: show the editor window here, unless it is the autostart one. `open <folder>`
/// switches it to that folder. Runs on the main thread: the work goes to other threads.
fn second_launch(app: &AppHandle, args: Vec<String>, cwd: String) {
    // args[0] is the program.
    let rest = args.get(1..).unwrap_or_default();
    match termpocket_desktop_core::parse_mode(rest) {
        Mode::Background => {}
        Mode::Open(dir) => open_folder_window(app, Path::new(&cwd).join(dir)),
        _ => {
            let handle = app.clone();
            let spawned = thread::Builder::new()
                .name("open-window".into())
                .spawn(move || wins::open_any(&handle));
            if let (Err(e), Some(host)) = (spawned, app.try_state::<Host>()) {
                host.log(&format!("cannot open a window: {e}"));
            }
        }
    }
}

fn run_host(mode: Mode) {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(second_launch))
        // Editor windows draw their own title bar on Windows (wins.rs): a state saved by an older
        // version (decorated) must not bring the native title bar back.
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_state_flags(StateFlags::all().difference(StateFlags::DECORATIONS))
                .build(),
        )
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        // In-app updates (updater.rs); plugins > updater in tauri.conf.json.
        .plugin(tauri_plugin_updater::Builder::new().build())
        .invoke_handler(tauri::generate_handler![
            commands::machines_list,
            commands::machine_save,
            commands::machine_delete,
            commands::machine_connect,
            commands::host_status,
            commands::window_open,
            commands::window_switch,
            commands::window_boot,
            commands::pair_open,
            commands::pick_folder,
            commands::folder_open,
            commands::reveal,
            commands::autostart_get,
            commands::autostart_set,
            commands::migration_run,
            commands::migration_decline,
            commands::migration_revert,
            commands::app_quit,
            commands::sync_key_status,
            commands::sync_key_create,
            commands::sync_key_code,
            commands::sync_key_set,
            commands::sync_key_rotate,
            commands::sync_key_forget,
            commands::update_status,
            commands::update_check,
            commands::update_install,
            commands::update_auto_set,
        ])
        .setup(move |app| setup(app, &mode))
        .build(tauri::generate_context!())
        .expect("error while starting TermPocket");
    app.run(on_event);
}

fn on_event(app: &AppHandle, event: RunEvent) {
    match event {
        // Closing the last window keeps the host (tray, engine) running; Quit passes a code.
        RunEvent::ExitRequested { api, code, .. } if code.is_none() => api.prevent_exit(),
        RunEvent::Exit => {
            if let Some(host) = app.try_state::<Host>() {
                host.exiting.store(true, Ordering::Relaxed);
                host.engine.stop();
                if let Some(door) = &host.door {
                    door.stop();
                }
                if let Some(services) = &host.services {
                    services.shutdown();
                }
            }
        }
        // macOS: clicking the Dock icon with no window open.
        #[cfg(target_os = "macos")]
        RunEvent::Reopen { .. } => wins::open_any(app),
        _ => {}
    }
}

// ------------------------------------------------------------------------------------------------
// Command line: migrate --dry-run / --revert
// ------------------------------------------------------------------------------------------------

/// Release builds have no console: print into the one that started us, if any.
#[cfg(windows)]
fn attach_console() {
    use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
    // SAFETY: a plain Win32 call; failing (no parent console) is fine.
    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}

#[cfg(not(windows))]
fn attach_console() {}

fn cli_dry_run() -> i32 {
    let paths = Paths::detect();
    match migrate::dry_run(&paths) {
        Ok(file) => {
            let text = fs::read_to_string(&file).unwrap_or_default();
            println!("{text}");
            println!("Report written to {}", file.display());
            0
        }
        Err(e) => {
            eprintln!("migrate --dry-run failed: {e}");
            1
        }
    }
}

const RUNNING: &str = "TermPocket is running: use \"Revert to previous agent\" in its tray
menu, or quit it from the tray first.";

fn cli_revert() -> i32 {
    let paths = Paths::detect();
    let moved = migration_info(&paths).state == "done";
    let port = machines::local_config(&paths.config_dir).port;
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let timeout = Duration::from_millis(500);
    if moved && TcpStream::connect_timeout(&addr, timeout).is_ok() {
        eprintln!("{RUNNING}");
        return 1;
    }
    match migrate::revert(&paths) {
        Ok(detail) => {
            if let Err(e) = autostart::disable() {
                eprintln!("Could not turn off start at login: {e}");
            }
            println!("{detail}");
            0
        }
        Err(e) => {
            eprintln!("migrate --revert failed: {e}");
            1
        }
    }
}

/// m67 D4: the release profile unwinds (so a panic in a door task ends only that task, which is
/// restarted). Every other thread keeps the old crash-and-restart behaviour: the panic is logged
/// (location and message, redacted) to engine.log, then the process aborts, unless the panicking
/// thread is one of the door runtime's (`tp-door*`).
fn install_panic_hook() {
    let log_file = Paths::detect().logs_dir.join("engine.log");
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let current = thread::current();
        let name = current.name().unwrap_or("unnamed").to_string();
        let payload = info.payload();
        let message = match payload.downcast_ref::<&str>() {
            Some(text) => (*text).to_string(),
            None => payload
                .downcast_ref::<String>()
                .cloned()
                .unwrap_or_default(),
        };
        let place = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_default();
        let line = format!("panic in thread {name} at {place}: {message}");
        append_log(&log_file, &tp_door::redact(&line));
        default_hook(info);
        if !name.starts_with("tp-door") {
            std::process::abort();
        }
    }));
}

fn main() {
    install_panic_hook();
    let raw: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    // The hidden `engine` subcommand (m67 D3), before Tauri: no tray, no windows.
    if raw.first().is_some_and(|a| a == "engine") {
        std::process::exit(headless::run(&raw[1..]));
    }
    let args: Vec<String> = raw
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let mode = termpocket_desktop_core::parse_mode(&args);
    let code = match mode {
        Mode::MigrateDryRun => {
            attach_console();
            cli_dry_run()
        }
        Mode::MigrateRevert => {
            attach_console();
            cli_revert()
        }
        Mode::Usage(text) => {
            attach_console();
            eprintln!("{text}");
            2
        }
        Mode::Window | Mode::Background | Mode::Open(_) => {
            run_host(mode);
            0
        }
    };
    std::process::exit(code);
}
