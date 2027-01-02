//! The commands the editor windows call through `window.__TAURI__.core.invoke`.
//!
//! Saved PCs and their pairing tokens (OS keychain), connecting a window to a machine, the host
//! status, the editor windows (`window_open`, `window_list`, `window_switch`, `window_boot`), the folder dialog, opening a folder of this PC (the file services) and
//! revealing its files, start at login, the legacy migration, the Upload/Get sync key (OS
//! keychain; windows of this computer only), quitting and in-app updates.

use std::path::Path;
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Manager, State, WebviewWindow};
use tauri_plugin_dialog::DialogExt;
use termpocket_desktop_core::hoststatus::HostStatus;
use termpocket_desktop_core::machines::{
    self, Machine, MachineInput, RouteUrl, TokenChange, LOCAL_ID,
};
use termpocket_desktop_core::synckey::{self, KeyStatus};

use crate::updater::{self, UpdateStatus};
use crate::{updatewin, Host};

type HostState<'a> = State<'a, Host>;

/// Keychain service of the pairing tokens: one entry per saved PC, user = machine id. Kept from
/// M0 ("TermPocket Desktop"), so imported PCs keep their tokens. The sync key shares it (user
/// `sync:key`).
const KEYRING_SERVICE: &str = synckey::SERVICE;
/// The sync key commands answer only windows of this computer (a window of another PC renders
/// data that PC or the relay controls).
const NOT_LOCAL: &str = "Upload/Get keys can only be managed in a window of this computer";
const KEY_EXISTS: &str = "This computer already has a sync key";
const NO_KEY: &str = "This computer has no sync key yet: turn on Upload/Get first";
const ROTATE_NOT_SAVED: &str = "the new key could not be saved; nothing changed here, but your \
                                server's uploads were cleared";
/// Longest workspace id a window accepts.
const MAX_WS: usize = 128;
const NOT_READY: &str = "TermPocket is still starting: try again in a moment";
/// How long `folder_open` waits for a host that is still starting.
const FOLDER_WAIT: Duration = Duration::from_secs(5);

/// Where a window connects. The token stays in the window's memory.
///
/// `routes` lists every way to reach the PC in the order to try them (the window probes them);
/// `wsUrl` is the first one (what M2 windows used). `machineId` is the PC's engine id, when known:
/// the window keeps a route only when the PC answers with that id.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    ws_url: String,
    routes: Vec<RouteUrl>,
    token: String,
    name: String,
    machine_id: Option<String>,
}

/// The folder `folder_open` opened: its workspace id and name.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderOpened {
    pub ws: String,
    pub name: String,
}

/// The result of a migration step, for the Welcome page.
#[derive(Debug, Serialize)]
pub struct Outcome {
    ok: bool,
    detail: String,
}

impl From<Result<String, String>> for Outcome {
    fn from(result: Result<String, String>) -> Self {
        match result {
            Ok(detail) => Outcome { ok: true, detail },
            Err(detail) => Outcome { ok: false, detail },
        }
    }
}

/// The sync key's id and its 28-character sync code (display form). No `Debug`: never logged.
#[derive(Serialize)]
pub struct SyncKeyCode {
    kid: String,
    code: String,
}

/// The result of "Enter sync code": the key's id and whether another key was replaced.
#[derive(Debug, Serialize)]
pub struct SyncKeySet {
    kid: String,
    replaced: bool,
}

#[derive(Debug, Serialize)]
pub struct SyncKeyForgot {
    forgot: bool,
}

/// This PC first, then the saved PCs, most recently used first.
#[tauri::command]
pub async fn machines_list(host: HostState<'_>) -> Result<Vec<Machine>, String> {
    let _gate = host.machines_gate();
    let mut list = vec![host.local_machine()];
    list.extend(machines::list(&host.machines_file())?);
    Ok(list)
}

/// Adds or updates a PC; a token, if given, goes to the keychain (blank: forget it).
///
/// This PC's own machine id is refused ("That is this PC"). When the token cannot be stored, a PC
/// this call added is removed again, so the window can give the fresh pairing back (self-revoke).
#[tauri::command]
pub async fn machine_save(host: HostState<'_>, machine: MachineInput) -> Result<Machine, String> {
    let change = machines::token_change(machine.token.as_deref())?;
    let own = host.door.status().machine_id;
    let _gate = host.machines_gate();
    let file = host.machines_file();
    let before = machines::list(&file)?;
    let saved = machines::save(&file, &machine, own.as_deref())?;
    let stored = match change {
        TokenChange::Keep => Ok(()),
        TokenChange::Set(token) => token_set(&saved.id, &token),
        TokenChange::Clear => token_delete(&saved.id),
    };
    let Err(e) = stored else {
        return Ok(saved);
    };
    let added = !before.iter().any(|m| m.id == saved.id);
    if added {
        let removed = machines::remove(&file, &saved.id);
        if let Err(undo) = removed {
            host.log(&format!("keychain error, PC not removed: {undo}"));
        }
    }
    // An updated PC stays saved; say why its token is not.
    Err(format!("Keychain error: {e}"))
}

