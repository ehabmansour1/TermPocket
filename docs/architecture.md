# TermPocket architecture

How the parts fit together. The exact messages are in [PROTOCOL.md](../PROTOCOL.md), the contract every
part follows.

## Overview

```
 Phone / laptop browser (installed PWA)                            Windows PC (your logon session)
 ┌──────────────────────────┐                     ┌──────────────────────────────────────────────────────────┐
 │ web/   vanilla JS, no    │  Tailscale tailnet  │ tailscale serve (HTTPS, *.ts.net cert)                   │
 │        build, no CDN     │ ══ HTTPS + WSS ═══► │        │                                                 │
 │ Terminals  (xterm.js)    │      /ws            │        ▼                                                 │
 │ Code       (Monaco wb)   │                     │ agent/  Node.js, ESM, 127.0.0.1:8765                     │
 │ Screen     (canvas)      │                     │   ├─ HTTP: app files, /healthz, /pair, /status, /monitor │
 │ System                   │                     │   ├─ /ws    phone RPC (token auth, rate limit)           │
 └──────────────────────────┘                     │   ├─ ptyFacade.js ──svc pipe──► app services (pty.*)     │
            │                                     │   │      ──pipe (HMAC)──► termpocket-ptyd (terminals)    │
            │ optional: wss to your relay         │   ├─ system.js / screen.js ──stdin/stdout──►             │
            ▼                                     │   │        one PowerShell process with C# (Add-Type)     │
 ┌──────────────────────────┐   outbound wss      │   │        screen capture, SendInput, clipboard, power   │
 │ relay/ on your server    │ ◄════════════════── │   ├─ relayClient.js (only with relay.json)               │
 │ (behind HTTPS proxy)     │   /agent + data      │   └─ /vscode hub ◄──ws (HMAC)── vscode-extension/       │
 └──────────────────────────┘                     │                                  (one per VS Code window)│
                                                  │ scripts/monitor-tray.ps1 ──/status──► tray icon          │
                                                  └──────────────────────────────────────────────────────────┘
```

## Components

### Agent (`agent/`)

Plain ESM JavaScript for Node.js 20+ (tested with 24), no build step. Few dependencies: `ws`,
`@lydell/node-pty` (prebuilt ConPTY binaries, no compiler; only the Node fallback terminal host loads it),
`qrcode-terminal`, and xterm.js / Monaco only to vendor them into `web/vendor/`.

| Module | Role |
|---|---|
| `src/index.js` | Entry: config, server, pairing banner and QR, Tailscale detection, relay client, shutdown |
| `src/config.js` | `config.json` (created on first run), env overrides, migration from the pre-rename folder |
| `src/server.js` | HTTP static files, `/healthz`, `/pair`, `/status`, `/monitor`; WebSocket routing; Host / Origin checks; auth and rate limit; the RPC dispatch table |
| `src/rpc.js` | The JSON envelope: requests, responses, events |
| `src/ptyFacade.js` | Terminals as the phone sees them (M5): forwards `pty.*` to the desktop app's services, keeps the session list for `pty.list` and `/status`, plumbs VS Code mirrors. Never loads node-pty |
| `src/svcClient.js` | The services pipe to the desktop app (files, Git, workspaces, terminals) |
| `test/legacy/ptycore.js`, `ptyhost.js`, `ptyhostClient.js` | The v1 terminal host reference (session core, host, client). Out of the shipped engine since desktop app M6b (node-pty is a devDependency); only the pipe-v1 tests run it |
| `src/vscodeHub.js` | Registry of VS Code windows; relays `vsc.call`; mirrored-terminal plumbing |
| `src/system.js` | `sys.info`, processes, power, clipboard, open |
| `src/screen.js` | Screen streaming with flow control, mouse and keyboard input |
| `src/winhelper.js` + `.ps1` / `.cs` | The long-lived PowerShell helper that compiles C# in memory |
| `src/relayClient.js` | Outbound bridge to the optional relay |
| `src/monitor.js`, `monitor/` | Self-test and the local dashboard |
| `src/demo.js`, `demo/` | Demo mode (made-up PC and desktop for screenshots) |

**Why a PowerShell helper and not a native exe?** Antivirus products block freshly compiled, unsigned
executables. One `powershell.exe -NoProfile` process loads C# with `Add-Type` (compiled in memory in about
250 ms) and serves JSON-line requests on stdin / stdout: screen grabs (about 60 ms for 1920×1080), JPEG
encoding, `SendInput`, clipboard, process and power calls. It starts on first use and restarts if it dies.

