//! Windows: editor windows (`wb-<n>`, loading workbench.html) and the pairing window.
//!
//! One editor window shows one machine (and, from M2, one workspace `ws`). Opening one that is
//! already open focuses it. Each gets `window.__TP_BOOT__ = {machineId, ws}` before its scripts
//! run. The pairing window ("pair") loads the engine's loopback `/pair` page; no capability names
//! it, so it can call no command.

use std::sync::atomic::Ordering;

use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use termpocket_desktop_core::machines::LOCAL_ID;

use crate::{lock, Host};

const PAIR_LABEL: &str = "pair";
const WORKBENCH: &str = "workbench.html";

/// An editor window and what it shows.
pub struct Entry {
    label: String,
    machine: String,
    ws: Option<String>,
}

fn focus(window: &WebviewWindow) {
    let _ = window.unminimize();
    let _ = window.show();
    let _ = window.set_focus();
}

/// Forgets closed windows.
fn prune(app: &AppHandle, entries: &mut Vec<Entry>) {
    let open = |e: &Entry| app.get_webview_window(&e.label).is_some();
    entries.retain(open);
}

/// The open editor window for this machine and workspace, if any (forgets closed ones).
fn find(app: &AppHandle, machine: &str, ws: Option<&str>) -> Option<WebviewWindow> {
    let host = app.state::<Host>();
    let mut entries = lock(&host.windows);
    prune(app, &mut entries);
    let same = |e: &&Entry| e.machine == machine && e.ws.as_deref() == ws;
    let entry = entries.iter().find(same)?;
    app.get_webview_window(&entry.label)
}

/// The most recently opened editor window, if any is open.
fn latest(app: &AppHandle) -> Option<WebviewWindow> {
    let host = app.state::<Host>();
    let mut entries = lock(&host.windows);
    prune(app, &mut entries);
    let entry = entries.last()?;
    app.get_webview_window(&entry.label)
}

/// The boot script of an editor window.
fn boot_script(machine: &str, ws: Option<&str>) -> String {
    let boot = serde_json::json!({ "machineId": machine, "ws": ws });
    format!("window.__TP_BOOT__ = Object.freeze({boot});")
}

/// Focuses the editor window for `machine` / `ws`, or opens one.
pub fn open(app: &AppHandle, machine: &str, ws: Option<&str>) -> Result<(), String> {
    if let Some(window) = find(app, machine, ws) {
        focus(&window);
        return Ok(());
    }
    let host = app.state::<Host>();
    let n = host.next_window.fetch_add(1, Ordering::Relaxed) + 1;
    let label = format!("wb-{n}");
    let url = WebviewUrl::App(WORKBENCH.into());
    let builder = WebviewWindowBuilder::new(app, &label, url)
        .title("TermPocket")
        .inner_size(1280.0, 840.0)
        .min_inner_size(720.0, 480.0)
        .browser_accelerator_keys(false)
        .initialization_script(boot_script(machine, ws));
    let window = builder.build().map_err(|e| e.to_string())?;
    let entry = Entry {
        label,
        machine: machine.to_string(),
        ws: ws.map(str::to_string),
    };
    lock(&host.windows).push(entry);
    focus(&window);
    Ok(())
}

/// "Open TermPocket": focus the last editor window, or open This PC's Welcome.
pub fn open_any(app: &AppHandle) {
    if app.try_state::<Host>().is_none() {
        return;
    }
    if let Some(window) = latest(app) {
        focus(&window);
        return;
    }
    if let Err(e) = open(app, LOCAL_ID, None) {
        let host = app.state::<Host>();
        host.log(&format!("cannot open a window: {e}"));
    }
}

/// "Pair a device…": the engine's pairing page (QR code) in its own window.
pub fn open_pair(app: &AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window(PAIR_LABEL) {
        focus(&window);
        return Ok(());
    }
    // The engine's pairing page, or the legacy agent's while it owns this PC.
    let status = app.state::<Host>().status();
    let fallback = status.port.map(|p| format!("http://127.0.0.1:{p}/pair"));
    let Some(text) = status.pair_url.or(fallback) else {
        return Err("TermPocket is still starting".into());
    };
    let url = url::Url::parse(&text).map_err(|e| e.to_string())?;
    let window = WebviewWindowBuilder::new(app, PAIR_LABEL, WebviewUrl::External(url))
        .title("Pair a device")
        .inner_size(460.0, 720.0)
        .build()
        .map_err(|e| e.to_string())?;
    focus(&window);
    Ok(())
}
