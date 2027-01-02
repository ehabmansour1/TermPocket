# TermPocket user guide

Everything TermPocket does, in detail. For installing and pairing see the [README](../README.md); for
problems see [troubleshooting](troubleshooting.md).

- [First start and pairing](#first-start-and-pairing)
- [Phone and laptop layouts](#phone-and-laptop-layouts)
- [Terminals](#terminals)
- [VS Code terminals: Live view and mirrored terminals](#vs-code-terminals-live-view-and-mirrored-terminals)
- [The Code tab and the desktop workbench](#the-code-tab-and-the-desktop-workbench)
- [Upload / Get: move changes between your computers](#upload--get-move-changes-between-your-computers)
- [Mirror and working when the PC is off](#mirror-and-working-when-the-pc-is-off)
- [Screen and Remote Desktop mode](#screen-and-remote-desktop-mode)
- [System](#system)
- [Monitor: tray icon, dashboard, self-test](#monitor-tray-icon-dashboard-self-test)
- [Autostart](#autostart)
- [Configuration](#configuration)
- [Bandwidth (screen streaming)](#bandwidth-screen-streaming)
- [Updating the desktop app](#updating-the-desktop-app)
- [Upgrading from VS Control](#upgrading-from-vs-control)

## First start and pairing

### Pairing a phone or another computer with a code (TermPocket app)

- On the PC: tray › **Pair a device…** (or Welcome › This PC › **Pair a device…**). The page shows a
  one-time code like `7KQ2M-X9PDA`, a QR code and a link. A code is valid for 10 minutes and works once;
  **New code** makes another one.
- **Phone:** scan the QR code. The app opens, says "Waiting for approval on your PC…", and the PC asks you
  whether to let the device in (a dialog, a notification in TermPocket's windows, the tray and Welcome ›
  Devices). Press **Allow**. You can also open the app and type the code into the pairing screen
  ("Pairing code or link"). If you start TermPocket from the phone's home screen, type the code there: a
  scanned link opens the browser, which keeps its own pairing.
- **Another computer with the TermPocket app:** Welcome › PCs › **Add a PC**, type the address of your relay
  (for example `pc.example.com`) or the PC's Tailscale name, and the code. After **Allow** on the PC, a
  window of that PC opens.
- Nothing is added without your **Allow** on the PC. No answer within 2 minutes counts as Deny. A code typed
  wrong 10 times is void; make a new one.
- Each device gets its own token, stored only on that device (in the system keychain on computers, in the
  browser's storage on phones). The PC keeps only a hash of it in `devices.json`.
- One relay can serve several PCs: the phone app remembers which PC it was paired with (`?m=<machine id>`
  in its address) and keeps a separate token per PC.
- Going back to an older TermPocket app (0.3 or earlier) on a computer keeps its saved PCs working through
  their main address. When that older version saves the list it drops the routes (Tailscale, relay) and
  PC ids this version learned; after updating again, the app uses the saved address and learns them again
  on the next connection.

### Devices

Welcome › This PC › **Devices** (TermPocket app on that PC) lists every paired device: online (and through
which route: relay, Tailscale, local network) or when it was last seen.

- **Rename** changes the name other devices see ("open on LAPTOP-B").
- **Disconnect** closes its connections; it reconnects by itself.
- **Revoke** removes it: its connections close at once and its token stops working. Pair it again to bring
  it back. A phone or computer can also remove itself (phone app: Menu › **Forget this device**; desktop
  app: Welcome › PCs › Remove).
- A computer that received your relay key ("Use the same relay on this PC") is marked **has your relay
  key**. If you revoke it or lose it, change `RELAY_KEY` on the relay and in `relay.json` on your PCs
  ([relay](relay.md)).
- Pairing requests waiting for your answer are listed there too, with **Allow** / **Deny**.

### Legacy pairing (the old pairing link)

- The agent's master token in `%APPDATA%\TermPocket\config.json` (32 random bytes, created on the first
  start) is the pairing of phones paired before pairing codes: the link `…/#token=…` and its QR code.
- Phones paired that way keep working ("legacy pairing", on by default). Devices › **Legacy pairing** shows
  how many are online; turning it off disconnects them and refuses the master token from every other
  device (a VS Code window on another computer included) until you turn it back on. TermPocket on the PC
  itself is never affected.
- The old 1.x agent (`scripts\start-agent.cmd`) still prints that link and a QR code in its
  console, and `http://127.0.0.1:8765/pair` on the PC shows them. The link uses, in this order: `publicUrl`
  from `config.json` (or `TERMPOCKET_PUBLIC_URL`), the relay's address when `relay.json` is set, the
  `https://…ts.net` address when `tailscale serve` proxies to the agent, else `http://<host>:<port>`.
- Opening the link saves the token in the app and removes it from the address bar. You can also paste the
  link or just the token into the pairing screen.
- Menu → **Forget this device** removes the pairing from that one phone or browser (a device paired with a
  code also removes itself from the PC's devices when the PC is online).

## Phone and laptop layouts

The same app adapts to the device. The **desktop layout** turns on by itself when the window is at least
900 px wide and you use a mouse or trackpad; menu → **Layout** switches between *Auto*, *Desktop* and
*Phone*.

- **Phone:** bottom tab bar **Terminals · Code · Screen · System**, large touch targets, the Android back
  button closes the top-most sheet or view, landscape works.
- **Desktop:** a sidebar with the four sections, the PC name and the connection status (click the status
  card to reconnect).
- **Install it as an app on a laptop** (the install icon at the right of the address bar, or ⋮ → *Cast,
  save and share* → *Install page as app*). In a normal tab Chrome keeps Ctrl+Shift+T, Ctrl+Tab, Ctrl+W
  and Ctrl+PageUp / PageDown for itself; in the app window they reach TermPocket.
- Use the `https://…ts.net` (or relay) address, not `http://<ip>:8765`: installing, offline start,
  keyboard lock and clipboard sync need HTTPS.

## Terminals

- **New terminal:** Default (`defaultShell` from `config.json`, `powershell.exe` unless you change it)
  or one of the PC's shells (PowerShell, PowerShell 7, Command Prompt, Git Bash, WSL as installed; zsh,
  bash, fish on a Mac), optionally in a folder and optionally opened in a VS Code window as a mirrored
  terminal. "Make … the default shell" under the shells, or "Set Default Shell..." in the desktop terminal
  panel's "+" dropdown, changes `defaultShell`. Git Bash starts as a login shell (`--login -i`) in the
  chosen folder.
- **Phone view:** xterm.js with an extra-keys row (Esc, Tab, sticky Ctrl and Alt, ↑ ↓ ← →, Home, End,
  PgUp, PgDn, `|` `~` `/` `-`, ^C), font size − / +, *Fit* (resizes the PC terminal to the phone) and a
  command box (sends the text plus Enter). Sticky Ctrl / Alt: tap = next key, tap again = lock, third
  tap = off. Arrow and page keys repeat on long-press.
- **Terminals mirrored in VS Code** keep their PC size (scroll horizontally) until you tap *Fit*, so
  opening one on the phone doesn't reflow the VS Code terminal.
- **Laptop:** session list on the left, terminal tabs on the right; each tab stays live while hidden.
  **Ctrl+Shift+T** opens a new terminal, **Ctrl+Tab** switches, **×** or a middle-click closes a tab.
  The physical keyboard types straight into the terminal; Ctrl+C copies when text is selected (otherwise
  it interrupts) and Ctrl+V pastes. **Right-click** copies when text is selected and pastes otherwise
  (Shift+right-click opens the browser's own menu). **Shift+Enter** starts a new line in Claude Code
  instead of sending the message; Ctrl+Backspace and Ctrl+Delete delete a word. On a Mac: ⌥← ⌥→ move by
  word, ⌘← ⌘→ go to the start and end of the line, ⌘⌫ deletes back to its start. **Ctrl+click** (⌘+click on a Mac) opens a
  link in the browser; on a phone, tap it, then **Open**. The keyboard button in the terminal header shows the extra-keys row.
- **Worktrees:** with a folder of a Git repository open, the terminal list of the Code tab and the app also
  shows the terminals of the repository's other worktrees, one group for each. Click one to use it without
  moving it. **+** on a group, or **New Terminal in Worktree...** in the **∨** menu, starts a new one there.
- **Closing a tab only detaches it**; the shell keeps running. Kill it from the list.

### Durable terminals (the terminals host of the standalone 1.x agent)

With the standalone 1.x agent (the PowerShell install, branch `release/1.x`), terminals opened from the
phone and mirrored terminals run in the *terminals host*, a small background
process (`node agent\src\ptyhost.js`) that keeps running when the agent restarts, crashes, is updated or is
stopped from the tray.

- When the agent comes back it adopts every terminal: same ids, same scrollback (including output
  produced while no agent was connected). The phone finds them as it left them.
- VS Code shows a dim `[TermPocket: reconnecting…]` line in mirrored terminals meanwhile and redraws them
  when the agent is back.
- The host quits by itself 10 minutes after its last terminal ended while no agent is connected.
  `scripts\uninstall-autostart.ps1` stops it (and asks first while terminals still run; `-KeepTerminals`
  leaves it running).
- Ended terminals stay listed until you close them, up to the 32 most recent.
- Older agents only: `"ptyHost": false` in `config.json` (or `TERMPOCKET_PTYHOST=inprocess`) kept terminals
  inside the agent. With the TermPocket app the terminals live in its own terminal host and these have no effect.

### Terminals in the TermPocket app: restarts, sizes, Claude

With the TermPocket app on the PC, terminals run in its own terminal host (`termpocket-ptyd`). Closing a
window, a folder or the whole app never ends them, and the same terminals are open on the phone and on your
other laptop.

**After the PC restarts.** Your terminals come back by themselves, each one in its last folder with its old
output above the line `── Ended by restart 09:12 · restarted 09:14 ──`. For a moment after the restart the
terminal shows *Restarted after restart at 09:14* under its name.

- Only shells come back (PowerShell, cmd, bash, zsh, WSL and the like), with a fresh prompt. A program that
  was running in them (a build, `ping`, `ssh`, a dev server) is not started again.
- **Claude:** a terminal that was running Claude Code types `claude --resume <id>` (with the flags you had
  started it with) in Claude's own folder, so the conversation continues. Claude waits for you at its
  prompt; it does not continue a task by itself. A flag such as `--dangerously-skip-permissions` comes
  back with it, because you had chosen it; choose **Ask me first** below if you'd rather start those
  terminals yourself. With Claude conversations kept on your server (2.4, [Keep working when a computer is
  off](#keep-working-when-a-computer-is-off)), the terminal first checks whether your other computer
  continued the conversation meanwhile, and resumes it only if not.
- **After a restart: Ask me first.** In the terminal list's menu (**⋯** next to *PC terminals* on the phone)
  or the terminal panel's **…** menu on a laptop (**After a Restart: Ask First**), choose whether terminals
  restart by themselves (the default) or wait. Waiting terminals show **Ended by restart 09:12** with
  **Restart** and **Remove**; **Restart all (N)** in the list (or **Restart All Terminals** in the panel)
  starts them all. A terminal that ran a program instead of a shell can only be removed.
- *Ended unexpectedly 09:12* means the terminal host stopped without a restart (a crash); such terminals
  come back too.
- **Remove** forgets a terminal and its saved output for good.

**Sizes.** A terminal has one size at a time, and each screen fits it to itself, so devices no longer fight
over it.

- The PC a terminal runs on sets its size while it has the terminal open. Otherwise the device that created
  the terminal sets it.
- Every other screen shows the whole terminal, scaled to fit and centred. Your font setting is the largest
  it gets. **+** / **−** (Ctrl+= / Ctrl+−) zoom in and out, and **Zoom to Fit** (Ctrl+0) returns to the
  whole terminal. Zooming never changes the terminal itself.
- **Fit Terminal to This Window** (the *Sized by WINDOWS-PC* chip, the tab menu, the palette) resizes it for
  your window; the other devices then scale it. The PC takes it back when you use the terminal there.
- The phone is unchanged: it shows the terminal at the size the other device set, scaled down to fit (very
  wide terminals scroll sideways). The line under the name says **Size set by LAPTOP-B · Fit here**;
  **Fit here** (or menu › **Fit to this phone**) resizes the terminal to the phone once. Menu › **Control
  size from this phone** makes the phone set the size whenever you use that terminal (remembered per
  terminal).
- The terminal list shows who sets a terminal's size (`size: LAPTOP-B`).
- Update TermPocket on every computer: an older app still resizes a terminal when you click into it.

**New Claude terminal.** The new-terminal sheet has a **Claude** choice (laptop: the panel's **∨** menu ›
**New Claude Terminal**). It opens a shell that starts Claude Code in it; after a restart it resumes that
conversation. Quitting Claude leaves you at the shell prompt.

**Closing.** Killing a terminal asks first only when something runs in it (a Claude tab always asks).

**Weak connections.** When the phone comes back (unlocked, or after a network change) it catches up from
where it left off instead of loading the whole history again. Terminals on a hidden tab, or on a locked
phone, stop sending output after a few seconds.

**Saved output.** Terminal output is kept on the PC (`%LOCALAPPDATA%\TermPocketData\sessions`, readable by
your Windows user only) so that it survives restarts. `"terminalHistoryOnDisk": false` in `config.json` keeps
only the folder and Claude conversation of each terminal, without its output. *Quit and end all
terminals* in the tray ends every terminal and deletes that history; do that before you uninstall the app.

## VS Code terminals: Live view and mirrored terminals

Each connected VS Code window lists its terminals in the Terminals tab.

### Live view of ordinary VS Code terminals

Tap an ordinary VS Code terminal (on a laptop it opens as a terminal tab). It opens on **Live**:

- You see the terminal the way VS Code draws it, including full-screen programs like **Claude Code**,
  vim or htop. The view keeps the VS Code terminal's own size (shown as e.g. `108×13`) and never resizes
  it on the PC; the font is scaled so all columns fit. Pinch, Ctrl+wheel or **− / +** zoom in (the view
  then scrolls), **Fit** goes back.
- Type into it as in VS Code: the phone keyboard, the extra-keys row and the command box. On a laptop the
  real keyboard goes straight into the terminal.
- **History** lists each command with its output and exit code, and can run a command.
- Output streams only while the Live tab is on screen. Switching away, hiding the app or closing the view
  stops it; coming back catches up from the captured output (the last 512 K characters per terminal,
  setting `termpocket.liveBufferKB`).

VS Code lets extensions read a terminal's output only through **shell integration**, and only from the
moment the extension started watching. So the Live view shows a note instead of live output when:

- the terminal has no shell integration (cmd.exe, or Windows PowerShell 5.1 under the default execution
  policy, see [troubleshooting](troubleshooting.md)); typing still works;
- a program was already running when the extension started, for example a Claude Code session in a
  terminal VS Code restored after a reload. Its output appears from the next command on. Restart the
  program, or use a mirrored terminal.

Either way, opening the terminal shows what it shows **right now** (screen and scrollback, without
colours): the extension takes a snapshot through VS Code's own *Select All* + *Copy* on that terminal and
puts your clipboard text back afterwards. The terminal panel flashes into view on the PC while it does,
and nothing is taken while the clipboard holds an image, files or rich text. Turn it off with the VS Code
setting `termpocket.terminalSnapshot`.

Prompts and what you type at a shell prompt aren't readable either: each command shows as a dim
`$ <command>` line before its output. Inside a running program you see everything, including your typing.

### Mirrored terminals: make every VS Code terminal phone-visible

The extension adds a **TermPocket (mirrored)** terminal profile. A mirrored terminal is an agent shell
shown in VS Code: the phone sees all of it, from the first line, even after a VS Code reload, and it
survives agent restarts. To make it the default for new terminals, use any of:

- the switch **Phone-visible VS Code terminals** in the app's settings menu, or **Make new terminals
  phone-visible** in a terminal's menu or in the Live view's note;
- the VS Code command **TermPocket: Make new terminals phone-visible (mirrored)** (also in the status-bar
  menu);
- or by hand in your user `settings.json`:

  ```json
  "terminal.integrated.defaultProfile.windows": "TermPocket (mirrored)"
  ```

Terminals that are already open stay ordinary. Turning the switch off restores your previous default
profile.

- When you close a mirrored terminal in VS Code, its shell is closed too.
- When VS Code quits or reloads, the shell keeps running, so the phone can still use it; close it from the
  phone. After a reload VS Code re-binds the terminals it still shows.

## The Code tab and the desktop workbench

**Phone:** pick a folder of the PC (the one the PC app shows is picked for you) or a VS Code window → file
browser with breadcrumbs, file search, an editor with line numbers (keeps CRLF files CRLF, refuses to save
files cut off at 2 MB), *Save*, *Open on PC*, open tabs, Problems, a command runner and *Save all*.

**Laptop:** the Code tab looks and works like VS Code itself (Dark Modern theme), for the folder the PC app
shows (Mirror, the default) or for a VS Code window you pick in the title bar's switcher.

| Part | What it does |
| --- | --- |
| **Title bar** | Menu bar (File / Edit / Selection / View / Go / Terminal / Help), back / forward, the command center (click = Quick Open), the **window switcher** (your connected VS Code windows), side bar / panel toggles. |
| **Activity bar** | Explorer, Search, Source Control, Manage. Click the active one to hide the side bar. |
| **Explorer** | OPEN EDITORS and the folder tree (loaded folder by folder), file-type icons, Git and problem colours, keyboard navigation (↑ ↓ ← → Enter, F2, Delete, type to find). Right-click: New File / New Folder (inline), Rename, Delete (to the Recycle Bin, confirmed), Copy Path / Relative Path, Reveal in File Explorer and Open in VS Code on the PC, Open Changes. |
| **Search** | Find files by name in the window's folders. |
| **Source Control** | Branch, Staged Changes / Changes with VS Code's M / A / D / U / R letters; click = diff editor against the index / HEAD; stage, unstage, discard (confirmed) per file or group; commit message box + **Ctrl+Enter**. |
| **Editor** | **Monaco**, VS Code's own editor component: syntax colours, minimap, find / replace (Ctrl+F / Ctrl+H), go to line (Ctrl+G), multi-cursor. Preview tabs (italic) are replaced by the next single click; double-click or typing pins them. A dot marks unsaved changes; **Ctrl+S** saves after checking the file did not change on the PC meanwhile (otherwise it asks before overwriting). The red / yellow squiggles are VS Code's real diagnostics. Breadcrumbs, Ctrl+W, Ctrl+Tab, Ctrl+PageUp / PageDown, middle-click close, drag to reorder, *Follow PC* (open whatever VS Code shows), *Open on PC*. |
| **Pictures** | PNG, JPEG, GIF, WebP, AVIF, BMP, ICO, SVG, TIFF and HEIC open as pictures: click = zoom in, Alt+click = zoom out, Ctrl+wheel or pinch = zoom, drag = move. Changed pictures show before and after. An SVG has **Open as Text**, and its changes are compared as text. |
| **Panel** | **TERMINAL**: the window's terminals as tabs. Mirrored terminals open with their full history, ordinary ones in the Live view. **+** creates a new (mirrored) terminal, the trash icon closes one in VS Code. **Ctrl+`** toggles it; drag the edge to resize. |
| **Quick input** | **Ctrl+P** Quick Open (fuzzy, recently opened first, `file:line`), **Ctrl+Shift+P** / **F1** Command Palette (VS Code's commands with their titles, categories and keybindings; Enter runs it in that VS Code window), **Ctrl+G** / `:` go to line, `?` help. |
| **Status bar** | TermPocket · branch and sync · Ln / Col · indentation · encoding · CRLF / LF · language · notifications. |

- Monaco (about 4.6 MB) is served by TermPocket on the PC, downloaded only when the desktop Code tab first opens,
  then cached by the app. Highlighting comes from Monaco; errors and warnings only from VS Code.
- VS Code's Git refreshes a window in the background only when asked; the extension asks when files change
  and before answering, so you see current changes.
- Files that are not valid UTF-8 open read-only; untitled documents can be edited but not saved from the
  phone (that would open a Save As dialog on the PC).

### Windows: several folders and PCs at once

Each window of the TermPocket app shows one place: this computer or another PC, with one of its folders or
its Welcome page. Open as many windows as you like.

- **Opening a folder** (Open Folder, Recent, Continue, PCs › Open, New Repository, `TermPocket open
  <folder>`) gives it a window of its own. A window that has no folder yet shows it itself, and a folder that
  is already open comes to the front: a folder is never in two windows.
- **New Window** is **Ctrl+Shift+N** (**⇧⌘N** on a Mac), in the File menu, at the top of the list below and in
  the tray menu.
- **Your windows come back** after an update, and the next time you open TermPocket after quitting it or
  restarting the computer. After you closed the last window yourself, only the last folder opens.
- The tray's *Open TermPocket* and the Dock on a Mac bring the window you used last to the front.

- **The place chip** in the title bar, left of ← →, shows where you are: `WINDOWS-PC › my-repo`. Another PC
  gets a dot while it is connecting, offline or reached through the relay. Click it, or press **Ctrl+R**
  (**⌘R** on a Mac; File › **Open Recent...**).
- **The list**, in this order: this computer's folders (the current one marked, with notes such as
  *2 terminals running* or *open on PHONE*) and **Open Folder on This Mac…** (This PC on Windows); one
  section per saved PC with its folders (or *Open WINDOWS-PC* when it has none); then **Add a PC…**, **Clone
  Repository…** and **New Repository…**. Type to filter. A PC that is offline is greyed (*offline since
  12:40*): wake it, or start TermPocket on it. If this computer keeps a copy of that folder, the row says
  **Open the copy on This Mac**.
- **Open in This Window**, the first button on a row, switches the window you are in instead of opening
  another one.
- **The X** on a folder removes it from that PC's list and ends its terminals. It asks first only if a
  program still runs in one of them. Close the folder's window first if it is open in another one.
- **Switching keeps your work.** Terminals keep running on their PCs (they only detach). Unsaved editors
  are backed up on the PC first; when that is not possible you get *Save All / Don't Save / Cancel*. Your
  tabs come back from the folder's state on the PC, and the side bar and panel layout come back per place
  on this device.
- In a terminal on Windows, Ctrl+R stays the shell's reverse search; use the chip or the File menu there.
- **Close Folder** takes the window to that PC's Welcome page.

### On a Mac

- Terminals use **Menlo 12**, the editor Menlo 12 with VS Code's line height, and the interface the
  system font, as VS Code does on a Mac. The terminal font size is kept apart from Windows' (a fresh 12).
- Shortcuts use **⌘** where Windows uses Ctrl: ⌘P, ⇧⌘P, ⌘B, ⌘J, ⌘S, ⌘R, and the menus show them that way.
  ⌘ shortcuts work while a terminal has the focus.
- The **Control** key goes to the terminal: Control+C stops a program, Control+R searches the shell
  history. ⌘C and ⌘V copy and paste. Toggle Terminal is ⌃\` (and ⌘\`).
- Moving the window between a Retina display and an external one keeps the terminal sharp.

### New Repository (on the PC, and on GitHub if you like)

**New Repository…** makes a new Git repository in a folder of the PC you choose, with the name you choose.
Find it on the Welcome page (Start), in the File menu, in the Explorer and Source Control views while no
folder is open, in the Command Palette (*Git: New Repository...*) and, on the phone, in the Code tab's
folder picker next to *Open Folder…*.

1. **Where:** the folder that will hold the new one (the folder dialog on This PC, else the PC's folders).
2. **Name:** letters, digits, `.`, `-` and `_` (at most 100 characters). Names Windows reserves (`CON`,
   `NUL`, `COM1` …), names ending in `.git` or `.`, and folders that already exist are refused.
3. **Start files:** README.md (recommended), README.md plus a .gitignore for Node.js, Python, Rust, Go,
   Java or .NET, or no files (an empty first commit).
4. **GitHub:** also create a **private** or **public** repository on GitHub, or only on this PC.
5. **Confirm:** the summary names the folder, the files and the GitHub repository; a public one is
   confirmed with *Create Public Repository*.

TermPocket then creates the folder, runs `git init` on the branch `main`, writes the files, makes the first
commit ("Initial commit"), creates the GitHub repository and pushes, and opens the new folder.

- **Git's name and email:** if Git on the PC does not know them yet, TermPocket asks once and sets them for
  the PC (`git config --global`).
- **Inside another repository:** a folder inside an existing repository is only used after you confirm.
- **GitHub sign-in:** TermPocket uses **GitHub CLI** when it is installed and signed in on the PC
  (*Sign in with GitHub CLI…* runs `gh auth login` in a terminal of the PC; choose *Check again* after).
  Without it, *Add a GitHub token…*: a fine-grained token with Administration and Contents set to Read and
  write, or a classic token with the `repo` scope. The token is kept in the PC's keychain, is never shown
  again and is only used to create repositories and push them. *Git: Remove GitHub Token* forgets it.
- **When GitHub fails** (offline, a name already taken, sign-in expired), the repository stays on the PC:
  choose *Retry GitHub*, *Choose another GitHub name…*, *Add a GitHub token…*, or open the folder without
  GitHub. Later, Source Control shows **This branch is not on GitHub yet. Publish to GitHub…** for a branch
  without an upstream (also *Git: Publish to GitHub...*).
- Repositories are created on your own GitHub account (not an organisation). Publishing needs Git 2.31 or
  newer on the PC. A PC with an older TermPocket answers "Update TermPocket on this PC to create
  repositories."

## Upload / Get: move changes between your computers

Upload and Get move uncommitted work from one of your computers to another — for example from a
desktop PC to a laptop — without committing, pushing or a cloud account. They work in the TermPocket
app's workbench (a folder window), not on phones.

**How it works.** **Upload** encrypts the changed files of a Git repository on this computer and puts
them on *your server* (your relay, 1.2 or later). **Get** on another computer reads them back and writes
them into the same repository there. The key that encrypts them, the **sync key**, stays on your
computers (in each computer's keychain): the relay only stores ciphertext and cannot read file names or
contents. Uploads are kept 30 days by default (`SYNC_TTL_DAYS` on the relay).

### Turning it on

1. On the computer that has your relay key (the one your relay was set up from): Welcome › **Upload/Get**
   › **Turn on Upload/Get**. This creates the sync key and shows the **sync code** (28 characters, like
   `000G-40R4-0M30-E209-185G-R38E-1WXG`). The card also shows the server: "Server: ready (… MB of … MB
   used)". If it says "not set up", press **Use this PC's relay** (or **Use another PC's server…**).
2. On each other computer, either:
   - **Pair it with a computer code:** on the first PC, Welcome › This PC › **Pair a computer…** shows a
     38-character code: the 10-character pairing code followed by the sync code. On the other computer,
     Welcome › PCs › **Add a PC**, type the relay's address (for example `pc.example.com`) and the whole
     code. Only the first 10 characters go over the network; the last 28 never leave that computer. After
     **Allow** on the PC, the other computer is paired, gets the sync key and is set up on your server.
   - or, if it is already paired: Welcome › Upload/Get › **Enter sync code…** and type the sync code
     (shown on the first PC with **Show sync code**). If it has no server yet, press **Use another PC's
     server…**.
3. Codes are not case-sensitive; dashes and spaces do not matter, and O / I / L are read as 0 / 1 / 1.
   The last two characters of a sync code are a check: a typo is caught before anything is stored.

Anyone with the sync code *and* access to your server can read your uploads: treat it like a password.

### Uploading

In **Source Control**:

- **Upload** (next to Commit) or **…** › **Upload All** uploads every changed file of the repository.
  If an editor has unsaved changes, you are asked first: **Save All and Upload**, **Upload as Saved** or
  Cancel.
- The cloud-upload icon on a file (or right-click › **Upload**) uploads one file; **Remove Upload** takes
  it off the server again.
- **Upload with N Commits** also uploads your local commits that are not pushed yet, so the other
  computer can get them without a push.
- Some files are never uploaded on their own: names that look like secrets (`.env*`, `*.pem`, `*.key`,
  `id_*`), files over 8 MB, Git LFS files, symbolic links, submodules and unmerged files. A lock icon on
  the row says why. For a file that only looks like a secret, right-click › **Upload anyway…** uploads it
  after you confirm.
- A cloud icon on a row means the current version is uploaded (its tooltip says when, and which of your
  computers already have it).
- The status bar shows `↑2 ↓3`: 2 changed files not uploaded, 3 files to Get. On a slow connection an
  upload can take a while: the view says "Still uploading…" and a notification follows when it is done.

### Getting

Uploads from your other computers appear in Source Control as **From LAPTOP-A · main · 5 min ago**,
with a chip on each file:

| Chip | Meaning |
| --- | --- |
| **clean** | Your copy is unchanged since that version's base: Get replaces it. |
| **merge** | Both sides changed different lines: Get merges them. |
| **conflict** | Both sides changed the same lines: Get asks what to keep (theirs, yours, or both with conflict markers). |
| **have** | You already have exactly this version. |
| **comparing…** | Still being compared. |
| **markers** | The file still has conflict markers from an earlier Get. |
| **expired** | The upload is no longer on the server (older than the TTL): upload it again on the other computer. |
| **outside** | Not in this folder (or outside your sparse checkout): Get leaves it alone. |

- Click a file to compare their version with yours (**theirs ↔ working tree**); for a *merge* or
  *conflict* file, right-click › **Compare Merge Preview** shows what Get would write.
- **Get** on a file, **Get All** on the section, or **…** › **Get All**. A Get never touches a file
  that has unsaved changes in an editor: save or revert it first.
- **Get Commits** (on the "N commits" row) brings the uploaded commits into your repository: as a
  fast-forward when you have not committed since, otherwise as a branch named after the computer.
- **Undo Get** puts back exactly what the last Get changed (if you edited those files since, it asks
  first).
- **Dismiss** hides an upload until that computer uploads again.
- If the other computer uploaded on another branch, a banner says so: **Get anyway**, or **Switch in
  Terminal** (types `git switch <branch>` in a new terminal; you press Enter).
- An open editor shows "LAPTOP-A uploaded a newer version" with **Compare** and **Get**.

**Get directly from an online PC…** (Source Control › **…**, in windows of this computer) asks one of
your paired PCs for its changes over Tailscale or your relay, without its uploading first. A computer
that is only set up for Upload/Get (not on your relay or Tailscale) cannot be reached that way: press
Upload All on it instead.

### Managing it

Welcome › **Upload/Get**:

- **Show sync code**, **Enter sync code…**, **Rotate sync key…** (a new key makes every upload on the
  server unreadable and clears it; each of your other computers then needs the new code) and **Forget on
  this computer**.
- **Test upload size** uploads one 1 MB test object. If your relay sits behind a proxy that refuses
  bodies that large, set `SYNC_MAX_OBJ=524288` on the relay ([relay setup](relay.md)).
- **Sync devices** lists the computers set up on your server, when each was last seen and whether it
  uses the same key. **Remove** is offered where this computer may remove that device (on the PC that
  has your relay key, or for a computer this one set up); after removing a
  computer you no longer trust, rotate the sync key too. Revoking a computer under Devices does not
  remove it from Upload/Get by itself.
- "Uploads from LAPTOP-A use a different sync key" means that computer has another key: enter the same
  sync code on both.

### Continue on this Mac

In a window that shows a folder of another PC, **Continue on This Mac** (the status bar, Source Control's
**…** menu, the palette; *This PC* on Windows) moves your work to this computer and keeps both sides in
step:

1. It clones the repository on this Mac (you choose where, or **Use a Folder Already on This Mac…**), or
   reuses the copy it made before.
2. It copies WINDOWS-PC's uncommitted work into that copy, the way **Get** does. Files Git ignores and
   secret files (like `.env`) are not copied.
3. It links the two folders and switches the window to the copy on this Mac.

While they are linked, **auto-sync** sends what you save here to WINDOWS-PC, and brings WINDOWS-PC's
changes here when it is safe, also while the folder is not shown. The status bar says what it is doing:

- *Synced with WINDOWS-PC · just now*, or *Syncing with WINDOWS-PC…*;
- *Sync paused: 2 conflicts*: a file changed on both computers; review it in Source Control;
- *Sync waiting: unsaved app.js*: WINDOWS-PC changed a file you have not saved here; save or revert it;
- *Sync paused: WINDOWS-PC is on feature-x*: the two copies are on different branches;
- *Sync waiting for the server*: no Upload/Get server is reachable (auto-sync needs your relay's
  Upload/Get, relay 1.2); use Upload and Get by hand until then.

Click the item for **Sync Now**, **Continue on WINDOWS-PC** (uploads your changes and switches the window
back to WINDOWS-PC's folder), **Show Source Control** and **Stop Syncing with WINDOWS-PC**. It works both
ways, from Windows to a Mac and back. Both computers need the same sync key, a repository with a remote,
and the updated TermPocket app.

## Mirror and working when the PC is off

### Mirror: the same folder and files everywhere

Each PC has one current folder. When you open a folder of that PC in the PC app, in the app on your Mac
or on the website, the others switch to it. The open files follow too, as they change.

- A device that follows never asks anything and never jumps to the front. It waits while you type and
  backs up unsaved editors first.
- Each device keeps its own layout, sizes and cursor.
- While the app has several windows open on that PC, they keep their folders: only a single window follows.
- A device also opens the file the others work in. To stop that on one device, run
  *TermPocket: Toggle Follow Active Editor of Other Devices* in the Command Palette.
- The website's Code tab mirrors the app; its switcher also lists the PC's VS Code windows. On a phone
  the Code tab never switches while you have a file open.

### Keep a copy of every project

On your Mac (or a second PC), open Welcome › **PCs** and turn on **Keep a copy of every project** for
the PC. Then:

- Each computer clones the other's Git projects into `TermPocket Projects/<computer name>` in your home
  folder and keeps them in step with auto-sync, both ways. New projects are copied too.
- Unsaved editors travel too. They arrive as unsaved editors and never overwrite a file.
- A project needs a Git remote (for example GitHub). For a private repository the copying computer needs
  a sign-in: GitHub CLI, or *Git: Add GitHub Token...*.
- The card lists each project (*copied*, *copying…*, *needs a sign-in*, *skipped*) and says what is missing.

It needs the same sync code on both computers (Welcome › Upload/Get › **Enter sync code…**), one relay
that both computers use, and that relay at **version 1.3** ([Updating to relay 1.3](relay.md#updating-to-relay-13-the-vault)).
An older relay says *"your server does not keep copies for your other computers yet: update the relay to 1.3"*.

### When the PC is off

- **In the app.** When the PC has been offline for 30 seconds, a window that shows one of its folders
  moves to the copy on this computer, with its unsaved editors. When the PC is back, it offers to go
  back. To stay instead, clear **Move to this computer when WINDOWS-PC goes offline** on the same card.
- **Terminals.** The terminal panel still lists the terminals of a computer that is off, under
  *Terminals on WINDOWS-PC* (*WINDOWS-PC (offline) · last output 14:02*). Each opens read only with its
  last output (up to 200 lines). Each computer keeps that copy on your relay, end-to-end encrypted, and
  updates it while the output changes. It needs the sync code and relay 1.3;
  `"terminalHistoryOnDisk": false` in `config.json` turns it off. With 2.4 on both computers you can also
  continue them: see [Continue a terminal on your other computer](#continue-a-terminal-on-your-other-computer).
- **On the website.** Menu › **Computers** lists every computer this browser is paired with, online or
  offline: switch there, or **Add a computer…** without leaving the current one. When the PC is off, the
  website waits for it (no more retries every few seconds) and offers **Use MACBOOK**. In the Code tab,
  after 30 seconds it opens the Mac's copy of the folder; it asks first about unsaved edits and never
  switches while you type. *WINDOWS-PC is back · Open on WINDOWS-PC* takes you back. Pair the browser
  with the Mac once for this: on the Mac choose **Pair a device…**, then on the website Menu › Computers ›
  **Add a computer…**.
- The pairing screen takes only pairing codes and links. It refuses an Upload/Get sync code or a computer
  code, so a sync key is never sent by mistake.

### When both computers are off: the server copy

New in 2.3. When neither the PC nor the Mac is on, the website can still open your projects: an
end-to-end encrypted copy that your computers keep on your relay.

1. On a computer, open Welcome › **Server copy for the website** and turn on **Let the website edit my
   projects when my computers are off**. It is turned on on your other computers too. The card shows the
   space used, the website's changes that are still waiting, and the browsers that are set up.
2. On the website, while that computer is on, choose Menu › **Computers** › **Set up this browser for
   when your computers are off…** and type your sync code (the one you entered in Welcome › Upload/Get).
   You type it only there, and it is never sent anywhere: the browser proves it has it, and your
   computer checks.
3. When every computer is off, the Code tab says *"WINDOWS-PC is offline. You can edit the server copy
   of your files."* and opens it. The status bar shows **Server copy**.

What you can do there:

- Open, edit, create, rename and delete files and folders (text files up to 1 MB). Git is read only:
  commit and push on a computer. The terminal panel shows the last output each computer saved.
- Your changes stay in this browser until they are sent to your relay, a few seconds after you save.
  Leaving the page asks first while a change is not sent yet.
- When a computer turns on, it applies them. A clean change is saved, a change that can be merged is
  merged, and anything else (a conflict, an unsaved editor there, another branch checked out) is saved
  next to the file as a copy, for example `app (website 2026-12-25 1402).js`. Nothing is overwritten,
  and the website shows what happened to each file. Check copy files before you commit.
- On a phone the server copy does not open yet: use a tablet or a computer browser.

Good to know:

- It needs your own relay at **version 1.4** ([Updating to relay 1.4](relay.md#updating-to-relay-14-browsers))
  and the same sync code on your computers. An older relay is refused when you set up a browser.
- The first upload of each project is slow on purpose (one project at a time, to spare your relay).
  After that, a computer keeps the copy current within a few minutes while it is on.
- To remove a browser: Welcome › Server copy › **Remove**. It still knows your sync code: to lock it out
  for good, rotate the sync key.
- Your relay sees only encrypted data, its sizes and times. Details:
  [security](security.md#the-server-copy-in-a-browser-termpocket-23-relay-14).

### Keep working when a computer is off

New in 2.4. Your PC and your Mac keep each other's work on your server, encrypted, so you can turn
one off and go on with the other: the projects and their worktrees, the terminals with their output,
and the Claude conversations. Both computers need TermPocket 2.4, your own relay (version 1.3 or newer
for terminals and Claude; 1.5 keeps the most) and the same sync code. The setup below does the sync
code for you.

**Set it up on the PC (the first computer).** Welcome shows "Continue your work on your other computers
when this PC is off" with **Set up** and **Not now** (Not now hides it for 7 days). The card **Keep
working when a computer is off** always has **Set up** while it is off.

1. Set up asks once: "Your projects, terminal output and Claude conversations will be kept encrypted on
   your server. They can hold secrets you typed or printed." Press **Turn on**, or **Files only** to
   keep terminal output and conversations off your server.
2. The PC shows its sync code (7 groups of 4) with **Copy** and **Done**. Type it on your other
   computer when it asks. It never goes through your server.
3. Below the code a line says how far the PC is: "Still copying to your server: 3 of 14 projects. Keep
   this PC on until it says done.", and later "Everything is on your server".

**Set it up on the Mac (the second computer).** Both computers must be on. Every Mac window shows "Your
work on WINDOWS-PC is not kept on this Mac yet" with **Set up**.

1. Set up opens a dialog in a window of this Mac (a window that shows the PC opens one for you: the
   code is only typed into this Mac's own windows).
2. If the PC is not set up yet, the dialog opens the setup on the PC: press **Turn on** there.
3. Type the sync code the PC shows (the 38-character code from This PC › Pair a computer… works too),
   then **Turn on** or **Files only**.
4. The Mac checks the code, joins your server and shows a plan, for example "14 projects. 5 are active
   and are copied now. The other 9 are listed with [Copy]." Press **Copy now**.
5. The copies are turned on on both computers. The dialog shows the first copy pass until it is done.

A PC with TermPocket 2.3 cannot keep terminals and Claude: the dialog offers **Copy its projects only**
(the 2.3 copies). Adding a PC with the 38-character code (Welcome › PCs › Add a PC) runs the same setup
after the pairing.

**What is kept.**

- Every project with Git that you work in (where a terminal or Claude works, an open window, a copy,
  Recent), its worktrees too, at most 96 ("96 projects are copied. Older ones are not."). This happens
  whether or not the other computer is on. Folders without Git are not copied.
- Files Git ignores (`.env`, `node_modules`, build output) are not copied. Files whose names look like
  keys (`id_*`, `.env*`, `*.pem`, `*.key`) are never uploaded; each one shows a row in Sync problems. A
  project with more than 2000 changed files is not copied until you add its build folders to
  `.gitignore`.
- With Turn on: the output of each terminal (its last 200 lines, and up to 3000 lines of history) and
  your Claude conversations, so the other computer can continue them (see the next section).
- The Mac copies the active projects first (a terminal or window open there, or used in the last 14
  days). The others show "not copied yet" with **Copy**, and **Copy all** copies the rest.
- Worktrees (for example one Claude made with `git worktree add`) are made next to the copy, on their
  branch, with the commits that are not pushed yet.

**Speed limits.** Uploads and downloads are slowed so your connection stays usable: Upload speed limit
150 KB/s and Download speed limit 300 KB/s by default (16 to 10240, on the card). "Uploading slowly
(speed limit)." means uploads are waiting for the limit. Git over ssh (`git@…` remotes) is not
limited; https clones and fetches are.

**The safe line.** The card, the end of the setup and the tray tooltip say whether everything is on
your server ("Everything is on your server · last upload 12 s ago") or what is still being copied. Keep
the PC on until it says done before you take it away. Quit warns first when something is not uploaded
yet ("Not everything is on your server yet (3 projects)." with **Quit anyway** and **Wait**). When you
shut down, log off or put the computer to sleep, TermPocket sends what is left first: Windows waits up
to 5 seconds and says "TermPocket is saving your work to your server".

**Your server.** The card shows its space: "Your server: 412 MB of 1,800 MB used." When it is full,
new changes wait ("Free space on the server or raise SYNC_QUOTA_MB"). A relay older than 1.3 keeps
files only; relay 1.4 keeps fewer conversations than 1.5 ([relay.md](relay.md#keeping-work-when-a-computer-is-off-relay-15)).
Run your relay on a host that only you use. On a shared host, keep Welcome › **Server copy for the
website** off ([why](security.md#terminals-and-claude-conversations-on-your-server-termpocket-24)).

**Sync problems.** One list on Welcome. Each row says what happened, with the button that fixes it:

- A project is paused because WINDOWS-PC switched to another branch and this copy has its own changes:
  **Follow WINDOWS-PC** switches this copy to that branch too (it never overwrites your changes), and
  **Open** opens the project.
- Files changed on both computers, or WINDOWS-PC's commits put on a branch like `main-from-macbook`
  because both computers committed on `main`: **Open**, then resolve or merge them.
- A private repository that needs a GitHub sign-in on this computer: **Sign in**. The next pass tries
  again.
- Something went wrong: **Details** shows what.
- "<project>: not copied yet.": **Copy** copies that project now. **Copy all** (above two or more of
  these rows) copies every project from now on.
- "<project>: not copied: …": **Try again**.
- "MACBOOK has a copy of worktree <name>, which is gone here.": **Make it again** makes the worktree
  here again.
- "WINDOWS-PC removed worktree <name>. The copy here has files that are not on WINDOWS-PC, so it was
  kept.": **Remove here** asks first ("Remove the copy of worktree <name> here?"), then deletes this
  copy and its files. The branch stays, and nothing changes on WINDOWS-PC.
- Rows with nothing to press: a project with no remote, a file kept back because its name looks like a
  key, a conversation too large to keep, and a server that is nearly full.

**While you were away.** When a computer comes back, Welcome says what happened, for example "While
you were away (WINDOWS-PC was off from 14:00 to 18:30) · MACBOOK changed 12 files in 3 projects · 2
commits on fix-login · Claude continued "fix login" on MACBOOK". **Take back** brings a conversation
back here (see the next section); **Take back all** does it for every conversation whose computer is
off or done with it. **Dismiss** hides the card.

**When the PC is off.** A window of the PC says "WINDOWS-PC is off since 12:40." The status bar says
"WINDOWS-PC was last seen at 14:05. Last change received at 14:02.", and "All changes received." once
this Mac has caught up with everything the PC uploaded. A folder of the PC opens the copy on this Mac
(**Open the copy on this Mac**); without a copy it says "Its work was not copied to this Mac." with
**Set up for next time**. Continue on Welcome lists every copied project of the PC ("<name> · copy on
this Mac · from 14:02"). A window that shows the PC moves to the copy after 30 seconds (also after a
reload), and waits up to a minute while the copy catches up ("Catching up from your server…").
"Move to this computer when WINDOWS-PC goes offline" needs the copies: while they are off it says
"Turn on copies first."

**The Claude command.** If you start Claude through your own command for a settings folder (for
example `claudeglm` for `.claude-glm`), the card asks once: "Which command starts Claude for .claude-glm
on this computer?" Type the command, or leave it empty for `claude`. Only this computer's answer is
used; the other computer never chooses what runs here.

To turn it off: the card's **Turn off**. Terminal output and conversations stop being uploaded at once;
the copies of your projects stay on both computers.

### Continue a terminal on your other computer

New in 2.4, in the desktop app, once the setup above is done with **Turn on** on both computers. When
one computer is off, you go on with its terminals and its Claude conversations on the computer in front
of you.

In the TERMINAL panel:

- With a folder open, the panel shows that folder's terminals, and **Terminals on WINDOWS-PC (off)**
  lists the other computer's terminals of the same folder: the ones started in it, and the ones whose
  folder (or Claude's last folder) is in your copy of it or in one of its worktrees here. A window
  without a folder lists all of them.
- To see that computer's other terminals too, turn on **Show Other Terminals on This PC** (in the panel's
  **…** menu). They come in a collapsed group, **Other terminals on WINDOWS-PC (off)**, read only, and
  you can continue them as well.
- Open a row: the tab *"build · from WINDOWS-PC"* shows its last output, read only. Press **Enter** (or
  **Continue here**) to continue it here. A new terminal starts in the same folder of your copy, with
  that output above the line "── Continued from WINDOWS-PC at 14:05 ──". It waits up to two minutes
  while your copy of the project catches up ("Catching up from your server…").
- A Claude terminal resumes the same conversation ("Getting the conversation (3 of 12 MB)…") with this
  computer's Claude command. The banner shows the command it runs and the settings that are not carried,
  such as `--mcp-config`; Claude may ask you to trust the folder the first time.
- **Continue all** continues every terminal of that section, one after another.
- **Show earlier output** shows all the output that was kept, not only the last part.
- Short notes tell you what to know afterwards, for example *"There is no copy of this folder on this Mac.
  The terminal starts in your home folder."*, *"This copy may be missing the last changes."* or *"The
  last 12 lines here never reached your server. They are saved as a copy."*
- Programs that were running there do not move: the continued terminal is a new shell, so start your
  dev server or build again.

When Continue asks first:

- *"Claude may still be running on WINDOWS-PC."* (it went off less than 12 minutes ago without saying
  so): **Start a copy** continues it as a new conversation, **Continue anyway** takes it over.
- *"This conversation changed on both computers."*: **Continue WINDOWS-PC's version as a new
  conversation**, or **Keep this computer's version**. The other version is kept as a copy either way.
- A row whose conversation already runs in a terminal here says *"Continue in your terminal build"*.

When the other computer is on:

- Its section is **Running on MACBOOK**, read only. A Claude row has **Ask MACBOOK to hand it over**.
  MACBOOK then shows *"WINDOWS-PC asks to continue this conversation."* with **Hand over** and **Keep
  here**. Hand over waits until Claude there is idle, exits it and sends its last messages; then the
  conversation continues here. Keep here answers *"MACBOOK keeps this conversation."*, with **Start a
  copy**.

Back on the first computer:

- After a restart, a Claude terminal waits until TermPocket has checked your server, and resumes its
  conversation by itself only when no other computer continued it. When your server cannot be reached
  it says *"Could not check if this conversation continued on another computer."* with **Continue
  here**.
- A Claude terminal whose conversation went on elsewhere shows *"Continued on MACBOOK at 14:05"* and
  **Take back**. Take back gets the newer conversation and resumes it here. If MACBOOK still runs it
  (*"MACBOOK is still running this conversation."*), choose **Ask MACBOOK to hand it over**, **Start a
  copy** or **Cancel**.
- If Claude still runs here, exit it first (type `/exit`), then press **Take back**: typing in both places
  makes two versions. If the conversation changed on both computers, you choose the version as for
  Continue.
- A computer that slept while its Claude was working gets one Esc when the conversation went on
  elsewhere: *"This conversation continued on MACBOOK at 14:05. Claude here was stopped mid-step."* with
  **Take back** and **Keep both**. Keep both keeps this computer's version too (*"This copy's
  conversation stays on this computer only."*) and lets its project upload again.
- When WINDOWS-PC comes back while you work in the copy with terminals you continued there, the window
  does not move: choose **Stay here**, or **Open WINDOWS-PC in a new window**. The continued terminals keep
  running either way.

Worktrees:

- Source Control lists **Other worktrees of this repository** (closed until you open it), each with its branch, its changes and its
  commits not pushed. **Open** opens that worktree in a window of its own.
- A terminal inside a linked worktree has a tab name like *"server · worktree app-fix"*.

Good to know:

- Continue, Take back and the hand-over are in the desktop app only. The website shows the last output,
  read only.
- Terminal output is kept only while that setting is on. When it is off, the empty panel says so.
- A row from a device that is not one of your TermPocket computers says *"Not from WINDOWS-PC's
  TermPocket"* and cannot be continued.
- Only one computer writes a conversation at a time. Details: [security](security.md#terminals-and-claude-conversations-on-your-server-termpocket-24).

## Screen and Remote Desktop mode

Windows PCs only. On a Mac these features say they need Windows.

### Screen tab

- Monitor picker (each monitor, or **All displays** on a laptop), quality presets (Low / Medium / High,
  plus **HD** on a laptop), pinch-zoom and pan, fps and KB/s.
- **Touch mode:** tap = click, double-tap = double-click, long-press = right-click, long-press + drag =
  drag, two-finger vertical drag = scroll. **Trackpad mode:** drag moves a pointer, tap clicks,
  two-finger tap = right-click.
- Keyboard button for typing (Unicode text) and a special-keys row with Ctrl / Alt / Win.
- The PC's pointer is drawn as a marker on the picture.
- Streaming stops when you leave the tab or the app goes to the background.

### Remote Desktop mode (laptop)

Start it with the **Remote Desktop** button on the Screen tab, from the menu, or with **Ctrl+Alt+Enter**.

- **Full screen and keyboard lock:** the picture fills the screen. In Chrome and Edge, keyboard lock then
  also sends **Win, Alt+Tab, Esc, Ctrl+W, F5, Alt+F4** and so on to the PC instead of your laptop. The
  toolbar shows *Keys locked* when this is active.
- **Leaving:** **hold Esc** for about 2 seconds (Chrome's own exit), press **Ctrl+Alt+Break**, or click
  **Exit** in the toolbar. Leaving full screen also leaves Remote Desktop.
- **Keyboard:** keys are sent as physical key presses, so the PC's own keyboard layout applies (like RDP).
  Held keys repeat. Ctrl+Alt+Del can't be sent by any app; the toolbar has **Task Manager**
  (Ctrl+Shift+Esc), **Win** and **Alt+Tab** buttons instead.
- **Mouse:** moves, all three buttons, drag and drop, and the wheel (vertical and horizontal). *Hide local
  cursor* in the toolbar settings shows only the PC's pointer marker.
- **Nothing stays stuck:** when the window loses focus, the tab is hidden or you leave the mode, the app
  tells the PC to release every key and button it holds. The agent does the same when the connection
  drops.
- **View:** *Fit* (letterboxed), *Fit width* or *1:1 pixels*. In 1:1, holding the mouse at a window edge
  scrolls the picture.
- **Display:** pick a monitor or **All displays**. The quality menu has its own default for Remote
  Desktop (HD).
- **Clipboard sync** (HTTPS only, on by default, toggle in the toolbar settings or the menu):
  - when the Remote Desktop view gets focus and your laptop's clipboard text has changed, it is copied to
    the PC;
  - about 300 ms after you press Ctrl+C or Ctrl+X in Remote Desktop, the PC's clipboard text is copied to
    your laptop;
  - the browser asks once for permission to read the clipboard. If you refuse, only sync stops. The
    toolbar's **To PC** / **From PC** buttons copy by hand.
- Without full screen (if the browser refuses it) the mode still works in the window, but browser
  shortcuts and Esc stay on the laptop.

Remote Desktop sends everything you type to the PC, passwords included. Turn clipboard sync off if you keep
secrets on the laptop's clipboard.

## System

Windows PCs only. On a Mac these features say they need Windows.

- **Info cards:** host name, user, Windows version, uptime, CPU model and load, memory, battery (on
  laptops), IP addresses, monitors.
- **Processes:** search, sort by memory / CPU / name, kill (confirmed).
- **Power:** lock, sleep, hibernate, sign out, restart, shut down, each confirmed. Restart and shut down
  wait 30 s and can be cancelled from the phone (*Cancel shutdown*) or with `shutdown /a` on the PC.
- **Clipboard:** read the PC's clipboard text to the phone, or send text to it.
- **Open on PC:** a URL, file, folder or program, opened with its default handler.

## Monitor: tray icon, dashboard, self-test

Two things tell you at a glance whether your phone can reach the PC. Both work only on this PC.

### Tray icon (TermPocket Monitor)

> Old 1.x agent only. The desktop app has its own tray icon (menu bar on a Mac) with the *Phone access*
> line, *Pair a device…*, *Start at login*, *Check for Updates…* and the two Quit items. The dashboard and
> the self-test below work with both.

`scripts\install-autostart.ps1` starts it at logon (scheduled task "TermPocket Monitor"; `-NoMonitor`
skips it). Start it by hand with `scripts\start-monitor.cmd`. It checks the agent every 5 s and the public
address every 60 s (every 20 s while that fails).

| Dot | Meaning |
|---|---|
| **Green** | The agent runs and your phone can reach it. With the relay: it's connected and the public URL answers. The tooltip shows how many phones are connected. |
| **Amber** | The agent runs, but something on the way is broken: the relay is disconnected, the public URL doesn't answer, or the screen / keyboard helper crashed. Hover for the reason. |
| **Red** | The agent isn't running (or doesn't answer twice in a row). |
| Gray | Checking (just started). |

**Notifications** pop up when the agent stops or starts again; the relay is lost or restored; the public
URL stops or starts answering; a **new device** connects (an address not seen in the last 24 h — your own
phone reconnecting does not count); someone fails to pair (with the count and their IP address). The same
notification is never repeated within 30 s.

**Left-click** (or click a notification) opens the dashboard. **Right-click** menu: status lines (Agent,
Public, Phones, VS Code windows, Terminals host), **Open Monitor**, **Run self-test**, **Restart / Stop /
Start agent** (these end only the agent — terminals keep running in the terminals host), **Open log
file**, **Open pairing page**, **Open phone link**, **Exit monitor**.

`scripts\start-monitor.cmd -Once` prints the current state in the console instead (exit code 0 = green,
1 = amber, 2 = red; add `-Json` for JSON). The monitor's log is `%APPDATA%\TermPocket\monitor.log`. It never
reads the pairing token or the relay key.

### Dashboard

Open **http://127.0.0.1:8765/monitor** on the PC (or left-click the tray icon). It refreshes every 2 s:

- a banner: **ALL GOOD**, **DEGRADED** (with the reason) or **DOWN**, plus a 30-minute timeline;
- the agent (version, uptime, PID, address), public access (relay connected since, sessions, reconnects,
  last error), the terminals host, the Windows helper and security (failed logins, locked-out addresses);
- connected phones and laptops (IP, relay or direct, how long, which terminals they have open, whether
  they watch the screen), VS Code windows, terminals and screen streams;
- the last 200 log lines with level and text filters. Tokens and keys are removed from them.

### Self-test

**Run self-test** (dashboard or tray menu) does what a phone does, in at most 15 s:

1. the local agent answers `/healthz`;
2. a local WebSocket logs in with the real token and gets `sys.info` back;
3. the public address answers `/healthz` (with the relay: `pcOnline: true`);
4. a WebSocket to the **public** address logs in and gets `sys.info` back — the whole internet path.

Steps 3 and 4 are skipped when no relay or `publicUrl` is set. The self-test's connections are not listed
as phones.

## Autostart

> Old 1.x agent only. The desktop app starts at login by itself; turn it on or off with **Start at login**
> in its tray menu.

```powershell
powershell -ExecutionPolicy Bypass -File scripts\install-autostart.ps1
```

- Registers a per-user scheduled task **TermPocket Agent** that starts the agent hidden at logon (in your
  desktop session, which screen capture and input need) and restarts it if it crashes.
- If the task can't be registered it falls back to a Startup-folder shortcut; `-StartupFolder` forces
  that. `-NoStart` only registers. `-NoMonitor` skips the tray icon.
- The log goes to `%APPDATA%\TermPocket\agent.log` (rotated at 5 MB).
- `scripts\uninstall-autostart.ps1` removes the autostart, closes the monitor and stops the agent and the
  terminals host (asking first while terminals still run). `-KeepTerminals` leaves the terminals host
  running, `-KeepRunning` leaves the agent running.

## Configuration

`%APPDATA%\TermPocket\config.json` (macOS: `~/Library/Application Support/TermPocket/config.json`; set
`TERMPOCKET_HOME` to use a different folder):

| Key | Default | Meaning |
|---|---|---|
| `port` | `8765` | Agent port (env `TERMPOCKET_PORT`). |
| `host` | `127.0.0.1` | Bind address (env `TERMPOCKET_HOST`). Keep the loopback default when you use `tailscale serve`. |
| `token` | random | Master token (legacy pairing link). Delete the key and restart to generate a new one; this unpairs every phone paired with the old link. Devices paired with a code are not affected: revoke them in Welcome › Devices. |
| `defaultShell` | `powershell.exe` | Shell for new terminals. |
| `scrollbackBytes` | `262144` | No effect with the TermPocket app (its terminal host keeps the scrollback); older agents only. |
| `screen` | `{fps: 2, quality: 50, maxWidth: 1280}` | Default screen-stream settings. |
| `publicUrl` | – | Base URL used in the pairing link and QR (env `TERMPOCKET_PUBLIC_URL`). |
| `allowedHosts` | – | Extra host names (or URLs) you open the agent by, e.g. `["mypc.lan"]`. IP addresses, `localhost`, `*.ts.net`, this PC's name, `publicUrl` and the relay URL are always allowed. |
| `ptyHost` | `true` | No effect with the TermPocket app; older agents only: `false` ran terminals inside the agent. |

`%APPDATA%\TermPocket\relay.json` enables the [self-hosted relay](relay.md).
`%APPDATA%\TermPocket\devices.json` lists the devices paired with a code (names and token hashes, never the
tokens) and whether legacy pairing is on; manage it in Welcome › Devices rather than by hand.

The VS Code extension's settings are `termpocket.agentUrl`, `termpocket.configPath`,
`termpocket.liveBufferKB` and `termpocket.terminalSnapshot`. Put them in your **User** settings: VS Code
ignores them in workspace settings, so an opened project can't redirect the extension.

Logs of the desktop app: `%LOCALAPPDATA%\TermPocketData\logs\` (macOS:
`~/Library/Application Support/TermPocket/data/logs/`): `engine.log`, `host.log`, `services.log` and
`ptyd-<version>.log`. Old 1.x agent: its console, or `%APPDATA%\TermPocket\agent.log` and `ptyhost.log`.
`TERMPOCKET_DEBUG=1` turns on verbose logging.

## Bandwidth (screen streaming)

The screen view is the only part that uses a lot of data. Terminals, files and system info use very little.

| Preset | fps | JPEG quality | Width |
|---|---|---|---|
| Low | 1 | 35 | 960 px |
| **Medium** (phone default) | 2 | 50 | 1280 px (typically 20–80 KB per frame) |
| High | 4 | 65 | 1920 px |
| **HD** (laptop and Remote Desktop default) | 10 | 65 | 1920 px |

- Only changed frames are sent, plus one keep-alive frame every 5 s.
- At most 2 frames are in flight per client, so a slow link slows the stream instead of queueing it.
- Streaming stops when you leave the Screen tab or the app goes to the background.
- On mobile data, prefer Low.

**HD and Remote Desktop.** A full-HD frame is about 140–180 KB. When the picture changes all the time
(video, scrolling, a game), HD needs up to about **1.8 MB/s (≈ 15 Mbit/s)** at the full 10 fps. A mostly
still desktop (typing, code) needs a small fraction of that. Measured with two 1920×1080 monitors and a
video playing:

| Stream | fps | Data | Avg frame |
|---|---|---|---|
| HD, one 1920×1080 monitor | 10 | 1.4–1.8 MB/s | 140–180 KB |
| HD, All displays (3840×1080 scaled to 1920×540) | 10 | 1.1–1.3 MB/s | 110–127 KB |
| HD, still desktop (only the clock / a cursor blinks) | 0.2–1 | < 0.2 MB/s | – |

On hotel Wi-Fi or a phone hotspot, switch Remote Desktop to **High** or **Medium**; the latency in the
toolbar (`… ms`) tells you when the link is the bottleneck. **All displays** sends both monitors in one
frame at half the height each — less data than one full-HD monitor, but smaller text.

## Updating the desktop app

The TermPocket app for Windows and macOS updates itself, and an update never ends your terminals. You never
need to uninstall it or run an installer yourself.

- **It checks by itself** 30 seconds after it starts and then every 6 hours. To check now, choose
  **Check for Updates…** in the tray (menu bar) menu, or *TermPocket: Check for Updates...* in the
  command palette (Ctrl+Shift+P / ⇧⌘P). To stop the automatic checks, clear **Check for updates
  automatically** on the Welcome page (This PC).
- **A new version downloads in the background.** TermPocket only installs packages signed with the
  project's key. The app needs no Node.js, so a download is small: about 17 MB on Windows and 20 MB on a
  Mac.
- **The update window.** When the download is done, a small **TermPocket update** window says
  "TermPocket x.y.z is ready." and "You have …", with **What's new** (the main changes of that version)
  and two buttons:
  - **Update now**: open editors back up their unsaved changes, TermPocket quits as with **Quit
    (terminals keep running)**, installs the update and starts again with the same terminals; the
    editor window opens again if it was open. The window says "Updating TermPocket… It opens again by
    itself. Your terminals keep running."
  - **Later**: nothing happens now. The tray menu shows **Update to x.y.z…** and the editor window's
    status bar shows **Update to x.y.z**: click one of them (or *TermPocket: Update TermPocket...* in the
    command palette) to open the window again.

  The window opens by itself once per version, and only when no editor window is open (it does not take
  the focus). With an editor window open, a notice "TermPocket x.y.z is ready. Your terminals keep running
  when you update." appears there instead, with **See Update**.
- **Update by itself from now on.** Tick this box in the update window, and TermPocket installs the next
  updates without asking: when you have not pressed a key or clicked in any TermPocket window for 2
  minutes, or at the next start. It never restarts while you type, never during a move from the 1.x
  agent, and never while the editor window has unsaved changes that it cannot back up (for example in
  a folder of another computer that is off): then it waits for you. Your terminals keep running; a
  phone that is connected at that moment reconnects after a few seconds. Afterwards the windows
  that were open open again, and they do not take the focus from the app you work in. The box is
  off at first; untick it to choose the time yourself again.
- **If an update does not work**, the window shows what went wrong in plain words, with **Try again**.
  An update that did not install is not tried again by itself; you still have the version you had.
- **On Windows** the update installs quietly: no installer window, no questions, and nothing is
  uninstalled first. TermPocket starts again by itself (if an update cannot be installed, the version you
  had starts again).
- **On macOS** the app is replaced in place. macOS may ask again for keychain and folder access, as after
  every update of this ad-hoc signed app.
- **With your own relay** (relay 1.5), your computers get their updates from your server: the relay keeps
  a copy of each new version and tells every connected computer at once, so they do not wait up to 6
  hours, and they download it from your server. GitHub stays the fallback. See
  [Updates through your server](relay.md#updates-through-your-server-relay-15-termpocket-24).
- **Installing by hand works too.** On Windows, running a newer `TermPocket_<version>_x64-setup.exe`
  installs over the old version: no "uninstall first" question, settings and terminals stay. (The
  question still comes for the same version and for an older one.) On macOS, drag the new
  TermPocket to Applications and choose **Replace**.

## Upgrading from VS Control

TermPocket was called VS Control before 1.0. This section is about the 1.x agent; to move a VS Control
install into the desktop app, see the [README](../README.md#upgrading-from-vs-control). With the 1.x agent
nothing needs to be paired again:

- **Settings and pairing:** on its first start the agent copies the settings from the old folder
  `%APPDATA%\VSControl` (`config.json` with the pairing token, `relay.json`) to `%APPDATA%\TermPocket`.
  The old folder is left alone; delete it when you no longer need it.
- **Autostart:** run `scripts\install-autostart.ps1` again. It stops and removes the old "VS Control
  Agent" / "VS Control Monitor" tasks and launchers and registers "TermPocket Agent" / "TermPocket Monitor".
- **VS Code extension:** install the new one (`termpocket.vsix`, ID `ehabmansour1.termpocket`) and
  uninstall the old one (`code --uninstall-extension vscontrol-local.vscontrol`). Old `vscontrol.*` user
  settings are still read, and a default terminal profile of "VS Control (mirrored)" becomes "TermPocket
  (mirrored)". Agent and extension must both be the new version (their handshake changed).
- **Phone / laptop app:** just reload it. It keeps its saved token and settings.
- **Environment variables:** `TERMPOCKET_*`; the old `VSCONTROL_*` names still work.
- Terminals that were running in the old version's terminals host keep running until they exit, but
  TermPocket starts its own host and does not show them.