**Why the agent is not a service.** Screen capture and input injection need the interactive desktop
session, so the agent runs as you, started at logon by a per-user scheduled task.

### The desktop app's door (M6)

In the desktop app the engine (the agent above, bundled with its own Node) still serves `/ws`, `/vscode`,
pairing and devices, but from M6 the app's own process takes over parts of it. That process (`crates/tp-door`,
"the door") serves the services pipe the engine connects to, answers some methods itself and forwards the rest
to the file services (`crates/tp-services`) unchanged:

```
 phone ──/ws──► engine (Node, 127.0.0.1:8765) ──services pipe──► app process
                                                                 ├─ door (tp-door): relay client (/agent, /agent/data),
                                                                 │    Upload/Get transport (/sync/v1, sync.json),
                                                                 │    relay.* and syncnet.* methods
                                                                 └─ file services (tp-services) ──pipe──► termpocket-ptyd
```

- **Relay (M6a).** The door connects to the relay, splices each phone's data socket onto the engine's local
  `/ws` (so the engine sees a relay phone exactly as before), and runs the Upload/Get requests for the
  services. The engine learns where the relay is from the door's `relay` lines (for its links and Host policy)
  and asks the door for `relay.*` / `syncnet.*`.
- **Delegation.** The door offers parts when the engine connects (`ready.door`); the engine takes each offered
  part once, at its start, unless `config.json` `nodeFallback` names it. When the app restarts without a door,
  the engine runs the part itself again. Never both: PROTOCOL.md §10.19.
- **M7** moves `/ws` and the rest of the engine into the app as well; the bundled Node then goes away.

### Terminals host (termpocket-ptyd)

Since M5 the terminals live in **termpocket-ptyd** (`crates/ptyd`), a small native process of the desktop app
that owns the shells (ConPTY on Windows, a pty on macOS), their scrollback and their metadata, and keeps each
terminal's history on disk (`%LOCALAPPDATA%\TermPocketData\sessions`). The app's services (tp-services) are its
only client: they own the `pty.*` methods (attachments, size owner, folder links, VS Code mirrors) and talk to
ptyd over a per-user pipe authenticated with a secret only your account can read (HMAC challenge-response,
PROTOCOL.md §10.18). The engine forwards `pty.*` over the services pipe and keeps only a cache of the session
list (`src/ptyFacade.js`); it never loads node-pty.

- **Durable.** ptyd runs outside the app's process tree (on Windows outside the logon task's job object), so
  terminals survive restarts, crashes and updates of the engine, of the services and of the app.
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

A PWA in vanilla ES modules and CSS: no framework, no build, no CDN. The agent serves it (or the relay, when
used). A service worker caches the app shell so it starts instantly and offline. The phone layout has four
bottom tabs; at ≥ 900 px with a mouse it switches to a desktop layout with a sidebar, terminal tabs, a VS
Code workbench (Monaco) and Remote Desktop mode. Binary JPEG frames are drawn on a `<canvas>` and acked one by
one (flow control). See [web/README.md](../web/README.md).

### Relay (`relay/`, optional)

A single-file Node.js server you can run on your own server: it serves the app's files and splices each
phone WebSocket onto a data socket the PC opens on request. It authenticates the PC with the relay key and
never sees anything but bytes; the agent's token check still applies end to end. See [relay.md](relay.md).

### Scripts (`scripts/`)

`install-autostart.ps1` / `uninstall-autostart.ps1` (scheduled tasks "TermPocket Agent" and "TermPocket
Monitor" with hidden launchers), `monitor-tray.ps1` (the tray icon: polls `/status`, notifications,
restart / stop / start, self-test), `setup-tailscale.ps1` (`tailscale serve --bg 8765`), `start-agent.cmd`,
`start-monitor.cmd`.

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

Typing into a mirrored terminal on the phone: `pty.input {id, d}` → engine → app services (services pipe) →
termpocket-ptyd (terminal host pipe) → ConPTY. Output flows back as `data` events from ptyd → services →
engine → `pty.data` to every attached phone and `mirror.data` to the VS Code window showing it.

## Tests

`agent` and `vscode-extension` have `node:test` suites (the extension against a VS Code mock);
`web/tools/check-refs.mjs` checks the app statically; `agent/test/conformance` runs the engine with the app's
services and termpocket-ptyd end to end; `e2e/` runs the real stack with dry-run input, an isolated VS Code
instance and headless Chrome. See [CONTRIBUTING.md](../CONTRIBUTING.md).
