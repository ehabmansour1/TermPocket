# TermPocket (desktop app)

**Version 2.0.0.** Builds are not signed by Microsoft or notarized by Apple (see [Install](#install)).

TermPocket for Windows and macOS is **one program** with two jobs:

1. **It hosts TermPocket on this computer.** It starts at logon, sits in the tray (menu bar on
   macOS) and runs TermPocket's server (the "front door", built into the app) in the background: it
   keeps your terminals alive, serves the phone app, reaches you through your relay (for example
   `https://pc.example.com`) or Tailscale, and shows the **Pair a device** QR code. There is no
   separate agent to install, no PowerShell tray and no second autostart entry.
2. **It opens a VS Code-like editor window** (no TermPocket sidebar). It has the Explorer, the
   Monaco editor, Source Control with Graph, Search, the terminal panel and a Welcome page.

Closing a window, or quitting the app, never ends a terminal. Reopen TermPocket and the same
terminals are still there, still running.

## What the app does

- **Tray / menu bar**: Open TermPocket, Update to x.y.z… (once an update is downloaded),
  Pair a device…, phone access status (relay / Tailscale), Start at login, Check for Updates…,
  Revert to previous agent (for 14 days after a move), Quit (terminals keep running) and Quit and
  end all terminals.
- **Start at login**: a per-user scheduled task on Windows, a LaunchAgent on macOS. At login the
  app starts in the background with no window (`TermPocket --background`).
- **Moving the old install in** (Windows): detection, a dry run that only writes a report, the move
  itself with a health check and automatic rollback, and a 14-day Revert. See
  [Moving from the old TermPocket install](#moving-from-the-old-termpocket-install).
- **The editor window**: a Welcome page (Open Folder, Clone, New Repository, New Terminal, This PC
  card with phone access, Pair a device…, the move card) and a terminal panel that lists **every**
  live terminal on the PC.
- **Other PCs**: saved PCs (`machines`) with their pairing tokens in the OS keychain (Windows
  Credential Manager, macOS Keychain), never in a file.

## Install

Download the installer from the [latest release](https://github.com/ehabmansour1/TermPocket/releases/latest)
(or from the **Artifacts** of a [Desktop workflow](../../.github/workflows/desktop.yml) run). Once
installed, TermPocket updates itself ([Updates](#updates)).

### Windows

1. Run `TermPocket_<version>_x64-setup.exe`. It installs for your user only (no admin prompt).
2. The build is not signed, so SmartScreen says "Windows protected your PC". Click **More info**,
   then **Run anyway**.
3. The app needs the WebView2 runtime, which Windows 10 and 11 normally have. If it is missing, the
   installer downloads it.

If the old TermPocket install is on the PC, read
[Moving from the old TermPocket install](#moving-from-the-old-termpocket-install) first. The safe
first step is `TermPocket migrate --dry-run`, which changes nothing (on Windows `TermPocket` is not on
PATH: run `& "$env:LOCALAPPDATA\TermPocket\TermPocket.exe" migrate --dry-run` in PowerShell). The
old install shares the app's Apps entry ("TermPocket"), but the installer never runs its uninstaller
(that would end its terminals): it installs into its own folder, `%LOCALAPPDATA%\TermPocket`, and the
app moves the old install in.

### macOS

1. Pick the disk image for your Mac: `..._aarch64.dmg` for Apple silicon (M1 and later), `..._x64.dmg`
   for Intel. (The app bundles no Node.js, so a universal build would be possible; for now there is
   one per architecture.)
2. Open the `.dmg` and drag **TermPocket** to Applications.
3. The app is only ad-hoc signed (not notarized by Apple). The first time, macOS says *"Apple could
   not verify “TermPocket” is free of malware…"*. macOS 15 no longer lets you bypass Gatekeeper with
   right-click → Open: click **Done**, then **System Settings → Privacy & Security → Open Anyway**.
   (macOS 14 and older: right-click the app → **Open** → **Open**.) Or clear the download quarantine
   flag once, in Terminal (this also fixes *"TermPocket is damaged"*):

   ```sh
   xattr -cr /Applications/TermPocket.app
   ```
4. macOS may ask once for permission to read saved tokens from the keychain, and again for folder
   access (Documents, Desktop) after each update, because ad-hoc signed builds have no stable
   identity.

On macOS a fresh install always starts with an empty settings folder; there is nothing to move.
Terminals on a Mac run in termpocket-ptyd, as on Windows. The screen, input, process, power and
clipboard features need the Windows helper, so a Mac answers them with "the windows helper is only
available on Windows" (`sys.info` works).

## Updates

TermPocket updates itself; an update never ends a terminal.

- **Checking.** 30 seconds after it starts, and then every 6 hours, TermPocket asks two places:
  - **Your relay**, when this computer has a `relay.json` with a `wss://` url: `GET <its https
    origin>/updates/v1/{{target}}/{{arch}}/{{current_version}}` with `Authorization: Bearer <relay
    key>` (relay 1.5 keeps a copy of the newest version: [docs/relay.md › Updates through your
    server](../../docs/relay.md#updates-through-your-server-relay-15-termpocket-24); an older relay
    answers 404, which counts as "no update there").
  - **GitHub**: `latest.json` from the `desktop-updates` release of this repository
    (`https://github.com/ehabmansour1/TermPocket/releases/download/desktop-updates/latest.json`,
    `plugins > updater > endpoints` in `tauri.conf.json`), with no key.

  It takes the newer version (the relay on a tie). These are two separate updaters, so the relay key
  never goes to GitHub, and the relay's download address is moved onto `relay.json`'s origin
  (PROTOCOL.md §10.20). Turn the checks off with **Check for updates automatically** (Welcome › This
  PC). **Check for Updates…** in the tray menu, or *TermPocket: Check for Updates...* in the command
  palette, checks at once (and says when you already have the latest version).
- **The push.** When the relay has a new version complete, it sends `{t:"update",version}` on the
  control socket (also right after every connect); the front door turns it into the managed line
  `{"t":"update","version"}` and the updater checks 5–30 s later, when automatic checks are on and that
  version is newer, not downloaded yet, and did not start a check in the last 30 minutes.
- **Downloading.** A newer version downloads in the background (to `<data>/updates/`), from the relay
  when it has that version (else, or when that download fails, from GitHub). Its signature is checked
  against the public key built into the app (minisign; a package that is not signed with the project's
  key, or whose signed version is not the announced one, is refused).
- **The update window.** When the download is done, the window `update` (`ui/update.html`, 440×320,
  not resizable) shows "TermPocket x.y.z is ready.", the version you have, **What's new** (the release
  notes of `latest.json`, shown as text) and **Update now** / **Later**. It opens by itself once per
  version, without the focus, and only when no editor window is open; with an editor window open, the
  editor shows a notice (once per version) instead. The tray item **Update to x.y.z…**, the status bar
  item **Update to x.y.z** and *TermPocket: Update TermPocket...* in the command palette open it.
- **Installing.** **Update now** (or "Update by itself", below) quits TermPocket like **Quit
  (terminals keep running)**: open editors back up their unsaved changes, the front door stops, and the
  terminal host (`termpocket-ptyd`) keeps running. The new version starts, adopts the same terminals and
  reopens the editor windows that were open.
  - Windows: the installer runs quietly over the installed version (`installMode` `quiet`:
    `/S /UPDATE /R /ARGS <the old arguments>`): no window, no questions, nothing is uninstalled first
    (`/UPDATE`), and the installer starts the new TermPocket with the same arguments (`/R`). The install
    is per user, so there is no UAC prompt. If the install fails, `.onInstFailed` in
    [`src-tauri/nsis/hooks.nsh`](src-tauri/nsis/hooks.nsh) starts the installed TermPocket again (the
    updater had already quit it).
  - macOS: the new TermPocket.app replaces the old one in place, then the app restarts. As after any
    update of an ad-hoc signed app, macOS may ask again for keychain and folder access.
- **Update by itself from now on** (the box in the update window, off by default): a downloaded version
  installs on its own when no key or pointer was pressed in any TermPocket window for 2 minutes (the
  pages report presses at most every 15 s), never while a move from the 1.x agent runs. At a login
  start there is no input, so it installs once it is downloaded and 2 minutes have passed since the
  start. The window is then not shown. Right before it installs, the host asks each editor window
  (event `tp-update-backup` with a round number) to back up its unsaved editors; the page answers
  `update_backed_up {id, ok}`. When one says no (an editor of a computer that cannot be reached) or
  does not answer within 8 s, nothing installs on this tick (`host.log`: "update: x.y.z waits: an
  editor window has unsaved changes that could not be backed up", once per version). The start that
  follows (an automatic `update-attempt.json` less than 5 minutes old) is quiet: no window opens by
  itself whatever the old arguments were, and the editor windows that were open open again without the
  focus.
- **Files** in the data folder: `updates.json` `{"auto": true, "install": false, "shown": "x.y.z",
  "failed": "x.y.z"}` (all optional; unknown keys are kept): `auto` = **Check for updates
  automatically**, `install` = **Update by itself from now on**, `shown` = the version whose window
  opened by itself, `failed` = a version that did not install (it is not installed by itself again; the
  user can still click **Update now**). `update-attempt.json` `{version, from, at, auto}` is written
  right before an install and read at the next start: still on `from` means the install failed
  (TermPocket then says "TermPocket x.y.z did not install. You still have …"); `updates/` (the downloaded
  package) is removed at every start.
- **Installing a newer installer by hand** is an update too. On Windows, running a newer
  `TermPocket_<version>_x64-setup.exe` over an installed older version skips the "Already installed /
  Uninstall before installing" page and installs over it (settings, data and terminals stay; the
  installer hook is [`src-tauri/nsis/hooks.nsh`](src-tauri/nsis/hooks.nsh)). The page still appears for
  the same version (repair or uninstall) and for an older one (a downgrade). If TermPocket is running,
  the installer offers to close it; the terminals keep running. On macOS, dragging the new
  TermPocket to Applications and choosing **Replace** is the update.

How a release reaches installed apps: [Builds (CI)](#builds-ci).

## How phones connect

Exactly as before: the app's front door serves the phone app and its WebSocket on `127.0.0.1:8765`,
and you reach it from outside through one of:

- **Tailscale Serve**: `https://<pc>.<tailnet>.ts.net` (see the main [README](../../README.md#option-a--tailscale-recommended));
- **your own relay** ([docs/relay.md](../../docs/relay.md)), for example `https://pc.example.com`;
- the LAN, if you enabled it.

To pair a new phone, choose **Pair a device…** in the tray (or on the Welcome page). It opens the
local pairing page with the QR code. Phones that were paired with the old install keep
working after the move: the token, the port and `relay.json` do not change.

## Moving from the old TermPocket install

<!-- BEGIN migration section (owned by migrate.rs; edit together with it) -->

Before the app, TermPocket ran as a Node.js agent that a scheduled task (or a Startup shortcut)
started at logon, plus a PowerShell tray monitor. On Windows the app detects that install and
offers to **move** it in, so that the app's front door takes over. On macOS there is nothing to move:
the app always starts fresh there.

The move changes **who runs TermPocket**, not your settings. The app uses the same settings
folder, so the pairing token, the port and `relay.json` stay the same, and paired phones keep
working.

### 1. Dry run first

```
TermPocket migrate --dry-run
```

On Windows `TermPocket` is not on PATH. In PowerShell run:

```powershell
& "$env:LOCALAPPDATA\TermPocket\TermPocket.exe" migrate --dry-run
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
detected install folder. The app itself, and the Node engine of an older app (under
`TermPocketData\runtime`, or started with `--managed`), are never listed.

### 2. The move

Choose **Move** on the Welcome page (or in the tray). The app:

1. records the current state of the old tasks in `%LOCALAPPDATA%\TermPocketData\migration.json`;
2. disables the old tasks (`schtasks /Change /TN <task> /DISABLE`) and moves the old Startup
   shortcuts to `%LOCALAPPDATA%\TermPocketData\migration-backup\`. Nothing is deleted;
3. asks the tray monitor to exit, then stops the processes from the report with
   `taskkill /F /PID <pid>`, only those, in that order, and checks once more that the old agent is
   gone. The terminals host is never stopped, so your terminals keep running;
4. waits up to 15 s until the agent's port (8765 unless `config.json` says otherwise) is free;
5. starts its front door and waits up to 60 s until it reports that it is ready (listening on the
   port).

If any step fails, the move is **rolled back**: the app stops its front door, re-enables the tasks that
were enabled, starts them again (`schtasks /Run`, or the `.vbs` launcher for a shortcut-only
install), puts the shortcuts back, and shows what went wrong. If the app is killed in the middle
of a move, the app rolls it back the same way the next time it starts (once five minutes have
passed since the move began).

A move never deletes tasks, registry entries, the Apps & features entry, the settings folder or
any install folder. Running it again after a successful move does nothing.

### 3. Revert (14 days)

For 14 days after a move, **Revert to previous agent** in the tray (or, while the app is not
running, `& "$env:LOCALAPPDATA\TermPocket\TermPocket.exe" migrate --revert` in PowerShell) goes
back. The app stops its front door and turns off its own start at login. It then re-enables the old
tasks, starts them, and puts the Startup shortcuts back. After a revert, or after **Not now** on the
move card, the old agent stays in charge and the app works as its client. You can still move later.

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
| `TermPocket` | Shows the last used window. If TermPocket is not running, this copy becomes the host and opens the windows that were open last. |
| `TermPocket --background` | Becomes the host with no window (used by Start at login). |
| `TermPocket open <folder>` | Shows that folder of this PC: the window that has it comes to the front, else a window without a folder shows it, else it gets a new window. A relative folder is taken from the directory the command runs in. |
| `TermPocket migrate --dry-run` | Writes the move report and exits. Changes nothing. |
| `TermPocket migrate --revert` | Moves back to the old install and exits. |

On Windows `TermPocket` is not on PATH: in PowerShell, run
`& "$env:LOCALAPPDATA\TermPocket\TermPocket.exe" migrate --dry-run` (and so on).

## Where things live

| | Windows | macOS |
|---|---|---|
| Settings (`config.json` with the pairing token, `relay.json`, `devices.json`, saved PCs) | `%APPDATA%\TermPocket` (or the folder in `TERMPOCKET_HOME`) | `~/Library/Application Support/TermPocket` |
| Data: the terminal host's runtime copies, logs (`host.log` of the app, `services.log` of the file services, `engine.log` of the front door with its `[relay]` / `[sync]` / `[winhelper]` lines), workspaces, move state, updates (`updates.json`, `update-attempt.json`, the downloaded update in `updates/`) | `%LOCALAPPDATA%\TermPocketData` (`runtime\`, `logs\`, `workspaces\`, `migration.json`) | `~/Library/Application Support/TermPocket/data` |
| The app | `%LOCALAPPDATA%\TermPocket` (installer default) | `/Applications/TermPocket.app` |

The settings folder is the one the old install used, so pairings carry over. The data folder is
outside the install folder, so uninstalling or repairing the app never deletes it. The app starts
the terminal host from a versioned copy, `<data>/runtime/ptyd-<version>/`, so an update never has
to replace a program that is in use, and terminals keep running across updates. Up to M6 the Node
engine ran from `<data>/runtime/engine-<version>/` the same way; from M7 the app removes those
folders at every start (on macOS too), except one that a terminal host of an older install still
runs from (`host.log`: `runtime: kept engine-<version> (a terminal host still runs from it)`).

## How it fits together

```
TermPocket(.exe)                       the host: tray, autostart, windows, the front door's supervisor
 ├─ file services (crates/tp-services, in-process, threads "tp-svc")
 ├─ the front door (crates/tp-door, in-process, its own runtime, threads "tp-door…"):
 │    127.0.0.1:<port> (8765): the phone app from <install>/web, /ws, /vscode, /pair, /healthz,
 │    /status, /monitor; devices and pairing; the relay client and the Upload/Get transport;
 │    the windows helper (powershell -File <install>/helper/winhelper.ps1)
 ├─ editor windows (WebView2 / WKWebView), each with its own WebSocket to ws://127.0.0.1:<port>/ws
 └─ terminal host (termpocket-ptyd): its own process, outlives the front door and the app
```

From M7 no Node runs: the front door is the Rust port of the 1.x Node agent (which left this branch
in M7 phase C; the conformance suite in `agent/test/conformance` now checks the front door on its
own), and serves the same port, token, devices, relay and sync files. The host
(`src/frontdoor.rs`) starts it after the terminal host and reads its status lines (PROTOCOL.md §10.3:
`ready`, `pair`, `relay`, `tailscale`, `pair.request`, `fatal`, …) through a callback; the tray, the
Welcome page and `host_status` show them (`src/hoststatus.rs`). The front door reaches the file
services in-process (no services pipe, no secret), and its relay client uses rustls with the webpki
roots and no proxy environment variables. When a start fails (`fatal`: the port is in use, a damaged
`config.json`), `engine.log` says `front door stopped: <why>`, the tray shows *Phone access: restarting…*,
and the host tries again after 1, 2 and 5 s, then every 30 s. While the old install's agent is in
charge (before a move, after a revert) the front door stays off. `config.json` `nodeFallback` has no
effect any more (it is logged once). Quit stops the front door (sockets closed with 1001, at most
5 s), then the file services; it never stops the terminal host.

Release builds unwind on panic (D4): a panic in a front-door task (threads `tp-door…`) ends only that
task (a long-lived one, such as the relay client or the listener, is restarted); a panic on any other
thread is logged to `engine.log` and ends the app, as before.

`TermPocket engine --managed --home <config> --data <data> [--ptyd <exe>] [--sync-key-file <path>]
[--web-root <dir>] [--helper-dir <dir>] [--demo-dir <dir>] [--test]` (hidden, absolute paths, for CI
and diagnostics) runs the same file services and front door without a tray or windows: the terminal
host only with `--ptyd`, the sync key only from `--sync-key-file` (it never reads the keychain), the
pages from `--web-root`, else `TERMPOCKET_WEB_DIR`, else the installed `web/`. It prints the status
lines on stdout and its log on stderr, and exits 0 when stdin closes (macOS: also on SIGINT, SIGTERM,
SIGHUP), 1 after `fatal` or when it does not listen within 60 s, 2 on a usage error (the M6
`--engine-dir` is one). The shipping build has no test knobs: `--test` changes nothing, other test
flags are ignored with one warning. `scripts/smoke-door.mjs` and the release-binary gate run it;
[troubleshooting](../../docs/troubleshooting.md#agent-and-autostart) shows it on temporary folders.

```
apps/desktop/
  ui/                       workbench.html / workbench.js: the editor window's entry (copied into dist/)
  scripts/
    stage-web.mjs           dist/ = web/ (with web/vendor) + ui/, minus the phone app's own files
    stage-resources.mjs     resources/web/ (all of web/, with web/vendor) and resources/helper/
    stage-ptyd.mjs          resources/ptyd/ = the terminal host built with the release-ptyd profile
    engine-manifest.mjs     MANIFEST.sha256 (written by stage-ptyd, checked by smoke-ptyd)
    smoke-door.mjs          black-box test of the built app's front door (its `engine` subcommand; CI)
    smoke-ptyd.mjs          black-box test of the staged terminal host (CI)
  dist/                     the staged frontend (generated, git-ignored)
  resources/web/            the phone app the front door serves (generated, git-ignored), installed as web/
  resources/helper/         the windows helper (winhelper.ps1 + winhelper.cs; README.txt on macOS), installed as helper/
  resources/ptyd/           the terminal host (generated, git-ignored), installed as ptyd/
  src-tauri/                the Rust app (Cargo workspace member): host, front door supervisor, tray,
                            autostart, migration, windows, Tauri commands; pure logic is in the
                            library part (src/lib.rs) with unit tests
```

The installed resources (`tauri.conf.json` `bundle.resources`; next to `TermPocket.exe` on Windows,
in `TermPocket.app/Contents/Resources/` on macOS):

```
web/                the phone app the front door serves in place (index.html, the app, web/vendor)
helper/             winhelper.ps1 + winhelper.cs, run in place (Windows); README.txt (macOS)
ptyd/               termpocket-ptyd(.exe), VERSION, MANIFEST.sha256 (Windows: also the ConPTY files),
                    copied to <data>/runtime/ptyd-<version>/ and run from there
```

The front door serves `web/` and starts the helper from the install folder; nothing of them is copied
at run time. `TERMPOCKET_WEB_DIR` (an absolute folder with `index.html`) overrides `web/` for
development; a build without a web folder logs `the app pages are not served: no web folder in this
build (set TERMPOCKET_WEB_DIR)` to `host.log` and serves no app pages (the rest works). Up to M6 a
`resources/engine/` (Node, the agent and its production `node_modules`) was bundled too; it and
`TERMPOCKET_ENGINE_DIR` are gone.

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
| `window_open` | `{machineId, ws?, fresh?}` | `null` (the editor window that shows that place comes to the front, else it gets a new one: `wb-main`, `wb-2`, …; `fresh`: always a new one) |
| `window_list` | none | `[{machineId, ws, current}]`, the open editor windows, the last used one last |
| `window_switch` | `{machineId, ws?}` | `true` (the calling window shows that place from its next page load; the page reloads itself next), or `false`: another window shows that folder already |
| `window_boot` | none | `{machineId, ws, device, titleBar, os, reason}` (`reason` `"user"`: a new window for a place the user opened; asked once per page load; `__TP_BOOT__` is the fallback) |
| `pair_open` | none | `null` (opens the front door's loopback `/pair` page in its own window) |
| `pick_folder` | none | a path or `null` |
| `folder_open` | `{path}` | `{ws, name}` (opens that folder in the file services; the page then opens it with `window_open`, or shows it itself; this PC only) |
| `clipboard_read` | none | the clipboard's text, empty when it has none (macOS only, for right-click paste in a terminal; elsewhere an error: the page reads it itself) |
| `reveal` | `{ws, path}` | `null` (shows the file of that workspace in File Explorer / Finder) |
| `autostart_get` / `autostart_set` | none / `{enabled}` | `boolean` / `null` |
| `migration_run` / `migration_decline` / `migration_revert` | none | `{ok, detail}` / `null` / `{ok, detail}` |
| `app_quit` | `{endTerminals}` | `null` |
| `update_status` | none | `{state, current, version?, notes?, error?, checkedAt?, manual, auto, install, source?, failedBefore}`; `state`: `idle`, `checking`, `downloading`, `ready`, `installing` or `error`; `install`: "Update by itself from now on"; `source`: `server` (your relay) or `github` (while downloading and when ready); `failedBefore`: the ready version did not install last time |
| `update_check` | none | the `update_status` payload right after the check started (it goes on in the background) |
| `update_install` | none | `null` (Update now: an error when no update is downloaded) |
| `update_auto_set` | `{enabled}` | the `update_status` payload |
| `update_self_set` | `{enabled}` | the `update_status` payload ("Update by itself from now on", saved in `updates.json` as `install`) |
| `update_window_open` | none | `null` (opens the update window, or shows and focuses it) |
| `update_activity` | none | `null` (a key or pointer press in a window; pages send it at most every 15 s, for "Update by itself") |
| `update_backed_up` | `{id, ok}` | `null` (the editor window's answer to `tp-update-backup` round `id`: `ok` when its unsaved editors are backed up, or it has none) |

Windows also receive a `host-status` event (the `host_status` payload) whenever it changes,
`tp-update` (the `update_status` payload) whenever the updater's state changes,
`tp-before-quit` right before Quit, or an update, stops the front door (folder windows back up
their unsaved files), and `tp-update-backup` (a round number) right before "Update by itself"
installs (back up, then answer `update_backed_up`).

## Builds (CI)

[`.github/workflows/desktop.yml`](../../.github/workflows/desktop.yml) runs on every push to `main`
and on pull requests that touch the app, the agent, the web app or the Rust workspace; for another
branch start it by hand (`gh workflow run desktop.yml --ref <branch>`). A push to `main` with a new
version is released by itself when that run succeeds. The macOS Rust unit tests run in the arm64 job
(built for its Intel host). Each job builds natively on its own runner:

| Job | Runner | Artifact |
|---|---|---|
| Windows x64 | `windows-latest` | `termpocket-windows-x64`: NSIS installer, unsigned |
| macOS arm64 | `macos-15-intel` (cross-built for `aarch64-apple-darwin`) | `termpocket-macos-arm64`: disk image, ad-hoc signed |
| macOS x64 | `macos-15-intel` | `termpocket-macos-x64`: disk image, ad-hoc signed (allowed to fail) |
| Relay bundle | `ubuntu-latest` | `termpocket-relay`: `termpocket-relay-<version>.tar.gz` (`relay/` with the vendored app in `relay/web/`) |

Steps of the app jobs: `cargo fmt --check`; the TLS guard (no OpenSSL, no aws-lc); build, stage and
smoke-test the terminal host (`resources/ptyd/`); stage `dist/`, `resources/web/` and
`resources/helper/` (no Node is downloaded or bundled, so the arm64 job cross-builds like the
others); `clippy -D warnings`; the Rust unit tests; `tauri build`; and on Windows
`TermPocket migrate --dry-run` against a fabricated old install, which must write its report and
change nothing. Then, on Windows x64 and macOS x64 (nothing arm64 runs on the cross job):

- the **door smoke test** (`scripts/smoke-door.mjs`): the built app's `engine --managed` subcommand on
  temporary folders and a free port must print its ready line, answer `/healthz`, accept the token on
  `/ws`, prove itself on `/vscode`, serve `/pair` only to a loopback Host, serve the app with an
  ETag / 304, answer `pty.list` and `sys.info`, print nothing but status lines on stdout, never print
  the token, refuse the M6 `--engine-dir` form, and exit 0 within 5 s of stdin EOF;
- the **release-binary gate**: the whole conformance suite (`agent/test/conformance`) against the
  shipping binary (`TERMPOCKET_TEST_ENGINE=rust`, `TermPocket(.exe) engine --managed --test`). The
  shipping build has no test knobs, so only the tests `node-only.json` lists under `"release-binary"`
  may skip; any other skip fails.

The installer is uploaded only after both, so `desktop-release.yml` cannot publish a Windows build that
failed them (the macOS x64 row may fail the gate while it is experimental, and the arm64 cross build runs
neither: nothing arm64 runs there). The results are in each job's summary; the job also keeps the resolved `Cargo.lock` as
an artifact. The `conformance` job runs the same suite against `tp-door --serve` on Windows and macOS, and
`wscodec` runs the Autobahn WebSocket suite against the front door.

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
Mac ones renamed `TermPocket_<version>_aarch64.app.tar.gz` / `_x64.app.tar.gz`) and the relay bundle
`termpocket-relay-<version>.tar.gz` (for self-hosted relays: [docs/relay.md](../../docs/relay.md)), then writes
`latest.json` and uploads it to the rolling pre-release `desktop-updates` (see [Updates](#updates)). Its
`notes` are the version's CHANGELOG.md intro and Highlights as plain text
([`scripts/release/update-notes.mjs`](../../scripts/release/update-notes.mjs)): the update window's
"What's new".

**A new version publishes itself.** The same workflow also runs when a Desktop run on `main` finishes:
when that run succeeded, was started by a push to this repository, and no tag `desktop-v<version>` (the
version in `tauri.conf.json` at that commit) or release exists yet, it creates the tag on that commit and
publishes the release from that run. So the release steps are: raise the version, add its section to
`CHANGELOG.md`, push to `main`. Self-hosted relays (1.5) pick the new version up from `latest.json` within
10 minutes and tell their desktops. A run by hand with `from_run` (a Desktop run id) does the same for one
run; `dry_run` only prints what would be done. Pushing a tag yourself still works. It never releases a
version that is not newer than every `desktop-v*` tag and the feed (a late re-run of an older build), nor a
commit or version that already has a tag of its own: a `desktop-vX.Y.Z-preview` pushed on `main`'s commit
keeps X.Y.Z a preview until you push `desktop-vX.Y.Z`.

## Trying a new build on a PC with the 1.x agent

1. Install.
2. In PowerShell, run `& "$env:LOCALAPPDATA\TermPocket\TermPocket.exe" migrate --dry-run` and read the
   report (`%LOCALAPPDATA%\TermPocketData\logs\migrate-report.txt`).
3. Choose **Move** on the Welcome page.
4. Check that your phone connects over the relay.
5. Check that your old terminals are listed in the terminal panel.
6. Quit and reopen: the terminals are still there.
7. Reboot: the app starts in the tray.
8. Revert, then move again.

## Local development

You need Node.js 24 (20 or later works for the scripts), Rust stable (`rustup`), and on Windows the
MSVC build tools and WebView2. On macOS you need the Xcode command line tools.

```sh
cd agent && npm ci                 # agent deps; also vendors xterm.js + Monaco into web/vendor
cd ../apps/desktop && npm install  # the Tauri CLI (no lockfile yet)
npm run icons                      # src-tauri/icons/ from docs/images/logo.svg (once)
npm run stage:all                  # dist/ (stage-web), resources/web/ and resources/helper/ (stage-resources)
npm run dev                        # stage again, run the app
npm run build                      # stage again, release build + installer for this OS/arch
```

`stage-resources.mjs` copies `web/` (with `web/vendor` from `npm ci` in `agent/`) and the helper;
it bundles no Node any more (`--node` and `TERMPOCKET_ENGINE_NODE` are gone, `--no-install` is
ignored), and removes a `resources/engine/` left by an older checkout. The terminal host is staged
by `stage-ptyd.mjs` from a `cargo build -p termpocket-ptyd --profile release-ptyd`. `cargo test
--workspace` (from the repository root) needs the icons, `dist/`, `resources/web/`,
`resources/helper/` and `resources/ptyd/`, because `tauri-build` checks the bundled resources at
compile time. In `tauri dev` the front door serves the app pages from `TERMPOCKET_WEB_DIR` when you
set it to an absolute folder (for example your checkout's `web/`, to see edits without staging
again), else from the `web/` resource Tauri copies from `resources/web/`. To try the built front door by hand:
`node scripts/smoke-door.mjs --exe <TermPocket(.exe)>` (temporary folders only).

On a PC that runs the old TermPocket install, a development build detects it and offers to move it
in. Answer **Not now**, and never run `migrate` without `--dry-run` from a development build on the
PC you depend on.
