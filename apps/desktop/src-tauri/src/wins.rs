//! Windows: the editor windows (loading workbench.html) and the pairing window.
//!
//! Each editor window shows one machine and, optionally, one workspace `ws` (a folder). Opening a
//! folder opens a window of its own, or brings the window that shows it to the front: a folder is
//! never in two windows. The labels are `wb-main`, then `wb-2`, `wb-3`, … (winplan.rs; the
//! window-state plugin keeps the bounds of each label). A window can also show something else in
//! place: its page backs up its unsaved editors, retargets itself (`window_switch`) and reloads;
//! the host asks a window without a folder to do that with `tp-switch {machineId, ws}`. A page
//! asks `window_boot` for its target once per load; `window.__TP_BOOT__ = {machineId, ws, device,
//! titleBar, os, dynamic}` (set before its scripts run) is the fallback. The windows that are open
//! are kept in `<data>/open-windows.json`, and the next start opens them again. The pairing window
//! ("pair") loads the front door's loopback `/pair` page; no capability names it, so it can call
//! no command.
//!
//! Title bar (`titleBar`, like VS Code's single title row): on Windows the editor windows have no
//! native frame ("custom": the page draws minimize / maximize / close at the right end of its own
//! title bar, which is the drag region); on macOS the native title bar is transparent and its title
//! hidden ("overlay": the traffic lights sit in the page's title bar, which leaves room for them);
//! elsewhere the native title bar stays ("native"). The pairing window keeps its native frame.

use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use tauri::WindowEvent;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use termpocket_desktop_core::hoststatus::HostMode;
use termpocket_desktop_core::machines::{self, LOCAL_ID};
use termpocket_desktop_core::winplan::{self, Place};

use crate::{lock, Host};

/// Sent to an editor window: switch to `{machineId, ws}` (the page backs up, then reloads).
pub const SWITCH_EVENT: &str = "tp-switch";
const PAIR_LABEL: &str = "pair";
const WORKBENCH: &str = "workbench.html";
/// A user launch that starts the host waits this long for `start_host`'s decision before it
/// reopens the last folder (Welcome opens instead when the decision takes longer).
const DECIDE_WAIT: Duration = Duration::from_secs(5);
const DECIDE_POLL: Duration = Duration::from_millis(100);

/// How the editor windows' title bar is drawn (see the module docs); sent to the page in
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

/// An editor window and what it shows. The list has one entry per window, the last used one last.
pub struct Entry {
    label: String,
    machine: String,
    ws: Option<String>,
    /// The page that shows this target asked `window_boot`: until then nothing in the window
    /// counts as this computer's (a page that retargeted itself has not reloaded yet).
    booted: bool,
    /// Its page was asked to switch (`tp-switch`) and did not yet: nothing else is opened in it.
    asked: bool,
    /// The window exists (false: it is being built).
    built: bool,
    /// The user opened this place: its first page makes the folder the PC's focus, as a switch
    /// does (`window_boot` `reason`, told once).
    chosen: bool,
}

impl Entry {
    fn shows(&self, machine: &str, ws: Option<&str>) -> bool {
        self.machine == machine && self.ws.as_deref() == ws
    }

    fn set(&mut self, machine: &str, ws: Option<&str>) {
        self.machine = machine.to_string();
        self.ws = ws.map(str::to_string);
    }
}

/// An open editor window, for the pages (`window_list`).
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Listed {
    machine_id: String,
    ws: Option<String>,
    /// The window that asked.
    current: bool,
}

/// `tp-switch`'s payload.
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SwitchTo {
    /// The window that is meant: every window's page hears the event.
    label: String,
    machine_id: String,
    ws: Option<String>,
}

/// What a page of an editor window shows, and how (`window_boot`).
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Boot {
    machine_id: String,
    ws: Option<String>,
    /// This computer's name (what other devices see).
    device: String,
    title_bar: &'static str,
    os: &'static str,
    /// "user": the user opened this place in a new window (null: a start or a reload).
    reason: Option<&'static str>,
}

fn focus(window: &WebviewWindow) {
    let _ = window.unminimize();
    let _ = window.show();
    let _ = window.set_focus();
}

