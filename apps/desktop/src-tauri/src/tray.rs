//! The tray icon: the host's only UI while no window is open.
//!
//! Open TermPocket · Update to x.y.z… (once an update is downloaded: the update window) · Pair a
//! device… · the phone-access status line · the terminals line ("Terminals: 5 running · 2 to
//! restart") · one item per device waiting for pairing approval (click: Allow / Deny) · "Last
//! connected: LAPTOP-B via relay" · Start at login · Check for Updates… · Revert to previous agent
//! (only after a migration, within its revert window) · Quit (terminals keep running) · Quit and
//! end all terminals. The menu is rebuilt when what it shows changes.

use std::thread;

use tauri::menu::{CheckMenuItem, IsMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, Wry};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use termpocket_desktop_core::hoststatus::{self, DeviceSeen, HostStatus, PairRequest};
use termpocket_desktop_core::machines::now_ms;
use tp_services::PtyStatus;

use crate::updater::{self, TrayUpdate};
use crate::{lock, pairing, updatewin, wins, Host};

/// The tray icon's id (main.rs reads the icon by it for the tooltip).
pub(crate) const TRAY_ID: &str = "main";
const NO_KEY: Option<&str> = None;
/// Menu ids of the pairing requests: this prefix and the request id.
const PAIR_REQ: &str = "pair-req:";

const OPEN: &str = "Open TermPocket";
const NEW_WINDOW: &str = "New Window";
const PAIR: &str = "Pair a device…";
const GONE: &str = "That pairing request is no longer waiting.";
const LOGIN: &str = "Start at login";
const CHECK_UPDATES: &str = "Check for Updates…";
const REVERT: &str = "Revert to previous agent";
const QUIT: &str = "Quit (terminals keep running)";
const QUIT_ALL: &str = "Quit and end all terminals";
const END_ALL: &str = "End every terminal on this PC (including Claude sessions and the
terminals your phone uses) and quit TermPocket?";

/// What the menu shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Model {
    status: String,
    /// "Terminals: 5 running · 2 to restart" (none while there is no terminal host).
    terminals: Option<String>,
    pair: bool,
    /// Devices waiting for approval: (request id, menu label).
    requests: Vec<(String, String)>,
    /// "Last connected: LAPTOP-B via relay".
    last: Option<String>,
    autostart: bool,
    revert: bool,
    /// Update to x.y.z… / the Check for Updates… item (updater.rs).
    update: TrayUpdate,
}

impl Model {
    fn of(app: &AppHandle, host: &Host, status: &HostStatus) -> Model {
        let requests = status.pair_requests.iter().map(request_item);
        let pty = host.services.as_ref().map(|s| s.pty_status());
        Model {
            status: hoststatus::status_line(status),
            terminals: pty.as_ref().and_then(terminals_line),
            pair: matches!(status.engine.as_str(), "running" | "legacy"),
            requests: requests.collect(),
            last: status.last_device.as_ref().map(last_line),
            autostart: host.autostart_enabled(),
            revert: status.migration.can_revert(now_ms()),
            update: updater::tray_state(app),
        }
    }
}

/// The terminals line: running and dormant terminals in termpocket-ptyd, or the fallback.
fn terminals_line(pty: &PtyStatus) -> Option<String> {
    match pty.mode {
        "ptyd" if pty.dormant > 0 => {
            let (live, dormant) = (pty.live, pty.dormant);
            Some(format!("Terminals: {live} running · {dormant} to restart"))
        }
        "ptyd" => Some(format!("Terminals: {} running", pty.live)),
        "node" => Some("Terminals: basic mode (see log)".to_string()),
        _ => None,
    }
}

/// How a device reached this PC, for the menu.
fn route_name(via: &str) -> &'static str {
    match via {
        "relay" => "relay",
        "tailscale" => "Tailscale",
        "local" => "this PC",
        _ => "local network",
    }
}

/// A device's name in a menu label: a single `&` would mark a mnemonic, `&&` shows one `&`.
fn menu_name(name: &str) -> String {
    name.replace('&', "&&")
}

fn request_item(r: &PairRequest) -> (String, String) {
    let name = menu_name(&r.name);
    let label = format!("Pairing request: {name} ({})…", route_name(&r.via));
    (r.req.clone(), label)
}

