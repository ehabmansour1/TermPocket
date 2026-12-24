//! In-app updates (tauri-plugin-updater; packages signed with the project's minisign key).
//!
//! The host reads `plugins > updater > endpoints` (latest.json on the rolling `desktop-updates`
//! release) 30 s after it starts and then every 6 hours while "Check for updates automatically" is
//! on (`<data>/updates.json`, `{"auto": true}` by default; release builds only), and whenever the
//! user asks (tray "Check for Updates…", the palette). A newer version is downloaded in the
//! background to `<data>/updates/` and then offered: the tray shows "Restart to Update (x.y.z)",
//! the editor window a status bar item and a notice (`tp-update` events, `update_status`). Nothing
//! restarts until the user clicks.
//!
//! Installing quits like the tray's "Quit (terminals keep running)" (`crate::prepare_exit`): the
//! windows back up their unsaved editors, the front door and the file services stop, and
//! termpocket-ptyd keeps running, so the new version adopts the same terminals.
//! - Windows: the plugin runs the NSIS installer with `/P /UPDATE /R` (passive: a progress bar, no
//!   pages, the old version is never uninstalled first) and this process exits right after
//!   (`on_before_exit` runs the quit above first); the installer starts the new version.
//! - macOS: the plugin replaces TermPocket.app in place (the .app.tar.gz), then the app restarts.
//!
//! When the editor window was open, the new version opens it again (`<data>/update-reopen`), also
//! when it was started with `--background`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_updater::{Update, UpdaterExt};
use termpocket_desktop_core::machines::now_ms;

use crate::{lock, wins, Host};

/// Sent to every window when the updater's state changes (the `update_status` payload).
pub const EVENT: &str = "tp-update";
/// The first automatic check, this long after the host started.
const FIRST_CHECK: Duration = Duration::from_secs(30);
/// Automatic checks are this far apart (ms).
const EVERY_MS: u64 = 6 * 60 * 60 * 1000;
/// How often the automatic checks look at the clock (a PC that slept checks soon after waking).
const TICK: Duration = Duration::from_secs(60);
/// `<data>/updates.json`: `{"auto": true}`.
const PREFS_FILE: &str = "updates.json";
/// `<data>/updates/`: the downloaded package (cleared at start; only the newest one is kept).
const PACKAGE_DIR: &str = "updates";
/// `<data>/update-reopen`: the editor window was open when the update was installed.
const REOPEN_FILE: &str = "update-reopen";

const CHECK_BUSY: &str = "Checking for Updates…";
const DOWNLOAD_BUSY: &str = "Downloading Update…";
const INSTALL_BUSY: &str = "Restarting to Update…";
const NOTHING_READY: &str = "No update is ready to install yet.";
const ALREADY: &str = "TermPocket is already checking for updates.";
const RESTART: &str = "Restart to Update";
const LATER: &str = "Later";

/// Who asked for a check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// The automatic checks.
    Timer,
    /// The tray's "Check for Updates…": the answer is a native dialog.
    Tray,
    /// An editor window (palette): the answer arrives as `tp-update`.
    Window,
}

/// A downloaded update, verified by the plugin, waiting for the user.
#[derive(Clone)]
struct Ready {
    update: Update,
    file: PathBuf,
}

#[derive(Clone)]
enum Phase {
    Idle,
    Checking,
    Downloading(String),
    Ready(Box<Ready>),
    Installing(String),
    Failed(String),
}

/// The result of one check.
enum Outcome {
    UpToDate,
    Ready(String),
    Failed(String),
}

/// The updater's state, managed by Tauri.
pub struct Updates {
    data_dir: PathBuf,
    phase: Mutex<Phase>,
    /// A check (and its download) runs.
    busy: AtomicBool,
    /// The running (or last) check was asked for by the user.
    manual: AtomicBool,
    /// When the last check finished (ms since the epoch).
    checked_at: Mutex<Option<u64>>,
    /// Windows: the host already stopped for the installer (`on_before_exit` ran).
    stopped: AtomicBool,
}