/// Forgets closed windows.
fn prune(app: &AppHandle, entries: &mut Vec<Entry>) {
    let open = |e: &Entry| !e.built || app.get_webview_window(&e.label).is_some();
    entries.retain(open);
}

/// The label of the last used editor window that `pick` takes.
fn find(app: &AppHandle, pick: impl Fn(&Entry) -> bool) -> Option<String> {
    let host = app.try_state::<Host>()?;
    let mut entries = lock(&host.windows);
    prune(app, &mut entries);
    let found = entries.iter().rev().find(|e| pick(e));
    found.map(|e| e.label.clone())
}

/// Whether an editor window is open.
pub fn any_open(app: &AppHandle) -> bool {
    find(app, |_| true).is_some()
}

/// Brings the editor window `label` to the front (one that is being built comes by itself).
fn focus_label(app: &AppHandle, label: &str) {
    if let Some(window) = app.get_webview_window(label) {
        focus(&window);
    }
}

/// The open editor windows (`window_list`), the last used one last.
pub fn list(app: &AppHandle, label: &str) -> Vec<Listed> {
    let host = app.state::<Host>();
    let mut entries = lock(&host.windows);
    prune(app, &mut entries);
    let listed = entries.iter().map(|e| Listed {
        machine_id: e.machine.clone(),
        ws: e.ws.clone(),
        current: e.label == label,
    });
    listed.collect()
}

/// Keeps the open windows for the next start (`open-windows.json`). Not while the app quits: its
/// windows close then, and they should come back. Not before the windows of the last time opened
/// again (`restore`) either: they would be forgotten.
fn save_open(host: &Host, entries: &[Entry]) {
    let exiting = host.exiting.load(Ordering::Relaxed);
    if exiting || !host.restored.load(Ordering::SeqCst) {
        return;
    }
    let places = entries.iter().map(|e| Place {
        label: e.label.clone(),
        machine_id: e.machine.clone(),
        ws: e.ws.clone(),
    });
    let places: Vec<Place> = places.collect();
    if let Err(e) = winplan::write(&host.paths.data_dir, &places) {
        host.log(&format!("cannot keep the open windows: {e}"));
    }
}

/// An editor window got the focus (it is the last used one now) or closed.
pub fn on_window_event(app: &AppHandle, label: &str, event: &WindowEvent) {
    let Some(host) = app.try_state::<Host>() else {
        return;
    };
    let mut entries = lock(&host.windows);
    match event {
        WindowEvent::Focused(true) => {
            let at = entries.iter().position(|e| e.label == label);
            if let Some(at) = at.filter(|at| at + 1 < entries.len()) {
                let entry = entries.remove(at);
                entries.push(entry);
                save_open(&host, &entries);
            }
        }
        WindowEvent::Destroyed => {
            let before = entries.len();
            entries.retain(|e| e.label != label || !e.built);
            if entries.len() != before {
                save_open(&host, &entries);
            }
        }
        _ => {}
    }
}

/// Whether a window of This PC has the focus (its in-window toast then answers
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
/// retargeted itself and has not reloaded yet. Unknown labels are not local.
pub fn is_local_window(app: &AppHandle, label: &str) -> bool {
    let Some(host) = app.try_state::<Host>() else {
        return false;
    };
    let entries = lock(&host.windows);
    let entry = entries.iter().find(|e| e.label == label);
    entry.is_some_and(|e| e.machine == LOCAL_ID && e.booted)
}

/// The boot script of an editor window: its first target (pages ask `window_boot` for the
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

/// The window `label` shows `machine` / `ws` from its next page load on (`window_switch`; the page
/// reloads itself next). Nothing counts as local until that page boots. False: another window
/// shows that folder already, so nothing changed.
pub fn retarget(
    app: &AppHandle,
    label: &str,
    machine: &str,
    ws: Option<&str>,
) -> Result<bool, String> {
    let host = app.state::<Host>();
    let mut entries = lock(&host.windows);
    prune(app, &mut entries);
    let other = |e: &Entry| e.label != label && e.shows(machine, ws);
    if ws.is_some() && entries.iter().any(other) {
        return Ok(false);
    }
    let Some(entry) = entries.iter_mut().find(|e| e.label == label) else {
        return Err("Only an editor window can switch".into());
    };
    entry.set(machine, ws);
    entry.booted = false;
    entry.asked = false;
    entry.chosen = false;
    Ok(true)
}

