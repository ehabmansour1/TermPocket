# TermPocket (desktop app)

**Status: M1 "One program" (unsigned test builds, version 0.2.0).**

TermPocket for Windows and macOS is **one program** with two jobs:

1. **It hosts TermPocket on this computer.** It starts at logon, sits in the tray (menu bar on
   macOS) and runs the TermPocket engine in the background: it keeps your terminals alive, serves the
   phone app, reaches you through your relay (for example `https://pc.example.com`) or Tailscale, and
   shows the **Pair a device** QR code. There is no separate agent to install, no PowerShell tray and
   no second autostart entry.
2. **It opens a VS Code-like editor window** (no TermPocket sidebar). In M1 that window has a
   Welcome page and a terminal panel; folders, the editor and Source Control arrive in M2.

Closing a window, or quitting the app, never ends a terminal. Reopen TermPocket and the same
terminals are still there, still running.

## What M1 includes

- **The engine inside the app.** The TermPocket agent (`agent/`) runs as a hidden child process on
  its own bundled Node.js runtime. It uses the same settings folder, pairing token, port (8765) and
  `relay.json` as before, so phones that are already paired keep working.
- **Tray / menu bar**: Open TermPocket, Restart to Update (x.y.z) (once an update is downloaded),
  Pair a device…, phone access status (relay / Tailscale), Start at login, Check for Updates…,
  Revert to previous agent (for 14 days after a move), Quit (terminals keep running) and Quit and
  end all terminals.
- **Start at login**: a per-user scheduled task on Windows, a LaunchAgent on macOS. At login the
  app starts in the background with no window (`TermPocket --background`).