/// `update_status` and the `tp-update` payload.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatus {
    /// "idle" | "checking" | "downloading" | "ready" | "installing" | "error"
    state: &'static str,
    /// This app's version.
    current: String,
    /// The update's version (downloading, ready, installing).
    version: Option<String>,
    /// The update's notes (ready).
    notes: Option<String>,
    /// Why the last check or install failed (error).
    error: Option<String>,
    /// When the last check finished (ms since the epoch).
    checked_at: Option<u64>,
    /// The running (or last) check was asked for by the user.
    manual: bool,
    /// "Check for updates automatically".
    auto: bool,
}

/// What the tray menu shows for updates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrayUpdate {
    /// The downloaded version: "Restart to Update (x.y.z)".
    pub ready: Option<String>,
    /// While a check, download or install runs: the disabled "Check for Updates…" item's text.
    pub busy: Option<&'static str>,
}

impl Updates {
    fn new(data_dir: PathBuf) -> Updates {
        Updates {
            data_dir,
            phase: Mutex::new(Phase::Idle),
            busy: AtomicBool::new(false),
            manual: AtomicBool::new(false),
            checked_at: Mutex::new(None),
            stopped: AtomicBool::new(false),
        }
    }

    /// Marks a check as running; false when one runs already or an update is being installed.
    fn begin(&self, origin: Origin) -> bool {
        let asked = origin != Origin::Timer;
        if matches!(*lock(&self.phase), Phase::Installing(_)) {
            return false;
        }
        if self.busy.swap(true, Ordering::SeqCst) {
            if asked {
                self.manual.store(true, Ordering::SeqCst);
            }
            return false;
        }
        self.manual.store(asked, Ordering::SeqCst);
        let mut phase = lock(&self.phase);
        // A downloaded update stays offered while the feed is read again.
        if !matches!(*phase, Phase::Ready(_)) {
            *phase = Phase::Checking;
        }
        true
    }

    /// Changes the phase, except while an update is being installed.
    fn set_phase(&self, next: Phase) {
        let mut phase = lock(&self.phase);
        if !matches!(*phase, Phase::Installing(_)) {
            *phase = next;
        }
    }

    fn ready(&self) -> Option<Box<Ready>> {
        match &*lock(&self.phase) {
            Phase::Ready(ready) => Some(ready.clone()),
            _ => None,
        }
    }

