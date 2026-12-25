# Changelog

All notable changes to TermPocket. The VS Code extension has its own, more detailed log in
[vscode-extension/CHANGELOG.md](vscode-extension/CHANGELOG.md); the wire protocol is in
[PROTOCOL.md](PROTOCOL.md).

## Unreleased

### Added

- **Work continues when the PC is off (step 2: the website uses the Mac).** The website lists every computer the
  browser is paired with (Menu › Computers: online/offline, switch, *Add a computer…* without leaving the current
  one). When the PC is off it no longer retries every few seconds: it checks the relay's `/healthz` and reconnects
  when the PC is back, and offers *Use <Mac>*. In the Code tab, when the PC has been offline for 30 s and another
  computer keeps a copy of the open folder, the website opens that copy there (asks about unsaved edits first, never
  while you type, once per outage); *<PC> is back · Open on <PC>* brings you back. The pairing screen now refuses
  Upload/Get and computer codes, so a sync key is never sent as a token.
- **Work continues when the PC is off (step 1: the Mac keeps everything).** Welcome › PCs › *Keep a copy of every
  project*: the other computer clones every project (with the saved GitHub token) and keeps it in step through
  auto-sync, both ways, new projects included; unsaved editors travel too (as unsaved buffers, never written over
  files). When the PC has been offline for 30 s, a window showing its folder moves to the copy on this computer
  with its unsaved editors, and offers to go back when the PC returns. Each computer keeps its terminals' last
  output on the relay, end-to-end encrypted and replaced in place, so a computer that is off still shows it
  (read only). Needs **relay 1.3** (vault: encrypted refs with compare-and-set, pinned objects, its own quota share;
  docs/relay.md › Updating to relay 1.3); older relays keep working without these features.
- **Mirror: the PC app, the Mac app and the website show the same thing.** Each PC keeps one current folder
  (`workspace.focus`, feature `wsFocus`): a folder chosen on any device is followed by the others, and the open
  files follow live (the folder's `editors` state is merged as it changes, not only read at open). A follow never
  asks anything, never brings a window to the front and waits while you type; unsaved editors are backed up first.
  Each device keeps its own layout, sizes and cursor; a device follows the active file of the others (Follow Active
  Editor of Other Devices, on by default). The website's Code tab now mirrors the app by default; VS Code windows
  are in its switcher. `state.changed` carries the new values when they are small, so followers skip a round trip.
- **Folder switcher: an X on each folder** removes it from the list and ends its terminals (it asks first only when
  a program is still running in one of them). The "recently opened" section is gone.
- **Source Control › Graph rows expand to their files**, as in VS Code: a commit lists the files it changed
  (against its first parent), Incoming / Outgoing Changes the files between the merge base and the
  upstream / HEAD; clicking a file opens the read-only diff "a.js (1a2b3c4^ ↔ 1a2b3c4)" (services:
  `git.commitChanges`).
- **The desktop app updates itself.** It checks 30 s after it starts and every 6 hours (Welcome › This PC
  › *Check for updates automatically*, on by default), or when you choose **Check for Updates…** in the
  tray or the palette; a newer version downloads in the background (signed packages only) and is offered
  as **Restart to Update (x.y.z)** in the tray and a status bar item and notice in the editor window. It
  never restarts on its own. Restarting quits like *Quit (terminals keep running)*: unsaved editors are
  backed up, the terminal host keeps every terminal, and the new version adopts them and reopens the
  window. On Windows the installer runs passively over the installed version; on macOS the app is
  replaced in place. Releases publish the signed update packages and `latest.json` (rolling
  `desktop-updates` release); `desktop-vX.Y.Z` tags can now publish full releases.
- **Installing a newer Windows installer over an older version updates it in place**: the "Uninstall
  before installing" page is skipped for upgrades (kept for the same version and for downgrades), so
  the old uninstaller never runs and settings and terminals stay. The installer also never runs the
  old PowerShell install's uninstaller, which shares the Apps entry.
- **New Repository…** (Welcome › Start, File menu, the Explorer and Source Control views without a folder,
  the palette, and the phone's folder picker): choose a folder of the PC and a name, then TermPocket creates
  the folder, runs `git init` on `main`, writes a README.md (and a .gitignore template if you like), makes
  the first commit and opens it. It can also create the repository on GitHub, private or public, and push
  it, through GitHub CLI when it is signed in on the PC, else through a GitHub token kept in the PC's
  keychain. Source Control offers **Publish to GitHub…** for a branch that is not on GitHub yet (also the
  retry when GitHub failed). New commands: *Git: New Repository...*, *Git: Publish to GitHub...*,
  *Git: Add GitHub Token...*, *Git: Remove GitHub Token*. Needs an updated TermPocket on the PC.
- **Git Bash and the other shells of the PC** for new terminals. The desktop terminal panel's "+" dropdown
  lists the PC's shells (*New Terminal: PowerShell / PowerShell 7 / Command Prompt / Git Bash / WSL*, zsh, bash
  and fish on a Mac, as installed; the default one marked) and *Set Default Shell...* (also *Terminal: Select
  Default Profile*); the phone's New terminal sheet shows the same shells and *Make … the default shell*. The
  choice is `defaultShell` in config.json; it never changes on its own. Git Bash starts like VS Code starts it,
  as a login shell (`--login -i`) that stays in the terminal's folder, titled "Git Bash" (its `MINGW64:/path`
  prompt title is not shown as a program title). New methods `pty.shells` and `pty.setDefaultShell`.
