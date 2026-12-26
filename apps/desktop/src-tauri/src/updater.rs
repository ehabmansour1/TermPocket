//! In-app updates (tauri-plugin-updater; packages signed with the project's minisign key).
//!
//! Where from: when this PC has a relay (relay.json with a `wss://` url), the user's own server
//! first: `<relay origin>/updates/v1/{{target}}/{{arch}}/{{current_version}}` with the relay key
//! (relay 1.5 mirrors the GitHub releases); then always GitHub (`plugins > updater > endpoints`:
//! latest.json on the rolling `desktop-updates` release), without the key. The newer of the two
//! wins (the server on a tie). A package from the server is downloaded from relay.json's origin
//! (never from a host the relay names), so the relay key goes to the user's server only. Both are
//! checked with the same minisign key and signed version: a relay can hold an update back (GitHub
//! is checked too), never change one. `updplan.rs` has the decisions.
//!
//! When: 30 s after the host starts and then every 6 hours while "Check for updates
//! automatically" is on (`<data>/updates.json` `auto`, on by default; release builds only), 5–30 s
//! after the relay says it has a newer version (its `{t:"update"}` push, the `update` line of the
//! front door), and whenever the user asks (tray "Check for Updates…", the palette, the update
//! window). A newer version is downloaded in the background to `<data>/updates/`, then offered:
//! the update window (updatewin.rs) opens by itself once per version when no editor window is open
//! (the editor window shows a notice instead), the tray shows "Update to x.y.z…", the editor
//! window a status bar item (`tp-update` events, `update_status`). With "Update by itself from now
//! on" (`install`) a downloaded version installs when no key or pointer was pressed in any window
//! for 2 minutes, never during a 1.x move; an automatic install of a version is tried once
//! (`<data>/update-attempt.json`, `failed`).
//!
//! Installing quits like the tray's "Quit (terminals keep running)" (`crate::prepare_exit`): the
//! windows back up their unsaved editors, the front door and the file services stop, and
//! termpocket-ptyd keeps running, so the new version adopts the same terminals.
//! - Windows: the plugin runs the NSIS installer with `/S /UPDATE /R` (quiet: no window, the old
//!   version is never uninstalled first) and this process exits right after (`on_before_exit`
//!   runs the quit above first); the installer starts the new version (nsis/hooks.nsh starts the
//!   installed one again when the install fails).
//! - macOS: the plugin replaces TermPocket.app in place (the .app.tar.gz), then the app restarts.
//!
//! When the editor window was open, the new version opens it again (`<data>/update-reopen`), also
//! when it was started with `--background`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
use tauri_plugin_updater::{Update, UpdaterExt};
use termpocket_desktop_core::machines::now_ms;
use termpocket_desktop_core::migrate;
use termpocket_desktop_core::updplan::{self, Attempt, AttemptResult, BackupRound, Source};
use tp_door::UpdateServer;
use url::Url;

use crate::{lock, updatewin, wins, Host};

/// Sent to every window when the updater's state changes (the `update_status` payload).
pub const EVENT: &str = "tp-update";
/// Sent to each editor window right before "Update by itself" installs (payload: the round's
/// number): back up the unsaved editors, then answer `update_backed_up`.
pub const BACKUP_EVENT: &str = "tp-update-backup";
/// How long "Update by itself" waits for the editor windows' answers (they back up for at most
/// 3.5 s).
const BACKUP_WAIT: Duration = Duration::from_secs(8);
/// The first automatic check, this long after the host started.
const FIRST_CHECK: Duration = Duration::from_secs(30);
/// Automatic checks are this far apart (ms).
const EVERY_MS: u64 = 6 * 60 * 60 * 1000;
/// How often the automatic checks look at the clock (a PC that slept checks soon after waking),
/// and "Update by itself" at the idle time.
const TICK: Duration = Duration::from_secs(60);
/// One check request (the server's or GitHub's).
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);
/// One package download.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(1800);
/// `<data>/updates/`: the downloaded package (cleared at start; only the newest one is kept).
const PACKAGE_DIR: &str = "updates";
/// `<data>/update-reopen`: the editor window was open when the update was installed.
const REOPEN_FILE: &str = "update-reopen";

