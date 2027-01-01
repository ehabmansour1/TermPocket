# TermPocket wire protocol

Architecture and wire protocol of TermPocket: the contract between the PC agent, the VS Code extension
and the phone / laptop app. Three components. **Every component MUST follow this file exactly.** If
something is ambiguous, pick the simplest behaviour consistent with it and note it in the component README.

> **Names.** TermPocket was called "VS Control" before 1.0. The wire protocol is unchanged; only names
> changed: config dir `%APPDATA%\TermPocket` (was `%APPDATA%\VSControl`, copied once on first start, §1),
> env `TERMPOCKET_*` (the old `VSCONTROL_*` names are still accepted), headers `X-TermPocket-*`, VS Code
> settings / commands `termpocket.*` (old `vscontrol.*` user settings are still read), terminal profile
> "TermPocket (mirrored)", handshake labels `termpocket-*` (§5.1, §7), PTY host pipe `termpocket-ptyhost-*`.
> An agent and an extension from before the rename do not authenticate each other (different labels):
> update both.

```
 Android phone (PWA in Chrome)                         Windows PC
 ┌──────────────────────┐   Tailscale (private VPN)    ┌──────────────────────────────────────────┐
 │  web/  (PWA)         │ ── https://<pc>.<tailnet>.ts.net ──► tailscale serve ─► agent :8765     │
 │  xterm.js terminals  │      WebSocket  /ws                 │  app: crates/tp-door (Rust)         │
 │  code / screen / sys │                                     │   ├─ terminals (the app's ptyd)     │
 └──────────────────────┘                                     │   ├─ system + screen (PowerShell)   │
                                                              │   └─ VS Code hub  /vscode  ◄────────┤
                                                              │  vscode-extension/ (1 per window)   │
                                                              └──────────────────────────────────────────┘
```

* `crates/tp-door` (desktop app M7) — the app's own front door: Rust, inside the app's process. It serves this
  protocol (`web/` as static files, `/healthz`, the phone WebSocket `/ws`, the VS Code WebSocket `/vscode`,
  `/pair`, devices, the monitor) on the same port, token and files as the 1.x agent did, so the app ships no
  Node (§7, §10.3). Terminals live in the app's termpocket-ptyd (§4.1).
* `agent/`  — Node.js 24 tooling, plain ESM JavaScript (`"type":"module"`), **no build step**, and since
  desktop app M7 phase C (the deletion PR) **no engine**: it vendors `@xterm/xterm`, `@xterm/addon-fit` and
  `monaco-editor` into `web/vendor/` (`scripts/vendor.js`), holds the demo desktop (`demo/`), the unit tests and
  the conformance suite (`test/conformance`) that checks the app's front door, and the v1 terminal host
  reference (`test/legacy/`, §7.1). Deps: those libraries and `ws`; dev: `@lydell/node-pty` (prebuilt binaries —
  do NOT use `node-pty`, it needs a compiler) and `@xterm/headless`. Nothing else without strong reason. The
  standalone 1.x agent (Node, `agent/src`) stays on the `release/1.x` branch (frozen, m67 D24).
* `vscode-extension/` — plain CommonJS JavaScript (no TypeScript, no bundler), `engines.vscode: ^1.93.0`.
  Uses only the stable VS Code API. Uses Node's global `WebSocket` if present, otherwise the bundled `ws` dep.
  Packaged with `npx @vscode/vsce package` into `vscode-extension/termpocket.vsix`.
* `web/` — the PWA. Vanilla JS ES modules + CSS, **no build step, no framework, no CDN** (everything served
  locally by the agent; phone may be on a slow link). xterm.js is vendored into `web/vendor/` by
  `agent`'s `npm run vendor` (also run in `postinstall`).

Design constraints (do not fight them):
* Antivirus products (Bitdefender, for one) block freshly compiled unsigned `.exe` files → **never
  compile/launch a custom exe**.
  Native Windows work (screen capture, mouse/keyboard injection) is done by ONE long‑lived
  `powershell.exe -NoProfile -ExecutionPolicy Bypass -NoLogo -Command -` helper process that loads C# via
  `Add-Type` (in-memory, verified working: compile ≈250 ms, 1920×1080 grab ≈60 ms) and serves requests
  over stdin/stdout.
* Multi-monitor PCs are normal (e.g. two 1920×1080 monitors at x=0 and x=1920). Call
  `SetProcessDPIAware()` before using coordinates.
* A home PC's upload bandwidth is often limited: screen streaming defaults must be conservative
  (see §6) and only changed frames are sent.

---------------------------------------------------------------------------------------------------

## 1. Config & pairing

Config dir: `%APPDATA%\TermPocket\` (override with env `TERMPOCKET_HOME` — tests and the desktop app use this;
without it on macOS: `~/Library/Application Support/TermPocket/`, see §10.4). One-time
migration: when `TERMPOCKET_HOME` / `VSCONTROL_HOME` is not set, the new dir has no `config.json` and
`%APPDATA%\VSControl\config.json` exists, the agent copies that dir's `*.json` files except `ptyhost.json`
(never overwriting) into the new dir before loading, so the pairing token and `relay.json` stay the same.
`config.json` (created on first run, pretty-printed):

```json
{
  "port": 8765,
  "host": "127.0.0.1",
  "token": "<32 random bytes, base64url>",
  "machineId": "<26-char ULID-like id, §10.1>",
  "defaultShell": "powershell.exe",
  "scrollbackBytes": 262144,
  "screen": { "fps": 2, "quality": 50, "maxWidth": 1280 }
}
```

* Terminal keys (M5): `defaultShell` is read by the app's services (tp-services) for new terminals, again
  for every `pty.create` (no restart needed). It changes only when the user picks a shell (`pty.setDefaultShell`,
  §4.1: "Set Default Shell…" on the desktop, "Make … the default shell" on the phone) or edits the file: an
  installed Git Bash never replaces the factory `powershell.exe` on its own.
  `scrollbackBytes` and `ptyHost` are still accepted but have no effect since M5 (the terminal host keeps
  the last 256 KiB per terminal in memory, and more on disk). Read by the services only:
  `terminalShellIntegration` (default `true`; `false` starts PowerShell without the prompt wrapper that
  reports the current folder), `terminalCwdProbe` (default `true`; `false`: ptyd never reads a shell's current
  folder from its process) and `terminalHistoryOnDisk` (default `true`; `false`: no terminal output on disk,
  only each terminal's shell, folder and Claude session, §10.18).

* Env overrides: `TERMPOCKET_PORT`, `TERMPOCKET_HOST`.
* `host` defaults to `127.0.0.1`; the recommended exposure is `tailscale serve --bg 8765`
  (gives `https://<pc>.<tailnet>.ts.net` with a real certificate → PWA installable, service worker works).
  Users may set `"host":"0.0.0.0"` to also reach it on `http://<tailscale-ip>:8765` / LAN.
* **Pairing is by code** (§10.13): the desktop app's `/pair` page (and `pair.begin`) shows a one-time code and
  a QR link `<base>/?m=<machineId>#pair=<code>`; the PC asks its user before the device gets its own device
  token. `devices.json` (paired devices, only token hashes, and the legacy switch) sits next to `config.json`
  and `relay.json` in the config folder.
