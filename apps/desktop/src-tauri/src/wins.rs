//! Windows: editor windows (loading workbench.html) and the pairing window.
//!
//! One editor window shows one machine and, optionally, one workspace `ws` (a folder). A folder's
//! window has the fixed label `wb-<machine>-<ws>`, so the window-state plugin keeps its bounds per
//! folder; a window without a folder is `wb-<n>`. Opening one that is already open focuses it.
//! Each gets `window.__TP_BOOT__ = {machineId, ws, device, titleBar}` before its scripts run. The
//! pairing window ("pair") loads the engine's loopback `/pair` page; no capability names it, so it
//! can call no command.
//!
//! Title bar (`titleBar`, like VS Code's single title row): on Windows an editor window has no
//! native frame ("custom": the page draws minimize / maximize / close at the right end of its own
//! title bar, which is the drag region); on macOS the native title bar is transparent and its title
//! hidden ("overlay": the traffic lights sit in the page's title bar, which leaves room for them);
//! elsewhere the native title bar stays ("native"). The pairing window keeps its native frame.

use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use termpocket_desktop_core::engine::HostMode;
use termpocket_desktop_core::machines::LOCAL_ID;
use termpocket_desktop_core::workspace_window_label;

use crate::{lock, Host};

const PAIR_LABEL: &str = "pair";
const WORKBENCH: &str = "workbench.html";
/// A user launch that starts the host waits this long for `start_host`'s decision before it
/// reopens the last folder (Welcome opens instead when the decision takes longer).
const DECIDE_WAIT: Duration = Duration::from_secs(5);
const DECIDE_POLL: Duration = Duration::from_millis(100);

/// How an editor window's title bar is drawn (see the module docs); sent to the page in
/// `__TP_BOOT__.titleBar`.
#[cfg(windows)]
const TITLE_BAR: &str = "custom";
#[cfg(target_os = "macos")]
const TITLE_BAR: &str = "overlay";
#[cfg(not(any(windows, target_os = "macos")))]
const TITLE_BAR: &str = "native";
/// macOS: where the traffic lights sit (logical px from the top left), centred in the page's 35 px
/// title bar.
#[cfg(target_os = "macos")]
const TRAFFIC_LIGHTS: tauri::LogicalPosition<f64> = tauri::LogicalPosition { x: 12.0, y: 11.0 };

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

/// Whether an editor window of This PC has the focus (its in-window toast then answers pairing
/// requests instead of a native dialog).
pub fn local_window_focused(app: &AppHandle) -> bool {
    let Some(host) = app.try_state::<Host>() else {
        return false;
    };
    // Copy the labels: asking a window for its focus may wait for the main thread.
    let labels: Vec<String> = {
        let entries = lock(&host.windows);
        let local = entries.iter().filter(|e| e.machine == LOCAL_ID);
        local.map(|e| e.label.clone()).collect()
    };
    let mut windows = labels.iter().filter_map(|l| app.get_webview_window(l));
    windows.any(|w| matches!(w.is_focused(), Ok(true)))
}

/// Whether the window `label` is an editor window of This PC (Welcome for this PC, or one of its
/// folders). A window that shows another PC renders data that PC (or a relay on the route)
/// controls, so the sync key commands refuse it. Unknown labels are not local. Only the newest
/// entry of a label counts: closed windows are pruned lazily, and a label can be reused by a window
/// of another machine (`wb-local-a-b` is ws `a-b` of This PC or ws `b` of a PC with id `local-a`).
pub fn is_local_window(app: &AppHandle, label: &str) -> bool {
    let Some(host) = app.try_state::<Host>() else {
        return false;
    };
    let entries = lock(&host.windows);
    let newest = entries.iter().rev().find(|e| e.label == label);
    newest.is_some_and(|e| e.machine == LOCAL_ID)
}

/// The boot script of an editor window. `device` is this PC's name (what other devices see).
fn boot_script(machine: &str, ws: Option<&str>, device: &str) -> String {
    let boot = serde_json::json!({
        "machineId": machine,
        "ws": ws,
        "device": device,
        "titleBar": TITLE_BAR,
    });
    format!("window.__TP_BOOT__ = Object.freeze({boot});")
}