const CHECK_BUSY: &str = "Checking for Updates…";
const DOWNLOAD_BUSY: &str = "Downloading Update…";
const INSTALL_BUSY: &str = "Updating TermPocket…";
const NOTHING_READY: &str = "No update is ready to install yet.";
const ALREADY: &str = "TermPocket is already checking for updates.";
const NOT_RUNNING: &str = "The updater is not running";
const WAITS_FOR_EDITORS: &str =
    "waits: an editor window has unsaved changes that could not be backed up";

/// Who asked for a check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// The automatic checks.
    Timer,
    /// The tray's "Check for Updates…": the answer is the update window or a native dialog.
    Tray,
    /// A window (palette, the update window): the answer arrives as `tp-update`.
    Window,
    /// A relay push (`{t:"update"}`): answers nowhere, like the timer.
    Server,
}

impl Origin {
    /// The user asked (tray or a window).
    fn asked(self) -> bool {
        matches!(self, Origin::Tray | Origin::Window)
    }
}

/// A downloaded update, verified by the plugin, waiting to be installed.
#[derive(Clone)]
struct Ready {
    update: Update,
    file: PathBuf,
    source: Source,
}

#[derive(Clone)]
enum Phase {
    Idle,
    Checking,
    Downloading(String, Source),
    Ready(Box<Ready>),
    Installing(String),
    /// The text is in plain words (`updplan::plain_error`).
    Failed(String),
}

/// The result of one check.
enum Outcome {
    UpToDate,
    Ready(String),
    /// In plain words.
    Failed(String),
}

/// Why one source's check failed.
struct CheckError {
    text: String,
    /// No release JSON: from the server, an older relay or one with updates off (it answers 404).
    no_release: bool,
}

impl CheckError {
    fn plugin(e: tauri_plugin_updater::Error) -> CheckError {
        let no_release = matches!(e, tauri_plugin_updater::Error::ReleaseNotFound);
        CheckError {
            text: e.to_string(),
            no_release,
        }
    }

    fn other(e: impl std::fmt::Display) -> CheckError {
        CheckError {
            text: e.to_string(),
            no_release: false,
        }
    }
}

/// The updater's state, managed by Tauri.
pub struct Updates {
    data_dir: PathBuf,
    /// relay.json's folder: the update server.
    config_dir: PathBuf,
    phase: Mutex<Phase>,
    /// A check (and its download) runs.
    busy: AtomicBool,
    /// The running (or last) check was asked for by the user.
    manual: AtomicBool,
    /// When the last check finished (ms since the epoch).
    checked_at: Mutex<Option<u64>>,
    /// Windows: the host already stopped for the installer (`on_before_exit` ran).
    stopped: AtomicBool,
    /// The last key or pointer press in a window (ms since the epoch; the host's start before).
    last_input: AtomicU64,
    /// The relay push acted on last: (version, when).
    last_push: Mutex<Option<(String, u64)>>,
    /// "The server has no updates" was logged (once per run).
    no_server_logged: AtomicBool,
    /// The editor windows' answers before "Update by itself" installs (`editors_safe`).
    backup: Mutex<Option<BackupRound>>,
    /// An editor window answered.
    backup_answered: Condvar,
    /// The last round's number.
    backup_seq: AtomicU64,
    /// The version whose wait for unsaved editors was logged.
    wait_logged: Mutex<Option<String>>,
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
    /// Why the last check or install failed, in plain words (error).
    error: Option<String>,
    /// When the last check finished (ms since the epoch).
    checked_at: Option<u64>,
    /// The running (or last) check was asked for by the user.
    manual: bool,
    /// "Check for updates automatically".
    auto: bool,
    /// "Update by itself from now on".
    install: bool,
    /// Where the update comes from: "server" | "github" (downloading, ready).
    source: Option<&'static str>,
    /// The ready version did not install last time (`updates.json` `failed`).
    failed_before: bool,
}