* Legacy pairing: the standalone 1.x agent (`npm start`, branch `release/1.x`) still prints the local URL,
  the pairing link `<url>/#token=<token>` with the master token and a terminal QR code of it (use
  `TERMPOCKET_PUBLIC_URL` env or `publicUrl` config key as the base if set, else `http://<host>:<port>`). Other devices may use the
  master token only while legacy pairing is on (§10.13). To revoke a device: Settings › Devices (the
  Welcome page's Devices card), or turn legacy pairing off.
* `GET /pair` — **only when the request's remote address is loopback AND its `Host` is a loopback name
  (`127.0.0.1`, `localhost` or `[::1]`, any port) AND there is no `X-Forwarded-For` /
  `Tailscale-User-Login` header** (tailscale serve proxies from loopback, so the header check matters; the
  Host check defeats DNS rebinding, §1.1):
  returns an HTML page showing the pairing link + QR (QR may be rendered client-side by a tiny vendored
  generator or just show the link/text; keep it simple). Otherwise 404. In managed mode the page shows a
  pairing code instead of the master token (§10.13); `/pair?new=1` makes a new code and is refused (403)
  when `Sec-Fetch-Site` is present and neither `same-origin` nor `none`.
* The VS Code extension reads the token directly from `config.json` (same machine). Setting
  `termpocket.agentUrl` (default `ws://127.0.0.1:8765/vscode`) and `termpocket.configPath` override.
  The extension never sends the raw token: `/vscode` uses a mutual challenge-response (§5.1).
* Token comparison: constant-time (`crypto.timingSafeEqual` on equal-length buffers).
* Auth rate limit: max 10 failed auths / 10 min per key → further connections closed with code 4429.
  The limit is checked when the socket connects **and again right before every token/proof check** (so
  parallel sockets opened before the limit was reached get no extra guesses). Keys:
  - request from a loopback proxy (loopback peer with `X-Forwarded-For` or `Tailscale-User-Login`):
    `fwd:<last X-Forwarded-For hop>` — the LAST hop is the one the trusted proxy appended; earlier hops are
    client claims. Namespaced, so a forged/empty hop never shares a key with direct local clients;
  - direct loopback `/vscode` connection: `local:vscode` (nothing on the phone side can lock VS Code out);
  - anything else: the peer IP.
* Optional config key `allowedHosts`: extra host names (or URLs) this PC is reached by, see §1.1.

### 1.1 Host and Origin checks (DNS rebinding / cross-site WebSockets)

Every HTTP request and every WebSocket upgrade must carry a `Host` whose name is one of: an IP literal;
`localhost` / `*.localhost`; `*.ts.net` (Tailscale); this PC's own host name (or `<name>.local`); the host
of `publicUrl` (configured, or the detected tailscale serve URL); a name in `allowedHosts`; the host of the
relay bridge URL (`relay.json` next to `config.json`). Anything else → `421 Misdirected Request` (a page
whose own DNS name was re-pointed at 127.0.0.1 sends that name, so it gets nothing — not even `/pair`).

WebSocket upgrades (`/ws` and `/vscode`) additionally check `Origin`: absent (non-browser clients — the
VS Code extension, the relay bridge) is fine; a browser Origin must be same-origin with the request (equal
to the `Host`, or to `X-Forwarded-Host` when the peer is a loopback proxy) or name one of the configured
hosts above (`publicUrl`, `allowedHosts`, relay). Anything else (other sites, `null`, other local ports)
→ `403` before any auth is attempted, so cross-site pages cannot burn the auth rate limit either.

The TermPocket Desktop app (a Tauri webview) is a browser page with its own fixed origin, so `/ws`
(only `/ws`, never `/vscode`, `/pair`, `/monitor` or plain HTTP) also accepts exactly these three `Origin`
values: `tauri://localhost` (macOS / Linux), `http://tauri.localhost` and `https://tauri.localhost`
(Windows). The match is on the exact string: any port, path, other case or other host
(`tauri://evil`, `http://tauri.localhost:1234`, `http://tauri.localhost.evil.com`) is an ordinary
foreign origin → `403`. The `Host` check above still applies first, and the app still has to send the
token. The relay and the relay bridge do not inspect `Origin`; they pass the browser's value through
unchanged (`open` control message → `Origin` header on the bridge's local `/ws` socket), so the same rule
decides for relayed connections. Note that ordinary browsers resolve `*.localhost` to loopback, so a page
from a local web server on port 80 / 443 could also present `http(s)://tauri.localhost`; that is local
code on this PC, which could read `config.json` anyway, and it still needs the token.

## 2. HTTP

* `GET /` and static files from `web/` (correct content types incl. `.webmanifest` →
  `application/manifest+json`, `.js` → `text/javascript`, `.svg`, `.png`, `.css`, `.woff2`). No directory
  listing, path traversal protected. `Cache-Control: no-cache` for `index.html`, `sw.js`,
  `manifest.webmanifest`; others may be cached.
* `GET /healthz` → `{"ok":true,"version":"…"}` (no auth).
* `GET /status`, `POST /status/selftest`, `GET /monitor` — the local monitor, see §2.1.
* Everything else is over WebSocket.
* **WebSocket compression.** `/ws` accepts permessage-deflate (RFC 7692) when the client offers it (messages
  of 1024 bytes or more are compressed, level 3, with context takeover); binary screen frames are always sent
  uncompressed, and `/vscode` never negotiates compression. This is unchanged in desktop app M7, where the
  app's own Rust front door (`crates/tp-door`, its own WebSocket codec) serves these routes instead of Node's
  `ws`.

### 2.1 Local monitor (`/status`, `/status/selftest`, `/monitor`)

Used by the tray monitor (`scripts/monitor-tray.ps1`) and the dashboard page. **Loopback only**, the
`/pair` rule made stricter: the peer address is loopback AND the `Host` is a loopback name
(`127.0.0.1`, `localhost`, `[::1]`, any port) AND the request carries none of `X-Forwarded-For`,
`Forwarded`, `X-Real-IP`, `Tailscale-User-Login`, `X-Forwarded-Host`, `X-TermPocket-Via`.
Anything else → `404` (a Host that fails §1.1 still gets `421` first). A browser request from another
site (an `Origin` that is not this same `http://<loopback host>:<port>`, or `Sec-Fetch-Site` other than
`same-origin` / `none`) → `403`.

**`GET /status`** → JSON, `Cache-Control: no-store`:

```jsonc
{ "ok": true, "version": "0.1.0", "pid": 1234, "startedAt": 1795213474000, "uptimeSec": 61, "now": 1795213535000,
  "listen": { "host": "127.0.0.1", "port": 8765 },            // the address actually bound
  "publicUrl": "https://pc.example.com",                      // or null
  "relay": { "configured": true, "url": "wss://pc.example.com", "connected": true,
             "since": 1795213475000,                          // null while disconnected
             "sessions": 1, "lastError": null, "reconnects": 0 }, // lastError cleared on reconnect; never the key
  "phones": [ { "id": 1, "ip": "203.0.113.9", "client": "pwa", "via": "relay",   // or "direct"
                "connectedAt": 1795213477000, "attached": ["p1"], "streaming": false } ],
  "vscode": [ { "windowId": "…", "name": "my-project", "folders": ["e:\src\my-project"], "connectedAt": 1795213477000 } ],
  "terminals": [ { "id": "p1", "title": "pwsh", "pid": 4321, "exited": false, "dormant": false, "mirror": false, "attachedClients": 1 } ],
  "screen": { "streams": 0 },
  "helper": { "running": true, "pid": 999, "restarts": 0, "lastError": null }, // the winhelper starts on demand
  "ptyHost": { "mode": "ptyd", "running": true, "pid": 5555, "sessions": 3, "live": 2, "dormant": 1, // §10.17
               "startedAt": 1795210000000, "version": "0.5.0", "lastError": null },
  "security": { "authFailures": 0, "rateLimitedIps": 0, "lastAuthFailure": { "ip": "…", "at": 1795213400000 } }, // or null
  "devices": { "count": 2, "legacyEnabled": true, "pending": 0 },  // M3 (§10.13): paired devices, open pairing requests
  "log": [ { "at": 1795213474000, "level": "INFO", "scope": "relay", "msg": "connected to relay …" } ] // last 200
}
```

* `phones[].id` is the connection's sequence number; `via` is `relay` when the loopback relay bridge
  opened the socket (it adds `X-TermPocket-Via: relay`, trusted from a loopback peer only), `tailscale` for a
  loopback peer with a `Tailscale-User-Login` header or a `Host` ending in `.ts.net` (M3), else `direct`.
  M3 adds `device` (display name) and `deviceId` (`local`, `legacy` or `d_…`).
* `helper.lastError` is `"windows helper not available"` when the helper module could not load, and on macOS
  (there is no helper: `{running:false, pid:null, restarts:0, lastError:"windows helper not available"}`).
  In the desktop app the front door runs the helper and serves `/status` itself, with the same shape (in M6
  the door's status reached the Node engine as a `{"t":"door"}` line, §10.19, removed in M7).
* `ptyHost` = where the terminals live (M5, §10.17–10.18). The front door has no terminals of its own: the
  file services (tp-services) hold them in a terminal host, and the front door reports what they told it.
  `mode:"ptyd"`: termpocket-ptyd (feature `pty2`); `mode:"node"`: the Node fallback host of M5 (terminals v1;
  gone since M6b, m5 D3, so the app never reports it now); `mode:"none"`: no terminal host — ptyd is not
  connected (`lastError` says why; up to M7 also: the Node engine's services pipe was not connected).
  `running` = the services report a connected host right now; `pid`, `startedAt` and `version` = that host's
  (`null` when unknown); `sessions` / `live` / `dormant` = terminals known / running / dormant (§10.17) in the
  front door's cache. `terminals[].dormant` marks a dormant one. The
  pre-M5 keys `adopted` and `reconnects` are gone; `mode:"host"` and `"inprocess"` are no longer sent.
* If `relay.json` exists but is invalid: `relay.configured: true, connected: false` and the reason in
  `relay.lastError`.
* Log lines are INFO/WARN/ERROR only, redacted when stored: the token, the relay key, pairing codes, device
  tokens (`d_….…`), `#pair=` links, `#token=` links,
  `?token=` / `?key=` values, `Bearer` values and JSON `"token"`/`"key"` fields become `[redacted]`. The
  final `/status` and self-test text is scrubbed of the token and relay key again before sending.
* Phone connections are logged at INFO, scope `server`:
  `phone connected: ip=<ip> via=<relay|direct> client=<client>` and `phone disconnected: ip=<ip> after <n>s`.

**`POST /status/selftest`** — also requires the header `X-TermPocket-Monitor: 1` (CSRF guard; without
it → `403`). Body ignored. One run at a time (concurrent callers share it), ≤ 15 s in total (budget
14.5 s). Returns `{ "ok": bool, "steps": [ { "name": "…", "ok": bool, "ms": n, "detail": "…" } ] }`:

1. local `GET /healthz`;
2. local WebSocket `/ws`: `auth` with the real token, then a `sys.info` round trip;
3. if `publicUrl` is set: `GET <publicUrl>/healthz` (must say `pcOnline: true` when the relay is configured);
4. WebSocket to `<publicUrl>/ws` with `Origin: <publicUrl>`, `auth`, `sys.info` — the real phone path end to end.

With a `machineId` (M3, relay 1.1) both public steps add `?m=<machineId>` and step 3 reads `online` (falling back
to `pcOnline`). The self-test's socket is marked, so it keeps the master token while legacy pairing is off.

Without `publicUrl` steps 3–4 are replaced by one passing step "Public access: skipped". The self-test's
sockets authenticate with a one-time marker as `client` (issued and recognised by this process only),
so they are left out of `/status` `phones` and logged as `client=selftest` / `(self-test)`.

**`GET /monitor`** (and `/monitor/`, `/monitor/monitor.css`, `/monitor/monitor.js`, `/monitor/icon.svg`)
— the dashboard, four files built into the front door from `crates/tp-door/assets/monitor/` (a fixed file
list; the 1.x agent served the same files from `agent/monitor/`, re-read per request) with
`Cache-Control: no-store` and a strict CSP (`default-src 'none'`; scripts, styles and fetches to
`'self'` only). It is not part of the PWA: `web/sw.js` bypasses `/status` and `/monitor` and never
caches them. It polls `/status` every 2 s.

## 3. WebSocket envelope (both `/ws` and `/vscode`)

All text frames are JSON. Both sides may send requests (symmetric RPC). Ids are per-sender integers.

| kind     | shape |
|----------|-------|
| request  | `{"t":"req","id":7,"m":"pty.create","p":{...}}` |
| response | `{"t":"res","id":7,"ok":true,"r":<any>}` or `{"t":"res","id":7,"ok":false,"e":"human message"}` |
| event    | `{"t":"evt","ev":"pty.data","p":{...}}` |

Binary frames (agent → phone only): byte 0 = type. `0x01` = screen frame:
`[0x01][u32 BE seq][u16 BE monitorIndex][...JPEG bytes]`.

Unknown method → `ok:false, e:"unknown method: <m>"`. Handler exceptions → `ok:false, e:err.message`.
An error response may also carry a machine-readable `code` (`^E_[A-Z_]+$`, e.g. `"E_CONFLICT"`) and, only
together with a code, `data`: `{"t":"res","id":7,"ok":false,"e":"…","code":"E_CONFLICT","data":{…}}`
(§10.5). `e` stays the human message; clients that only read `e` are unaffected. Node error codes such as
`ENOENT` are never sent.
Server pings every 25 s (ws ping); dead sockets terminated.

## 4. Phone socket `/ws`

First message MUST be `{"t":"req","id":1,"m":"auth","p":{"token":"…","client":"pwa"}}` within 10 s,
else close 4401 (M3: or `pair.exchange`, §10.2 and §10.13). Wrong token → `ok:false,e:"bad token"` then close
4401. Success result:

```json
{ "version":"0.1.0", "hostname":"PC", "platform":"win32", "user":"…",
  "features":["pty","vscode","sys","screen","input"] }
```

Protocol 2 (§10.2, §10.6) adds an optional `device` name to the params and `protocol`, `machineId` and
`clientId` to the result; with the desktop app's file services `features` changes at run time
(`features.changed`).

### 4.1 PTY sessions (full interactive terminals)

Session object:
```json
{ "id":"p1", "title":"PowerShell", "shell":"powershell.exe", "cwd":"E:\\x", "cols":120, "rows":30,
  "pid":1234, "createdAt":1732100000000, "exited":false, "exitCode":null,
  "mirror": null | { "windowId":"…" }, "ws": null | "3f9a0c1d2e4b5a69" }
```

`ws` (desktop engine with the file services, §10.11) is the workspace the terminal belongs to, or `null`.
Agents without the file services leave it out; clients treat a missing `ws` as `null`.

| method | params | result |
|---|---|---|
| `pty.list` | `{ws?}` | `Session[]` (with `ws`: only that workspace's terminals, §10.11) |
| `pty.create` | `{shell?, args?, cwd?, cols?, rows?, title?, vscodeWindowId?, ws?}` | `Session` (if `vscodeWindowId` → also opened as a mirrored terminal in that VS Code window, see §5.3; with `ws`, `cwd` defaults to the workspace's first root and a relative `cwd` is resolved against it, §10.11) |
| `pty.shells` | `{}` | `{shells: [{id, label, path, args}], default, defaultShell}`: the shells of this PC for the New Terminal menus (app services only; an older PC answers "unknown method"). Windows: `powershell` (Windows PowerShell, `powershell.exe`), `pwsh` (PowerShell 7, when installed), `cmd` (Command Prompt), `gitbash` (Git for Windows' `<Git>\bin\bash.exe`, found through the registry's `GitForWindows` `InstallPath`, the Program Files folders or the `git.exe` on PATH), `wsl` (when `wsl.exe` exists). macOS / Linux: `zsh`, `bash`, `fish` from `$SHELL` and `/etc/shells`. `path` is what `pty.create {shell}` takes, `args` what it starts with when `pty.create` gives none (informational: pass only `shell`, so PowerShell keeps its folder integration). `defaultShell`: the shell a `pty.create` without `shell` starts (`config.defaultShell`, else the OS default); `default`: the `id` of that entry, or `null` (a custom program; a bare `bash.exe` is WSL's, never Git Bash) |
| `pty.setDefaultShell` | `{shell}` (a path or program name, ≤1024 chars, no control characters, one pair of surrounding quotes dropped; `null` or `""` = `powershell.exe`) | `{defaultShell}`: writes `defaultShell` into config.json (the engine's atomic writer; every other key is kept). E_BADPARAM for an unusable `shell` |
| `pty.assign` | `{id, ws}` (`ws` a workspace id, or `null`) | `Session`: moves the terminal into that workspace ("Move to this Folder") or out of every workspace; needs the file services (§10.11) |
| `pty.attach` | `{id}` | `{session, buffer}` — `buffer` = scrollback string (the terminal host's raw ring, last 256 KiB, trimmed from the front; §10.17 adds `since` / `viewer`). After this the client receives `pty.data` for that id. |
| `pty.detach` | `{id}` | `true` |
| `pty.input` | `{id, d}` | `true` |
| `pty.resize` | `{id, cols, rows}` | `true` |
| `pty.kill` | `{id}` | `true` |
| `pty.rename` | `{id, title}` (or `{id, reset:true}`, feature `ptyTitle`, §10.17) | `true` |

Events: `pty.data {id, d}` (only to attached clients and the mirroring VS Code window; batch output
every ≤16 ms per session), `pty.exit {id, exitCode}` (to all phones), `pty.changed {sessions: Session[]}`
(to all phones, on create/exit/kill/rename/resize). Exited sessions stay listed (with `exited:true`) until
killed/removed via `pty.kill`. Defaults: shell `config.defaultShell` (read by the services; else
`powershell.exe -NoLogo` on Windows and the login shell on macOS), cwd = user home, 120×30. The terminal host
builds each shell's environment (the user's own, not the engine's) and adds `TERM=xterm-256color`,
`COLORTERM=truecolor` and `TERMPOCKET_PTY=<uid>` (§10.18).
Git Bash (Windows: a path to a `bash.exe` outside `System32`, `Sysnative`, `SysWOW64` and `WindowsApps`,
where WSL's launcher lives; a bare `bash.exe` is WSL's) starts as a login shell like VS Code starts it:
`--login -i` when `pty.create` gives no `args`, with `CHERE_INVOKING=1` so its profile stays in `cwd`; its
default title is `Git Bash`. On macOS / Linux a chosen `zsh`, `bash` or `fish` without `args` gets `-l` from
the services (the defaulted login shell always had it).

**Terminals v2 (feature `pty2`, §10.17).** With the app's terminal host, termpocket-ptyd, a terminal's `id` and
`createdAt` persist across reboots: after a restart or a crash it comes back **dormant** (its last screen,
read-only, until it is restarted with `pty.restore`) or is restarted by itself, in its last folder and with its
folder link (`ws`). §10.17 also adds snapshots and deltas on attach (`since`, `viewer`), the size owner,
`pty.setVisible`, Claude tabs and `pty.policy`. Clients that ignore the new keys keep working.

**Durable sessions (M5: the app's terminal host).** Terminals do not live in the front door. In the desktop
app the file services (tp-services) own the `pty.*` methods and run the terminals in **termpocket-ptyd**, a
long-lived terminal host (§10.18). The front door (`crates/tp-door`, §7) forwards every `pty.*` call to the
services over its in-process link (§10.12) and keeps only a cache of the session list (`ptyfacade.rs`; up to
M7 the Node engine did the same over the services pipe). So a terminal — e.g. a long Claude Code session —
keeps running when the front door exits, crashes, is updated or restarted; the table above is unchanged:
* `pty.list` is answered from the front door's cache.
* While tp-services runs but its terminal host is reconnecting, every other call fails with `E_PTYHOST`
  "terminal host is reconnecting; try again in a moment" (the Node engine answered `E_NOSVC` with the same
  text while its services pipe was down, up to M7). When the host is back, the front door re-reads the list and
  sends `pty.resync {id}` to the clients that were attached: they attach again (with `since`, §10.17).
* The 1.x agent run without the app has no terminals: `pty.list` → `[]` and every other `pty.*` call fails with
  `E_NOSVC` "terminals need the TermPocket app".
* When ptyd cannot be started there are no terminals (`/status` `ptyHost.mode:"none"` with `lastError`, §2.1).
  M5 ran a Node fallback host then (terminals v1, without `pty2`); desktop app M6b removed it (m5 D3).
* Stopping, restarting or updating the engine or the services never ends a terminal. ptyd ends them only on the
  authenticated `shutdown` op (the app's "Quit and end all terminals", the uninstaller, tests) or when the
  user's session ends (then they come back after the next logon, §10.17).

### 4.2 VS Code (relayed to an extension window)

| method | params | result |
|---|---|---|
| `vsc.windows` | – | `Window[]` where `Window = {windowId, name, folders:string[], vscodeVersion, focused, connectedAt}` |
| `vsc.call` | `{windowId, m, p}` | whatever the extension returns for method `m` (§5.2); timeout 30 s → error `"vscode timeout"`; unknown window → error `"vscode window not connected"` |

Events to phones: `vsc.windows {windows: Window[]}` on connect/disconnect/update; and every extension
event is forwarded as `vsc.event {windowId, ev, p}`.

### 4.3 System (`sys.*`, `proc.*`, `power`, `clip.*`)

| method | params | result |
|---|---|---|
| `sys.info` | – | `{hostname, user, os, release, arch, uptimeSec, cpuModel, cpuCount, cpuLoad /*0..100, sampled over ~0.5s*/, memTotal, memFree, battery: null \| {percent, charging}, ips: string[], monitors: Monitor[]}` |
| `proc.list` | `{sort?: "mem"\|"cpu"\|"name", limit?: number /*default 150*/}` | `[{pid, name, memMB, cpuSec, title}]` (title = main window title or "") |
| `proc.kill` | `{pid, force?}` | `true` |
| `power` | `{action: "lock"\|"sleep"\|"hibernate"\|"shutdown"\|"restart"\|"logoff"\|"cancel"}` | `true` (shutdown/restart use a 30 s delay `shutdown /s /t 30` so `cancel` = `shutdown /a` can abort; `hibernate` = `shutdown /h`, sent after the reply) |
| `clip.get` | – | `{text}` |
| `clip.set` | `{text}` | `true` |
| `sys.open` | `{target}` | `true` — opens a URL / file / folder / program with the default handler (`Start-Process`). |

### 4.4 Screen & input

`Monitor = {index, name, x, y, width, height, primary}` (physical pixels, virtual-desktop coordinates).

| method | params | result |
|---|---|---|
| `screen.monitors` | – | `Monitor[]` |
| `screen.start` | `{monitor?:0, fps?, quality?, maxWidth?}` | `{monitor: Monitor, fps, quality, maxWidth, stopped?: true}` — starts streaming binary frames to THIS client. Calling again updates settings. A `screen.stop` (or the socket closing) that arrives while the start is still resolving its monitor cancels it: no stream is created and the result has `stopped:true`. |
| `screen.ack` | `{seq}` | `true` — client rendered frame `seq`. Agent keeps ≤ 2 un-acked frames in flight per client (flow control); skips capture while blocked. |
| `screen.stop` | – | `true` (also automatic on socket close) |
| `screen.snapshot` | `{monitor?, quality?, maxWidth?}` | `{mime:"image/jpeg", data:"<base64>", width, height}` |
| `input.mouse` | `{monitor, x, y, action, button?, delta?}` — `x,y` normalized 0..1 within the monitor; `action`: `move`\|`click`\|`dblclick`\|`down`\|`up`\|`scroll`; `button`: `left`\|`right`\|`middle` (default left); `delta`: scroll wheel notches, +up/-down | `true` |
| `input.key` | `{key, mods?: ("ctrl"\|"alt"\|"shift"\|"win")[]}` — `key` is a name: `Enter, Escape, Tab, Backspace, Delete, Up, Down, Left, Right, Home, End, PageUp, PageDown, Space, F1..F12, Insert, PrintScreen` or a single character `a`-`z`, `0`-`9` | `true` |
| `input.text` | `{text}` | `true` — types Unicode text via `SendInput` + `KEYEVENTF_UNICODE` (`\n` → Enter) |

Frame pipeline: capture monitor → if `maxWidth` < width, scale down (keep aspect, high-quality bilinear) →
compare with previous frame for that client's settings (cheap hash, e.g. sampled pixels or MD5 of bytes);
if unchanged, don't send (but re-check at the fps rate; send at least one frame every 5 s as keep-alive)
→ JPEG at `quality` → binary frame. Defaults from `config.screen` (fps 2, quality 50, maxWidth 1280).
Clamp: fps 0.2..10, quality 10..90, maxWidth 320..3840. Only capture while ≥1 client is streaming.

## 5. VS Code socket `/vscode` (extension ⇄ agent)

### 5.1 Handshake (mutual challenge-response — the raw token never goes on the wire)

Whatever listens on the agent port may not be the agent (e.g. another local user's process while the agent
is down), so the agent proves it knows the token first, and the extension then proves it too:

1. Extension → `{"t":"req","id":1,"m":"hello.challenge","p":{"nonce":"<cn>"}}` — `cn` = 32 random bytes,
   base64url (agent accepts 22–128 chars of `[A-Za-z0-9_-]`, else error + close 4401).
2. Agent → `{"t":"res","id":1,"ok":true,"r":{"nonce":"<sn>","proof":"<HMAC(token, "termpocket-agent\n"+cn+"\n"+sn)>"}}`
   (`sn` = 32 random bytes base64url; HMAC = HMAC-SHA256 keyed with the UTF-8 token, base64url).
3. Extension verifies the proof (constant time). If it is wrong it closes the socket, sends nothing else and
   reports "the server … could not prove it is the TermPocket agent" (retrying with the normal backoff).
4. Extension → `{"t":"req","id":2,"m":"hello","p":{"proof":"<HMAC(token, "termpocket-ext\n"+sn+"\n"+cn)>",
   "windowId","name","folders","vscodeVersion","pid"}}` → agent `ok:true, r:{version}`, or
   `ok:false,e:"bad token"` + close 4401 (counts as a failed auth, §1).

The two labels make the proofs direction-specific (no reflection). The whole handshake shares the 10 s auth
deadline. Until `hello` succeeded the extension answers any agent request with `ok:false,e:"not
authenticated"` and ignores events. For older extensions the agent still accepts a first `hello` carrying
`token` (raw); after a `hello.challenge` only a `proof` is accepted.
`windowId` = random UUID generated once per extension activation. After `hello` the extension may send
`{"t":"evt","ev":"window.update","p":{name,folders,focused}}` when folders/focus change.
Extension reconnects with backoff 1 s → 30 s max forever while VS Code is open; status bar item shows
`$(remote) TermPocket` (connected) / `$(debug-disconnect) TermPocket` (disconnected); clicking it shows a
quick pick: Reconnect / New mirrored terminal / Make new terminals phone-visible (§5.2 `settings.mirrorDefault`) /
Show pairing info (agent URL & config path).

### 5.2 Methods the agent calls on the extension (`vsc.call` relays `m` and `p` verbatim)

Every handler answers well inside the agent's 30 s `vsc.call` timeout: slow file systems, a hung provider or a slow git hook end in a clear error, never a silent hang.
Paths are absolute file-system paths (Windows style OK). Relative paths resolve against the first
workspace folder. Non-file documents are reported as Uri strings (`untitled:Untitled-1`,
`vscode-userdata:/c%3A/…/settings.json`, `git:/…`); any `scheme:` prefix of 2+ characters is parsed back
as a Uri. A result whose JSON frame would exceed 15 MB is answered with `ok:false, e:"result too large …"`
(the agent's socket limit is 16 MB and an oversized frame would drop the whole window connection).

| m | params | result |
|---|---|---|
| `workspace.info` | – | `{name, folders:[{name,path}], activeFile: string\|null}` |
| `terminals.list` | – | `[{tid, name, pid, hasShellIntegration, isMirror, ptyId, cwd: string\|null, active}]` — `tid` = stable string id the extension assigns per `vscode.Terminal` (WeakMap/Map) |
| `terminals.create` | `{name?, cwd?, mirror?: true}` | if `mirror` (default **true**): extension asks agent `pty.create` (§5.3) and returns `{tid, ptyId}`; else creates a normal `vscode.window.createTerminal` and returns `{tid}` |
| `terminals.sendText` | `{tid, text, addNewLine?: true}` | `true` |
| `terminals.exec` | `{tid, command}` | `{execId}` — uses `terminal.shellIntegration.executeCommand` if available, else `sendText` and returns `{execId:null}` |
| `terminals.history` | `{tid}` | `[{execId, commandLine, cwd, startedAt, endedAt, exitCode, output}]` (last 50 executions per terminal, `output` capped to 64 KB each, ANSI kept) |
| `terminals.show` | `{tid}` | `true` |
| `terminals.dispose` | `{tid}` | `true` |
| `terminals.attach` | `{tid, aid?, replaces?}` | `{tid, buffer, cols, rows, capturing, since, truncated, running, hasShellIntegration, isMirror, ptyId, aid, note?, snapshot?}` — `snapshot` (v0.5, see §5.2.1 Snapshot): `{text, cols, rows, lines, at}` = what the terminal shows right now, or `null` (not needed / turned off / failed); absent for mirrors and from older extensions. **Live view** of an ordinary terminal (§5.2.1): `buffer` = the terminal's raw output ring (ANSI kept), `cols`/`rows` = the VS Code terminal's size (`null` if unknown), `capturing` = output of this terminal can currently be read, `since` = ms timestamp the extension started watching it (`null` without shell integration / for mirrors), `truncated` = older output was dropped from the ring, `running` = a shell-integration execution is in progress, `note` = text to show the user when something is missing, `aid` = id of this attachment (the client's `aid` — a string of 1–64 chars — or one generated for a client that sent none; `null` for a mirror). Starts (or joins) the `term.raw` stream for `tid`; attaching again with an `aid` that is already attached, or with `replaces: <older aid>`, does not add a second attachment (§5.2.1 Lifetime). For a mirrored terminal nothing is streamed: `isMirror:true, ptyId, capturing:false, buffer:""` (use the agent PTY, §4.1) |
| `terminals.snapshot` | `{tid}` | `{text, cols, rows, lines, at}` (v0.5) — the terminal's current screen + scrollback as plain text (no colours; `\n` line ends; trailing spaces and trailing blank lines removed), `cols`/`rows` its size (`null` if unknown), `lines` = number of lines in `text`, `at` = ms timestamp. Works for any terminal, mirrored ones too. Errors: snapshots turned off (`termpocket.terminalSnapshot: false`), terminal closed, or it could not be taken in time (§5.2.1 Snapshot) |
| `terminals.detach` | `{tid, aid?}` | `true` — ends the attachment `aid` (without `aid`: one attachment of `tid`, preferably one that was attached without an `aid`); unknown/closed `tid` or unknown `aid` → still `true` |
| `terminals.keepalive` | `{tid, aid?}` | `{attached}` — renews the lease of attachment `aid` (without `aid`: of every attachment of `tid`); `attached:false` means it already expired → call `terminals.attach` again |
| `terminals.input` | `{tid, d, aid?}` | `true` — `terminal.sendText(d, false)`: raw keystrokes, nothing appended (`"\r"` = Enter, `"\x03"` = Ctrl+C, `"\x1b[A"` = ↑ …); also renews the lease of `aid` (without `aid`: of every attachment of `tid`) |
| `settings.get` | – | `{mirrorDefault, mirrorProfile, overriddenBy?}` — `mirrorDefault` = the USER setting `terminal.integrated.defaultProfile.<this OS>` names `mirrorProfile` (`"TermPocket (mirrored)"`, the profile this extension contributes, §5.3); `overriddenBy` = `"workspace"` / `"workspaceFolder"` when that window's workspace settings set a different value, which wins over the user setting there (never written by the extension) |
| `settings.mirrorDefault` | `{enable: boolean}` | `{enabled, overriddenBy?}` — sets (`enable:true`) or clears the USER-level (`ConfigurationTarget.Global`) `terminal.integrated.defaultProfile.windows` / `.osx` / `.linux` to `"TermPocket (mirrored)"`, so every NEW VS Code terminal is a mirrored one (full live view on the phone, §5.3). Existing terminals are not changed. Turning it off only clears values that still name the profile and restores the user's previous value. Same as the command **TermPocket: Make new terminals phone-visible (mirrored)** (`termpocket.mirrorDefault`) |
| `fs.list` | `{path?}` (default first workspace folder) | `{path, entries:[{name, type:"file"\|"dir"\|"symlink", size, mtime}], truncated?, total?}` dirs first, then alpha (numeric, case-insensitive). Always answers within 20 s: `size`/`mtime` stats still running after 3 s are abandoned (those entries keep `0`); more than 10 000 entries → the first 10 000 + `truncated:true, total`; no `path` in a window without a folder → error `this VS Code window has no folder open …` |
| `fs.read` | `{path}` | `{path, content, languageId, size, mtime, isDirty, truncated, binary, encoding?}` — if the doc is open in VS Code use the **document text** (unsaved edits); cap 2 MB; binary detection (NUL byte in first 8 KB) → `binary:true, content:""`. Files not open are decoded strictly: `encoding` = `"utf8"`, `"utf8bom"` (BOM not part of `content`) or `"windows-1252"` (not valid UTF-8: shown decoded as Windows-1252; clients treat it as read-only). Non-`file:` files (remote windows) over 2 MB are not read at all → `content:"", truncated:true`. |
| `fs.write` | `{path, content}` | `true` — if the document is open: replace full range via `WorkspaceEdit` then `document.save()` (an **untitled** document is only edited, never saved: that would open a Save As dialog on the PC); else `workspace.fs.writeFile` (creates file), keeping a UTF-8 BOM the file had; a file that is not UTF-8 (legacy code page / binary) is refused with an error instead of being re-encoded |
| `fs.search` | `{query, max?: 50}` | `string[]` absolute paths — `workspace.findFiles('**/*' + query + '*', '**/{node_modules,.git}/**', max)` (case as VS Code does); cancelled with a clear error after 20 s |
| `fs.stat` | `{path}` | `{path, exists:false}` or `{path, exists:true, type:"file"\|"dir"\|"symlink", size, mtime, ctime, readonly}` (v0.4) |
| `fs.mkdir` | `{path}` | `{path}` — new folder, parents created too; anything already at `path` → error `… already exists` (v0.4) |
| `fs.rename` | `{from, to, overwrite?: false}` | `{from, to}` — rename / move through a `WorkspaceEdit.renameFile` (open editors, dirty text included, follow the file; rename participants such as TypeScript's import updates run and may ask on the PC); falls back to `workspace.fs.rename` when the edit is refused. Errors: `from` missing, `to` exists (unless `overwrite`), `from` is or contains a workspace folder. A case-only rename is allowed (v0.4) |
| `fs.delete` | `{path, recursive?: false, useTrash?: true}` | `{path, trash}` — `workspace.fs.delete` to the OS trash by default; a non-empty folder needs `recursive:true` (error `… is a folder that is not empty: pass recursive:true`); a path that is or contains a workspace folder, or a drive / file-system root, is refused; when the trash is unavailable it errors instead of deleting permanently (pass `useTrash:false` for that) (v0.4) |
| `editor.open` | `{path, line?, column?, preview?}` | `true` — `showTextDocument` and reveal |
| `editor.tabs` | – | `[{label, path\|null, group, isActive, isDirty, isPinned}]` from `window.tabGroups` |
| `editor.active` | – | `{path, languageId, line, column, selectionText}` or `null` |
| `editor.save` | `{path?}` (omit → `workspace.saveAll(false)`) | `true`; an untitled document → error (it needs a file name chosen on the PC) |
| `editor.close` | `{path}` | `true`; a tab with unsaved changes → error (closing it would raise a modal "Save changes?" dialog on the PC) |
| `diagnostics.list` | `{path?}` | `[{path, severity:"error"\|"warning"\|"info"\|"hint", message, line, column, endLine, endColumn, source, code, tags?}]` (cap 500, most severe kept; 1-based line/column; `endLine`/`endColumn` = end of the range, exclusive like VS Code's — v0.4; `tags` ⊆ `["unnecessary","deprecated"]`, only when present) |
| `commands.list` | `{filter?}` | `string[]` (`vscode.commands.getCommands(true)` filtered, cap 300) |
| `commands.list` | `{withTitles: true, query?, max?: 300}` (v0.4; `filter` is accepted as an alias of `query`) | `[{id, title, category: string\|null, keybinding?}]` — what VS Code's Command Palette shows: titles/categories from every installed extension's `contributes.commands` (built-in ones included; commands hidden with `menus.commandPalette` `when:"false"` and unresolved `%nls%` titles are left out) plus a curated map of ~120 common built-in `workbench.action.*` / `editor.action.*` commands (listed only when registered in that VS Code). `keybinding` = default key in VS Code's display form (`"Ctrl+Shift+P"`, chords `"Ctrl+K Ctrl+S"`) from `contributes.keybindings` or the curated map — the user's `keybindings.json` is not visible to extensions. No `query`: sorted by `"Category: Title"`. With `query` (every whitespace-separated word must occur in the label or the id; title-prefix matches first), untitled internal commands are searchable too (`title` = id). `max` 1–5000. Older extensions ignore `withTitles` and answer `string[]`: clients accept both |
| `commands.run` | `{command, args?: any[]}` | `{result}` — result JSON-safe (try `JSON.parse(JSON.stringify(r))`, else `String(r)`) |
| `git.status` | – | `{available:false, reason, repos:[]}` (no Git extension in this window's extension host — e.g. a remote window —, `git.enabled:false`, still starting) or `{available:true, repos:[Repo]}`; `Repo = {root, branch: string\|null, detached, commit: string\|null, upstream: "remote/name"\|null, ahead: number\|null, behind: number\|null, message /*the SCM input box*/, changes: Change[], truncated?}`; `Change = {path, status:"M"\|"A"\|"D"\|"R"\|"C"\|"U"\|"!", staged: boolean, originalPath? /*R, C*/, conflict?: true /*status "!"*/}` in VS Code's group order: merge conflicts, staged (index), changes (working tree), untracked (`U`). A file both staged and modified appears twice (`staged:true` and `staged:false`). Cap 5000 changes per repository (`truncated:true`). Uses the built-in Git extension API (`vscode.git` `getAPI(1)`), activating it on first use. That extension only re-reads the repository while its window is focused, so in an unfocused window `git.status` first asks the repositories to refresh (at most every 2 s) (v0.4) |
| `git.show` | `{path, ref?: "HEAD"}` | `{path, ref, exists, content, binary, truncated}` — the file at `ref` (`repository.show`); `ref:"~"` = the index (staged) version. Not in `ref` (new / untracked file, no commits yet) → `exists:false, content:""`; NUL in the first 8 KB → `binary:true, content:""`; cap 2 MB (`truncated`) (v0.4) |
| `git.stage` | `{paths: string[]}` | `true` — `repository.add` (`git add -A -- paths`), grouped per repository; a path outside every open repository → error (v0.4) |
| `git.unstage` | `{paths: string[]}` | `true` — `repository.revert` (`git reset -q HEAD -- paths`: the API's "revert" unstages; the working tree is untouched) (v0.4) |
| `git.discard` | `{paths: string[]}` | `{discarded: string[], skipped: string[]}` — VS Code's **Discard Changes** (`repository.clean`): tracked files are restored from the index, untracked files are deleted (to the trash while `git.discardUntrackedChangesToTrash` is on, VS Code's default). Only paths with working-tree / untracked changes are touched; the others (e.g. only staged) come back in `skipped`. Irreversible for tracked files: clients confirm first (v0.4) |
| `git.commit` | `{message, all?: false, root?}` | `{root, commit /*new HEAD sha or null*/}` — `repository.commit(message.trim(), {all: all ? 'tracked' : false})` (`all` = `git add -u` first: changes to tracked files only, never untracked files); nothing staged (or, with `all`, no tracked change) → error; several repositories → pass `root` (else the only one with changes is used). Answers within 25 s even when hooks / signing are slow (the error says it may still complete) (v0.4) |

Events extension → agent (agent forwards to phones as `vsc.event {windowId, ev, p}`):

* `terminals.changed {terminals}` — on open/close/change of active terminal/shell-integration change
* `term.exec.start {tid, execId, commandLine, cwd}`
* `term.exec.data {tid, execId, d}` — streamed from `execution.read()` (batched ≤50 ms)
* `term.exec.end {tid, execId, exitCode}`
* `editor.changed {active, tabs}` — on active editor / tab changes (debounce 300 ms)
* `diagnostics.changed {errors, warnings}` — counts, debounce 1 s
* `term.raw {tid, d}` — raw output of an attached terminal (batched ≤30 ms, early flush at 256 K chars), §5.2.1
* `term.dims {tid, cols, rows}` — an attached terminal's VS Code size changed
* `term.detached {tid, aid, reason:"idle"}` — attachment `aid` of `tid` expired (no attach/keepalive/input for it for 10 min)
* `settings.changed {mirrorDefault, mirrorProfile}` — `settings.mirrorDefault` or the user changed the default profile
* `git.changed {available, repos:[{root, branch, ahead, behind, changes /*count*/}]}` — a repository's state changed (status, HEAD, index…) or a repository was opened / closed (debounce 500 ms); clients re-fetch `git.status`. Flows once the Git extension runs (the extension looks for it during the first minute after start-up, otherwise from the first `git.*` call). In an unfocused window, file changes in the workspace trigger such a refresh too (debounced 800 ms); a self-triggered refresh that changed nothing is not announced (v0.4)

`execId` = extension-assigned string. Shell-integration events: `window.onDidStartTerminalShellExecution`,
`window.onDidEndTerminalShellExecution`, `window.onDidChangeTerminalShellIntegration`
(guard each with `typeof … === 'function'`).

#### 5.2.1 Live view of ordinary VS Code terminals (`terminals.attach`, v0.3 addition, backwards compatible)

* **Source.** VS Code's stable API gives an extension a terminal's output only through shell integration:
  `execution.read()` of every `onDidStartTerminalShellExecution` (called synchronously inside the event —
  VS Code delivers only data that arrives after the first `read()`). The extension concatenates the output
  of all executions of a terminal, in arrival order, into a per-terminal raw ring (default 512 K UTF-16
  characters, user setting `termpocket.liveBufferKB`, 64–8192), trimmed from the front at a line start when
  one is near and never inside an ESC sequence or a surrogate pair. The prompt and keystrokes typed at the
  prompt are **not** readable (no stable API); instead a dim line `ESC[2m$ <commandLine>ESC[22m\r\n` is
  inserted before each execution's output. Inside a running program (e.g. a TUI such as Claude Code)
  everything it draws, including the echo of typed keys, is in the stream. `terminals.history` is
  unchanged (no synthetic lines).
* **Not capturable** (`capturing:false` + `note`): no shell integration in that terminal (cmd.exe, shell
  integration disabled, …); a terminal that was already open when the extension started (e.g. restored
  after a window reload) until the first execution is seen — a program that was already running then
  cannot be streamed until it is started again (its current screen is still shown, see Snapshot below). Mirrored terminals are always fully visible (§5.3),
  hence the "Make new terminals phone-visible" switch (`settings.mirrorDefault`).
* **Dims.** `cols`/`rows` come from `terminal.dimensions` (a stable getter; polled every second while
  attached) and `window.onDidChangeTerminalDimensions` where the host allows it (proposed API in stable VS
  Code — subscribing throws there, which is caught). Clients keep their xterm at exactly `cols`×`rows`
  (never resize the PC's terminal; scale the font instead) and apply `term.dims` as it comes. Output
  written before a size change is flushed before the `term.dims` event.
* **Streaming / ordering.** `term.raw` is sent only for tids with ≥1 active attachment (the agent forwards
  it to all phones as `vsc.event`). On `terminals.attach` the extension first flushes pending output to
  phones already attached, then snapshots the ring, so `buffer` + every `term.raw` received *after* the
  attach response = the exact stream. A client therefore ignores `term.raw` for a tid until its attach
  result arrived, writes `buffer`, then appends `term.raw`.
* **Lifetime.** Each attachment has an id `aid`, chosen by the client (a fresh random one per
  `terminals.attach` call; clients that send none get a generated one, and a `detach` without `aid` ends
  one of those first). The stream for a tid runs while it has ≥ 1 attachment. Each attachment has its own
  lease of **10 minutes**, renewed by `terminals.attach`, `terminals.keepalive {tid, aid}` and
  `terminals.input {…, aid}`; when it runs out that attachment is dropped and
  `term.detached {tid, aid, reason:"idle"}` is sent, so a phone that vanished without detaching (crash,
  lost network) stops costing bandwidth at the latest 10 minutes later, while phones that keep their
  leases are not affected. A client that keeps a live view open sends `terminals.keepalive {tid, aid}`
  every ≤ 4 minutes and re-attaches when it answers `attached:false` or a `term.detached` names its `aid`
  (or names none). A client whose own connection to the agent dropped does not know whether its
  attachment survived: it re-attaches with `replaces: <its previous aid>` (the old attachment is dropped,
  no second one is added), or — if the view is no longer on screen when it is back online — detaches that
  previous `aid`. Every attachment gets at most one `detach`. All attachments are dropped when the
  extension's agent connection goes down; clients re-attach after the window reconnects (new
  `connectedAt`). Clients detach when the view is closed, switched away from, or the page is hidden.
  At most 32 attachments per tid are kept (the least recently renewed one is dropped beyond that).
* **Input.** `terminals.input {tid, d}` → `sendText(d, false)`; xterm's `onData` can be forwarded verbatim.
* **Snapshot ("load it exactly as running", v0.5).** The stable API has no way to read a terminal's buffer,
  so for output that was never captured the extension uses VS Code's own terminal commands
  (`src/snapshot.js`): remember `window.activeTerminal`; read the clipboard text; write a unique marker to
  the clipboard (so "copy did nothing" is detected); `terminal.show(true)` (preserveFocus) and wait (≤ 400 ms)
  until it is the active terminal; `workbench.action.terminal.selectAll`;
  `workbench.action.terminal.copySelection`; read the clipboard; then always
  `workbench.action.terminal.clearSelection`, write the previous clipboard text back and re-show the
  previously active terminal with preserveFocus. Snapshots are serialized (one at a time — they share the
  clipboard and the active terminal), every step is time-limited (whole run ≈ 1.2 s at most), only the
  clipboard's TEXT is restored, and the terminal panel becomes visible on the PC while it runs. User
  setting `termpocket.terminalSnapshot` (default `true`) turns it off.
  Because only text can be restored, the extension first asks the agent `clipboard.info` (§5.3) and takes
  NO snapshot when the clipboard holds anything else (an image, copied files, rich text — `restorable:false`);
  against an agent without `clipboard.info` it also skips the snapshot when the clipboard text reads as empty
  (it may be an image). The attach then has `snapshot:null`.
  `terminals.attach` takes a snapshot automatically — BEFORE it starts the attachment — when the terminal
  is not a mirror and `capturing` is false or the ring holds fewer than 4096 characters, and returns it
  as `snapshot` (when `capturing` is false, `note` then explains that the view shows the screen as it was
  and cannot update by itself). A client that gets a `snapshot` writes its `text` (`\n` → `\r\n`, into
  a reset xterm) **instead of** `buffer` (the snapshot already contains what the ring holds), then appends
  the `term.raw` stream as usual. A `null` snapshot means the extension already tried: do not ask again
  with `terminals.snapshot`; only an attach result without the key (older extension) may be followed by
  a separate `terminals.snapshot`. A "No commands yet" history is never the primary view.

### 5.3 Mirrored terminals (one PTY, visible in VS Code AND on the phone)

The PTY lives in the agent; VS Code shows it through a `vscode.Pseudoterminal`.

* Agent → extension request `mirror.open {session, buffer}` → extension creates
  `vscode.window.createTerminal({name: session.title, pty, iconPath: new ThemeIcon('remote')})`, on
  `open` writes `buffer`, returns `{tid}`. (Sent by the agent when a phone calls `pty.create` with
  `vscodeWindowId`, or when the extension itself requested `pty.create`.)
* Agent → extension events `mirror.data {ptyId, d}` and `mirror.exit {ptyId, exitCode}` (extension writes
  `\r\n[process exited with code N]\r\n` and fires `onDidClose` after the user presses a key or 3 s…
  simplest: keep the terminal open showing the message; closing it is up to the user).
* Extension → agent events: `mirror.input {ptyId, d}`, `mirror.resize {ptyId, cols, rows}`,
  `mirror.closed {ptyId}` (user closed the VS Code terminal → agent kills the PTY).
* Extension → agent request `clipboard.info {}` → `{formats: string[], restorable}` (v0.5): the Windows
  clipboard's format names (from the windows helper; never its text) and whether a text-only restore is
  faithful (`restorable` = every format is text-like: `UnicodeText`, `Text`, `OEMText`, `Locale`,
  `System.String` or clipboard-history flags; an empty clipboard is restorable). Error `clipboard not
  available` without the windows helper. Used by the terminal snapshot (§5.2.1).
* Extension → agent request `pty.create {cwd, title, cols, rows}` (the agent treats it as
  `vscodeWindowId = this window`, spawns the PTY, then sends `mirror.open` back) → result `Session`.
  **Order guarantee:** the agent writes the `pty.create` response *before* that `mirror.open`. The extension
  binds its own pending (lazy) terminal only by the session id from the response; a `mirror.open` for an
  unknown session that arrives while its request is pending belongs to someone else (a phone's
  `pty.create`, `terminals.create`) and gets its own terminal. If the user closed the terminal before the
  response arrived, the extension sends `mirror.closed` and answers that session's `mirror.open` with
  `{tid:null}` (no terminal is re-created).
* Resize policy: the most recent `pty.resize`/`mirror.resize` wins.
* Agent disconnect (v0.5 — the PTYs live in the terminal host, since M5 the app's termpocket-ptyd, §4.1, and
  survive the agent): the
  extension does NOT end its mirror terminals. Each running one gets a dim line
  `\r\n ESC[2m[TermPocket: reconnecting…]ESC[22m\r\n` and ignores input until it is re-bound (keystrokes typed
  meanwhile are dropped, never replayed later). Exited ones keep showing their exit line.
* Re-bind (v0.5): right after every successful `hello` (to the same or to a NEW agent process — the hello
  registers the window with that agent first) the extension sends the request
  `mirror.rebind {ptyIds: string[]}` with the `ptyId` of every mirror terminal it still has (running ones,
  exited ones, and terminals the user closed while the agent was unreachable). The agent answers
  `{sessions: [{ptyId, ok:true, session, buffer} | {ptyId, ok:false, gone, e}]}` (at most 200 ids; ids that
  are not strings are ignored): `ok` → that session is mirrored to this window again (`session.mirror =
  {windowId}`, `mirror.data` / `mirror.exit` flow from the reply on) and `buffer` = its scrollback at the
  moment of the reply; `gone:true` → no such session (the PTY was removed); `gone:false` → it
  exists but is shown by another window (`e:"shown in another VS Code window"`), or it is not a mirror of
  this window at all (`e:"not a mirrored terminal of this window"`: a phone's own terminal, or one mirrored
  elsewhere — only the window recorded in the session's `mirrorWindowId` may re-bind it), or another error.
  The extension then, per terminal: `ok` → write `ESC c ESC[3J` (full reset + clear scrollback) + `buffer`
  + any `mirror.data` for it that arrived while the request was in flight, so the VS Code terminal shows
  exactly what the PTY shows; state alive again (input flows, current size re-sent with `mirror.resize`),
  or the exit line if `session.exited`; not `ok` → `\r\n[process ended]\r\n` (or
  `\r\n[TermPocket: <e>]\r\n` when `gone:false`), terminal dead. Terminals closed while offline get
  `mirror.closed` after an `ok` re-bind (→ the agent kills the PTY). If the request fails the terminals stay
  "reconnecting" and are retried on the next connection. Against an older agent (`unknown method:
  mirror.rebind`) the old behaviour applies: `\r\n[TermPocket agent disconnected]\r\n`, terminal dead.
  The agent also accepts `mirror.rebind` from a window it already knew (its extension connection dropped,
  the agent did not restart) — the hub clears a window's mirrors when its socket closes.
* Extension contributes a terminal profile `termpocket.mirroredTerminal` ("TermPocket (mirrored)") via
  `window.registerTerminalProfileProvider` so the user can make every VS Code terminal phone-visible, and
  command `termpocket.newMirroredTerminal`. The profile provider returns `new vscode.TerminalProfile({name,
  pty})` with a pty that lazily requests `pty.create` on `open(dims)`.

## 6. PWA (`web/`)

* Files: `index.html`, `app.js` (entry), modules under `js/`, `styles.css`, `sw.js`,
  `manifest.webmanifest`, `icons/icon-192.png`, `icons/icon-512.png`, `icons/maskable-512.png`,
  `icons/icon.svg`, `vendor/` (xterm, filled by agent's vendor script — reference
  `vendor/xterm.js`, `vendor/xterm.css`, `vendor/addon-fit.js`; these are the UMD builds from
  `@xterm/xterm/lib/xterm.js`, `@xterm/xterm/css/xterm.css`, `@xterm/addon-fit/lib/addon-fit.js`, exposing
  globals `Terminal` and `FitAddon.FitAddon`).
* Connects to `wss://` or `ws://` + `location.host` + `/ws`. Token from `#token=` (then stored in
  `localStorage` and removed from the URL) or entered on the pairing screen. Reconnect with backoff; on
  reconnect re-attach open PTYs and resume screen stream.
* Bottom tab bar: **Terminals · Code · Screen · System**. Mobile-first (360–430 px wide), dark theme
  default, large touch targets, safe-area insets, works in landscape.
* Terminals tab: list of agent PTY sessions (+ "New terminal", optional "open in VS Code window X") and,
  per connected VS Code window, its terminals. Agent PTYs open in a full xterm view with an extra-keys row
  (Esc, Tab, Ctrl (sticky), Alt (sticky), ↑ ↓ ← →, Home, End, PgUp, PgDn, `|` `~` `/` `-`, ^C), font
  size ±, fit-to-screen (sends `pty.resize`), and a "command line" input box (type → Send appends `\r`).
  Mirrored VS Code terminals (`isMirror` + `ptyId`) open that agent PTY view.
  **Non-mirrored VS Code terminals open the live view** (`js/vsterm.js`) with two tabs, **Live · History**:
  - *Live* (default): an xterm whose grid is pinned to the VS Code terminal's `cols`×`rows` (from
    `terminals.attach`, then `term.dims`; 120×30 while unknown) — the PWA never resizes the PC terminal.
    The font is scaled so the columns fit the pane (measured cell width, then corrected against the
    rendered width; capped at 15 px; rows are fitted too unless that would go below 9 px). Pinch (touch),
    Ctrl+wheel and ± zoom past it (the pane then scrolls both ways and follows the cursor while typing);
    "Fit" returns to fit mode. A manual font size is remembered per layout (`vstermFont.phone` / `.desk`).
  - Seeded with the `terminals.attach` `buffer` (written into a reset xterm), then every `term.raw` for
    the tid is written as it arrives. `term.raw` received while this view has no completed attach is
    ignored (the extension flushes pending output *before* taking the snapshot, so snapshot + later
    events = the stream).
  - Input: xterm `onData` (physical keyboard on desktop, IME / soft keyboard on phones), the shared
    extra-keys row (sticky Ctrl/Alt, `js/termkeys.js`, same as the PTY view) and the command-line box
    (text + `\r`) all go to `terminals.input {tid, d}` raw, coalesced per ~6 ms (against an older
    extension: `terminals.sendText` with `addNewLine:false`). Desktop: Ctrl+C copies when text is selected.
  - Attached only while the Live tab is really on screen: switching to History, to another deck tab or
    app tab, or the page being hidden → `terminals.detach` after a 2.5 s grace period; shown again,
    reconnected to the agent (with `replaces` = the attachment from before the drop), or the VS Code
    window reconnected (new `connectedAt`) → attach again. While attached: `terminals.keepalive
    {tid, aid}` every 4 min (`attached:false` → attach again); a `term.detached` for this view's `aid`
    while still on screen → attach again. Closing the view detaches at once. When
    `settings.mirrorDefault` answers `overriddenBy`, the toast says the window's workspace settings
    pick another default profile.
  - When `capturing` is false or nothing was captured yet, a dismissible banner shows `note` with
    **Make new terminals phone-visible** (`settings.mirrorDefault {enable:true}` + a toast that existing
    terminals stay ordinary while new ones are mirrored with full history) and a "Ctrl+L" (redraw)
    button; the title chip reads `live` / `typing only` / `connecting…` / `offline` / `closed`. Output
    that starts flowing later clears that state.
  - Against an extension without `terminals.attach` (`unknown method`) the view opens on History and
    the Live tab shows an "update the extension" banner.
  - *History*: the former "exec log" (`js/execlog.js`, without its own header here): `terminals.history`
    + live `term.exec.*` blocks per command with exit-code badges, a command input (`terminals.exec`) and
    raw "send text". The row menu of the terminal list also opens it directly ("Command history").
  The settings sheet has a **Phone-visible VS Code terminals** switch (`settings.get` → `mirrorDefault`,
  changed with `settings.mirrorDefault`, sent to the focused — else first — connected window); the row
  menu of an ordinary terminal and the live view's menu offer the same action. Phone and desktop layouts
  both use this view (desktop: a deck tab keyed `vst:<windowId>:<tid>`; the deck calls `onDeactivate`
  on the tab it hides).
* Code tab: choose VS Code window → file browser (`fs.list`, breadcrumbs), search (`fs.search`), file
  viewer/editor (monospace textarea with line numbers, Save → `fs.write`, "Open on PC" → `editor.open`),
  open tabs (`editor.tabs`), Problems (`diagnostics.list`), command runner (`commands.list` filter +
  `commands.run`), Save all.
* Screen tab: monitor picker, quality preset (Low: fps 1/q 35/w 960 · Medium: 2/50/1280 · High: 4/65/1920),
  `<canvas>` render from binary frames via `createImageBitmap(blob)`, ack after draw. Pinch-zoom & pan
  (view transform, not server side). Modes: "Touch" (tap = click, double-tap = dblclick, long-press =
  right click, two-finger vertical drag = scroll) and "Trackpad" (drag moves a pointer, tap clicks).
  Keyboard button opens a hidden input → `input.text`; special keys row → `input.key`; Ctrl/Alt/Win
  modifiers. Shows fps/KB/s estimate. Stops streaming when tab hidden (`visibilitychange`).
* System tab: info cards (`sys.info`, refresh), processes (`proc.list`, search, sort, kill with
  confirm), power buttons (confirm dialogs; cancel-shutdown button), clipboard (get → copy to phone,
  set from phone), "Open on PC" (URL/path → `sys.open`).
* `sw.js`: cache-first app shell (all static files incl. vendor) with versioned cache name; never cache
  `/ws` or `/healthz`. `manifest.webmanifest`: name "TermPocket", short_name "TermPocket",
  display `standalone`, `start_url` "./", theme/background colours, the icons above (incl. a
  `purpose:"maskable"` one).

## 7. Module layout: the app's front door (`crates/tp-door`) and the test tooling (`agent/`)

**In the desktop app from M7 the front door is `crates/tp-door`** (lib `tp_door`, bin `tp-door`), in the app's
own process on its own tokio runtime (threads named `tp-door…`; a panic there ends only that task, D4 of the
M6–M7 plan). The app starts it with `tp_door::start(DoorConfig { web_root: <resources>/web, … })` (the front
door is its only mode since M7 phase C; M6's Proxy mode behind a Node engine is gone),
reads the managed lines of §10.3 through a callback instead of a stdout pipe, and passes `pair.decide` to
`Door::control`. Modules, by area:

```
crates/tp-door/
  src/lib.rs, door.rs     the API the host calls (start, Door::control / wait_ready / stop), runtime, supervision
  src/managed.rs          Serve mode: starts and stops the front door and the parts below in order (§10.3)
  src/lines.rs            the managed lines (`ready`, `pair`, `relay`, `fatal`, …) and other JSON lines
  src/opts.rs             argv of the `tp-door` binary, also used by `TermPocket engine --managed` (§10.3)
  src/config.rs           config.json (env overrides, token, machineId, allowedHosts, publicUrl; §1, §10.1)
  src/jsonfile.rs         order-preserving JSON for config.json and the other files, atomic writes
  src/log.rs, util.rs     the log line format and redaction (§2.1); small shared helpers
  src/http.rs             the listener (hyper, HTTP/1.1): routes, /healthz, upgrades of /ws and /vscode (§2)
  src/statics.rs          the PWA from the web root (`web/`): types, caching, ETag, traversal rules (§2)
  src/policy.rs, peer.rs  Host and Origin checks (§1.1); who the peer is (loopback, relay, Tailscale, proxy headers)
  src/wscodec.rs          the WebSocket server codec (RFC 6455)
  src/wsdeflate.rs        permessage-deflate for /ws (RFC 7692, §2)
  src/conn.rs             the envelope of §3 on one socket (requests, responses, events, binary frames)
  src/gate.rs, limiter.rs first message and auth of /ws and /vscode (§4, §5.1, §10.2); the failed-auth rate limit
  src/clients.rs          connected phones, browsers and VS Code windows; event routing
  src/methods.rs          the method table (§4, §10)
  src/devices.rs          devices.json and the devices.* methods (§10.13)
  src/pairing.rs, pairpage.rs  pairing codes and requests; the loopback /pair page with its QR code (§10.13)
  src/vscodehub.rs        the VS Code hub on /vscode (§4.2, §5)
  src/bus.rs              the in-process link to the file services (tp-services): calls, events (no services pipe)
  src/ptyfacade.rs        terminals as phones see them: forwards pty.* to the services, the session list cache (§4.1)
  src/monitor.rs, selftest.rs  /status, /status/selftest and /monitor (§2.1)
  src/routes.rs, tailscale.rs  where this PC can be reached (`routes`, the pairing link); tailscale serve detection
  src/relay.rs, relaycfg.rs    the relay client (§10.14) and relay.json
  src/relaybridge.rs      a relayed socket handed in-process to the /ws handler (same Host / Origin / limit rules)
  src/relayadmin.rs       relay.share, relay.set, relay.makeDefault
  src/syncnet.rs, syncreq.rs   the Upload/Get transport to the relay's /sync/v1 and sync.json (§10.15–10.16)
  src/tls.rs              rustls with ring and the webpki roots, for WSS and HTTPS
  src/helper.rs, helperjob.rs, params.rs  the Windows helper supervisor (protocol below), its job object,
                          the parameter checks of its methods
  src/system.rs, sysinfo.rs, power.rs     sys.*, proc.*, power, clip.* (§4.3)
  src/screen.rs, input.rs, keys.rs        screen.* streaming and input.* (§4.4, §8)
  src/demo.rs             demo mode (§9)
  src/bin/tp-door.rs      tp-services + the door without the app (the conformance suite's binary; `--serve` is
                          accepted and changes nothing); `tp-door --launch-probe <exe> <out.json>` is the CI Task
                          Scheduler probe (moved from tp-svc in M7 phase C)
  helper/                 the Windows helper's files, winhelper.ps1 and winhelper.cs (staged to <resources>/helper/)
  assets/monitor/         the dashboard's four files, built into the binary (the 1.x agent's agent/monitor/)
```

The app's side of it is in `apps/desktop/src-tauri/src/`: `frontdoor.rs` (starts the front door after the
terminal host, tries again after 1, 2 and 5 s and then every 30 s when a start fails, e.g. while another
program holds the port, and removes old `runtime/engine-*` copies), `hoststatus.rs` (the status model the
managed lines feed: tray, Welcome page, `host_status`) and `headless.rs` (`TermPocket engine --managed`, §10.3).

**`agent/`** holds no engine since desktop app M7 phase C (m67 WP7, the deletion PR): the Node agent
(`agent/src`, `agent/monitor`), which up to M7 was the reference the conformance suite ran as its `node`
target, was removed with tp-svc and the services pipe. The 1.x line keeps it on `release/1.x` (D24). What is
left is the tooling around the app's front door:

```
agent/
  package.json            name "termpocket-agent", type module, scripts: vendor, postinstall, test, test:conformance
  scripts/vendor.js       copy xterm.js and Monaco into ../web/vendor/ (run by `npm ci`)
  demo/                   demo desktop (desktop.html → desktop-1920x1080.jpg / desktop-1280x720.jpg, make-demo-desktop.mjs);
                          the front door's --demo-dir (§9)
  test/*.mjs              node:test unit tests (node --test): the web app's modules, the relay, the v1 host, …
  test/legacy/            the v1 terminal host reference, out of the shipped app since M6b (m5 D3; node-pty is a
                          devDependency): ptycore.js (ConPTY sessions, scrollback rings), ptyhost.js (the host of §7.1,
                          `startPtyHost()`), ptyhostClient.js (connect/authenticate/start a v1 host), env.js and
                          legacyEnv.js (the 1.x config-folder and VSCONTROL_* rules they use); used by
                          ptyhost.test.mjs and conformance 71/72 only
  test/vectors/           shared vectors the front door's Rust tests and the suite both check (keys.json, screen-frame.json, …)
  test/conformance/       the front door (tp-door --serve, or TermPocket engine) + termpocket-ptyd end to end, black-box;
                          needs TERMPOCKET_TEST_ENGINE_BIN (and TERMPOCKET_TEST_PTYD_BIN for the terminal tests)
```

Helper process I/O: requests are single JSON lines on stdin `{"id":1,"op":"grab","args":{…}}`;
responses are single JSON lines on stdout `{"id":1,"ok":true,"r":…}` / `{"id":1,"ok":false,"e":"…"}`.
Binary payloads (JPEG) travel as base64 inside the JSON line (local pipe — fine). Must run in the
interactive user session (the app is started at logon, not as a service).

**Who spawns the helper (desktop app M6b).** The helper protocol above is unchanged. In the desktop app the
front door (`crates/tp-door`) spawns it, with the same command line, from `<resources>/helper/`
(`winhelper.ps1` next to `winhelper.cs`; in the repo `crates/tp-door/helper/`, staged by
`apps/desktop/scripts/stage-resources.mjs`) inside a job object of its own, and serves
`sys.* proc.* power clip.* screen.* input.*` itself (in M6 also for the Node engine, which forwarded those
methods, §10.19). The 1.x agent ran the same files with its own `winhelper.js`. There is no helper on macOS
(D14): the methods that need it fail with "the windows helper is only available on Windows"; `sys.info`
answers with `battery:null` and `monitors:[]`.

### 7.1 Terminal host pipe v1

> **Legacy (kept for compatibility).** The desktop app's services speak v2 to termpocket-ptyd (§10.18). v1 stays
> because termpocket-ptyd still serves it (to v1 clients on its own pipe, and on the legacy pipe below for old
> installs such as the 1.x agent), and because the app's services fall back to it only to reach a Node terminal
> host of an older install that still runs (`ptyhost.json`) when ptyd cannot start. Nothing new is built on it.

Both terminal hosts speak this protocol: the Node host (`agent/test/legacy/ptyhost.js`, the reference; since
desktop app M6b only the tests run it) and
termpocket-ptyd (on its own pipe for v1 clients, and on the legacy pipe below for old installs). Since M5 the
client is the app's services (tp-services), not the engine. termpocket-ptyd also speaks v2 on the same pipe
after a `want:2` hello: §10.18.

* **Process.** `node agent/test/legacy/ptyhost.js --pipe <pipe> --home <configDir> [--scrollback N] [--first-id N]
  [--idle-ms N]`, no console, cwd = user home, logs to `<configDir>\ptyhost.log` (rotated at 1 MB). Ignores
  SIGINT/SIGBREAK/SIGHUP and logs uncaught exceptions instead of exiting. A second host on a pipe that is
  already served exits at once (code 3); the client then connects to the first one.
* **Pipe.** `\\.\pipe\termpocket-ptyhost-<16 hex>` — the hex = SHA-256 of `<user name lower-case>\n<config
  dir resolved, lower-case>`, so each Windows user, and each `TERMPOCKET_HOME` (tests), has its own host. Env
  `TERMPOCKET_PTYHOST_PIPE` (or `--pipe`) overrides it (tests). (Other OSes: a socket file in the temp dir.)
* **Secret.** On start the host writes `<configDir>\ptyhost.json` = `{pid, pipe, secret, startedAt, version,
  protocol}` (`secret` = 32 random bytes base64url), atomically, then restricts it to the current user
  (`icacls /inheritance:r /grant:r <user>:F`; `chmod 600` elsewhere). It is removed when the host shuts down
  (only if it still holds that host's secret). Nothing else ever shows the secret (the tray reads only `pid`).
* **Handshake** (JSON lines, `\n`-terminated; 5 s deadline; a bad first line closes the connection):
  ```
  client → {"op":"hello","nonce":cn}                         cn: 22–128 chars [A-Za-z0-9_-]
  host   → {"t":"hello","nonce":sn,"proof":HMAC(secret,"termpocket-ptyhost\n"+cn+"\n"+sn),"pid","protocol":1}
  client → {"op":"auth","proof":HMAC(secret,"termpocket-ptyclient\n"+sn+"\n"+cn)}
  host   → {"t":"ready","pid","version","protocol":1,"startedAt","sessions":[Meta…],"nextId"}
  ```
  HMAC = HMAC-SHA256 keyed with the secret string, base64url, compared in constant time. The client checks
  the host's proof first (an impostor on the pipe learns nothing and gets no requests); a wrong client proof
  closes the connection. The host subscribes the connection to events before it builds the `ready` list.
  Before authentication a connection may send at most 4 KiB without a line end. A host never overwrites a
  `ptyhost.json` that belongs to another live host on a different pipe (e.g. a test run that set
  `TERMPOCKET_PTYHOST_PIPE` but not `TERMPOCKET_HOME`): it refuses to start instead, so the real host stays
  reachable.
* **Requests** `{"id":n,"op":…,…args}` → `{"t":"res","id":n,"ok":true,"r":…}` / `{"t":"res","id":n,"ok":false,"e":"…"}`;
  a request without `id` gets no reply (used for `input`, `resize`, `meta`). Replies and events are written in
  the order they happen, so every `data` event sent before a `buffer` reply is part of that buffer.

  | op | args | result |
  |---|---|---|
  | `list` | – | `{sessions: Meta[], nextId}` |
  | `spawn` | `{shell, args, cwd, cols, rows, title, env, mirrorWindowId?}` | `Meta` (new id `p<nextId>`) |
  | `input` | `{sid, d}` | `true` (≤ 1 M chars; exited → error) |
  | `resize` | `{sid, cols, rows}` | `true` |
  | `kill` | `{sid}` | `true` — kills the process and removes the session (an `exit` event follows if it was running) |
  | `buffer` | `{sid}` | `{session: Meta, buffer}` — the scrollback ring (≤ `scrollbackBytes` UTF-8 bytes). Once the ring wrapped, the Node host starts it at a sequence boundary and puts the modes in force there first (cursor hidden, alternate screen, cursor keys, keypad, bracketed paste, mouse, focus, cursor shape), so it is no longer a byte-exact suffix of the output; ptyd answers its raw ring |
  | `meta` | `{sid, title?, mirrorWindowId?: string\|null}` | `true` |
  | `titles` | – | `{sessions: [{sid, titleSet, programTitle}]}` (Node host only, §10.17 "Program titles"): from then on this connection also gets `title` events |
  | `status` | – | `{pid, startedAt, version, protocol, sessions, live, clients}` |
  | `shutdown` | – | `true`, then every session is killed and the host exits |

  `Meta = {id, title, shell, cwd, cols, rows, pid, createdAt, exited, exitCode, mirrorWindowId}`
  (`mirrorWindowId` = the window that last showed it — a hint only).
* **Events** `{"t":"evt","ev":…,"sid":…}`: `data {d}`, `exit {exitCode}`, `pid {pid}` (ConPTY reports the pid
  asynchronously), `meta {session: Meta}` (resize / rename), `removed {}` (an old exited session was pruned).
  Sent to every authenticated connection. The Node host also has `title {titleSet, programTitle}` (at most one
  per second per session, the latest value), sent only to connections that sent `titles`. `meta` never
  changes `title` because of output: the title is the user's name or the default.
* **Lifetime.** The host exits after 10 min with no running sessions and no authenticated connection, or on
  `shutdown`. Exited sessions stay until `kill`ed (like §4.1), but at most the 32 most recent ones: older
  exited sessions are pruned (`removed` event; the agent drops them and broadcasts `pty.changed`).

---------------------------------------------------------------------------------------------------

## 8. Laptop / desktop browser support & "Remote Desktop" mode (v0.2 additions)

The same PWA must work great in a laptop browser (Chrome/Edge, installed as an app or in a tab).
All additions below are **backwards compatible**; existing methods keep working unchanged.

### 8.1 Input additions
* `input.keyraw {code, down}` — `code` is a DOM `KeyboardEvent.code` (`KeyA`…`KeyZ`, `Digit0`…`Digit9`,
  `F1`…`F24`, `Enter`, `Escape`, `Backspace`, `Tab`, `Space`, `Minus`, `Equal`, `BracketLeft`,
  `BracketRight`, `Backslash`, `IntlBackslash`, `Semicolon`, `Quote`, `Backquote`, `Comma`, `Period`, `Slash`,
  `CapsLock`, `ShiftLeft/Right`, `ControlLeft/Right`, `AltLeft/Right`, `MetaLeft/Right`, `ContextMenu`,
  `Insert`, `Delete`, `Home`, `End`, `PageUp`, `PageDown`, `ArrowUp/Down/Left/Right`, `PrintScreen`,
  `ScrollLock`, `Pause`, `NumLock`, `Numpad0`…`Numpad9`, `NumpadAdd/Subtract/Multiply/Divide/Decimal/Enter`,
  `AudioVolumeMute/Down/Up`, `MediaPlayPause/TrackNext/TrackPrevious/Stop`). The agent maps it to the
  virtual-key + hardware scan code and sends a single key-down or key-up via `SendInput`
  (`KEYEVENTF_SCANCODE` with `KEYEVENTF_EXTENDEDKEY` for extended keys, so the PC's own keyboard layout
  applies — like RDP). Unknown code → error `"unknown key code: X"`. Result `true`.
  The agent tracks which keys/buttons each client holds down.
* `input.releaseAll {}` — releases every key and mouse button this client currently holds (sent by the
  client on blur / visibility change / leaving RDP mode). Also done automatically when the client's
  socket closes or its stream stops. Result `true`. Input of one client runs strictly in order; the
  automatic release is queued *behind* that client's pending input, and once the socket has closed any
  input still queued for it is dropped (a queued key-down never runs after the close).
* `input.mouse` additions: `deltaX` (horizontal wheel notches, +right) for `action:"scroll"` — a scroll carries
  `delta`, `deltaX` or both (at least one);
  `monitor: -1` means the whole virtual desktop (see 8.2). `x`,`y` may be fractional; clamp 0..1.
* In DRY RUN mode (§4.4 rules) the new methods also only log + record.

### 8.2 Screen additions
* `monitor: -1` (for `screen.start`, `screen.snapshot`, `input.mouse`) = the full virtual desktop
  (bounding box of all monitors). In the binary frame header (§3) it is encoded as u16 `0xFFFF`.
  `screen.monitors` is unchanged (real monitors only).
* `screen.start` accepts `fps` up to **15** (clamp 0.2..15) and `maxWidth` up to 3840 (all monitors).
* Before every binary frame the agent sends a JSON event to that client:
  `screen.meta {seq, monitor, width, height, cursor: {x, y, visible} | null}` — cursor normalized 0..1
  within the captured area; `null` when the pointer is outside the captured area, `visible:false` when it
  is inside but hidden. The client draws its own cursor marker
  (the capture does not include the mouse pointer). While flow control holds frames back the agent may
  send pointer-only metas (same `seq` as the last frame, no binary; the client only moves its marker
  and does not ack them) — but only once a frame for the
  current settings has been sent (after a monitor switch the old picture is still shown), and with the
  pointer resolved against the monitor's current rectangle (display changes).
* New preset in the client: **HD** (fps 10, quality 65, maxWidth 1920). Flow control (≤2 frames in flight)
  stays — it is what keeps a slow link usable.

### 8.3 PWA desktop layout (≥ 900 px wide, pointer: fine)
* Left sidebar navigation (Terminals · Code · Screen · System + connection status + host) replaces the
  bottom tab bar; content uses the width: Terminals = session list + terminal side-by-side with terminal
  tabs (several open terminals, Ctrl+Shift+T new, middle-click/close button), Code = file tree + editor
  (+ problems/tabs/commands panel), System = multi-column grid. Phone layout (< 900 px) unchanged.
* Physical keyboard works directly in xterm (no extra-keys row needed on desktop; keep it collapsible).
* **Remote Desktop mode** (Screen tab, button "Remote Desktop" / shortcut): the canvas fills the
  window (Fullscreen API) and behaves like an RDP client:
  - real mouse: `pointermove` (throttled ~30/s, coalesced) → `input.mouse move`; `pointerdown/up` per
    button → `down`/`up` (so drag & drop, selection work); `dblclick` handled by the OS from two clicks
    (don't synthesize); `wheel` → `scroll` with `delta`/`deltaX` (a classic wheel tick — `wheelDelta` a
    non-zero multiple of 120 — is exactly `wheelDelta/120` notches whatever the OS lines-per-notch or page
    zoom; other deltas are accumulated, 120px = 1 notch, for trackpad smooth scroll); context menu
    suppressed; local cursor hidden over the canvas when a remote cursor marker is drawn (option);
  - full keyboard capture: `keydown`/`keyup` → `input.keyraw` with `preventDefault()` (so Ctrl+W, Ctrl+T,
    Tab, F5, Alt+F4 etc. go to the PC); when in fullscreen call `navigator.keyboard.lock()` (if available)
    so Win, Alt+Tab, Esc are captured too (hold Esc to exit — Chrome's own UI); on `blur` /
    `visibilitychange` send `input.releaseAll`;
  - letterboxed aspect-fit with optional 1:1 / fit-width toggle; monitor picker incl. "All displays"
    (monitor -1); HD preset; live stats (fps, KB/s, latency = time from frame receive to ack);
  - clipboard sync (secure context only): when the RDP view gains focus and local clipboard text differs
    from what we last synced, `clip.set` it; after the user presses Ctrl+C / Ctrl+X in RDP mode, wait
    ~300 ms then `clip.get` and write it to the local clipboard with `navigator.clipboard.writeText`.
    Toggle in settings; never block if the permission is denied;
  - a small auto-hiding toolbar at the top (exit, monitor, quality, send Ctrl+Alt+Del is NOT possible —
    instead offer "Ctrl+Shift+Esc (Task Manager)", "Win", "Alt+Tab" buttons, clipboard, keyboard-lock
    status).
* Touch devices keep the existing touch/trackpad modes; Remote Desktop mode is offered on desktops
  (pointer: fine) but may also be used on a tablet with a hardware keyboard.

---------------------------------------------------------------------------------------------------

## 9. Demo mode (`TERMPOCKET_DEMO=1`)

For screenshots, videos and docs. The wire protocol is unchanged; only what the agent reports differs:

* `auth` result and `sys.info`: `hostname` = `"DEV-PC"`, `user` = `"you"`, `ips` =
  `["100.101.102.103", "10.0.0.24"]`.
* The Windows helper is replaced by a stand-in (the front door's `demo.rs`; the 1.x agent's `src/demo.js`):
  one 1920×1080 monitor; `screen.start` / `screen.snapshot` deliver the bundled synthetic desktop
  `agent/demo/desktop-<w>x<h>.jpg` (the widest one not wider than `maxWidth`; the frame never changes, so streams send only keep-alive frames); a fixed
  pointer position; sample `proc.list`, battery and clipboard-format results. The real screen, clipboard
  and process list are never read.
* Input and actions are **always dry-run** (as with `TERMPOCKET_DRYRUN_INPUT=1`): `input.*`, `power`,
  `clip.set`, `sys.open`, `proc.kill` are only recorded.
* `TERMPOCKET_DEMO_CWD` (read by the 1.x agent only; the front door and the file services do not read it):
  default working directory of new terminals, so prompts show a sample project. Terminals, files and VS Code
  otherwise stay real.
* **Where the demo desktop comes from (desktop app M7).** The 1.x agent read it from `agent/demo/`. The front
  door (`tp-door --serve`, `TermPocket engine --managed`) needs `TERMPOCKET_DEMO=1` **and** `--demo-dir <dir>`
  (e.g. the repository's `agent/demo`). The desktop app passes no demo folder: with `TERMPOCKET_DEMO=1` it shows
  the demo identity and sample values and stays dry-run, but the screen calls fail (there is no demo desktop
  to send).

---------------------------------------------------------------------------------------------------

## 10. Protocol 2 (TermPocket Desktop)

Added for the TermPocket desktop app (one program: up to M6 the agent ran inside it as the hidden "engine").
Everything here is **additive**: protocol-1 clients (phone PWA, VS Code extension) keep working unchanged.
M2 ("Edit local folders") adds the file services of §10.5–10.12 (`features` `fs git workspace state
buffer`, only while they are connected); M3 adds `devices` (§10.13, relay 1.1 in §10.14); M4 adds `sync`
(§10.15, relay 1.2 in §10.16); a later milestone adds `pty2` (M5). TermPocket 2.4 adds desktop updates through
the relay (relay 1.5, §10.20).

**From desktop app M7 the app runs no Node:** its own front door (`crates/tp-door`, §7) serves everything in
this section in the app's process, with the same lines, methods, texts and files. Where a rule below says "the
engine", it means the front door that serves `/ws` (the app's, `TermPocket engine --managed` or `tp-door
--serve`). It reaches the file services in-process (§10.12). The services pipe, the Node engine that used it
(`agent/src`, the conformance suite's reference up to M7) and the door's Proxy mode (§10.19) were removed in
M7 phase C (m67 WP7, the deletion PR).

### 10.1 machineId

A stable id for the PC: 26 Crockford base32 characters, ULID-shaped (10 chars of creation time in ms, then
80 random bits). Created once by the agent and stored in `config.json` as `"machineId"` (an existing file
gets it added on the next start; any value matching `[0-9A-Za-z_-]{8,64}` is kept as is, anything else is
replaced). It is not a secret.

### 10.2 `auth` result (§4)

Gains two fields:

```json
{ "version":"1.0.0", "protocol":2, "machineId":"01JH7Q3S5X9W2M4N6P8R0T2V4Y",
  "hostname":"PC", "platform":"win32", "user":"…", "features":["pty","vscode","sys","screen","input"] }
```

`protocol` is absent from older agents (treat as 1). `machineId` is `null` only when the config has none.

M3 (additive): `deviceId` (`"local"` for this PC itself, `"legacy"` for the master token from another device,
else the device's `"d_…"` id), `scope` (`"full"`) and `routes` (`[{kind:"tailscale"|"relay"|"manual", url}]`,
origins this PC can currently be reached on, `[]` when none); `features` gains `devices`. See §10.13.

M3 handshake rules:

* The first frame on `/ws` is `auth` or `pair.exchange` (§10.13); anything else gets
  `first message must be auth or pair.exchange` and close 4401. `/vscode` is unchanged (§5.1).
* `auth {token, client, device?, probe?}` accepts a device token `d_<26>.<43>` of a paired device, or the master
  token when legacy pairing is on, when the socket is this PC itself (a direct loopback peer, no proxy header and
  a loopback `Host`), or for the monitor's own self-test. Anything else: `bad token`, close 4401, one failed
  attempt for the rate limit. For a device token the result's `client.device` is the stored name (`p.device` is
  ignored). `probe: true` marks a short status socket (no `device.connected`, no `devices.changed`).
* A second `auth` on an authenticated socket must resolve to the same `deviceId`, else `bad token`.
* Close codes: 4401 with reason `bad token`, `revoked` (the device was revoked while connected),
  `legacy pairing turned off` or `bad pairing code` (a `pair.exchange` socket may also close 4401 with
  `bad pairing request`, `busy` or `pairing timeout`); 4403 `denied` (a pairing request was denied or not
  answered); 4429 (rate limited, unchanged).

### 10.3 Managed mode: `TermPocket engine --managed` / `tp-door --serve`

The managed lines are how a front door reports to the program that runs it. The same lines and control lines
come from three forms (up to M7 also from the Node agent, `node agent/src/index.js --managed`, removed in M7
phase C):

* **The desktop app (from M7)** runs the front door in its own process (`crates/tp-door`, Serve mode, §7) and
  gets these lines through a callback, not a pipe; it hands `pair.decide` to the front door the same way. They
  drive the tray, the Welcome page and `host_status`. Nothing is printed.
* **`TermPocket(.exe) engine --managed`**: the app's own front door with no tray, windows, autostart, migration
  or keychain, for CI (the release-binary gate, `apps/desktop/scripts/smoke-door.mjs`) and for diagnostics. A
  hidden subcommand, parsed before anything else.
* **`tp-door --serve`**: the same front door as a debug binary without the app, built with the cargo feature
  `test-knobs` for the conformance suite and the Autobahn job (`--serve` changes nothing: the front door is
  tp-door's only mode).

**Command line of the Rust forms.** Every path must be absolute. An unknown flag (the M6 `--engine-dir` is
one), a relative path, a flag without its value, or a missing `--home` / `--data` is a usage error: the usage
text on stderr, exit code 2.

```
TermPocket engine --managed --home <config> --data <data> [--ptyd <exe>] [--sync-key-file <file>]
                  [--web-root <dir>] [--helper-dir <dir>] [--demo-dir <dir>] [--test]
tp-door --serve --home <config> --data <data> [the same flags] [--test and the knobs below]
```

* `--managed` may stand anywhere after `engine`. `--config` is another name for `--home`. `--serve` is accepted
  and changes nothing. `--pipe <name>` (M6's Proxy mode) is a usage error since M7 phase C, like any unknown flag.
* `--home`: the config folder (`config.json`, `devices.json`, `relay.json`, `sync.json`). `--data`: the data
  folder of the file services and the terminal host. Both are created when missing.
* `--ptyd <exe>`: the terminal host to start or adopt (any version). Without it no terminal host is started.
* `--sync-key-file <file>`: the Upload/Get sync key, the file's text (trimmed; an empty or missing file means no
  key). **The keychain is never read:** without this flag sync reports no key, so a run with a temporary
  `--home` can never read or overwrite the key stored for the app.
* `--web-root <dir>`: the PWA to serve (`web/`). `TermPocket engine` without it uses `TERMPOCKET_WEB_DIR` when
  that is an absolute path, else the app's own `web` folder (next to `TermPocket.exe` on Windows,
  `TermPocket.app/Contents/Resources/web` on macOS) when its `index.html` exists; with none of them the app
  pages are not served (logged as `no --web-root: the app pages are not served`).
* `--helper-dir <dir>`: the folder with `winhelper.ps1` and `winhelper.cs` (§7). `TermPocket engine` without
  it uses the app's own `helper` folder when it exists.
* `--demo-dir <dir>`: the demo desktop for demo mode (§9).
* `--test`: accepted. `TermPocket engine` (built without `test-knobs`) ignores it silently; any test knob given
  to it (`--test-…`, `--fake-helper`, `--test-echo`) is ignored with the warning `TermPocket engine: test knobs
  need a build with the test-knobs feature; ignored` on stderr, and stdin `test.clock` does nothing.
* Environment: `TERMPOCKET_PORT` (`0` = any free port; the `ready` line says which), `TERMPOCKET_HOST`,
  `TERMPOCKET_PUBLIC_URL`, `TERMPOCKET_DEBUG`, `TERMPOCKET_DEMO` (with `--demo-dir`), `TERMPOCKET_DRYRUN_INPUT`,
  `TERMPOCKET_PTYD_SPAWN=child` (tests: the terminal host as a plain child process) and, for `TermPocket
  engine` only, `TERMPOCKET_WEB_DIR`. `TERMPOCKET_HOME` is not read: the folder is `--home`.

The rules for every form:

* No banner, no QR code. **stdout carries only JSON lines** (one object per line, field `t`); every log line
  goes to stderr (the app writes them to `engine.log`). Parsers must ignore unknown `t` values and unknown
  fields.
* Lines:

  | line | when |
  |---|---|
  | `{"t":"ready","machineId":"…","version":"1.0.0","port":8765,"host":"127.0.0.1"}` | once, as soon as the server listens (`port` is the bound port) |
  | `{"t":"pair","url":"http://127.0.0.1:8765/pair"}` | once, right after `ready`: the loopback pairing page (QR) |
  | `{"t":"relay","state":"off"\|"connecting"\|"connected"\|"error","detail":"…"?}` | after `ready`, then on every change. `off` = no `relay.json`; `error` + `detail` = unusable `relay.json`, refused or dropped connection, or no reply for 45 s; while retrying after an error the state stays `error` until connected again. Never contains the relay key |
  | `{"t":"tailscale","state":"off"\|"on","url":"https://…"?}` | once, after `ready` (detection takes up to a few seconds): `on` when `tailscale serve` proxies to this port. Checked even when a relay or `publicUrl` is set; it only becomes the pairing URL when neither is |
  | `{"t":"relay",…,"url":"https://pc.example.com","version":"1.1.0","multi":true,"isDefault":true,"app":true?}` | M3: the `relay` line names the relay (`url`: its https origin, never the key) and, once the relay said so, its `version`, `multi` (relay 1.1+) and `isDefault` (old phone links open this PC); `app: true` when `relay.json` was written by `relay.set` |
  | `{"t":"update","version":"2.4.1"}` | TermPocket 2.4: the relay mirrors this desktop version (its `{t:"update"}` message, §10.14, §10.20): the host checks for updates (when **Check for updates automatically** is on). `version` is a version like `2.4.1` (5–64 characters; an invalid message from the relay is dropped). Once per message, so also after every connect to a relay that has a version |
  | `{"t":"pair.request","req":"r_…","name":"LAPTOP-B","kind":"computer","via":"relay","ip":"203.0.113.5","expires":1766400120000}` | a device sent a matching pairing code; the app asks its user and answers with `pair.decide` (below) |
  | `{"t":"pair.done","req":"r_…","result":"allowed"\|"denied"\|"expired"\|"cancelled","deviceId":"d_…"?}` | the request ended (any answer, also one given in a window) |
  | `{"t":"device.connected","id":"d_…","name":"LAPTOP-B","kind":"computer"?,"via":"relay","at":1766400000000}` | a paired device (or an old master-token phone, `id` `legacy`) connected; at most once per device per 10 min, never this PC or the self-test |
  | `{"t":"devices.warning","detail":"…"}` | once, after `ready`, when a damaged `devices.json` was reset (legacy pairing is on again) |
  | `{"t":"fatal","message":"…","code":"EADDRINUSE"?,"port":8765?}` | only before `ready`, when the start fails (port in use: `code` `EADDRINUSE`, message `port 8765 on 127.0.0.1 is already in use` from the Rust forms; unreadable config: `ECONFIG`, `cannot load config: …`); the process then exits non-zero. The app instead shows "Phone access: restarting…" and starts the front door again after 1, 2 and 5 s, then every 30 s |

* **Who writes the `relay` line.** The front door always writes its own `relay` lines (it runs the relay
  client). (In M6 the Node engine behind a door left them to the host while the door ran the relay client,
  §10.19; `config.json` `nodeFallback` has no effect since M7.)
* **stdin** (one JSON object per line): `{"t":"pair.decide","req":"r_…","allow":true|false}` (the user's
  answer to a `pair.request`; an unknown or already decided `req` is ignored). The Node agent also read the
  services handoff `{"t":"svc",…}` there (M6, removed). The Rust forms drop a line longer than 64 KiB and strip a
  trailing `\r`. Every form redacts tokens, codes, `#pair=` links and the relay key from every stderr line (the
  app's log gets the same redacted lines).
* **Tests only (`--test` in argv, never passed by the app):** the conformance suite's knobs
  `--test-auth-timeout-ms N`, `--test-rate-limit max,windowMs`, `--test-web-root DIR`,
  `--test-vsc-call-timeout-ms N`, `--test-pair-approval-ms N` (each N a whole number from 1 to 3600000; a bad
  value fails the start), and the stdin line `{"t":"test.clock","advanceMs":N}`, which moves the clock of
  pairing-code and request expiry, the approval window, the `device.connected` throttle and device `lastSeen`.
  Without `--test` they are ignored like any unknown argument or line. The Rust forms honour them only in a
  build with the cargo feature `test-knobs` (`tp-door` in CI; never the shipping `TermPocket`), which also has
  `--test-relay-retry-ms N`, `--test-sync-retry-ms N`, `--test-extra-root <pem>`, `--fake-helper`,
  `--test-helper-start-delay-ms N` and `--test-echo` (a `/__echo` WebSocket for the Autobahn suite). The
  release-binary gate runs the conformance suite against `TermPocket engine --managed --test` and skips only the
  tests that need a knob.
* **Exit.** The Rust forms exit 0 on stdin EOF and, on macOS (`tp-door`: any unix), on SIGINT, SIGTERM or
  SIGHUP, after stopping the front door (at most 5 s: sockets closed with 1001, the relay and the helper
  stopped); 1 after a `fatal` line, or when the listener is not bound within 60 s; 2 for a usage error. They do
  **not** exit when stdout breaks (close stdin instead). (The Node agent also exited when stdout broke.) In the
  app the front door stops when the app quits (before the file services) and never makes the app exit.
* **Terminals survive the exit:** since M5 they live in termpocket-ptyd (§10.18), which the app's services
  start outside the app's job object (Windows) or in a session of their own (macOS); the front door has no
  terminals of its own and forwards `pty.*` to the services in-process (§4.1, §10.12). Neither the front door
  nor the services shut the terminal host down when they exit.

### 10.4 Folders

* `TERMPOCKET_HOME` is honoured on every OS and used as given (resolved), without Windows-only assumptions.
  The Node host's pipe stays `sha256(user + config dir)` (§7.1); termpocket-ptyd's pipes are named after the
  data folder instead (§10.18).
* Without `TERMPOCKET_HOME` on macOS (no `APPDATA`) the default is `~/Library/Application Support/TermPocket/`
  (the desktop app's folder), unless `~/AppData/Roaming/TermPocket/config.json` already exists from an older run.
* The 1.x agent (`release/1.x`) finds its files relative to itself: `web/` = `<agent>/../web`, the monitor
  page = `<agent>/monitor`, the Windows helper = `<agent>/src/winhelper.ps1`. The desktop app has no such
  layout (the helper's files are `crates/tp-door/helper/` in this repo, `<resources>/helper/` in the app, §7).
* The app's front door (M7) is given its folders: the config and data folders, `web_root` = the app's
  `<resources>/web` (Windows: the `web` folder next to `TermPocket.exe`; macOS:
  `TermPocket.app/Contents/Resources/web`; a development build may point it elsewhere with the absolute
  `TERMPOCKET_WEB_DIR`), `helper_dir` = `<resources>/helper`; the monitor page is built in (§2.1).

### 10.5 Errors with a code

A failed response may carry a machine-readable code and data next to the message:
`{"t":"res","id":7,"ok":false,"e":"…","code":"E_CONFLICT","data":{"hash":"…","mtime":0,"exists":true}}`.
`code` matches `^E_[A-Z_]+$`; `data` only appears with a code. `e` is unchanged (clients that only read `e` keep
working, and the phrases "does not exist", "already exists", "is a directory", "not UTF-8", "unknown method"
are kept).

Codes: `E_BADPARAM` `E_NOWS` `E_OUTSIDE` `E_NOTFOUND` `E_EXISTS` `E_ISDIR` `E_NOTDIR` `E_NOTEMPTY` `E_REFUSED`
`E_CONFLICT` `E_NOTTEXT` `E_TOOBIG` `E_TRASH` `E_NOGIT` `E_NOREPO` `E_NOCHANGES` `E_GIT` `E_TIMEOUT` `E_IO`
`E_BUSY` `E_NOSVC` `E_NOMETHOD`; M3 adds `E_PAIR` `E_DENIED` `E_FORBIDDEN` `E_NODEVICE` `E_RELAY` `E_RELAY_OLD`
(§10.13). New repositories and GitHub (§10.9) add `E_INREPO` (`data {repo}`), `E_GIT_IDENTITY` (`data {name,
email}`), `E_GH_NONE`, `E_GH_AUTH`, `E_GH_EXISTS` (`data {login, name}`), `E_GH_OFFLINE`, `E_GH` and
`E_GH_NOSTORE`.

### 10.6 auth: device, clientId, dynamic features

`auth {token, client, device?}`: `device` (≤ 64 chars) is the name other devices see ("Unsaved changes from
LAPTOP-A"). The result adds `clientId` ("c12", per engine process; also on a re-auth). `features` adds
`fs git workspace state buffer` while the file services are connected, and those of the services' own features
they advertise (`sync syncAuto gitClone pty2 ptyTitle wsFocus syncMirror syncShelf syncWeb handoff`, §10.12);
`features.changed {features}` is broadcast when that changes. Forwarded calls fail with `E_NOSVC` while they are
not connected, `E_BUSY` above 16 in flight per socket, `E_TIMEOUT` after 30 s (70 s for `git.*`; 150 s for
`sync.upload`, `sync.apply`, `sync.undo`, `sync.export`, `sync.import`, `sync.auto` and the three long handoff
calls `sync.handoff.continue`, `sync.handoff.takeBack` and `sync.handoff.flush`, which wait for a catch-up, a
conversation download or a flush).

### 10.7 Workspaces

A workspace is one or more folder roots on one machine: `ws = first 16 hex of sha256(machineId + "\n" + sorted
roots)`, each root the canonical real path without a trailing separator, lowercased on Windows.

`workspace.open {path}` → WorkspaceInfo · `workspace.info {ws}` · `workspace.close {ws}` ·
`workspace.recent {max?}` · `workspace.forget {ws}` · `workspace.resolve {ws}` → `{ws, roots}` ·
`workspace.focus {ws, origin?}` / `workspace.focused {}` (the machine's focus, below).

`WorkspaceInfo = {ws, id, machineId, name, roots, folders:[{name, path}], isGit, missing, activeFile:null,
lastOpened}`.

A socket that calls a method with `ws` (open, info, state.get, fs.*, git.* …) receives that workspace's events
until it calls `workspace.close` or disconnects.

M3: `workspace.recent` entries carry `openOn: [{device, deviceId, via, since}]`, **one entry per device** (key:
`deviceId` when it starts with `d_`, else `deviceId + "\n" + device`; `since` = that device's earliest join, `via`
that of its earliest socket), and `terminals: {live, attention}` (`attention`: linked live terminals that rang
the bell since their last input). `workspace.changed {reason:"recent"}` (no `ws`) is also pushed, coalesced to one
per second, when a room gains or loses a device, a terminal is linked or unlinked, or a terminal's attention
flag changes.

**Focus (feature `wsFocus`, the Mirror; an older PC answers "unknown method").** One machine-level focus per PC:
"the folder everyone works in on this PC". `Focus = {ws, rev, at, by: {client, device, deviceId, via, origin?}}`.
- `workspace.focus {ws, origin?}` → Focus. `ws` must name a known workspace (`E_BADPARAM` / `E_NOWS`); `origin`
  is the caller's opaque id under the rule of `buffer.put` (8–64 of `A–Z a–z 0–9 _ -`; anything else is left
  out, not an error). When `ws` already has the focus, the current Focus comes back and nothing is written or
  sent (this breaks echo loops and reconnect re-asserts). Otherwise `rev` + 1, `at` = the PC's time (ms), `by` =
  the caller (with its `origin`); it is written to `<data>/workspaces/focus.json` (atomically), then the event
  **`workspace.focus`** (payload: the Focus) goes to **every** client of the PC, in the folder's room or not,
  never coalesced. The call joins no room (the focus is not presence: open the folder for its events).
- `workspace.focused {}` → Focus, or `null` before the first `workspace.focus` on this PC.
- `workspace.forget {ws, origin?}` of the focused workspace clears the focus: `{ws: null, rev + 1, at, by}`,
  written and sent the same way (a later `workspace.focus` sets it again).
- `rev` only grows, across restarts too. A client calls `workspace.focus` only for a deliberate folder switch
  (never when it follows one, never from a reload or a reconnect), calls `workspace.focused` after every
  `ready` (it may have missed an event), and tells its own changes from other devices' by `by.origin` (its own
  origin id) and by the `rev` its call returned: it ignores events with a `rev` at most the last one it applied
  or produced.
- The desktop app opens the focused folder at a cold start (when its root exists), else the newest Recent one.

### 10.8 Files (fs.*)

All take `ws` and paths inside the workspace roots (absolute, or relative to the first root; `..` is refused
with `E_OUTSIDE`).

`fs.roots {}` · `fs.list {ws, path?}` (or `{path, dirsOnly:true}` to browse folders without a workspace) ·
`fs.read {ws, path}` (adds `hash` = sha256 hex of the bytes on disk) · `fs.write {ws, path, content, baseHash?}`
(`baseHash` a string: must match, else `E_CONFLICT {hash, mtime, exists}`; `null`: create only; absent:
overwrite) → `{path, hash, mtime, size}` · `fs.stat` · `fs.mkdir` · `fs.rename {from, to, overwrite?}` ·
`fs.delete {path, recursive?, useTrash?=true}` → `{path, trash}` · `fs.search {query, max?}` (file-name glob
`*query*`, `node_modules`/`.git` skipped) · `fs.watch {ws}` → `{watching, mode}`.

`fs.blob {ws, path, offset?=0, length?=262144}` (2.5) → `{path, size, mtime, offset, data, eof}`: a part of a file
as it is on disk, for pictures. `data` is base64 (standard alphabet, padded); `length` is 1 to 1048576 bytes and
`offset` a whole number, not negative (else `E_BADPARAM`); past the end `data` is empty. `eof`: nothing follows this
part. `size` and `mtime` are those of the file the part was read from: when they change between two calls, the file
changed, and the caller starts again. Paths and errors as for `fs.read`. An older PC answers "unknown method".

Event `fs.changed {ws, changes:[{path, kind}], overflow?}`.

Result shapes are those of §5.2 (the VS Code extension), plus `hash`.

### 10.9 Git (git.*)

`git.status` / `show` / `stage` / `unstage` / `discard` / `commit` as in §5.2, plus `ws`, implemented with the
git CLI; and `git.init {ws}` → `{root}`.

`git.blob {ws, path, ref?="HEAD", offset?=0, length?=262144}` (2.5; an older PC answers "unknown method") → `{path, ref,
exists, size, offset, data, eof}`: a part of the version that `git.show` names (`ref:"~"` or `":0"` = the index), as
base64 like `fs.blob`. No such version: `exists:false`, `size` 0, `data` "" and `eof:true`. A version over 64 MiB is
`E_TOOBIG`.

New repositories and GitHub (app services; an older PC answers "unknown method"):
- `git.createRepo {parent, name, readme?=true, gitignore?="none", description?="", nested?=false}` →
  `{path, ws, info, branch:"main", commit}`: creates the folder `<parent>/<name>` (`E_EXISTS` when anything is
  there), runs `git init` with HEAD on `main`, writes the start files (`README.md` with the name and
  description; a `.gitignore` for `node` `python` `rust` `go` `java` `dotnet`, or `none`), makes one commit
  "Initial commit" (empty when there are no files) and opens the folder as a workspace (`info` as in
  `workspace.open`; it is in Recent; the caller joins no room). `name`: `[A-Za-z0-9._-]{1,100}`, not ending
  with `.` or `.git`, no Windows device name. `parent`: an absolute folder, never under TermPocket's own
  folders (`E_REFUSED`). Inside a repository it is `E_INREPO` unless `nested:true`; without a git identity it
  is `E_GIT_IDENTITY` before any file is written. A failure removes the folder the call created, except a
  commit that timed out (`E_TIMEOUT`: the folder stays).
- `git.clone {parent, url, name?, branch?}` → `{ws, path, name, branch, branchMissing?}` (feature `gitClone`):
  clones `url` into `<parent>/<name>` and opens the folder as a workspace (in Recent; the caller joins no room).
  `url`: `https://`, `http://`, `ssh://`, `git://` or `user@host:path`; never starting with `-`, no other
  scheme, no `::` (`E_BADPARAM`). `name` (default: the address's last part without `.git`) and `parent` as in
  `git.createRepo`; `E_EXISTS` when anything is at `<parent>/<name>`. `branch`: checked out when the remote
  has it; otherwise the remote's default branch with `branchMissing:true`. Git runs without prompts (no
  `ext::`/`file` transports) for at most 30 minutes; a failed sign-in is `E_GIT_AUTH`, any other failure
  `E_GIT` with git's last line. A failure removes the folder the call created. The engine waits 31 minutes.
- `git.setIdentity {name, email}` → `{name, email}`: `git config --global user.name` / `user.email`.
- `git.github.status {refresh?}` → `{state: "ready"|"signin"|"none"|"offline"|"error", via: "gh"|"token"|null,
  login, gh: {installed, signedIn}, token: {stored, canStore}, message}`: GitHub CLI when it is signed in,
  else the token saved in the PC's keychain (checked with `GET /user`). `message` is "" when ready. Cached
  60 s when ready, 10 s otherwise; `refresh:true` asks again.
- `git.github.setToken {token}` → `{login}`: checks the token (`[A-Za-z0-9_]{20,255}`) with GitHub, then
  saves it in the keychain (`E_GH_NOSTORE` without one, as in `tp-door --serve`). `git.github.clearToken {}` →
  `{removed}`. No method returns the token.
- `git.github.publish {ws, root?, name?, private?=true, description?}` → `{fullName, url, remote, branch,
  created, pushed:true}`: the repository's top folder, on a branch, with a commit (`E_REFUSED` /
  `E_NOCHANGES`). Without an `origin`, GitHub creates the repository (`name` defaults to the folder's name)
  and its clone URL becomes `origin`; an `origin` on the same GitHub account is pushed again
  (`created:false`; `E_REFUSED` when `private` is true and that repository is public on GitHub); any other
  `origin` is `E_REFUSED`. Then `push -u origin <branch>` (35 s). A failure
  after the create is `E_GIT` "Created <fullName> on GitHub, but the push failed: …" with
  `data {created:true, url, fullName}`. Then `git.changed`. Needs git 2.31.

History and remotes (app services; an older PC or a VS Code window answers "unknown method", and the
workbench then hides its Graph section). Each takes `root?` (as `git.commit`; default: the repository of the
first root); git runs with argv only and never prompts (`GIT_TERMINAL_PROMPT=0`, no askpass). Over HTTPS to
github.com they use the token of GitHub CLI or the saved one, as `git.github.publish` does (once more without
it when GitHub refuses it), else the PC's own credential helper or SSH setup. One call stays under 60 s (each
git run at most 45 s); the network calls end with `git.changed`.
- `git.log {ws, root?, limit?=200 (1..2000), skip?=0, all?=false, refs?}` → `{root, head, branch, upstream,
  headRef, upstreamRef, baseRef, mergeBase, filter, refs, commits: [{hash, parents:[hash], subject, author,
  email, date, refs:[{id, name, kind}]}], more}`: `git log --topo-order --decorate=full`, newest first, with
  VS Code's history item reference filter: by default "Auto" (HEAD, its upstream and its base branch);
  `all:true` every branch, remote branch and tag; `refs` (1..100 full ref names, e.g. `refs/heads/x`) those
  refs only (none of them left: "Auto"). `filter` is the one used: `"auto"`, `"all"` or the ref names; `refs`
  are its refs `{id, name, revision}` (empty for "all"). `headRef` is `{id: refs/heads/<branch> (the commit
  when detached), name, revision}`; `upstreamRef` the branch's upstream when it exists here; `baseRef` the
  remote branch it was made from as VS Code's Git extension finds it (`branch.<name>.vscode-merge-base`, the
  reflog, else the default remote's HEAD; read only), null when it is the upstream; `mergeBase` the merge base
  of HEAD and its upstream (where the Graph puts "Incoming Changes"). `date` is the author time in unix
  seconds; a commit ref's `id` is its full name (`HEAD` when detached) and `kind` is `head` (the checked-out
  branch, or `HEAD` when detached), `branch`, `remote` (`origin/main`; a remote's HEAD is left out) or `tag`.
  `upstream` is `origin/main` or null; `head` is null (and `commits` empty) before the first commit; `more`:
  there are older commits (ask again with `skip`).
- `git.refs {ws, root?}` → `{root, refs: [{id, name, kind: branch|remote|tag, revision}], more}`: every
  branch, remote branch and tag (at most 5000; a remote's HEAD is left out), branches first, then remote
  branches, then tags, each by name; `revision` is the commit (an annotated tag's peeled commit). For the
  Graph's History Item Reference Picker.
- `git.commitChanges {ws, root?, hash, base?}` → `{root, hash, base, files: [{path, oldPath?, status: A|M|D|R|C|T}],
  truncated}`: the files a commit changed, for a Graph row expanded — against its first parent (a merge too;
  a root commit against the empty tree: `base` null), `git diff-tree -r -M --name-status -z`; with `base`,
  the files changed between `base` and `hash` (`git diff --name-status -z -M`; Incoming / Outgoing Changes:
  the merge base and the upstream / HEAD). `hash` / `base` are a commit hash (short or full), a branch, a tag
  or `HEAD` with `^` / `~` suffixes, resolved to commits first (`E_BADPARAM` for anything that starts with `-`
  or holds `..`, `:`, `@`, spaces; `E_NOTFOUND` when no such commit); the answer's `hash` / `base` are full
  hashes. Read only. `path` / `oldPath` (renames and copies) are absolute; at most 3000 files (`truncated`).
  A file's two sides are `git.show` at `<hash>^` (or `base`) and at `hash`.
- `git.fetch {ws, root?, remote?}` → `{root, remote}`: `git fetch --prune <remote>`; default: the upstream's
  remote, else `origin`, else the only remote (`E_NOREMOTE` without one).
- `git.pull {ws, root?}` → `{root, branch, upstream, from, to, updated}`: `git pull --no-rebase --ff-only` from
  the upstream. `E_REFUSED` when HEAD is detached, `E_NOUPSTREAM` without an upstream, `E_DIVERGED` (with
  `data {ahead, behind}`) when it cannot fast-forward, `E_DIRTY` when local changes are in the way.
- `git.push {ws, root?, remote?}` → `{root, branch, remote, upstream, setUpstream}`: the branch to its upstream;
  without one, `push -u <remote> <branch>` (remote as for fetch). `E_REJECTED` when the remote has commits
  that are not here.
- `git.sync {ws, root?, remote?}` → `{root, branch, pulled, pushed}`: `git.pull` (skipped, `pulled:null`,
  without an upstream), then `git.push`.
- `git.commit` also takes `amend?=false`: `git commit --amend` (a new message needs no staged changes;
  `E_NOCHANGES` before the first commit).
- `git.worktrees {ws, root?, counts?=true}` (2.4) → `{repo:{top, main}, list:[{path, name, branch?, head, detached, locked,
  prunable, main, current, changes, ahead, ws?}]}`: the worktrees of the repository (`git worktree list`; bare
  entries are not listed). `repo.top` is the asked checkout's top folder, `repo.main` the main checkout's;
  `path` is absolute and `name` its last part; `current`: the asked checkout; `changes`: its changed files
  (stops at 999); `ahead`: its commits on no remote; `ws`: when the folder is a known workspace. A prunable
  worktree (its folder is gone) has `changes` and `ahead` 0. `counts:false` (2.5) leaves both out of every entry and
  runs no git in the worktrees, for callers that need only the paths; an older PC ignores it and counts.

Event `git.changed {ws, available, repos:[{root, branch, ahead, behind, changes}]}`.

### 10.10 State and unsaved buffers

`state.get {ws}` → `{rev, doc}`; `state.patch {ws, set?, del?}` → `{rev}`; last writer wins per top-level key;
event `state.changed {ws, rev, keys, by:{client, device}, values?, deleted?}`. When the JSON of the changed values
is at most 32 KiB, the event carries them: `values: {key: value}` for the keys set and `deleted: [key]` for the
keys deleted (both present, possibly empty; together they cover every key of `keys`; a key both set and deleted
is deleted), so a client with the document at `rev - 1` applies them without a `state.get`. Larger: neither
field (read the document again). An older PC never sends them.

`buffer.put {ws, path, baseHash, content, origin?}` → `{path, savedAt}`; `buffer.list {ws}`;
`buffer.get {ws, path}`; `buffer.drop {ws, path}`; event `buffer.changed {ws, path, op, savedAt, device, by}`.

`origin` is an opaque per-client id (8–64 of `A–Z a–z 0–9 _ -`); a client restores a buffer without asking only
when the origin is its own. `device` is a display label.

### 10.11 Terminals of a workspace

`pty.create {…, ws?}` (`cwd` defaults to the first root; a relative `cwd` is resolved against it),
`pty.list {ws?}`, `pty.assign {id, ws|null}`; every Session gains `ws` (`null` when it belongs to no
workspace). Since M5 the app's services serve all of them (they hold the terminals and the folder links in one
process); the engine answers `pty.list {ws?}` from its cache, filtered by `ws`. A link survives restarts of
the engine and of the services, and a reboot (with §10.17).

M3: every Session gains `attention` (boolean): the terminal printed a BEL outside an OSC string (`ESC ] … BEL`
sets a title and does not count) since the last `pty.input` to it; `pty.input` clears it. A heuristic (a BEL
split across two output chunks counts).

### 10.12 The services link (in-process since desktop app M7)

The front door reaches the file services (tp-services) over an in-process link (`crates/tp-services/src/link.rs`,
the front door's side in `crates/tp-door/src/bus.rs`): the same JSON lines as below, as values on a channel, in
emission order, without a pipe, handshake or secret. **Removed in M7 phase C** (m67 WP7, the deletion PR), with
the Node engine and `tp-svc` that used them: the services pipe (`\\.\pipe\termpocket-svc-<h>` on Windows,
`$TMPDIR/tp-svc-<h>.sock` on macOS), the `{"t":"svc","pipe","secret"}` handoff on the engine's stdin, the
`hello` / `auth` handshake (HMAC labels `termpocket-svc` and `termpocket-svcclient`), the line limits before
auth, the pipe's DACL, and the M6 door parts of `ready` (§10.19).

The services' `ready` (`{"t":"ready","protocol":1,"version","features"}`) lists their own features (`fs git
workspace state buffer sync syncAuto gitClone`; M5: `pty2` while termpocket-ptyd is connected, `ptyTitle` while
it sends program titles; then, always last, `wsFocus` (the machine's focus of §10.7), `syncMirror`, `syncShelf`,
`syncWeb` and `handoff` (2.4, §10.15.3); an optional
`pty: {mode:"ptyd"|"node"|"none", pid, version, startedAt}` names the terminal host, for `/status`). Later changes
come as `{"t":"features","features":[…]}` (same optional `pty`): the front door updates its features and sends
`features.changed` to the clients, as on connect. After that:

- Calls `{"id","op":"call","m","p","client":{id,via,name,device,local,deviceId,kind}}` → `{"t":"res","id","ok","r"|"e",
  "code"?,"data"?}`. `via` is `relay`, `tailscale` or `direct` (anything else counts as `direct`); `deviceId` is
  `"local"`, `"legacy"`, `"d_…"` or `""` when unknown (M3); `kind` (M6) is the paired device's kind,
  `computer`, `phone`, `browser` or `""` (this PC, the master token, unknown).
- **`pty.*` (M5)** is forwarded like the other namespaces: every `pty.*` call goes to the services as is, except
  `pty.list`, which the engine answers from its cache (fed by `pty.changed` / `pty.exit` and a `pty.list` after
  every `ready`). `pty.input`, `pty.resize`, `pty.claimSize`, `pty.setVisible` and `pty.detach` are exempt from
  the per-client in-flight cap (16, `E_BUSY`): they have their own cap of 256 per client, so keystrokes are
  never refused; the services handle them in order. `pty.create` and `pty.restore` wait up to 25 s.
- **VS Code windows as pseudo clients (M5).** A mirrored terminal's window acts on it as the client
  `{"id":"vs:<windowId>","via":"direct","name":"VS Code","device":"<window name>","local":true,"deviceId":""}`
  (`pty.create` from the extension, `pty.attach` for the mirror, `mirror.input` → `pty.input`, `mirror.resize`
  → `pty.claimSize`, `mirror.closed` → `pty.kill`). Events addressed `to` a `vs:<windowId>` id (its `pty.data`
  and `pty.exit`) are routed by the engine to that window (`mirror.data`, `mirror.exit`); they never reach a
  phone socket.
- Notifications `{"op":"engine"|"client.closed"|"pty.mirror"|"sync.net"|"sync.push"|"net.res",…}`.
  `{"op":"engine","machineId","hostname",…}` introduces the front door after every `ready` (the M6 Node engine
  also sent where it listened, `port`, `host`, `pid`, and the door parts it delegated, `delegate`, §10.19).
  `{"op":"pty.mirror","id":"<pty id>","windowId":"…"|null}` (M5): the session is shown in that VS Code window
  (`Session.mirror`), or no longer (`null`); sent when a mirror opens or closes, and again for every open
  mirror after a reconnect. `{"op":"client.closed","client":{"id"}}` also ends a window's pseudo client
  (`vs:<windowId>`) when the window disconnects. The pre-M5 `pty.link`, `pty.unlink`, `pty.live` and
  `pty.attention` notifications and the `ptyWs` ready key are gone: the services hold the terminals, their
  folder links and `attention` themselves.
- Events `{"t":"evt","ev","p","to"?:[clientId]}` (with `to`: only those sockets, or VS Code windows for
  `vs:<windowId>` ids; without: all).
- **Ordering (M5).** The front door handles the lines of the link in order, so a caller sees the reply (e.g. a
  `pty.attach` snapshot) before any `pty.data` event that followed it on the link.

### 10.13 Devices and pairing (feature `devices`)

Every device other than this PC itself uses its own device token `d_<26 Crockford chars>.<43 base64url chars>`.
The PC keeps `devices.json` next to `config.json` (mode 0600): `{version:1, legacy:{enabled, lastSeen},
devices:[{id, name, kind, scope, tokenHash, createdAt, lastSeen, via, relayKeyShared?}]}`,
`tokenHash = base64url(sha256(token))`.
The token is never stored. The master token of `config.json` ("legacy pairing") is accepted from other devices only
while `legacy.enabled`; it is always accepted from this PC itself (a direct loopback socket with no proxy header and a
loopback `Host`). `/vscode` keeps its HMAC handshake; while legacy is off it accepts this PC itself only.

**Pairing.** A local client calls `pair.begin` (or the PC's `/pair` page shows) a one-time code: 10 characters of
`0123456789ABCDEFGHJKMNPQRSTVWXYZ`, shown `XXXXX-XXXXX`, valid 10 minutes, at most 3 at a time. Input is normalised
(uppercase, `-` and spaces removed, `O`→`0`, `I` and `L`→`1`). The QR link is `<base>/?m=<machineId>#pair=<code>`. A new
device opens `/ws` and sends as its FIRST message `pair.exchange {code, name, kind: computer|phone|browser}`. On a
match it receives the event `pair.waiting {pc, expires}` while the PC asks its user; then either
`{deviceId, token, machineId, name, scope:"full", routes}` (socket closed 1000) or `E_DENIED` (closed 4403). A wrong
code is `E_PAIR` (closed 4401) and counts as a failed auth; after 10 wrong codes every live code is void. Each code
works once. The device then connects again with `auth {token}`.

`auth` results add `deviceId` (`"local"`, `"legacy"` or `"d_…"`), `scope` (`"full"`) and `routes` `[{kind, url}]` (origins this PC
can be reached on: `tailscale`, `relay`, `manual`). `auth` may carry `probe:true` (a short status socket: no `device.connected`
or `devices.changed`). Clients save routes only after filtering (`tailscale`: `*.ts.net`; `relay`: the origin they used;
`manual`: never from the wire).

`devices.list {}` → `{devices:[{id, name, kind, scope, createdAt, lastSeen, via, online, current}],
legacy:{enabled, lastSeen, online}, pending:[…] (this PC only), you}`. `devices.revoke {id}` (this PC, or the device
itself); `devices.rename {id, name}`, `devices.kick {id}`, `devices.legacy {enabled}`, `pair.begin
{scope?}`, `pair.approve {req, allow}` (this PC only). `relay.share {}` → `{url, key}` (this PC or a paired computer);
`relay.set {url|null, key?, default?}` and `relay.makeDefault {}` (this PC only). Events to this PC's own clients:
`pair.pending {req, name, kind, via, ip, expires}`, `pair.done {req, result, deviceId?}`, `devices.changed {}`,
`device.connected {deviceId, name, kind, via}`. Revoking closes that device's sockets with 4401 `revoked`. Revoking a
paired phone or browser also deletes the browser sync device this PC made for it (§10.15.2); while the relay cannot
be reached its id waits in `sync.json` `removeLater` and is tried again hourly.

### 10.14 Relay 1.1 (several PCs on one relay)

PCs register on `/agent?m=<machineId>` (add `&default=0` for a PC that must never become the default); clients
connect to `/ws?m=<machineId>`. A client without `m` reaches the default machine (`RELAY_DEFAULT_MACHINE`, else the
first PC that registered without `default=0`; kept across restarts) when it is online, else the PC registered
without `m` (an agent older than 1.1) when one is online, else the (offline) default machine. `/ws?pair=<tag>` reaches
the PC that announced that pairing tag
(tag = first 32 hex of `sha256("termpocket-pair\n" + normalised code)`). A client never falls back from `m` to another
PC: an offline or unknown PC closes with 4503 `PC offline` / `unknown PC`; an unknown tag with 4404
`unknown pairing code`. `GET /healthz` → `{ok, relay, multi:true, pcOnline}`; `GET /healthz?m=<id>` → `{ok, relay,
multi:true, online, pcOnline, lastSeen, default}`; both with `Access-Control-Allow-Origin: *`. Control messages,
PC → relay: `{t:"ping",at}`, `{t:"pair",tags:[…]}` (≤3, replaces the PC's set), `{t:"make-default"}`; relay → PC:
`{t:"hello",relay,multi:true,machine,isDefault}`, `{t:"state",isDefault}`, `{t:"open",id,ip,origin,ua}`,
`{t:"cancel",id}`, `{t:"pong",at}`. A second connection with the same `m` replaces the first (close 4000 `replaced`).
Relay 1.5 with its update mirror on (§10.20) also sends relay → PC `{t:"update",version}` (`version` = the mirrored
desktop version): to every open control socket when a version becomes complete, and on every control connect right
after `hello` while it has a complete version. Never to a PC registered without `m`, never on `/agent/data`, never
with the mirror off. PCs before TermPocket 2.4 (and the 1.x agent) ignore it, like every unknown `t`.

### 10.15 Upload / Get (feature `sync`)

Files are uploaded encrypted to the user's own relay and fetched by the user's other computers, or exported
directly from an online PC. Everything is encrypted on the computer with the sync key K (128 bits, in the OS
keychain, never sent over the network; typed as a 28-character sync code). The relay stores ciphertext objects
(≤ 1 MiB each) and records (≤ 64 KiB) whose readable header holds only repository tags, the device id, a per-device
counter (dseq), object ids and sizes.

`sync.status {ws, refresh?}` → `{available, key, server, repos:[{root, branch, tags, remote, up, uploaded, skipped, commits,
streams:[{id, source, machine, branch, at, files:[{path, rel, op, state, local, binary, size}], commits?}],
lastGet?}]}` · `sync.upload {ws, paths?|all, commits?, force?}` · `sync.retract {ws, paths}` · `sync.preview {ws, stream,
path, which?}` (the `git.show` shape) · `sync.apply {ws, stream, paths?, commits?, choices?, expect?}` → `{batch, applied,
conflicts, skipped, commits?, group}` (pass `group` to join the previous call's Get) · `sync.undo {ws, batch?, force?}`
(undoes the newest Get, all its batches) · `sync.dismiss {ws, stream, paths?}` · `sync.export {tags, kid, nonce,
branch?, cursor?}` → page (records sealed for `"live:<nonce>"`, so a page cannot be replayed into another Get) ·
`sync.import {ws, page, nonce}`. Event `sync.changed {ws, reason}`. `remote`: `{name, url}` of the remote the branch
tracks (else `origin`), without a user name or password in the address, or `null`.

File states: `have` (same as yours), `clean` (you did not change it: Get replaces it), `merge` (both changed different
lines), `conflict` (same lines, a delete, or binary: Get needs a choice), `markers`, `expired` (gone from the server
after 30 days), `outside` (not in this folder), `check` (being compared).

Get never writes over a local change without the user choosing; every Get is logged in
`<git-common-dir>/termpocket/apply-log.jsonl` and can be undone. Errors: `E_SYNC_NOKEY` `E_SYNC_NOSERVER` `E_SYNC_OFFLINE`
`E_SYNC_FULL` `E_SYNC_KEY` `E_SYNC_EXPIRED` `E_SYNC_DAMAGED` `E_SYNC_OLD`.

**Auto-sync (feature `syncAuto`; "Continue on this Mac").** A folder's repository can be linked with the same
repository on one other computer (`peer`). While linked, the services upload what is saved (3 s after the last
change, when the working tree is stable for two looks; at most every 20 s while it keeps changing) and Get what the
peer uploads, but only files that are `clean` or `merge` and not open with unsaved changes; anything else pauses
the link until the user acts. Links are kept in `<data>/sync/links.json` (at most 128) and work without a window.
A link is looked at every 15 s while it is busy and every 5 minutes once it has been quiet for 10 minutes (a change
in the folder or in an editor brings it back at once); each link's looks are spread over the 15 s by its key.

```text
Link: {ws, root, tags, branch, peer:{machineId, name, ws?}, on:true, since,
       state:"idle"|"uploading"|"getting"|"conflict"|"held"|"branch"|"offline"|"noserver"|"error",
       lastUp?, lastGet?, detail?, conflicts?:[abs path], held?:[abs path], from?}
sync.link {ws, root?, peer, on:true} → Link     link the repository (root, else the folder's first);
                                                 one link per repository, a new peer replaces the old
sync.link {ws, root?, on:false} → null          stop (root, else every link of the folder); works when
                                                 the folder is gone
sync.links {ws?} → {links:[Link]}               all links, or the folder's
sync.auto {ws, root?, now:"upload"|"get"} → Link   run one step now (waits up to 60 s for a running
                                                 step); E_NOTFOUND when the folder is not linked
sync.hold {ws, paths:[abs]} → true              the caller's unsaved documents (replaces its list;
                                                 [] clears it; dropped when the caller disconnects)
Event sync.auto {ws, root, state, at, from?, files?, conflicts?, held?, detail?}
                                                 after each step and each change of state; state "off"
                                                 when the link was removed
```

States: `conflict` (the peer's version of a file you changed too: Source Control's Get resolves it), `held` (a file
the peer changed is open with unsaved changes here, or any file of the repository when the peer's commits
would fast-forward it: save or revert it), `branch` (`detail`: the peer's branch; the
link waits until both are on the same branch), `offline` / `noserver` (waits for the relay; retried after 1, then
5 minutes), `error` (`detail`; e.g. "the folder is gone", or another repository is now in the folder). Both
computers run the services' auto-sync; each side links its own folder (`peer.machineId` = the other engine's
machineId). Every Get is logged and can be undone as in Source Control.

When the peer's stream needs commits that are not here (the peer pushed its branch and that HEAD is missing, or the
original version of a file or the commits' base is missing: `needs-base`), the link runs one quiet `git pull
--ff-only` of the branch (only `git fetch` while an editor has unsaved changes to a file the fast-forward changes;
with the saved GitHub token), once per version of the peer's stream, and compares again. The fast-forward goes to
the peer's HEAD when that commit is here, else to the branch's upstream; a branch with no upstream gets `origin/<b>`
as its upstream when that is at or behind the peer's HEAD. A branch that is behind a peer HEAD that is here is
fast-forwarded on the next pass too (as with a Get: never while a file it changes is held, never over changes
here). A fast-forward that waits pauses the link: `held` with the unsaved files it changes (it goes on once they
are saved or reverted), `conflict` with the files changed here that are in its way. While the peer's HEAD is not
here, or after a fetch that failed, the link does not note that version of the stream as taken: the next pass
compares again. When the sync key is loaded for the first time after the start and the relay is
reachable, the services fetch once (a cold start misses no push).

**Unsaved buffers (record kind `buffers`).** While linked, each side also uploads the unsaved buffers its own
editors hold for files of the repository, as one record of kind `buffers` per stream (it replaces the stream's
previous one; an empty one clears them): `files:[{path, op:"put", mode, oid, size, chunk, objs, base?:{oid, size}}]`
(`path` relative to the repository's top; the content as objects, `oid` = `git hash-object --no-filters` of it;
`base` when the buffer was edited from the file as it is on disk) and `origins:{path: editor origin}`. At most 64
buffers, 1 MiB each and 8 MiB in all; secrets (`.env`, keys) are never sent. It is uploaded after the files, with
the same 3 s debounce, and when a buffer changes. The other side restores the newest one as foreign unsaved buffers
(`buffer.list`: `origin` = the uploader's, `device` = the peer's name), with that file's line endings; it never
writes a file and never replaces a buffer of one of its own editors; the peer's buffers that are gone are dropped.
Older services ignore the kind (with a warning).

**Mirror (feature `syncMirror`; "work continues when the PC is off").** Every computer with the sync key keeps a
catalogue of its repositories on the relay, as a vault ref (relay 1.3, §10.16): the services put it on start, 10 s
after a change (a repository seen for the first time, a new branch or HEAD) and at least every 7 days. A computer
that mirrors another one copies the repositories of that computer's catalogue and links each copy with it, so
either side can go on while the other is off.

```text
Catalogue (vault ref, label "catalog\n" + machineId):
  {v:1, machine:{id, name, os}, at, repos:[{name, remote, root, branch, head, ws, top, tags}]}
  remote without a password, and without a user name except in ssh:// ("" without one);
  at most 128 repositories, the newest first
sync.mirror.get {} → {peers:[Peer], error?}       the computers mirrored here (error: the relay
                                                 keeps no vault, E_RELAY_OLD)
sync.mirror.set {peer:{machineId, name}, on, parent?} → as sync.mirror.get
                                                 on: copy and link that computer's repositories
                                                 into parent (absolute; default ~/TermPocket
                                                 Projects/<name>, %USERPROFILE% on Windows);
                                                 off: remove the links the mirror made (the
                                                 copies stay). Not this computer (E_BADPARAM);
                                                 at most 8 computers (E_LIMIT)
Peer: {machineId, name, on, parent, repos:[{name, remote, state, ws?, top?, error?}], error?}
  state: "waiting" | "cloning" | "copied" | "needs-token" | "error" | "skipped"
Event sync.mirror.changed {}                     after any change of sync.mirror.get
```

A pass works on one repository at a time: it uses a copy that is already here (a known repository with one of the
entry's tags, else the copy it made before), else clones `remote` into `parent/<name>` (`<name> (2)`, … when that
is taken) with the saved GitHub token and checks out the entry's branch (the remote's default when it has no such
branch); then it opens the copy's folder and links it with the peer (`peer.ws` = the entry's `ws`). `needs-token`:
git could not sign in (save a token; the next pass tries again); `skipped`: no remote, a remote that cannot be cloned
from here, or a copy linked to a third computer (one link per repository), and (2.4) `skipped` with `error:"not
copied yet"`: the download policy below left it out (the Sync problems row "<name>: not copied yet." with [Copy]);
`error`: anything else (`error`). Passes run on `sync.mirror.set`, every 10 minutes, and when the relay announces a
new catalogue of a mirrored computer: the engine passes `{t:"vault", tag, ver, dev}` to the services as
`{"op":"sync.vault","tag","ver","dev"}`. 2.4: also when the engine's hello brings a new vault generation
(`{"op":"sync.vault","gen"}`: the pushes sent while this computer was away or asleep never came), and after a wake
from more than 10 minutes away. State: `<data>/sync/mirror.json`.

**2.4 additions (feature `handoff`): worktrees and the download policy.** A 2.3 reader reads only `repos` and
their 2.3 fields.

```text
Catalogue: repos:[{…, wt?, lastUp?, at?, active?}]   wt: the main checkout's worktree id; at: its last use,
                                                 rounded to the day; active: a terminal or window has it now
           wts?:[{wt, origin:{machine, wt}, wtTag, mainWt, name, top, rel?, branch?, head?, detached, base?,
                  unpushed, changes, ws?, at, lastUp?, active?, from?, kept?, remadeAt?}]
                                                 its linked worktrees: at most 8 per repository, 64 in all
           gone?:[{wt, origin, at}]              worktrees removed there, kept 7 days (at most 128)
```

- A linked worktree's stream has `tags:[wtTag]` only, `wtTag` = the tag of the label `"wt\n" + origin.machine +
  "\n" + origin.wt` (the computer and worktree where it was first published; its copies keep that origin), so both
  sides' streams of one worktree share the tag; a 2.3 computer never matches them. `rel`: the folder relative to the
  main checkout when nested (`/`-separated, no `..`; an unsafe one is skipped with a problem row); `base`: the merge
  base with the upstream, else `origin/HEAD`, when there are unpushed commits. `kept`: a copy kept after the
  worktree it copies was removed; `remadeAt`: when the worktree was made again with the id of a removed one; `from`:
  the reader's worktree id of the kept copy this worktree was made again from ([Make it again]). Sealing drops the
  oldest worktrees first, then repositories, never `gone`.
- Download policy: unless `copyAll` (§10.15.3), a pass copies only the entries that are active, used in the last 14
  days, asked for with [Copy] (`sync.handoff.fix`), or have no `at` (a 2.3 catalogue). Clones and fetches wait 60 s
  after each other; https ones go through the local download proxy (127.0.0.1, port 443 only), so the download
  speed limit applies. A fetch through the proxy ends when it gets less than 1000 bytes/s for 60 s.
- A worktree of a mirrored computer is made inside the main copy at `rel`, else beside it (`name`, `name (2)`, …),
  on its branch (the local one, else a tracking branch after a quiet fetch, else a new branch at `base`, else, with
  no commits of its own (`unpushed` 0), a new branch at `head`, else detached at `head`), then linked with
  `peer_wt`. A worktree folder deleted by hand there is forgotten by git (by the path git keeps) right before the
  copy is made again. One that was first made on this computer is linked to its checkout here, unless it was made
  here again with the id of a removed one and the peer's copy is on another branch (a `worktree` row "MACBOOK has an
  older copy of worktree <name>, on branch <b>."). A copy is removed only when the peer lists it in `gone` and it
  has nothing that would be lost (no changes, only empty ignored files, no commits the peer lacks), never with
  `--force` and never its branch; otherwise it is kept with a Sync problems row ([Remove here]): its links go, and it
  is never the copy of a worktree the peer makes again with that id (that one gets a copy of its own; the kept row
  stays, and Remove here then removes only the kept copy). A worktree missing from the catalogue is never removed.
- A copy the peer kept is linked to a worktree made here again only when that worktree was made from it or the
  user asked for it with [Make it again]; otherwise its link goes. A worktree the peer made again from this
  computer's kept copy (`from`) takes that copy back: it is no longer kept. A copy made before the peer made its
  worktree again (another `remadeAt`: the tombstone was missed) goes as a removed worktree's copy does (its links go
  at once; removed when nothing would be lost, else kept), and the new worktree gets a copy of its own, with a new
  link. When a kept copy is in the folder a nested worktree needs, the copy is made beside it (`<rel> (2)`, `<rel>
  (3)`, …; its link names the peer's folder, so a terminal there goes on in the new copy); only when none of those
  is free, its row says "<name>: not copied: the kept copy of the removed worktree is in its folder." ([Remove
  here], which removes that kept copy). A kept copy whose folder was deleted by hand is forgotten.
- The worktrees of a mirrored computer are not listed in `sync.mirror.get` `repos`: they appear only as Sync
  problems rows (§10.15.3) when something needs the user.

Vault refs: the tag of a label is `hex(HMAC-SHA256(K_index, label))[..32]` (labels: `"catalog\n" + machineId`,
`"shelfidx\n" + machineId`, `"shelf\n" + machineId + "\n" + sessionId`; the server copy's `"webidx\n" + machineId`,
`"tree\n" + machineId + "\n" + repoKey`, `"webedits\n" + webMachineId + "\n" + treeTag`, §10.15.2; 2.4's
`"claude\n" + sid` and `"leasereq\n" + sid`, §10.15.4); the body is sealed as `"TPV1"`, codec
(0 raw, 1 deflate), three zero bytes, kid (8), salt (16), then AES-256-GCM with key and nonce from HKDF-SHA256(K,
salt, "termpocket-sync v1 vault") and AAD = the 32 header bytes + `"tp-vault-v1\n"` + tag; at most 65 536 bytes
sealed. `E_RELAY_OLD`: the relay has no `/sync/v1/vault` (older than 1.3).

Engine-only methods (this PC): `syncnet.status/ensure/set/forget/devices/remove`; `syncnet.enroll {machineId, name}`
(this PC or a paired computer) → a relay sync credential for that computer; `syncnet.webList {}` and
`syncnet.webRemove {id}` (this PC) and `syncnet.enrollWeb` (a paired phone or browser): the server copy's browser
devices, §10.15.2.

Services pipe: the host may send `{"t":"net","id","req":{method, path, query?, json?|b64?}}` for an allowlisted
`/sync/v1` path; the engine answers `{"op":"net.res","id","status","json"|"b64"|"e"}` and reports
`{"op":"sync.net","state","dev","epoch","limits","push"}` and `{"op":"sync.push",…}`.

**Record fields prev, got and restore entries; ff-prep; branch follow.** 2.4; not advertised (2.3 readers ignore
the new fields and apply restore entries with their own rule).

- `FileEntry.prev` (optional oid): what the uploader last received from this computer for the path (for a `rename`,
  for `orig`). With `prev` the receiver takes the entry when its file is `prev` (Clean), else merges from `prev` when
  that blob is here, else it is a conflict (`NO_BASE`); it never falls back to the uploader's HEAD version, so a
  revert to HEAD here is not undone. A `delete` is taken when the file is `prev` or the base. Without `prev`: the 2.3
  rule. An invalid `prev` is dropped and its entry kept.
- `Body.got` (optional, path → oid, at most 2000 paths): what the uploader last received from this computer, for the
  paths a record lists and, on a `bundle` record, for every path its commits change (cut until the body fits). A
  `bundle` record replaces the stream's map; `put` and `set` records add to it.
- Restore entries: a `set` from a link carries, for each path the previous set listed (oid L) that it no longer
  carries, `{op:"put", oid:<HEAD's blob>, base:{oid:L, size, objs:null}}` when the file is clean against HEAD here, or
  `{op:"delete", base:{oid:L, size, objs:null}}` when it is gone from the work tree and not in HEAD; never one for a
  path that still exists but is left out (ignored, over 8 MiB, LFS, a secret name). A restore entry is repeated in
  later sets for 7 days, at most 500 per set (the oldest dropped), within the 2000 files of an upload. The link's
  upload answers `listed` (path → `{oid, size, restoreSince}`, what the next set compares with) and `secret` (at most
  20 paths held back by the secret names). A publish-only upload hashes new content in a scratch object directory
  under `termpocket/tmp` (removed after): the repository gets no loose objects.
- ff-prep, before `merge --ff-only` to a bundle tip: each path that differs between HEAD and the tip and is changed
  here is staged when it already is the tip's version (or the tip deletes it and it is gone); it is written from the
  tip and staged when it is this computer's uploaded version and the record's `got` says the commit was built on it,
  or when it is the uploader's own version that this computer received from it (the link's `got` and echo; HEAD's
  file is then exactly what the peer sent); anything else is a conflict. On a conflict nothing changes and Get answers `commits.how:"conflict"`, the paths with
  "changed here and in a commit on <name>", instead of `E_GIT`. The prep is apply-log batch kind `ffprep`: a `stage`
  line per path (the old bytes backed up, the index entry it had, the sha256 after) before anything changes, and
  `staged` on its `done` line. Undo puts the bytes and index entries back once the fast-forward is undone; a merge
  that fails puts them back at once.
- Commits for the checked-out branch: Get fast-forwards (`ff`) when the tip is ahead of HEAD and HEAD is the
  bundle's base, behind it, or between it and the tip (a second bundle from the same base after the first one). When
  HEAD has commits of its own, the auto-sync's Get leaves the commits (`commits.how:"branch"`, no branch is made); a
  Get the user runs puts them on `<b>-from-<slug>` as before.
- Branch follow, when the peer switched to branch b (a detached peer is never followed): refused with `E_SYNC_LOCAL
  {paths}` ("<name> switched to <b>. This copy has its own changes on <a>.") when a changed path here is neither the
  peer's version nor this computer's upload that the peer got, and with `E_SYNC_BRANCH_BUSY` ("<name> is on <b>, which
  another folder here uses."). Otherwise the stream's commits are added, and b is fast-forwarded (`switched`), created
  at the commits or the peer's HEAD (`created`) or from `origin/<b>` after a quiet fetch (`fetched`); with none of
  these, `E_SYNC_NEEDS_BASE`. A peer HEAD that is not here yet is fetched first (before the repository is locked, so
  a slow fetch holds up nothing else): a new b is never made at an older
  `origin/<b>`. A local b with commits the peer never got is not switched to: the peer's commits go to
  `<b>-from-<slug>` (`frombranch`). Then ff-prep and `git switch b` (never forced), as apply-log batch kind `follow`
  (its ref lines, then a `HEAD` ref line `switch` from the old branch); Undo switches back and restores the refs and
  the staged paths, and a failed switch puts everything back at once.

#### 10.15.1 Terminal shelf (feature `syncShelf`)

With the sync key, a relay 1.3 (its vault, §10.16) and the setting on, each computer keeps a sealed copy of the last
output of each live or dormant terminal (at most 32, newest output first) in the relay's vault, so another computer
of the same key can read it while this one is off. Read-only: nothing on the shelf can be typed into.

```
sync.shelf.list {machineId} → {machineId, at|null, terms:[{id, ws|null, title, cwd, cols, rows, at}]}
                                                 that computer's index on the relay (kept in memory
                                                 30 s); no index: at null, terms []
sync.shelf.get {machineId, id} → {id, ws|null, title, cwd, cols, rows, at, vt}
                                                 one terminal's copy; E_NOTFOUND when it is not on
                                                 that computer's shelf
sync.shelf.set {on} → {on, state, detail?}      this computer's setting (default on); state starting |
                                                 on | off | nohistory | nohost | nokey | noserver |
                                                 offline | old | full | error
Event sync.shelf.changed {machineId}            a shelf this computer has read changed (a vault push
                                                 for one of its refs; 500 ms coalesced per computer)
```

`machineId` is the engine's machineId of that computer (as in `sync.link`); without the sync key → `E_SYNC_NOKEY`,
an unreadable copy → `E_SYNC_DAMAGED`, a relay older than 1.3 → `E_RELAY_OLD`. `at` is when the terminal's output
last moved (ms); `title` is the user's name for it, else the program's title, else the shell; `ws` its folder.

Refs (vault labels, each sealed with the key): terminal `"shelf\n" + machineId + "\n" + id`, body
`{v:1, id, ws, title, cwd, cols, rows, at, vt}`; index `"shelfidx\n" + machineId`, body
`{v:1, machine, at, terms:[{id, tag, ws, title, cwd, cols, rows, at}]}` (`tag`: the terminal's ref). `vt` redraws the
terminal on a reset xterm.js of `cols`×`rows`: the terminal host's snapshot with 200 lines of history; when the sealed
body is over 64 KiB, with 100, then the screen alone (the pen and link of the dropped history carried over). A host
without a screen model gives the end of the raw output instead.

A copy is put only when the output moved: after 15 s of quiet, at least 60 s after the terminal's last copy, at most
5 minutes late while the output goes on, and at once on exit, dormant and app quit (`Services::flush_shelf`, called
before the engine link goes); a copy that did not change is put again after 7 days. A closed terminal, or one outside
the newest 32, loses its ref and its index entry. The setting is off while `terminalHistoryOnDisk` is false; turning
it off deletes the index and every ref. What was put is kept in `<data>/sync/shelf.json`; another key or machineId
deletes the old refs. `E_RELAY_OLD` pauses the shelf 30 minutes (state `old`), an unreachable relay 1, then 5 minutes.

Services pipe: the engine passes the relay's vault push as `{"op":"sync.vault","tag","ver","dev"}` and the vault
generation of its hello as `{"op":"sync.vault","gen"}` (a new generation: every shelf is read again). `syncShelf` is
advertised after `wsFocus`.

**2.4 additions (feature `handoff`).** All additive: a 2.3 reader ignores the new fields, and the inline `vt` keeps
its 2.3 fit.

```
sync.shelf.list {machineId} → terms:[{…, lines, hasFull, claude?, closed?, trusted, conv?}]
sync.shelf.get {machineId, id, full?, tail?} → {…, lines, hasFull, full, claude?, closed?, trusted}
                                                 full:true: the full scrollback when the ref has one
                                                 (full says whether vt is it); tail:n (1..3000): only
                                                 the last n lines
sync.shelf.status {} → {state:"on"|"off"|"consent"|"nokey"|"noserver"|"old"|"nohistory"|"budget",
                        copies, at|null, error?}  read-only; the shelf's state now
```

- Body (still `v:1`): `claude:{sessionId, running, configDir, cfgName, cwd, lastCwd?, args}` (a Claude terminal;
  `cfgName` is the last part of `configDir`, e.g. `.claude-a`), `lines` (history lines in `vt`), `full:{o, size,
  chunk, lines, at}` and `closed:{at, why:"shutdown"|"sleep"|"quit"|"exit"}` (written by the last flush before the
  computer stops, cleared by the next normal put). The index entry adds `claude:{sessionId, running, cfgName}`,
  `lines`, `hasFull` and `closed`.
- Full scrollback: 3000 history lines (1000 when 3000 do not fit in 2 MiB), deflated and sealed as the objects of
  `plan_blob(key, "vt:" + sha256hex(plain), size, chunk)`, listed in the ref's `objs`. Put on exit and dormant, in
  the quit and exit flushes, and at most every 30 minutes while the terminal changes; an unchanged snapshot keeps its
  `o`. It counts against the daily `fullvt` budget (over it: skipped, state `budget`).
- Gate: once `handoff.json` exists, the shelf runs only while handoff, its terminals switch and the consent are on;
  `sync.shelf.set` no longer decides. Without `handoff.json` the 2.3 default stays (on with the key).
- `trusted`: true when the ref was written by that computer's own device (`dev` of the ref == the device the vault
  listing names for that machineId), false when not (no `dev`, or another device), null on a relay 1.3 (its listing
  has no `web`). `sync.shelf.get` reads the listing again and checks the `dev` of the ref version it read (another
  version: false); it fails when the listing cannot be read. A shelf push clears the cached listing. Continue
  refuses an untrusted copy, and continues a Claude copy whose `trusted` is null only once confirmed (`confirm`,
  §10.15.4).
- `conv`: a Claude terminal's conversation lease `{holder, name, live, beat, at}` (when a computer holds it).

Continuing a copy as a live terminal (`sync.handoff.continue`), Take back, the hand-over and the restore gate of
Claude terminals are in §10.15.4.

#### 10.15.2 Server copy for the website (feature `syncWeb`)

With Server copy on (Welcome › Server copy, off by default), a computer keeps an end-to-end encrypted copy of its
projects in the relay's vault (relay 1.4, §10.16), so the website can open and edit them while every computer is
off; the edits reach the computer when it is on again. Nothing is written, read or applied while it is off. K never
leaves a computer or a browser: the website gets it only when the user types the sync code there. `syncWeb` is
advertised after `syncShelf`; it only says the methods exist (the website looks at `sync.web.get().on`).

```
sync.web.get {} → {on, state, detail?, budget:{limit, used, files},
                   projects:[{key, name, top, ws, state, files, kept, bytes, at, changed, why?}],
                   edits:[{tag, browser:{machine, name}, project:{name, top}, seq,
                           state:"waiting"|"applied"|"orphan"|"unreadable", files:[{path, how, copy?, why?}], at}],
                   pending}                      state off | ok | old (the relay has no web:1; checked
                                                 hourly) | nokey | full | error; pending = files not applied
sync.web.set {on} → as get                      local windows and paired devices; turning it off applies
                                                 the waiting edits first (≤ 30 s), deletes the trees and
                                                 writes the index with on:false
sync.web.flush {budgetMs?} → {done, left}       puts the dirty trees now
sync.web.proof {machineId, nonce, proof} → {ok, kid}
                                                 the door's own call only (local, no socket; the door
                                                 refuses it from /ws); ok = constant-time equal to
                                                 vault_tag("web-enroll\n" + nonce + "\n" + machineId);
                                                 no key → E_SYNC_NOKEY
Event sync.web.changed {}
```

State: `<data>/sync/web.json` `{v:1, on, kid, machine, idx, trees:{<repoKey>:…}, browsers:{<web id>:{dev, name,
seen, old?}}, seqs:{<tag>:seq}, edits:{<tag>:…}, acks:[…]}` (`old`: up to 8 devices that browser had before). At quit
the desktop host calls `Services::flush_web` (5 s, after `flush_shelf`): the dirty roots are put with the last
manifest; a tree whose HEAD moved since that manifest is skipped (`E_BUSY`, logged): it keeps its state and is put
after the next start.

**Refs.** Every body is sealed with `seal_vault` (the AAD holds its tag) and has `n`, a counter of its writer that
only grows; readers keep the highest `n` per tag and show the sealed `changed`/`at` time. A reader uses a `webidx` or
`tree` ref (and a `shelfidx`/`shelf` ref) only when `ref.dev` is the `dev` of that machine in `GET /vault machines`
and the body's `machine.id` is the machine of the label. Per computer: one `webidx` and one `tree` per checkout
(≤ 128). `machineId` is the computer's machineId, `repoKey` is its `syncgit::repo_key` (it differs per computer, so
browsers take tree tags from `webidx` and never compute them).

```text
webidx  {v:1, kind:"webidx", n, at, on, machine:{id, name, os:"windows"|"mac"|"linux"},
         budget:{limit, used, files},
         projects:[{key, tag, name, remote, tags, ws, top, branch, head, changed, at, ver, n, files, kept, bytes,
                    state:"ok"|"partial"|"too-big"|"error", why?, links:[{machine, ws}]}],
         acks:[{tag, seq, at, done, files:[{path, how, oid?, copy?, why?}], more?}]}
tree    {v:1, kind:"tree", n, at, changed, machine:{id, name},
         repo:{name, hash:"sha1"|"sha256", tags, remote, top, ws, key}, branch, head, treeOid, chunk,
         base:{o:"manifest:<64 hex>", size, files, kept, bytes},
         overlay:{files:[[path, op, mode, oid, size, flag]]} | {o:"overlay:<64 hex>", size},
         state:"ok"|"partial", why?}
webedits {v:1, kind:"webedits", seq, at, stream:{machine:"web_<20 hex>", name, wt:<treeTag[0..16]>, branch, head},
         repo:{hash}, target:{tree:<treeTag>, machine:<owner machineId>, ws, tags, key, n}, files:[FileEntry…]}
```

`webidx`: ≤ 128 projects, ≤ 32 acks kept 30 days, ≤ 64 files listed per ack (`more`: the rest). A sealed body over
65,536 bytes drops `done` acks oldest first, then lists 16 files per ack, then keeps 3/4 of the projects (the oldest
`changed` go). `how` is `saved | merged | same | copy | kept | waiting`; `why` (waiting) is `missing | odd | sparse |
orphan | unreadable`; `links` are the checkout's auto-sync peers. Put 10 s after a change of its summary, 2 s after an
ack, not at all when nothing but `at`/`n` would change. An index with `on:false` is deleted 30 days later.

**Tree content.** The manifest object is the HEAD tree as JSON without spaces, files sorted by path bytes:
`{"v":1,"kind":"manifest","hash":"sha1","commit":"<oid>","tree":"<oid>","chunk":<C>,"files":[[path,mode,oid,size,flag],…]}`,
object `O = "manifest:" + sha256hex(plaintext)`, sealed in the `plan_blob(key, O, size, chunk)` objects. The overlay
is the working tree as saved: the files Upload would send (modified, deleted, untracked and not ignored), hashed into
the computer's object database (so the owner always has the bases); `op` `put` or `delete` (a rename is both), `oid`
and `size` null for a delete; more than 5,000 entries: no tree (state `too-big`). When the root would be over 8 KiB
the overlay moves to an object `{"v":1,"kind":"overlay","files":[…]}` (`"overlay:" + sha256hex`). `chunk` is
`limits.obj - 1024` when the tree is written; every object of the tree uses it. Flags: `k` = content kept (text,
≤ 1 MiB); not kept: `binary`, `large`, `secret`, `lfs`, `link`, `module`, `name` (not a valid path), `quota` (no
room). Content is in git blob form, in the same objects Upload makes (`plan_blob(key, oid, size, chunk)`); readers
check the blob oid (sha256 for `manifest:` and `overlay:`). Kept first: the overlay's content, then the HEAD versions
of the overlay's paths (newest `changed` project first), then the other HEAD files, smallest first. The budget per
computer is `floor(0.5 × vault quota / max(1, webidx refs))` (object bytes + 10 × root and index bytes), at most
50,000 objects; the kept set changes only when it is more than 10% over; no new content above 85% of the vault.
Base content is pinned by up to 8 stable pin sets (by the id's first hex digit), rebuilt at most daily or when more
than 20% of their ids are no longer kept; the rest goes in `objs` (≤ 256), then up to 4 delta pin sets.

Puts: 60 s after the last change, at most 5 minutes late, 10 s after a HEAD move or an applied web edit, at least
60 s apart per tree, at most 20 vault writes a minute, one build at a time; the first copy one project at a time at
≤ 150 KB/s and at least 250 ms between object PUTs, one `have` (≤ `limits.have` ids) for each batch of objects before
it is uploaded. A pass stops after 5 minutes (an upload goes on in the next one, so edits and acks are not held up).
A HEAD with more than 20,000 files is listed once (state `too-big` until HEAD moves). A repository that is gone
(24 h), a turned-off Server copy, another key or machineId delete the refs; a computer missing from `GET /vault
machines` for 7 days loses its index and trees.
E_STALE: the relay's `ver`, 3 tries; E_MISSING: upload, then once more; 507: state `full` for 15 minutes.

**Edits.** A browser writes one `webedits` ref per tree it edits (no pins; ≤ 128 files, ≤ 256 ids, `objs` = every
content and base id of the body, `seq = max(last + 1, now ms)`). A computer applies them when it owns the tree
(`target.machine`); a computer linked with the owner's checkout applies them only while the owner is offline or its
index is missing, off or without that tree. Checks: the writer is a browser device with that `web_` id (`GET
/devices`, cached 10 minutes; browsers remembered 90 days with up to 8 devices each had before, so the edits of a
browser removed and set up again still apply), the tag, ≤ 128 files and ≤ 256 ids, the ids equal `ref.objs`, every
entry passes `valid_entry`. A ref of a device that is neither in `GET /devices` nor a computer's (`GET /vault`
`machines[].dev`), such as a browser this computer never saw, is an edit of the `web_` id in its body only when the
ref's tag is `vault_tag("webedits\n" + stream.machine + "\n" + target.tree)` (only a holder of the sync key can make
that tag), else it is ignored; at most 4 such refs are read a pass, each version once while the app runs. A pass reads
at most 16 refs (turning off and a key rotation read all): the ones never read at their version first, then the one
read longest ago, so refs that stay unfinished here (another owner's, `orphan`, `waiting`) never take every pass. A
vault push of a ref that a browser device wrote, or any device that is not a computer's, brings a look at once (else
every 10 minutes). A browser's ref that cannot be opened or fails a check is `unreadable` and never deleted (what was
applied of the body before stays with it); when its `seq` can be read, the ack lists every path it names as `waiting`
with why `unreadable`. A lower `seq` than seen is ignored, the same `seq` retries only waiting paths, a newer `seq`
that sends a path exactly as this computer applied it from the body before (same op, mode, oid, base and orig) keeps
that outcome (so does the first body of a new tag that sends a path exactly as this computer applied it for the same
browser and checkout with the key before a rotation; those outcomes, and the ones of edits forgotten here a day after
their ref went, are kept 30 days, at most 32), and a path another computer already acked with the same oid is skipped.
Get applies the body as a stream (`source:"web"`) with the choice `copy` for every path: clean → `saved`, a clean
merge → `merged`, the same → `same`; a conflict, binary file, missing base, unsaved editor, case collision or another
branch → `copy`: theirs is written next to the file as `<stem> (website YYYY-MM-DD
HHMM)<ext>` (`… HHMM 2)` when taken, up to 99; the edit's time in this computer's local time), through the apply log;
the local file is untouched. A delete of a file changed here is `kept`; gone objects, a folder or link in the way, a
path outside the sparse checkout or no matching checkout stay `waiting` (`missing`, `odd`, `sparse`, `orphan`). The ack
goes into the computer's `webidx` (`done` when nothing waits); then the ref is deleted with `expect = ver` (also when
the ack put got 507). Before a key rotation every waiting edit is applied with copies for anything not clean (choice
`copy-clean`, ≤ 60 s): the reset drops the refs, and the browsers send their edits again after the new code.

**Enrolment** (door). A browser gets its own `/sync/v1` device, never K:

1. `syncnet.enrollWeb {machineId, name?}` from a paired phone or browser over `/ws` (this PC and computers:
   `E_FORBIDDEN`; `machineId` must be `^web_[0-9a-f]{20}$`) → `{nonce}` (32 hex, 2 minutes, single use, ≤ 4 open per
   paired device). `E_WEB_OFF` "Turn on Server copy on this computer first (Welcome › Server copy).",
   `E_SYNC_NOSERVER` (no credential of its own), `E_RELAY_OLD` "Your server needs relay 1.4 for the server copy."
   (`GET /vault` has no `web:1`).
2. `syncnet.enrollWeb {machineId, name?, nonce, proof}` with `proof = vaultTag(K, "web-enroll\n" + nonce + "\n" +
   machineId)` → `{url, id, secret, epoch, kid}`. The door asks `sync.web.proof`; a wrong proof → `E_SYNC_KEY {kid}`
   (the computers' kid); 5 wrong proofs from one paired device within 10 minutes → `E_RATE`; an unknown or old nonce →
   `E_NONCE` "That took too long. Try again.". Then `POST /sync/v1/devices {machineId, name, kind:"browser", kid}`
   with this PC's own credential (a known `web_` id, also one another computer registered, keeps its device id and
   gets a new secret; so does a `web_` id whose device was removed: relay 1.4 remembers the last 256 removed browser
   devices, and the refs that device owns are its own again). The relay's 409 `E_TOOMANY {web:true}` (more than
   `SYNC_MAX_BROWSERS` browser devices) or 409 `E_LIMIT` is passed on. Only after a successful POST is the browser
   device this PC made before for that paired device deleted (never when it is the same id), so on a relay with 8
   browsers one must be removed first;
   `sync.json` keeps `web: {"<paired id>": {machineId, id, name, at}}`; event `syncnet.web {kind:"enrolled", name, id}`
   to this PC's windows. `name` defaults to the paired device's name (≤ 64 characters).

`syncnet.webList {}` → `{browsers:[{id, machineId, name, lastSeen, kid, createdBy, mine, paired}]}`;
`syncnet.webRemove {id}` → `DELETE /sync/v1/devices/<id>`, event `syncnet.web {kind:"removed", id}`. Rule change:
the browser's own credential (id and secret, issued by the relay) crosses `/ws` once, at enrolment; K never does.

#### 10.15.3 Keep working when a computer is off (feature `handoff`)

With handoff on and the sync key, a computer publishes every project it works in, not only its open windows, so
another computer of the same key can carry on while this one is off: the files through publish links (§10.15), the
terminals through the shelf (§10.15.1) and Claude's conversations (§10.15.4). `handoff` is advertised at the end of
the features (after `syncWeb`).

Settings: `<data>/sync/handoff.json` (0600) `{v:1, on, terminals, claude, consentAt, kibps, dlKibps, copyAll,
claudeLaunch:{<cfgName>: <cmd>}, lastRun, away:{since, until, items:[…]}, budget:{day, claude, fullvt, over,
files}}`. Configured = the file exists; the defaults are off, `kibps` 150, `dlKibps` 300 (KiB/s, 16..10240),
`copyAll:false`, `claudeLaunch:{}`. A corrupt file is set aside and reads as the defaults. `terminals` and `claude`
act only while `on` is true and `consentAt` is stored. `claudeLaunch`: at most 32 entries, keys
`^\.claude[A-Za-z0-9._-]{0,32}$` (a config dir name), values `^[A-Za-z0-9._-]{1,64}$` (null or "" removes one).
`lastRun` is written every 60 s.

```
sync.handoff.get {} → {configured, on, terminals, claude, consentAt|null, kid|null,
                       relay:{state, short}, speed:{kibps, dlKibps, busyMs},
                       server:{used, quota, vaultUsed, vaultQuota, ttlDays, full, at}|null,
                       budget:{claude:{used, day}, fullvt:{used, day}},
                       publish:{checkouts, linked, watching, active, seeding:{name, done, total}|null,
                                unseeded, pending, bytesLeft, lastUp, over},
                       catchUp:{done, total}, peers:[{machineId, name, online, lastSeen, lastChange, mirror}],
                       problems:[Problem], shelf, claudeStatus, claudeLaunch, claudeDirs:[{cfgName, cmd?}],
                       copyAll}
                                                 local windows and paired devices; answers from caches only
                                                 (the usage ≤ 10 min old, the relay's machines ≤ 60 s while
                                                 a window asks), never waits on the relay
sync.handoff.set {on?, terminals?, claude?, consent?, kibps?, dlKibps?, copyAll?, claudeLaunch?} → as get
                                                 local windows: everything; paired computers: only on
sync.handoff.flush {budgetMs?} → {done, left}   local; budget ≤ 15000 ms, default 5000: the links' changes,
                                                 the shelf and the conversations now, then the full
                                                 scrollback and the server copy when ≥ 3 s are left
sync.handoff.map {machineId, path} → {ws, path, top, wt, how, caughtUp}
                                                 local and paired; how exact | repo | worktree | none (then
                                                 ws, path, top and wt are null, caughtUp false)
sync.handoff.away {clear?} → {since|null, until|null, peers:[{machineId, name, projects:[{name, ws, files,
                             commits, branch?, fromBranch?}], conversations:[{sid, title, holder, name, live}],
                             problems:[Problem]}]}
                                                 local; clear empties the journal first
sync.handoff.prompt {machineId?, name?} → {ok}  paired computers: event sync.handoff.prompt {from:{machineId,
                                                 name}} (name: the caller's device without one)
sync.handoff.fix {action:"copy"|"retry"|"remove", machineId, entry} → {ok:true}
                                                 local; a Sync problems action on the mirror row of
                                                 computer machineId and its catalogue entry
Problem = {kind, project?:{name, ws?, top?}, text, action?, machineId?, entry?, at}
                                                 kind paused | conflict | error | clone | token | noremote |
                                                 worktree | full | old | nokey | shelf | claude | secret |
                                                 frombranch | budget | notcopied; action open | signin |
                                                 details | retry | follow | copy | remove
Event sync.handoff.changed {} | {terms:[…]} | {id, sid, state} | {sid, handOver:"give"|"keep"|"stopped", holder?}
                                                 something to show changed; clients reload on any of them
Event sync.handoff.progress {id, phase:"catchup", done, total, waited} | {sid, phase:"conversation", done, total}
                                                 a continue or take back is waiting for its copy to catch
                                                 up, or a conversation is downloading
Event sync.handoff.prompt {from:{machineId, name}}   to this computer's own clients only
```

`publish.active`: the published checkouts the other computer copies by default (a live terminal or an open window
now, or used in the last 14 days, as the mirror's download policy, §10.15); the setup's download plan counts them.
`claudeStatus` is §10.15.4's status `{state, offline, sessions, bytes, problems, cfgNames, asks:[{sid, machineId,
at, answer:"give"|"keep"|null}], requests:[{sid, machineId, name, at}], error}`; `claude` is the boolean setting.
`catchUp`: `total` counts the pair links (not the publish links), `done` those whose folder has caught up with the
other computer's newest upload (the measure of `sync.handoff.map` `caughtUp`; `sync.links` has none). Every change is
here when `total > 0 && done >= total` (the status bar's "All changes received."). `busyMs` is the time uploads
waited for the speed limit in the last 60 s; `bytesLeft` is null when the size of what is left is not known (no time
estimate then).

`set`: `on:true` without the key → `E_SYNC_NOKEY` "Set up the sync key first."; `terminals` or `claude` true without
`consent:true` in the call or a stored `consentAt` → `E_CONSENT`; a speed outside 16..10240, a bad `claudeLaunch` or
a non-boolean flag → `E_BADPARAM`. `consent:false` clears `consentAt` and turns terminals and Claude off. A paired
computer may send only `{on:true}`, and only when `consentAt` is stored here (else `E_CONSENT`), or `{on:false}`;
anything else from it → `E_LOCAL_ONLY` (as `flush`, `away` and `fix` from it). Turning handoff off (from anyone)
also turns terminals and Claude off, writes the shelf off and removes the publish links (pair links stay); the setup's
first call (`on:false` with `consent:true`, from this computer) only stores the decision and never turns handoff
off (run again while it is on, the setup leaves `on` out). Turning `copyAll` on starts a mirror pass at once, so
[Copy all] starts copying now. `relay.state` is ok, old (relay older than 1.3), noserver, nokey or full; `short` is
relay 1.5's `short:1` of `GET /vault`. `budget.*.day` is the class's allowance today (null while the usage is not
known). `claudeDirs` are the config dir names of the local terminals and of the cached
conversation refs, with their `claudeLaunch` command.

`prompt`: the door delivers the event `sync.handoff.prompt` only to this computer's own clients (as
`devices.changed`), never to paired devices; one local window opens the setup.

**Sync problems.** `problems` is one list, in this order: the links' rows, the mirror's rows (repositories, then
worktrees), the from-branch rows, then the server, budget, shelf and Claude rows. `machineId` is the computer a link
or mirror row is about (the link's peer, the mirrored computer). `entry`, on mirror rows only, is the catalogue entry
that computer names: a repository's top folder there, or a worktree's id (§10.15). The actions:

| Row | `action` | Label | What the client does |
|---|---|---|---|
| paused: the peer is on another branch | `follow` | Follow <name of the `peers[]` entry with that `machineId`> | `sync.auto {ws: project.ws, root: project.top, follow:true}` (150 s); [Open] too |
| paused (held, conflict), `conflict`, `frombranch`, worktree "Made worktree …" | `open` | Open | opens `project.ws` |
| `token` | `signin` | Sign in | saves a GitHub token; the next pass tries again |
| `error` | `details` | Details | shows `text` |
| `notcopied` ("<name>: not copied yet.") | `copy` | Copy (and one Copy all above two or more) | `sync.handoff.fix {action:"copy", machineId, entry}`; Copy all = `sync.handoff.set {copyAll:true}` |
| `worktree` "MACBOOK has a copy of worktree <name>, which is gone here." | `copy` | Make it again | `sync.handoff.fix {action:"copy", machineId, entry}` |
| `clone` ("<name>: not copied: <message>") | `retry` | Try again | `sync.handoff.fix {action:"retry", machineId, entry}` |
| `worktree` "WINDOWS-PC removed worktree <name>. The copy here has files that are not on WINDOWS-PC, so it was kept." or "<name>: not copied: the kept copy of the removed worktree is in its folder." | `remove` | Remove here | asks first ("Remove the copy of worktree <name> here?"), then `sync.handoff.fix {action:"remove", machineId, entry}` |
| `noremote`, `secret`, `budget`, `full`, `old`, `nokey`, `shelf`, `claude`, worktree "Waiting: branch …", "not safe" or "MACBOOK has an older copy of worktree <name>, on branch <b>." | none | | |

`fix` (local callers only, else `E_LOCAL_ONLY` "Only this computer's own windows can change this."; door timeout
30 s): `copy` and `retry` note the entry as wanted and start a mirror pass now, which makes that clone or worktree
(`sync.mirror.changed` follows as it goes); `remove` deletes this computer's copy of a worktree that the other
computer removed, with `git worktree remove --force` from the main copy, forgets it and drops its link and row; its
branch stays and nothing on the other computer is touched. Errors: `E_BADPARAM` (an unknown `action`, a bad
`machineId`, an empty `entry` or one over 4096 bytes), `E_NOTFOUND` "that copy is not here any more", `E_GIT`. Then
`sync.handoff.changed {}`.

Events. `sync.handoff.changed` is `{}` (the settings, the published checkouts, the journal, a fix, or a conversation
or hand-over request of §10.15.4), `{terms}` (the leases of the local Claude terminals changed), `{id, sid, state}` (a
continue or take back took a conversation) or `{sid, handOver, holder?}` (§10.15.4: `give` or `keep` on the holder
once it answered, `stopped` on the asker once the conversation stopped on its holder). Clients reload what they show
on any of them. `sync.handoff.progress` is `{id, phase:"catchup", done, total, waited}` while a continue (`id`: the
shelf id) or a take back (`id`: the local terminal) waits ≤ 120 s for its copy, or `{sid, phase:"conversation", done,
total}` while a conversation downloads (transcript bytes).

Publishing (one checkout = `repoKey` + worktree id): the folders of live and dormant terminals (`cwdNow`, `cwd`,
Claude's `cwd` and `lastCwd`), the open windows, the mirror's copies, Claude's last folders, the folders of Claude's
transcripts changed in the last 24 h (the last `cwd` of each one's last 64 KiB; the config dirs' `projects/` folders
are read once by real path), Recent, and the linked worktrees of each repository found (one inside a source, made in
the last 24 h, or with changes or unpushed commits). Non-git folders are skipped. Never published unless opened as a
window: the home folder, a drive or file system root, a parent of the data folders or a folder inside them. Priority:
live terminal folder > open window > mirror copy > Claude's last folder > Recent > worktree, newest first within
one; at most 1 main checkout and 8 worktrees per repository and 96 in all (`publish.over` counts the rest). Each
checkout gets a hidden workspace (`meta.json` with `hidden:true`, not in Recent), its `repos.json` and
`checkouts.json` entries and a publish link (an upload-only link with no peer: it never Gets, `sync.links` does not
list it, and a mirror link of the same checkout replaces it); at most 64 of them get a file watcher (terminal
folders, windows and mirror copies first), the others keep the link tick. Discovery runs on key load, on
`set {on:true}`, every 10 minutes, and when the terminal folders, Claude's last folders or the open windows change (compared every 60 s). A
new linked worktree is looked at 2 s after it appears; a locked one is skipped (`git worktree add` keeps a new
worktree locked while it checks out its files), and while its lock is younger than 10 minutes its repository is
looked at again every 5 s. A
publish link goes when its folder has been gone for 24 h, or when its checkout left every source 7 days ago with
no changes and nothing unpushed. At most one unseeded checkout uploads at a time.

Speed limits and flushes: every upload to the relay (objects, records, vault refs, pin sets) passes one bucket at
`kibps`, every download (objects, vault refs, and git's https clones and fetches through a local proxy on 127.0.0.1
that tunnels only to port 443) one at `dlKibps`, each with a 256 KiB burst; git over ssh is not limited. The first
upload of a checkout (seeding) runs on its own thread at the lowest class and yields to edits. A flush is not limited
while its window lasts (at most 8 s): Quit 8 s, the app's exit 3 s, a Windows shutdown or log-off 5 s (it holds the
shutdown with the reason "TermPocket is saving your work to your server"), a Windows sleep 2 s, a macOS sleep or
power-off 5 s. It sends the newest changes of the most active links (at most 8), the shelf (`closed`) and the
conversations at once, then, at Quit and exit with ≥ 3 s left, the full scrollback and the server copy.

Peers are the mirror's peers, with `online`/`lastSeen` from `GET /vault` machines. The away journal opens at a
start or a wake after a gap of 10 minutes or more (`since` = the last `lastRun`); for 30 minutes the links' Gets
and stopped links go in, with the conversations noted by §10.15.4; items are kept 7 days or until `away {clear:true}`.
Budgets (C13), from `GET /sync/v1/usage`: conversations 35% and full terminal history 5% of the quota per day
(relay 1.5: (share − pinned) / 2; older: share / (ttlDays + 1)); over it, that class skips new objects until the
next day (problem "Your server is nearly full for conversations: some changes were not kept today."). Files (40%)
are never skipped: a problem row when the 7-day average × (ttlDays + 1) is over their share.

#### 10.15.4 Terminals and Claude conversations

With handoff on (§10.15.3), the consent given on the computer itself and its Claude switch on, each computer keeps the
Claude conversations of its live and dormant terminals (`claude.sessionId` in `pty.list`; at most 32, newest transcript
first) in the relay's vault (relay ≥ 1.3, §10.16), so another computer of the same key can continue one while this one
is off. A conversation's transcript and its lease are one sealed ref; the terminals' output is the shelf (§10.15.1).

```
"claude\n" + sid     {v:1, kind:"claude", sid, n, at, holder:{machine, name}, term, live, beat,
                      closed?:{at, why}, cfgName, cwd, lastCwd?, project,
                      tx:{size, sha256, lines, mtime, chunks:[[o, len]…], subs:[[o, len]…], tail, tail64?},
                      files:[{rel, size, sha256, chunks:[[o, len]…]}], skipped:[{rel, why}],
                      prev?:{machine, at}}
"leasereq\n" + sid   {v:1, kind:"leasereq", sid, from:{machine, name}, at, answer?:"give"|"keep", answeredAt?}
```

`sid` is Claude's session id (36 characters of `[0-9a-f-]`); both bodies are sealed like every vault ref (§10.16), a
conversation body in at most 64 KiB. `holder` is the only computer that writes the ref and uploads the transcript; `n`
grows with every change of holder and `term` is the terminal id on the holder. **Every write is a compare-and-set** on
the version this computer last wrote or read: before an upload it uses a read at most 5 s old or the version it wrote,
and after a start, a wake or a reconnect a fresh read. A stale answer is read again: still this computer's (its own
write raced) → one retry; another computer's → the uploads of that conversation stop (`sync.handoff.changed`) and the
ref is read every minute until it is back here.

The transcript is `<cfg>/projects/<project>/<sid>.jsonl` (`cfg` the terminal's Claude config dir, else `~/.claude`;
`project` Claude's folder name for the terminal's folder: every UTF-16 unit that is not ASCII alphanumeric becomes `-`,
none when longer than 200), else the first `<cfg>/projects/*/<sid>.jsonl`. A snapshot ends at its last line end:
`chunks` are its complete 256 KiB pieces, `subs` the complete 32 KiB pieces of the partial chunk after them, and `tail`
the rest (< 32 KiB) inline as text (`tail64`, base64, when the cut falls inside a character). Each piece is a sealed
object named `o = "tx:" + sha256hex(piece)` with the id `obj_id(o, len, 0)`; a complete chunk never changes, so each
transcript byte is uploaded at most twice. Over 60 KiB sealed, the tail goes as one more sub-chunk; still over 64 KiB,
session files leave the body (`skipped`, why `room`). `files` are the settled files of the session folder
`<project>/<sid>/` (unchanged for 60 s; at most 128 files and 16 MiB, 4 levels, no `file-history`) in 256 KiB chunks,
`skipped` the ones left out (why `name`, `many`, `big` or `room`). The ref lists up to 256 object ids itself and the
first ones beyond that in at most 15 pin sets of 64. Uploads: when the file grew and was quiet for 5 s, or 30 s late
while it keeps growing, at least 30 s apart; a transcript over 64 MiB is not carried. Over 384 MiB per computer, the
`claude` daily budget (then only the inline tail grows) or 85% of the vault, nothing new is uploaded.

**Lease.** `live`: Claude runs this conversation on the holder; `beat`: the time of the put, at least every 5 minutes
while live. `live:false` when that Claude exits or its terminal closes, and with `closed:{at, why}` in the last put of a
quit, exit or shutdown; a sleep writes only `closed:{why:"sleep"}`. A conversation counts as **running elsewhere** when
it is live, not closed, and its version is less than 12 minutes old (the relay's time of the version, corrected by the
reader's offset to the relay). **Take** (Continue, Take back): a compare-and-set put of the version just read with
`holder` = this computer, `term`, `n + 1`, `live:false` and `prev:{machine, at}` of the old holder; a third computer
holding it → `E_LEASE {holder, name, at}`. **Release** (the install or start after a take failed): the body from before
the take is written back, compare-and-set on the version the take wrote. **Reader check** (relay ≥ 1.4): the version's
`dev` must be the device of `holder.machine` (or of `prev.machine`, a hand-back); otherwise the conversation is
read-only (no Continue, no Take back).

**Install.** `<target>` = `<cfg>/projects/<project>/<sid>.jsonl` for the mapped `lastCwd` (the `cwd` of the
transcript's last line that has one) or `cwd`, with `cfg` = `~/<cfgName>` when that folder exists, else `~/.claude`.
The download goes to `<target>.tp-tmp` (every piece and the sha256 checked; events `sync.handoff.progress`) and the
session files to `<target>.tp-files`; then, in order:

- (a) Claude runs that conversation here: a TermPocket terminal, or a `<cfg>/sessions/*.json` naming that `sessionId`
  with a live pid (in `~/.claude*`, the target's config dir and `$CLAUDE_CONFIG_DIR`; only `sessionId` and `pid` are
  read) → `E_TX_BUSY`;
- (b) no target: it is written, with the session files;
- (c) the target is a prefix of the download: the download replaces it; the download is a prefix of the target: the
  target stays;
- (c′) the download starts with what this computer last uploaded or installed: the download wins and the local file is
  kept as `<data>/sync/claude/<sid>/local-<at>.jsonl` (the lines after that point are the note's count);
- (d) otherwise the target stays and the download is kept as `<data>/sync/claude/<sid>/<machine>-<at>.jsonl` →
  `E_TX_DIVERGED {saved}`.

**Hand-over request.** The asker creates `"leasereq\n" + sid`. The holder answers with `answer` (compare-and-set);
`give` first puts the last tail with `live:false`, and no puts follow for 10 minutes. The asker deletes the ref when it
sees the answer, or after 10 minutes.

**Accounting.** A computer creates at most 32 conversation refs: at the cap it first deletes the oldest one it holds
that is not live and that no live, dormant or shelved terminal on any computer carries; with none, the new conversation
is not carried ("Too many conversations are kept on your server. Close old Claude terminals."). It creates
conversation and leasereq refs only while it counts fewer than 208: the ones it created or asked with, and the ones its
device wrote last. The holder deletes a conversation ref 24 h after no terminal on any computer carries it. What a
computer created, uploaded and installed is kept in `<data>/sync/syncclaude.json` (0600). Its state (the
`claudeStatus` part of `sync.handoff.get`, §10.15.3): `on` | `off` | `consent` | `nokey` | `old` | `full` | `budget`, with `sessions`,
`bytes`, `problems`, the hand-over requests made (`asks`) and received (`requests`).

**Continue, Take back and hand-over.** Local callers only (`E_LOCAL_ONLY`; `leases` can be read by anyone, its
`keepBoth` is local only); the door waits 150 s for `continue` and `takeBack` (§10.6). Both fail with
`E_UNSUPPORTED` while a terminal host without feature `claudeResume` (§10.18.1; a ptyd of 2.3 that kept running)
runs the terminals. Progress and change events: §10.15.3.

```
sync.handoff.continue {machineId, id, cols?, rows?, ws?, anyway?, fork?, keepLocal?, confirm?, retry?}
  → {id, ws|null, cwd, claude:"resumed"|"fork"|"none"|"shell", notes:[{code, text}], note?, dropped:[flag]}
      a new local terminal from that computer's shelf copy id (§10.15.1): its output as the seed, then
      the marker "── Continued from WINDOWS-PC at 14:05 ──", in this computer's copy of the folder
      (else the home folder, note NO_COPY), after waiting for that copy to catch up (≤ 120 s, and
      only until 50 s (Claude) or 15 s (shell) are left of the call's 140 s; then note MAYBE_STALE).
      A Claude terminal (Claude handoff on) is seeded with its last 200 lines and resumes its
      conversation: fetched, the lease taken (fork: none), installed, then the resume typed by the
      host with this computer's claudeLaunch command. Errors: E_UNTRUSTED, E_CONFIRM {name, machineId}
      (a Claude copy whose trusted is null or missing: "Your server cannot tell if MACBOOK's
      TermPocket wrote this copy."; nothing is read or started; confirm:true goes on),
      E_MAYBE_RUNNING {name, machineId} (running there; anyway or fork goes on), E_TX_LOCAL {term,
      title} (a terminal here has it: take it back there), E_TX_BUSY, E_LEASE {holder, name, at},
      E_TX_DIVERGED {saved, name, machineId} (it changed on both computers: found before the take,
      so the lease is not taken and nothing is started; fork:true continues the other computer's version as a new
      conversation, keepLocal:true takes the lease and resumes this computer's version), E_BUSY (the
      same shelf terminal is still being continued after 140 s)
sync.handoff.takeBack {id, fork?, keepLocal?, fromSaved?, retry?} → {id, claude:"resumed"|"fork", notes, note?}
      local terminal id's conversation back from where it continued: fetched, the lease taken,
      installed, then the resume typed; when the install or the resume fails, the lease goes back (a
      resume that fails after the install has the install's notes in its error data: `notes`).
      Errors: E_NOTFOUND (no Claude conversation), E_PTY (the terminal has exited, or the host refused
      the resume), E_SHELL_BUSY "Close the program in this terminal first, then Take back." (another
      program runs in front of the shell; checked before anything is downloaded or taken), E_UNTRUSTED,
      E_HOLDER_LIVE {name, machineId}, E_CLAUDE_RUNNING (exit Claude here first), E_TX_BUSY, E_LEASE,
      E_TX_DIVERGED {saved} (found before the take: the lease is not taken; fromSaved:true resumes the
      other computer's version as a new conversation with no take, keepLocal:true takes and resumes
      this one), E_BUSY (the same terminal is still being taken back after 140 s). "Continue here"
      while the lease is unknown is takeBack {id}: it resumes at once and takes the lease when the
      relay answers. A takeBack of a terminal whose lease is this computer's and whose Claude runs (or
      was typed a moment ago) answers "resumed" again.
sync.handoff.leases {keepBoth?:id} → {terms:[{id, sid, state:"mine"|"elsewhere"|"unknown"|"waiting"|"held",
                                              holder?, name?, at?, live?, kept?}]}
      the lease of each local Claude terminal (holder, name, at and live when not mine); keepBoth: a
      held or elsewhere terminal's checkout uploads again and its conversation stays on this computer
      only (kept:true); another terminal → E_NOTFOUND, an empty id → E_BADPARAM
sync.handoff.ask {machineId, sid} → {asked:true}     ask the holder to hand the conversation over
sync.handoff.handOver {sid, give} → {answer:"give"|"keep"}
      on the holder, at once; give then works in the background: /exit once its Claude is idle for
      3 s, ≤ 30 s for it to stop, then its last lines put with live:false (a Claude that still runs
      then keeps the conversation: the answer is keep; so do last lines that do not fit the server's
      daily budget: no live:false is written for a copy without them; over the budget the last lines
      go only in the small tail of the copy, and when they would not fit there, Claude is not stopped
      at all and the answer is keep)
```

`continue` and `takeBack` answer within 140 s (the door waits 150 s), and their downloads are not held to the
download speed limit. One runs at a time per shelf terminal (`continue`) or local terminal (`takeBack`): a second
call, such as a retry after the client gave up, waits for the first. A `continue` repeated with the same `anyway`,
`fork` and `keepLocal` within 10 minutes gets the first call's answer while the terminal it started runs. With
`retry:true` (the same call again after the client gave up on it), `continue` or `takeBack` with the same options
gets the first call's answer, or its error once. Clients that ran out of time send the same call once more with
`retry:true`; when that runs out of time too, they look for the result: the conversation's terminal in `pty.list`
(`continue`, by its sessionId only), or this computer's lease in `leases` (`takeBack`). Every Take back (the
terminal's and the welcome page's away card) shows the answer's `notes`.

Notes: `notes` lists `{code, text}` and `note` is the first one's text. Clients show each `text` as given (it has this
computer's word, "this PC" or "this Mac", and the real config dir name) and use `code` only to decide what to do.
`NO_COPY` "There is no copy of this folder on this PC. The terminal starts in your home folder.", `NO_CFG` "The Claude
settings folder .claude-a is not on this PC. Using ~/.claude.", `MAYBE_STALE` "This copy may be missing the last
changes.", `TAIL_SAVED` "The last 12 lines here never reached your server. They are saved as a copy." (one line: "The
last line here never reached your server. It is saved as a copy."; rule c′), `WENT_OFF` "MACBOOK went off while
Claude was running there. Its last messages may be missing." Neither call returns the code `DIVERGED`: a conversation
that changed on both computers fails with `E_TX_DIVERGED` "This conversation changed on both computers."

Hand-over: the asker's `ask` creates the leasereq ref; the holder sees it in its `claudeStatus.requests` (unanswered
requests) and answers with `handOver`; it emits `sync.handoff.changed {sid, handOver:"give"|"keep"}` once done. The
asker sees the answer in `claudeStatus.asks[].answer` (kept 10 minutes after an answer; gone when given up) and gets
`sync.handoff.changed {sid, handOver:"stopped", holder}` once the conversation stopped on the holder (`live:false`,
closed, or now held here); a waiting Take back then goes on.

Restore gating: with Claude handoff and its consent on, the services send the host `policy {historyOnDisk,
claudeGate:true, claudeLaunch}` (on connect and on every change; `claudeGate:false` otherwise), so a Claude terminal
restored after a reboot waits (`claude.resumeWaiting`), and so does one restarted with `pty.restore` without `resume`
unless its lease is this computer's (`mine`). The services then resume it when no other computer holds its
conversation (taking this computer's lease again first), mark it `elsewhere` when one does, and `unknown` when the
relay does not answer within 20 s. A conversation that moves away from a Claude running here makes it `elsewhere`; a
busy one (output in the last 10 s) gets one Esc and its checkout's uploads are held (`held`) until Take back or Keep
both.

### 10.16 Relay 1.2: /sync/v1

Authorization: `"TP-Sync <deviceId>.<secret>"` (devices) or `"Bearer <RELAY_KEY>"` (registration, device list,
revoke, reset). `POST /sync/v1/devices {machineId, name, kid?}` → `{id, secret, epoch, limits}`;
`GET /sync/v1/devices`; `POST /sync/v1/devices/self {kid?, name?}`; `DELETE /sync/v1/devices/:id`;
`POST /sync/v1/obj/have {ids}` → `{missing}`; `PUT|GET /sync/v1/obj/:id` (64 hex, ≤ `limits.obj`);
`POST /sync/v1/log {records:[{dseq, tags, objs, body}]}` → `{seqs, head}`; `GET /sync/v1/log?tag=…&since=&limit=`
→ `{epoch, head, records, next, more, seen}`; `POST /sync/v1/ack {acks:[{tag, seq}]}`; `GET /sync/v1/usage`;
`POST /sync/v1/reset {epoch}`. A device credential may re-register (upsert) or delete only itself and the devices it
created; `RELAY_KEY` may do both for any device. Errors `{ok:false, code, e}`: 400 `E_BADREQ`, 401 `E_AUTH`,
403 `E_FORBIDDEN`, 404 `E_NOTFOUND`, 409 `E_MISSING {missing}` / `E_STALE {lastDseq}` / `E_LIMIT`, 411 `E_LENGTH`,
413 `E_TOOBIG`, 429 `E_RATE`, 503 `E_SYNC_OFF` / `E_BUSY`, 507 `E_FULL`. After a `POST /log` the relay sends
`{t:"sync", seq, tags, dev}` to the other PCs' control sockets; `hello` gains `sync:{api:1, epoch, head}`.
`/healthz` gains `sync:1|0`.

**Relay 1.3: the vault** (same credentials: device only, the relay key gets 403; Upload/Get above is unchanged, `api`
stays 1). Named, mutable, encrypted refs changed by compare-and-set; a tag is 32 lowercase hex, a ref's body is the
base64url of ≤ 64 KiB of sealed bytes the relay never reads.
`GET /sync/v1/vault` → `{epoch, gen, refs:[{tag, ver, at, dev, bytes}], machines:[{machineId, online, lastSeen}]}`
with `ETag: "<gen>"`; `If-None-Match` with that tag (or `W/`, or `*`) → 304, no body. `gen` grows with every change
of the vault and is above every `ver`; `machines` lists the devices of kind `computer` with the relay's view of their
control socket. `GET /sync/v1/vault/:tag[?ver=]` → `{tag, ver, prev, at, dev, body, objs, pins}` (the current version,
or one of the newest 10 kept); 404 `E_NOREF`. `PUT /sync/v1/vault/:tag {expect, body, objs?, pins?}` → `{ver}`:
`expect` is the current `ver` (0: a new ref); objs ≤ 256 object ids, pins ≤ 16 pin set ids, every one already on the
relay. `DELETE /sync/v1/vault/:tag {expect}` (or `?expect=`) → `{ok:true}`; removing a ref that is not there with
`expect` 0 succeeds. `ver` is a number above every earlier `ver` of the relay (milliseconds or more), never reused.
`PUT /sync/v1/pins/:id` (Content-Length, any content type): a pin set, the sorted unique object ids, each 64
lowercase hex + `"\n"`, at most 65,536; `id` = sha256 (hex) of the body → `{stored}`; every listed object must be on
the relay (409 `E_MISSING {missing (the first 1,024, sorted), count}`), and a PUT renews them (one within 12 hours
of the set's last proof changes nothing: they cannot have expired since; relay 1.3 and 1.4: within the TTL). Errors
add 404 `E_NOREF`, 409 `E_STALE {ver}` (the current `ver`, 0 when there is no ref), 409 `E_MISSING {missing}`
(objects or pin sets not on the relay; a pin set is accepted when the current version lists it already or it was
proven within 1 day (relay 1.3 and 1.4: PUT within the TTL), else PUT it again), 409 `E_TOOMANY` (256 refs made by
one device), 413 `E_TOOBIG`, 507 `E_FULL {vault:true, used, quota}` (`VAULT_QUOTA_MB`, default 256, a share of
`SYNC_QUOTA_MB`). Retention: the objects and pin sets listed by a
ref's current version and its 9 previous ones, and the objects of those pin sets, never expire; everything else
expires as Upload/Get objects do. After a change the relay sends `{t:"vault", tag, ver, dev}` (`ver` 0: removed) to
the other PCs' control sockets, once per tag per second (the newest change); `hello.sync` gains `vault` (the current
`gen`). `POST /sync/v1/devices` takes `kind:"computer"|"browser"` (absent: unchanged; a new device and every device
of relay 1.2 is a computer) and the device list shows it; `GET /sync/v1/usage` gains
`vault:{used, quota, refs}`. Reset empties the vault too (the push is `{t:"sync", reset:true, epoch}` only).
A relay before 1.3 answers these routes 404 `E_NOTFOUND` (a 1.3 relay never does).

**Relay 1.4: browser devices** (the server copy, §10.15.2). A browser device is a `/sync/v1` device with
`kind:"browser"` and a `machineId` matching `^web_[0-9a-f]{20}$`; rules for computers and the relay key stay as above
unless a row says so.

| Route | computer device | browser device |
|---|---|---|
| POST /devices | as 1.3, except that any computer may register an existing browser device again (same id, new secret); `kind:"browser"` needs a `web_` id; a computer may not use one (400 `E_BADREQ`); a stored kind changes only with the relay key (403); more than `SYNC_MAX_BROWSERS` browsers → 409 `E_TOOMANY {web:true}` | 403 `E_FORBIDDEN {web:true}` |
| GET /devices | yes | 403 |
| POST /devices/self | yes | yes |
| DELETE /devices/:id | itself, devices it created, any browser device | itself only |
| GET/PUT obj, have | yes | yes; more than `WEB_UPLOAD_MB` stored in one UTC day → 429 `E_RATE {web:true}` |
| log, ack, reset, PUT pins | yes | 403 |
| GET usage | yes | yes, plus `web:{refs, bytes, limit, today, uploadLimit}` |
| GET vault, vault/:tag | yes | yes |
| PUT vault/:tag | yes; a computer's PUT of a browser's ref makes the computer its owner | a new tag or its own ref only; `pins` must be `[]`; ≤ 64 own refs (409 `E_TOOMANY {web:true}`); its refs ≤ `WEB_DEVICE_MB` (507 `E_FULL {web:true, used, limit}`); refused above 85% of the vault (507 `E_FULL {vault:true, web:true, used, quota}`) |
| DELETE vault/:tag | any ref | its own refs only |

`GET /sync/v1/vault` gains `web:1` and `machines[].dev` (the computer's device id); `hello.sync` gains `web:1`;
`/healthz` answers relay `1.4.0`. Settings `WEB_DEVICE_MB` (32), `WEB_UPLOAD_MB` (128, counted in memory) and
`SYNC_MAX_BROWSERS` (8). Clients of 1.2 and 1.3 see no change.

**Relay 1.5: short-lived refs** (TermPocket 2.4 marks its conversation, hand-over and terminal refs short; a client
marks only refs whose objects no log record lists). `PUT /sync/v1/vault/:tag` takes `short?`: `true` is stored in
that version's line; `false`, `null` or no value means not short; any other type → 400 `E_BADREQ`; a browser
device's `short:true` → 400 (what its dropped versions listed could be any computer's pieces).
`GET /sync/v1/vault/:tag` answers `short:true` for a version marked short (nothing for the others);
`GET /sync/v1/vault` and `hello.sync` add `short:1`; `/healthz` answers relay `1.5.0`.

- When a version marked short leaves the 10 kept ones, or a short ref is deleted, the object and pin set ids it
  listed that no kept version of the ref lists go on the **short list** (`vault/short.ids`, one id per line, at most
  262,144; more follow the normal rule and the relay logs a WARN). It is written lazily, after each sweep, and at
  once when a log record takes an id off it; it survives restarts, and a reset empties it.
- The sweep removes a short-listed object or pin set that no kept version lists once nothing has refreshed it for
  **1 day** (instead of the TTL + 1 day); removing such a pin set puts the objects only it kept on the list.
- An id leaves the list when a ref PUT or a `POST /log` record lists it again, when a sweep finds a kept version
  listing it, when it is no longer stored, or at a reset.
- So that a ref never lists an incomplete pin set, a pin set counts as proven for 1 day after its last proof (not
  the TTL), and `PUT /pins` proves it again once it is 12 hours old (above). A client that gets `E_MISSING` naming a
  pin set PUTs that set again before it retries the ref.

Clients of 1.4 send no `short` and see the same answers; a 1.4 relay ignores the flag.

### 10.17 Terminals v2 (feature `pty2`)

The engine advertises `pty2` while the app's terminal host (termpocket-ptyd) is connected. Without it,
every call below except the plain forms behaves as before M5. Ids (`pN`) stay the key; `pty.changed`
stays.

```text
Session (additive; old clients ignore the new keys):
  {id, title, shell, cwd, cols, rows, pid, createdAt, exited, exitCode, mirror, attention, ws,
   uid, startedAt, seq, mirrorWindowId,
   size: {cols, rows, owner: null | {kind:"client", clientId, device, deviceId, rank}
                              | {kind:"vscode", windowId, device, rank},
          creator: null | {deviceId, device}, policy: "rank"},
   dormant: null | {endedAt, reason:"restart"|"crash", restorable, lastCwd, claude},
   restored: null | {endedAt, at, reason},
   profile: "shell"|"claude", cwdNow, busy,
   claude: null | {running, sessionId, cwd?, configDir?, resumeWaiting?, args?},
   titleSet, programTitle, conpty}
  createdAt and uid never change, not even when a terminal is restarted after a reboot; startedAt does.
  A dormant terminal is sent as exited:true, exitCode:null.
  conpty: "bundled" | "inbox" | null (Windows: the ConPTY the terminal runs on, Meta2 `conpty`; a terminal
  adopted from an older ptyd keeps its own, "inbox" when that ptyd predates the key; null when unknown,
  e.g. a Node host terminal, adopted or not).
  claude (2.4): cwd (where Claude started), configDir (its config folder), resumeWaiting (restored
  without its resume line, waiting for the handoff gate) and args (its flags, ≤ 32 strings), each when
  the host has it.

seq: the number of bytes (UTF-8) the terminal has written since it was created. It never goes back,
including across restarts and host updates. pty.data {id, d, seq}: seq is the offset after d.

pty.attach {id, since?, viewer?: {cols, rows, role:"owner"|"view", lines?}, raw?}
  → {session, seq, buffer, delta:true}               bytes (since, seq]: append, do not reset
  | {session, seq, snapshot:{vt, cols, rows, alt, cursor:{x,y,visible}, lines}}
                                                     reset the terminal, resize it to cols×rows, write vt
  | {session, seq, buffer}                           raw output (fallback): reset, write
  Without viewer the reply is the pre-M5 {session, buffer} (raw ring, last 256 KiB).
  role "owner": if nobody owns the size, the terminal is resized to viewer.cols×rows before the
  snapshot is taken. role "view": the size never changes. lines: history lines, 100..3000.
  Ordering: every pty.data received after the reply has seq > reply.seq. Clients drop pty.data with
  seq <= the last seq they applied.
pty.setVisible {id, visible:false} → true          stop pty.data for this attachment (events still come)
pty.setVisible {id, visible:true, since?, viewer?} → same as pty.attach
pty.claimSize {id, cols, rows} → Session           the caller owns the size. pty.resize is a claim too;
                                                   the owner is cleared when it detaches or disconnects.
pty.attach / pty.setVisible viewer.role "auto": claims the size when the caller may (below); "owner"
keeps its pre-rank meaning (claims only a free size).
pty.claimSize {id, cols, rows, mode?:"auto"|"force"} → Session   "force" (and no mode, and pty.resize)
takes the size; "auto" takes it only when the caller's rank allows, and otherwise changes nothing
(the reply shows the real owner).
Ranks (policy "rank"): 2 = a client on the PC itself (loopback, also VS Code windows), 1 = the device
that created the terminal (pty.create's caller; not kept across a terminal host restart), 0 = any
other. An auto claim from the current owner (the same client) always succeeds, so the owner follows
its own pane; any other needs rank ≥ 1 and: no owner, a higher rank than the owner's, or the same
rank from the same device. A hidden owner keeps the size; a dormant terminal gets no owner.
pty.restore {id, resume?} → Session                restart a dormant terminal: the shell starts again in
                                                   its last folder; a Claude tab runs claude --resume
                                                   (2.4: resume:false restarts it without the resume line;
                                                   without resume, under the Claude gate (§10.15.4) it is
                                                   false unless this computer holds the conversation;
                                                   resume is not passed to a host without claudeResume).
pty.resumeClaude {id, fork?, fromPath?} → Session  2.4: type the terminal's Claude resume line now (host op
                                                   resume); fork: as a new conversation; fromPath: an
                                                   absolute .jsonl to resume from. Host refusals: "claude
                                                   is running", "no conversation", "shell not supported",
                                                   "shell is busy", "resumed elsewhere" (E_PTY). Needs a
                                                   host with feature claudeResume (else E_UNSUPPORTED).
pty.procs {id} → {busy, programs:[…], claude:null|{running, sessionId}}
pty.policy {restoreAfterRestart?:"all"|"ask"} → {restoreAfterRestart}   read, or set, what happens after a reboot
pty.create {…, profile?:"claude"}                  a shell that starts claude --session-id <uuid>
pty.create {…, title, userTitle:true}              the title is a name the user typed: titleSet is true
pty.create {…, seed?, seedMarker?, claudeResume?, envAdd?}   2.4 (Continue): seed (≤ 1 MiB of VT text) is shown
                                                   before the shell's output (the host removes queries,
                                                   DCS and OSC other than 0/2/8), then seedMarker (≤ 200
                                                   characters) on its own dim line; claudeResume
                                                   {sessionId (uuid), args (≤ 32 strings of ≤ 512
                                                   characters), fork?, cmd? (^[A-Za-z0-9._-]{1,64}$),
                                                   fromPath? (absolute)}: the resume line typed once the
                                                   prompt is ready; envAdd only {CLAUDE_CONFIG_DIR: an
                                                   existing folder inside the home folder}. Anything else
                                                   → E_BADPARAM. All need a host with feature
                                                   claudeResume (else E_UNSUPPORTED).
pty.rename {id, reset:true} → true                 "Reset name" (feature ptyTitle): title = the shell's
                                                   name, titleSet false; the new title comes with pty.changed
pty.kill on a dormant terminal removes it. pty.input on it fails with "session has exited".
Event pty.resync {id}: re-attach (with since) — the host reconnected and could not send a delta.
Errors: E_PTYHOST "terminal host is reconnecting; try again in a moment"; E_UNSUPPORTED (pty2 call
while the basic terminal host runs).
workspace.recent entries: terminals {live, attention, dormant}.
```

**Program titles (feature `ptyTitle`).** A program can name its terminal with OSC 0/2 (`ESC ] 0;… BEL`).
The host never puts that into `title`, which stays the user's name or the default (the shell's name, or the
create title); the v1 pipe and old clients see `title` exactly as before.

- `programTitle`: string | null. The last OSC 0/2 title, cleaned: C0/C1 controls, DEL and the BiDi controls
  U+200E/F, U+202A–202E, U+2066–2069, U+061C removed (U+200D stays); whitespace collapsed and trimmed; one
  leading status glyph and its space removed (U+2800–28FF, U+25A0–25FF, U+2722, U+2733, U+2736, U+273B,
  U+273D, `*`, `>`); at most 200 UTF-16 units, never half a surrogate pair. An empty title clears it. A drive
  path to an executable (`^[A-Za-z]:\\.*\.(exe|com|cmd|bat)$`, also after a `Name: ` prefix) or the shell's own
  name is no program title (ConPTY sets one at start-up), nor, in a bash, Git Bash's prompt title
  `$MSYSTEM:$PWD` (`MINGW64:/c/Users/me`; also `MINGW32`, `UCRT64`, `CLANG64`, `CLANG32`, `CLANGARM64`,
  `MSYS`). Not persisted; cleared when the program exits, on a
  restart and on a restore, and when Claude stops if Claude was running when it was set.
- `titleSet`: bool. True once the user named the terminal (`pty.rename`, or `pty.create` with
  `userTitle:true`). A create title alone is a default (the VS Code mirror's name must not hide program titles).
- What a client shows: `titleSet ? title : (programTitle || title || shell || "Terminal")`.
- A change of `programTitle` alone reaches the phones at most once per second per terminal (the latest
  value): the host throttles its events, and the services send such a `pty.changed` after 1 s instead of
  50 ms. A host without the keys gives `programTitle` undefined, and clients fall back to `title`.
- The engine advertises `ptyTitle` while the terminal host has program titles: termpocket-ptyd (its
  `host.features`), or the Node host once it answered `titles` (§7.1). "Reset name" is offered only then.

### 10.18 Terminal host pipe v2 (termpocket-ptyd)

termpocket-ptyd is the app's terminal host (M5). It speaks the v1 protocol of §7.1 byte for byte, and v2 after a
`want:2` hello. Its clients are the app's services (tp-services, v2) and, on the legacy pipe, older installs (v1).
Clients never compute a ptyd pipe name: they read it from the info file (§10.18.8). Nothing here is visible on
`/ws` (that is §10.17).

#### 10.18.1 v2 negotiation

- **Client hello:** `{"op":"hello","nonce":cn,"want":2}` (keys in that order).
- **Host hello:** `protocol` is `2` only if `want ≥ 2` and the host is ptyd; otherwise `1`. A v2 client that receives `protocol:1` speaks v1 for the life of the connection.
- **Evolution:** v2 only gains ops, keys, events and `host.features`; clients ignore unknown keys and events and check `host.features` before using a newer op. An incompatible change is `protocol:3` behind `want:3`.
- **Auth:** unchanged.
- **v2 `ready`:** the v1 keys in v1 order, then `"host"`:
  ```json
  {"t":"ready","pid":4120,"version":"2.0.0","protocol":2,"startedAt":1766400000000,"sessions":[Meta2…],"nextId":12,
   "host":{"kind":"ptyd","bootId":"w1766390000","primary":true,"draining":false,
           "upstreams":[{"kind":"node","pid":13080,"live":3},{"kind":"ptyd","version":"1.9.0","pid":5120,"live":1}],
           "legacy":{"pipe":"\\\\.\\pipe\\termpocket-ptyhost-…","on":true},
           "features":["seq","snapshot","dormant","claude","procs","adopt","ptyTitle","claudeResume"]}}
  ```
- **Data events:** on a v2 connection, `data` events are sent **only for sessions the connection subscribed to** (`sub`). Every other event (`exit`, `pid`, `meta`, `removed`) still goes to all connections.

#### 10.18.2 Meta2 (v2 connections; the v1 keys keep their v1 order, then these, in this order)

| Key | Type | Meaning |
|---|---|---|
| `uid` | string | §10.18.9 |
| `startedAt` | ms | current process start |
| `seq` | int | stream offset at the time of the message |
| `dormant` | null \| `{endedAt, reason:"restart"\|"crash", restorable:bool, lastCwd:string, claude:bool}` | §10.17. With a non-null `dormant`, `exited:true, exitCode:null`. |
| `restored` | null \| `{endedAt, at, reason}` | set by a restore, cleared at the next exit |
| `profile` | `"shell"` \| `"claude"` | |
| `cwdNow` | string \| null | last known folder (the PowerShell prompt wrapper's `cwd` file, or a read of the shell's current folder) |
| `attention` | bool | BEL outside an OSC string since the last `input` (§10.11) |
| `busy` | bool | last scan of the shell's child processes; `procs` gives a fresh answer |
| `claude` | null \| `{running:bool, sessionId:string\|null, source:"hook"\|"pidfile"\|"argv"\|"profile", configDir:string\|null, resumeWaiting:bool, cwd:string\|null, args:[string]}` | the Claude Code session running in the terminal, if any. ptyd 2.2.0 adds `configDir` (the Claude config folder of the conversation: where its pid file is, else the parent of `projects/` in the hook's transcript path, else the Claude process's `CLAUDE_CONFIG_DIR`; kept while the same conversation is seen again), `resumeWaiting` (restored with `claudeGate` on: no resume line was typed, the `resume` op is awaited), `cwd` (Claude's folder) and `args` (its carried flags, as tokens). Older hosts send none of them: absent → null, false, null, `[]` |
| `proxied` | null \| `"node"` \| `"ptyd:<V>"` | adopted session |
| `signal` | int \| null | Unix signal that ended the process |
| `titleSet` | bool | the title is the user's (`meta` with a title, or `spawn` with `userTitle`) |
| `programTitle` | string \| null | the running program's cleaned OSC 0/2 title (§10.17 "Program titles"); never persisted |
| `conpty` | `"bundled"` \| `"inbox"` \| null | Windows: the ConPTY of the last process. `bundled`: `conpty.dll` + `OpenConsole.exe` shipped next to ptyd (Windows Terminal's, as VS Code uses; keeps SGR 2, hides the cursor with `CSI ? 25 l`); `inbox`: the one built into Windows (Windows 10 drops SGR 2 and writes `CSI 25 l`). null off Windows, before a start, for a terminal adopted from the Node host (one adopted from an older ptyd reports that ptyd's value, or `inbox` when it predates the key). A bundled ConPTY asks the terminal for DA1 at start-up (ptyd answers it and keeps it out of the output), passes a program's queries (DA, CPR, DECRQM, OSC 10/11/12) to the viewers and asks for the cursor position after a resize; ptyd lets one reply per query reach it and drops the others (a second viewer's, a replayed query's). Never persisted |

#### 10.18.3 v2 operations (in addition to every v1 op, which keeps its v1 semantics)

| op | Args | Result | Notes |
|---|---|---|---|
| `sub` | `{sid, since?:int, lines?:int, raw?:bool, adopt?:bool}` | `AttachR` (below) | Subscribes this connection to the sid's `data` and returns the catch-up atomically (I2). Idempotent: a second `sub` re-sends a catch-up. `lines` is clamped to 100..3000 (default 3000). |
| `unsub` | `{sid}` | `true` | |
| `snapshot` | `{sid, lines?}` | `AttachR` with mode `snapshot` (or `raw` when the VT is poisoned) | no subscription |
| `restore` | `{sid, cols?, rows?, resume?:bool}` | Meta2 | restarts a dormant terminal (§10.17). The shell starts with `CLAUDE_CONFIG_DIR=<configDir>` added when the conversation's `configDir` is not `<home>/.claude` and has no `claudeLaunch` command; the resume line starts with that command, else `claude`. `resume:false` (ptyd 2.2.0): no resume line, the hint line instead; with `claudeGate` on, `claude.resumeWaiting:true` (and `running:false`) instead, no hint, in Claude's folder. Errors: `no such session: <sid>`, `terminal is not dormant`, `terminal cannot be restarted: <reason>` |
| `resume` | `{sid, fork?:bool, fromPath?:string}` | `true` | ptyd 2.2.0 (feature `claudeResume`). A live terminal whose `claude` has a `sessionId` and does not run gets `<cmd> --resume <id> [--fork-session] [carried flags] --settings <file>` typed once its prompt is ready (`<cmd>`: the `claudeLaunch` command of its `configDir`, else `claude`); clears `resumeWaiting`. The line starts with a line-kill (Ctrl-U for POSIX shells and fish; End then Ctrl+Home for PowerShell and cmd; End then Ctrl-U for PowerShell outside Windows), and, for a conversation whose shell would be started with `CLAUDE_CONFIG_DIR` (see `restore`), with that variable set for the command (`NAME='v' cmd`, `$env:NAME='v'; cmd`, `set "NAME=v" && cmd`; nothing is typed when it cannot be). `fork`: `--fork-session` (a new conversation from the old one). `fromPath`: an existing absolute `.jsonl` file, without `.`/`..` parts, under `<data>/sync/claude/`, `<configDir>/projects/`, `$CLAUDE_CONFIG_DIR/projects/` or `<home>/.claude*/projects/`, typed in place of the id. For 20 s after the line is typed, the terminal counts as running that conversation. Errors: `no such session: <sid>`, `session has exited`, `no conversation` (no valid `sessionId`, or a `fromPath` that is not allowed), `claude is running` (seen since the shell started, typed in the last 20 s, or found by a fresh scan), `shell not supported` (only PowerShell, cmd, POSIX shells and fish are typed into), `shell is busy` (another program runs in front of the shell; for Git Bash, counted from its real shell, the `bash` it starts; on Windows, for a launcher that runs one shell of its own name, such as a scoop shim, counted from that shell), `resumed elsewhere` (another live terminal runs it, is resuming it or waits for it; not checked with `fork`) |
| `procs` | `{sid}` | `{busy:bool, programs:[string≤5], claude:{running, sessionId}\|null}` | fresh scan, ≤ 300 ms |
| `policy` | `{restoreAfterRestart?:"all"\|"ask", historyOnDisk?:bool, claudeGate?:bool, claudeLaunch?:{name:cmd}}` | `true` | writes `policy.json` (`historyOnDisk` absent → true). ptyd 2.2.0: `claudeGate` and `claudeLaunch` absent → the stored value (default false and `{}`). `claudeGate:true`: an automatic restore, and `restore {resume:false}`, type no resume line; the first terminal of each conversation gets `claude.resumeWaiting` and waits for `resume`. `claudeLaunch`: a config folder name (`^\.claude[A-Za-z0-9._-]{0,32}$`) → the command that starts Claude with it (`^[A-Za-z0-9._-]{1,64}$`, a wrapper that sets its own environment); at most 32, invalid entries dropped |
| `checkpoint` | `{}` | `true` | flushes logs and meta (fsync) and writes snapshots, answering once they are on disk (an error after 10 s: `checkpoint: the store did not finish in 10 s`); ptyd 2.1.1. Used by tests (ptyd saves on its own at the end of a Windows session and when it stops) |
| `adoptedBy` | `{pid, version}` | `{released:[sid…]}` | the receiver enters **drain** (a newer ptyd took its sessions over) and unloads its dormant and exited sessions, whose sids it returns |
| `shutdown` | `{keepStore?:bool, ifIdle?:bool}` | `true` | v1 semantics: kills every live session. Without `keepStore`, it also deletes every session directory (`end all terminals`). With `keepStore`, used for a drained upstream, the directories stay. With `ifIdle`, the check and the shutdown are atomic: if any session is live or another client is connected, it fails with `pty host is busy` and nothing happens. |
| `meta` (v2 extras) | `{…v1 args, resetTitle?:true}` | `true` | `resetTitle`: `title` = the shell's name, `titleSet` false (written to `meta.json`); `meta` follows |
| `spawn` (v2 extras) | `{…v1 args, profile?:"shell"\|"claude", envAdd?:{K:V}, userTitle?:bool, seed?:string, seedMarker?:string, claudeResume?:{sessionId, args?:[string], fork?:bool, cmd?:string, fromPath?:string}}` | Meta2 | **No `env` on v2** (ptyd builds each shell's environment): `env` is ignored on a v2 connection. `envAdd` overlays at most 32 entries, and keys matching `^TERMPOCKET_` are refused. ptyd 2.2.0 (feature `claudeResume`): `seed` (at most 1 MiB, else `seed too large`; not a string: `seed must be a string`) is output shown before the shell's first output, **sanitized** first: DCS, SOS, PM and APC strings, every OSC but 0, 2 and 8, CSI queries and reports (DA `c`, DSR `n`, CPR `R`, window reports `t`, DECRQM `$p`, DECRPM `$y`, XTVERSION `>q`, …), DECID (`ESC Z`), a lone BEL, the C1 controls (an 8-bit CSI or OSC is kept as `ESC [` / `ESC ]`) and any unterminated or broken sequence are removed, so no emulator answers into the new shell and OSC 52 never reaches a clipboard. Then `ESC[?2026l` and a mode reset (the reset preamble, then SI, ASCII in G0 and G1, insert and LNM off, autowrap on, origin mode off, the X10, UTF-8 and urxvt mouse encodings off, alternate scroll on), and `seedMarker` (at most 200 characters, control characters removed) on its own dim line; on Windows, `rows` blank lines follow. A tail of the seed that only moves the cursor after its last text (such as a snapshot's last cursor position) is cut, so the marker comes right after the last line; and the cursor is saved (`ESC 7`) before the alternate screen is left, as xterm.js puts the saved cursor back there even on the main screen. A title in the seed is not the terminal's `programTitle`. `claudeResume`: `sessionId` a UUID, `args` at most 32 strings (normalized to the carried flags, without `--mcp-config`, `--plugin-dir` and any flag whose value looks like a flag), `cmd` `^[A-Za-z0-9._-]{1,64}$` (default `claude`), `fork` and `fromPath` as in `resume`. `claude` becomes `{running:true, sessionId, source:"profile", args, configDir}` (`configDir`: `envAdd.CLAUDE_CONFIG_DIR`, else `<home>/<name>` of the `claudeLaunch` entry whose command is `cmd`), and the resume line is typed once the prompt is ready (instead of the Claude profile's start line). Errors: `claudeResume must be an object`, `claudeResume: invalid sessionId`, `claudeResume: invalid cmd`, `claudeResume: at most 32 args`, `claudeResume: args must be strings`, `shell not supported`, `resumed elsewhere` (not with `fork`), `no conversation` (a `fromPath` that is not allowed); then nothing is started |
| `status` (v2 extras) | | v1 fields + `primary, draining, dormant:<count>, upstreams, legacy, vt:{poisoned:<count>}` | |

**`AttachR`** (the same shape for `sub`, `snapshot` and `restore`-then-`sub`):

```
{ "session": Meta2, "seq": n, "mode": "delta",    "d": "<utf-8 text: bytes (since, seq]>" }
{ "session": Meta2, "seq": n, "mode": "snapshot", "snapshot": {"vt":"…","cols":c,"rows":r,"alt":bool,
                                                                "cursor":{"x":0,"y":0,"visible":true},"lines":L} }
{ "session": Meta2, "seq": n, "mode": "raw",      "d": "<last ≤ 262144 bytes of the ring>" }
{ "session": Meta2, "seq": n, "mode": "adopt",    "snapshot": {…}, "d": "<ring tail ending at seq, ≤ 1 MiB>" }
```

**How the mode is chosen:**
- `raw:true` → `raw`.
- `adopt:true` → `adopt`.
- `since` is an integer with `ringStart ≤ since ≤ seq`, `seq − since ≤ 262144`, on a character boundary of the ring, and not inside a recorded `seq` jump (after a host crash the stream may skip) → `delta` (`since == seq` gives `""`).
- The VT is healthy → `snapshot`.
- Otherwise → `raw`.

**Snapshot caps:** at most `lines` history lines plus the screen, and at most 1 MiB of `vt`. When it is over, history lines are dropped from the top.

#### 10.18.4 v2 events

- `{"t":"evt","ev":"data","sid":"p3","d":"…","seq":81234}`: `seq` is the offset **after** `d`. Sent to subscribed v2 connections only.
- `{"t":"evt","ev":"exit","sid":"p3","exitCode":0,"signal":null}`
- `meta` carries Meta2. It is also emitted when `dormant`, `restored`, `attention`, `busy`, `claude` or `cwdNow` change (coalesced to 1 per 250 ms per session), and on restore. A change of `programTitle` alone emits at most one per second per session (the latest value), and none while `titleSet` is true. Output never changes `title`, on v1 or v2.
- `pid` and `removed`: as in v1.

#### 10.18.5 Ordering on v2

- I1–I4 hold.
- **I5:** after an `AttachR` with `seq = S` on a connection, every `data` event for that sid on the same connection has `seq > S`, and they are contiguous (each one's start = the previous one's end).
- **I6:** a `restore` reply precedes the restored process's first `data`.
- **I7:** `meta` for a sid is never reordered against that sid's `data`.

#### 10.18.6 Limits and backpressure

- Each connection has an outbound queue capped at **16 MiB** of pending bytes. Past it, the connection is closed and logged (`client too slow`).
- `input` is queued per session to a writer thread, with a 4 MiB cap. Past it: `input too large` (with an id; logged once per session without one).
- **Ctrl+C is never stuck behind a paste:** an `input` that is exactly `"\x03"` while more than 64 KiB is still queued for that session discards the unwritten queue (logged: `input queue dropped for Ctrl+C`) and is written next. On macOS a pty write blocks while the program does not read, and the line discipline acts on Ctrl+C only when it is written.
- Up to 64 connections. More are refused at accept.

#### 10.18.7 Files

| Path | Writer | Content |
|---|---|---|
| `<data>/runtime/ptyd-<V>/termpocket-ptyd(.exe)`, `VERSION`, `MANIFEST.sha256` | host (staging) | the binary; removed only when no ptyd of that version runs |
| `<data>/ptyd/ptyd-<V>.json` | ptyd V | info file (§10.18.8), user-only |
| `<data>/ptyd/ptyd-<V>.lock` | ptyd V | single-instance lock: Windows `CreateFileW` share mode 0, macOS `flock(LOCK_EX\|LOCK_NB)`; empty |
| `<data>/ptyd/s-<V>.sock` | ptyd V (macOS) | socket, 0600; `$TMPDIR/tp-ptyd-<V>-<h16>.sock` if the path exceeds 100 bytes |
| `<data>/ptyd/state.json` | primary ptyd | `{"v":1,"nextId":N}` |
| `<data>/ptyd/policy.json` | ptyd on `policy` op | `{"v":1,"restoreAfterRestart":"all","historyOnDisk":true,"claudeGate":false,"claudeLaunch":{}}`: `restoreAfterRestart` `"all"` \| `"ask"` (absent → `"all"`); `historyOnDisk` (absent → true); ptyd 2.2.0: `claudeGate` (absent → false) and `claudeLaunch` (config folder name → command, at most 32; absent → `{}`), §10.18.3 `policy` |
| `<data>/ptyd/alive.json` | primary ptyd, every 30 s | `{"pid","version","bootId","at"}` |
| `<data>/logs/ptyd-<V>.log` (+ `.1`) | ptyd V | `ISO LEVEL [ptyd <pid>] msg`, rotated at 1 MB; DEBUG with `--debug` |
| `<data>/sessions/<uid>/meta.json`, `log.0`, `log.1`, `snapshot.json` | holder ptyd | session state |
| `<data>/sessions/<uid>/cwd` | PowerShell prompt wrapper | the current folder, UTF-8, no newline |
| `<data>/sessions/<uid>/claude.json`, `claude-settings.json` | `hook` subcommand / ptyd | the Claude session of a terminal |
| `<config>/ptyhost.json` | Node ptyhost (old installs; the app ships none since M6b), or the legacy face of the newest ptyd (v1 on the Node host's pipe name, for old installs) | Node format, unchanged |

`<data>` = `%LOCALAPPDATA%\TermPocketData`, or `~/Library/Application Support/TermPocket/data`. `<config>` = `%APPDATA%\TermPocket`, or `~/Library/Application Support/TermPocket`. Directories are created with the default user ACL on Windows and 0700 on macOS. Files that contain a secret are 0600 on macOS; on Windows they get a protected DACL with the user SID and SYSTEM (`SetNamedSecurityInfoW`). **`<data>/sessions` counts as secret** (terminal output): it gets that protected, inheritable DACL once at creation (Windows) and 0700 plus `tmutil addexclusion` (sticky xattr `com.apple.metadata:com_apple_backup_excludeItem`) on macOS, so Time Machine does not copy scrollback.

**Atomic writes**: tmp file in the same folder → flush → rename (`MoveFileExW(REPLACE_EXISTING)`). On Windows a rename that fails with a sharing violation or access denied (an antivirus or indexer holding the target) is retried 5 times, 50 ms apart; after that the old file stays and the error is logged.

#### 10.18.8 Names and the info file

- `h16` = the first 16 lowercase hex characters of `sha256(lower(user) + "\n" + lower(dataDir))`. `user` comes from `GetUserNameW`, or `getpwuid_r` on macOS. `dataDir` is the string passed in `--data`. Never recompute `h16` to *find* a pipe: always read it from the info file.
- **Info file**, JSON, 2-space pretty, written to a tmp file then renamed:
  `{"pid":n,"pipe":"…","secret":"<43 b64url>","startedAt":ms,"version":"2.0.0","protocol":2,"exe":"<abs path>","dataDir":"…","bootId":"…"}`.
  - It is written **after** the bind and after the adoption import (sessions of an older host it takes over), so a reader that finds the file can use the pipe.
  - It is removed on exit only if the `secret` is still ours.
- **Legacy pipe name** (the legacy face, and adopting Node when `ptyhost.json` has no `pipe`): the name reproduces `defaultPipeName` of the Node host (`agent/test/legacy/ptyhost.js` since M6b) exactly:
  - JS `toLowerCase` (Rust `to_lowercase`; both handle final sigma);
  - lexical `path.resolve`: absolute, `/`→`\` on Windows, `.`/`..` collapsed, no trailing separator except at a root;
  - `os.userInfo().username` (which is `GetUserNameW`);
  - macOS: `$TMPDIR` of ptyd, as Node's `os.tmpdir()` (trailing `/` stripped).
  - Rule for **adopting** Node: when `ptyhost.json` exists, its `pipe` wins (that is where the Node host listens).
  - Rule for the **legacy face**: always listen on the computed name. Old clients compute it and never read `pipe` from the file; if a stale file names another pipe, the face still uses the computed name and rewrites the file.

#### 10.18.9 Ids

- `id` = `p<N>`. `N` comes from `state.json.nextId`, and the file is written (atomically) **before** the spawn reply. At start: `nextId = max(state.nextId, --first-id, max(N over every known session, live or on disk, own or adopted) + 1, readyNextId of each adopted host)`.
- `uid` = 32 lowercase hex characters (16 random bytes). It is never reused, and it names the session directory.
- `createdAt` = ms at first spawn; it never changes. `startedAt` = ms of the current process: equal to `createdAt` at first, then set again on restore. For an adopted session it is the Node `createdAt`.
- **Collision on adopt:** if an upstream id is already taken by a different `uid`/`createdAt`, the proxied session gets a fresh local `pN`. The mapping local id ↔ upstream sid lives in the proxy. This can only happen when something spawned on the old host after ptyd took over (for example, a reverted old agent).

### 10.19 The door's parts (desktop app M6; the Proxy mode was removed in M7)

> **Removed in desktop app M7 phase C** (m67 WP7, the deletion PR): the door's **Proxy mode**, in which the
> Node engine stayed the front door and delegated parts to the door over the services pipe (§10.12): the
> delegation (`door` in the services' `ready`, `delegate` in the `engine` op), `config.json` `nodeFallback`
> (ignored since M7), the door's lines on the pipe (`relay.tags`, `client.buffered`, `{"t":"relay"}`,
> `{"t":"door"}`, `{"t":"bin"}`, `{"t":"log"}`), and the engine's door-call timeouts.
> The front door (§7) runs every part itself, in-process. What still applies is kept here: the parts, the
> `proc.kill` refusals, the dry run and the Upload/Get transport rules.

**Parts** (the conformance suite asserts that the front door owns them, `requireOwner`). `relay` (M6a): the
relay client (§10.14, the control and data sockets), the Upload/Get transport to the relay's `/sync/v1`
(§10.15–10.16, `sync.json`), and the `relay.*` / `syncnet.*` methods. `helper` (M6b): the Windows helper (§7,
spawned by the front door from `<resources>/helper/`), the `sys.* proc.* power clip.* screen.* input.*` methods
with their screen streams and held keys/buttons, and `door.clipFormats`. The front door's `features` keep
`sys`, `screen`, `input` on every OS (on macOS it answers them per D14, §7).

After a successful `relay.share` for a paired computer the front door records it in `devices.json`
(`relayKeyShared`). Unknown `door.*` methods answer `unknown method: <m>`; phones cannot reach the `door`
namespace.

**`door.clipFormats`** (M6b, internal): `{}` → `{formats: string[], restorable: bool}`, the clipboard's formats
(from the helper's `clipGet`, 3 s) for the extension's `clipboard.info` (§5.2), which is `restorable` only when
every format is a text format and the door did not say `restorable:false`. Never the clipboard text.

**`proc.kill` refusals** (after the parameter checks `pid must be a positive integer` / `force must be a boolean`): pid ≤ 4 `refusing to kill system
process <pid>`; the front door's (the app's) pid `refusing to kill the TermPocket agent`; the helper's pid
`refusing to kill the TermPocket helper`; the terminal host's pid `refusing to kill the TermPocket terminal host`.

**Dry run** (`TERMPOCKET_DRYRUN_INPUT=1`, and always in demo mode, §9): every injecting call (`input.*`,
`power`, `proc.kill`, `clip.set`, `sys.open`, the releases of held keys and buttons) is not executed and logs
`[dryrun] <method> <params as JSON, cut at 300 characters + …>` instead, in the front door's log (the app's
`engine.log`).

**The Upload/Get transport in the front door** follows §10.15–10.16 and the 1.x engine's rules: at most 4 requests to the
relay in flight, at most 64 waiting (`{status:0,e:"too many requests"}` beyond), each answered within 60 s
(`{status:0,e:"timeout"}`), the same allowlist of `/sync/v1` paths and the same body limits, the relay key
only ever sent to `relay.json`'s own origin, `sync.json` in the same format and key order (a file the 1.x engine
wrote loads, and the other way round). Its HTTPS and WSS use rustls with the webpki roots; proxy environment
variables are not read.

### 10.20 Relay 1.5: desktop updates (`/updates/v1`, TermPocket 2.4)

Relay 1.5 keeps a copy (the **mirror**) of the newest version of the desktop app, so the desktops that use the
relay download their updates from it, and it tells them at once (§10.14). The settings are in
[docs/relay.md](docs/relay.md#updates-through-your-server-relay-15-termpocket-24). The mirror is **on** unless
`UPDATES=0`; it is also off when `RELAY_DATA` is memory-only (not writable, or inside `WEB_ROOT`) or when
`UPDATES_FEED` is not an https URL. With the mirror off, none of this section exists: `/updates/v1` falls through
to the static files as on relay 1.4 (404), there is no push and no `/healthz` field.

**Versions** (relay and desktop): semver `MAJOR.MINOR.PATCH` (digits, no leading zeros except `0`), an optional
`-<pre>` and `+<build>` (`[0-9A-Za-z.-]+` each), at most 64 characters:
`/^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$/`. Order: semver precedence
(a pre-release before its release; build metadata ignored).

**The mirror.** 20 s after the start and then every `UPDATES_POLL_MIN` minutes (10) the relay reads `UPDATES_FEED`
(default `https://github.com/ehabmansour1/TermPocket/releases/download/desktop-updates/latest.json`, the app's own
feed: `{version, notes, pub_date, platforms}`; only the platforms `windows-x86_64`, `darwin-aarch64` and
`darwin-x86_64` are read, each `{url, signature}`). Polls never overlap; a failed poll logs
`WARN updates: <reason>; trying again in <n> min` and keeps the mirror it has.

- A feed version equal to the mirrored one changes nothing. An older one is not followed: the relay keeps its
  newer mirror and logs once per feed version `WARN updates: the feed has <f>, older than the mirrored <m>:
  keeping <m> (remove <RELAY_DATA>/updates to follow the feed back)`.
- A newer one: every listed package is downloaded, one after the other, into `<RELAY_DATA>/updates/<version>/`
  (https only; at most 5 redirects, each https; `Content-Length` required and at most `UPDATES_MAX_MB` MiB; the
  free disk must stay at `SYNC_MIN_FREE_MB` or more; written to `<file>.part`, then renamed). Only when every
  package is complete does the relay write `<RELAY_DATA>/updates/manifest.json` (a `.tmp` file, then renamed),
  serve the new version, log `INFO updates: <version> is ready (<n> files, <MB> MB)`, push it (§10.14), and remove
  the other version folders. A failed download leaves the old mirror in service and is tried again at the next
  poll. At most two version folders exist: the complete one and one being downloaded.
- The relay copies each package's `signature` as the feed has it. It never has the signing key and cannot sign a
  package: the desktop checks the signature (below).
- `manifest.json`: `{"v":1, "version", "notes", "pub_date"?, "feed", "at", "platforms": {"<platform>": {"file",
  "size", "sha256", "signature"}}}` (`notes` cut to 8000 characters; `file` is the last path segment of the
  package's url, `^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$`). At start the relay checks it and that every listed file
  exists with its size (else the mirror is dropped: `manifest.json` is removed, the version's folder stays, and the
  next poll downloads only the packages that are not complete there), and removes `*.part`, `*.tmp` and every
  other version folder.

**Authorization** (both routes): `Authorization: Bearer <RELAY_KEY>`, as on `/agent` (compared in constant time),
with a failure limiter of its own (10 failures per address in 10 minutes, the address as for `/agent`). First the
method: `GET` and `HEAD`; any other → `405 {ok:false, code:"E_METHOD", e:"<M> is not allowed here"}` with
`Allow: GET, HEAD` (before the key is looked at, so it never counts as a failure). Then, in this order: the address
is blocked → `429 {ok:false, code:"E_RATE", e:"too many failed attempts from this address: wait 10 minutes"}`; any
other `Authorization` → the failure counts, the relay logs `WARN updates: bad relay key from <ip>`, and answers
`401 {ok:false, code:"E_AUTH", e:"not authorized"}` with `WWW-Authenticate: Bearer`. Every other path under
`/updates/v1`, and `/updates/v1` itself, → `404 {ok:false, code:"E_NOTFOUND", e:"not found"}` (after the
authorization). Query strings are ignored.

**`GET /updates/v1/<target>/<arch>/<current_version>`** (Tauri's dynamic update server format):

- `target` and `arch` must match `^[a-z0-9_]{1,16}$`, else `400 {ok:false, code:"E_BADREQ", e:"bad request:
  platform"}`. `current_version` is percent-decoded (a bad encoding → `400 … "bad request: current_version"`), one
  leading `v` is removed, and it must be a version (above), else the same 400.
- `204 No Content` (no body, `Cache-Control: no-store`) when there is no complete mirror, when the platform
  `<target>-<arch>` is not in it, or when the mirrored version is not newer than `current_version`.
- Else `200`, `Content-Type: application/json; charset=utf-8`, `Cache-Control: no-store`, `Content-Length`, with
  the keys in this order (`pub_date` left out when the mirror has none; `notes` is `""` when there are none;
  `signature` is the feed's, unchanged):

  ```json
  {"version":"2.4.1","notes":"…plain text…","pub_date":"2026-12-27T10:00:00Z",
   "url":"https://pc.example.com/updates/v1/files/2.4.1/TermPocket_2.4.1_x64-setup.exe",
   "signature":"dW50cnVzdGVkIGNvbW1lbnQ6…"}
  ```
- `url` = `https://<host>/updates/v1/files/<encodeURIComponent(version)>/<encodeURIComponent(file)>`. `<host>` is
  the first comma-separated value of `X-Forwarded-Host`, trimmed, only when the socket peer is loopback (the rule
  of `X-Forwarded-For`), else `Host`. It must match `^(?:[A-Za-z0-9-]{1,63}\.)*[A-Za-z0-9-]{1,63}(?::\d{1,5})?$` or
  `^\[[0-9A-Fa-f:.]{2,45}\](?::\d{1,5})?$`, else `400 {ok:false, code:"E_HOST", e:"bad request: host"}` (looked
  at only for a `200`: a `204` names no host). Always `https://` (the relay always runs behind an HTTPS proxy). The
  desktop does not use this host (below).

**`GET /updates/v1/files/<version>/<file>`** (the packages):

- `version` and `file` are percent-decoded (a bad encoding → 404). A file is served **only** when `version` is the
  version of the complete mirror and `file` is one of its packages; anything else (another version, the version
  still downloading, a `.part`, any other name) → `404 {ok:false, code:"E_NOTFOUND", e:"not found"}`. The path on
  disk is built from the manifest only, never from the request.
- `200`, `Content-Type: application/octet-stream`, `Content-Length: <size>`, `Cache-Control: private,
  no-transform`, `Content-Disposition: attachment; filename="<file>"`, the whole file (`Range` is ignored). `HEAD`:
  the headers only.
- A file that is missing or whose size changed: the relay logs `WARN updates: <file> is missing or changed; it is
  downloaded again`, drops the mirror (as if it had none), answers 404, and the next poll downloads it again.

**`/healthz`** gains `updates`, last: the mirrored version (`"2.4.1"`) or `null` (none complete yet), in both
answers (with and without `m`). Only while the mirror is on; a relay before 1.5, or with `UPDATES=0`, has no field.

**The push**: `{t:"update",version}` on the PCs' control sockets (§10.14); the front door turns it into the managed
line `{"t":"update","version"}` (§10.3).

**The desktop app (TermPocket 2.4).** The update server is `relay.json` when its `url` is `wss://`: its https
origin and its key (no `relay.json`, or a `ws://` url: GitHub only, as before). Every check asks both:

- the relay: `GET <origin>/updates/v1/{{target}}/{{arch}}/{{current_version}}` with `Authorization: Bearer
  <key>` (20 s, no proxy). An error, a 404 (an older relay, or the mirror off) or a 204 counts as "no update
  from the relay". The download address the relay announces must have the path
  `/updates/v1/files/<version>/<file>` (no query, no fragment); the app moves that path onto `relay.json`'s
  origin, so the key goes only there;
- GitHub: the feed of `tauri.conf.json` (`plugins > updater > endpoints`), with **no** `Authorization` header.

It takes the newer of the two (the relay on a tie). When the relay's download fails and GitHub has the same or a
newer version, it downloads GitHub's. Before installing, the updater checks the package's minisign signature
against the public key built into the app, and that the signed version (the signature's trusted comment
`version:`) is the announced one: a relay can withhold an update, not change one. On an `update` line, when
**Check for updates automatically** is on, the version is newer than the running one and not the one already
downloaded, and the same version did not start a check in the last 30 minutes, the app checks 5–30 s later
(spread by the clock, so many desktops do not ask at the same second).
