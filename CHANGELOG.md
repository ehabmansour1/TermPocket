# Changelog

All notable changes to TermPocket. The VS Code extension has its own, more detailed log in
[vscode-extension/CHANGELOG.md](vscode-extension/CHANGELOG.md); the wire protocol is in
[PROTOCOL.md](PROTOCOL.md).

## Unreleased

### Added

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

### Fixed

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
