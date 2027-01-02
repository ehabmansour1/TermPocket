// TermPocket: one program. `--background` (autostart) is the host: tray, the front door (tp-door
// in its Serve mode, in-process: the phone app, /ws, /vscode, pairing, the relay client; m67 M7),
// the file services (tp-services, in-process, which also keep the terminal host termpocket-ptyd
// running), migration of a legacy install. A normal launch shows the last used editor window of
// the running host, or becomes the host and opens the windows that were open last; `open
// <folder>` shows that folder in a window. `migrate --dry-run` / `--revert` run and exit; `engine --managed …`
// (hidden, headless.rs) runs the services and the front door without a tray or windows.
// See apps/desktop/README.md.

// No console window next to the app in release builds on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod commands;
mod headless;
mod pairing;
mod tray;
mod updater;
mod updatewin;
mod wins;

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tauri::{App, AppHandle, Emitter, Manager, RunEvent};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_window_state::{AppHandleExt, StateFlags};
use termpocket_desktop_core::frontdoor::{self, DoorControl, DoorSetup};
use termpocket_desktop_core::ghtoken;
use termpocket_desktop_core::hoststatus::{self, HostMode, HostStatus};
use termpocket_desktop_core::machines::{self, Machine, LOCAL_ID};
use termpocket_desktop_core::paths::{self, Paths};
use termpocket_desktop_core::power::{self, QUIT_ANYWAY, WAIT};
use termpocket_desktop_core::ptyd;
use termpocket_desktop_core::synckey;
use termpocket_desktop_core::{append_log, autostart, migrate, migration_info, Mode};
use tp_services::{FlushKind, LinkOptions, LocalLink, OpenedFolder};

/// The event every window gets when host-status changes.
pub const STATUS_EVENT: &str = "host-status";
/// Sent to every window before Quit stops the front door: the folder windows back up their unsaved
/// files (hot exit) and flush their state while the door can still carry them to the services.
pub const BEFORE_QUIT_EVENT: &str = "tp-before-quit";
/// How long Quit waits for those backups when a folder window is open.
const BACKUP_GRACE: Duration = Duration::from_millis(1500);
/// How often the tray tooltip asks for the safe line (2.4, C4.5).
const TIP_EVERY: Duration = Duration::from_secs(30);

pub const NO_SERVICES: &str = "File services are not running. Restart TermPocket from the tray.";
const NOT_MOVED: &str = "Move TermPocket into the app first (Welcome page) to open folders.";
const STARTING: &str = "TermPocket is still starting: try again in a moment";
/// The services' error while the front door has not written config.json's machineId yet.
const MACHINE_UNKNOWN: &str = "the machine id is not known yet";
/// Added to the result of "Revert to previous agent": the old agent knows only the master token.
const REVERT_NOTE: &str = "Computers and phones paired with a code cannot connect until \
                           TermPocket runs its own front door again; phones paired with the old \
                           QR link keep working.";
/// `open <folder>` at the first launch waits this long for the host to finish starting.
const OPEN_WAIT: Duration = Duration::from_secs(20);
const OPEN_POLL: Duration = Duration::from_millis(250);