/// Focuses the editor window for `machine` / `ws`, or opens one.
pub fn open(app: &AppHandle, machine: &str, ws: Option<&str>) -> Result<(), String> {
    if let Some(window) = find(app, machine, ws) {
        focus(&window);
        return Ok(());
    }
    let host = app.state::<Host>();
    let label = match ws {
        Some(ws) => workspace_window_label(machine, ws),
        None => {
            let n = host.next_window.fetch_add(1, Ordering::Relaxed) + 1;
            format!("wb-{n}")
        }
    };
    // A folder's label is fixed: its window may be open without an entry here yet.
    if let Some(window) = app.get_webview_window(&label) {
        focus(&window);
        return Ok(());
    }
    let url = WebviewUrl::App(WORKBENCH.into());
    let builder = WebviewWindowBuilder::new(app, &label, url)
        .title("TermPocket")
        .inner_size(1280.0, 840.0)
        .min_inner_size(720.0, 480.0)
        .browser_accelerator_keys(false)
        .initialization_script(boot_script(machine, ws, host.pc_name()));
    // Windows: no native frame (the page draws the window controls); the shadow keeps the border,
    // and the window stays resizable from its edges.
    #[cfg(windows)]
    let builder = builder.decorations(false).shadow(true);
    // macOS: the traffic lights over the page's own title bar.
    #[cfg(target_os = "macos")]
    let builder = builder
        .title_bar_style(tauri::TitleBarStyle::Overlay)
        .hidden_title(true)
        .traffic_light_position(TRAFFIC_LIGHTS);
    let window = match builder.build() {
        Ok(window) => window,
        Err(e) => {
            // Two launches (or a double click on Recent) raced: `find` releases its lock before
            // `build`, so the other one built this label first. Focus that window instead.
            let Some(window) = app.get_webview_window(&label) else {
                return Err(e.to_string());
            };
            focus(&window);
            return Ok(());
        }
    };
    let entry = Entry {
        label,
        machine: machine.to_string(),
        ws: ws.map(str::to_string),
    };
    lock(&host.windows).push(entry);
    focus(&window);
    Ok(())
}

/// Opens (or focuses) a window and logs why when that fails.
pub fn open_logged(app: &AppHandle, machine: &str, ws: Option<&str>) {
    if let Err(e) = open(app, machine, ws) {
        let host = app.state::<Host>();
        host.log(&format!("cannot open a window: {e}"));
    }
}

/// "Open TermPocket": focus the last editor window; else reopen the last folder of This PC (only
/// while the engine owns this PC, so the folder's window can work); else This PC's Welcome.
pub fn open_any(app: &AppHandle) {
    let Some(host) = app.try_state::<Host>() else {
        return;
    };
    if let Some(window) = latest(app) {
        focus(&window);
        return;
    }
    if host.mode() == HostMode::Legacy || host.services.is_none() {
        open_logged(app, LOCAL_ID, None);
        return;
    }
    // Recent may name a folder on a slow or unplugged drive, and a user launch that starts the
    // host comes before `start_host` decides (Deciding): look the folder up and wait for that
    // decision off the main thread, then build the window on the main thread.
    let handle = app.clone();
    let spawned = thread::Builder::new()
        .name("open-last".into())
        .spawn(move || open_last(handle));
    if let Err(e) = spawned {
        host.log(&format!("cannot look up the last folder: {e}"));
        open_logged(app, LOCAL_ID, None);
    }
}

/// The newest Recent folder of This PC whose root still exists, opened while the engine owns this
/// PC; else Welcome.
fn open_last(app: AppHandle) {
    let host = app.state::<Host>();
    let last = host.services.as_ref().and_then(|s| s.last_workspace());
    let usable = last.filter(|_| managed_after_start(&host));
    let ws = usable.map(|folder| folder.ws);
    let handle = app.clone();
    let show = move || open_logged(&handle, LOCAL_ID, ws.as_deref());
    if let Err(e) = app.run_on_main_thread(show) {
        host.log(&format!("cannot open a window: {e}"));
    }
}

/// Whether the engine owns this PC, waiting (at most `DECIDE_WAIT`) while the host still decides.
fn managed_after_start(host: &Host) -> bool {
    let deadline = Instant::now() + DECIDE_WAIT;
    while host.mode() == HostMode::Deciding && Instant::now() < deadline {
        thread::sleep(DECIDE_POLL);
    }
    host.mode() == HostMode::Managed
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