- **Moving the old install in** (Windows): detection, a dry run that only writes a report, the move
  itself with a health check and automatic rollback, and a 14-day Revert. See
  [Moving from the old TermPocket install](#moving-from-the-old-termpocket-install).
- **Editor windows**: a Welcome page (New Terminal, This PC card with phone access, Pair a device…,
  the move card), a terminal panel that lists **every** live terminal on the PC, and "Open through
  a VS Code window" to use Source Control through a running VS Code until M2. Open Folder is shown
  but disabled until M2.
- **Other PCs**: saved PCs (`machines`) with their pairing tokens in the OS keychain (Windows
  Credential Manager, macOS Keychain), never in a file.

Not in M1: opening folders, the editor and Source Control without VS Code (M2), continuing on
another laptop (M3), Upload / Get (M4), terminals that survive a reboot (M5), and code signing.
Updates arrived later: see [Updates](#updates).

## Install

Download the installer from the newest `desktop-v*` release on GitHub, or from the **Artifacts**
section of a [Desktop workflow](../../.github/workflows/desktop.yml) run. Once installed, TermPocket
updates itself ([Updates](#updates)).

### Windows

1. Run `TermPocket_<version>_x64-setup.exe`. It installs for your user only (no admin prompt).
2. The build is not signed, so SmartScreen says "Windows protected your PC". Click **More info**,
   then **Run anyway**.
3. The app needs the WebView2 runtime, which Windows 10 and 11 normally have. If it is missing, the
   installer downloads it.

If the old TermPocket install is on the PC, read
[Moving from the old TermPocket install](#moving-from-the-old-termpocket-install) first. The safe
first step is `TermPocket migrate --dry-run`, which changes nothing. The old install shares the
app's Apps entry ("TermPocket"), but the installer never runs its uninstaller (that would end its
terminals): it installs into its own folder, `%LOCALAPPDATA%\TermPocket`, and the app moves the old
install in.

### macOS

1. Pick the disk image for your Mac: `..._aarch64.dmg` for Apple silicon (M1 and later), `..._x64.dmg`
   for Intel. (The app bundles a Node.js runtime, which is built per architecture, so there is no
   universal build for now.)
2. Open the `.dmg` and drag **TermPocket** to Applications.
3. The app is only ad-hoc signed. macOS 15 no longer lets you bypass Gatekeeper with right-click →
   Open, so clear the download quarantine flag once, in Terminal:

   ```sh
   xattr -dr com.apple.quarantine /Applications/TermPocket.app
   ```

   (Alternatively: try to open it, then **System Settings → Privacy & Security → Open Anyway**.)
4. macOS may ask once for permission to read saved tokens from the keychain, and again for folder
   access (Documents, Desktop) after each update, because ad-hoc signed builds have no stable
   identity.

On macOS a fresh install always starts with an empty settings folder; there is nothing to move.
Terminals on a Mac run in termpocket-ptyd, as on Windows. The screen, input, process, power and
clipboard features need the Windows helper, so a Mac answers them with "the windows helper is only
available on Windows" (`sys.info` works).

## Updates

TermPocket updates itself; an update never ends a terminal.

- **Checking.** 30 seconds after it starts, and then every 6 hours, TermPocket reads
  `latest.json` from the `desktop-updates` release of this repository
  (`https://github.com/ehabmansour1/TermPocket/releases/download/desktop-updates/latest.json`). Turn
  that off with **Check for updates automatically** (Welcome › This PC). **Check for Updates…** in
  the tray menu, or *TermPocket: Check for Updates...* in the command palette, checks at once (and
  says when you already have the latest version).
- **Downloading.** A newer version downloads in the background (to `<data>/updates/`). Its
  signature is checked against the public key built into the app (minisign; a package that is not
  signed with the project's key is refused).
- **Installing.** Nothing restarts on its own. When the download is done the tray menu shows
  **Restart to Update (x.y.z)**, and the editor window a **Restart to Update** item in the status bar
  and a notice (once per version). Click one of them (or *TermPocket: Restart to Update*) when it
  suits you. TermPocket then quits like **Quit (terminals keep running)**: open editors back up their
  unsaved changes, the engine stops, and the terminal host (`termpocket-ptyd`) keeps running. The
  new version starts, adopts the same terminals and reopens the editor window if it was open.
  - Windows: the installer runs in passive mode (a progress bar, no questions, `/P /UPDATE`) over
    the installed version; nothing is uninstalled first.
  - macOS: the new TermPocket.app replaces the old one in place, then the app restarts. As after any
    update of an ad-hoc signed app, macOS may ask again for keychain and folder access.
- **Installing a newer installer by hand** is an update too. On Windows, running a newer
  `TermPocket_<version>_x64-setup.exe` over an installed older version skips the "Already installed /
  Uninstall before installing" page and installs over it (settings, data and terminals stay; the
  installer hook is [`src-tauri/nsis/hooks.nsh`](src-tauri/nsis/hooks.nsh)). The page still appears for
  the same version (repair or uninstall) and for an older one (a downgrade). If TermPocket is running,
  the installer offers to close it; the terminals keep running. On macOS, dragging the new
  TermPocket to Applications and choosing **Replace** is the update.

How a release reaches installed apps: [Builds (CI)](#builds-ci).

## How phones connect

Exactly as before: the engine serves the phone app and its WebSocket on `127.0.0.1:8765`, and you
reach it from outside through one of:

- **Tailscale Serve**: `https://<pc>.<tailnet>.ts.net` (see the main [README](../../README.md#option-a--tailscale-recommended));
- **your own relay** ([docs/relay.md](../../docs/relay.md)), for example `https://pc.example.com`;
- the LAN, if you enabled it.

To pair a new phone, choose **Pair a device…** in the tray (or on the Welcome page). It opens the
engine's local pairing page with the QR code. Phones that were paired with the old install keep
working after the move: the token, the port and `relay.json` do not change.

## Moving from the old TermPocket install

<!-- BEGIN migration section (owned by migrate.rs; edit together with it) -->

Before the app, TermPocket ran as a Node.js agent that a scheduled task (or a Startup shortcut)
started at logon, plus a PowerShell tray monitor. On Windows the app detects that install and
offers to **move** it in, so that the app's engine takes over. On macOS there is nothing to move:
the app always starts fresh there.

The move changes **who runs TermPocket**, not your settings. The engine uses the same settings
folder, so the pairing token, the port and `relay.json` stay the same, and paired phones keep
working.

### 1. Dry run first

```
TermPocket migrate --dry-run
```

This writes `%LOCALAPPDATA%\TermPocketData\logs\migrate-report.txt` (and prints it) and changes
nothing: no task, process, shortcut or file is touched. The report lists what was found and what a
move would do:

- **Scheduled tasks** `TermPocket Agent` and `TermPocket Monitor`, and the older `VS Control Agent`
  and `VS Control Monitor`, with their command line and whether each is enabled. The tasks are read
  with `schtasks /Query /XML`.
- **Startup shortcuts** with the same names (`TermPocket Agent.lnk`, …), for installs that used
  them instead of tasks.
- **Launchers**: `%APPDATA%\TermPocket\termpocket-agent.vbs` and `termpocket-monitor.vbs` (or
  `%APPDATA%\VSControl\vscontrol-*.vbs`). They are kept.
- **Install folders**: a git checkout, or the release install in
  `%LOCALAPPDATA%\Programs\TermPocket`.
- **The processes a move stops**, in this order, with their pids: the monitor's `wscript.exe`
  launcher, the monitor (`powershell.exe … scripts\monitor-tray.ps1`), the agent's `wscript.exe`
  launcher (it restarts the agent 30 s after it exits, so it has to stop too), the agent's
  `cmd.exe` wrapper, and the agent itself (`node.exe … agent\src\index.js`).
- **The processes a move never touches**: the old **terminals host** (`node.exe …
  agent\src\ptyhost.js`) that keeps your terminals running, and any other `agent\src\index.js`
  that does not belong to the detected install (for example a second checkout you run by hand).

Processes are listed with `Get-CimInstance Win32_Process`. Only processes that belong to the
detected install count: the launchers above and their children, or a command line inside a
detected install folder. The app's own engine (under `TermPocketData\runtime`, or started with
`--managed`) is never listed.

### 2. The move

Choose **Move** on the Welcome page (or in the tray). The app:

1. records the current state of the old tasks in `%LOCALAPPDATA%\TermPocketData\migration.json`;
2. disables the old tasks (`schtasks /Change /TN <task> /DISABLE`) and moves the old Startup
   shortcuts to `%LOCALAPPDATA%\TermPocketData\migration-backup\`. Nothing is deleted;
3. asks the tray monitor to exit, then stops the processes from the report with
   `taskkill /F /PID <pid>`, only those, in that order, and checks once more that the old agent is
   gone. The terminals host is never stopped, so your terminals keep running;
4. waits up to 15 s until the agent's port (8765 unless `config.json` says otherwise) is free;
5. starts the engine and waits up to 60 s until it reports that it is ready.

If any step fails, the move is **rolled back**: the app stops the engine, re-enables the tasks that
were enabled, starts them again (`schtasks /Run`, or the `.vbs` launcher for a shortcut-only
install), puts the shortcuts back, and shows what went wrong. If the app is killed in the middle
of a move, the app rolls it back the same way the next time it starts (once five minutes have
passed since the move began).

A move never deletes tasks, registry entries, the Apps & features entry, the settings folder or
any install folder. Running it again after a successful move does nothing.

### 3. Revert (14 days)

For 14 days after a move, **Revert to previous agent** in the tray (or
`TermPocket migrate --revert` while the app is not running) goes back. The app stops its engine
and turns off its own start at login. It then re-enables the old tasks, starts them, and puts the
Startup shortcuts back. After a revert, or after **Not now** on the move card, the old agent stays
in charge and the app works as its client. You can still move later.

### 4. Cleanup after the revert window

Once the 14 days are over **and** the old terminals host has exited (for example after a reboot),
the app removes what the move left behind, the next time it starts:

- it deletes the old tasks (`schtasks /Delete /TN <task> /F`);
- it deletes `%LOCALAPPDATA%\Programs\TermPocket`, but **only** if that folder is the detected
  install and still holds the release install's files (`termpocket-install.json` and
  `agent\src\index.js`, and no `.git` folder). A git checkout is **never** deleted, and neither
  is any other folder;
- it never touches the registry, the Apps & features entry or the settings folder
  (`%APPDATA%\TermPocket`). Remove the old entry in **Settings → Apps** yourself if you like.

Every step of a move, a rollback, a revert and the cleanup is logged to
`%LOCALAPPDATA%\TermPocketData\logs\migrate.log`.

<!-- END migration section -->

## Command line

The same `TermPocket` program has a few modes, chosen before any window opens:

| Command | What it does |
|---|---|
| `TermPocket` | Opens a window. If TermPocket is already running, the running copy opens (or focuses) it; otherwise this copy becomes the host and opens a window. |
| `TermPocket --background` | Becomes the host with no window (used by Start at login). |
| `TermPocket open <folder>` | Shows that folder of this PC in the editor window (switching it in place). A relative folder is taken from the directory the command runs in. |
| `TermPocket migrate --dry-run` | Writes the move report and exits. Changes nothing. |
| `TermPocket migrate --revert` | Moves back to the old install and exits. |

## Where things live

| | Windows | macOS |
|---|---|---|
| Settings (`config.json` with the pairing token, `relay.json`, `devices.json`, saved PCs) | `%APPDATA%\TermPocket` (or the folder in `TERMPOCKET_HOME`) | `~/Library/Application Support/TermPocket` |
| Data: engine runtime copies, logs (`host.log`, `services.log` of the file services, `engine.log` with the engine's and the door's `[relay]` / `[sync]` lines), workspaces, move state, updates (`updates.json`, the downloaded update in `updates/`) | `%LOCALAPPDATA%\TermPocketData` (`runtime\`, `logs\`, `workspaces\`, `migration.json`) | `~/Library/Application Support/TermPocket/data` |
| The app | `%LOCALAPPDATA%\TermPocket` (installer default) | `/Applications/TermPocket.app` |

The settings folder is the one the old install used, so pairings carry over. The data folder is
outside the install folder, so uninstalling or repairing the app never deletes it. The app starts
the engine from a versioned copy, `<data>/runtime/engine-<version>/`, so an update never has to
replace a `node.exe` that is in use, and terminals keep running across updates.

## How it fits together

```
TermPocket(.exe)                       the host: tray, autostart, windows, engine supervisor
 ├─ file services (crates/tp-services, in-process, threads "tp-svc")
 ├─ the door (crates/tp-door, in-process, threads "tp-door"): the engine's services pipe, the relay
 │    client and the Upload/Get transport (M6)
 ├─ editor windows (WebView2 / WKWebView), each with its own WebSocket to ws://127.0.0.1:<port>/ws
 ├─ engine: <data>/runtime/engine-<ver>/node agent/src/index.js --managed   (TERMPOCKET_HOME = settings)
 └─ terminal host (termpocket-ptyd): its own process, outlives the engine and the app
```

The engine reports its state on stdout as JSON lines (`{"t":"ready", ...}`, `relay`, `tailscale`,
`pair`, `fatal`), writes its log to stderr, and exits when the app closes its stdin or sends
SIGTERM. It never stops the terminal host. See [PROTOCOL.md](../../PROTOCOL.md) §10.

From M6 the engine reaches the file services through the door, and delegates the relay to it: the
door connects to the relay (rustls, the webpki roots, no proxy environment variables), runs
Upload/Get and answers `relay.*` / `syncnet.*`, and the host writes the `relay` status itself
(PROTOCOL.md §10.19). `"nodeFallback": ["relay"]` in `config.json` keeps the relay in the engine,
for diagnosing the door. Quit stops the engine, then the door, then the file services. A panic in a
door task ends only that task, which is restarted; a panic anywhere else is logged to `engine.log`
and ends the app, as before.

`TermPocket engine --managed --home <config> --data <data> --engine-dir <dir> [--ptyd <exe>]
[--sync-key-file <path>] [--helper-dir <dir>]` (hidden, for CI and diagnostics) runs the same
services, door and engine without a tray or windows, prints the status lines on stdout and exits
when stdin closes (`scripts/smoke-engine.mjs --host`).

```
apps/desktop/
  ui/                       workbench.html / workbench.js: the editor window's entry (copied into dist/)
  scripts/
    stage-web.mjs           dist/ = web/ (with web/vendor) + ui/, minus the phone app's own files
    stage-resources.mjs     resources/engine/ = Node runtime + agent + production node_modules + web/
    engine-manifest.mjs     MANIFEST.sha256 of resources/engine/ (written and checked)
    smoke-engine.mjs        black-box test of the staged engine (CI), and of the built app's engine subcommand (--host)
  dist/                     the staged frontend (generated, git-ignored)
  resources/engine/         the bundled engine (generated, git-ignored), installed as engine/
  resources/helper/         the windows helper (winhelper.ps1 + winhelper.cs; README.txt on macOS), installed as helper/
  src-tauri/                the Rust app (Cargo workspace member): host, engine supervisor, tray,
                            autostart, migration, windows, Tauri commands; pure logic is in the
                            library part (src/lib.rs) with unit tests
```

The bundled engine (`resources/engine/`, see `scripts/stage-resources.mjs`):

```
node(.exe)          Node.js 24, the runtime CI builds with (per OS and architecture)
agent/              src/, monitor/, package.json, package-lock.json, production node_modules
                    (npm ci --omit=dev; monaco-editor and xterm only feed web/vendor and are left out)
web/                the phone app the engine serves, with web/vendor
VERSION             the app version
BUILD.json          Node version, platform, architecture, agent version
MANIFEST.sha256     "<sha256>  <path>" for every other file, sorted
```

The host copies it to `<data>/runtime/engine-<version>/` (copy to a temporary folder, then rename),
and skips the copy when one exists whose `MANIFEST.sha256` is identical.

### Commands the windows call

Pages call these with `window.__TAURI__.core.invoke(name, args)` (arguments in camelCase). Every
window gets `window.__TP_BOOT__ = {machineId, ws, device, titleBar, os, dynamic}` before its scripts run (`device` is
this PC's name, the one other devices see; `titleBar` is how the window is framed: `custom` on Windows,
where the window has no native frame and the page draws minimize / maximize / close in its own title
bar, `overlay` on macOS, where the traffic lights sit in that title bar, else `native`).

| Command | Arguments | Returns |
|---|---|---|
| `machines_list` | none | `[{id, name, url, lastUsed, local}]`; this PC is `id: "local"` |
| `machine_save` | `{machine: {id?, name, url, token?}}` | the machine |
| `machine_delete` | `{id}` | `null` (also removes the token) |
| `machine_connect` | `{id}` | `{wsUrl, token, name}` (the token stays in memory) |
| `host_status` | none | `{engine, port, machineId, relay, tailscale, pairUrl, migration}` |
| `window_open` | `{machineId, ws?}` | `null` (shows that place in the one editor window, `wb-main`: focuses it, switches it in place with a `tp-switch` event `{machineId, ws}`, or opens it) |
| `window_switch` | `{machineId, ws?}` | `null` (the calling window shows that place from its next page load; the page reloads itself next) |
| `window_boot` | none | `{machineId, ws, device, titleBar, os}` (asked once per page load; `__TP_BOOT__` is the fallback) |
| `pair_open` | none | `null` (opens the engine's loopback `/pair` page in its own window) |
| `pick_folder` | none | a path or `null` |
| `folder_open` | `{path}` | `{ws, name}` (opens that folder in the file services; the page then switches the window to it; this PC only) |
| `reveal` | `{ws, path}` | `null` (shows the file of that workspace in File Explorer / Finder) |
| `autostart_get` / `autostart_set` | none / `{enabled}` | `boolean` / `null` |
| `migration_run` / `migration_decline` / `migration_revert` | none | `{ok, detail}` / `null` / `{ok, detail}` |
| `app_quit` | `{endTerminals}` | `null` |
| `update_status` | none | `{state, current, version?, notes?, error?, checkedAt?, manual, auto}`; `state`: `idle`, `checking`, `downloading`, `ready`, `installing` or `error` |
| `update_check` | none | the `update_status` payload right after the check started (it goes on in the background) |
| `update_install` | none | `null` (Restart to Update: an error when no update is downloaded) |
| `update_auto_set` | `{enabled}` | the `update_status` payload |

Windows also receive a `host-status` event (the `host_status` payload) whenever it changes,
`tp-update` (the `update_status` payload) whenever the updater's state changes, and
`tp-before-quit` right before Quit, or Restart to Update, stops the engine (folder windows back up
their unsaved files).

## Builds (CI)

[`.github/workflows/desktop.yml`](../../.github/workflows/desktop.yml) runs on every push to `main`
or `desktop` and on pull requests that touch the app, the agent, the web app or the Rust
workspace. Each job builds natively on its own runner:

| Job | Runner | Artifact |
|---|---|---|
| Windows x64 | `windows-latest` | `termpocket-windows-x64`: NSIS installer, unsigned |
| macOS arm64 | `macos-latest` | `termpocket-macos-arm64`: disk image, ad-hoc signed |
| macOS x64 | `macos-15-intel` | `termpocket-macos-x64`: disk image, ad-hoc signed (allowed to fail) |

Steps: `cargo fmt --check`; stage `dist/` and `resources/engine/`; the **engine smoke test**
(`scripts/smoke-engine.mjs`: the engine is started twice in `--managed` mode with a temporary
settings folder; it must print its ready line, answer `/healthz`, accept the token on `/ws` with
the same `machineId`, list terminals, keep a terminal alive across its own restart, and exit on
stdin EOF and on SIGTERM); `clippy -D warnings`; the Rust unit tests; `tauri build`; and on Windows
`TermPocket migrate --dry-run` against a fabricated old install, which must write its report and
change nothing.

The smoke test's results are in each job's summary. Since M6b the bundle has no node-pty and no
Node terminal host (terminals live in termpocket-ptyd only), so there is no PTY gate any more; the
smoke test checks that neither is staged. The job also keeps the resolved `Cargo.lock` as an artifact.

**Update signing.** With the repository secrets `TAURI_SIGNING_PRIVATE_KEY` and
`TAURI_SIGNING_PRIVATE_KEY_PASSWORD` (the project's minisign key; its public half is
`plugins > updater > pubkey` in `tauri.conf.json`), the build step passes a config override
(`--config` with `{"bundle":{"createUpdaterArtifacts":true}}`) and `tauri build` also writes the
signed updater packages, which go into the same artifacts: `TermPocket_<version>_x64-setup.exe.sig`
on Windows, `macos/TermPocket.app.tar.gz` and its `.sig` on macOS (the disk image is then in
`dmg/`). `createUpdaterArtifacts` is not on in `tauri.conf.json` itself: Tauri fails a build that
has it on but no private key, and forks and pull requests from forks get no secrets. Local builds
are unsigned the same way; to sign one, set the two variables and pass the same override.

**Releases.** [`desktop-release.yml`](../../.github/workflows/desktop-release.yml) publishes a
`desktop-v*` tag from the Desktop run of its commit: `desktop-vX.Y.Z-preview` as a pre-release,
`desktop-vX.Y.Z` as a full release that becomes the repository's Latest (run it by hand to choose
pre-release / Latest for an existing tag). It uploads the installers and the update packages (the
Mac ones renamed `TermPocket_<version>_aarch64.app.tar.gz` / `_x64.app.tar.gz`), then writes
`latest.json` and uploads it to the rolling pre-release `desktop-updates` (see [Updates](#updates)).

## Trying an M1 build on your PC

1. Run `TermPocket migrate --dry-run` and read the report (`%LOCALAPPDATA%\TermPocketData\logs\migrate-report.txt`).
2. Install.
3. Check that your phone connects over the relay.
4. Check that your old terminals are listed in the terminal panel.
5. Quit and reopen: the terminals are still there.
6. Reboot: the app starts in the tray.
7. Revert, then move again.

## Local development

You need Node.js 24 (20 or later works for the scripts), Rust stable (`rustup`), and on Windows the
MSVC build tools and WebView2. On macOS you need the Xcode command line tools.

```sh
cd agent && npm ci                 # agent deps; also vendors xterm.js + Monaco into web/vendor
cd ../apps/desktop && npm install  # the Tauri CLI (no lockfile yet)
npm run icons                      # src-tauri/icons/ from docs/images/logo.svg (once)
npm run stage:all                  # dist/ (stage-web) and resources/engine/ (stage-resources)
npm run smoke                      # optional: the engine smoke test against resources/engine/
npm run dev                        # stage again, run the app
npm run build                      # stage again, release build + installer for this OS/arch
```

`stage-resources.mjs` bundles the Node binary that runs it (or `--node <file>` /
`TERMPOCKET_ENGINE_NODE`), so run it with the Node you want to ship, on the OS and architecture you
build for. `--no-install` copies `agent/node_modules` from your checkout instead of running
`npm ci` (offline). `cargo test --workspace` (from the repository root) needs the icons, `dist/` and
`resources/engine/`, because `tauri-build` checks them at compile time.

On a PC that runs the old TermPocket install, a development build detects it and offers to move it
in. Answer **Not now**, and never run `migrate` without `--dry-run` from a development build on the
PC you depend on.