/// The host's state, managed by Tauri.
pub struct Host {
    pub paths: Paths,
    /// The front door (tp-door Serve, in-process): its status, start, stop, pairing answers.
    pub door: DoorControl,
    /// The file services (None when they could not start: folders cannot be opened then, and the
    /// front door cannot start).
    pub services: Option<tp_services::Services>,
    mode: Mutex<HostMode>,
    machines_gate: Mutex<()>,
    /// The editor windows and what they show (wins.rs).
    pub windows: Mutex<Vec<wins::Entry>>,
    /// The windows that were open last opened again in this run, or there were none (wins.rs).
    restored: AtomicBool,
    pub tray_model: Mutex<Option<tray::Model>>,
    autostart_on: Mutex<Option<bool>>,
    pc_name: String,
    /// Quitting: status changes no longer reach the tray or the windows, and the exit flush is
    /// not needed (Quit or the end of the session flushed).
    exiting: AtomicBool,
    /// Pairing requests already announced (dialog shown, or left to a focused window's toast).
    pub pair_shown: Mutex<HashSet<String>>,
    /// The tray tooltip's safe line (2.4, C14), None while handoff is off.
    safe_line: Mutex<Option<String>>,
}

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Host {
    fn new(paths: Paths, door: DoorControl, services: Option<tp_services::Services>) -> Host {
        Host {
            paths,
            door,
            services,
            mode: Mutex::new(HostMode::Deciding),
            machines_gate: Mutex::new(()),
            windows: Mutex::new(Vec::new()),
            restored: AtomicBool::new(false),
            tray_model: Mutex::new(None),
            autostart_on: Mutex::new(None),
            pc_name: machines::this_pc_name(),
            exiting: AtomicBool::new(false),
            pair_shown: Mutex::new(HashSet::new()),
            safe_line: Mutex::new(None),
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
        let mut current = self.door.status();
        // A request the front door has already timed out is no longer offered.
        current.prune_requests(machines::now_ms());
        hoststatus::compose(&current, self.mode(), migration, legacy_port)
    }

    /// This PC in the machines list: the front door (or the legacy agent) on loopback.
    pub fn local_machine(&self) -> Machine {
        let engine = self.door.status();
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

/// The front door's log lines go to `<logs>/engine.log` (the file the Node engine wrote; D22).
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

/// The first host run that owns this PC turns start at login on (release builds only).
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
    let result = migrate::run(&host.paths, &host.door);
    match &result {
        Ok(detail) => {
            host.log(&format!("migration done: {detail}"));
            host.set_mode(HostMode::Managed);
            start_terminals(app, &host);
            if !host.door.is_wanted() {
                let _ = host.door.start();
            }
            first_run_autostart(&host);
            wins::managed_now(app);
        }
        Err(e) => {
            // migrate.rs already stopped the front door it started and rolled back to the legacy
            // agent. Nothing to stop here: on a refusal (busy, nothing to move) the door may be
            // one that runs on purpose, or the one a move in progress just started.
            host.log(&format!("migration failed: {e}"));
        }
    }
    notify(app);
    result
}

/// Goes back to the legacy agent: the front door stops first (the legacy agent needs the port).
pub fn run_revert(app: &AppHandle) -> Result<String, String> {
    let host = app.state::<Host>();
    // Never stop the front door that a move in progress has just started.
    if migrate::busy() {
        return Err(migrate::BUSY.to_string());
    }
    let declined = |paths: &Paths| migrate::state(paths).state == migrate::Phase::Declined;
    let was_declined = declined(&host.paths);
    host.door.stop();
    let outcome = migrate::revert(&host.paths);
    let result = outcome.map(|detail| format!("{detail} {REVERT_NOTE}"));
    // A revert that got half way (problems restoring a task) still started the legacy agent and
    // left the state "declined": the front door must stay off, it would take the agent's port.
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
        // Nothing was reverted (busy, nothing to revert): the front door that ran runs again.
        let _ = host.door.start();
    }
    notify(app);
    result
}

/// "Not now": the front door stays off; this app is a client of the legacy agent.
pub fn decline_migration(app: &AppHandle) {
    let host = app.state::<Host>();
    migrate::decline(&host.paths);
    notify(app);
}

/// Quits the host. Terminals keep running unless `end_terminals`.
///
/// Runs off the main thread (the tray's background action, the `app_quit` command): it waits for
/// the Quit warning, the windows' backups, then for the front door. [Wait] in the warning cancels
/// the quit; "Quit and end all terminals" has its own confirmation and no warning.
pub fn quit(app: &AppHandle, end_terminals: bool) -> Result<(), String> {
    if !end_terminals && !quit_anyway(app) {
        return Ok(());
    }
    prepare_exit(app, end_terminals);
    app.exit(0);
    Ok(())
}

/// The Quit warning (2.4, C4.5) while projects are not all on the server yet: "Not everything is
/// on your server yet (3 projects)." [Quit anyway] [Wait]. Closing it waits. True: quit. Blocks
/// (off the main thread).
fn quit_anyway(app: &AppHandle) -> bool {
    let Some(host) = app.try_state::<Host>() else {
        return true;
    };
    let services = host.services.as_ref();
    let pending = services.map_or(0, |s| s.handoff_pending());
    let Some(text) = power::quit_warning(pending) else {
        return true;
    };
    let (tx, rx) = mpsc::channel();
    let buttons = MessageDialogButtons::OkCancelCustom(QUIT_ANYWAY.into(), WAIT.into());
    app.dialog()
        .message(text)
        .title("TermPocket")
        .kind(MessageDialogKind::Warning)
        .buttons(buttons)
        .show(move |anyway| {
            let _ = tx.send(anyway);
        });
    let anyway = rx.recv().unwrap_or(false);
    if !anyway {
        host.log(&format!("quit: waits for the upload ({pending} projects)"));
    }
    anyway
}

/// Everything Quit does before the process exits: the windows back up their unsaved files, the
/// last uploads go, the front door and the file services stop; the terminal host (and its
/// terminals) keeps running unless `end_terminals`. Also run before an update installs
/// (updater.rs), without the Quit warning. Off the main thread.
pub fn prepare_exit(app: &AppHandle, end_terminals: bool) {
    let host = app.state::<Host>();
    // `app.exit` never fires the windows' close handlers: ask them to back up first, while the
    // front door still carries the backups to the file services.
    let _ = app.emit(BEFORE_QUIT_EVENT, ());
    keep_bounds(app);
    let editors = app.webview_windows();
    if editors.keys().any(|label| label.starts_with("wb-")) {
        thread::sleep(BACKUP_GRACE);
    }
    host.exiting.store(true, Ordering::Relaxed);
    // The last uploads (C4.4, ≤ 8 s) while the front door still carries them to the relay: the
    // most active projects, the terminals' and Claude's last copies, then the full scrollback
    // and the server copy's dirty trees.
    if let Some(services) = &host.services {
        let (done, left) = services.flush_all(power::budget(FlushKind::Quit));
        host.log(&format!("flush at quit: {done} done, {left} left"));
    }
    // The front door first (its sockets close with 1001, the relay client and the helper stop;
    // at most 5 s), then the services.
    host.door.stop();
    // The services stop before the terminals end: they would otherwise start the terminal host
    // again.
    if let Some(services) = &host.services {
        services.shutdown();
    }
    if end_terminals {
        end_all_terminals(&host);
    }
}

/// Writes where the windows are. The plugin does it at `RunEvent::Exit`, which never comes when an
/// update's installer ends the process. On the main thread: the plugin's own window events run
/// there, and both take its lock.
fn keep_bounds(app: &AppHandle) {
    let handle = app.clone();
    let save = move || {
        if let Err(e) = handle.save_window_state(window_state_flags()) {
            handle.state::<Host>().log(&format!("window state: {e}"));
        }
    };
    let _ = app.run_on_main_thread(save);
}

/// What the window-state plugin keeps. Editor windows draw their own title bar on Windows
/// (wins.rs): a state saved by an older version (decorated) must not bring the native title bar
/// back. Not VISIBLE either: restoring it also focuses the window, and the editor windows that
/// open again after "Update by itself" must not take the focus (wins.rs shows and focuses the
/// other windows itself).
fn window_state_flags() -> StateFlags {
    StateFlags::all().difference(StateFlags::DECORATIONS | StateFlags::VISIBLE)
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
    // On a fresh install config.json gets its machineId only when the front door first starts.
    match services.open_folder(dir) {
        Ok(folder) => Ok(folder),
        Err(e) if e.contains(MACHINE_UNKNOWN) => Err(OpenError::Starting(e)),
        Err(e) => Err(OpenError::Failed(e)),
    }
}

/// `open <folder>` (the first launch or a second one): shows that folder in an editor window
/// (wins.rs: its own, one without a folder, or a new one). Runs on its own thread, because at the
/// first launch it races the host's start.
fn open_folder_window(app: &AppHandle, dir: PathBuf) {
    let handle = app.clone();
    let spawned = thread::Builder::new()
        .name("open-folder".into())
        .spawn(move || open_folder_now(&handle, &dir));
    if let (Err(e), Some(host)) = (spawned, app.try_state::<Host>()) {
        host.log(&format!("cannot open a folder: {e}"));
    }
}

/// Waits for the host, opens the folder in the services, then shows it in an editor window on the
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
    let app_version = app.package_info().version.to_string();
    let resources = frontdoor::resource_dir(app.handle());
    let services = start_services(&paths, app_version.clone());
    // The phone app (`<resources>/web`; TERMPOCKET_WEB_DIR in development).
    let env_web = std::env::var_os(frontdoor::WEB_DIR_ENV);
    let web_root = frontdoor::web_root(env_web, resources.as_deref());
    if web_root.is_none() {
        host_log(&paths, frontdoor::NO_WEB);
    }
    // The windows helper (winhelper.ps1 + winhelper.cs) ships in `<resources>/helper` (M6b).
    let helper_dir = resources.map(|d| d.join(frontdoor::HELPER_DIR));
    let handle = app.handle().clone();
    let listener: frontdoor::Listener = Box::new(move |status: &hoststatus::EngineStatus| {
        // The relay's news of a newer version (its `update` push): the updater checks soon.
        updater::on_engine_status(&handle, status.relay_update.as_deref());
        notify(&handle);
    });
    // Not started here: start_host starts it once the terminal host is there (m67 §2.7).
    let setup = DoorSetup {
        paths: paths.clone(),
        version: app_version,
        services: services.clone(),
        web_root,
        helper_dir,
        log: door_logger(&paths),
    };
    let door = DoorControl::new(setup, listener);
    app.manage(Host::new(paths, door, services));
    let host = app.state::<Host>();
    host.log(&format!("host started ({mode:?})"));
    import_m0_machines(&host);
    // An update restarted the app with editor windows open: open them again (also after
    // `--background`, the arguments the old version ran with).
    let reopen = updater::take_reopen(&host.paths.data_dir);
    let (data_dir, config_dir) = (host.paths.data_dir.clone(), host.paths.config_dir.clone());
    let quiet = updater::init(app.handle(), data_dir, config_dir);
    tray::create(app.handle())?;
    // On the main thread: macOS registers its NSWorkspace observers here.
    install_power_hooks(app.handle(), &host);
    start_tray_tip(app.handle());
    match mode {
        // Right after "Update by itself" the user may be typing in another app, and the installer
        // passed on the old arguments (a start from the Start menu has none): only the editor
        // window that was open opens again, without the focus.
        _ if quiet => {
            host.log("update: started again after updating by itself");
            if reopen {
                wins::reopen_quietly(app.handle());
            }
        }
        Mode::Window => wins::open_any(app.handle()),
        // Before `open <folder>`: the restart passes on the arguments the old version ran with.
        _ if reopen => wins::open_any(app.handle()),
        Mode::Open(dir) => {
            // Relative to the directory the command was typed in.
            let cwd = std::env::current_dir().unwrap_or_default();
            open_folder_window(app.handle(), cwd.join(dir));
        }
        _ => {}
    }
    let handle = app.handle().clone();
    std::thread::Builder::new()
        .name("host-start".into())
        .spawn(move || start_host(&handle))?;
    Ok(())
}