- **One window with a folder and PC switcher.** The desktop app keeps one window and switches it in place:
  the place chip in the title bar (`WINDOWS-PC › my-repo`) and **Ctrl+R** / **⌘R** (*File › Open Recent...*)
  list your recent places, this computer's folders, every saved PC's folders (an offline PC greyed) and
  Add a PC / Clone / New Repository. Switching backs up unsaved editors, keeps terminals running and brings
  the folder's tabs and its own side bar and panel layout back.
- **Per-screen terminal sizes.** The PC a terminal runs on sets its size while it has it open, else the
  device that created it; every other screen shows the whole terminal scaled to fit and centred, with
  + / − zoom and *Zoom to Fit* (Ctrl+0). **Fit Terminal to This Window** (the size chip, the tab menu, the
  palette) resizes it for your window. New `mode: "auto"` for `pty.claimSize`, viewer role `auto` and
  `size.creator` / `size.policy` in the session's size.
- **Continue on this Mac** with auto-sync: from a window showing another PC's folder, clone the repository
  on this computer, copy the PC's uncommitted work, link the two folders and switch to the copy; while
  linked, saved changes go back and forth by themselves (paused on conflicts, unsaved files, another
  branch or without a server). *Continue on WINDOWS-PC* goes back.
- **macOS fonts and ⌘ shortcuts**: Menlo 12 in terminals and the editor, the system font in the interface,
  ⌘ for the workbench's shortcuts (shown as ⇧⌘P), Control left to the terminal, sharp terminals after
  moving between displays.

### Changed

- **Source Control › Graph looks and works like VS Code's Source Control Graph**: by default (*Auto*) it
  shows only the current branch, its upstream and its base branch; the *Auto* button picks *All* or any
  branches, remote branches and tags (saved per repository). New *Incoming Changes* / *Outgoing Changes*
  rows, VS Code's lanes (thin lines with rounded bends), circles (HEAD as a ring, merges with a dot) and
  colours (blue current branch, purple upstream, orange base), and ref labels only for the refs shown.
  Needs an updated TermPocket on the PC for Auto's base branch, the picker's refs and the Incoming /
  Outgoing rows.
- **New Window removed** (and Ctrl+Shift+N): Open Folder, Recent, PCs › Open, Close Folder, the tray, the
  Dock and `TermPocket open <folder>` switch the one window instead.
- **Terminals no longer change size when another device focuses them.** Update TermPocket on every
  computer: an older app still resizes on focus.
- **The desktop app runs the relay connection itself** (M6a): the relay client, Upload/Get and the
  `relay.*` / `syncnet.*` methods moved from the Node engine into the app (Rust, `crates/tp-door`),
  which also serves the engine's services pipe. Nothing changes for paired phones and computers;
  `relay.json` and `sync.json` keep their format. The relay lines are in the app's `engine.log`.
  `"nodeFallback": ["relay"]` in `config.json` keeps the old Node relay client, for diagnosis. On
  macOS App Nap no longer throttles the app while no window is open.
