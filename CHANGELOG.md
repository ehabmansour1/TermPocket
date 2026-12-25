# Changelog

All notable changes to TermPocket. The VS Code extension has its own, more detailed log in
[vscode-extension/CHANGELOG.md](vscode-extension/CHANGELOG.md); the wire protocol is in
[PROTOCOL.md](PROTOCOL.md).

## 2.3.1 — 2026-12-26

### Changed

- With a folder open, the terminal panel lists only that folder's terminals, as in VS Code. The other
  terminals of the PC are in their own folder's window, or turn on **Show Other Terminals on This PC** in the
  panel's **…** menu.

## 2.3.0 — 2026-12-25

### Highlights

- **Server copy for the website.** When both your computers are off, the website (for example
  `https://pc.example.com`) can open an encrypted copy of your projects kept on your relay, and you can
  edit files there. The changes reach your PC or Mac when one of them turns on.
- **Off until you turn it on:** Welcome › *Server copy* on a computer. Then, on the website, choose
  Computers › *Set up this browser for when your computers are off…* and type your Sync Code there, once.
  The Sync Code is never sent anywhere: the browser proves it has it, and only your computer checks.
- **Nothing is overwritten.** A clean edit is saved, an edit that can be merged is merged, and anything
  else (a conflict, an unsaved editor, another branch) is saved next to the file as a copy, for example
  `app (website 2026-12-25 1402).js`.

### Upgrading