/// What the tray menu shows for updates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrayUpdate {
    /// The downloaded version: "Update to x.y.z…".
    pub ready: Option<String>,
    /// While a check, download or install runs: the disabled "Check for Updates…" item's text.
    pub busy: Option<&'static str>,
}

impl Updates {
    fn new(data_dir: PathBuf, config_dir: PathBuf) -> Updates {
        Updates {
            data_dir,
            config_dir,
            phase: Mutex::new(Phase::Idle),
            busy: AtomicBool::new(false),
            manual: AtomicBool::new(false),
            checked_at: Mutex::new(None),
            stopped: AtomicBool::new(false),
            last_input: AtomicU64::new(now_ms()),
            last_push: Mutex::new(None),
            no_server_logged: AtomicBool::new(false),
            backup: Mutex::new(None),
            backup_answered: Condvar::new(),
            backup_seq: AtomicU64::new(0),
            wait_logged: Mutex::new(None),
        }
    }

    /// True the first time `version` waits for unsaved editors (logged once per version).
    fn first_wait(&self, version: &str) -> bool {
        let mut logged = lock(&self.wait_logged);
        if logged.as_deref() == Some(version) {
            return false;
        }
        *logged = Some(version.to_string());
        true
    }

    /// Marks a check as running; false when one runs already or an update is being installed.
    fn begin(&self, origin: Origin) -> bool {
        let asked = origin.asked();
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
        // A downloaded update stays offered while the feeds are read again.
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

    fn ready_version(&self) -> Option<String> {
        match &*lock(&self.phase) {
            Phase::Ready(ready) => Some(ready.update.version.clone()),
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

fn on_off(enabled: bool) -> &'static str {
    if enabled {
        "on"
    } else {
        "off"
    }
}

/// Whether the previous version asked this one to open the editor window (removes the mark).
pub fn take_reopen(data_dir: &Path) -> bool {
    fs::remove_file(data_dir.join(REOPEN_FILE)).is_ok()
}

/// Manages the updater's state and starts the automatic checks (release builds). First it reads
/// what the last install did (`<data>/update-attempt.json`). True when this start follows "Update
/// by itself" (`updplan::quiet_start`): then no window opens by itself or takes the focus.
pub fn init(app: &AppHandle, data_dir: PathBuf, config_dir: PathBuf) -> bool {
    let running = app.package_info().version.to_string();
    let attempt = updplan::take_attempt(&data_dir);
    let quiet = attempt
        .as_ref()
        .is_some_and(|a| updplan::quiet_start(a, &running, now_ms()));
    // A package left by an earlier run is either installed by now or stale.
    let _ = fs::remove_dir_all(data_dir.join(PACKAGE_DIR));
    let state = Updates::new(data_dir, config_dir);
    if let Some(attempt) = attempt {
        let result = updplan::resolve_attempt(attempt, &running);
        after_attempt(app, &state, result, &running);
    }
    app.manage(state);
    // Development builds check only when asked.
    if cfg!(debug_assertions) {
        return quiet;
    }
    let handle = app.clone();
    let spawned = thread::Builder::new()
        .name("update-timer".into())
        .spawn(move || run_timer(&handle));
    if let Err(e) = spawned {
        log(app, &format!("update: no automatic checks: {e}"));
    }
    quiet
}

/// The last install, seen at this start: installed (a failure noted earlier is forgotten), or
/// not (that version is never installed by itself again; the windows say so).
fn after_attempt(app: &AppHandle, state: &Updates, result: AttemptResult, running: &str) {
    match result {
        AttemptResult::Installed(version) => {
            log(app, &format!("update: now on {version}"));
            if updplan::read_prefs(&state.data_dir).failed.is_none() {
                return;
            }
            let forget = |p: &mut updplan::Prefs| {
                if p.failed
                    .as_deref()
                    .is_some_and(|f| !updplan::newer(f, running))
                {
                    p.failed = None;
                }
            };
            if let Err(e) = updplan::update_prefs(&state.data_dir, forget) {
                log(app, &format!("update: cannot save updates.json: {e}"));
            }
        }
        AttemptResult::Failed(attempt) => {
            let version = attempt.version;
            log(
                app,
                &format!("update: {version} did not install; still on {running}"),
            );
            let failed = version.clone();
            let saved = updplan::update_prefs(&state.data_dir, move |p| p.failed = Some(failed));
            if let Err(e) = saved {
                log(app, &format!("update: cannot save updates.json: {e}"));
            }
            let message =
                format!("TermPocket {version} did not install. You still have {running}.");
            *lock(&state.phase) = Phase::Failed(message);
        }
        AttemptResult::Stale => {}
    }
}

fn run_timer(app: &AppHandle) {
    thread::sleep(FIRST_CHECK);
    loop {
        if due(app) {
            let state = app.try_state::<Updates>();
            if state.is_some_and(|s| s.begin(Origin::Timer)) {
                changed(app);
                run_check(app, Origin::Timer);
            }
        }
        install_when_idle(app);
        thread::sleep(TICK);
    }
}

/// An automatic check is due: turned on, and none finished in the last 6 hours.
fn due(app: &AppHandle) -> bool {
    let Some(state) = app.try_state::<Updates>() else {
        return false;
    };
    if !updplan::read_prefs(&state.data_dir).auto {
        return false;
    }
    let last = *lock(&state.checked_at);
    let elapsed = last.map(|at| now_ms().saturating_sub(at));
    elapsed.is_none_or(|ms| ms >= EVERY_MS)
}

/// "Update by itself from now on": a downloaded version installs once no key or pointer was
/// pressed in any window for 2 minutes, not while a check or a 1.x move runs, never a version
/// whose install did not work, and never while an editor window has unsaved changes it could not
/// back up (quitting would lose them: nobody is there to answer Save All / Don't Save).
fn install_when_idle(app: &AppHandle) {
    let Some(state) = app.try_state::<Updates>() else {
        return;
    };
    let Some(version) = state.ready_version() else {
        return;
    };
    let prefs = updplan::read_prefs(&state.data_dir);
    let idle = updplan::idle_enough(now_ms(), state.last_input.load(Ordering::SeqCst));
    let busy = migrate::busy()
        || state.stopped.load(Ordering::SeqCst)
        || state.busy.load(Ordering::SeqCst);
    if !updplan::may_install_by_itself(&prefs, &version, idle, busy) {
        return;
    }
    if !editors_safe(app, &state) {
        if state.first_wait(&version) {
            log(app, &format!("update: {version} {WAITS_FOR_EDITORS}"));
        }
        return;
    }
    // A key pressed while the windows backed up: the 2 minutes start again.
    if !updplan::idle_enough(now_ms(), state.last_input.load(Ordering::SeqCst)) {
        return;
    }
    log(
        app,
        &format!("update: installing {version} by itself (idle 2 min)"),
    );
    if let Err(e) = start_install(app, true) {
        log(app, &format!("update: {e}"));
    }
}

/// Right before "Update by itself" installs: every editor window backs up its unsaved editors
/// (`tp-update-backup`, answered with `update_backed_up`), as quitting would do. False when one
/// could not (its PC cannot be reached, or keeps no backups) or did not answer in time: then the
/// install waits for a later tick, or for the user.
fn editors_safe(app: &AppHandle, state: &Updates) -> bool {
    let windows: Vec<String> = app
        .webview_windows()
        .into_keys()
        .filter(|label| label.starts_with("wb-"))
        .collect();
    if windows.is_empty() {
        return true;
    }
    let id = state.backup_seq.fetch_add(1, Ordering::SeqCst) + 1;
    *lock(&state.backup) = Some(BackupRound::new(id, windows.clone()));
    for label in &windows {
        if let Err(e) = app.emit_to(label.as_str(), BACKUP_EVENT, id) {
            log(app, &format!("update: cannot ask {label}: {e}"));
        }
    }
    let deadline = Instant::now() + BACKUP_WAIT;
    let mut round = lock(&state.backup);
    loop {
        if let Some(safe) = round.as_ref().and_then(BackupRound::outcome) {
            *round = None;
            return safe;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            *round = None;
            return false;
        }
        let waited = state.backup_answered.wait_timeout(round, left);
        round = waited.unwrap_or_else(PoisonError::into_inner).0;
    }
}

/// An editor window's answer to round `id` of `tp-update-backup` (`ok`: its unsaved editors are
/// backed up, or it has none).
pub fn backed_up(app: &AppHandle, window: &str, id: u64, ok: bool) {
    let Some(state) = app.try_state::<Updates>() else {
        return;
    };
    if let Some(round) = lock(&state.backup).as_mut() {
        round.answer(id, window, ok);
    }
    state.backup_answered.notify_all();
}

/// The updater's state when nothing runs.
fn idle_status(current: String, prefs: &updplan::Prefs) -> UpdateStatus {
    UpdateStatus {
        state: "idle",
        current,
        version: None,
        notes: None,
        error: None,
        checked_at: None,
        manual: false,
        auto: prefs.auto,
        install: prefs.install,
        source: None,
        failed_before: false,
    }
}

/// The updater's state for the windows.
pub fn status(app: &AppHandle) -> UpdateStatus {
    let current = app.package_info().version.to_string();
    let Some(state) = app.try_state::<Updates>() else {
        return idle_status(current, &updplan::Prefs::default());
    };
    let prefs = updplan::read_prefs(&state.data_dir);
    let mut out = idle_status(current, &prefs);
    out.checked_at = *lock(&state.checked_at);
    out.manual = state.manual.load(Ordering::SeqCst);
    let phase = lock(&state.phase);
    match &*phase {
        Phase::Idle => {}
        Phase::Checking => out.state = "checking",
        Phase::Downloading(version, source) => {
            out.state = "downloading";
            out.version = Some(version.clone());
            out.source = Some(source.name());
        }
        Phase::Ready(r) => {
            let version = r.update.version.clone();
            out.state = "ready";
            out.failed_before = prefs.failed.as_deref() == Some(version.as_str());
            out.version = Some(version);
            out.notes = r.update.body.clone();
            out.source = Some(r.source.name());
        }
        Phase::Installing(version) => {
            out.state = "installing";
            out.version = Some(version.clone());
        }
        Phase::Failed(e) => {
            out.state = "error";
            out.error = Some(e.clone());
        }
    }
    out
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
        Phase::Downloading(..) => busy(DOWNLOAD_BUSY),
        Phase::Installing(_) => busy(INSTALL_BUSY),
        Phase::Idle | Phase::Failed(_) => TrayUpdate::default(),
    }
}

/// Tells the windows (`tp-update`) and the tray.
fn changed(app: &AppHandle) {
    let _ = app.emit(EVENT, status(app));
    crate::notify(app);
}

/// "Check for updates automatically" on or off (updates.json: read-modify-write).
pub fn set_auto(app: &AppHandle, enabled: bool) -> Result<(), String> {
    let Some(state) = app.try_state::<Updates>() else {
        return Err(NOT_RUNNING.into());
    };
    updplan::update_prefs(&state.data_dir, |p| p.auto = enabled)?;
    log(
        app,
        &format!("update: automatic checks {}", on_off(enabled)),
    );
    changed(app);
    Ok(())
}

/// "Update by itself from now on" on or off.
pub fn set_install(app: &AppHandle, enabled: bool) -> Result<(), String> {
    let Some(state) = app.try_state::<Updates>() else {
        return Err(NOT_RUNNING.into());
    };
    updplan::update_prefs(&state.data_dir, |p| p.install = enabled)?;
    log(
        app,
        &format!("update: update by itself {}", on_off(enabled)),
    );
    changed(app);
    Ok(())
}

/// A key or pointer press in a window: "Update by itself" waits 2 minutes from here.
pub fn activity(app: &AppHandle) {
    if let Some(state) = app.try_state::<Updates>() {
        state.last_input.store(now_ms(), Ordering::SeqCst);
    }
}

/// The front door's status changed (main.rs's listener, on the door's thread: cheap, never
/// blocks). `pushed`: the newest version the relay said it mirrors. A newer one than this app,
/// not downloaded yet, starts a check 5–30 s later (spread, so many PCs do not ask at once), once
/// per version in 30 minutes, while "Check for updates automatically" is on.
pub fn on_engine_status(app: &AppHandle, pushed: Option<&str>) {
    if cfg!(debug_assertions) {
        return;
    }
    let Some(pushed) = pushed else {
        return;
    };
    let Some(state) = app.try_state::<Updates>() else {
        return;
    };
    let running = app.package_info().version.to_string();
    let ready = state.ready_version();
    let now = now_ms();
    {
        let mut last = lock(&state.last_push);
        let seen = last.as_ref().map(|(version, at)| (version.as_str(), *at));
        // "auto" (updates.json) is read only when everything else says yes.
        let ready = ready.as_deref();
        if !updplan::should_check_on_push(true, &running, pushed, ready, seen, now) {
            return;
        }
        if !updplan::read_prefs(&state.data_dir).auto {
            return;
        }
        *last = Some((pushed.to_string(), now));
    }
    let delay = updplan::push_delay_ms(now);
    log(
        app,
        &format!(
            "update: the server has {pushed}: checking in {} s",
            delay / 1000
        ),
    );
    let handle = app.clone();
    let spawned = thread::Builder::new()
        .name("update-push".into())
        .spawn(move || {
            thread::sleep(Duration::from_millis(delay));
            check_in_background(&handle, Origin::Server);
        });
    if let Err(e) = spawned {
        log(
            app,
            &format!("update: cannot check after the server's news: {e}"),
        );
    }
}

/// "Check for Updates…": checks, and downloads a newer version, off the calling thread. From the
/// tray the answer is the update window or a native dialog; a window gets `tp-update` events.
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
            let outcome = run_check(&handle, origin);
            if origin == Origin::Tray {
                answer_tray(&handle, outcome);
            }
        });
    if let Err(e) = spawned {
        state.busy.store(false, Ordering::SeqCst);
        state.set_phase(Phase::Failed(updplan::plain_error(&e.to_string())));
        changed(app);
    }
}