/// `window_boot`: the target of the window `label`, which now counts as booted.
pub fn boot(app: &AppHandle, label: &str) -> Result<Boot, String> {
    let host = app.state::<Host>();
    let mut entries = lock(&host.windows);
    let Some(entry) = entries.iter_mut().find(|e| e.label == label) else {
        return Err("This window has nothing to show".into());
    };
    entry.booted = true;
    entry.asked = false;
    let chosen = std::mem::take(&mut entry.chosen);
    let boot = Boot {
        machine_id: entry.machine.clone(),
        ws: entry.ws.clone(),
        device: host.pc_name().to_string(),
        title_bar: TITLE_BAR,
        os: OS,
        reason: chosen.then_some("user"),
    };
    save_open(&host, &entries);
    Ok(boot)
}

/// A page opens `machine` / `ws` (`window_open`): the window that shows it comes to the front,
/// else it gets a window of its own. `fresh`: always a new window (New Window).
pub fn open_window(
    app: &AppHandle,
    machine: &str,
    ws: Option<&str>,
    fresh: bool,
) -> Result<(), String> {
    if !fresh {
        if let Some(label) = find(app, |e| e.shows(machine, ws)) {
            focus_label(app, &label);
            return Ok(());
        }
    }
    create(app, New::chosen(machine, ws))
}

/// New Window: another window with This PC's Welcome.
pub fn open_new(app: &AppHandle) {
    restore(app);
    log_error(app, create(app, New::chosen(LOCAL_ID, None)));
}

/// The host opens `machine` / `ws` (`open <folder>`): the window that shows it comes to the front;
/// else a window of This PC without a folder shows it, in place; else it gets a new window.
fn open(app: &AppHandle, machine: &str, ws: Option<&str>) -> Result<(), String> {
    restore(app);
    if let Some(label) = find(app, |e| e.shows(machine, ws)) {
        focus_label(app, &label);
        return Ok(());
    }
    if let Some(label) = find(app, |e| e.built && !e.asked && e.shows(LOCAL_ID, None)) {
        return switch(app, &label, machine, ws);
    }
    create(app, New::chosen(machine, ws))
}

/// Whether the page of the window `label` must be asked (`tp-switch`) to show `machine` / `ws`. A
/// page that has not asked `window_boot` yet (still loading, maybe before its listener is up) is
/// retargeted instead: it boots into it.
fn needs_switch(app: &AppHandle, label: &str, machine: &str, ws: Option<&str>) -> bool {
    let host = app.state::<Host>();
    let mut entries = lock(&host.windows);
    let Some(entry) = entries.iter_mut().find(|e| e.label == label) else {
        return true;
    };
    if entry.booted {
        entry.asked = true;
        return true;
    }
    entry.set(machine, ws);
    entry.chosen = true;
    false
}

/// The window `label` should show `machine` / `ws`: asks its page to switch (one still loading
/// boots into it instead) and focuses it.
fn switch(app: &AppHandle, label: &str, machine: &str, ws: Option<&str>) -> Result<(), String> {
    if needs_switch(app, label, machine, ws) {
        let to = SwitchTo {
            label: label.to_string(),
            machine_id: machine.to_string(),
            ws: ws.map(str::to_string),
        };
        app.emit_to(label, SWITCH_EVENT, to)
            .map_err(|e| e.to_string())?;
    }
    focus_label(app, label);
    Ok(())
}

/// A new editor window.
struct New<'a> {
    machine: &'a str,
    ws: Option<&'a str>,
    /// The label it had before (a window that opens again), when that is free.
    label: Option<&'a str>,
    /// The user opened this place (`Entry::chosen`).
    chosen: bool,
    take_focus: bool,
}