/// Forgets a PC and its token.
#[tauri::command]
pub async fn machine_delete(host: HostState<'_>, id: String) -> Result<(), String> {
    machines::check_id(&id)?;
    let _gate = host.machines_gate();
    machines::remove(&host.machines_file(), &id)?;
    token_delete(&id)
}

/// `{wsUrl, routes, token, name, machineId}` for a window's WebSocket. Also marks a saved PC as
/// just used, unless `probe` (Welcome's background status checks must not reorder the list or
/// rewrite machines.json every minute).
#[tauri::command]
pub async fn machine_connect(
    host: HostState<'_>,
    id: String,
    probe: Option<bool>,
) -> Result<Connection, String> {
    if id == LOCAL_ID {
        return local_connection(&host);
    }
    machines::check_id(&id)?;
    let _gate = host.machines_gate();
    let file = host.machines_file();
    let Some(machine) = machines::get(&file, &id)? else {
        return Err("That PC is not saved any more".into());
    };
    let Some(token) = token_get(&id)? else {
        return Err(format!("No pairing token is saved for {}", machine.name));
    };
    let routes = machines::route_ws_urls(&machine)?;
    let Some(first) = routes.first() else {
        return Err(format!("No address is saved for {}", machine.name));
    };
    let ws_url = first.ws_url.clone();
    if probe != Some(true) {
        machines::touch(&file, &id, machines::now_ms())?;
    }
    Ok(Connection {
        ws_url,
        routes,
        token,
        name: machine.name,
        machine_id: machine.machine_id,
    })
}

/// This PC: the front door (or the legacy agent) on loopback, with the token from its config.json.
fn local_connection(host: &Host) -> Result<Connection, String> {
    let engine = host.door.status();
    let mut config = machines::local_config(&host.paths.config_dir);
    if let Some(port) = engine.port {
        config.port = port;
    }
    let Some(token) = config.token.clone() else {
        return Err(NOT_READY.into());
    };
    let ws_url = config.ws_url();
    let local = RouteUrl {
        kind: LOCAL_ID.into(),
        ws_url: ws_url.clone(),
    };
    Ok(Connection {
        ws_url,
        routes: vec![local],
        token,
        name: host.pc_name().to_string(),
        machine_id: engine.machine_id,
    })
}

#[tauri::command]
pub async fn host_status(host: HostState<'_>) -> Result<HostStatus, String> {
    Ok(host.status())
}

fn check_ws(ws: &str) -> Result<(), String> {
    let ok = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    if ws.is_empty() || ws.len() > MAX_WS || !ws.bytes().all(ok) {
        return Err("Invalid workspace id".into());
    }
    Ok(())
}

/// A target a window may show: This PC or a saved PC id, and a workspace id.
fn check_target(machine_id: &str, ws: Option<&str>) -> Result<(), String> {
    if machine_id != LOCAL_ID {
        machines::check_id(machine_id)?;
    }
    if let Some(ws) = ws {
        check_ws(ws)?;
    }
    Ok(())
}

/// Shows this machine (and workspace) in an editor window: brings the one that shows it to the
/// front, or opens a new one. `fresh`: always a new one (New Window).
#[tauri::command]
pub async fn window_open(
    app: AppHandle,
    machine_id: String,
    ws: Option<String>,
    fresh: Option<bool>,
) -> Result<(), String> {
    check_target(&machine_id, ws.as_deref())?;
    let fresh = fresh.unwrap_or(false);
    crate::wins::open_window(&app, &machine_id, ws.as_deref(), fresh)
}