fn last_line(d: &DeviceSeen) -> String {
    let name = menu_name(&d.name);
    format!("Last connected: {name} via {}", route_name(&d.via))
}

fn build_menu(app: &AppHandle, model: &Model) -> tauri::Result<Menu<Wry>> {
    let open = MenuItem::with_id(app, "open", OPEN, true, NO_KEY)?;
    let new_window = MenuItem::with_id(app, "new-window", NEW_WINDOW, true, NO_KEY)?;
    let pair = MenuItem::with_id(app, "pair", PAIR, model.pair, NO_KEY)?;
    let status = MenuItem::with_id(app, "status", &model.status, false, NO_KEY)?;
    let mut requests: Vec<MenuItem<Wry>> = Vec::new();
    for (req, label) in &model.requests {
        let id = format!("{PAIR_REQ}{req}");
        requests.push(MenuItem::with_id(app, id, label, true, NO_KEY)?);
    }
    let mut terminals = None;
    if let Some(text) = &model.terminals {
        terminals = Some(MenuItem::with_id(app, "terminals", text, false, NO_KEY)?);
    }
    let mut last = None;
    if let Some(text) = &model.last {
        last = Some(MenuItem::with_id(app, "last", text, false, NO_KEY)?);
    }
    let login = CheckMenuItem::with_id(app, "autostart", LOGIN, true, model.autostart, NO_KEY)?;
    let mut restart = None;
    if let Some(version) = &model.update.ready {
        let label = format!("Update to {version}…");
        restart = Some(MenuItem::with_id(
            app,
            "update-install",
            label,
            true,
            NO_KEY,
        )?);
    }
    // While a check, download or install runs: its state, greyed out.
    let check_text = model.update.busy.unwrap_or(CHECK_UPDATES);
    let can_check = model.update.busy.is_none();
    let check = MenuItem::with_id(app, "update-check", check_text, can_check, NO_KEY)?;
    let revert = MenuItem::with_id(app, "revert", REVERT, true, NO_KEY)?;
    let quit = MenuItem::with_id(app, "quit", QUIT, true, NO_KEY)?;
    let quit_all = MenuItem::with_id(app, "quit-all", QUIT_ALL, true, NO_KEY)?;
    let line1 = PredefinedMenuItem::separator(app)?;
    let line2 = PredefinedMenuItem::separator(app)?;
    let line3 = PredefinedMenuItem::separator(app)?;
    let head: [&dyn IsMenuItem<Wry>; 5] = [&open, &new_window, &pair, &line1, &status];
    let tail: [&dyn IsMenuItem<Wry>; 2] = [&quit, &quit_all];
    let mut items = head.to_vec();
    if let Some(item) = &restart {
        // Right below Open TermPocket.
        items.insert(1, item);
    }
    if let Some(item) = &terminals {
        items.push(item);
    }
    for item in &requests {
        items.push(item);
    }
    if let Some(item) = &last {
        items.push(item);
    }
    items.push(&login);
    items.push(&check);
    items.push(&line2);
    if model.revert {
        items.push(&revert);
        items.push(&line3);
    }
    items.extend(tail);
    Menu::with_items(app, &items)
}

/// Adds the tray icon.
pub fn create(app: &AppHandle) -> tauri::Result<()> {
    let host = app.state::<Host>();
    let model = Model::of(app, &host, &host.status());
    let menu = build_menu(app, &model)?;
    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .tooltip("TermPocket")
        .menu(&menu)
        .show_menu_on_left_click(cfg!(target_os = "macos"))
        .on_menu_event(on_menu)
        .on_tray_icon_event(on_icon);
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    *lock(&host.tray_model) = Some(model);
    Ok(())
}

/// Shows the new status. No lock is held while the menu is built (that may wait for the main
/// thread).
pub fn refresh(app: &AppHandle, host: &Host, status: &HostStatus) {
    let model = Model::of(app, host, status);
    {
        let mut last = lock(&host.tray_model);
        if last.as_ref() == Some(&model) {
            return;
        }
        *last = Some(model.clone());
    }
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        return;
    };
    let Ok(menu) = build_menu(app, &model) else {
        return;
    };
    let _ = tray.set_menu(Some(menu));
    // handoff: N2 begin
    // The status line and, while handoff is on, the safe line (main.rs refreshes it every 30 s).
    let tip = crate::tray_tooltip(host, &model.status);
    let _ = tray.set_tooltip(Some(tip));
    // handoff: N2 end
}

