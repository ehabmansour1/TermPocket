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
| **Services secret** (desktop app; 32 random bytes, base64url) | In the app's memory only; handed to the engine on its stdin; new on every start; never on disk or in the environment | Talking to the app's file services (folders, files, git, unsaved buffers) on their pipe |
| **Sync key** (Upload/Get; 128 random bits, shown as a 28-character **sync code**) | The OS keychain of each of your computers (Windows Credential Manager, macOS login keychain) and the memory of the app's file services; you type it on your other computers. Never sent over the network, never given to the engine, a phone or the relay, never in a log or a plain file | Reading your uploads — together with a copy of the relay's Upload/Get data |
| **Relay sync credential** (`s_…` id and secret, one per computer) | `%APPDATA%\TermPocket\sync.json` (mode 0600) on that computer, used only by the engine; on the relay only a hash | Storing and fetching **encrypted** objects and records on your relay as that computer, until it is removed — not reading them (that needs the sync key) |
| **GitHub token** (optional; only when GitHub CLI is not signed in) | The OS keychain of the PC (Windows Credential Manager, macOS login keychain; user `github:token`) and the memory of the app's file services. Never returned by any method, never in a log, an error text, a command line, a file or `.git/config` | Creating repositories on your GitHub account and pushing to them (and whatever else that token's scopes allow on GitHub) |

## The pieces and who can talk to them

```
  your phone ──(Tailscale: WireGuard + HTTPS from tailscale serve)──► 127.0.0.1:8765  agent
  your phone ──(HTTPS to your relay)──► relay ◄──(outbound wss + relay key)── agent
  VS Code extension ──ws://127.0.0.1:8765/vscode (HMAC challenge-response)──► agent
  engine ⇄ \\.\pipe\termpocket-svc-<h> (HMAC challenge-response) ⇄ desktop app's services (files, terminals)
  app services ──\\.\pipe\termpocket-ptyd-… (HMAC challenge-response)──► termpocket-ptyd (terminal host)
  tray monitor / dashboard ──http://127.0.0.1:8765/status, /monitor (loopback only)──► agent
```

- The agent **binds to `127.0.0.1`** by default. Nothing outside the PC can connect to it directly.
- **Tailscale** (`tailscale serve`, not `funnel`) proxies `https://<pc>.<tailnet>.ts.net` to it for
  devices on your tailnet only. Traffic between your devices is end-to-end encrypted by WireGuard.
- The optional **relay** is reached by an outbound connection from the agent; see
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
  As a safety net, log lines are **redacted** both for the dashboard and on the engine's stderr (which the
  desktop app copies into `engine.log`): the token, device tokens, pairing codes, the relay key, `#token=` and
  `#pair=` links, `?token=` / `?key=` values, `Bearer` values, relay sync credentials (`TP-Sync` values), sync
  codes after `sync code` / `#sk=`, and JSON `token` / `key` / `secret` fields become `[redacted]`. The logs name devices and routes, never their tokens.
- The tray monitor never reads the token or the relay key.

### Terminal host pipe

Terminals run in a separate process of the desktop app, **termpocket-ptyd** (or, when it cannot start, the Node
fallback host), reached over a pipe. Only the app's services connect to it; the engine never does (it forwards
`pty.*` over the services pipe).

- **Names and secret.** ptyd listens on `\\.\pipe\termpocket-ptyd-<version>-<hash of your user name and data
  folder>-<random>` (macOS: a socket in `~/Library/Application Support/TermPocket/data/ptyd/`, mode 0600) and
  writes its pipe name and a new random secret to its info file (`ptyd-<version>.json`), which only your account
  can read. For older installs it also answers on the Node host's pipe name
  (`\\.\pipe\termpocket-ptyhost-<hash of your user name and config folder>`) and writes `ptyhost.json`.
- **Local only, per user.** Every pipe gets an ACL for your account and SYSTEM only
  (`D:P(A;;GA;;;<your SID>)(A;;GA;;;SY)`), rejects remote clients and is created as the first instance of its
  name. The same applies to the services pipe.
- **Mutual proof, host first.** Client and host prove to each other that they know the secret (HMAC-SHA256
  challenge-response with labels of their own); the client checks the host's proof first, so an impostor on the
  pipe learns nothing. Before authentication a connection may send at most 4 KiB and must finish within 5 s.
- **A clean environment for your shells.** ptyd builds each shell's environment from your account's own
  (`CreateEnvironmentBlock` on Windows) and removes every `TERMPOCKET_*` variable, so no secret of the app,
  the engine or the services reaches a terminal.
- **Only shells come back after a reboot.** A terminal restored after a restart runs its shell (and, for a
  Claude Code tab, `claude --resume` with that conversation); a command a terminal was started with (a
  script, `ssh`, `npm run …`) is never run again by itself.