/// The open editor windows: `[{machineId, ws, current}]`, the last used one last.
#[tauri::command]
pub async fn window_list(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<Vec<crate::wins::Listed>, String> {
    Ok(crate::wins::list(&app, window.label()))
}

/// Retargets the calling window before it reloads itself. False: another window shows that folder
/// already, and this one stays as it is.
#[tauri::command]
pub async fn window_switch(
    app: AppHandle,
    window: WebviewWindow,
    machine_id: String,
    ws: Option<String>,
) -> Result<bool, String> {
    check_target(&machine_id, ws.as_deref())?;
    crate::wins::retarget(&app, window.label(), &machine_id, ws.as_deref())
}

/// The calling window's target and boot data (asked once per page load).
#[tauri::command]
pub async fn window_boot(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<crate::wins::Boot, String> {
    crate::wins::boot(&app, window.label())
}

/// "Pair a device…": the front door's loopback pairing page (QR code) in its own window.
#[tauri::command]
pub async fn pair_open(app: AppHandle) -> Result<(), String> {
    crate::wins::open_pair(&app)
}

/// The native folder dialog; null when cancelled.
#[tauri::command]
pub async fn pick_folder(app: AppHandle) -> Result<Option<String>, String> {
    let picked = app.dialog().file().blocking_pick_folder();
    let Some(picked) = picked else {
        return Ok(None);
    };
    let path = picked.into_path().map_err(|e| e.to_string())?;
    Ok(Some(path.to_string_lossy().into_owned()))
}

/// Opens this PC's folder `path` (from pick_folder) in the file services: its workspace id and
/// name. The page opens its window.
#[tauri::command]
pub async fn folder_open(app: AppHandle, path: String) -> Result<FolderOpened, String> {
    if path.trim().is_empty() {
        return Err("No folder was given".into());
    }
    let job = move || {
        let host = app.state::<Host>();
        let opened = crate::open_in_services(&host, Path::new(&path), FOLDER_WAIT);
        opened.map_err(crate::OpenError::message)
    };
    let opened = run_blocking(job).await??;
    Ok(FolderOpened {
        ws: opened.ws,
        name: opened.name,
    })
}

/// The clipboard's text for right-click paste in a terminal; empty when it holds no text. macOS only
/// (the page's own read shows a "Paste" bubble each time there); elsewhere the page reads it itself.
/// Not async: AppKit is called on the main thread.
#[tauri::command]
pub fn clipboard_read() -> Result<String, String> {
    #[cfg(target_os = "macos")]
    {
        use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
        // SAFETY: a constant string AppKit exports, valid for the life of the process.
        let kind = unsafe { NSPasteboardTypeString };
        let text = NSPasteboard::generalPasteboard().stringForType(kind);
        Ok(text.map(|t| t.to_string()).unwrap_or_default())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("The page reads the clipboard itself on this system".into())
    }
}

/// Shows a file of an open workspace in Explorer / Finder.
#[tauri::command]
pub async fn reveal(app: AppHandle, ws: String, path: String) -> Result<(), String> {
    check_ws(&ws)?;
    let job = move || {
        let host = app.state::<Host>();
        let Some(services) = host.services.as_ref() else {
            return Err(crate::NO_SERVICES.to_string());
        };
        let target = services.resolve_path(&ws, &path)?;
        let revealed = tauri_plugin_opener::reveal_item_in_dir(&target);
        revealed.map_err(|e| e.to_string())
    };
    run_blocking(job).await?
}

#[tauri::command]
pub async fn autostart_get(host: HostState<'_>) -> Result<bool, String> {
    Ok(host.autostart_enabled())
}

#[tauri::command]
pub async fn autostart_set(app: AppHandle, enabled: bool) -> Result<(), String> {
    let job = move || crate::set_autostart(&app, enabled);
    run_blocking(job).await?
}

/// "Move": migrate the legacy install into the app (takes up to about a minute).
#[tauri::command]
pub async fn migration_run(app: AppHandle) -> Result<Outcome, String> {
    let job = move || crate::run_migration(&app);
    let result = run_blocking(job).await?;
    Ok(Outcome::from(result))
}

/// "Not now": keep the legacy agent; this app is its client.
#[tauri::command]
pub async fn migration_decline(app: AppHandle) -> Result<(), String> {
    crate::decline_migration(&app);
    Ok(())
}

/// "Revert": back to the legacy agent.
#[tauri::command]
pub async fn migration_revert(app: AppHandle) -> Result<Outcome, String> {
    let job = move || crate::run_revert(&app);
    let result = run_blocking(job).await?;
    Ok(Outcome::from(result))
}

/// Quits the host. Terminals keep running unless `endTerminals`.
#[tauri::command]
pub async fn app_quit(app: AppHandle, end_terminals: bool) -> Result<(), String> {
    let job = move || crate::quit(&app, end_terminals);
    run_blocking(job).await?
}

// ------------------------------------------------------------------------------------------------
// In-app updates (updater.rs); changes also arrive as `tp-update` events
// ------------------------------------------------------------------------------------------------

/// `{state, current, version?, notes?, error?, checkedAt?, manual, auto, install, source?,
/// failedBefore}`.
#[tauri::command]
pub async fn update_status(app: AppHandle) -> Result<UpdateStatus, String> {
    Ok(updater::status(&app))
}

/// "Check for Updates…": checks (and downloads a newer version) in the background; returns the
/// state right after the check started.
#[tauri::command]
pub async fn update_check(app: AppHandle) -> Result<UpdateStatus, String> {
    updater::check_in_background(&app, updater::Origin::Window);
    Ok(updater::status(&app))
}

/// [Update now]: quits (terminals keep running), installs and starts the new version.
#[tauri::command]
pub async fn update_install(app: AppHandle) -> Result<(), String> {
    updater::install_in_background(&app)
}

/// "Check for updates automatically".
#[tauri::command]
pub async fn update_auto_set(app: AppHandle, enabled: bool) -> Result<UpdateStatus, String> {
    updater::set_auto(&app, enabled)?;
    Ok(updater::status(&app))
}

/// Opens the update window (status bar item, notice, palette).
#[tauri::command]
pub async fn update_window_open(app: AppHandle) -> Result<(), String> {
    updatewin::open(&app, true);
    Ok(())
}

/// "Update by itself from now on".
#[tauri::command]
pub async fn update_self_set(app: AppHandle, enabled: bool) -> Result<UpdateStatus, String> {
    updater::set_install(&app, enabled)?;
    Ok(updater::status(&app))
}

/// A key or pointer press in a window (pages send it at most every 15 s).
#[tauri::command]
pub async fn update_activity(app: AppHandle) -> Result<(), String> {
    updater::activity(&app);
    Ok(())
}

/// The editor window's answer to `tp-update-backup` round `id`, before "Update by itself"
/// installs: `ok` when its unsaved editors are backed up (or it has none).
#[tauri::command]
pub async fn update_backed_up(
    app: AppHandle,
    window: WebviewWindow,
    id: u64,
    ok: bool,
) -> Result<(), String> {
    updater::backed_up(&app, window.label(), id, ok);
    Ok(())
}

// ------------------------------------------------------------------------------------------------
// The Upload/Get sync key (synckey.rs; tp-services keeps K in memory only)
// ------------------------------------------------------------------------------------------------

/// `{state, kid?, detail?}` of this computer's sync key; never creates one. A window of another PC
/// gets only `{state, kid}`.
#[tauri::command]
pub async fn sync_key_status(app: AppHandle, window: WebviewWindow) -> Result<KeyStatus, String> {
    let local = crate::wins::is_local_window(&app, window.label());
    let job = move || {
        let host = app.state::<Host>();
        if host.services.is_none() {
            return Err(crate::NO_SERVICES.to_string());
        }
        let mut status = synckey::status();
        if !local {
            status.detail = None;
        }
        Ok(status)
    };
    run_blocking(job).await?
}

/// "Turn on Upload/Get": a new key in the keychain and in the file services; its sync code.
#[tauri::command]
pub async fn sync_key_create(app: AppHandle, window: WebviewWindow) -> Result<SyncKeyCode, String> {
    require_local(&app, &window)?;
    key_job(app, |host, services| {
        // A damaged key may be replaced; a good one never is (Rotate does that, with the server).
        let old = synckey::load()?;
        if old
            .as_deref()
            .is_some_and(|old| synckey::kid_of(old).is_ok())
        {
            return Err(KEY_EXISTS.into());
        }
        let stored = tp_services::generate_stored()?;
        let kid = synckey::kid_of(&stored)?;
        let code = tp_services::code_from_stored(&stored)?;
        synckey::store(&stored)?;
        if let Err(e) = services.set_sync_key(Some(stored.as_str())) {
            // Keep nothing the services refused.
            if let Err(undo) = synckey::forget() {
                host.log(&format!("sync key not removed again: {undo}"));
            }
            return Err(e);
        }
        host.log(&format!("sync key created (key {kid})"));
        Ok(SyncKeyCode { kid, code })
    })
    .await
}

/// "Show sync code" / "Pair a computer…": the key's sync code, for display only.
#[tauri::command]
pub async fn sync_key_code(app: AppHandle, window: WebviewWindow) -> Result<SyncKeyCode, String> {
    require_local(&app, &window)?;
    key_job(app, |_, _| {
        let Some(stored) = synckey::load()? else {
            return Err(NO_KEY.into());
        };
        let kid = synckey::kid_of(&stored)?;
        let code = tp_services::code_from_stored(&stored)?;
        Ok(SyncKeyCode { kid, code })
    })
    .await
}

/// "Enter sync code": the key of the user's other PC replaces this computer's (if any).
#[tauri::command]
pub async fn sync_key_set(
    app: AppHandle,
    window: WebviewWindow,
    code: String,
) -> Result<SyncKeySet, String> {
    require_local(&app, &window)?;
    key_job(app, move |host, services| {
        // The code's own errors ("not complete", "has a typo") are shown as they are.
        let stored = tp_services::stored_from_code(&code)?;
        let kid = synckey::kid_of(&stored)?;
        // An unreadable or damaged old key is replaced as well.
        let before = synckey::load().ok().flatten();
        let before_kid = before.as_deref().and_then(|old| synckey::kid_of(old).ok());
        let replaced = before.is_some() && before_kid.as_deref() != Some(kid.as_str());
        synckey::store(&stored)?;
        if let Err(e) = services.set_sync_key(Some(stored.as_str())) {
            // Put the keychain back as it was (a damaged old value is not kept).
            let undo = match (&before, &before_kid) {
                (Some(old), Some(_)) => synckey::store(old),
                _ => synckey::forget(),
            };
            if let Err(undo) = undo {
                host.log(&format!("sync key not restored: {undo}"));
            }
            return Err(e);
        }
        host.log(&format!("sync key set from a sync code (key {kid})"));
        Ok(SyncKeySet { kid, replaced })
    })
    .await
}

/// "Rotate sync key…": a new key; the server's uploads are cleared and this device re-tagged
/// (tp-services) before the keychain changes. Returns the new code.
#[tauri::command]
pub async fn sync_key_rotate(app: AppHandle, window: WebviewWindow) -> Result<SyncKeyCode, String> {
    require_local(&app, &window)?;
    key_job(app, |host, services| {
        let Some(old) = synckey::load()? else {
            return Err(NO_KEY.into());
        };
        // A damaged key cannot be rotated: entering a sync code replaces it.
        synckey::kid_of(&old)?;
        let new = tp_services::generate_stored()?;
        let code = tp_services::code_from_stored(&new)?;
        // Resets the relay with the current epoch and swaps K; on failure nothing changed.
        let kid = services.rotate_sync_key(&new)?;
        if let Err(e) = synckey::store(&new) {
            host.log(&format!("rotated sync key not saved: {e}"));
            if let Err(back) = services.set_sync_key(Some(old.as_str())) {
                host.log(&format!("previous sync key not restored: {back}"));
            }
            return Err(ROTATE_NOT_SAVED.into());
        }
        host.log(&format!("sync key rotated (key {kid})"));
        Ok(SyncKeyCode { kid, code })
    })
    .await
}

/// "Turn off Upload/Get": the key leaves the keychain and the file services.
#[tauri::command]
pub async fn sync_key_forget(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<SyncKeyForgot, String> {
    require_local(&app, &window)?;
    key_job(app, |host, services| {
        synckey::forget()?;
        services.set_sync_key(None)?;
        host.log("sync key removed from this computer");
        Ok(SyncKeyForgot { forgot: true })
    })
    .await
}

/// The key commands answer windows of this computer only (RV4).
fn require_local(app: &AppHandle, window: &WebviewWindow) -> Result<(), String> {
    if crate::wins::is_local_window(app, window.label()) {
        return Ok(());
    }
    Err(NOT_LOCAL.into())
}

/// Runs a key command's work off the async runtime, with the file services, one at a time.
async fn key_job<T, F>(app: AppHandle, work: F) -> Result<T, String>
where
    F: FnOnce(&Host, &tp_services::Services) -> Result<T, String> + Send + 'static,
    T: Send + 'static,
{
    let job = move || {
        let state = app.state::<Host>();
        let host: &Host = state.inner();
        let Some(services) = host.services.as_ref() else {
            return Err(crate::NO_SERVICES.to_string());
        };
        let _gate = synckey::gate();
        work(host, services)
    };
    run_blocking(job).await?
}

/// Runs slow work (processes, waits) off the async runtime's threads.
async fn run_blocking<T, F>(job: F) -> Result<T, String>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let joined = tauri::async_runtime::spawn_blocking(job).await;
    joined.map_err(|e| e.to_string())
}

fn keychain_entry(id: &str) -> Result<keyring::Entry, String> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, id);
    entry.map_err(err_text)
}

fn token_set(id: &str, token: &str) -> Result<(), String> {
    let entry = keychain_entry(id)?;
    entry.set_password(token).map_err(err_text)
}

fn token_get(id: &str) -> Result<Option<String>, String> {
    match keychain_entry(id)?.get_password() {
        Ok(token) => Ok(Some(token)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn token_delete(id: &str) -> Result<(), String> {
    match keychain_entry(id)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

fn err_text(e: impl std::fmt::Display) -> String {
    e.to_string()
}
