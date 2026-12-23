// The app's own commands are listed in an app manifest, so tauri-build generates an
// `allow-<command>` permission for each one: only a window whose capability grants it can call it
// (capabilities/workbench.json grants them to the editor windows, `wb-*`, only).
const COMMANDS: &[&str] = &[
    "machines_list",
    "machine_save",
    "machine_delete",
    "machine_connect",
    "host_status",
    "window_open",
    "pair_open",
    "pick_folder",
    "folder_open",
    "reveal",
    "autostart_get",
    "autostart_set",
    "migration_run",
    "migration_decline",
    "migration_revert",
    "app_quit",
];

fn main() {
    let manifest = tauri_build::AppManifest::new().commands(COMMANDS);
    let attributes = tauri_build::Attributes::new().app_manifest(manifest);
    tauri_build::try_build(attributes).expect("failed to run tauri-build");
}