impl<'a> New<'a> {
    /// A window the user opens now.
    fn chosen(machine: &'a str, ws: Option<&'a str>) -> New<'a> {
        New {
            machine,
            ws,
            label: None,
            chosen: true,
            take_focus: true,
        }
    }

    /// A window a start opens by itself.
    fn at_start(machine: &'a str, ws: Option<&'a str>, take_focus: bool) -> New<'a> {
        New {
            machine,
            ws,
            label: None,
            chosen: false,
            take_focus,
        }
    }
}

/// Takes a label for a new window and lists the window (its page asks `window_boot` for it, and a
/// second open of the same place finds it).
fn reserve(app: &AppHandle, host: &Host, new: &New) -> String {
    let mut entries = lock(&host.windows);
    prune(app, &mut entries);
    let taken = |label: &str| {
        let listed = entries.iter().any(|e| e.label == label);
        listed || app.get_webview_window(label).is_some()
    };
    let before = new.label.filter(|label| !taken(label));
    let label = before.map_or_else(|| winplan::free_label(taken), str::to_string);
    entries.push(Entry {
        label: label.clone(),
        machine: new.machine.to_string(),
        ws: new.ws.map(str::to_string),
        booted: false,
        asked: false,
        built: false,
        chosen: new.chosen,
    });
    label
}

/// Builds the editor window `new`; it takes the focus only when `take_focus` (a quiet start after
/// "Update by itself" opens it behind the app the user works in).
fn create(app: &AppHandle, new: New) -> Result<(), String> {
    let host = app.state::<Host>();
    let label = reserve(app, &host, &new);
    let url = WebviewUrl::App(WORKBENCH.into());
    let script = boot_script(new.machine, new.ws, host.pc_name());
    let builder = WebviewWindowBuilder::new(app, &label, url)
        .title("TermPocket")
        .inner_size(1280.0, 840.0)
        .min_inner_size(720.0, 480.0)
        .browser_accelerator_keys(false)
        // Windows: right-click paste in a terminal reads the clipboard without WebView2's question
        // (macOS: commands::clipboard_read).
        .enable_clipboard_access()
        .focused(new.take_focus)
        .initialization_script(script);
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
            {
                let mut entries = lock(&host.windows);
                if let Some(entry) = entries.iter_mut().find(|e| e.label == label) {
                    entry.built = true;
                }
            }
            if new.take_focus {
                focus(&window);
            }
            Ok(())
        }
        Err(e) => {
            lock(&host.windows).retain(|x| x.label != label);
            Err(e.to_string())
        }
    }
}

fn log_error(app: &AppHandle, result: Result<(), String>) {
    if let Err(e) = result {
        let host = app.state::<Host>();
        host.log(&format!("cannot open a window: {e}"));
    }
}

/// Focuses the last used editor window as it is, or opens This PC's Welcome (an `open <folder>`
/// that failed leaves the windows' folders alone).
pub fn show_or_welcome(app: &AppHandle) {
    restore(app);
    match find(app, |_| true) {
        Some(label) => focus_label(app, &label),
        None => open_logged(app, LOCAL_ID, None),
    }
}

/// Opens `machine` / `ws` (`open`) and logs why when that fails.
pub fn open_logged(app: &AppHandle, machine: &str, ws: Option<&str>) {
    log_error(app, open(app, machine, ws));
}

/// "Open TermPocket": focus the last used editor window; else open the windows that were open
/// last, or the last folder of This PC (only while the engine owns this PC, so the folder's window
/// can work); else This PC's Welcome.
pub fn open_any(app: &AppHandle) {
    open_any_with(app, true);
}

/// The start right after "Update by itself" (main.rs): the editor windows that were open open
/// again as `open_any` opens them, but without the focus, behind the app the user works in.
pub fn reopen_quietly(app: &AppHandle) {
    open_any_with(app, false);
}

/// Opens one window at a start (`open_any`).
fn open_at_start(app: &AppHandle, ws: Option<&str>, take_focus: bool) {
    log_error(app, create(app, New::at_start(LOCAL_ID, ws, take_focus)));
}