/// One check (after `begin`): reads the server and GitHub and downloads a newer version.
fn run_check(app: &AppHandle, origin: Origin) -> Outcome {
    let Some(state) = app.try_state::<Updates>() else {
        return Outcome::Failed(NOT_RUNNING.into());
    };
    let result = tauri::async_runtime::block_on(fetch(app, &state));
    *lock(&state.checked_at) = Some(now_ms());
    if let Err(e) = &result {
        log(
            app,
            &format!("update: check failed: {}", tp_door::redact(e)),
        );
    }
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
                let plain = updplan::plain_error(&e);
                if !keep {
                    *phase = Phase::Failed(plain.clone());
                }
                Outcome::Failed(plain)
            }
        }
    };
    state.busy.store(false, Ordering::SeqCst);
    if let Outcome::Ready(version) = &outcome {
        if !origin.asked() {
            offer_window(app, &state, version);
        }
    }
    changed(app);
    outcome
}

/// A check nobody asked for found `version` ready: the update window opens by itself (without
/// the focus) once per version, unless "Update by itself" installs it or an editor window is open
/// (that window shows its notice).
fn offer_window(app: &AppHandle, state: &Updates, version: &str) {
    let prefs = updplan::read_prefs(&state.data_dir);
    let failed_before = prefs.failed.as_deref() == Some(version);
    if prefs.install && !failed_before {
        return;
    }
    if prefs.shown.as_deref() == Some(version) {
        return;
    }
    let editor = app.webview_windows().keys().any(|l| l.starts_with("wb-"));
    if editor {
        return;
    }
    updatewin::open(app, false);
    let shown = version.to_string();
    if let Err(e) = updplan::update_prefs(&state.data_dir, move |p| p.shown = Some(shown)) {
        log(app, &format!("update: cannot save updates.json: {e}"));
    }
}

