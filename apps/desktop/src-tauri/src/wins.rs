//! Windows: the one editor window (loading workbench.html) and the pairing window.
//!
//! There is at most one editor window, labelled `wb-main` (the window-state plugin keeps its
//! bounds). It shows one machine and, optionally, one workspace `ws` (a folder). Opening anything
//! switches it in place, as VS Code's Open Recent does in the same window: when it shows something
//! else, the host sends it `tp-switch {machineId, ws}`, and the page backs up its unsaved editors,
//! retargets itself (`window_switch`) and reloads. A page asks `window_boot` for its target once
//! per load; `window.__TP_BOOT__ = {machineId, ws, device, titleBar, os, dynamic}` (set before its
//! scripts run) is the fallback. The pairing window ("pair") loads the front door's loopback
//! `/pair` page; no capability names it, so it can call no command.
//!
//! Title bar (`titleBar`, like VS Code's single title row): on Windows the editor window has no
//! native frame ("custom": the page draws minimize / maximize / close at the right end of its own
//! title bar, which is the drag region); on macOS the native title bar is transparent and its title
//! hidden ("overlay": the traffic lights sit in the page's title bar, which leaves room for them);
//! elsewhere the native title bar stays ("native"). The pairing window keeps its native frame.

use std::thread;
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use termpocket_desktop_core::hoststatus::HostMode;
use termpocket_desktop_core::machines::LOCAL_ID;

use crate::{lock, Host};

/// The editor window's label (it matches the `wb-*` capability).
pub const MAIN_LABEL: &str = "wb-main";
/// Sent to the editor window: switch to `{machineId, ws}` (the page backs up, then reloads).
pub const SWITCH_EVENT: &str = "tp-switch";
const PAIR_LABEL: &str = "pair";
const WORKBENCH: &str = "workbench.html";
/// A user launch that starts the host waits this long for `start_host`'s decision before it
/// reopens the last folder (Welcome opens instead when the decision takes longer).
const DECIDE_WAIT: Duration = Duration::from_secs(5);
const DECIDE_POLL: Duration = Duration::from_millis(100);

/// How the editor window's title bar is drawn (see the module docs); sent to the page in
/// `titleBar`.
#[cfg(windows)]
const TITLE_BAR: &str = "custom";
#[cfg(target_os = "macos")]
const TITLE_BAR: &str = "overlay";
#[cfg(not(any(windows, target_os = "macos")))]
const TITLE_BAR: &str = "native";
/// The OS the page runs on (fonts and keys follow it); sent to the page in `os`.
#[cfg(target_os = "macos")]
const OS: &str = "mac";
#[cfg(windows)]
const OS: &str = "windows";
#[cfg(not(any(windows, target_os = "macos")))]
const OS: &str = "linux";
/// macOS: where the traffic lights sit (logical px from the top left), centred in the page's 35 px
/// title bar.
#[cfg(target_os = "macos")]
const TRAFFIC_LIGHTS: tauri::LogicalPosition<f64> = tauri::LogicalPosition { x: 12.0, y: 11.0 };

/// The editor window and what it shows.
pub struct Entry {
    label: String,
    machine: String,
    ws: Option<String>,
    /// The page that shows this target asked `window_boot`: until then nothing in the window
    /// counts as this computer's (a page that retargeted itself has not reloaded yet).
    booted: bool,
}

/// `tp-switch`'s payload.
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SwitchTo {
    machine_id: String,
    ws: Option<String>,
}

