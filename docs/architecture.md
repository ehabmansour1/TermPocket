# TermPocket architecture

How the parts fit together. The exact messages are in [PROTOCOL.md](../PROTOCOL.md), the contract every
part follows.

## Overview

```
 Phone / laptop browser (installed PWA)           Your PC (Windows or macOS, your logon session)
 ┌──────────────────────────┐                     ┌──────────────────────────────────────────────────────────┐
 │ web/   vanilla JS, no    │  Tailscale tailnet  │ tailscale serve (HTTPS, *.ts.net cert)                   │
 │        build, no CDN     │ ══ HTTPS + WSS ═══► │        │                                                 │
 │ Terminals  (xterm.js)    │      /ws            │        ▼                                                 │
 │ Code       (Monaco wb)   │                     │ TermPocket app: the front door (Rust), 127.0.0.1:8765    │
 │ Screen     (canvas)      │                     │   ├─ HTTP: app files, /healthz, /pair, /status, /monitor │
 │ System                   │                     │   ├─ /ws    phone RPC (token auth, rate limit)           │
 └──────────────────────────┘                     │   ├─ terminals ──in-process──► app services (pty.*)      │
            │                                     │   │      ──pipe (HMAC)──► termpocket-ptyd (terminals)    │
            │ optional: wss to your relay         │   ├─ system / screen (Windows) ──stdin/stdout──►         │
            ▼                                     │   │        one PowerShell process with C# (Add-Type)     │
 ┌──────────────────────────┐   outbound wss      │   │        screen capture, SendInput, clipboard, power   │
 │ relay/ on your server    │ ◄════════════════── │   ├─ relay client (only with relay.json)                 │
 │ (behind HTTPS proxy)     │   /agent + data     │   └─ /vscode hub ◄──ws (HMAC)── vscode-extension/        │
 └──────────────────────────┘                     │                                  (one per VS Code window)│
                                                  │ tray / menu bar, editor windows (also on /ws)            │
                                                  └──────────────────────────────────────────────────────────┘
```

Before the desktop app (and in the standalone 1.x releases) the same picture had the Node agent (`agent/`) in
place of the app, with a PowerShell tray monitor; up to M6 (0.8) the app itself still ran that agent as a
hidden Node "engine".

## Components

### The desktop app (`apps/desktop`) and its front door (`crates/tp-door`)

From M7 the app is one program, `TermPocket(.exe)` (Tauri 2, Rust), with no Node inside. Its process holds:

```
TermPocket(.exe) --background            the host: tray / menu bar, autostart, editor windows, updater
 ├─ file services (crates/tp-services, in-process): folders, files, Git, Upload/Get encryption
 │     └─ terminal client ──pipe (HMAC)──────────▶ termpocket-ptyd (its own process, outlives the app)
 └─ the front door (crates/tp-door, in-process, its own runtime, threads "tp-door…")
       ├─ 127.0.0.1:8765: /ws /vscode /pair /healthz /status /status/selftest /monitor, the PWA (web/)
       │     └─ one in-process link to the file services (calls and events; no pipe, no secret)
       ├─ relay client: each relayed phone is handed in-process to the /ws handler
       ├─ Upload/Get transport, Tailscale detection, status lines → tray and Welcome page
       └─ Windows helper: powershell -File <app>/helper/winhelper.ps1, in a job object of its own
```

- **Same port, token and files.** The front door is a port of the 1.x Node agent, and was checked against it by
  the same conformance tests until the agent left this branch (M7 phase C; the tests now run against the front
  door alone, PROTOCOL.md §7). It reads and writes `config.json`, `devices.json`, `relay.json` and
  `sync.json` in the agent's format (key order kept), so phones and computers never pair again, and an older
  app still reads what it wrote.
- **Start and stop.** The app starts the file services, then the terminal host, then the front door, which
  reports `ready` once it listens (PROTOCOL.md §10.3: the same status lines the Node engine printed, now through
  a callback). If it cannot start, for example because another program holds the port, the tray shows *Phone
  access: restarting…*, `engine.log` says why (`front door stopped: …`) and the app tries again after 1, 2 and
  5 s, then every 30 s. Quitting stops the front door (open sockets are closed with code 1001; at most 5 s),
  then the file services; the terminal host keeps running.
- **The old agent still in charge.** While the old PowerShell install's agent runs the PC (before **Move**, or
  after **Revert**), the front door stays off; Move starts it.
- **Panics.** Release builds unwind on panic. A panic in a front-door task (threads `tp-door…`) ends only that
  task (a long-lived one, such as the relay client or the listener, is restarted); a panic on any other
  thread is logged to `engine.log` and ends the app, which the logon task (Windows) or launchd (macOS) starts
  again, as before.
- **Old engine copies.** Up to M6 the app ran its bundled Node from `<data>/runtime/engine-<version>/`. From M7
  every start removes those folders, on macOS too, except one that a terminal host of an older install still
  runs from (it goes once its last terminal has ended). `runtime/` then holds only `ptyd-<version>/`.