/// The user's server (relay 1.5): its update for this PC, with the relay key, from relay.json's
/// origin only.
async fn check_server(
    app: &AppHandle,
    server: &UpdateServer,
) -> Result<Option<Update>, CheckError> {
    let endpoint = updplan::server_endpoint(&server.origin);
    let endpoint = Url::parse(&endpoint).map_err(CheckError::other)?;
    let hook = app.clone();
    let updater = app
        .updater_builder()
        .endpoints(vec![endpoint])
        .map_err(CheckError::plugin)?
        .header("Authorization", format!("Bearer {}", server.key))
        .map_err(CheckError::plugin)?
        .timeout(CHECK_TIMEOUT)
        .no_proxy()
        .on_before_exit(move || before_installer(&hook))
        .build()
        .map_err(CheckError::plugin)?;
    let Some(mut update) = updater.check().await.map_err(CheckError::plugin)? else {
        return Ok(None);
    };
    // The relay names a download address; only its path is used, on relay.json's origin, so the
    // key (sent with the download) never goes to another host.
    let announced = update.download_url.as_str();
    let moved =
        updplan::server_download_url(&server.origin, announced).map_err(CheckError::other)?;
    update.download_url = Url::parse(&moved).map_err(CheckError::other)?;
    Ok(Some(update))
}