- **History on disk.** Terminal output is kept in `TermPocketData\sessions` (compressed, at most 16 MiB per
  terminal and 1 GiB in total), readable only by you. Set `"terminalHistoryOnDisk": false` in `config.json` to
  keep only each terminal's shell, folder and Claude conversation on disk.

### Services pipe (desktop app)

In the desktop app, folders, files, git, editor state and unsaved buffers are served by the app itself (its
"file services"); the engine (the agent inside the app) forwards those requests to it over a local pipe:
`\\.\pipe\termpocket-svc-<hash of your user name and config folder>` on Windows, a socket
`tp-svc-<hash>.sock` in your per-user `TMPDIR` on macOS.

- **Local only.** The Windows pipe rejects remote clients and is created as the first instance of its name
  (if something else already holds the name, the app does not start its services rather than share it).
  The macOS socket is created with mode `0600` inside the per-user temporary folder.
- **A secret that never touches the disk.** The app makes a new random secret on every start, keeps it in
  memory and hands it to the engine as one line on the engine's stdin. It is never put in an environment
  variable (every terminal would inherit it), a file or a log line.
- **Mutual proof, host first.** Engine and app prove to each other that they know the secret (HMAC-SHA256
  challenge-response with labels of their own, as for the terminal host). The engine checks the app's
  proof first and never sends its own to a process that failed it; after a wrong proof it stops trying.
- **Before authentication** a connection may send at most 4 KiB per line and must finish within 5 seconds;
  anything else is dropped without a reply.
- **Paths are confined to the open folder.** Every file path is checked against the workspace's root
  folders: `..` is refused, and writing, renaming or deleting is also checked after resolving symbolic links
  (reading through a link that points elsewhere still works). The workspace id is validated before it is
  used in any path. Deleting goes to the Recycle Bin / Trash unless the client asks for a permanent delete.
- **Git runs as the git program** with an argument list (no shell) and paths after `--`; the status checks
  that run on their own turn off repository-configured helpers such as `core.fsmonitor`.

### The relay key

The relay requires `Authorization: Bearer <RELAY_KEY>` (≥ 32 characters, compared in constant time) for the
PC's sockets, with 10 failures per address per 10 minutes. Phones don't need the relay key — they still log
in to the agent with their own token, end to end. Details: [relay.md](relay.md#security-notes) and
[Several PCs on one relay](#several-pcs-on-one-relay).

**In the desktop app (from M6)** the app's own process (the "door", Rust) runs the relay client and the
Upload/Get transport; the bundled engine then never reads the relay key or `sync.json` and never connects to
the relay. The app's HTTPS and WSS use rustls (no OpenSSL, no second TLS library) with the public web roots;
proxy environment variables are ignored, and the relay key is sent only to `relay.json`'s own origin. The app
removes the relay key, the sync credential, the services secret and the tokens from every log line it writes
or passes to the dashboard.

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
  or remove itself and the computers it set up. The engine sends only `/sync/v1` requests from a fixed list
  and adds the credential itself; the file services never see it or the relay key, and the engine never sees
  the sync key or your files' contents. **The split stays when the app runs the transport (M6):** the app's
  door holds the relay key and `sync.json` (same format, same `0600` / user-only permissions, the same list of
  allowed requests), the file services still hold only the sync key and the files, and the two keep apart
  inside the one process: neither part hands its secret to the other.
- **Removing a computer** (Welcome › Upload/Get › Sync devices) revokes its relay credential at once. If it
  could have kept the sync code, also **Rotate sync key…**: it makes a new key, wipes the relay's Upload/Get
  data, and every other computer asks for the new sync code.
- **Phones never get the sync key** and show no Upload/Get. A phone can still ask a PC to upload (with that
  PC's key) or receive an encrypted export, but cannot read it.
- **Get never overwrites a local change** without you choosing; every Get is backed up and logged in the
  repository's `.git/termpocket/` and can be undone. Incoming paths are checked like any write from a client
  (no `..`, no `.git`, no symbolic links on the way), and objects are verified (authenticated decryption,
  size and decompression caps, git object ids).
- **Not uploaded by default**: `.env*`, `*.pem`, `*.key`, `id_*`, files over 8 MiB, symbolic links,
  submodules and Git LFS files. The first four can be uploaded one by one with **Upload anyway…**.
- A computer that received the relay key (**Use the same relay on this PC**) can also register sync devices;
  the advice for revoking it (change `RELAY_KEY`) is the same.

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
- ✅ Keep Windows, Node.js, VS Code, Tailscale and TermPocket updated.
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
2. Restart the agent (tray icon → **Restart agent**, or `scripts\start-agent.cmd`). It writes a new random
   token. Terminals keep running in the terminal host.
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
4. Look at the dashboard's security card and `%APPDATA%\TermPocket\agent.log` for connections you don't
   recognise.
