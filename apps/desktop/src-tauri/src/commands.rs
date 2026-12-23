//! The commands the editor windows call through `window.__TAURI__.core.invoke`.
//!
//! Saved PCs and their pairing tokens (OS keychain), connecting a window to a machine, the host
//! status, windows, the folder dialog, opening a folder of this PC (the file services) and
//! revealing its files, start at login, the legacy migration and quitting.

use std::path::Path;
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Manager, State};
use tauri_plugin_dialog::DialogExt;
use termpocket_desktop_core::engine::HostStatus;
use termpocket_desktop_core::machines::{self, Machine, MachineInput, TokenChange, LOCAL_ID};

use crate::Host;

type HostState<'a> = State<'a, Host>;

/// Keychain service of the pairing tokens: one entry per saved PC, user = machine id. Kept from
/// M0 ("TermPocket Desktop"), so imported PCs keep their tokens.
const KEYRING_SERVICE: &str = "TermPocket Desktop";
/// Longest workspace id a window accepts.
const MAX_WS: usize = 128;
const NOT_READY: &str = "TermPocket is still starting: try again in a moment";
/// How long `folder_open` waits for a host that is still starting.
const FOLDER_WAIT: Duration = Duration::from_secs(5);

/// Where a window connects. The token stays in the window's memory.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    ws_url: String,
    token: String,
    name: String,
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

/// This PC first, then the saved PCs, most recently used first.
#[tauri::command]
pub async fn machines_list(host: HostState<'_>) -> Result<Vec<Machine>, String> {
    let _gate = host.machines_gate();
    let mut list = vec![host.local_machine()];
    list.extend(machines::list(&host.machines_file())?);
    Ok(list)
}

/// Adds or updates a PC; a token, if given, goes to the keychain (blank: forget it).
#[tauri::command]
pub async fn machine_save(host: HostState<'_>, machine: MachineInput) -> Result<Machine, String> {
    let change = machines::token_change(machine.token.as_deref())?;
    let _gate = host.machines_gate();
    let saved = machines::save(&host.machines_file(), &machine)?;
    let stored = match change {
        TokenChange::Keep => Ok(()),
        TokenChange::Set(token) => token_set(&saved.id, &token),
        TokenChange::Clear => token_delete(&saved.id),
    };
    if let Err(e) = stored {
        // The PC is saved either way; say why its token is not.
        return Err(format!("Keychain error: {e}"));
    }
    Ok(saved)
}

/// Forgets a PC and its token.
#[tauri::command]
pub async fn machine_delete(host: HostState<'_>, id: String) -> Result<(), String> {
    machines::check_id(&id)?;
    let _gate = host.machines_gate();
    machines::remove(&host.machines_file(), &id)?;
    token_delete(&id)
}

/// `{wsUrl, token, name}` for a window's WebSocket. Also marks a saved PC as just used.
#[tauri::command]
pub async fn machine_connect(host: HostState<'_>, id: String) -> Result<Connection, String> {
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
    machines::touch(&file, &id, machines::now_ms())?;
    Ok(Connection {
        ws_url: machines::ws_url(&machine.url)?,
        token,
        name: machine.name,
    })
}

/// This PC: the engine (or the legacy agent) on loopback, with the token from its config.json.
fn local_connection(host: &Host) -> Result<Connection, String> {
    let mut config = machines::local_config(&host.paths.config_dir);
    if let Some(port) = host.engine.status().port {
        config.port = port;
    }
    let Some(token) = config.token.clone() else {
        return Err(NOT_READY.into());
    };
    Ok(Connection {
        ws_url: config.ws_url(),
        token,
        name: host.pc_name().to_string(),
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

/// Focuses the window of this machine (and workspace), or opens one.
#[tauri::command]
pub async fn window_open(
    app: AppHandle,
    machine_id: String,
    ws: Option<String>,
) -> Result<(), String> {
    if machine_id != LOCAL_ID {
        machines::check_id(&machine_id)?;
    }
    if let Some(ws) = &ws {
        check_ws(ws)?;
    }
    crate::wins::open(&app, &machine_id, ws.as_deref())
}

/// "Pair a device…": the engine's loopback pairing page (QR code) in its own window.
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

/// Opens (or focuses) the window of this PC's folder `path` (from pick_folder).
#[tauri::command]
pub async fn folder_open(app: AppHandle, path: String) -> Result<FolderOpened, String> {
    if path.trim().is_empty() {
        return Err("No folder was given".into());
    }
    let handle = app.clone();
    let job = move || {
        let host = handle.state::<Host>();
        let opened = crate::open_in_services(&host, Path::new(&path), FOLDER_WAIT);
        opened.map_err(crate::OpenError::message)
    };
    let opened = run_blocking(job).await??;
    crate::wins::open(&app, LOCAL_ID, Some(&opened.ws))?;
    Ok(FolderOpened {
        ws: opened.ws,
        name: opened.name,
    })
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