/// GitHub's latest.json (tauri.conf.json `plugins > updater > endpoints`), without the relay key.
async fn check_github(app: &AppHandle) -> Result<Option<Update>, CheckError> {
    let hook = app.clone();
    let updater = app
        .updater_builder()
        .timeout(CHECK_TIMEOUT)
        .on_before_exit(move || before_installer(&hook))
        .build()
        .map_err(CheckError::plugin)?;
    updater.check().await.map_err(CheckError::plugin)
}

/// A failed server check is logged; "no updates there" (an older relay, or updates off on it)
/// only once per run.
fn server_failed(app: &AppHandle, state: &Updates, e: &CheckError) {
    if !e.no_release {
        let line = format!("update: server check failed: {}", tp_door::redact(&e.text));
        log(app, &line);
        return;
    }
    if !state.no_server_logged.swap(true, Ordering::SeqCst) {
        log(
            app,
            "update: the server has no updates (an older relay, or UPDATES=0 there)",
        );
    }
}

/// Asks the server (when relay.json names one) and GitHub; downloads (and verifies) the newer
/// version when it is newer than this one. Its version, or None when this one is the newest.
async fn fetch(app: &AppHandle, state: &Updates) -> Result<Option<String>, String> {
    let mut from_server = None;
    let mut server_answered = false;
    if let Some(server) = tp_door::update_server(&state.config_dir) {
        match check_server(app, &server).await {
            Ok(found) => {
                server_answered = true;
                from_server = found;
            }
            Err(e) => server_failed(app, state, &e),
        }
    }
    let from_github = match check_github(app).await {
        Ok(found) => found,
        Err(e) if server_answered => {
            let line = format!("update: github check failed: {}", tp_door::redact(&e.text));
            log(app, &line);
            None
        }
        Err(e) => return Err(e.text),
    };
    let server_version = from_server.as_ref().map(|u| u.version.as_str());
    let github_version = from_github.as_ref().map(|u| u.version.as_str());
    let found = updplan::pick(server_version, github_version);
    let (update, source, spare) = match (found, from_server, from_github) {
        (Some(Source::Server), Some(server), github) => {
            // GitHub's copy of the same version: used when the server's download fails.
            let same = github.filter(|g| !updplan::newer(&server.version, &g.version));
            (server, Source::Server, same)
        }
        (Some(Source::Github), _, Some(github)) => (github, Source::Github, None),
        _ => return Ok(None),
    };
    get(app, state, update, source, spare).await
}

