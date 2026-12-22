//! The commands the pages call through `window.__TAURI__.core.invoke`.
//!
//! Saved PCs, their pairing tokens in the OS keychain, and the local agent.

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

use tauri::{AppHandle, Manager};
use termpocket_desktop_core::hosts::{self, Host, HostInput, TokenChange};
use termpocket_desktop_core::local_agent::LocalAgent;

/// Keychain service of the pairing tokens: one entry per saved PC, user = host id.
const KEYRING_SERVICE: &str = "TermPocket Desktop";

/// Serialises read-modify-write cycles of hosts.json and the matching keychain change.
#[derive(Default)]
pub struct HostStore {
    gate: Mutex<()>,
}

impl HostStore {
    fn lock(&self) -> MutexGuard<'_, ()> {
        self.gate.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The saved PCs, most recently used first.
#[tauri::command]
pub async fn hosts_list(app: AppHandle) -> Result<Vec<Host>, String> {
    let path = hosts_path(&app)?;
    let store = app.state::<HostStore>();
    let _guard = store.lock();
    hosts::list(&path)
}

/// Adds or updates a PC; a token, if given, goes to the keychain (blank: forget it).
#[tauri::command]
pub async fn host_save(app: AppHandle, host: HostInput) -> Result<Host, String> {
    let change = hosts::token_change(host.token.as_deref())?;
    let path = hosts_path(&app)?;
    let store = app.state::<HostStore>();
    let _guard = store.lock();
    let saved = hosts::save(&path, &host)?;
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
pub async fn host_delete(app: AppHandle, id: String) -> Result<(), String> {
    hosts::check_id(&id)?;
    let path = hosts_path(&app)?;
    let store = app.state::<HostStore>();
    let _guard = store.lock();
    hosts::remove(&path, &id)?;
    token_delete(&id)
}

/// The PC's token from the keychain (null if none). Also marks the PC as just used.
#[tauri::command]
pub async fn host_token(app: AppHandle, id: String) -> Result<Option<String>, String> {
    hosts::check_id(&id)?;
    let path = hosts_path(&app)?;
    let store = app.state::<HostStore>();
    let _guard = store.lock();
    if !hosts::touch(&path, &id, hosts::now_ms())? {
        return Ok(None);
    }
    token_get(&id)
}

/// `{url, token}` of the TermPocket agent on this computer, or null.
#[tauri::command]
pub async fn local_agent(app: AppHandle) -> Option<LocalAgent> {
    let home = app.path().home_dir().ok();
    let config = app.path().config_dir().ok();
    termpocket_desktop_core::local_agent::find(home, config)
}

fn hosts_path(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_config_dir().map_err(err_text)?;
    Ok(dir.join(hosts::FILE_NAME))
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
