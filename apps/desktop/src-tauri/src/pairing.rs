//! Pairing approval on this PC.
//!
//! A device that typed this PC's pairing code waits until the user allows it here. The front door
//! announces each request with a `pair.request` line (hoststatus.rs keeps them in the host
//! status); the host asks with a native Allow / Deny dialog, unless a This-PC editor window has the
//! focus (its in-window toast asks instead). The tray lists the waiting requests too. The answer
//! goes back to the front door as a `pair.decide` control line (`DoorControl::control`); the first
//! answer wins (a window's `pair.approve`, this dialog or the tray), and an unanswered request is
//! denied after 2 minutes.

use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use termpocket_desktop_core::hoststatus::{self, HostMode, HostStatus, PairRequest};

use crate::{lock, wins, Host};

const TITLE: &str = "TermPocket: pair a device";
const ALLOW: &str = "Allow";
const DENY: &str = "Deny";

/// New requests: remember the id; show the native dialog unless a This-PC editor window is focused
/// (its in-window toast answers). Ids no longer pending are forgotten.
pub fn on_status(app: &AppHandle, host: &Host, status: &HostStatus) {
    // The legacy agent has no pairing; a stopped or restarting front door has no requests.
    let active = status.engine == "running" && host.mode() != HostMode::Legacy;
    let mut fresh: Vec<PairRequest> = Vec::new();
    {
        let mut shown = lock(&host.pair_shown);
        let pending = &status.pair_requests;
        shown.retain(|req| pending.iter().any(|r| r.req == *req));
        if !active {
            return;
        }
        for request in pending {
            if shown.insert(request.req.clone()) {
                fresh.push(request.clone());
            }
        }
    }
    if fresh.is_empty() || wins::local_window_focused(app) {
        return;
    }
    for request in fresh {
        prompt(app, request);
    }
}

/// The Allow/Deny dialog (also from the tray item). Closing it denies.
pub fn prompt(app: &AppHandle, req: PairRequest) {
    let handle = app.clone();
    let id = req.req.clone();
    let buttons = MessageDialogButtons::OkCancelCustom(ALLOW.into(), DENY.into());
    app.dialog()
        .message(hoststatus::pair_prompt(&req))
        .title(TITLE)
        .kind(MessageDialogKind::Warning)
        .buttons(buttons)
        .show(move |allow| decide(&handle, &id, allow));
}

/// Sends the answer to the front door; logs it (or why it could not be sent) to host.log.
///
/// An answer given after the request ended is sent anyway (the front door ignores it) and logged,
/// so a late Allow is visible in host.log.
pub fn decide(app: &AppHandle, req: &str, allow: bool) {
    let Some(host) = app.try_state::<Host>() else {
        return;
    };
    let status = host.status();
    if !status.pair_requests.iter().any(|r| r.req == req) {
        host.log(&format!("pairing request {req} had already ended"));
    }
    let answer = if allow { "allow" } else { "deny" };
    let line = hoststatus::decide_line(req, allow);
    let text = match host.door.control(&line) {
        Ok(()) => format!("pairing request {req}: {answer} sent to the front door"),
        Err(e) => format!("pairing request {req}: could not send {answer}: {e}"),
    };
    host.log(&text);
}