/// Downloads `update` (from `source`; `spare` when that fails) unless it, or a newer version, is
/// downloaded already.
async fn get(
    app: &AppHandle,
    state: &Updates,
    mut update: Update,
    mut source: Source,
    spare: Option<Update>,
) -> Result<Option<String>, String> {
    let before = state.ready();
    if let Some(ready) = &before {
        if !updplan::newer(&update.version, &ready.update.version) {
            return Ok(Some(ready.update.version.clone()));
        }
    }
    let first = download(app, state, &mut update, source).await;
    let downloaded = match (first, spare) {
        (Err(e), Some(mut github)) => {
            let e = tp_door::redact(&e);
            log(
                app,
                &format!("update: the server's download failed ({e}): trying GitHub"),
            );
            let again = download(app, state, &mut github, Source::Github).await;
            update = github;
            source = Source::Github;
            again
        }
        (result, _) => result,
    };
    let version = update.version.clone();
    let saved = downloaded.and_then(|bytes| state.save_package(&version, &bytes));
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
    log(
        app,
        &format!("update: {version} is ready (from {})", source.name()),
    );
    let ready = Ready {
        update,
        file,
        source,
    };
    state.set_phase(Phase::Ready(Box::new(ready)));
    Ok(Some(version))
}

/// One package download. The plugin checks its signature and signed version before it returns
/// the bytes.
async fn download(
    app: &AppHandle,
    state: &Updates,
    update: &mut Update,
    source: Source,
) -> Result<Vec<u8>, String> {
    let version = update.version.clone();
    state.set_phase(Phase::Downloading(version.clone(), source));
    changed(app);
    log(
        app,
        &format!("update: downloading {version} (from {})", source.name()),
    );
    update.timeout = Some(DOWNLOAD_TIMEOUT);
    update.download(|_, _| {}, || {}).await.map_err(text)
}

