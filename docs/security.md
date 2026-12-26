# TermPocket security model

TermPocket is remote control for your PC. Whoever holds a paired device's token (or the master pairing
token, while legacy pairing is on) and can reach the agent can do anything you can do on that PC. This page explains what protects it, what doesn't, and what you should do.
To report a vulnerability, see [SECURITY.md](../SECURITY.md).

- [What you are protecting](#what-you-are-protecting)
- [The pieces and who can talk to them](#the-pieces-and-who-can-talk-to-them)
- [Defenses](#defenses)
- [Devices and pairing](#devices-and-pairing)
- [Several PCs on one relay](#several-pcs-on-one-relay)
- [Upload/Get](#uploadget)
- [Copies and the vault (relay 1.3)](#copies-and-the-vault-relay-13)
- [The server copy in a browser (TermPocket 2.3, relay 1.4)](#the-server-copy-in-a-browser-termpocket-23-relay-14)
- [Terminals and Claude conversations on your server (TermPocket 2.4)](#terminals-and-claude-conversations-on-your-server-termpocket-24)
- [What an attacker with the token can do](#what-an-attacker-with-the-token-can-do)
- [What is out of scope](#what-is-out-of-scope)
- [Do and don't](#do-and-dont)
- [Turn off legacy pairing / revoke a device](#turn-off-legacy-pairing--revoke-a-device)
- [If a phone is lost or stolen](#if-a-phone-is-lost-or-stolen)

## What you are protecting

| Secret | Where it lives | What it unlocks |
|---|---|---|
| **Master pairing token** (32 random bytes, base64url; "legacy pairing") | `%APPDATA%\TermPocket\config.json` on the PC; the browser storage of each phone / laptop paired the old way; the old pairing link and QR code | **Everything:** terminals, files, VS Code, screen, keyboard and mouse, clipboard, processes, power. From other devices only while legacy pairing is on |
| **Device token** (`d_…`, one per paired device) | On the PC only as a SHA-256 hash in `devices.json` (mode 0600); on a computer in the OS keychain; on a phone in that browser's storage | **Everything**, like the master token, until that one device is revoked |
| **Pairing code** (`XXXXX-XXXXX`, 10 characters) | The PC's memory only, for 10 minutes; the `/pair` page and its QR link | One pairing **request**: nothing is granted until you press Allow on the PC |
| **Relay key** (`RELAY_KEY`, only with the optional relay) | `relay/.env` on your server; `%APPDATA%\TermPocket\relay.json` on each PC that uses the relay; the answer to `relay.share` (this PC and paired computers only) | Registering as any PC on your relay (and so receiving the logins its devices send meanwhile) — not access to a PC |
| **Terminal host secret** (32 random bytes, base64url; new on every start of the host) | termpocket-ptyd: `%LOCALAPPDATA%\TermPocketData\ptyd\ptyd-<version>.json`; the Node fallback host (and ptyd's pipe for old installs): `%APPDATA%\TermPocket\ptyhost.json`. Both readable only by your account (Windows: a protected ACL for you and SYSTEM; macOS: mode 0600) | Talking to the terminal host on its pipe: every terminal, its input and its output |
| **Terminal history** (not a secret you choose, but it holds whatever your terminals printed: tokens, `.env` contents) | `%LOCALAPPDATA%\TermPocketData\sessions\` (macOS: `~/Library/Application Support/TermPocket/data/sessions/`), readable only by your account; excluded from Time Machine. Off with `"terminalHistoryOnDisk": false` in `config.json` | Reading the output of your terminals, also of ended ones |
| **Services secret** (only the 0.8 app; 32 random bytes, base64url) | The desktop app from M7 has none: its front door calls the file services inside the same process. In the 0.8 app (M6), which had a services pipe: in memory only, handed to the engine on its stdin, new on every start, never on disk or in the environment | Talking to the file services (folders, files, git, unsaved buffers) on their pipe |
| **Sync key** (Upload/Get; 128 random bits, shown as a 28-character **sync code**) | The OS keychain of each of your computers (Windows Credential Manager, macOS login keychain) and the memory of the app's file services; you type it on your other computers, and in a browser only if you set up its [server copy](#the-server-copy-in-a-browser-termpocket-23-relay-14) (there it stays in that browser's IndexedDB as two non-extractable WebCrypto keys). Never sent over the network, never given to the relay, never in a log or a plain file | Reading your uploads and the server copy — together with a copy of the relay's Upload/Get data |
| **Relay sync credential** (`s_…` id and secret, one per computer) | `%APPDATA%\TermPocket\sync.json` (mode 0600) on that computer, used only by the app's Upload/Get transport (part of its front door); on the relay only a hash | Storing and fetching **encrypted** objects and records on your relay as that computer, until it is removed — not reading them (that needs the sync key) |
| **Browser sync credential** (`s_…` id and secret of a *browser device*, relay 1.4; one per browser with the server copy) | That browser's IndexedDB (`termpocket-vault`); on the relay only a hash. Made by a computer that is on, after the browser proved it has the sync key; it crosses `/ws` once, at that moment | Reading the relay's encrypted data and writing that browser's own encrypted edits, within the browser-device limits, until it is removed — not reading them (that needs the sync key) |
| **GitHub token** (optional; only when GitHub CLI is not signed in) | The OS keychain of the PC (Windows Credential Manager, macOS login keychain; user `github:token`) and the memory of the app's file services. Never returned by any method, never in a log, an error text, a command line, a file or `.git/config` | Creating repositories on your GitHub account and pushing to them (and whatever else that token's scopes allow on GitHub) |

## The pieces and who can talk to them

```
  your phone ──(Tailscale: WireGuard + HTTPS from tailscale serve)──► 127.0.0.1:8765  TermPocket (front door)
  your phone ──(HTTPS to your relay)──► relay ◄──(outbound wss + relay key)── TermPocket (front door)
  VS Code extension ──ws://127.0.0.1:8765/vscode (HMAC challenge-response)──► TermPocket (front door)
  front door ──(in-process calls, same app process)──► the app's file services (files, git, terminals)
  app services ──\\.\pipe\termpocket-ptyd-… (HMAC challenge-response)──► termpocket-ptyd (terminal host)
  dashboard ──http://127.0.0.1:8765/status, /monitor (loopback only)──► TermPocket (front door)
```

"TermPocket (front door)" is the desktop app's own process from M7; with the standalone agent it is the Node
agent (with the PowerShell tray monitor reading `/status`).

- The front door **binds to `127.0.0.1`** by default. Nothing outside the PC can connect to it directly.
- **Tailscale** (`tailscale serve`, not `funnel`) proxies `https://<pc>.<tailnet>.ts.net` to it for
  devices on your tailnet only. Traffic between your devices is end-to-end encrypted by WireGuard.
- The optional **relay** is reached by an outbound connection from the PC; see
  [relay.md](relay.md#security-notes) for its own threat model (the relay server can read what it carries).

## Defenses

### Token authentication

- The first WebSocket message must be `auth` with a token (or `pair.exchange` with a pairing code, see
  [Devices and pairing](#devices-and-pairing)), within **10 seconds**, or the socket is closed (`4401`).
- Tokens and codes are compared in **constant time** (`crypto.timingSafeEqual` on SHA-256 hashes of equal
  length; an unknown device id still costs one compare).
- **Rate limit:** 10 failed attempts in 10 minutes from one address → further connections from it are
  closed with `4429`. The limit is checked when the socket opens and again right before every token check,
  so many parallel sockets get no extra guesses. Clients behind `tailscale serve` or the relay are counted
  by their own forwarded address (only the hop the trusted local proxy appended counts, so a client can't
  pick its own key). The local VS Code extension has its own counter, so failed phone attempts never lock
  VS Code out.
- A wrong token or a rate-limit hit shows up in the dashboard and as a tray notification with the address.
- After pairing, the app removes the token from the address bar and keeps it in its own browser storage.

### Host check (DNS rebinding)

A malicious web page can re-point its own domain at `127.0.0.1` and make your browser talk to the agent.
The agent therefore answers only requests whose `Host` is an IP address, `localhost`, a `*.ts.net` name,
this PC's own name, the host of `publicUrl` (configured or detected from `tailscale serve`), the relay's
host, or a name in `allowedHosts`. Anything else gets **`421 Misdirected Request`** — not even `/pair`,
`/healthz` or a WebSocket upgrade.

### Origin check (cross-site WebSockets)

Browsers let any web page open a WebSocket to `127.0.0.1`. Every upgrade to `/ws` and `/vscode` carrying
a browser `Origin` must be same-origin with the request (or name one of the configured hosts above);
other sites, `null` origins and other local ports get **`403`** before any token check — so a hostile page
can't even burn your rate limit. Non-browser clients send no `Origin` and must still authenticate.
The TermPocket Desktop app's own origins (`tauri://localhost`, `http://tauri.localhost`,
`https://tauri.localhost`, exact strings only) are accepted on `/ws` and nowhere else; the app still
needs the token (PROTOCOL §1.1).

### VS Code extension: challenge-response, never the raw token

Whatever listens on the agent's port might not be the agent (for example a program that grabbed the port
while the agent was down). So the extension never sends the token:

1. The extension sends a random nonce; the agent answers with its own nonce and
   `HMAC-SHA256(token, "termpocket-agent\n" + extensionNonce + "\n" + agentNonce)`.
2. The extension checks that proof in constant time. If it is wrong it disconnects, sends nothing, and
   serves nothing from that window.
3. Only then does it send its own proof (`"termpocket-ext\n" + …`, the other direction). A wrong proof
   counts as a failed login.

The labels make the two proofs direction-specific, so neither can be reflected. The extension reads the
token from `config.json` on the same PC.

**Workspace settings can't redirect it.** `termpocket.agentUrl` and `termpocket.configPath` are
application-scoped: VS Code reads them from your **User** settings only, so a project's
`.vscode/settings.json` can't point the extension (and your files) at another server. The end-to-end tests
check this with a decoy server.

### Local-only pages

- `GET /pair` (the page with the pairing code, or the token for the standalone agent) is served only when
  the request comes from loopback, its `Host` is a loopback name, and it carries no proxy header
  (`X-Forwarded-For`, `Tailscale-User-Login`) — so neither a tailnet device through `tailscale serve`, nor
  the relay, nor a rebinding page can open it. `/pair?new=1` (a new code) refuses requests from other sites
  (`Sec-Fetch-Site`), so a web page can't keep replacing the code on your screen.
- `/status`, `/status/selftest` and `/monitor` follow the same rule, stricter (no `Forwarded`,
  `X-Real-IP`, `X-Forwarded-Host` or relay marker either), refuse requests from other sites (`Origin` /
  `Sec-Fetch-Site`), and the self-test needs a custom header (CSRF guard). The dashboard has a strict
  Content-Security-Policy (`default-src 'none'`, only its own scripts and styles).
- Pairing codes, device tokens, `#pair=` links, the relay key and the services secret are **never logged**.
  As a safety net, log lines are **redacted** both for the dashboard and for the log file (the app's
  `engine.log`, which its front door writes; the standalone agent's stderr and `agent.log`): the token,
  device tokens, pairing codes, the relay key, `#token=` and `#pair=` links, `?token=` / `?key=` values,
  `Bearer` values, relay sync credentials (`TP-Sync` values), sync codes after `sync code` / `#sk=`, and JSON
  `token` / `key` / `secret` fields become `[redacted]`. The logs name devices and routes, never their tokens.
- The tray monitor never reads the token or the relay key.

### Terminal host pipe

Terminals run in a separate process of the desktop app, **termpocket-ptyd**, reached over a pipe. Only the
app's file services connect to it; the front door never does (it forwards `pty.*` to the file services inside
the app's process).

- **Names and secret.** ptyd listens on `\\.\pipe\termpocket-ptyd-<version>-<hash of your user name and data
  folder>-<random>` (macOS: a socket in `~/Library/Application Support/TermPocket/data/ptyd/`, mode 0600) and
  writes its pipe name and a new random secret to its info file (`ptyd-<version>.json`), which only your account
  can read. For older installs it also answers on the Node host's pipe name
  (`\\.\pipe\termpocket-ptyhost-<hash of your user name and config folder>`) and writes `ptyhost.json`.
- **Local only, per user.** Every pipe gets an ACL for your account and SYSTEM only
  (`D:P(A;;GA;;;<your SID>)(A;;GA;;;SY)`), rejects remote clients and is created as the first instance of its
  name. The same applied to the 0.8 app's services pipe (below).
- **Mutual proof, host first.** Client and host prove to each other that they know the secret (HMAC-SHA256
  challenge-response with labels of their own); the client checks the host's proof first, so an impostor on the
  pipe learns nothing. Before authentication a connection may send at most 4 KiB and must finish within 5 s.
- **A clean environment for your shells.** ptyd builds each shell's environment from your account's own
  (`CreateEnvironmentBlock` on Windows) and removes every `TERMPOCKET_*` variable, so no secret of the app
  or its services reaches a terminal.
- **Only shells come back after a reboot.** A terminal restored after a restart runs its shell (and, for a
  Claude Code tab, `claude --resume` with that conversation); a command a terminal was started with (a
  script, `ssh`, `npm run …`) is never run again by itself.
- **History on disk.** Terminal output is kept in `TermPocketData\sessions` (compressed, at most 16 MiB per
  terminal and 1 GiB in total), readable only by you. Set `"terminalHistoryOnDisk": false` in `config.json` to
  keep only each terminal's shell, folder and Claude conversation on disk.

### File services (desktop app)

In the desktop app, folders, files, git, editor state and unsaved buffers are served by the app itself (its
"file services", `crates/tp-services`). **From M7 the app's front door calls them inside the same process:**
there is no services pipe, no pipe name another program could take, and no secret to hand over.

Up to the 0.8 app (M6) the file services and the front door were two processes: the app's Node engine reached
the services over a services pipe, which M7 phase C removed from this repository (with `tp-svc`, the door's
Proxy mode and the Node engine). For 0.8 installs it was `\\.\pipe\termpocket-svc-<hash of your user name
and config folder>` on Windows, a socket `tp-svc-<hash>.sock` in your per-user `TMPDIR` on macOS:

- **Local only.** The Windows pipe rejects remote clients and is created as the first instance of its name
  (if something else already holds the name, the services do not start rather than share it). The macOS
  socket is created with mode `0600` inside the per-user temporary folder.
- **A secret that never touches the disk.** The services make a new random secret on every start, keep it in
  memory and hand it to the engine as one line on the engine's stdin. It is never put in an environment
  variable (every terminal would inherit it), a file or a log line.
- **Mutual proof, host first.** Engine and services prove to each other that they know the secret
  (HMAC-SHA256 challenge-response with labels of their own, as for the terminal host). The engine checks the
  services' proof first and never sends its own to a process that failed it; after a wrong proof it stops
  trying.
- **Before authentication** a connection may send at most 4 KiB per line and must finish within 5 seconds;
  anything else is dropped without a reply.

In every form:

- **Paths are confined to the open folder.** Every file path is checked against the workspace's root
  folders: `..` is refused, and writing, renaming or deleting is also checked after resolving symbolic links
  (reading through a link that points elsewhere still works). The workspace id is validated before it is
  used in any path. Deleting goes to the Recycle Bin / Trash unless the client asks for a permanent delete.
- **Git runs as the git program** with an argument list (no shell) and paths after `--`; the status checks
  that run on their own turn off repository-configured helpers such as `core.fsmonitor`.

### The relay key

The relay requires `Authorization: Bearer <RELAY_KEY>` (≥ 32 characters, compared in constant time) for the
PC's sockets, with 10 failures per address per 10 minutes. Phones don't need the relay key — they still log
in to the PC with their own token, end to end. Details: [relay.md](relay.md#security-notes) and
[Several PCs on one relay](#several-pcs-on-one-relay).

**In the desktop app** the app's own process (Rust) runs the relay client and the Upload/Get transport (from
M6; from M7 as part of its front door, with no Node at all). Its HTTPS and WSS use rustls with the *ring*
crypto provider (no OpenSSL, no second TLS library; CI fails the build if one slips in) and the public web
roots (webpki-roots, the Mozilla list Node also bundles); proxy environment variables are ignored, and the
relay key is sent only to `relay.json`'s own origin. The app removes the relay key, the sync credential and the
tokens from every log line it writes or passes to the dashboard.

**Updates through your relay (TermPocket 2.4, relay 1.5).** The app's updater asks two places for a new
version: your relay (with the relay key, `Authorization: Bearer`) and this project's GitHub feed (with **no**
key). They are two separate requests: the relay key goes only to `relay.json`'s https origin (a `ws://` relay is
never asked), and the download address the relay answers with is moved onto that same origin before it is used,
so a relay cannot send the key anywhere else. That request ignores proxy settings. GitHub gets no key and no
other secret. Every package, from the relay or from GitHub, is checked before it is installed: its minisign
signature against the project's public key built into the app (`tauri.conf.json`, `plugins > updater >
pubkey`), and the signed version against the announced one (`requireSignedVersion`: a package whose signature
names no version is refused, so an old package cannot be passed off as a new version). The relay only copies
the packages and their signatures; it never has the signing key, so it cannot change a package or make one of
its own. A relay (or someone who took it over) can only leave a new version out, and because the app asks GitHub
as well, the update still comes. The relay sees when each computer checks, which version it has and when it
downloads one. Details: [relay.md](relay.md#updates-through-your-server-relay-15-termpocket-24).

### The app's front door (desktop app, from M7)

- **In the app's own process.** The server phones and VS Code talk to (`/ws`, `/vscode`, `/pair`, the
  dashboard and the app's files) is Rust code inside `TermPocket.exe` (`TermPocket.app` on macOS), on its own
  threads (`tp-door…`), with the same rules as the agent: everything on this page applies to it unchanged, and
  the same conformance tests check both. The app ships no Node.js and starts no `node.exe`.
- **Panics stay small.** Release builds unwind on panic: a bug that panics in one connection or task of the
  front door ends that task (a supervised one is restarted), not the app. A panic on any other thread of the
  app is logged and ends the app, which its logon task (launchd on macOS) starts again when it starts at login;
  a half-working tray is never left behind. The terminal host is a separate process either way.
- **Bounded input.** WebSocket messages are capped at 16 MiB on `/ws`, as with the agent (a larger one
  closes the socket with code 1009), and every frame is parsed by the app's own WebSocket code, which CI runs
  against the Autobahn WebSocket test suite.
- **Antivirus and firewall.** `TermPocket.exe` itself now listens on `127.0.0.1:8765`, opens the outbound
  connection to your relay and starts the PowerShell helper (Windows); up to M6 `node.exe` listened on the port.
  Security software that watches unsigned programs may look at it more closely: if it quarantines the app,
  allow the TermPocket install folder (`%LOCALAPPDATA%\TermPocket`). With `"host": "0.0.0.0"` (LAN; see
  [Do and don't](#do-and-dont)) the Windows Firewall prompt now names **TermPocket**, not `node.exe`; a rule
  you made for `node.exe` no longer applies.

### The app

- Everything the PC sends is rendered as text (`textContent`, text nodes); terminal colours are applied as
  styles. No `innerHTML` with remote data.
- The app loads nothing from a CDN: xterm.js and Monaco are served by your own agent.
- Static responses carry `nosniff`, `no-referrer` and `X-Frame-Options: DENY`.

### Safety rails for actions

- Shutdown and restart wait 30 s and can be cancelled (`shutdown /a`); power actions, kill, delete and
  discard are confirmed in the app.
- Remote Desktop releases every held key and mouse button when the window loses focus, the tab is hidden,
  you leave the mode, or the connection drops.
- System calls use argument arrays (`execFile`), never a shell string built from your input.
- `TERMPOCKET_DRYRUN_INPUT=1` (and demo mode) turns every input and state-changing action into a log line —
  that is how the tests run.

## Devices and pairing

Every phone, browser and computer you pair gets **its own device token**, so you can revoke one device
without touching the others.

- **Pairing by code.** The PC shows a one-time code (`XXXXX-XXXXX`: 10 characters, about 50 bits) and a QR
  link (tray › **Pair a device…**). A code is valid for **10 minutes**, works **once**, and at most 3 are live.
  The new device sends the code as its first message; the PC then **asks you** (dialog, toast, tray) with the
  device's name, kind, route and address. Only **Allow** creates the device; no answer in 2 minutes means no.
  A code someone else saw (the relay, a shoulder) is useless without your Allow. If the PC asks about a
  device you are not pairing right now, press **Deny**.
- **Guessing.** A wrong code counts as a failed login (10 per address per 10 minutes, then `4429`), and
  after 10 wrong codes every live code is void (one click on **New code** makes another).
- **On the PC** only a SHA-256 hash of each device token is stored, in `devices.json` (mode 0600, written
  atomically). The token itself goes to the device once, at pairing.
- **Only this PC decides.** Pairing, approving, renaming, disconnecting, the legacy switch and relay changes
  are accepted only from TermPocket on this PC itself: a direct loopback connection with no proxy header and
  a loopback `Host`. Connections through the relay, `tailscale serve` or the LAN never count as this PC. A
  TCP forward that adds no header (`tailscale serve --tcp`, `--tls-terminated-tcp`, an SSH tunnel) is kept
  out by the `Host` check for browsers only: a program holding a token could send a loopback `Host` and be
  taken for this PC, so don't expose the agent's port that way (use `tailscale serve` over HTTPS or the
  relay). A paired device can revoke only itself. Every paired device
  has **full** access (a terminal can do anything you can), so pair only devices you trust like this PC.
- **Revoking** a device (Welcome › **Devices**) deletes its entry and closes its open connections at once
  (`4401 revoked`); its token stops working everywhere.
- **Legacy pairing** (the master token in `config.json`, used by phones paired before devices existed) stays
  **on** by default so those phones keep working. Turning it off closes and refuses every master-token
  connection from other devices — the VS Code socket (`/vscode`) included, since it can open terminals.
  This PC itself and the dashboard's self-test keep it. If `devices.json` is ever damaged, it is moved
  aside as `devices.json.corrupt`, legacy pairing is turned **on** again (so old phones are never locked
  out) and the Devices card says so; computers paired by code must then pair again.

## Several PCs on one relay

One relay can serve several PCs (relay 1.1 or later): each PC registers with its own machine id and devices
connect to `?m=<machineId>`. Things to know:

- **All PCs share `RELAY_KEY`.** Whoever has it can register as any of your PCs, take its place on the relay
  for a while, and collect the tokens that devices send to that PC meanwhile. So the key is handed out
  (`relay.share`, "Use the same relay on this PC") only to **this PC and paired computers**, never to phones,
  browsers or old master-token devices; a computer that received it is marked "had your relay key", and
  revoking it reminds you to **change `RELAY_KEY`** on the relay and in `relay.json` on your PCs
  ([relay.md](relay.md#security-notes)).
- **The relay is not a trust boundary.** Its operator can read what it carries, including pairing codes and
  the tokens in every login (which it could replay). Use your own server, or Tailscale.
- **Machine ids are not secrets** and not proof of identity: the app checks the id a PC answers with to catch
  misrouting, not impersonation. `/healthz?m=<id>` only says whether that PC is online.
- **Routes from the wire are filtered**: a device saves a Tailscale address only for `*.ts.net` names and a
  relay address only when it is the relay it used itself, so a compromised relay can't leave a lasting
  redirect.
- A relay never sends a device that asked for one PC to another PC, and a second PC set up through the app
  never becomes the target of old phone links unless you say so (**Old phone links open this PC**).
- `relay.set` keeps a copy of a hand-made `relay.json` (`relay.json.bak`) and removes only a `relay.json` the
  app wrote itself.

## Upload/Get

Upload/Get (desktop app, relay 1.2) copies your uncommitted changes, and optionally commits, from one of your
computers to another through your own relay. Everything is **encrypted on your computer** with the sync key
(AES-256-GCM, a fresh key and nonce from HKDF-SHA256 for every object and record); the relay only stores
ciphertext.

- **What the relay sees** (and whoever runs it or breaks into it): repository tags (keyed hashes of the
  repository's first commit and remote address, not the names), device ids, a per-device counter, object ids,
  sizes and times. It can tell that two uploads share content (equal object ids) and roughly how large files
  are. It can delete or withhold data and replay old records (receivers ignore a counter that goes backwards).
- **What the relay cannot do**: read or change contents, file names, branch names or commit messages; move
  pieces between files or records between computers (the encryption authenticates the object id, the device
  and the tags). Fields it can change undetected (order numbers, times, limits, push messages, the storage
  epoch) only cause a re-fetch or a smaller upload; they never decide what is written.
- **The sync code is the key.** Anyone with the sync code **and** a copy of the relay's Upload/Get data can
  decrypt your uploads. It is shown only by the desktop app on this PC (never by `/pair`, never in a window
  showing another PC) and typed by you. A **computer pairing code** (38 characters) is the 10-character pairing
  code followed by the sync code: the new computer sends only the first 10 characters; the sync part never
  leaves it.
- **Relay sync credentials.** A PC with the relay key registers itself; a laptop without the relay key is set
  up by a paired PC (this PC, or a paired device of kind computer: a label chosen at pairing, so pair only
  computers you trust). Each paired device is bound to one computer for this, and a credential can only change
  or remove itself and the computers it set up. The transport sends only `/sync/v1` requests from a fixed list
  and adds the credential itself; the file services never see it or the relay key, and the transport never
  sees the sync key or your files' contents. **In the desktop app both are in the one process** (the transport
  from M6, the whole front door from M7): the front door holds the relay key and `sync.json` (same format,
  same `0600` / user-only permissions, the same list of allowed requests), the file services still hold only
  the sync key and the files, and the two keep apart inside the process: neither part hands its secret to the
  other. (In the 0.8 app the same split was between the Node engine and the services process.)
  **Rule change for browsers (relay 1.4):** a browser with the [server copy](#the-server-copy-in-a-browser-termpocket-23-relay-14)
  gets its own credential, a *browser device* with fewer rights. A computer that is on asks the relay for it and
  sends its id and secret to that browser over `/ws`, once, at enrolment. This is the only sync credential that
  ever crosses `/ws`; the relay issued that secret and holds all the ciphertext anyway, so it exposes nothing new.
  The sync key never crosses `/ws`.
- **Removing a computer** (Welcome › Upload/Get › Sync devices) revokes its relay credential at once. If it
  could have kept the sync code, also **Rotate sync key…**: it makes a new key, wipes the relay's Upload/Get
  data, and every other computer asks for the new sync code.
- **Phones and browsers get the sync key only when you type it there** (the website's Server copy panel, see
  [The server copy in a browser](#the-server-copy-in-a-browser-termpocket-23-relay-14)). A phone shows no
  Upload/Get. It can still ask a PC to upload (with that PC's key) or receive an encrypted export, but cannot
  read it.
- **Get never overwrites a local change** without you choosing; every Get is backed up and logged in the
  repository's `.git/termpocket/` and can be undone. Incoming paths are checked like any write from a client
  (no `..`, no `.git`, no symbolic links on the way), and objects are verified (authenticated decryption,
  size and decompression caps, git object ids).
- **Not uploaded by default**: `.env*`, `*.pem`, `*.key`, `id_*`, files over 8 MiB, symbolic links,
  submodules and Git LFS files. The first four can be uploaded one by one with **Upload anyway…**.
- A computer that received the relay key (**Use the same relay on this PC**) can also register sync devices;
  the advice for revoking it (change `RELAY_KEY`) is the same.

## Copies and the vault (relay 1.3)

With **Keep a copy of every project** and relay 1.3, your computers keep some data on the relay so your
other devices can use it while one computer is off: the list of each computer's projects and the last
output of its terminals (the vault), and, through auto-sync, your changes and unsaved editors (Upload/Get).

- All of it is encrypted on your computer with the sync key, like Upload/Get. Vault records are replaced
  in place; the relay keeps the current version and the 9 before it, and cannot read them. It sees how
  many records there are, their size, when and from which computer they change, and which computers are online.
- **Terminal output can hold secrets** (tokens, `.env` contents). Only computers (and browsers you set up)
  with your sync code can read it. `"terminalHistoryOnDisk": false` in `config.json` keeps it off the relay and off the disk.
- **A computer that keeps copies holds all your projects.** If one is lost: revoke it (Welcome › Devices),
  remove it under Welcome › Upload/Get › Sync devices, choose **Rotate sync key…**, and revoke the GitHub
  token it used.
- Phones and browsers get the sync key only when you type it there. When the PC is off, the website reads
  the copies through another computer of yours that is online, or, in a browser you set up, opens the server
  copy itself (below).

## The server copy in a browser (TermPocket 2.3, relay 1.4)

With **Server copy** turned on (Welcome › Server copy on a computer; off by default) and relay 1.4, your
computers keep an encrypted copy of their projects on the relay. A browser that you set up can open that copy
and edit it while all your computers are off; the edits reach your computers when they are on again.

- **Setting up a browser needs a computer that is on.** You type the sync code in the website's Server copy
  panel (a password field with a Show button; nothing is sent while you type). The computer sends a one-time
  nonce; the browser answers with a proof made from the sync key (an HMAC of the nonce and the browser's id).
  Only the computer checks it, and only then does it create the browser's device on the relay. **The sync code
  and the key never leave the browser:** it sends only HMAC tags, ciphertext and the key id, by `fetch` to the
  same server's `/sync/v1`.
- **What the browser keeps**, in one IndexedDB database `termpocket-vault` (and the local storage flag
  `termpocket.vault`): the sync key as two non-extractable WebCrypto keys (the page can use them but cannot
  read their bytes), the browser's sync credential, the encrypted refs and objects it fetched, and **in plain
  text** the files it opened, your edits and unsaved editors. Anyone who can use that browser profile can read
  them and use the key.
- **What it protects: the stored copy.** The copy is kept encrypted on your server with the sync key, in the
  same AES-256-GCM format as Upload/Get (each body is bound to its tag, each object to its id); the browser
  checks every piece before it uses it. A browser device has fewer rights than a computer: it cannot list or
  remove other devices, change the computers' data, or write pin sets, and its storage and daily uploads are
  limited.
- **What it cannot protect: the website's own code.** The relay serves the website. A relay that was changed
  (or the server it runs on, or whoever controls its address) can send code that reads the sync code as you
  type it, or everything this browser opens. There is no extra check of the website's code in 2.3. Set up the
  server copy only on a relay you run and keep up to date.
- **What the relay sees**, beyond what it sees for Upload/Get: which objects and records a browser reads or
  writes while your computers are off, their sizes and times, and how many browsers are set up.
- **A lost or stolen browser (or the computer it ran on):** on a computer that is on, Welcome › Server copy ›
  **Remove** that browser (its credential stops working at once), then Welcome › Upload/Get › **Rotate sync
  key…**, because the browser held the key. Edits it had not sent yet are lost.
- **Shared or borrowed computers:** don't set up the server copy in a browser other people use. **Forget the
  server copy on this browser** (in the panel) deletes the key, the credential and every file from that
  browser and removes its device from the relay; it warns first when edits made there have not reached a
  computer yet.
- **iPhone and iPad:** Safari deletes a website's data after 7 days without a visit, unless TermPocket is added
  to the Home Screen; the panel says so. Edits not sent yet would be lost with it.

## Terminals and Claude conversations on your server (TermPocket 2.4)

With **Keep working when a computer is off** (Welcome, relay 1.3 or newer), your computers keep the output of their
terminals and the Claude conversations running in them on your relay, so another computer of yours can continue a
conversation while the first one is off.

- **Only after you agree, and only from the computer itself.** Terminal output and conversations are uploaded only
  after you choose **Turn on** when you set it up on that computer; **Files only** keeps them off. The consent, the
  terminal and Claude switches, the speed caps and the Claude launch command (`claudeLaunch`) can be set only in a
  window on that computer. A phone, another computer or a remote window can at most turn handoff off, or on again
  after you agreed.
- **What is sealed:** the transcripts (Claude's `.jsonl` files and their session folders), the terminal output and
  the conversation records are encrypted with the sync key like every vault record, each bound to its tag or object
  id. A transcript holds everything you and Claude wrote and read in that conversation: file contents, command
  output, possibly secrets. Only your computers (and browsers you set up) with the sync code can read it.
- **One computer writes a conversation at a time.** Its record names the computer that holds it; only that computer
  uploads it, and every write is a compare-and-set, so two computers never both continue it unknowingly. When you
  continue on another computer, that one takes the conversation and the first stops uploading it. A Claude you start
  by hand while another computer holds the conversation is not uploaded.
- **What a changed relay can do:** withhold or delete records (a conversation cannot be continued), or replay an old
  one. It cannot read or change their contents. An incoming transcript never overwrites a longer local one that does
  not continue what this computer uploaded last: the incoming one is kept as a copy beside it, so a replay can at worst
  leave two versions, both kept. On relay 1.4 and newer a conversation record counts only when the computer that holds
  it wrote it (or the computer it was just handed back from); any other is shown read-only, with no Continue and no
  Take back. A terminal copy likewise must come from that computer's own device, else it says "Not from
  WINDOWS-PC's TermPocket" and cannot be continued. Relay 1.3 does not record which device wrote a record, so this
  check needs relay 1.4 or newer.
- **What the relay sees** (and whoever runs it or breaks into it): which conversations and terminals are active, how
  large they are, when they change and which computer holds them. It sees repeats of identical pieces, never their
  contents.
- **Nothing from another computer runs by itself.** Restored terminal output (at most 1 MiB) is cleaned before it is
  shown: control strings other than titles and links, and terminal queries, are removed, so it cannot answer the
  terminal or write your clipboard. Claude is started only with this computer's own launch command (letters, digits,
  `.`, `_`, `-`); the other computer's resume flags are filtered (no `--mcp-config`, no `--plugin-dir`, `--add-dir`
  only for a folder that maps here), and the flags kept, such as `--dangerously-skip-permissions`, are shown in the
  tab before Enter. No environment values (secrets) travel; a Claude settings folder is used only inside your home
  folder.
- **Local only:** the download proxy for git listens on 127.0.0.1 and connects only to port 443. The check whether
  Claude already runs a conversation reads only the session id and process id of `<settings folder>/sessions/*.json`.
- **Where to run the relay:** on a host that only you use, kept up to date. Whoever controls the host sees the
  metadata above and could change the relay. On a shared host, keep **Server copy** off: the relay serves the
  website, and a changed website could read the sync code as you type it (see
  [The server copy in a browser](#the-server-copy-in-a-browser-termpocket-23-relay-14)).

## New repositories and GitHub

**New Repository** creates a folder and its first commit on the PC (`git.createRepo`); **Publish to GitHub**
creates the repository on your GitHub account and pushes it (`git.github.publish`). The PC's own GitHub
sign-in is used: GitHub CLI (`gh auth login`, its token stays in gh's own store) or, without it, a token you
add once (**Add GitHub Token…**). That token is checked with GitHub, then kept in the PC's keychain and in the
memory of the file services; it is read from the keychain on the first GitHub action, never at start. It is
sent to GitHub over HTTPS only: to `api.github.com` in curl's standard input (`curl -q -K -`, never its
arguments), and for one `git push` in git's environment (`http.https://github.com/.extraheader`, with credential
helpers and askpass programs off, so nothing stores or prompts for it; a hook of that push, such as Git LFS's
`pre-push`, runs with the same environment). It is never written to `.git/config`, a log, a result or an
error text (git's and curl's messages are redacted). `origin` is GitHub's plain `https://github.com/<owner>/<repo>.git`
URL; an existing `origin` that is not on your account is never pushed to, nor, when you publish as private,
one that is public on GitHub. **Remove GitHub Token** deletes it
from the keychain. Any paired device can start these actions (it already has full shells on the PC), but none
can read the token.

## What an attacker with the token can do

Assume someone has a device token (or the master token while legacy pairing is on) **and** can reach the agent (they are on your tailnet, on your relay, or on
your LAN when you bound to `0.0.0.0`). They can, as your Windows account:

- open terminals and run any program — so read, change or delete anything your account can, and install
  software that runs as you;
- read and edit files through the editor (with or without VS Code), run VS Code commands, commit with your
  Git identity;
- watch your screen, move the mouse, type, read and set the clipboard;
- list and kill processes, lock, sign out, sleep, hibernate, restart or shut down the PC.

They **cannot**, through TermPocket alone: act as administrator (Windows blocks input into elevated apps
from a non-elevated agent, and UAC prompts on the secure desktop can't be captured or clicked), read
`/pair` or the dashboard, or join your tailnet. A screen or a terminal they open is visible in the
dashboard and the tray shows new devices — but don't count on noticing in time.

So: **the token is as sensitive as your Windows password while you are logged in.**

## What is out of scope

- Malware already running as your Windows user: it can read `config.json` like any of your files.
  TermPocket does not try to protect you from yourself.
- Other administrators on the PC.
- A compromised phone or browser that holds the token.
- A relay server you don't control: it can read the traffic it carries. Use Tailscale, or your own server.
  That includes **file contents and git data**: when you edit a folder through the relay, the files you open,
  save and compare cross it readable by whoever runs it (the relay only forwards; this version adds no
  end-to-end encryption on top). [Upload/Get](#uploadget) is different: it stores only what your computer
  encrypted.
- Physical access to an unlocked PC.

## Do and don't

- ✅ Use **Tailscale** with `tailscale serve`. Keep `"host": "127.0.0.1"`.
- ✅ Treat pairing codes, the pairing link and its QR code like a password; don't post screenshots of them.
- ✅ Press **Deny** when the PC asks about a device you are not pairing right now.
- ✅ Once every device is paired with a code, turn **legacy pairing** off (Welcome › Devices).
- ✅ Keep Windows (or macOS), VS Code, Tailscale and TermPocket updated, and Node.js wherever you run the
  standalone agent or the relay (the desktop app needs no Node.js).
- ✅ Watch the tray icon's **new device** and **failed pairing** notifications.
- ✅ Turn Remote Desktop clipboard sync off if your laptop's clipboard holds secrets — and remember that
  Remote Desktop sends everything you type, passwords included, to the PC.
- ❌ **Never port-forward 8765** (or any port) to the agent on your router.
- ❌ Never use `tailscale funnel` for the agent — it publishes it to the whole internet.
- ❌ Don't set `"host": "0.0.0.0"` on untrusted networks (cafés, hotels, work): that exposes the agent over
  plain HTTP to everyone on that network.
- ❌ Don't put the agent behind your own public reverse proxy. If you use another name on a trusted
  network, add it to `allowedHosts`, and make sure the proxy keeps the original `Host` (or sends
  `X-Forwarded-Host`).

## Turn off legacy pairing / revoke a device

- **One device:** Welcome › **Devices** › **Revoke** next to it (or **Forget this PC** on that device, which
  revokes itself). Its connections close at once and its token stops working. If it had your relay key, also
  change `RELAY_KEY` ([relay.md](relay.md#security-notes)).
- **Every device paired the old way:** Welcome › **Devices** › turn **Legacy pairing** off. Master-token
  connections from other devices are closed and refused; this PC and devices paired with a code keep working.
  Turn it back on at any time.
- **Everything at once:** revoke every device, then rotate the master token (below).

### Rotate the token (revoke every phone)

The master token still opens TermPocket on this PC itself and, while legacy pairing is on, everywhere.

1. Open `%APPDATA%\TermPocket\config.json` and delete the `"token"` line (keep the JSON valid).
2. Restart TermPocket (the desktop app: tray → **Quit**, then start it again; the standalone agent: tray icon
   → **Restart agent**, or `scripts\start-agent.cmd`). It writes a new random token. Terminals keep running
   in the terminal host.
3. VS Code windows reconnect by themselves — the extension re-reads `config.json`.
4. Pair your phones and laptops again from `http://127.0.0.1:8765/pair`. Every pairing that used the old
   master token is dead; devices paired with a code have their own tokens (revoke those on the Devices card).

Menu → **Forget this device** in the app removes the token from that one browser (a device paired with a
code also revokes itself on the PC when the PC is reachable); it does not change the master token.

To rotate the relay key, see [relay.md](relay.md#security-notes).

## If a phone is lost or stolen

1. Welcome › **Devices** › **Revoke** that phone. If it was paired the old way (master token), turn legacy
   pairing off or [rotate the token](#rotate-the-token-revoke-every-phone).
2. Remove the device from your tailnet in the [Tailscale admin console](https://login.tailscale.com/admin/machines).
3. If you use the relay and the phone could have seen `relay.json`'s key (it can't, normally — phones never
   get it), rotate the relay key too.
4. If a browser on it had the [server copy](#the-server-copy-in-a-browser-termpocket-23-relay-14) set up:
   Welcome › Server copy › **Remove** that browser, then Welcome › Upload/Get › **Rotate sync key…**.
5. Look at the dashboard's security card and the log (the desktop app: `engine.log` in
   `%LOCALAPPDATA%\TermPocketData\logs\`; the standalone agent: `%APPDATA%\TermPocket\agent.log`) for
   connections you don't recognise.