- **Without the app's windows.** `TermPocket engine --managed --home <dir> --data <dir>` runs the same file
  services and front door with no tray or windows, for CI and diagnostics (PROTOCOL.md §10.3).

**Up to M6 (0.8)** the front door was the bundled Node engine. In M6 the app's process already ran the "door"
part of `crates/tp-door` (the relay client, the Upload/Get transport and the Windows helper), which the engine
reached over the services pipe and delegated those parts to (PROTOCOL.md §10.19). M7 phase C removed that path
(the services pipe, `tp-svc`, the door's Proxy mode and the Node engine); `config.json` `nodeFallback` has no
effect.

### Test tooling (`agent/`)

Since M7 phase C (the deletion PR) `agent/` holds no engine: the Node agent (`agent/src`, `agent/monitor`),
up to M7 the reference the conformance suite ran as its `node` target, stays on the `release/1.x` branch with
the 1.x releases. Plain ESM JavaScript for Node.js 24, no build step. Dependencies: `ws`, and xterm.js / Monaco
only to vendor them into `web/vendor/`; the tests also use `@lydell/node-pty` (prebuilt ConPTY binaries, no
compiler; only the v1 test host loads it) and `@xterm/headless`.

| Folder | Role |
|---|---|
| `test/conformance/` | The front door end to end, black-box (`tp-door --serve` with test knobs, or the shipping `TermPocket engine --managed` in the release-binary gate), with termpocket-ptyd and a relay on 127.0.0.1 |
| `test/*.test.mjs` | Unit tests: the app's modules, the relay, the v1 terminal host, shells |
| `test/legacy/` | The v1 terminal host reference (`ptycore.js`, `ptyhost.js`, `ptyhostClient.js`, with `env.js` / `legacyEnv.js` for the 1.x folder and env rules). Out of the shipped app since desktop app M6b (node-pty is a devDependency); only the pipe-v1 tests run it |
| `test/vectors/` | Vectors the Rust tests and the suite both check (handshake proofs, key names, screen frames, …) |
| `demo/` | Demo mode's synthetic desktop (the front door's `--demo-dir`) |
| `scripts/vendor.js` | Copies xterm.js and Monaco into `web/vendor/` (run by `npm install`) |

The Windows helper's files (`winhelper.ps1`, `winhelper.cs`) are in `crates/tp-door/helper/`; the app ships them
in `<resources>/helper/`. The dashboard's files are in `crates/tp-door/assets/monitor/`, built into the app.

**Why a PowerShell helper and not a native exe?** Antivirus products block freshly compiled, unsigned
executables. One `powershell.exe -NoProfile` process loads C# with `Add-Type` (compiled in memory in about
250 ms) and serves JSON-line requests on stdin / stdout: screen grabs (about 60 ms for 1920×1080), JPEG
encoding, `SendInput`, clipboard, process and power calls. It starts on first use and restarts if it dies.

**Why it is not a service.** Screen capture and input injection need the interactive desktop session, so
the app (like the standalone 1.x agent) runs as you, started at logon by a per-user scheduled task (a LaunchAgent
on macOS).

### Terminals host (termpocket-ptyd)

Since M5 the terminals live in **termpocket-ptyd** (`crates/ptyd`), a small native process of the desktop app
that owns the shells (ConPTY on Windows, a pty on macOS), their scrollback and their metadata, and keeps each
terminal's history on disk (`%LOCALAPPDATA%\TermPocketData\sessions`). The app's services (tp-services) are its
only client: they own the `pty.*` methods (attachments, size owner, folder links, VS Code mirrors) and talk to
ptyd over a per-user pipe authenticated with a secret only your account can read (HMAC challenge-response,
PROTOCOL.md §10.18). The front door forwards `pty.*` to the services in-process and keeps only a cache of the
session list (`crates/tp-door/src/ptyfacade.rs`; up to M7 the Node engine's `src/ptyFacade.js` did the same
over the services pipe); neither ever loads node-pty.

- **Durable.** ptyd runs outside the app's process tree (on Windows outside the logon task's job object), so
  terminals survive restarts, crashes and updates of the front door, of the services and of the app.
- **After a reboot** every terminal comes back: by itself (the default), or as *dormant* (its last screen,
  until you restart it) with the "ask" setting. A Claude Code tab resumes its conversation. Ids, creation times
  and folder links stay the same.
- **No fallback host.** Until M6b, when ptyd could not start, the services ran the Node terminal host (the
  pre-M5 host, PROTOCOL.md §7.1). Since desktop app M6b it is gone (it lives on in `agent/test/legacy/` as the
  v1 reference for the tests): without ptyd there are no terminals, and `/status` `ptyHost.mode` says `none`.
- **Ending terminals.** Only *Quit and end all terminals* (the tray), the uninstaller and the per-user session
  ending stop them; quitting the app normally keeps them running.

### VS Code extension (`vscode-extension/`)