/// The tray's answer to "Check for Updates…".
fn answer_tray(app: &AppHandle, outcome: Outcome) {
    match outcome {
        Outcome::UpToDate => {
            let current = app.package_info().version.to_string();
            let message = format!("TermPocket {current} is the latest version.");
            tell(app, message, MessageDialogKind::Info);
        }
        Outcome::Ready(_) => updatewin::open(app, true),
        Outcome::Failed(e) => {
            let message = format!("Could not check for updates. {e}");
            tell(app, message, MessageDialogKind::Error);
        }
    }
}

/// [Update now]: installs the downloaded update off the calling thread.
pub fn install_in_background(app: &AppHandle) -> Result<(), String> {
    start_install(app, false)
}

/// Installs the downloaded update off the calling thread; `auto`: "Update by itself" started it.
fn start_install(app: &AppHandle, auto: bool) -> Result<(), String> {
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
        .spawn(move || install(&handle, *ready, auto));
    if let Err(e) = spawned {
        *lock(&state.phase) = Phase::Failed(updplan::plain_error(&e.to_string()));
        changed(app);
        return Err(e.to_string());
    }
    Ok(())
}

/// Installs the update. Windows: the plugin quits this host (`before_installer`), starts the
/// installer and exits the process; it returns only on failure. macOS: the new app is in place
/// when it returns, so the host quits (terminals keep running) and restarts into it. The attempt
/// is written first: the next start tells whether it worked.
fn install(app: &AppHandle, ready: Ready, auto: bool) {
    let Some(state) = app.try_state::<Updates>() else {
        return;
    };
    let version = ready.update.version.clone();
    log(app, &format!("update: installing {version}"));
    state.mark_reopen(app.get_webview_window(wins::MAIN_LABEL).is_some());
    let attempt = Attempt {
        version: version.clone(),
        from: app.package_info().version.to_string(),
        at: now_ms(),
        auto,
    };
    if let Err(e) = updplan::write_attempt(&state.data_dir, &attempt) {
        log(
            app,
            &format!("update: cannot write update-attempt.json: {e}"),
        );
    }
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
            let shown = tp_door::redact(&e);
            log(
                app,
                &format!("update: {version} could not be installed: {shown}"),
            );
            let failed = version.clone();
            let saved = updplan::update_prefs(&state.data_dir, move |p| p.failed = Some(failed));
            if let Err(e) = saved {
                log(app, &format!("update: cannot save updates.json: {e}"));
            }
            let _ = fs::remove_file(state.data_dir.join(updplan::ATTEMPT_FILE));
            if state.stopped.load(Ordering::SeqCst) {
                // The host already stopped for the installer: start this version again.
                app.restart();
            }
            state.mark_reopen(false);
            *lock(&state.phase) = Phase::Failed(updplan::plain_error(&e));
            changed(app);
            // The update window says what went wrong, with [Try again].
            updatewin::open(app, !auto);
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
