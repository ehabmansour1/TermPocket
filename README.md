<div align="center">

<img src="docs/images/logo.svg" alt="TermPocket logo" width="96" height="96">

# TermPocket — a light VS Code-like editor with terminals that never die, and your PC on your phone

**A free, open-source code editor for Windows and macOS with durable terminals, Git Source Control and a
commit Graph, plus phone access to the same terminals, files and Claude Code sessions — from anywhere.**
No cloud account, no port forwarding: your phone reaches your PC through your own relay or Tailscale.

[![Latest release](https://img.shields.io/github/v/release/ehabmansour1/TermPocket?label=download&color=0067D6&display_name=release)](https://github.com/ehabmansour1/TermPocket/releases/latest)
[![Downloads](https://img.shields.io/github/downloads/ehabmansour1/TermPocket/total?color=00BCD4)](https://github.com/ehabmansour1/TermPocket/releases)
[![Windows 10 | 11](https://img.shields.io/badge/Windows-10%20%7C%2011-0078D4?logo=windows)](#install)
[![macOS](https://img.shields.io/badge/macOS-Apple%20Silicon%20%7C%20Intel-000000?logo=apple)](#install)
[![Android PWA](https://img.shields.io/badge/Android-PWA-3DDC84?logo=android&logoColor=white)](#connect-your-phone)
[![License: MIT](https://img.shields.io/github/license/ehabmansour1/TermPocket)](LICENSE)
[![Build](https://img.shields.io/github/actions/workflow/status/ehabmansour1/TermPocket/desktop.yml?branch=main&label=build)](https://github.com/ehabmansour1/TermPocket/actions)

### Download

[![Download for Windows (x64 .exe)](https://img.shields.io/badge/Windows-x64%20.exe-0078D4?style=for-the-badge&logo=windows&logoColor=white)](https://github.com/ehabmansour1/TermPocket/releases/latest)
[![Download for macOS Apple Silicon (.dmg)](https://img.shields.io/badge/macOS-Apple%20Silicon%20.dmg-000000?style=for-the-badge&logo=apple&logoColor=white)](https://github.com/ehabmansour1/TermPocket/releases/latest)
[![Download for macOS Intel (.dmg)](https://img.shields.io/badge/macOS-Intel%20.dmg-555555?style=for-the-badge&logo=apple&logoColor=white)](https://github.com/ehabmansour1/TermPocket/releases/latest)

`TermPocket_<version>_x64-setup.exe` · `TermPocket_<version>_aarch64.dmg` (M1 and later) · `TermPocket_<version>_x64.dmg` (Intel)

[Install](#install) · [Features](#features) · [Connect your phone](#connect-your-phone) · [Updating](#updating) · [FAQ](#faq) · [Security](#security) · [Docs](docs/)

![The TermPocket desktop app: Explorer with Git colours, the Monaco editor and a terminal panel running npm test](docs/images/desktop/editor.png)

</div>

## What is TermPocket?

TermPocket is **one product family** for working on your own computers from anywhere:

| Part | What it is |
|---|---|
| **TermPocket desktop app** (Windows, macOS) | A light, VS Code-like editor: Explorer, Monaco editor, Source Control with Graph, Search, Command Palette and a terminal panel. It also runs, in the tray / menu bar, the server your phone and VS Code connect to (built in: no Node.js needed), so your terminals keep running when you close the window or quit the app. |
| **Phone app** (Android, any modern browser) | An installable web app (PWA) served by your own PC. Terminals, files, Claude Code, the PC's screen and system controls on your phone. No app store. |
| **VS Code extension** | Optional. Lets the phone and the desktop app see and drive the VS Code windows already open on your PC, including their terminals. |
| **Self-hosted relay** | Optional. A small Node.js server you run on your own domain (for example `pc.example.com`) so a phone or laptop can reach your PC without Tailscale. |

Start a long Claude Code session, a build or `npm run dev` at your desk. Pick it up on your laptop, on
your phone on the train, or on your Mac at home — the same terminal, still running, with all its output.

## Install

### Windows

1. Download **`TermPocket_<version>_x64-setup.exe`** from the
   [latest release](https://github.com/ehabmansour1/TermPocket/releases/latest) and run it. It installs
   for your user only (no admin rights) and uses WebView2, which Windows 10 and 11 already have.
2. **The first time:** the installer is not signed, so Windows SmartScreen says *"Windows protected your
   PC"*. Click **More info**, then **Run anyway**. If your browser says the file *"isn't commonly
   downloaded"*, choose **Keep** (Edge: **⋯ › Keep › Show more › Keep anyway**).
3. TermPocket starts in the tray and opens its Welcome page. It starts again at every sign-in
   (*Start at login* in the tray menu).

Moving from the old 1.x agent (the PowerShell install)? Just install the app: it finds the old install and
offers **Move** on its Welcome page. Your pairing, phones and running terminals stay. See
[Moving from 1.x](#moving-from-1x-to-the-desktop-app).

### macOS

1. Download the disk image for your Mac: **`..._aarch64.dmg`** for Apple Silicon (M1 and later) or
   **`..._x64.dmg`** for Intel.
2. Open it and drag **TermPocket** to **Applications**.
3. **The first time you open it**, macOS says *"Apple could not verify “TermPocket” is free of malware…"*
   (the app is not notarized by Apple). Click **Done**, not *Move to Trash*. Then open **System Settings →
   Privacy & Security**, scroll down to *"TermPocket" was blocked…*, and click **Open Anyway** (macOS asks
   for your password). You do this only once. (macOS 14 and older: right-click the app → **Open** →
   **Open**.) Or run this once in Terminal (it also fixes *"TermPocket is damaged and can't be opened"*):

   ```sh
   xattr -cr /Applications/TermPocket.app
   ```

4. macOS may ask to read saved tokens from the keychain, and for folder access (Documents, Desktop). Click
   **Always Allow** / **Allow**. It can ask again after an update.

### Requirements

| | |
|---|---|
| Desktop app | Windows 10 or 11 (x64), or macOS 11 or newer on Apple Silicon or Intel |
| Phone | Android with Chrome (other modern mobile browsers work in the browser; installing as an app is tested with Chrome) |
| Laptop browser | Chrome or Edge on any OS |
| Network | Your own [self-hosted relay](docs/relay.md) or [Tailscale](https://tailscale.com/download) (free for personal use) · Upload / Get and auto-sync need your own relay; working when the PC is off needs relay 1.3; editing when both computers are off needs relay 1.4 |
| VS Code | Only for the optional extension: VS Code 1.93 or newer |
| Git | For Source Control, Clone and New Repository |

## Features

### A light VS Code-like editor

- **Explorer, editor and tabs** that look and work like VS Code (Dark Modern theme). The editor is
  **Monaco**, VS Code's own editor: syntax colours, minimap, find and replace, multi-cursor, go to line.
- **Quick Open** (Ctrl+P / ⌘P), **Command Palette** (Ctrl+Shift+P / ⇧⌘P), Search, breadcrumbs and a
  status bar with branch, Ln / Col, encoding and line endings.
- **New Repository…**: make a folder, `git init`, a README and .gitignore, the first commit, and if you like
  a private or public GitHub repository, in one step. **Clone Repository…** too.
- **macOS feels native**: ⌘ shortcuts, Menlo 12 in the editor and terminals, the system font in the interface.

### Terminals that never die

![TermPocket terminal panel: Arabic text printed by bash with right-to-left rows, next to the same file in the editor](docs/images/desktop/terminal-arabic.png)

- Terminals run in a separate **terminal host**, not in the window. Closing the window, switching folders,
  quitting the app or updating it never ends them. Reopen TermPocket and they are still there, still running.
- **After a PC restart** your terminals come back by themselves, each in its last folder, with the old
  output above the line *Ended by restart*.
- **Claude Code auto-resume:** a terminal that was running Claude Code types `claude --resume <id>` after a
  restart, in the same folder, so the conversation goes on. **New Claude Terminal** starts one for you.
  Prefer to start them yourself? Choose **After a Restart: Ask First**.
- **All the PC's shells:** PowerShell, PowerShell 7, Command Prompt, **Git Bash** and WSL on Windows; zsh,
  bash and fish on a Mac. Choose the default with *Set Default Shell...*.
- **Arabic and right-to-left text** (Arabic, Persian, Hebrew) is shown in the right order and joined in
  terminals, including Claude Code's output. Copied text is exactly what the program printed.
- **One size per terminal, every screen fits it**: the PC sets the size, other screens scale the whole
  terminal to fit, with zoom and **Fit Terminal to This Window**.

### Source Control with Graph

![TermPocket Source Control: staged, modified and untracked changes, the Graph with a merged branch and Incoming / Outgoing Changes, and a diff](docs/images/desktop/source-control.png)

- **Changes** and **Staged Changes** with VS Code's M / A / D / U / R letters; diff against the index or
  HEAD; stage, unstage, discard and commit with **Ctrl+Enter**.
- A **Graph** like VS Code's Source Control Graph: lanes, merges, branch and tag labels, **Incoming
  Changes** and **Outgoing Changes** rows. Expand a commit to see its files and open each diff.
- **Publish to GitHub…** for a branch that is not on GitHub yet.

### A window for every folder, on every PC

![The TermPocket switcher (Ctrl+R): this PC's folders, another PC shown as offline, Clone and New Repository](docs/images/desktop/switcher.png)

- Open **several windows**, each with its own folder: **Ctrl+Shift+N** (⇧⌘N on a Mac) opens another one, and
  they all come back the next time. The place chip in the title bar (`OFFICE-PC › my-app`) or **Ctrl+R** / **⌘R** lists this computer's folders, every saved PC's folders
  (an offline PC is greyed), **Add a PC**, **Clone** and **New Repository**.
- An **X** on a folder removes it from the list and ends its terminals. It asks first only if a program
  still runs in one of them.
- Closing or switching a window keeps your work: unsaved editors are backed up, terminals keep running, and each folder's tabs
  and layout come back.
- Open a folder of **another PC** (paired with a code) and edit, commit and use its terminals as if you sat
  at it.

### Continue on this Mac, with auto-sync

From a window that shows a folder of another PC, **Continue on This Mac** (or *This PC* on Windows) clones
the repository on this computer, copies the other PC's uncommitted work, links the two folders and switches
to the local copy. While they are linked, **auto-sync** sends what you save back and forth by itself. It
pauses on conflicts, unsaved files or a different branch, and tells you why in the status bar.
*Continue on OFFICE-PC* goes back. **Upload / Get** moves uncommitted changes by hand, end-to-end
encrypted through your own relay. Details: [user guide](docs/user-guide.md#continue-on-this-mac).

### The same work on every screen, even when the PC is off

- **New in 2.4: turn one computer off and keep working on the other.** After a one-time setup (Welcome ›
  *Keep working when a computer is off*), your PC and your Mac keep their projects and worktrees, their
  terminals with the output and their Claude conversations on your relay, end-to-end encrypted. Press
  Enter on a terminal of the computer that is off to continue it, and a Claude conversation resumes
  where it was; **Take back** brings it home later. Both computers need 2.4. Details:
  [user guide](docs/user-guide.md#keep-working-when-a-computer-is-off).
- **Mirror:** the PC app, the Mac app and the website (the phone and browser app) show the same folder
  and the same open files. Open a folder or a file on one, and the others follow. They never jump while
  you type, and each keeps its own layout.
- **Your Mac keeps a copy of every project.** Turn on Welcome › PCs › **Keep a copy of every project**:
  the two computers clone each other's projects and keep them in step, new projects too, unsaved
  editors included.
- **When the PC is off**, a window on its folder moves to the copy on your Mac after 30 seconds, and
  offers to go back when the PC is on again. The PC's terminals still show their last output (read only).
- **The website too:** when the PC is off, it offers to use your Mac and opens the Mac's copy of the folder.
- The copies and working when the PC is off need your own relay at **version 1.3**
  ([update guide](docs/relay.md#updating-to-relay-13-the-vault)) and the same sync code on both
  computers. Details: [user guide](docs/user-guide.md#mirror-and-working-when-the-pc-is-off).
- **Both computers off? The server copy.** Turn on Welcome › **Server copy for the website** on a
  computer, then on the website choose Menu › Computers › **Set up this browser for when your computers
  are off…** and type your sync code there once. When every computer is off, the website opens an
  end-to-end encrypted copy of your projects kept on your relay, and you can edit files (Git is read only
  there). Your PC or Mac applies the changes when it turns on and never overwrites your work: a conflict
  is saved next to the file, for example `app (website 2026-12-25 1402).js`. It needs relay
  **1.4** ([update guide](docs/relay.md#updating-to-relay-14-browsers)) and, for now, a tablet or computer
  browser. Details: [user guide](docs/user-guide.md#when-both-computers-are-off-the-server-copy).

### Welcome page and in-app updates

![The TermPocket Welcome page: Start, Continue, Recent folders and This PC with phone access through the relay and Tailscale](docs/images/desktop/welcome.png)

The Welcome page shows **Start** (Open Folder, Clone, New Repository, New Terminal), **Continue** where you
left off, **Recent** folders and **This PC**: phone access through your relay and Tailscale, **Pair a
device…**, **Devices**, and **Check for updates automatically**. See [Updating](#updating).

### On your phone

<p align="center">
  <img src="docs/images/phone/terminals.png" alt="TermPocket on an Android phone: the Terminals list of a PC" width="260">
  &nbsp;
  <img src="docs/images/phone/terminal.png" alt="A Claude Code session live in a terminal on an Android phone, with the extra-keys row" width="260">
  &nbsp;
  <img src="docs/images/phone/pairing.png" alt="The TermPocket phone pairing screen: type a pairing code or open a link" width="260">
</p>

- **Real terminals on your phone**: the same terminals as on your PC, with an extra-keys row (Esc, Tab,
  sticky Ctrl / Alt, arrows, PgUp / PgDn), a command box and font size. Run **Claude Code**, vim, htop or
  `npm run dev` from Android. A locked phone or a lost signal never ends them.
- **Code**: browse, search, edit and save files of the PC's folders and of its open VS Code windows; see
  Problems; run commands. It opens the same folder and files as the PC app.
- **Screen and Remote Desktop** (Windows PCs): a live view of any monitor with touch or trackpad control,
  and a full-screen Remote Desktop mode with keyboard lock on a laptop.
- **System** (Windows PCs): CPU, memory, battery, processes with kill, lock / sleep / restart / shut down,
  clipboard both ways.

<p align="center">
  <img src="docs/images/phone-code.png" alt="TermPocket Code tab on a phone: the file browser of a folder" width="260">
  &nbsp;
  <img src="docs/images/phone-screen.png" alt="The Windows desktop streamed to an Android phone with touch mouse control" width="260">
  &nbsp;
  <img src="docs/images/phone-system.png" alt="TermPocket System tab: CPU, memory, battery, processes and power buttons" width="260">
</p>

### VS Code extension (optional)

Already work in VS Code? Install the **TermPocket** extension (`ehabmansour1.termpocket`; the `.vsix` is in
the [1.0.0 release](https://github.com/ehabmansour1/TermPocket/releases/tag/v1.0.0) and works with the 2.0
app: `code --install-extension termpocket-1.0.0.vsix`) and every open VS Code window shows up on your phone
and in a laptop browser: files and
unsaved editors, Problems (phone only), Source Control, the Command Palette, and VS Code's own terminals — a **Live**
view exactly as VS Code draws them, and **mirrored** terminals that are one shell in VS Code and on the
phone. On a Mac, set `termpocket.configPath` to `~/Library/Application Support/TermPocket` in VS Code's
User settings. More: [vscode-extension/README.md](vscode-extension/README.md).

![The TermPocket workbench in a laptop browser, driving a VS Code window on the PC](docs/images/laptop-workbench.png)

Full details of every feature: **[docs/user-guide.md](docs/user-guide.md)**.

## Connect your phone

The server inside the app listens on `127.0.0.1:8765` only, so nothing on your PC is reachable until you
choose how your phone gets there. **Never port-forward 8765 on your router.**

**Pairing:** on the PC choose **Pair a device…** (tray, or Welcome › This PC). It shows a one-time code
like `7KQ2M-X9PDA` and a QR code. Scan it with the phone (or type the code in the phone's pairing screen),
then press **Allow** on the PC. Nothing gets in without your Allow. Each device gets its own token, and you
can rename, disconnect or revoke it in **Welcome › Devices**. Then install the app: Chrome menu (⋮) →
**Add to Home screen** / **Install app**.

To use **another computer** with the desktop app, choose Welcome › PCs › **Add a PC**, type your relay's
address (for example `pc.example.com`) or the PC's Tailscale name, and the code.

Tailscale is the easiest way for a phone. **Upload / Get, auto-sync and working when the PC is off need
your own relay**, because they keep their encrypted data there. You can use both.

### Option A — Tailscale (recommended)

[Tailscale](https://tailscale.com) is a free private network (WireGuard) between your own devices.

1. Install Tailscale on the PC and on the phone, and sign in with the **same account** on both.
2. In the [Tailscale admin console → DNS](https://login.tailscale.com/admin/dns), turn on **MagicDNS** and
   **HTTPS Certificates**.
3. On the PC run `tailscale serve --bg 8765`. The PC is now `https://<pc-name>.<tailnet>.ts.net` for
   **your devices only** (it is `serve`, not `funnel`). Quit TermPocket from the tray (**Quit (terminals
   keep running)**) and start it again; its pairing QR code now uses that address.

### Option B — your own relay (self-hosted)

For a phone or laptop that can't run Tailscale (a work laptop, a locked-down network), run the small relay
in `relay/` on **your own server and domain**, for example `https://pc.example.com`. The PC keeps an
**outbound** connection to it, so it still needs no open port, and the pairing token still protects every
connection. One relay can serve several PCs, and it also stores your encrypted Upload / Get changes and,
from relay 1.3, the encrypted copies that let you work when the PC is off; from relay 1.4, the server copy the website can edit when both computers are off. There is no hosted TermPocket
service.

```json
// relay.json in the TermPocket settings folder (%APPDATA%\TermPocket on Windows, ~/Library/Application Support/TermPocket on a Mac)
{ "url": "wss://pc.example.com", "key": "<the relay's RELAY_KEY>" }
```

Step by step, with Docker, systemd, pm2, Caddy and nginx: **[docs/relay.md](docs/relay.md)**.

Already run a relay? Update it to **relay 1.3** for TermPocket 2.0: the copies of your projects and the
terminals' last output need it. See [Updating to relay 1.3](docs/relay.md#updating-to-relay-13-the-vault).
It is in each release as `termpocket-relay-<version>.tar.gz`.

### LAN only

On a trusted home network you can set `"host": "0.0.0.0"` in `config.json` and open `http://<pc-ip>:8765`.
That is plain HTTP: the app can't be installed and clipboard sync is off. Prefer Tailscale or the relay.

## Updating

TermPocket updates itself, and **an update never ends your terminals**.

- It checks 30 seconds after it starts and then every 6 hours (turn this off with **Check for updates
  automatically** on Welcome › This PC). **Check for Updates…** in the tray or the Command Palette checks
  now.
- A new version downloads in the background. Only packages signed with the project's key are installed.
- When it is ready, the **TermPocket update** window shows what is new: click **Update now** (or later
  **Update to x.y.z…** in the tray or the status bar). TermPocket backs up unsaved editors, installs the
  update (on Windows quietly, with no installer window and no uninstall), starts again and reopens the same
  terminals. It restarts on its own only when you tick **Update by itself from now on**, and then only
  after 2 minutes without a key press, or at the next start.
- With your own relay, desktops get updates from it, and at once
  ([Updates through your server](docs/relay.md#updates-through-your-server-relay-15-termpocket-24)).
- Installing a newer `.exe` by hand over an older one also updates in place. On a Mac, drag the new app to
  Applications and choose **Replace**.

Phones need nothing: the phone app is served by your PC, so it updates with it.

## The old 1.x agent (Windows only)

> **This is the old version.** Before the desktop app, TermPocket was a Node.js agent with a PowerShell
> tray icon and no editor: the [`v1.0.0` release](https://github.com/ehabmansour1/TermPocket/releases/tag/v1.0.0).
> It still works, but it gets none of the 2.0 features. Most people should [install the app](#install).

### Moving from 1.x to the desktop app

Install the desktop app; you don't need to uninstall the old one. On Windows the app finds the 1.x
install and asks **Move TermPocket into this app?** on its Welcome page:

- **Move** turns off the old autostart, stops the old agent and its tray icon, and starts the app's own
  server on the same port. Your pairing, phones, `relay.json` and running terminals stay. Nothing is deleted.
- **Not now** leaves the old agent in charge (the app then works only in part). You can move later.
- For 14 days, **Revert to previous agent** in the tray goes back. After that, and once the old terminals
  have ended, the app deletes the old scheduled tasks and the old install folder
  (`%LOCALAPPDATA%\Programs\TermPocket`, never a git checkout).
- To see what a move would do without changing anything, run this in PowerShell (it writes a report to
  `%LOCALAPPDATA%\TermPocketData\logs\migrate-report.txt`):
  `& "$env:LOCALAPPDATA\TermPocket\TermPocket.exe" migrate --dry-run`
- The VS Code extension keeps working with the app.

Details: [apps/desktop/README.md](apps/desktop/README.md#moving-from-the-old-termpocket-install).

### One-liner (PowerShell)

```powershell
& ([scriptblock]::Create((irm https://github.com/ehabmansour1/TermPocket/releases/download/v1.0.0/install.ps1))) -Version 1.0.0
```

It downloads that release, checks its SHA-256, installs it per user (no admin) with its own portable
Node.js, starts it at logon and opens the pairing page. `-Version 1.0.0` keeps it on the agent release now
that the desktop app is the latest release. Details: [docs/user-guide.md](docs/user-guide.md#autostart).

## How it works

```
 Phone / laptop browser (PWA)            Your relay (pc.example.com) or Tailscale           Your PC (Windows or macOS)
 ┌──────────────────────┐                ┌──────────────────────────┐        ┌───────────────────────────────────────────┐
 │ Terminals · Code ·   │ ── HTTPS/WSS ─►│ relay: only forwards;    │◄─ out ─│ TermPocket app (tray / menu bar)          │
 │ Screen · System      │                │ the PC dials out to it   │        │  ├─ editor window (VS Code-like)          │
 └──────────────────────┘                └──────────────────────────┘        │  ├─ front door (127.0.0.1:8765, Rust)     │
                                                                             │  │   ├─ file and Git services (in-app)    │
 Another computer with the TermPocket app ── same routes ──────────────────► │  │   └─ /vscode ◄─ VS Code extension      │
                                                                             │  └─ terminal host: outlives the app       │
                                                                             └───────────────────────────────────────────┘
```

| Folder | What it is |
|---|---|
| `apps/desktop/` | The desktop app (Tauri): tray, autostart, the editor window, the front door's supervisor and the updater ([README](apps/desktop/README.md)) |
| `agent/` | Test tooling (Node.js): the conformance suite that checks the app's front door, unit tests, the demo desktop and the vendoring of xterm.js / Monaco. The standalone Node agent stays on the `release/1.x` branch |
| `crates/` | Rust: the front door (`tp-door`: the phone app, `/ws`, `/vscode`, pairing, relay, screen, input, system), the file / Git services (`tp-services`) and the terminal host (`termpocket-ptyd`) |
| `web/` | The phone app and the editor's front end: vanilla JS, no build step, no CDN |
| `vscode-extension/` | The optional VS Code extension, one connection per window |
| `relay/` | The optional relay you self-host ([docs/relay.md](docs/relay.md)) |
| `scripts/` | The old 1.x agent's autostart, tray monitor and Tailscale setup |
| `e2e/` | End-to-end tests: the real stack, isolated VS Code, headless Chrome |
| `docs/` | [User guide](docs/user-guide.md) · [Architecture](docs/architecture.md) · [Security](docs/security.md) · [Relay](docs/relay.md) · [FAQ](docs/faq.md) · [Troubleshooting](docs/troubleshooting.md) |
| `PROTOCOL.md` | The wire protocol between all parts |

## Settings

The settings folder is `%APPDATA%\TermPocket` on Windows and `~/Library/Application Support/TermPocket` on
macOS: `config.json` (port, shell, screen defaults), `relay.json` (your relay), `devices.json` (paired
devices; manage them in Welcome › Devices). Data and logs: `%LOCALAPPDATA%\TermPocketData` on Windows. All
keys: [docs/user-guide.md](docs/user-guide.md#configuration) and
[apps/desktop/README.md](apps/desktop/README.md#where-things-live).

## FAQ

**Is TermPocket a VS Code alternative?**
It is a light, VS Code-like editor (Monaco, Explorer, Source Control with Graph, Command Palette) built
around terminals that survive closing, quitting, updating and restarting. It has no extension marketplace.
If you live in VS Code, keep it: the TermPocket extension brings your VS Code windows to your phone.

**How do I use Claude Code from my phone?**
Open a terminal in TermPocket and run `claude` (or choose **New Claude Terminal**). It is a real shell on
your PC, so Claude Code sees your files, Git and tools. Open the same terminal on your phone; it keeps
running when the phone locks, and after a PC restart Claude Code resumes the conversation.

**Does it need port forwarding or a public IP?**
No. With Tailscale the phone reaches the PC over your private tailnet; with the self-hosted relay the PC
connects *out* to your server. Never forward port 8765.

**Is TermPocket safe?**
TermPocket listens on localhost only, every device is paired with a one-time code that you approve on the
PC, every connection needs that device's token, failed attempts are rate-limited, and there is no cloud
service in between. A paired device has full control of the PC, so only pair your own devices. See
[Security](docs/security.md).

**Does it work on macOS, Linux or iPhone?**
The desktop app runs on Windows and macOS. Screen and System control are for Windows PCs. The phone app is
tested on Android (Chrome) and laptop browsers on any OS; iPhone Safari is untested. Linux is not
supported yet.

**Is it an alternative to code-server, VS Code tunnels, Chrome Remote Desktop or Termius?**
It overlaps with each and replaces none exactly: it is a desktop editor whose terminals and folders you can
also use from a phone, plus the PC's screen and system. [Detailed comparison](docs/faq.md#alternatives).

**هل يمكنني استخدام الطرفية (Terminal) و Claude Code من هاتفي؟**
نعم. ثبّت تطبيق TermPocket على Windows أو macOS، ثم اربط الهاتف برمز الاقتران عبر الـ relay الخاص بك أو
Tailscale. ستجد الطرفيات والملفات وشاشة الكمبيوتر على هاتفك، ويدعم التطبيق النص العربي من اليمين إلى اليسار.
[المزيد بالعربية](docs/faq.md#بالعربية).

**[More questions →](docs/faq.md)** · **[Troubleshooting →](docs/troubleshooting.md)**

## Privacy

TermPocket has no servers, no accounts, no analytics and no telemetry. The app on your PC serves the phone
app itself and only talks to your own devices: through Tailscale or through a relay you run yourself.
Nothing is loaded from a CDN. The update check reads one file from this repository's GitHub releases (and
asks your own relay, when you use one); turn it off on the Welcome page. Device tokens are kept in the system
keychain on computers and in the browser's storage on phones; the PC keeps only their hashes. Logs never
contain tokens or the relay key. What the app keeps on your relay (Upload / Get changes, the list of your
projects, the terminals' last output) is encrypted on your computers first; the relay cannot read it.

## Security

- **A paired device has full control of your PC** — shells, files, keyboard and mouse. Pair only your own
  devices, and revoke lost ones in **Welcome › Devices**.
- TermPocket binds to `127.0.0.1`; `tailscale serve` (never `funnel`) or your relay are the only ways in.
  **Never port-forward 8765.**
- Pairing codes work once, expire after 10 minutes and need your **Allow** on the PC.
- Constant-time token checks; **10 failed attempts in 10 minutes** lock out that address.
- Unknown `Host` names get `421` (DNS-rebinding protection) and WebSockets from other websites get `403`.
- Updates are only installed when they are signed with the project's key.

Threat model and details: **[docs/security.md](docs/security.md)**. Found a vulnerability? Please report it
privately: [SECURITY.md](SECURITY.md).

## Build from source and tests

Release builds are made by GitHub Actions
([`desktop.yml`](.github/workflows/desktop.yml), [`desktop-release.yml`](.github/workflows/desktop-release.yml))
on Windows and macOS runners, and the screenshots in this README are taken by a workflow on a GitHub runner,
in **demo mode** with a sample project and made-up machine names. To build the desktop app yourself you need
Node.js 24, Rust stable and the platform build tools: see
[apps/desktop/README.md](apps/desktop/README.md#local-development).

```powershell
npm --prefix agent install;            npm --prefix agent test             # unit tests (node:test)
npm --prefix vscode-extension install; npm --prefix vscode-extension test  # extension against a VS Code mock
node web\tools\check-refs.mjs --strict                                     # static check of the web app
```

More in [CONTRIBUTING.md](CONTRIBUTING.md) and [e2e/README.md](e2e/README.md).

## Upgrading from VS Control

TermPocket was called **VS Control** before 1.0. The 1.x agent copies the settings in `%APPDATA%\VSControl`
once, so nothing needs to be paired again; old `vscontrol.*` settings and `VSCONTROL_*` variables still
work. Still on VS Control? Install and start the [1.0.0 agent](#the-old-1x-agent-windows-only) once (it copies
the settings), then install the desktop app and choose **Move**. Details: [docs/user-guide.md](docs/user-guide.md#upgrading-from-vs-control).

## Contributing

Issues and pull requests are welcome — see [CONTRIBUTING.md](CONTRIBUTING.md) and the
[Code of Conduct](CODE_OF_CONDUCT.md). Changes are listed in [CHANGELOG.md](CHANGELOG.md).

## License

[MIT](LICENSE)