/// Windows: a left click opens a window (the menu is on the right button). macOS: a click shows
/// the menu only.
fn on_icon(tray: &TrayIcon, event: TrayIconEvent) {
    if !cfg!(target_os = "macos") && is_left_click(&event) {
        wins::open_any(tray.app_handle());
    }
}

fn is_left_click(event: &TrayIconEvent) -> bool {
    let TrayIconEvent::Click { button, .. } = event else {
        return false;
    };
    let TrayIconEvent::Click { button_state, .. } = event else {
        return false;
    };
    let up = matches!(button_state, MouseButtonState::Up);
    *button == MouseButton::Left && up
}

fn on_menu(app: &AppHandle, event: MenuEvent) {
    let id = event.id().0.as_str();
    if let Some(req) = id.strip_prefix(PAIR_REQ) {
        answer_request(app, req);
        return;
    }
    match id {
        "open" => wins::open_any(app),
        "new-window" => wins::open_new(app),
        "pair" => pair(app),
        "autostart" => toggle_autostart(app),
        "update-check" => updater::check_in_background(app, updater::Origin::Tray),
        "update-install" => updatewin::open(app, true),
        "revert" => in_background(app, revert),
        "quit" => in_background(app, quit),
        "quit-all" => confirm_quit_all(app),
        _ => {}
    }
}

/// Long actions (stopping the front door, schtasks) run off the main thread.
fn in_background(app: &AppHandle, job: impl FnOnce(&AppHandle) + Send + 'static) {
    let app = app.clone();
    let spawned = thread::Builder::new()
        .name("tray-action".into())
        .spawn(move || job(&app));
    if let Err(e) = spawned {
        eprintln!("TermPocket: tray action failed: {e}");
    }
}

fn tell(app: &AppHandle, text: String, kind: MessageDialogKind) {
    app.dialog()
        .message(text)
        .title("TermPocket")
        .kind(kind)
        .show(|_| {});
}

/// A pairing request's menu item: the Allow / Deny dialog for it, if it is still waiting.
fn answer_request(app: &AppHandle, req: &str) {
    let host = app.state::<Host>();
    let waiting = host.status().pair_requests;
    match waiting.into_iter().find(|r| r.req == req) {
        Some(request) => pairing::prompt(app, request),
        None => tell(app, GONE.into(), MessageDialogKind::Info),
    }
}

fn pair(app: &AppHandle) {
    if let Err(e) = wins::open_pair(app) {
        tell(app, e, MessageDialogKind::Info);
    }
}

fn toggle_autostart(app: &AppHandle) {
    let host = app.state::<Host>();
    let enabled = !host.autostart_enabled();
    // The check mark flipped itself: redraw the menu from the real state afterwards.
    *lock(&host.tray_model) = None;
    in_background(app, move |app| {
        if let Err(e) = crate::set_autostart(app, enabled) {
            let message = format!("Start at login: {e}");
            tell(app, message, MessageDialogKind::Error);
        }
    });
}

fn revert(app: &AppHandle) {
    match crate::run_revert(app) {
        Ok(detail) => tell(app, detail, MessageDialogKind::Info),
        Err(e) => {
            let message = format!("Revert failed: {e}");
            tell(app, message, MessageDialogKind::Error);
        }
    }
}

fn quit(app: &AppHandle) {
    if let Err(e) = crate::quit(app, false) {
        tell(app, e, MessageDialogKind::Error);
    }
}

fn quit_all(app: &AppHandle) {
    if let Err(e) = crate::quit(app, true) {
        tell(app, e, MessageDialogKind::Error);
    }
}

fn confirm_quit_all(app: &AppHandle) {
    let handle = app.clone();
    app.dialog()
        .message(END_ALL)
        .title(QUIT_ALL)
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancel)
        .show(move |ok| {
            if ok {
                in_background(&handle, quit_all);
            }
        });
}