- The server copy needs **relay 1.4** (in `termpocket-relay-2.3.0.tar.gz`). Update your relay first; see
  [docs/relay.md](docs/relay.md#updating-to-relay-14-browsers). Everything else works with relay 1.2 and 1.3
  as before.

### Added

- Server copy: each computer keeps, for every project, its committed files plus your changed files, in the
  same encrypted form as Upload/Get. Text files up to 1 MiB can be edited; Git is read only there, and your
  computers' saved terminals are shown read only.
- The website's Code tab offers the server copy when the computer is off, and takes you back when it is on.
- Welcome › *Server copy* on the desktop app: the switch (for all your computers), the space used, the
  website's changes still waiting, and the browsers set up, each with *Remove*.
- Relay 1.4: browser devices that can read the vault and write only their own edit records, with limits
  (64 records, 32 MB each, 128 MB of uploads a day, at most 8 browsers, no writes once the vault is 85% full).
  Browsers cannot reset the relay, use the log, write pin sets, or list or add devices.

### Changed

- The website's service worker is v23.
- The pin sets uploaded by the computers now end with a newline after the last id, as the relay expects.

### Security

- Still end to end: the relay stores only sealed data. It can see which encrypted records a browser reads
  or writes, their sizes and times. A relay you do not control could change the website's code, so use the
  server copy only with your own relay. Details in [docs/security.md](docs/security.md).

## 2.0.0 — 2026-12-25

The first full release of the **TermPocket desktop app** for Windows and macOS. It replaces the 1.x agent (the
PowerShell install). This section also covers the desktop test builds 0.2.0 to 0.11.0, which had no sections of
their own.

### Highlights

For users coming from TermPocket 1.0.0:

- **One program for Windows and Mac.** Install it once. It runs in the tray (the menu bar on a Mac) and starts
  when you sign in. There is no separate agent, no PowerShell tray and no Node.js to install.
- **A VS Code-like editor with the agent built in.** Explorer, the Monaco editor, Search, the Command Palette
  and a terminal panel, in one window that switches between your folders and your PCs (**Ctrl+R** / **⌘R**).
  The same program serves your phone and your VS Code windows.
- **Your phone and any browser.** Pair a phone or a laptop with a one-time code, through your own relay or
  Tailscale. Each device gets its own token, and you can rename or remove it.
- **Terminals that survive restarts.** Terminals run in their own process (termpocket-ptyd). Closing the
  window, quitting or updating the app never ends them. After a PC restart they come back in their folders
  with their old output, and a terminal that ran Claude Code continues its conversation.
- **Source Control.** Stage, commit, push and pull, with a Graph like VS Code's. **New Repository…** makes a
  folder, a Git repository and, if you like, a GitHub repository in one step.
- **Upload / Get.** Move uncommitted work from one computer to another, end-to-end encrypted through your own
  relay (or straight from a PC that is online). **Continue on this Mac** does it for you and keeps both
  copies in step.
- **The mirror.** The PC app, the Mac app and the website (the phone app in a browser) show the same folder
  and the same open files. Choose a folder on one device and the others follow.
- **Work continues when the PC is off (steps 1 and 2).** Your Mac can keep a copy of every project of the PC.
  When the PC goes off, the Mac app and the website move to that copy, and the PC's terminals still show
  their last output (read only). These two steps need **relay 1.3** on your server.
- **It updates itself.** A new version downloads in the background and waits until you click **Restart to
  Update**. Your terminals keep running.

### Upgrading

- **From the 1.x agent (Windows).** Install the app. It finds the old install and offers to **Move** it in
  (Welcome page or tray). The app uses the same settings folder, so the pairing token, the port and
  `relay.json` stay, and paired phones keep working. Running terminals keep running too: the old terminals
  host is never stopped, and the app's terminal host takes over its terminals. Try a dry run first: it only
  writes a report (in PowerShell: `& "$env:LOCALAPPDATA\TermPocket\TermPocket.exe" migrate --dry-run`;
  `TermPocket` is not on PATH). If a step of the move fails, the app puts everything back by itself. For 14
  days, **Revert to previous agent** (tray) or, while the app is not running,
  `& "$env:LOCALAPPDATA\TermPocket\TermPocket.exe" migrate --revert` goes back. After the 14 days,
  once the old terminals host has ended (for example after a reboot), the app deletes the old scheduled tasks
  and the old release folder (`%LOCALAPPDATA%\Programs\TermPocket`, never a git checkout). It never touches
  the settings folder, the registry or the Apps entry. Details:
  [Moving from the old TermPocket install](apps/desktop/README.md#moving-from-the-old-termpocket-install).
  On a Mac there is nothing to move.
- **From a 0.x test build.** 0.7.1 and later find 2.0.0 by themselves and offer **Restart to Update**. For an
  older one, run the new installer over it (Windows) or replace the app in Applications (macOS). Settings,
  pairings and terminals stay.
- **Your own relay (self-hosted).** Update the relay to **1.3** *before* the app on your computers:
  [docs/relay.md › Updating to relay 1.3](docs/relay.md#updating-to-relay-13-the-vault). This release has
  `termpocket-relay-2.0.0.tar.gz` (relay 1.3.0 with the matching web app): download it on the server itself.
  Coming from TermPocket 1.0.0 (relay 1.0), do the
  [1.1](docs/relay.md#updating-to-relay-11-several-pcs) and [1.2](docs/relay.md#updating-to-relay-12-uploadget)
  steps too (mainly a writable `data/` folder). nginx: raise `client_max_body_size` to `5m`. Relays 1.1 and 1.2
  keep working, without what needs the vault (steps 1 and 2 above). With Tailscale only, there is nothing to do.
- **Phones** need nothing: the PC serves the phone app, so it updates with the PC.
- **VS Code extension:** version 1.0.0 (from the v1.0.0 release) works with the app. It is not part of this
  release. On a Mac, set `termpocket.configPath` to `~/Library/Application Support/TermPocket` in VS Code's
  User settings.

### Added

- **The TermPocket desktop app** for Windows (x64) and macOS (Apple Silicon and Intel), built with Tauri 2. One
  program runs in the tray (the menu bar on a Mac) and starts at login (*Start at login*: a per-user scheduled
  task on Windows, a LaunchAgent on macOS; it starts with no window). It hosts TermPocket on the computer (the
  phone app, `/ws`, `/vscode`, pairing and the relay connection) on the same port (8765) and with the same
  settings folder as the 1.x agent. Tray menu: Open TermPocket, Pair a device…, phone access (relay /
  Tailscale), Start at login, Check for Updates…, Revert to previous agent (for 14 days after a move), Quit
  (terminals keep running) and Quit and end all terminals. `TermPocket open <folder>` opens a folder from a
  shell. The Windows installer is per user (no admin rights) and not signed (SmartScreen: *More info* ›
  *Run anyway*); the macOS disk images are ad-hoc signed.
- **A VS Code-like editor window**: Explorer with Git colours that follows changes on disk (deleting moves to
  the trash), Monaco editor tabs per folder, Quick Open, the Command Palette, Search, a status bar and a
  terminal panel that lists every live terminal of the PC. Saving is safe: a file that changed on disk offers
  Compare / Overwrite / Revert. Unsaved editors survive closing the window and quitting (hot exit). The
  Welcome page has Open Folder, Recent, Clone and New Terminal. The title bar is one row (on Windows the
  window draws its own minimize / maximize / close; on macOS the traffic lights sit in it). The phone's Code
  tab opens the PC's folders without VS Code.
- **Moving the 1.x agent into the app** (Windows): detection, a dry run that only writes a report
  (`TermPocket migrate --dry-run`), the move with a health check and automatic rollback, a 14-day Revert, and
  a cleanup after that. See [Upgrading](#upgrading).
- **Pairing with a code, and Devices.** Phones and computers pair with a one-time code (10 characters, valid
  10 minutes, also as a QR code), and only after **Allow** on the PC (no answer within 2 minutes counts as
  Deny). Each device gets its own token; the PC keeps only a hash of it (`devices.json`). Welcome › This PC ›
  **Devices** lists them (online, and through which route) and can rename, disconnect or revoke them. Other
  computers are saved as PCs with their tokens in the OS keychain (Windows Credential Manager, macOS
  Keychain); Welcome › PCs › **Add a PC** pairs one, and its window tries Tailscale first, then the relay.
  The old pairing link keeps working until you turn it off. **Relay 1.1** serves several PCs on one relay;
  phones paired before keep reaching the default PC.
- **Upload / Get** (relay 1.2 or later): Upload encrypts the changed files of a Git repository on this computer
  (one file, all of them, or with commits; AES-256-GCM) and puts them on your relay; Get on another computer
  writes them in, with a 3-way merge, conflict choices (Keep mine / Take theirs / Write conflict markers) and
  Undo get. The sync key stays in each computer's keychain and travels only inside the computer pairing code
  or the sync code; the relay stores only ciphertext. **Get directly from an online PC** stores nothing on
  the relay.
- **termpocket-ptyd, a terminal host in Rust** (2.1.2 in this release). It keeps terminals across window
  closes, app restarts, quits and updates, and takes over the running terminals of the 1.x terminals host
  and of older versions of itself without ending them. After a PC restart every shell comes back in its last
  folder with its old output above the line *Ended by restart* (or waits for you: **After a Restart: Ask
  First**). A terminal that ran Claude Code types `claude --resume <id>` there, so the conversation goes on;
  **New Claude Terminal** starts one.
- **Arabic and right-to-left text in terminals** (Arabic, Persian, Hebrew) is shown in the right order and
  joined, with an on/off switch in the terminal menus; copying, searching and typing keep the program's
  order. Terminal tabs and the phone's rows show the name you gave, else the title the running program sets,
  else the shell (*Reset name* goes back to the program's title).
- **Source Control in the editor window** (no VS Code needed): Changes and Staged Changes, stage, unstage,
  discard, commit (**Ctrl+Enter**) with a Commit split button (amend, Commit & Push, Commit & Sync, stage
  all), Fetch, Pull (fast-forward only), Push and Sync, diffs against the index or HEAD, Initialize
  Repository, and the Graph (see Changed). Upload/Get is in its **…** menu.
- **Work continues when the PC is off (step 2: the website uses the Mac).** The website lists every computer
  the browser is paired with (Menu › Computers: online/offline, switch, *Add a computer…* without leaving
  the current one). When the PC is off it no longer retries every few seconds: it checks the relay's
  `/healthz`, reconnects when the PC is back, and offers to use the Mac instead (*Use MY-MAC*). In the Code
  tab, when the PC has been offline for 30 s and another computer keeps a copy of the open folder, the
  website opens that copy there (it asks about unsaved edits first, never while you type, once per outage);
  *WINDOWS-PC is back · Open on WINDOWS-PC* brings you back. The pairing screen now refuses Upload/Get and
  computer codes, so a sync key is never sent as a token.
- **Work continues when the PC is off (step 1: the Mac keeps everything).** Welcome › PCs › *Keep a copy of
  every project*: the other computer clones every project (with the saved GitHub token) and keeps it in step
  through auto-sync, both ways, new projects included; unsaved editors travel too (as unsaved buffers, never
  written over files). When the PC has been offline for 30 s, a window showing its folder moves to the copy
  on this computer with its unsaved editors, and offers to go back when the PC returns. Each computer keeps
  its terminals' last output on the relay, end-to-end encrypted and replaced in place, so a computer that is
  off still shows it (read only). Needs Upload/Get (the sync key) and **relay 1.3** (the vault: encrypted
  refs with compare-and-set, pinned objects, its own quota share;
  [docs/relay.md › Updating to relay 1.3](docs/relay.md#updating-to-relay-13-the-vault)); older relays keep
  working without these features.
- **Mirror: the PC app, the Mac app and the website show the same thing.** Each PC keeps one current folder
  (`workspace.focus`, feature `wsFocus`): a folder chosen on any device is followed by the others, and the
  open files follow live (the folder's `editors` state is merged as it changes, not only read at open). A
  follow never asks anything, never brings a window to the front and waits while you type; unsaved editors
  are backed up first. Each device keeps its own layout, sizes and cursor; a device follows the active file
  of the others (*Follow Active Editor of Other Devices*, on by default). The website's Code tab mirrors the
  app by default; VS Code windows are in its switcher. `state.changed` carries the new values when they are
  small, so followers skip a round trip.
- **Folder switcher: an X on each folder** removes it from the list and ends its terminals (it asks first only
  when a program is still running in one of them). The "recently opened" section is gone.
- **Source Control › Graph rows expand to their files**, as in VS Code: a commit lists the files it changed
  (against its first parent), Incoming / Outgoing Changes the files between the merge base and the
  upstream / HEAD; clicking a file opens the read-only diff "a.js (1a2b3c4^ ↔ 1a2b3c4)" (services:
  `git.commitChanges`).
- **The desktop app updates itself.** It checks 30 s after it starts and every 6 hours (Welcome › This PC ›
  *Check for updates automatically*, on by default), or when you choose **Check for Updates…** in the tray or
  the palette. A newer version downloads in the background (signed packages only) and is offered as
  **Restart to Update (x.y.z)** in the tray, and as a status bar item and a notice in the editor window. It
  never restarts on its own. Restarting quits like *Quit (terminals keep running)*: unsaved editors are
  backed up, the terminal host keeps every terminal, and the new version adopts them and reopens the window.
  On Windows the installer runs passively over the installed version; on macOS the app is replaced in place.
  Releases publish the signed update packages and `latest.json` (rolling `desktop-updates` release);
  `desktop-vX.Y.Z` tags publish full releases.
- **Installing a newer Windows installer over an older version updates it in place**: the "Uninstall before
  installing" page is skipped for upgrades (kept for the same version and for downgrades), so the old
  uninstaller never runs and settings and terminals stay. The installer also never runs the uninstaller of
  the old PowerShell install, which shares the Apps entry.
- **New Repository…** (Welcome › Start, the File menu, the Explorer and Source Control views without a
  folder, the palette, and the phone's folder picker): choose a folder of the PC and a name, then TermPocket
  creates the folder, runs `git init` on `main`, writes a README.md (and a .gitignore template if you like),
  makes the first commit and opens it. It can also create the repository on GitHub, private or public, and
  push it, through GitHub CLI when it is signed in on the PC, else through a GitHub token kept in the PC's
  keychain. Source Control offers **Publish to GitHub…** for a branch that is not on GitHub yet (also the
  retry when GitHub failed). New commands: *Git: New Repository...*, *Git: Publish to GitHub...*,
  *Git: Add GitHub Token...*, *Git: Remove GitHub Token*. Needs 2.0.0 on the PC that has the folder.
- **Git Bash and the other shells of the PC** for new terminals. The terminal panel's "+" dropdown lists the
  PC's shells (*New Terminal: PowerShell / PowerShell 7 / Command Prompt / Git Bash / WSL*; zsh, bash and
  fish on a Mac; as installed, the default one marked) and *Set Default Shell...* (also *Terminal: Select
  Default Profile*); the phone's New terminal sheet shows the same shells and *Make … the default shell*. The
  choice is `defaultShell` in config.json; it never changes on its own. Git Bash starts like VS Code starts
  it, as a login shell (`--login -i`) that stays in the terminal's folder, titled "Git Bash" (its
  `MINGW64:/path` prompt title is not shown as a program title). New methods `pty.shells` and
  `pty.setDefaultShell`.
- **One window with a folder and PC switcher.** The desktop app keeps one window and switches it in place:
  the place chip in the title bar (`WINDOWS-PC › my-repo`) and **Ctrl+R** / **⌘R** (*File › Open Recent...*)
  list this computer's folders, every saved PC's folders (an offline PC greyed) and Add a PC / Clone /
  New Repository. Switching backs up unsaved editors, keeps terminals running and brings back the folder's
  tabs and its own side bar and panel layout.
- **Per-screen terminal sizes.** The PC a terminal runs on sets its size while it has it open, else the
  device that created it; every other screen shows the whole terminal scaled to fit and centred, with
  + / − zoom and *Zoom to Fit* (Ctrl+0). **Fit Terminal to This Window** (the size chip, the tab menu, the
  palette) resizes it for your window. New `mode: "auto"` for `pty.claimSize`, viewer role `auto` and
  `size.creator` / `size.policy` in the session's size.
- **Continue on this Mac** with auto-sync: from a window showing another PC's folder, clone the repository on
  this computer, copy the PC's uncommitted work, link the two folders and switch to the copy; while linked,
  saved changes go back and forth by themselves (paused on conflicts, unsaved files, another branch or
  without a server). *Continue on WINDOWS-PC* goes back.
- **macOS fonts and ⌘ shortcuts**: Menlo 12 in terminals and the editor, the system font in the interface,
  ⌘ for the workbench's shortcuts (shown as ⇧⌘P), Control left to the terminal, sharp terminals after
  moving between displays.

### Changed

- **Source Control › Graph looks and works like VS Code's Source Control Graph** (it replaced the Graph of
  0.6.2): by default (*Auto*) it shows only the current branch, its upstream and its base branch; the *Auto*
  button picks *All* or any branches, remote branches and tags (saved per repository). New *Incoming
  Changes* / *Outgoing Changes* rows, VS Code's lanes (thin lines with rounded bends), circles (HEAD as a
  ring, merges with a dot) and colours (blue current branch, purple upstream, orange base), and ref labels
  only for the refs shown. Auto's base branch, the picker's refs and the Incoming / Outgoing rows need 2.0.0
  on the PC that has the folder.
- **No New Window** (and no Ctrl+Shift+N; up to 0.6 the app opened one window per folder): Open Folder,
  Recent, PCs › Open, Close Folder, the tray, the Dock and `TermPocket open <folder>` switch the one window
  instead.
- **Terminals no longer change size when another device focuses them.** Update TermPocket on every computer:
  an older version still resizes on focus.
- **The desktop app runs no Node.js** (0.8 and 0.9). Up to 0.7 it ran the 1.x agent as a hidden Node engine.
  Now its own front door (Rust, `crates/tp-door`, in the app's process) does all of it: the phone app,
  `/ws`, `/vscode`, pairing, devices, `/status` and the monitor; the relay client, Upload/Get and the
  `relay.*` / `syncnet.*` methods; and the Windows helper (`winhelper.ps1`, shipped in the app's `helper`
  folder) with `sys.info`, the process list, power, clipboard, screen sharing and remote input. It uses the
  same port, token, devices, `relay.json` and `sync.json`, so paired phones, computers and VS Code windows
  keep working. Nothing to do on upgrade; terminals keep running.
  - Terminals always run in termpocket-ptyd: the app ships neither node-pty nor the Node terminal host.
    `proc.kill` refuses the terminal host.
  - Task Manager / Activity Monitor show no `node` for the app, and a firewall prompt (only with
    `"host": "0.0.0.0"`) names TermPocket. The installers are much smaller (about 9–12 MB on Windows,
    15–20 MB on a Mac). On macOS App Nap no longer throttles the app while no window is open.
  - The `[relay]`, `[sync]`, `[winhelper]`, `[system]` and `[screen]` lines are in the app's `engine.log`.
    If the port is taken, the tray shows *Phone access: restarting…* and the app tries again by itself.
  - Old `runtime/engine-<version>` folders are removed at start (on macOS too), except one that a terminal
    of an older install still runs from. `"nodeFallback"` in `config.json` no longer has an effect
    (`engine.log` says so once).
  - The hidden `TermPocket engine --managed` subcommand takes the front door's flags (`--web-root`,
    `--demo-dir`, `--test`; `--engine-dir` is gone) and never reads the keychain.
- **Desktop releases carry the self-hosted relay** as `termpocket-relay-<version>.tar.gz` (`relay/` with the
  matching app in `relay/web/`); [docs/relay.md](docs/relay.md) has the server download it directly, with no
  upload from home.

### Removed

- **The Node engine and what only served it.** The source tree no longer has the Node agent (`agent/src`, and
  its dashboard copy in `agent/monitor`), `tp-svc` and the services pipe, or `tp-door`'s Proxy mode (`--pipe`:
  the door behind a Node engine). The conformance suite checks the app's own front door only (the `node`
  target and its CI cells are gone; `tp-door --launch-probe` replaces `tp-svc`'s Task Scheduler probe), the
  Windows helper's files moved to `crates/tp-door/helper/`, and `agent/` keeps only the tests, the demo
  desktop and the vendoring of xterm.js and Monaco (`qrcode-terminal` and the `termpocket-agent` command are
  gone). **Nothing changes for installed apps:** since 0.9.0 they ran none of it. The standalone 1.x agent
  (Node, the PowerShell install, the zip and Scoop) continues on the `release/1.x` branch with `v1.*` tags;
  desktop releases use `desktop-v*` tags.
- **The Problems panel of the editor window** (and its status bar counts): the panel shows Terminal only. The
  phone's Code tab still lists a VS Code window's Problems.

### Fixed

- **VS Code terminals are no longer closed when VS Code reconnects right after TermPocket starts.** The
  terminal list could be read before the terminal host was back, so a quick re-bind was told "no such
  session"; the app now waits for the host and asks again. Output of a VS Code terminal can no longer
  arrive before VS Code has opened it.
- **Windows 10 terminals no longer show a block cursor hopping** after the last thing a program redrew
  (Claude Code's pickers): the ConPTY built into Windows 10 hides the cursor with `CSI 25 l` instead of
  `CSI ? 25 l`, which xterm.js and the terminal model ignored. Both now read it as a cursor hide.
- **Faint text (SGR 2) in Windows 10 terminals**: Claude Code's grey prompt placeholder and hints showed
  bright white, because the ConPTY built into Windows 10 drops SGR 2. Terminals now run on the ConPTY of
  Windows Terminal (`conpty.dll` + `OpenConsole.exe`, as VS Code uses), staged next to termpocket-ptyd; it
  also hides the cursor with `CSI ? 25 l`. Terminals started before the update keep Windows' own ConPTY and
  its repairs. `TERMPOCKET_CONPTY=inbox` goes back to Windows' own. The host answers this ConPTY's start-up
  query itself, and lets only one terminal reply per query reach it (with two devices on a terminal, a
  resize no longer types `^[[3;1R` at the prompt). Sessions report `conpty: "bundled" | "inbox"`.
- **Re-opening a terminal whose ring had wrapped** keeps the modes the program set before the ring's start
  (cursor hidden, bracketed paste, mouse, alternate screen) and no longer prints the parameters of an escape
  sequence cut at the ring's head. For terminals of an older host, the app hides the cursor when a Windows
  ring was painted with it hidden, and termpocket-ptyd does the same (and skips a cut sequence) when it takes
  over their terminals.
- **Terminals of an older host (without pty2):** a view that another device resized now shows that size
  ("Size set by another device · Fit here") instead of drawing the program's output at its own width;
  focusing it takes the size back. A pty2 size owner whose claim failed (host reconnecting) claims again.

#### Fixed in the test builds (1.0.0 never had these bugs)

- **Screen (Remote Desktop), battery, monitors, clipboard and the process list work in the desktop app on
  Windows again.** From 0.8.0 the Windows helper never started there: the app's install folder came in the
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
- The bundled ConPTY of 0.6.2 now really runs: the terminal host is version 2.1.0 or later (0.6.2 kept the
  running 2.0.0 host, so it still used Windows' own ConPTY). The new host takes over the running terminals
  without ending them; they keep their ConPTY until closed, new terminals use the bundled one.
- Arabic in Claude Code terminals on Windows is no longer reversed: Claude started from Git Bash is
  recognised (and Claude's title and footer count too), so its already-ordered text is only joined.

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