/// Starts the file services (in this process, on their own runtime). Without them the app works
/// as in M1: VS Code windows of other PCs, no folders, no front door.
fn start_services(paths: &Paths, version: String) -> Option<tp_services::Services> {
    let config = tp_services::Config {
        config_dir: paths.config_dir.clone(),
        data_dir: paths.data_dir.clone(),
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

/// Decides who owns this PC: the front door, or a legacy agent install that is not moved yet (or
/// that the user kept with "Not now" or a revert).
fn start_host(app: &AppHandle) {
    let host = app.state::<Host>();
    // First: it also rolls back a migration that a crash interrupted.
    migrate::deferred_cleanup(&host.paths);
    // The Node engine copies of older builds go (both OSes, m67 D13), unless a terminal host
    // still runs from one (review RC6). At every start: a kept copy goes once it is unused.
    let p = &host.paths;
    for line in frontdoor::gc_engine_runtimes(&p.runtime_dir, &p.data_dir, &p.config_dir) {
        host.log(&line);
    }
    let moved = migration_info(&host.paths).state == "done";
    let legacy = !moved && termpocket_desktop_core::legacy_present(&host.paths);
    if legacy {
        // Nothing starts until "Move" (run_migration): the legacy agent keeps its port.
        host.log("legacy agent found: the front door stays off");
        host.set_mode(HostMode::Legacy);
        notify(app);
    } else {
        host.set_mode(HostMode::Managed);
        // The terminal host first (m67 §2.7): the door's first terminal call finds it.
        start_terminals(app, &host);
        if let Err(e) = host.door.start() {
            host.log(&format!("front door: {e}"));
        }
        first_run_autostart(&host);
        notify(app);
        wins::managed_now(app);
    }
    log_git(&host);
}

/// Stages termpocket-ptyd and hands it to the file services, which find (or start) the terminal
/// host (M6b: no Node fallback host any more). Before the front door starts, so its first
/// terminal call finds the host. Without staged files a running ptyd is still used.
fn start_terminals(app: &AppHandle, host: &Host) {
    let Some(services) = &host.services else {
        return;
    };
    let paths = &host.paths;
    let resources = frontdoor::resource_dir(app);
    let source = ptyd::ptyd_source(resources.as_deref());
    let mut version = ANY_PTYD.to_string();
    let mut exe = None;
    match &source {
        Some(source) => {
            version = hoststatus::bundled_version(source, ANY_PTYD);
            match ptyd::stage_ptyd(source, &paths.runtime_dir, &paths.data_dir) {
                Ok(staged) => exe = Some(staged_ptyd(host, staged)),
                Err(e) => host.log(&format!("ptyd: could not copy the terminal host: {e}")),
            }
        }
        None => host.log("ptyd: this build has no terminal host files"),
    }
    let cfg = tp_services::PtydConfig {
        exe,
        version,
        config_dir: paths.config_dir.clone(),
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

// ------------------------------------------------------------------------------------------------
// Flushes at shutdown and sleep, the tray's safe line (2.4 handoff, C4.5; power.rs)
// ------------------------------------------------------------------------------------------------

/// Windows: the end-session window (shut down, restart, log-off, suspend). macOS: the will-sleep
/// and will-power-off observers. Each flush is logged to host.log.
fn install_power_hooks(app: &AppHandle, host: &Host) {
    let Some(services) = host.services.clone() else {
        return;
    };
    let paths = host.paths.clone();
    let flush: power::FlushFn = Arc::new(move |budget: Duration, kind: FlushKind| {
        let (done, left) = services.flush_all_kind(budget, kind);
        let line = format!("flush ({kind:?}): {done} done, {left} left");
        host_log(&paths, &line);
        (done, left)
    });
    let handle = app.clone();
    let end: power::EndFn = Arc::new(move || end_session(&handle));
    power::install(power::Hooks { flush, end });
}

/// Windows ends the session (after its flush): the front door stops, then the services, as at
/// exit.
fn end_session(app: &AppHandle) {
    let Some(host) = app.try_state::<Host>() else {
        return;
    };
    host.exiting.store(true, Ordering::Relaxed);
    host.log("the session ends: stopping the front door and the services");
    host.door.stop();
    if let Some(services) = &host.services {
        services.shutdown();
    }
}

/// `RunEvent::Exit` without Quit: the last uploads within 3 s.
fn exit_flush(host: &Host) {
    let Some(services) = &host.services else {
        return;
    };
    let kind = FlushKind::Exit;
    let (done, left) = services.flush_all_kind(power::budget(kind), kind);
    host.log(&format!("flush at exit: {done} done, {left} left"));
}

/// The tray tooltip: the status line and, while handoff is on, the safe line (C14).
pub fn tray_tooltip(host: &Host, status_line: &str) -> String {
    let safe = lock(&host.safe_line).clone();
    power::tooltip(status_line, safe.as_deref())
}

/// The safe line comes from `sync.handoff.get` every 30 s, over an in-process link of the
/// tray's own (one link for the host's lifetime, so services.log gets no line per call).
fn start_tray_tip(app: &AppHandle) {
    let handle = app.clone();
    let spawned = thread::Builder::new()
        .name("tray-tip".into())
        .spawn(move || tray_tip_loop(&handle));
    if let (Err(e), Some(host)) = (spawned, app.try_state::<Host>()) {
        host.log(&format!("tray: no safe line: {e}"));
    }
}

/// Until Quit, or until the services stop.
fn tray_tip_loop(app: &AppHandle) {
    let Some(host) = app.try_state::<Host>() else {
        return;
    };
    let Some(services) = host.services.clone() else {
        return;
    };
    let opts = LinkOptions { serves_net: false };
    let Ok((mut link, _ready)) = services.attach_local(opts) else {
        return;
    };
    let mut id = 0;
    while !host.exiting.load(Ordering::Relaxed) {
        id += 1;
        let Some(answer) = handoff_get(&mut link, id) else {
            return;
        };
        // An error (handoff unknown to these services, a failure) shows no safe line.
        let now = machines::now_ms();
        let line = answer.ok().and_then(|get| power::safe_line(&get, now));
        show_safe_line(app, &host, line);
        thread::sleep(TIP_EVERY);
    }
}

/// `sync.handoff.get` over the tray's link: its answer (`Err`: the error code), or None once the
/// services stopped. The events the link also gets meanwhile are skipped.
fn handoff_get(link: &mut LocalLink, id: u64) -> Option<Result<Value, String>> {
    link.send(&power::get_call(id));
    tauri::async_runtime::block_on(async {
        while let Some(line) = link.recv().await {
            if let Some(answer) = power::res_of(&line, id) {
                return Some(answer);
            }
        }
        None
    })
}

/// Keeps the safe line for the next menu rebuild (tray.rs) and shows it now when it changed.
fn show_safe_line(app: &AppHandle, host: &Host, line: Option<String>) {
    {
        let mut shown = lock(&host.safe_line);
        if *shown == line {
            return;
        }
        *shown = line;
    }
    let Some(tray) = app.tray_by_id(tray::TRAY_ID) else {
        return;
    };
    let status = hoststatus::status_line(&host.status());
    let _ = tray.set_tooltip(Some(tray_tooltip(host, &status)));
}

/// A second launch: show the last used editor window, unless it is the autostart one. `open
/// <folder>` shows that folder. Runs on the main thread: the work goes to other threads.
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
        // The update window is always small and centred (updatewin.rs).
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_state_flags(window_state_flags())
                .with_denylist(&[updatewin::LABEL])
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
            commands::window_list,
            commands::window_boot,
            commands::pair_open,
            commands::pick_folder,
            commands::folder_open,
            commands::reveal,
            commands::clipboard_read,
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
            commands::update_window_open,
            commands::update_self_set,
            commands::update_activity,
            commands::update_backed_up,
        ])
        .setup(move |app| setup(app, &mode))
        .build(tauri::generate_context!())
        .expect("error while starting TermPocket");
    app.run(on_event);
}

fn on_event(app: &AppHandle, event: RunEvent) {
    match event {
        // Closing the last window keeps the host (tray, front door) running; Quit passes a code.
        RunEvent::ExitRequested { api, code, .. } if code.is_none() => api.prevent_exit(),
        RunEvent::Exit => {
            if let Some(host) = app.try_state::<Host>() {
                let exiting = host.exiting.swap(true, Ordering::Relaxed);
                // An exit without Quit (the system ends the app): a short last upload, unless an
                // end-of-session flush just ran.
                if power::exit_flush_wanted(exiting, power::end_session_age()) {
                    exit_flush(&host);
                }
                host.door.stop();
                if let Some(services) = &host.services {
                    services.shutdown();
                }
            }
        }
        // macOS: clicking the Dock icon with no window open.
        #[cfg(target_os = "macos")]
        RunEvent::Reopen { .. } => wins::open_any(app),
        RunEvent::WindowEvent { label, event, .. } => {
            wins::on_window_event(app, &label, &event);
        }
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
/// thread is one of the door runtime's (`tp-door*`). `log_file` None (the `engine` subcommand,
/// which may run on temporary folders): the redacted line goes to stderr only, never into this
/// user's engine.log.
fn install_panic_hook(log_file: Option<PathBuf>) {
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
        let line = tp_door::redact(&format!("panic in thread {name} at {place}: {message}"));
        match &log_file {
            Some(file) => {
                append_log(file, &line);
                default_hook(info);
            }
            // The default hook would print the message unredacted.
            None => {
                let _ = writeln!(std::io::stderr(), "{line}");
            }
        }
        if !name.starts_with("tp-door") {
            std::process::abort();
        }
    }));
}

fn main() {
    let raw: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let engine_cmd = raw.first().is_some_and(|a| a == "engine");
    // First, before any thread starts (D4).
    let log_file = (!engine_cmd).then(|| Paths::detect().logs_dir.join("engine.log"));
    install_panic_hook(log_file);
    // The hidden `engine` subcommand (m67 D3), before Tauri: no tray, no windows.
    if engine_cmd {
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
