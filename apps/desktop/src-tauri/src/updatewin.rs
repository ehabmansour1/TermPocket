//! The update window ("TermPocket update", ui/update.html): which version is ready, what is new in
//! it, [Update now] / [Later] and "Update by itself from now on". Small (440 x 320), not
//! resizable, centred; the window-state plugin leaves it out (main.rs). Its capability
//! (capabilities/update.json) lets it read the updater's state, check, install, save "Update by
//! itself", report activity and close itself, nothing else.

use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};

use crate::Host;

/// The update window's label (capabilities/update.json).
pub const LABEL: &str = "update";
const PAGE: &str = "update.html";
const TITLE: &str = "TermPocket update";

fn log(app: &AppHandle, line: &str) {
    if let Some(host) = app.try_state::<Host>() {
        host.log(line);
    }
}

/// Opens (or shows and focuses) the update window. Callable from any thread: the window is built
/// on the main thread (`app.run_on_main_thread`). Errors are logged, never shown.
pub fn open(app: &AppHandle, focus: bool) {
    let handle = app.clone();
    if let Err(e) = app.run_on_main_thread(move || show(&handle, focus)) {
        log(app, &format!("update: cannot open the update window: {e}"));
    }
}

/// On the main thread: the open window comes to the front (focused only when `focus`), or a new
/// one opens.
fn show(app: &AppHandle, focus: bool) {
    if let Some(window) = app.get_webview_window(LABEL) {
        let _ = window.unminimize();
        let _ = window.show();
        if focus {
            let _ = window.set_focus();
        }
        return;
    }
    let built = WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App(PAGE.into()))
        .title(TITLE)
        .inner_size(440.0, 320.0)
        .resizable(false)
        .maximizable(false)
        .minimizable(true)
        .center()
        .focused(focus)
        .build();
    if let Err(e) = built {
        log(app, &format!("update: cannot open the update window: {e}"));
    }
}
