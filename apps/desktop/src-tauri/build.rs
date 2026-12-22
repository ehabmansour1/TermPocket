// The app's own commands are listed in an app manifest, so tauri-build generates an
// `allow-<command>` permission for each one: only a window whose capability grants it can call it
// (capabilities/default.json grants them to the main window only).
const COMMANDS: &[&str] = &[
    "hosts_list",
    "host_save",
    "host_delete",
    "host_token",
    "local_agent",
];

fn main() {
    let manifest = tauri_build::AppManifest::new().commands(COMMANDS);
    let attributes = tauri_build::Attributes::new().app_manifest(manifest);
    tauri_build::try_build(attributes).expect("failed to run tauri-build");
}