/// What a page of the editor window shows, and how (`window_boot`).
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Boot {
    machine_id: String,
    ws: Option<String>,
    /// This computer's name (what other devices see).
    device: String,
    title_bar: &'static str,
    os: &'static str,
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

/// Whether the editor window's page must be asked (`tp-switch`) to show `machine` / `ws`: not
/// when it shows (or is switching to) that already. A page that has not asked `window_boot` yet
/// (still loading, maybe before its listener is up) is retargeted instead: it boots into it.
fn needs_switch(app: &AppHandle, machine: &str, ws: Option<&str>) -> bool {
    let host = app.state::<Host>();
    let mut entries = lock(&host.windows);
    let newest = entries.iter_mut().rev().find(|e| e.label == MAIN_LABEL);
    let Some(entry) = newest else {
        return true;
    };
    if entry.machine == machine && entry.ws.as_deref() == ws {
        return false;
    }
    if entry.booted {
        return true;
    }
    entry.machine = machine.to_string();
    entry.ws = ws.map(str::to_string);
    false
}

/// Whether the editor window shows This PC and has the focus (its in-window toast then answers
/// pairing requests instead of a native dialog).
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
/// folders) whose page has booted. A window that shows another PC renders data that PC (or a
/// relay on the route) controls, so the sync key commands refuse it; so does a page that
/// retargeted itself and has not reloaded yet. Unknown labels are not local. Only the newest entry
/// of a label counts.
pub fn is_local_window(app: &AppHandle, label: &str) -> bool {
    let Some(host) = app.try_state::<Host>() else {
        return false;
    };
    let entries = lock(&host.windows);
    let newest = entries.iter().rev().find(|e| e.label == label);
    newest.is_some_and(|e| e.machine == LOCAL_ID && e.booted)
}

/// The boot script of the editor window: the first target (pages ask `window_boot` for the
/// current one, `dynamic`). `device` is this PC's name (what other devices see).
fn boot_script(machine: &str, ws: Option<&str>, device: &str) -> String {
    let boot = serde_json::json!({
        "machineId": machine,
        "ws": ws,
        "device": device,
        "titleBar": TITLE_BAR,
        "os": OS,
        "dynamic": true,
    });
    format!("window.__TP_BOOT__ = Object.freeze({boot});")
}

/// The editor window shows `machine` / `ws` from its next page load on (`window_switch`; the
/// page reloads itself next). Nothing counts as local until that page boots.
pub fn retarget(
    app: &AppHandle,
    label: &str,
    machine: &str,
    ws: Option<&str>,
) -> Result<(), String> {
    if label != MAIN_LABEL {
        return Err("Only the editor window can switch".into());
    }
    let host = app.state::<Host>();
    let mut entries = lock(&host.windows);
    entries.retain(|e| e.label != label);
    entries.push(Entry {
        label: label.to_string(),
        machine: machine.to_string(),
        ws: ws.map(str::to_string),
        booted: false,
    });
    Ok(())
}

/// `window_boot`: the target of the window `label`, which now counts as booted.
pub fn boot(app: &AppHandle, label: &str) -> Result<Boot, String> {
    let host = app.state::<Host>();
    let mut entries = lock(&host.windows);
    let Some(entry) = entries.iter_mut().rev().find(|e| e.label == label) else {
        return Err("This window has nothing to show".into());
    };
    entry.booted = true;
    Ok(Boot {
        machine_id: entry.machine.clone(),
        ws: entry.ws.clone(),
        device: host.pc_name().to_string(),
        title_bar: TITLE_BAR,
        os: OS,
    })
}

/// Shows `machine` / `ws` in the editor window: focuses it when it already shows that, asks it to
/// switch when it shows something else, or opens it.
pub fn open(app: &AppHandle, machine: &str, ws: Option<&str>) -> Result<(), String> {
    open_with(app, machine, ws, true)
}

/// `open`; a new window takes the focus only when `take_focus` (a quiet start after "Update by
/// itself" opens it behind the app the user works in).
fn open_with(
    app: &AppHandle,
    machine: &str,
    ws: Option<&str>,
    take_focus: bool,
) -> Result<(), String> {
    let host = app.state::<Host>();
    prune(app, &mut lock(&host.windows));
    if let Some(window) = app.get_webview_window(MAIN_LABEL) {
        return switch(app, &window, machine, ws);
    }
    // The entry comes first: the new page asks `window_boot` for it.
    retarget(app, MAIN_LABEL, machine, ws)?;
    let url = WebviewUrl::App(WORKBENCH.into());
    let builder = WebviewWindowBuilder::new(app, MAIN_LABEL, url)
        .title("TermPocket")
        .inner_size(1280.0, 840.0)
        .min_inner_size(720.0, 480.0)
        .browser_accelerator_keys(false)
        // Windows: right-click paste in a terminal reads the clipboard without WebView2's question
        // (macOS: commands::clipboard_read).
        .enable_clipboard_access()
        .focused(take_focus)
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
    match builder.build() {
        Ok(window) => {
            if take_focus {
                focus(&window);
            }
            Ok(())
        }
        Err(e) => {
            // Two launches raced and the other one built the window first: it shows this target
            // (the entry above) unless that launch wrote its own after ours.
            let Some(window) = app.get_webview_window(MAIN_LABEL) else {
                lock(&host.windows).retain(|x| x.label != MAIN_LABEL);
                return Err(e.to_string());
            };
            switch(app, &window, machine, ws)
        }
    }
}

/// The open editor window should show `machine` / `ws`: focus it, after asking its page to
/// switch when it shows something else (a page still loading boots into it instead).
fn switch(
    app: &AppHandle,
    window: &WebviewWindow,
    machine: &str,
    ws: Option<&str>,
) -> Result<(), String> {
    if needs_switch(app, machine, ws) {
        let to = SwitchTo {
            machine_id: machine.to_string(),
            ws: ws.map(str::to_string),
        };
        app.emit_to(MAIN_LABEL, SWITCH_EVENT, to)
            .map_err(|e| e.to_string())?;
    }
    focus(window);
    Ok(())
}

/// Focuses the editor window as it is, or opens This PC's Welcome (an `open <folder>` that failed
/// leaves the window's folder alone).
pub fn show_or_welcome(app: &AppHandle) {
    match app.get_webview_window(MAIN_LABEL) {
        Some(window) => focus(&window),
        None => open_logged(app, LOCAL_ID, None),
    }
}

/// Shows `machine` / `ws` in the editor window (`open`) and logs why when that fails.
pub fn open_logged(app: &AppHandle, machine: &str, ws: Option<&str>) {
    open_logged_with(app, machine, ws, true);
}

fn open_logged_with(app: &AppHandle, machine: &str, ws: Option<&str>, take_focus: bool) {
    if let Err(e) = open_with(app, machine, ws, take_focus) {
        let host = app.state::<Host>();
        host.log(&format!("cannot open a window: {e}"));
    }
}

/// "Open TermPocket": focus the editor window; else reopen the last folder of This PC (only while
/// the engine owns this PC, so the folder's window can work); else This PC's Welcome.
pub fn open_any(app: &AppHandle) {
    open_any_with(app, true);
}

/// The start right after "Update by itself" (main.rs): the editor window that was open opens
/// again as `open_any` opens it, but without the focus, behind the app the user works in.
pub fn reopen_quietly(app: &AppHandle) {
    open_any_with(app, false);
}

fn open_any_with(app: &AppHandle, take_focus: bool) {
    let Some(host) = app.try_state::<Host>() else {
        return;
    };
    if let Some(window) = app.get_webview_window(MAIN_LABEL) {
        if take_focus {
            focus(&window);
        }
        return;
    }
    if host.mode() == HostMode::Legacy || host.services.is_none() {
        open_logged_with(app, LOCAL_ID, None, take_focus);
        return;
    }
    // Recent may name a folder on a slow or unplugged drive, and a user launch that starts the
    // host comes before `start_host` decides (Deciding): look the folder up and wait for that
    // decision off the main thread, then build the window on the main thread.
    let handle = app.clone();
    let spawned = thread::Builder::new()
        .name("open-last".into())
        .spawn(move || open_last(handle, take_focus));
    if let Err(e) = spawned {
        host.log(&format!("cannot look up the last folder: {e}"));
        open_logged_with(app, LOCAL_ID, None, take_focus);
    }
}

/// The folder of This PC every device mirrors (its focus, `workspace.focus`), else the newest
/// Recent one, when its root still exists, opened while the engine owns this PC; else Welcome.
fn open_last(app: AppHandle, take_focus: bool) {
    let host = app.state::<Host>();
    let services = host.services.as_ref();
    let last = services.and_then(|s| s.focused_workspace().or_else(|| s.last_workspace()));
    let usable = last.filter(|_| managed_after_start(&host));
    let ws = usable.map(|folder| folder.ws);
    let handle = app.clone();
    let show = move || open_logged_with(&handle, LOCAL_ID, ws.as_deref(), take_focus);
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

/// "Pair a device…": the front door's pairing page (QR code) in its own window.
pub fn open_pair(app: &AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window(PAIR_LABEL) {
        focus(&window);
        return Ok(());
    }
    // The front door's pairing page, or the legacy agent's while it owns this PC.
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
