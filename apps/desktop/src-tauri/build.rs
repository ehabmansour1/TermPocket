// The app's own commands are listed in an app manifest, so tauri-build generates an
// `allow-<command>` permission for each one: only a window whose capability grants it can call it
// (capabilities/workbench.json grants them to the editor windows, `wb-*`, only;
// capabilities/update.json grants the update window, `update`, its few).
const COMMANDS: &[&str] = &[
    "machines_list",
    "machine_save",
    "machine_delete",
    "machine_connect",
    "host_status",
    "window_open",
    "window_switch",
    "window_list",
    "window_boot",
    "pair_open",
    "pick_folder",
    "folder_open",
    "reveal",
    "clipboard_read",
    "autostart_get",
    "autostart_set",
    "migration_run",
    "migration_decline",
    "migration_revert",
    "app_quit",
    "sync_key_status",
    "sync_key_create",
    "sync_key_code",
    "sync_key_set",
    "sync_key_rotate",
    "sync_key_forget",
    "update_status",
    "update_check",
    "update_install",
    "update_auto_set",
    "update_window_open",
    "update_self_set",
    "update_activity",
    "update_backed_up",
];

fn main() {
    let manifest = tauri_build::AppManifest::new().commands(COMMANDS);
    let attributes = tauri_build::Attributes::new().app_manifest(manifest);
    tauri_build::try_build(attributes).expect("failed to run tauri-build");
}
