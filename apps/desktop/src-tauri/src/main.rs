// TermPocket Desktop: the TermPocket workbench (web/) in a native window, connected over WebSocket
// to any TermPocket agent. launcher.html picks the PC; see apps/desktop/README.md.

// No console window next to the app in release builds on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod commands;

use tauri::{AppHandle, Manager};

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(focus_main_window))
        .plugin(tauri_plugin_window_state::Builder::default().build())
        .manage(commands::HostStore::default())
        .invoke_handler(tauri::generate_handler![
            commands::hosts_list,
            commands::host_save,
            commands::host_delete,
            commands::host_token,
            commands::local_agent,
        ])
        .run(tauri::generate_context!())
        .expect("error while running TermPocket Desktop");
}

/// A second launch brings the running window forward instead of opening another instance.
fn focus_main_window(app: &AppHandle, _args: Vec<String>, _cwd: String) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}