- **The desktop app runs the screen, input and system tools itself** (M6b): the Windows helper
  (`winhelper.ps1`, now shipped in the app's `helper` folder), `sys.info`, the process list, power,
  clipboard, screen sharing and remote input moved from the Node engine into the app (Rust,
  `crates/tp-door`). Nothing changes for paired phones; the `[winhelper]`, `[system]` and `[screen]`
  lines are in the app's `engine.log`. `"nodeFallback": ["helper"]` in `config.json` keeps the old Node
  helper, for diagnosis. `proc.kill` now also refuses the terminal host (termpocket-ptyd). The app no
  longer ships node-pty or the Node terminal host: terminals always run in termpocket-ptyd.
- **The desktop app no longer runs Node.js** (M7). Its own front door (Rust, `crates/tp-door`, in the
  app's process) now serves the phone app, `/ws`, `/vscode`, pairing, devices, `/status` and the
  monitor, on the same port and with the same token, devices, `relay.json` and `sync.json`, so paired
  phones, computers and VS Code windows keep working. Nothing to do on upgrade; terminals keep running.
  Task Manager / Activity Monitor show no `node` for the app, and a firewall prompt (only with
  `"host": "0.0.0.0"`) names TermPocket. The installers are much smaller (about 9–12 MB on Windows,
  15–20 MB on a Mac). Old `runtime/engine-<version>` folders are removed at start (on macOS too), except
  one a terminal of an older install still runs from. `"nodeFallback"` in `config.json` no longer has
  an effect (`engine.log` says so once). The hidden `TermPocket engine --managed` subcommand takes the
  front door's flags (`--web-root`, `--demo-dir`, `--test`; `--engine-dir` is gone) and never reads the
  keychain. If the port is taken the tray shows *Phone access: restarting…* and the app tries again by
  itself.
- **Desktop releases carry the self-hosted relay** as `termpocket-relay-<version>.tar.gz` (`relay/` with
  the matching app in `relay/web/`); [docs/relay.md](docs/relay.md) has the server download it directly,
  with no upload from home.

### Removed

- **The Node engine and what only served it** (M7 phase C). This branch no longer has the Node agent
  (`agent/src`, and its dashboard copy in `agent/monitor`), `tp-svc` and the services pipe, or `tp-door`'s
  Proxy mode (`--pipe`: the door behind a Node engine). The conformance suite checks the app's own front
  door only (the `node` target and its CI cells are gone; `tp-door --launch-probe` replaces `tp-svc`'s
  Task Scheduler probe), the Windows helper's files moved to `crates/tp-door/helper/`, and `agent/` keeps
  only the tests, the demo desktop and the vendoring of xterm.js and Monaco (`qrcode-terminal` and the
  `termpocket-agent` command are gone). **Nothing changes for installed apps:** since M7 they ran none of
  it. The standalone 1.x agent (Node, the PowerShell install, the zip and scoop) continues on the
  `release/1.x` branch (`v1.*` tags); desktop releases are not tagged `v1.*` from this branch.

### Fixed

- **Screen (Remote Desktop), battery, monitors, clipboard and the process list work in the desktop app on
  Windows.** The Windows helper never started there (since 0.8.0): the app's install folder came in the
  `\\?\C:\…` form, which PowerShell's `Join-Path` refuses, so the phone's Screen tab waited for its first
  frame forever. The helper now also stops after 10 minutes unused (it holds about 60–100 MB) and starts
  again on the next request.
- **Typing in a VS Code terminal mirrored from TermPocket keeps the order of the keys.** Each keystroke was
  forwarded from its own task, so two fast keys could arrive swapped.
- **A terminal opened just before the PC lost power (or the terminal host was killed) is no longer lost.**
  The terminal host (2.1.1) now saves a new terminal's record before it reports it started; before, with
  many terminals opened at once on a slow disk, the newest ones could vanish instead of coming back after
  the restart. Its `checkpoint` also waits until everything is on disk.
- **Welcome › This PC no longer shows the word "null"** under *Pair a device… / Pair a computer…* when no
  computer code is shown (also on the "Moved into the app" card).
- The bundled ConPTY of 0.6.2 now really runs: the terminal host is version 2.1.0 (0.6.2 kept the running
  2.0.0 host, so it still used Windows' own ConPTY). The new host takes over the running terminals without
  ending them; they keep their ConPTY until closed, new terminals use the bundled one.
- Arabic in Claude Code terminals on Windows is no longer reversed: Claude started from Git Bash is
  recognised (and Claude's title and footer count too), so its already-ordered text is only joined.

- Terminals on Windows 10 no longer show a block cursor hopping after the last thing a program redrew
  (Claude Code's pickers): the built-in ConPTY hides the cursor with `CSI 25 l` instead of `CSI ? 25 l`,
  which xterm.js and the ptyd terminal model ignored. Both now read it as a cursor hide.
- Re-opening a terminal whose ring had wrapped keeps the modes the program set before the ring's start
  (cursor hidden, bracketed paste, mouse, alternate screen) and no longer prints the parameters of an
  escape sequence cut at the ring's head. The Node terminal host now starts its replay with those modes;
  for older hosts the app hides the cursor when a Windows ring was painted with it hidden, and ptyd does
  the same (and skips a cut sequence) when it adopts their sessions.
- Pre-pty2 terminals: a view that another device resized now shows that size ("Size set by another
  device · Fit here") instead of drawing the program's output at its own width; focusing it takes the
  size back. A pty2 size owner whose claim failed (host reconnecting) claims again.
- Faint text (SGR 2) in Windows 10 terminals: Claude Code's grey prompt placeholder and hints showed bright
  white, because the ConPTY built into Windows 10 drops SGR 2. Terminals now run on the ConPTY of Windows
  Terminal that node-pty ships (`conpty.dll` + `OpenConsole.exe`, as VS Code uses), in termpocket-ptyd (the
  files are staged next to it) and in the Node terminal host; it also hides the cursor with `CSI ? 25 l`.
  Terminals started before the update keep Windows' own ConPTY and its repairs. `TERMPOCKET_CONPTY=inbox`
  goes back to Windows' own. The host answers this ConPTY's start-up query itself, and lets only one
  terminal reply per query reach it (with two devices on a terminal, a resize no longer types
  `^[[3;1R` at the prompt). Sessions report `conpty: "bundled" | "inbox"`.

## 1.0.0 — 2026-11-23

First public release, under the new name **TermPocket** (formerly *VS Control*).

### Changed

- **Renamed to TermPocket** everywhere: agent, app, tray monitor (scheduled tasks "TermPocket Agent" /
  "TermPocket Monitor"), config folder `%APPDATA%\TermPocket`, environment variables `TERMPOCKET_*`, headers
  `X-TermPocket-*`, VS Code extension `ehabmansour1.termpocket` with `termpocket.*` commands and settings and
  the terminal profile "TermPocket (mirrored)". New icon.
- The `/vscode` and terminals-host handshake labels changed: update the agent and the extension together.
- The relay is now fully configured through environment variables / `.env` (`RELAY_KEY`, `PORT`, `HOST`,
  `WEB_ROOT`) and documented as an optional self-host ([docs/relay.md](docs/relay.md)); Tailscale is the
  default.

### Added

- **Upgrade path from VS Control:** the agent copies `%APPDATA%\VSControl` (token, `relay.json`) once;
  `install-autostart.ps1` removes the old tasks; old `VSCONTROL_*` variables and `vscontrol.*` user settings
  are still read; the app keeps its saved token; old caches are cleaned up.
- **Installer and releases:** `install.ps1` (one-liner `irm …/install.ps1 | iex`, per user, no admin)
  installs the release zip with its own portable Node.js, verifies its SHA-256, registers autostart,
  installs the VS Code extension and adds a *Settings → Apps* entry; `uninstall.ps1` removes it (settings
  kept unless `-Purge`). Release zip, `.vsix` and checksums are built by GitHub Actions. Scoop manifest.
- **Demo mode** (`TERMPOCKET_DEMO=1`): a made-up PC and desktop for screenshots and videos, always dry-run.
- Documentation: new README, [user guide](docs/user-guide.md), [architecture](docs/architecture.md),
  [security model](docs/security.md), [FAQ](docs/faq.md), [troubleshooting](docs/troubleshooting.md),
  [relay guide](docs/relay.md), contributing guide, security policy, code of conduct, issue templates.

### Fixed

- A new mirrored terminal opened in VS Code could stay empty, while a second copy of it opened, when the
  agent's `pty.create` answer and `mirror.open` arrived in one network packet.
- The pairing link now finds `tailscale serve` even when the agent's `PATH` predates the Tailscale install
  (it falls back to `%ProgramFiles%\Tailscale\tailscale.exe`).

## 0.3 (VS Control) — 2026-11-21

- **Durable terminals:** a separate terminals host process (named pipe + HMAC) keeps shells alive across
  agent restarts, crashes and tray Restart / Stop; the agent adopts its sessions on start; mirrored VS Code
  terminals re-bind after a reconnect.
- **Open as running:** ordinary VS Code terminals show what they show right now (snapshot of screen and
  scrollback, clipboard restored).
- **VS Code workbench** for the desktop Code tab: explorer, Monaco editor tabs with VS Code diagnostics,
  diff, PROBLEMS and TERMINAL panel, Command Palette and Quick Open, Search, Source Control (stage, unstage,
  discard, commit), status bar. Extension methods `fs.stat` / `mkdir` / `rename` / `delete`, `git.*`,
  `commands.list {withTitles}`.
- **PC monitor:** tray icon (green / amber / red, new-device and failed-pairing notifications, restart /
  stop / start, self-test) and a loopback-only dashboard with redacted logs.
- **Live view** of ordinary VS Code terminals (raw output at the VS Code size, typing from the phone,
  History) and a "phone-visible terminals" switch.

## 0.2 (VS Control) — 2026-11-21

- Laptop layout (sidebar, terminal tabs, split Code view) and **Remote Desktop mode** (full keyboard
  capture with keyboard lock, real mouse, clipboard sync, HD preset, all displays, PC pointer).
- Security: Host / Origin checks (DNS rebinding, cross-site WebSockets), `/vscode` challenge-response.
- Optional relay server and the agent's built-in relay client.
- Hibernate.

## 0.1 (VS Control) — 2026-11-20

- First version: PC agent with token auth and rate limiting, ConPTY terminals, VS Code hub with mirrored
  terminals, screen / input / system through an in-memory PowerShell / C# helper; VS Code extension;
  installable phone app with Terminals, Code, Screen and System tabs; autostart and Tailscale setup
  scripts; end-to-end tests.
