// TermPocket: one program. `--background` (autostart) is the host: tray, the engine (the Node
// agent, hidden), migration of a legacy install. A normal launch opens an editor window in the
// running host, or becomes the host and opens one. `migrate --dry-run` / `--revert` run and exit.
// See apps/desktop/README.md.

// No console window next to the app in release builds on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod commands;
mod tray;
mod wins;

use std::fs;
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tauri::{App, AppHandle, Emitter, Manager, RunEvent};
use termpocket_desktop_core::engine::{self, EngineSetup, HostMode, HostStatus, Supervisor};
use termpocket_desktop_core::machines::{self, Machine, LOCAL_ID};
use termpocket_desktop_core::paths::{self, Paths};
use termpocket_desktop_core::{append_log, autostart, migrate, migration_info, Mode};

/// The event every window gets when host-status changes.
pub const STATUS_EVENT: &str = "host-status";

/// The host's state, managed by Tauri.
pub struct Host {
    pub paths: Paths,
    pub engine: Supervisor,
    mode: Mutex<HostMode>,
    machines_gate: Mutex<()>,
    pub windows: Mutex<Vec<wins::Entry>>,
    pub next_window: AtomicU64,
    pub tray_model: Mutex<Option<tray::Model>>,
    autostart_on: Mutex<Option<bool>>,
    pc_name: String,
    /// Quitting: status changes no longer reach the tray or the windows.
    exiting: AtomicBool,
}

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Host {
    fn new(paths: Paths, engine: Supervisor) -> Host {
        Host {
            paths,
            engine,
            mode: Mutex::new(HostMode::Deciding),
            machines_gate: Mutex::new(()),
            windows: Mutex::new(Vec::new()),
            next_window: AtomicU64::new(0),
            tray_model: Mutex::new(None),
            autostart_on: Mutex::new(None),
            pc_name: machines::this_pc_name(),
            exiting: AtomicBool::new(false),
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
        let current = self.engine.status();
        engine::compose(&current, self.mode(), migration, legacy_port)
    }

    /// This PC in the machines list: the engine (or the legacy agent) on loopback.
    pub fn local_machine(&self) -> Machine {
        let mut config = machines::local_config(&self.paths.config_dir);
        if let Some(port) = self.engine.status().port {
            config.port = port;
        }
        Machine {
            id: LOCAL_ID.into(),
            name: self.pc_name.clone(),
            url: config.url(),
            last_used: None,
            local: true,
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
    let result = migrate::revert(&host.paths);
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
pub fn quit(app: &AppHandle, end_terminals: bool) -> Result<(), String> {
    let host = app.state::<Host>();
    if end_terminals {
        let ended = host.engine.end_terminals()?;
        host.log(&format!("ended all terminals: {ended}"));
    }
    host.exiting.store(true, Ordering::Relaxed);
    host.engine.stop();
    app.exit(0);
    Ok(())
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
    };
    let supervisor = Supervisor::new(setup, listener);
    app.manage(Host::new(paths, supervisor));
    let host = app.state::<Host>();
    host.log(&format!("host started ({mode:?})"));
    import_m0_machines(&host);
    tray::create(app.handle())?;
    if *mode == Mode::Window {
        wins::open_any(app.handle());
    }
    let handle = app.handle().clone();
    std::thread::Builder::new()
        .name("host-start".into())
        .spawn(move || start_host(&handle))?;
    Ok(())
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
        if let Err(e) = host.engine.start() {
            host.log(&format!("engine: {e}"));
        }
        first_run_autostart(&host);
        notify(app);
    }
}

/// A second launch: open (or focus) a window here, unless it is the autostart one.
fn second_launch(app: &AppHandle, args: Vec<String>, _cwd: String) {
    if !args.iter().any(|a| a == "--background") {
        wins::open_any(app);
    }
}

fn run_host(mode: Mode) {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(second_launch))
        .plugin(tauri_plugin_window_state::Builder::default().build())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![
            commands::machines_list,
            commands::machine_save,
            commands::machine_delete,
            commands::machine_connect,
            commands::host_status,
            commands::window_open,
            commands::pair_open,
            commands::pick_folder,
            commands::autostart_get,
            commands::autostart_set,
            commands::migration_run,
            commands::migration_decline,
            commands::migration_revert,
            commands::app_quit,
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

fn main() {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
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
        Mode::Window | Mode::Background => {
            run_host(mode);
            0
        }
    };
    std::process::exit(code);
}