    /// Writes the downloaded package to `<data>/updates/` (only the newest one is kept). An older
    /// package is removed only once this one is written: when writing fails, the update downloaded
    /// earlier is still offered (`fetch`) and its file must still be there.
    fn save_package(&self, version: &str, bytes: &[u8]) -> Result<PathBuf, String> {
        let dir = self.data_dir.join(PACKAGE_DIR);
        fs::create_dir_all(&dir).map_err(text)?;
        let safe: String = version
            .chars()
            .filter(|&c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
            .collect();
        let file = dir.join(format!("TermPocket-{safe}.update"));
        fs::write(&file, bytes).map_err(text)?;
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                if entry.path() != file {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        Ok(file)
    }

    fn mark_reopen(&self, reopen: bool) {
        let file = self.data_dir.join(REOPEN_FILE);
        if reopen {
            let _ = fs::write(file, b"1\n");
        } else {
            let _ = fs::remove_file(file);
        }
    }
}

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn log(app: &AppHandle, line: &str) {
    if let Some(host) = app.try_state::<Host>() {
        host.log(line);
    }
}

fn tell(app: &AppHandle, message: String, kind: MessageDialogKind) {
    app.dialog()
        .message(message)
        .title("TermPocket")
        .kind(kind)
        .show(|_| {});
}

/// "Check for updates automatically" (on unless `<data>/updates.json` says `"auto": false`).
fn auto_enabled(data_dir: &Path) -> bool {
    let body = fs::read_to_string(data_dir.join(PREFS_FILE)).unwrap_or_default();
    let prefs: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
    let auto = prefs.get("auto").and_then(serde_json::Value::as_bool);
    auto.unwrap_or(true)
}

/// Whether the previous version asked this one to open the editor window (removes the mark).
pub fn take_reopen(data_dir: &Path) -> bool {
    fs::remove_file(data_dir.join(REOPEN_FILE)).is_ok()
}

/// Manages the updater's state and starts the automatic checks (release builds).
pub fn init(app: &AppHandle, data_dir: PathBuf) {
    // A package left by an earlier run is either installed by now or stale.
    let _ = fs::remove_dir_all(data_dir.join(PACKAGE_DIR));
    app.manage(Updates::new(data_dir));
    // Development builds check only when asked.
    if cfg!(debug_assertions) {
        return;
    }
    let handle = app.clone();
    let spawned = thread::Builder::new()
        .name("update-timer".into())
        .spawn(move || run_timer(&handle));
    if let Err(e) = spawned {
        log(app, &format!("update: no automatic checks: {e}"));
    }
}

fn run_timer(app: &AppHandle) {
    thread::sleep(FIRST_CHECK);
    loop {
        if due(app) {
            let state = app.try_state::<Updates>();
            if state.is_some_and(|s| s.begin(Origin::Timer)) {
                changed(app);
                run_check(app);
            }
        }
        thread::sleep(TICK);
    }
}

/// An automatic check is due: turned on, and none finished in the last 6 hours.
fn due(app: &AppHandle) -> bool {
    let Some(state) = app.try_state::<Updates>() else {
        return false;
    };
    if !auto_enabled(&state.data_dir) {
        return false;
    }
    let last = *lock(&state.checked_at);
    let elapsed = last.map(|at| now_ms().saturating_sub(at));
    elapsed.is_none_or(|ms| ms >= EVERY_MS)
}

/// The updater's state for the windows.
pub fn status(app: &AppHandle) -> UpdateStatus {
    let current = app.package_info().version.to_string();
    let Some(state) = app.try_state::<Updates>() else {
        return UpdateStatus {
            state: "idle",
            current,
            version: None,
            notes: None,
            error: None,
            checked_at: None,
            manual: false,
            auto: true,
        };
    };
    let auto = auto_enabled(&state.data_dir);
    let checked_at = *lock(&state.checked_at);
    let manual = state.manual.load(Ordering::SeqCst);
    let phase = lock(&state.phase);
    let (name, version, notes, error) = match &*phase {
        Phase::Idle => ("idle", None, None, None),
        Phase::Checking => ("checking", None, None, None),
        Phase::Downloading(v) => ("downloading", Some(v.clone()), None, None),
        Phase::Ready(r) => {
            let notes = r.update.body.clone();
            ("ready", Some(r.update.version.clone()), notes, None)
        }
        Phase::Installing(v) => ("installing", Some(v.clone()), None, None),
        Phase::Failed(e) => ("error", None, None, Some(e.clone())),
    };
    UpdateStatus {
        state: name,
        current,
        version,
        notes,
        error,
        checked_at,
        manual,
        auto,
    }
}

/// What the tray menu shows.
pub fn tray_state(app: &AppHandle) -> TrayUpdate {
    let Some(state) = app.try_state::<Updates>() else {
        return TrayUpdate::default();
    };
    let phase = lock(&state.phase);
    let busy = |text: &'static str| TrayUpdate {
        ready: None,
        busy: Some(text),
    };
    match &*phase {
        Phase::Ready(r) => TrayUpdate {
            ready: Some(r.update.version.clone()),
            busy: None,
        },
        Phase::Checking => busy(CHECK_BUSY),
        Phase::Downloading(_) => busy(DOWNLOAD_BUSY),
        Phase::Installing(_) => busy(INSTALL_BUSY),
        Phase::Idle | Phase::Failed(_) => TrayUpdate::default(),
    }
}

/// Tells the windows (`tp-update`) and the tray.
fn changed(app: &AppHandle) {
    let _ = app.emit(EVENT, status(app));
    crate::notify(app);
}

/// "Check for updates automatically" on or off.
pub fn set_auto(app: &AppHandle, enabled: bool) -> Result<(), String> {
    let Some(state) = app.try_state::<Updates>() else {
        return Err("The updater is not running".into());
    };
    let body = serde_json::json!({ "auto": enabled });
    let file = state.data_dir.join(PREFS_FILE);
    fs::write(file, format!("{body}\n")).map_err(text)?;
    let turned = if enabled { "on" } else { "off" };
    log(app, &format!("update: automatic checks {turned}"));
    changed(app);
    Ok(())
}

/// "Check for Updates…": checks, and downloads a newer version, off the calling thread. From the
/// tray the answer is a native dialog; a window gets `tp-update` events.
pub fn check_in_background(app: &AppHandle, origin: Origin) {
    let Some(state) = app.try_state::<Updates>() else {
        return;
    };
    if !state.begin(origin) {
        if origin == Origin::Tray {
            tell(app, ALREADY.into(), MessageDialogKind::Info);
        }
        return;
    }
    changed(app);
    let handle = app.clone();
    let spawned = thread::Builder::new()
        .name("update-check".into())
        .spawn(move || {
            let outcome = run_check(&handle);
            if origin == Origin::Tray {
                answer_tray(&handle, outcome);
            }
        });
    if let Err(e) = spawned {
        state.busy.store(false, Ordering::SeqCst);
        state.set_phase(Phase::Failed(e.to_string()));
        changed(app);
    }
}

/// One check (after `begin`): reads the feed and downloads a newer version.
fn run_check(app: &AppHandle) -> Outcome {
    let Some(state) = app.try_state::<Updates>() else {
        return Outcome::Failed("The updater is not running".into());
    };
    let result = tauri::async_runtime::block_on(fetch(app, &state));
    *lock(&state.checked_at) = Some(now_ms());
    let outcome = {
        let mut phase = lock(&state.phase);
        let keep = matches!(*phase, Phase::Ready(_) | Phase::Installing(_));
        match result {
            Ok(Some(version)) => Outcome::Ready(version),
            Ok(None) => {
                if !keep {
                    *phase = Phase::Idle;
                }
                Outcome::UpToDate
            }
            Err(e) => {
                if !keep {
                    *phase = Phase::Failed(e.clone());
                }
                Outcome::Failed(e)
            }
        }
    };
    state.busy.store(false, Ordering::SeqCst);
    match &outcome {
        Outcome::UpToDate => {}
        Outcome::Ready(version) => log(app, &format!("update: {version} is ready")),
        Outcome::Failed(e) => log(app, &format!("update: check failed: {e}")),
    }
    changed(app);
    outcome
}

/// Reads the feed; downloads (and verifies) a version newer than this one. Its version, or None
/// when this one is the newest.
async fn fetch(app: &AppHandle, state: &Updates) -> Result<Option<String>, String> {
    let hook = app.clone();
    let updater = app
        .updater_builder()
        .on_before_exit(move || before_installer(&hook))
        .build()
        .map_err(text)?;
    let Some(update) = updater.check().await.map_err(text)? else {
        return Ok(None);
    };
    let version = update.version.clone();
    let before = state.ready();
    let ready_version = before.as_ref().map(|r| r.update.version.as_str());
    if ready_version == Some(version.as_str()) {
        return Ok(Some(version));
    }
    state.set_phase(Phase::Downloading(version.clone()));
    changed(app);
    log(app, &format!("update: downloading {version}"));
    // The plugin checks the package's signature before it returns the bytes.
    let downloaded = update.download(|_, _| {}, || {}).await;
    let saved = downloaded
        .map_err(text)
        .and_then(|bytes| state.save_package(&version, &bytes));
    let file = match saved {
        Ok(file) => file,
        Err(e) => {
            // An update downloaded earlier is still offered.
            if let Some(ready) = before {
                state.set_phase(Phase::Ready(ready));
            }
            return Err(e);
        }
    };
    state.set_phase(Phase::Ready(Box::new(Ready { update, file })));
    Ok(Some(version))
}

/// The tray's answer to "Check for Updates…".
fn answer_tray(app: &AppHandle, outcome: Outcome) {
    match outcome {
        Outcome::UpToDate => {
            let current = app.package_info().version.to_string();
            let message = format!("TermPocket {current} is the latest version.");
            tell(app, message, MessageDialogKind::Info);
        }
        Outcome::Ready(version) => offer(app, &version),
        Outcome::Failed(e) => {
            let message = format!("Could not check for updates: {e}");
            tell(app, message, MessageDialogKind::Error);
        }
    }
}

/// "TermPocket x.y.z is ready": Restart to Update / Later.
fn offer(app: &AppHandle, version: &str) {
    let handle = app.clone();
    let message = format!(
        "TermPocket {version} is ready to install. Restart TermPocket now to update? Your \
         terminals keep running."
    );
    let buttons = MessageDialogButtons::OkCancelCustom(RESTART.into(), LATER.into());
    app.dialog()
        .message(message)
        .title("Update TermPocket")
        .kind(MessageDialogKind::Info)
        .buttons(buttons)
        .show(move |ok| {
            if ok {
                install_from_tray(&handle);
            }
        });
}

/// The tray's "Restart to Update (x.y.z)".
pub fn install_from_tray(app: &AppHandle) {
    if let Err(e) = install_in_background(app) {
        tell(app, e, MessageDialogKind::Info);
    }
}

/// "Restart to Update": installs the downloaded update off the calling thread.
pub fn install_in_background(app: &AppHandle) -> Result<(), String> {
    let Some(state) = app.try_state::<Updates>() else {
        return Err(NOTHING_READY.into());
    };
    let ready = {
        let mut phase = lock(&state.phase);
        let Phase::Ready(ready) = &*phase else {
            return Err(NOTHING_READY.into());
        };
        let ready = ready.clone();
        *phase = Phase::Installing(ready.update.version.clone());
        ready
    };
    changed(app);
    let handle = app.clone();
    let spawned = thread::Builder::new()
        .name("update-install".into())
        .spawn(move || install(&handle, *ready));
    if let Err(e) = spawned {
        *lock(&state.phase) = Phase::Failed(e.to_string());
        changed(app);
        return Err(e.to_string());
    }
    Ok(())
}

/// Installs the update. Windows: the plugin quits this host (`before_installer`), starts the
/// installer and exits the process; it returns only on failure. macOS: the new app is in place
/// when it returns, so the host quits (terminals keep running) and restarts into it.
fn install(app: &AppHandle, ready: Ready) {
    let Some(state) = app.try_state::<Updates>() else {
        return;
    };
    let version = ready.update.version.clone();
    log(app, &format!("update: installing {version}"));
    state.mark_reopen(app.get_webview_window(wins::MAIN_LABEL).is_some());
    let installed = fs::read(&ready.file)
        .map_err(text)
        .and_then(|bytes| ready.update.install(bytes).map_err(text));
    match installed {
        Ok(()) => {
            log(app, &format!("update: {version} installed, restarting"));
            crate::prepare_exit(app, false);
            app.restart();
        }
        Err(e) => {
            log(
                app,
                &format!("update: {version} could not be installed: {e}"),
            );
            if state.stopped.load(Ordering::SeqCst) {
                // The host already stopped for the installer: start this version again.
                app.restart();
            }
            state.mark_reopen(false);
            let failed = format!("The update could not be installed: {e}");
            *lock(&state.phase) = Phase::Failed(failed);
            changed(app);
            let message = format!("TermPocket {version} could not be installed: {e}");
            tell(app, message, MessageDialogKind::Error);
        }
    }
}

/// Windows, right before the plugin starts the installer and exits this process: quit like
/// "Quit (terminals keep running)", so the installer finds no running TermPocket and the terminal
/// host (termpocket-ptyd) keeps every terminal.
fn before_installer(app: &AppHandle) {
    if let Some(state) = app.try_state::<Updates>() {
        state.stopped.store(true, Ordering::SeqCst);
    }
    log(app, "update: starting the installer");
    crate::prepare_exit(app, false);
    // What the plugin's own hook does: no tray icon is left behind.
    app.cleanup_before_exit();
}