fn open_any_with(app: &AppHandle, take_focus: bool) {
    let Some(host) = app.try_state::<Host>() else {
        return;
    };
    restore(app);
    if let Some(label) = find(app, |_| true) {
        if take_focus {
            focus_label(app, &label);
        }
        return;
    }
    if host.mode() == HostMode::Legacy || host.services.is_none() {
        open_at_start(app, None, take_focus);
        return;
    }
    // Recent may name a folder on a slow or unplugged drive, and a user launch that starts the
    // host comes before `start_host` decides (Deciding): look the folder up and wait for that
    // decision off the main thread, then build the windows on the main thread.
    let handle = app.clone();
    let spawned = thread::Builder::new()
        .name("open-last".into())
        .spawn(move || open_last(handle, take_focus));
    if let Err(e) = spawned {
        host.log(&format!("cannot look up the last folder: {e}"));
        open_at_start(app, None, take_focus);
    }
}

/// The windows that were open last (`restore`); none: the folder of This PC every device mirrors
/// (its focus, `workspace.focus`), else the newest Recent one, when its root still exists. All of
/// it while the engine owns this PC; else Welcome.
fn open_last(app: AppHandle, take_focus: bool) {
    let host = app.state::<Host>();
    let managed = managed_after_start(&host);
    let mut ws = None;
    if managed && last_windows(&host).is_empty() {
        let services = host.services.as_ref();
        let last = services.and_then(|s| s.focused_workspace().or_else(|| s.last_workspace()));
        ws = last.map(|folder| folder.ws);
    }
    let handle = app.clone();
    let show = move || {
        restore(&handle);
        // Those, a second "Open TermPocket" meanwhile, or a folder that was opened.
        match find(&handle, |_| true) {
            Some(label) if take_focus => focus_label(&handle, &label),
            Some(_) => {}
            None => open_at_start(&handle, ws.as_deref(), take_focus),
        }
    };
    if let Err(e) = app.run_on_main_thread(show) {
        host.log(&format!("cannot open a window: {e}"));
    }
}

/// The windows that were open last, without those of a saved PC that was removed meanwhile.
fn last_windows(host: &Host) -> Vec<Place> {
    let machines = host.machines_file();
    let known = |p: &Place| {
        let id = p.machine_id.as_str();
        id == LOCAL_ID || matches!(machines::get(&machines, id), Ok(Some(_)))
    };
    let mut places = winplan::read(&host.paths.data_dir);
    places.retain(known);
    places
}

/// The engine owns this PC from now on. A window that opened before that (Welcome after a slow
/// start, or while the old agent was there) gets the windows that were open last behind it.
pub fn managed_now(app: &AppHandle) {
    if !any_open(app) {
        return;
    }
    let handle = app.clone();
    if let Err(e) = app.run_on_main_thread(move || restore(&handle)) {
        let host = app.state::<Host>();
        host.log(&format!("cannot open the last windows: {e}"));
    }
}

/// Opens the windows that were open last (`open-windows.json`), the last used one last, without
/// the focus: once per run, as soon as the engine owns this PC (their folders work only then).
fn restore(app: &AppHandle) {
    let Some(host) = app.try_state::<Host>() else {
        return;
    };
    if host.mode() != HostMode::Managed || host.services.is_none() {
        return;
    }
    if host.restored.load(Ordering::SeqCst) {
        return;
    }
    // Read before `restored`: from then on every window that boots writes the list.
    let places = last_windows(&host);
    if host.restored.swap(true, Ordering::SeqCst) {
        return;
    }
    let welcome = find(app, |e| e.shows(LOCAL_ID, None)).is_some();
    for place in places {
        let (machine, ws) = (place.machine_id.as_str(), place.ws.as_deref());
        // A folder is never in two windows; a Welcome that is there already is enough.
        let there = match ws {
            Some(_) => find(app, |e| e.shows(machine, ws)).is_some(),
            None => welcome && machine == LOCAL_ID,
        };
        if there {
            continue;
        }
        let mut new = New::at_start(machine, ws, false);
        new.label = Some(&place.label);
        log_error(app, create(app, new));
    }
    save_open(&host, &lock(&host.windows));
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