Plain CommonJS, stable VS Code API only, a UI extension (runs on the local side, also in remote windows).
Every window opens its own connection to `ws://127.0.0.1:8765/vscode`, authenticates with the mutual
challenge-response, and then answers the agent's requests: workspace, files (`fs.*`), editors, diagnostics,
commands, Git (through the built-in Git extension's API), terminals.

- **Ordinary terminals** are read through shell integration (`execution.read()`); output goes into a ring
  per terminal and streams to phones that opened the Live view. Terminals that were never captured are
  shown with a snapshot (VS Code's own *Select All* + *Copy*, clipboard text restored).
- **Mirrored terminals** are terminals of the terminal host shown in VS Code through a `Pseudoterminal`; the
  profile *TermPocket (mirrored)* makes them the default.

### App (`web/`)

A PWA in vanilla ES modules and CSS: no framework, no build, no CDN. The PC serves it (the app's front door
from its `web` folder, or the agent; or the relay, when used). A service worker caches the app shell so it
starts instantly and offline. The phone layout has four bottom tabs; at ≥ 900 px with a mouse it switches to a
desktop layout with a sidebar, terminal tabs, a VS Code workbench (Monaco) and Remote Desktop mode. Binary JPEG
frames are drawn on a `<canvas>` and acked one by one (flow control). See [web/README.md](../web/README.md).

### Relay (`relay/`, optional)

A single-file Node.js server you can run on your own server: it serves the app's files and splices each
phone WebSocket onto a data socket the PC opens on request. It authenticates the PC with the relay key and
never sees anything but bytes; the PC's token check still applies end to end. Desktop releases carry it as
`termpocket-relay-<version>.tar.gz`, with the matching app files. See [relay.md](relay.md).

### Scripts (`scripts/`)

For the standalone agent only: `install-autostart.ps1` / `uninstall-autostart.ps1` (scheduled tasks
"TermPocket Agent" and "TermPocket Monitor" with hidden launchers), `monitor-tray.ps1` (the tray icon: polls
`/status`, notifications, restart / stop / start, self-test), `setup-tailscale.ps1` (`tailscale serve --bg
8765`), `start-agent.cmd`, `start-monitor.cmd`.

## Wire protocol in one minute

- **Envelope:** JSON text frames `{"t":"req","id":7,"m":"pty.create","p":{…}}`, responses
  `{"t":"res","id":7,"ok":true,"r":…}`, events `{"t":"evt","ev":"pty.data","p":{…}}`. Both sides can send
  requests. Binary frames carry screen JPEGs: `[0x01][u32 seq][u16 monitor][JPEG]`.
- **Phone socket `/ws`:** first message `auth {token}`, then `pty.*` (terminals), `vsc.windows` /
  `vsc.call` (anything the extension offers), `sys.*` / `proc.*` / `power` / `clip.*`, `screen.*` /
  `input.*`.
- **VS Code socket `/vscode`:** `hello.challenge` + `hello` (mutual HMAC), then the agent calls the
  extension's methods and the extension sends events (`terminals.changed`, `term.raw`, `editor.changed`,
  `diagnostics.changed`, `git.changed`, …), which the agent forwards to phones as `vsc.event`.
- **Screen:** at most 2 un-acked frames per client; unchanged frames are not sent; a keep-alive every 5 s.

## A request, end to end

Opening a file on the phone:

1. The app sends `vsc.call {windowId, m: "fs.read", p: {path}}` on `/ws`.
2. The agent finds that window's `/vscode` connection and sends it a request `fs.read {path}`.
3. The extension returns the editor's text if the file is open (unsaved edits included), else reads it from
   disk, detecting binary files and encodings.
4. The agent passes the result back as the response to step 1 (timeout 30 s; the extension always answers
   within its own deadlines).

Typing into a mirrored terminal on the phone: `pty.input {id, d}` → the app's front door → its file services
(in the same process, no pipe) → termpocket-ptyd (terminal host pipe) → ConPTY. Output flows back as `data`
events from ptyd → services → front door → `pty.data` to every attached phone and `mirror.data` to the VS Code
window showing it.

## Tests

`agent` and `vscode-extension` have `node:test` suites (the extension against a VS Code mock);
`web/tools/check-refs.mjs` checks the app statically; `agent/test/conformance` runs a whole PC end to end
(front door, file services, termpocket-ptyd, a relay on 127.0.0.1) against `tp-door --serve` (and in the
release-binary gate the shipping `TermPocket engine --managed`); up to M7 it also ran every test against the
Node agent (target `node`), removed in M7 phase C. `crates/*` have Rust unit tests; the `wscodec` job runs the Autobahn
WebSocket suite against the front door; `apps/desktop/scripts/smoke-door.mjs` checks the built app's front
door (ready line, `/healthz`, `/ws`, `/vscode`, `/pair`, the static files, `pty.list`, a clean exit); `e2e/`
runs the real stack with dry-run input, an isolated VS Code instance and headless Chrome. See
[CONTRIBUTING.md](../CONTRIBUTING.md).
