# Troubleshooting TermPocket

Start with the tray menu (menu bar on a Mac): its *Phone access* line says whether phones can reach this PC.
The dashboard at `http://127.0.0.1:8765/monitor` on the PC shows more, and **Run self-test** there checks the
whole phone path step by step. (The old 1.x agent has a green / amber / red tray icon instead.)

- [Installing](#installing)
- [Pairing and connecting](#pairing-and-connecting)
- [Tailscale](#tailscale)
- [VS Code](#vs-code)
- [Terminals](#terminals)
- [Screen and Remote Desktop](#screen-and-remote-desktop)
- [Laptop browser](#laptop-browser)
- [Agent and autostart](#agent-and-autostart)
- [Mirror and working when the PC is off](#mirror-and-working-when-the-pc-is-off)
- [Relay](#relay)
- [Logs and reporting a bug](#logs-and-reporting-a-bug)

## Installing

| Symptom | Fix |
|---|---|
| "Windows protected your PC" | The installer is not signed. Click **More info** → **Run anyway**. |
| macOS: "Apple could not verify “TermPocket” is free of malware…" | Click **Done**, then **System Settings → Privacy & Security → Open Anyway**. (macOS 14 and older: right-click the app → **Open** → **Open**.) Or run `xattr -cr /Applications/TermPocket.app`. |
| macOS: "TermPocket is damaged and can't be opened" | Run `xattr -cr /Applications/TermPocket.app` once in Terminal. |
| macOS asks again for keychain or folder access after an update | Expected: the app is not notarized, so macOS asks again. Click **Always Allow**. |

## Pairing and connecting

| Symptom | Fix |
|---|---|
| The phone shows the pairing screen again | The token changed or was mistyped. Open the pairing link again (`http://127.0.0.1:8765/pair` on the PC, or tray › **Pair a device…**). |
| "Offline / reconnecting" on the phone | Is Tailscale connected on **both** devices? Is TermPocket running (tray icon, or `http://127.0.0.1:8765/healthz` on the PC)? Run `tailscale serve status`. Then **Run self-test**. |
| Pairing fails with "too many attempts" / close code `4429` | 10 wrong tokens from that address in 10 minutes. Wait 10 minutes (or restart TermPocket) and use the current link. |
| Browser shows `421 Misdirected Request` | You opened TermPocket by a host name it doesn't know (DNS-rebinding protection). Use the `*.ts.net` name or the IP address, or add the name to `allowedHosts` in `config.json` and restart TermPocket. |
| `403` when opening a WebSocket | The page was served from another origin (another site or port). Open the app from TermPocket's own address. A reverse proxy in front of TermPocket must keep the original `Host` or send `X-Forwarded-Host`. |
| `/pair` says 404 | It only opens directly on the PC (`http://127.0.0.1:8765/pair`), never through Tailscale or the relay. |
| Can't install the app / no offline start | You opened `http://…`. Installing needs HTTPS: the `https://<pc>.<tailnet>.ts.net` address from `tailscale serve`, or your relay's `https://` address. |
| The QR code shows `http://127.0.0.1:8765` | TermPocket didn't find `tailscale serve`. Run `tailscale serve --bg 8765`, then quit TermPocket from the tray and start it again — or set `"publicUrl"` in `config.json`. |
| The pairing screen refuses my code | Use the 10-character code from **Pair a device…**. Upload/Get sync codes and 38-character computer codes are for Welcome › PCs › Add a PC in the desktop app, not for the phone. |

## Tailscale

| Symptom | Fix |
|---|---|
| `tailscale serve` fails | Turn on **MagicDNS** and **HTTPS Certificates** in the [admin console → DNS](https://login.tailscale.com/admin/dns), then run `tailscale serve --bg 8765` again. If it prints a link to enable Serve, open it and approve. |
| "Tailscale is installed but not connected" | Open the Tailscale app on the PC and log in (or run `tailscale up`). |
| The phone can't open `*.ts.net` | Tailscale on the phone must be connected (VPN key icon) and signed in to the same tailnet. Check `tailscale status` on the PC lists the phone. |
| It worked, then stopped after a reboot | `tailscale serve --bg` persists; check `tailscale serve status`. If empty, run `tailscale serve --bg 8765` again. |
| To undo the Tailscale setup | `tailscale serve reset` (removes this PC's `tailscale serve` settings). |

## VS Code

| Symptom | Fix |
|---|---|
| A VS Code window is missing on the phone | Check its status bar item (`TermPocket` = connected) and the **TermPocket** output channel. The extension reads `%APPDATA%\TermPocket\config.json`; set `termpocket.configPath` (user settings) if TermPocket uses another `TERMPOCKET_HOME`. On a Mac, set it to `~/Library/Application Support/TermPocket`: the extension does not look there by itself. |
| Status bar says the server "could not prove it is the TermPocket agent" | Something else answers on the agent port, or agent and extension are from different versions (VS Control vs TermPocket). Update both and restart TermPocket. |
| The phone says the extension is too old for a feature | Install `termpocket-1.0.0.vsix` from the [1.0.0 release](https://github.com/ehabmansour1/TermPocket/releases/tag/v1.0.0) and reload the VS Code window. |
| Source Control shows nothing | The window has no Git repository, Git is disabled, or it is a remote window (Git runs on the remote side). |
| Files open read-only | They are not valid UTF-8 (shown decoded as Windows-1252), or larger than 2 MB. |

## Terminals

| Symptom | Fix |
|---|---|
| Live view of a VS Code terminal says "typing only" or stays empty | Its output can't be read: no shell integration in that terminal (next row), or the program was started before the extension was watching (e.g. a terminal restored after a VS Code reload). Start the program again, or make new terminals phone-visible (mirrored). In many full-screen apps **Ctrl+L** (button in the note) or resizing the VS Code terminal panel makes them redraw. |
| No command history / exec falls back to "sent as text" | Shell integration isn't active. Windows PowerShell 5.1 blocks VS Code's (signed) shell-integration script under the default **Restricted** policy: run `Set-ExecutionPolicy -Scope CurrentUser RemoteSigned`, or use PowerShell 7 (`pwsh`), or a mirrored terminal. cmd.exe has no shell integration. |
| The terminal panel flashes on the PC when I open a terminal | That is the snapshot (VS Code's *Select All* + *Copy*, clipboard restored). Turn it off with `termpocket.terminalSnapshot: false`. |
| "terminal host is reconnecting; try again in a moment" | The app's services are reconnecting to the terminal host (termpocket-ptyd) (with the standalone agent or the 0.8 app: also the agent to the services); it takes a second or two. Your terminals keep running meanwhile. If it stays, look at the terminal host's log (below) and the dashboard's *Terminals host* card. |
| "terminals need the TermPocket app" | Terminals live in the desktop app's terminal host. An agent started on its own (`npm start`, the old autostart) has no terminals: start the TermPocket app instead. |
| No terminals at all; the dashboard (`/status` → `ptyHost.mode`) says "none" with an error | termpocket-ptyd could not start (antivirus quarantine, blocked process creation). Since desktop app M6b there is no Node terminal host to fall back to, so terminals need ptyd. See the ptyd log below; allow `%LOCALAPPDATA%\TermPocketData\runtime\ptyd-<version>\termpocket-ptyd.exe` in your antivirus if it was quarantined, then restart the app. (An older app showed "node" here and ran terminals that did not survive a reboot.) |
| Terminals came back after a restart, but did not run my program again | By design: only the shell (in its last folder) and a Claude Code conversation are started again, never the command a terminal was running (a dev server, `ssh`, a script). The old output is kept above the "Ended by restart" line. |
| Terminals stay greyed out ("dormant") after a restart | The setting *after a restart* is "ask", the terminal could not be restarted (it ran a program, not a shell), or more than 32 came back at once. Open it and choose **Restart**, or **Remove** it. With the default setting ("all") terminals restart by themselves. |
| After going back to an older TermPocket, a restarted terminal shows as ended | The older app saw the terminal end before termpocket-ptyd restarted it; it shows it as exited until the older app reconnects (quit and start it again), or remove it. |
| A terminal started after a reboot is in the wrong folder | ptyd uses the last folder it knew: from the PowerShell prompt (when `terminalShellIntegration` is on) or from the shell process (`terminalCwdProbe`). With both off, or in a folder that no longer exists, it starts in the shell's start folder, else your home folder. |
| The terminal history folder is large | `%LOCALAPPDATA%\TermPocketData\sessions` holds each terminal's output, compressed: at most 16 MiB per terminal and 1 GiB in total; dormant terminals are removed after 30 days (and beyond 64). Removing a terminal deletes its history. Set `"terminalHistoryOnDisk": false` in `config.json` to keep no output on disk (a restart still brings back the shell, folder and Claude conversation). |
| I want to uninstall TermPocket and remove my terminals | Uninstalling never ends terminals (an update runs the uninstaller too, and must never end them): running terminals keep going until they end, and `%LOCALAPPDATA%\TermPocketData` stays. **Before uninstalling**, use tray → **Quit and end all terminals**: it ends every terminal and deletes their history. Then delete `%LOCALAPPDATA%\TermPocketData` if you want nothing left. |
| Terminal config keys | `defaultShell` (the shell of new terminals). `terminalShellIntegration` (default `true`): the PowerShell prompt reports the current folder. `terminalCwdProbe` (default `true`): the terminal host reads a shell's current folder from its process. `terminalHistoryOnDisk` (default `true`). `scrollbackBytes` and `ptyHost` no longer have an effect. |
| Garbled full-screen app after old output was trimmed | Press Ctrl+L in it, or resize the terminal. |

## Screen and Remote Desktop

| Symptom | Fix |
|---|---|
| Screen is black or frozen | A UAC prompt or the lock screen (the secure desktop) can't be captured. Streaming resumes after it closes. |
| Clicks or keys don't reach an app | Windows blocks input into apps running **as administrator** while TermPocket is not elevated (UIPI). |
| The stream is slow or laggy | Pick a lower preset (Medium / Low). The toolbar latency (`… ms`) tells you when the link is the bottleneck. |
| Win / Alt+Tab / Esc act on the laptop | Keyboard lock needs full screen, Chrome or Edge, and HTTPS. The toolbar shows *Keys locked* when it is active. |
| Clipboard doesn't sync | Needs HTTPS and the browser's clipboard permission (site settings → Clipboard). The toolbar's **To PC** / **From PC** buttons copy by hand. |
| Stuck key on the PC | Leave and re-enter Remote Desktop, or focus another window: the app releases every held key and button. |
| Where are the helper's lines? (desktop app) | From M6b the app runs the screen / input helper itself: its `[winhelper]`, `[system]` and `[screen]` lines are in the app's `engine.log` (`%LOCALAPPDATA%\TermPocketData\logs\`), and the dashboard's log shows them too. The helper files are in the `helper` folder of the app's install folder (`winhelper.ps1`, `winhelper.cs`); if security software blocks `Add-Type`, allow that folder. |
| "the windows helper is only available on Windows" (Mac) | By design: the screen, input, process, power and clipboard features need the Windows helper. On a Mac, `sys.info` works (no battery or monitors), the rest answers this error. |
| Nothing happens on the PC, and the log says `[dryrun] input.mouse …` | The agent runs in dry-run mode (`TERMPOCKET_DRYRUN_INPUT=1`, or demo mode): input, power, `proc.kill`, clipboard writes and `sys.open` are logged as `[dryrun] <method> <params>` instead of executed. Unset the variable (and `TERMPOCKET_DEMO`) and restart. |

## Laptop browser

| Symptom | Fix |
|---|---|
| Ctrl+Shift+T / Ctrl+Tab / Ctrl+W act on the browser | A normal tab keeps these. Install TermPocket as an app (install icon in the address bar), or use the **+** button. |
| The phone layout shows on a laptop | The desktop layout needs ≥ 900 px and a mouse or trackpad. Menu → **Layout** → *Desktop*. |
| The Code tab is a plain split view, not the workbench | Monaco is missing from `web/vendor/monaco` — run `npm install` in `agent/`. |

## Agent and autostart

| Symptom | Fix |
|---|---|
| Tray says *Phone access: restarting…* (desktop app) | The app's front door could not start. `engine.log` (`%LOCALAPPDATA%\TermPocketData\logs\`, macOS `~/Library/Application Support/TermPocket/data/logs/`) says why in a `front door stopped: …` line, e.g. `port 8765 on 127.0.0.1 is already in use` (next row) or `cannot load config: …` (a damaged `config.json`: fix the JSON). The app tries again after 1, 2 and 5 seconds, then every 30 seconds, so fixing the cause is enough; terminals keep running meanwhile. |
| "port 8765 is already in use" | Something else listens on the port: another agent (maybe the old autostart one: tray → *Stop agent*), a second TermPocket app (another user's session, a portable copy), or another program. In the desktop app this is the `front door stopped: port 8765 on 127.0.0.1 is already in use` line in `engine.log` and the tray's *Phone access: restarting…*; once the port is free the app takes it by itself. `netstat -ano \| findstr :8765` (macOS: `lsof -nP -iTCP:8765`) shows who holds it. Or set `TERMPOCKET_PORT` to use another port. |
| Tray says *Phone access: by the previous TermPocket agent* (desktop app) | The PowerShell install's agent still serves your phones (you have not moved to the app yet, or chose **Revert**). The app leaves the port to it. **Move** on the Welcome page moves everything to the app. |
| Is the app's server running? I see no `node.exe` (desktop app) | From M7 the app runs no Node.js: `TermPocket.exe` (`TermPocket` on macOS) itself serves port 8765, so Task Manager shows no `node.exe` for it, and a firewall prompt (only with `"host": "0.0.0.0"`) names TermPocket. Check `http://127.0.0.1:8765/healthz` and the dashboard. A `node.exe` that is still there belongs to something else (VS Code, the standalone agent). |
| An `engine-<version>` folder stays in `%LOCALAPPDATA%\TermPocketData\runtime\` (desktop app) | Up to 0.8 the app ran its Node engine from there; from M7 the app removes those folders at every start. It keeps one while a terminal host of an older install still runs from it (`host.log`: `runtime: kept engine-<version> (a terminal host still runs from it)`); it goes at the next start after that host's last terminal has ended. `runtime: kept engine-<version> (…)` with another reason means a file in it was in use: it is tried again at the next start. |
| Run the app's server by hand, to see its messages (desktop app) | The running app can stay open: this uses temporary folders and a free port. Windows, in a new PowerShell window: `$d = "$env:TEMP\tp-diag"; $env:TERMPOCKET_PORT = "0"; '' \| & "$env:LOCALAPPDATA\TermPocket\TermPocket.exe" engine --managed --home "$d\home" --data "$d\data" 2>&1 \| ForEach-Object { "$_" }` (Windows PowerShell 5.1 starts a program only after the input piped into it is complete, so this run gets one empty line, starts, prints its first lines and stops by itself within seconds). macOS: `d=$(mktemp -d); TERMPOCKET_PORT=0 /Applications/TermPocket.app/Contents/MacOS/TermPocket engine --managed --home "$d/home" --data "$d/data"` (stop it with Ctrl+D). It prints the status lines of PROTOCOL.md §10.3 (`ready` with the port or `fatal` with the reason; on macOS, while it runs, also `relay` and `tailscale`) and its log lines; it never reads your sync key, starts no terminal host (that needs `--ptyd`) and does not touch your real settings or terminals. Delete the folder afterwards. |
| (old 1.x agent) "Node.js was not found on PATH" / "Node.js 20+ is required" | Install Node.js 20 or newer from nodejs.org (or use the release zip), then run the script again. |
| (old 1.x agent) The scheduled task can't be created | `install-autostart.ps1` falls back to a Startup-folder shortcut by itself; `-StartupFolder` forces it. |
| (old 1.x agent) Tray icon is amber: "helper" | The screen / input helper (PowerShell) crashed; it restarts on the next request. If it keeps failing, check the log; some security software blocks `Add-Type`. |
| (old 1.x agent) Tray icon is amber but everything works | An older agent without `/status` is running: restart it. |
| (old 1.x agent) Agent console window closed by accident | Use the autostart (hidden), or start it again with `scripts\start-agent.cmd`. |

## Mirror and working when the PC is off

| Symptom | Fix |
|---|---|
| "your server does not keep copies for your other computers yet: update the relay to 1.3" | Update your relay: [Updating to relay 1.3](relay.md#updating-to-relay-13-the-vault). |
| *Keep a copy of every project* says the sync key is missing or different | Enter the same sync code on both computers (Welcome › Upload/Get › **Enter sync code…**), then turn it on again. |
| "WINDOWS-PC does not use a relay" | Copies go through a relay that both computers use. Set one up on that PC first. |
| A project shows *skipped: it has no remote to clone from* | Only Git projects with a remote (for example GitHub) are copied. |
| A project shows *needs a sign-in* | Add a GitHub token on the copying computer (*Git: Add GitHub Token...*), or sign in GitHub CLI there. |
| An offline computer's terminals show no last output | This needs the sync code, relay 1.3 and `"terminalHistoryOnDisk"` left on in `config.json` on that computer. |
| The website does not offer the Mac when the PC is off | Pair the browser with the Mac (Mac: **Pair a device…**; website: Menu › Computers › **Add a computer…**). *Keep a copy of every project* must be on. |
| The other device does not follow the folder | Update TermPocket on the PC: the mirror needs 2.0. |
| "Update TermPocket on WINDOWS-PC to 2.4 first." | Continuing terminals and Claude needs 2.4 on both computers. Update the PC, or choose **Copy its projects only** for the 2.3 copies. |
| "WINDOWS-PC must be on to set this up." | Both computers must be on during the setup of [Keep working when a computer is off](user-guide.md#keep-working-when-a-computer-is-off). |
| "This is not WINDOWS-PC's sync code (it uses key bdf3 01ef)." | Type the code that WINDOWS-PC shows in its setup dialog (7 groups of 4). |
| "Your server needs relay 1.3 or newer for terminals and Claude." / "Update your server to relay 1.5 to keep more conversations." | [Update the relay](relay.md#updating-to-relay-15-short-lived-records) with `termpocket-relay-2.4.0.tar.gz` or newer. |
| "Terminal output is not kept on your server." | That computer was set up with **Files only**. There, press **Turn off** on the card *Keep working when a computer is off*, then **Set up** again and choose **Turn on**. |
| "Claude may still be running on WINDOWS-PC." | WINDOWS-PC went off without saying so less than 12 minutes ago. **Start a copy** continues as a new conversation; **Continue anyway** takes it over. |

## Relay

See [relay.md → Troubleshooting](relay.md#troubleshooting-the-relay).

- **Where the relay lines are (desktop app).** From M6 the app runs the relay client itself: its `[relay]`
  and `[sync]` lines are in the app's `engine.log` (`%LOCALAPPDATA%\TermPocketData\logs\`, macOS
  `~/Library/Application Support/TermPocket/data/logs/`), and the dashboard's log shows them too, as before.
- **`nodeFallback` has no effect any more (desktop app from M7).** The 0.8 app (M6) bundled a Node engine,
  and `"nodeFallback": ["relay"]` / `["helper"]` in `config.json` made that engine run the relay client or
  the screen / input helper again for a diagnosis. From M7 the app has no Node engine: it ignores the setting
  and logs `config.json nodeFallback has no effect any more: the app runs every part` in `engine.log` at
  start. Remove it from `config.json` (`%APPDATA%\TermPocket\config.json`, macOS
  `~/Library/Application Support/TermPocket/config.json`) at any time. If the app's relay client or helper
  misbehaves, report it with the `[relay]`, `[sync]` or `[winhelper]` lines of `engine.log`.

## Logs and reporting a bug

- Old 1.x agent: `%APPDATA%\TermPocket\agent.log` (autostart) or its console; `TERMPOCKET_DEBUG=1` for verbose logs.
- Terminal host (termpocket-ptyd): `%LOCALAPPDATA%\TermPocketData\logs\ptyd-<version>.log` (macOS:
  `~/Library/Application Support/TermPocket/data/logs/`); the Node terminal host of older versions:
  `%APPDATA%\TermPocket\ptyhost.log`. The desktop app's front door (the server phones and VS Code talk to,
  with its relay client, Upload/Get and screen / input helper): `engine.log` in the same `logs` folder (the
  name is kept from the Node engine of 0.8); the app itself (start, stop, moves, runtime clean-up):
  `host.log`; its file services: `services.log`.
  1.x tray monitor: `%APPDATA%\TermPocket\monitor.log`.
- VS Code: the **TermPocket** output channel.
- The dashboard shows the last 200 log lines with secrets removed.

When you [open an issue](https://github.com/ehabmansour1/TermPocket/issues/new/choose), include the versions,
what you did, what happened, and the relevant log lines. **Never paste your token, pairing link or relay
key** — the dashboard's log already hides them, raw files may not.
