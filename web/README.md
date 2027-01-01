# TermPocket — phone app (PWA)

Vanilla ES modules + CSS, no build step, no framework, no CDN. Served by TermPocket on the PC (the desktop
app's front door) from `web/` (or by the optional [relay](../docs/relay.md)) and talks to it over
`wss://<host>/ws` ([PROTOCOL.md](../PROTOCOL.md) §3–§4, §6). What it does for users: [docs/user-guide.md](../docs/user-guide.md);
how it fits with the other parts: [docs/architecture.md](../docs/architecture.md).

`vendor/` is not in git: `npm install` (or `npm run vendor`) in `agent/` fills it with xterm.js, Monaco and the
picture decoders.
Edit the files in place and reload — there is nothing to build. Check your change with
`node web/tools/check-refs.mjs --strict`, and bump `VERSION` in `sw.js` when the list of app-shell files
changes.

```
index.html            shell markup (top bar, 4 tab panels, tab bar, layer hosts)
app.js                entry: connection, tabs, status pill, menu, SW registration, viewport vars
styles.css            all styles (dark default, light variant via prefers-color-scheme)
sw.js                 versioned cache-first app shell (bump VERSION when the file list changes)
manifest.webmanifest  install metadata + icons
js/conn.js            WebSocket RPC client: auth-first, request/response, events, binary, backoff
js/pair.js            pairing screen (code or link), tokens per PC ("termpocket.token.<machine id>"), ?m= in
                      the address, #pair= / #token= links, the one-shot 4503 fallback for older PCs
js/machines.js        Computers: paired machines ("termpocket.machines"), health (/healthz?m=), switch (?m= + reload)
js/pairing-client.js  pairing codes (normalise, relay tag = SHA-256 with a pure-JS fallback), pairing links,
                      pair.exchange → device token (shared with the desktop app's "Add a PC")
js/device.js          this device's name, sent with auth and shown to other devices ("open on PHONE")
js/routes.js          routes to another PC (desktop app): Tailscale / relay / address, health, "offline since"
js/vsstate.js         shared live list of VS Code windows
js/terminals.js       Terminals tab (agent PTYs + per-window VS Code terminals)
js/termview.js        full-screen xterm view of an agent PTY (extra keys, sticky Ctrl/Alt, fit, command line)
js/termkeys.js        shared extra-keys row (sticky Ctrl/Alt) + command-line box for both terminal views
js/termlinks.js       links in a terminal: found in the buffer, opened with Ctrl+click (⌘+click), in both terminal views
js/termseq.js         stream positions of a terminal view (feature pty2)
js/termfix.js         repairs for terminal output on its way into xterm.js (ConPTY quirks, ring replays)
js/bidi.js            Arabic / right-to-left reorder and shaping of terminal rows (no DOM)
js/rtlview.js         right-to-left overlay over an xterm.js terminal (uses bidi.js)
js/vsterm.js          live view of an ordinary VS Code terminal (Live: xterm pinned to its size, raw input · History)
js/execlog.js         per-command history of a VS Code terminal (the live view’s History tab)
js/code.js            Code tab (window picker, files, search, tabs, problems, commands, save all)
js/editor.js          file editor (gutter, EOL-preserving save, open on PC)
js/images.js          pictures: type of a file, reading it in parts (fs.blob, git.blob), TIFF / HEIC decoders in a worker
js/imageview.js       picture viewer of both editors: fit, zoom, move, two pictures side by side
js/screen.js          Screen tab (binary JPEG frames → canvas, gestures, keyboard, HD / All displays, PC pointer)
js/rdp.js             Remote Desktop mode (§8.3): fullscreen, real mouse/keyboard → input.*, toolbar, clipboard sync
js/layout.js          desktop vs phone layout (matchMedia ≥ 900 px + pointer:fine → <html class="desk">), override
js/deck.js            tab strip + kept-alive panes for the desktop split views (terminals, editors)
js/system.js          System tab (info, processes, power, clipboard, open on PC)
js/ui.js              DOM builder, toasts, dialogs, sheets, back-button layers, ANSI renderer
js/icons.js           inline SVG icon set
js/wb/shell.js        desktop Code tab = VS Code workbench: title bar, activity bar, side bar host, panel and
                      status bar frames + registries, commands, key dispatcher, window switcher, module hook
js/wb/source.js       the workbench's source: where its folders, files, git and terminals come from
js/wb/backend.js      source "this machine": the PC's own folders, without VS Code
js/wb/source-vscode.js source "a VS Code window on the PC"
js/wb/base.js         codicons (Monaco's font), Seti-style file icons, context menu, dialog, notifications, quick pick
js/wb/explorer.js     EXPLORER: open editors + lazy folder tree, keyboard nav, inline new/rename, delete, decorations
js/wb/folders.js      folder picker, Recent, Clone, the switcher's X (remove a folder and end its terminals)
js/wb/tabs.js         editor tab strip (preview / pinned / dirty / drag) and breadcrumbs
js/wb/tabsync.js      live tabs of a shared folder (Mirror): 3-way merge of this device's tabs with the folder's state
js/wb/editor-monaco.js Monaco loader (AMD, lazy), Dark Modern theme, models per file, save with conflict check,
                      VS Code diagnostics as markers, diff vs HEAD, welcome watermark
js/wb/wb.css          workbench styles (VS Code Dark Modern), loaded with the workbench
js/wb/c-common.js     helpers of the modules below: codicons, fuzzy scoring with match positions, tree, menus, keys
js/wb/palette.js      quick input: Quick Open (Ctrl+P), Command Palette (Ctrl+Shift+P / F1, commands.list {withTitles}),
                      Go to Line (:), help (?), generic pickers / input boxes for the other parts
js/wb/wbterminal.js   TERMINAL panel view: the window's terminals as tabs (right), mirrored → termview.js, ordinary →
                      vsterm.js Live view (both embedded, Dark Modern colours / Consolas), "+" = terminals.create, trash = dispose
js/wb/devices.js      Devices card of the desktop app's Welcome page (rename / disconnect / revoke, legacy
                      pairing switch, pairing requests) + the "wants to connect" / "connected" notifications
js/wb/scm.js          SOURCE CONTROL view (git.status / show / stage / unstage / discard / commit) + shared git model
js/wb/gitgraph.js     Source Control › Graph (VS Code's Source Control Graph, pure functions)
js/wb/scm.css         styles of the Source Control view
js/wb/search.js       SEARCH view (file names via fs.search, tree / list)
js/wb/newrepo.js      New Repository… / Publish to GitHub… and the GitHub token commands
js/wb/sync.js         Upload / Get: the shared sync model and its helpers
js/wb/autosync.js     Continue on this Mac and auto-sync
js/wb/alwayson.js     work continues when the PC is off: copies of a PC's folders, the 30 s offline rule
js/wb/pcs.js          PCs card of the Welcome page (Add a PC, Keep a copy of every project)
js/wb/welcome.js      the desktop app's Welcome page
js/wb/welcome.css     styles of the Welcome page
js/wb/statusbar.js    status bar items (remote, branch / sync, Ln/Col, indentation, encoding, EOL, language, bell)
js/wb/panel.js        registerAll(wb) / register(wb) bootstrap of the modules above (each guarded)
js/wb/wbc.css         styles of those modules
vendor/monaco/vs/     Monaco's min/vs build (agent `npm run vendor`; desktop only, runtime-cached by sw.js)
vendor/images/        decoders for TIFF (utif2, pako) and HEIC (libheif-js) with their licences (agent
                      `npm run vendor`; loaded and cached on first use, only where the browser cannot decode)
icons/                icon.svg (hand-written) + PNGs generated by tools/make-icons.mjs
vendor/               xterm.js / xterm.css / addon-fit.js — filled by `npm run vendor` in agent/
tools/make-icons.mjs  regenerates icons/*.png (Node built-ins only)
tools/check-refs.mjs  static self-check: references, SW list, manifest/PNGs, import graph, syntax
```

Checks: `node web/tools/check-refs.mjs` (add `--strict` to require `vendor/*`).

## Behaviour notes (choices where the contract leaves room)

* **Rename (VS Control → TermPocket):** all saved state lives under `termpocket.*` localStorage keys. An inline
  script in `index.html` moves keys saved by the app before the rename (`vscontrol.*`: token, layout, …) to their
  new names once, before anything reads them; `sw.js` removes the old `vscontrol-*` caches and moves the old
  Monaco cache into the new one. The manifest `id` is unchanged, so an installed app updates in place.

* **Security:** every remote string is rendered via `textContent`/text nodes; the ANSI renderer
  builds spans with inline colour styles — no `innerHTML` with remote data anywhere.
* **Pairing (PROTOCOL §10.13):** the PC shows a one-time code (tray › Pair a device…). The pairing screen
  takes the code (or a `#pair=` / `#token=` link, or a raw token) and sends `pair.exchange` as the first
  frame on `/ws?pair=<tag>` (a relay with several PCs finds the PC that shows the code; the tag is a hash,
  so the code never reaches proxy logs). The PC asks its user; on Allow the device gets its own token,
  stored as `termpocket.token.<machine id>`, and the address becomes `?m=<machine id>` (the socket goes to
  `/ws?m=…`). A phone paired with the old link keeps its token: once an M3 PC (auth `features` include
  `devices`) answers it, the token is **copied** to `termpocket.token.<id>` (the old key stays for a
  rolled-back relay or a stale service worker). A `/ws?m=` socket closed with 4503 while the token is the
  master token is retried once on `/ws` (the PC runs an older engine in the relay's legacy slot).
* **Reconnect:** backoff 0.5 s → 15 s with jitter (60 s after close code 4429); close code 4401 or
  `bad token` stops retrying, forgets that PC's token and shows the pairing screen with the reason
  (`revoked`: removed from the PC's devices; `legacy pairing turned off`; else a rejected token). A cheap `pty.list` probe detects
  half-open sockets after 40 s of silence or when the app returns to the foreground.
  On reconnect the open terminal view re-attaches (`pty.attach`, screen reset + scrollback) and the
  screen stream restarts if the Screen tab is visible.
* **Terminal size:** agent-only PTYs auto-fit to the phone (`pty.resize`, debounced); focusing a terminal
  (or its window) fits it again and sends its size even when it did not change here, so the device in use
  owns the size after another device resized the terminal. PTYs mirrored
  in VS Code keep their PC size (horizontal scroll) until the user taps *Fit*, so opening one on the
  phone doesn't reflow the VS Code terminal. Sticky Ctrl/Alt: tap = next key, tap again = lock,
  third tap = off. Arrow/PgUp/PgDn keys auto-repeat on long-press.
* **Exec log** uses `terminals.exec` in *Run* mode and `terminals.sendText` in *Text* mode.
* **Editor** keeps CRLF files CRLF on save and refuses to save truncated (> 2 MB) files.
* **Screen:** only the newest queued frame is drawn; every frame is acked (`screen.ack`) right after
  it is drawn or skipped, so the agent's ≤ 2-in-flight flow control never stalls. Streaming stops
  when the tab is hidden, the app goes to the background, or the user pauses.
  Touch mode: tap = click, double-tap = double-click, long-press = right-click, long-press + drag =
  left-drag, two-finger vertical drag = scroll, pinch = zoom, one-finger drag while zoomed = pan.
  Trackpad mode: drag moves a pointer, tap = click, two-finger tap = right-click.
* **Service worker:** cache-first, refreshed in the background (stale-while-revalidate) so agent
  updates show up on the next launch even without a `VERSION` bump. `/ws`, `/vscode`, `/healthz`
  and `/pair` are never intercepted. Registered only in secure contexts (`https://…ts.net` via
  `tailscale serve`, or `localhost`).
* Android back button closes the top-most sheet/dialog/full-screen view (history-based layer stack).

## Desktop browser (v0.2, PROTOCOL §8.3)

* **Layout switch:** `js/layout.js` decides with `matchMedia('(min-width: 900px) and (pointer: fine)')`
  and sets `html.desk` (an inline script in `index.html` applies the same rule before first paint). All
  desktop CSS hangs off `html.desk`, so CSS and JS never disagree. Menu → Settings → Layout can force
  Desktop (still needs ≥ 900 px) or Phone. Below 900 px / touch-only devices the phone UI is unchanged
  (`.sidebar` is `display: contents` there, so the top bar and bottom tab bar are laid out as before).
* **Shell:** left sidebar = brand, vertical nav with badges, footer card with host + connection state
  (click = retry / menu) and a settings button. Sheets become centred dialogs; toasts go bottom-right.
* **Terminals:** session list left (resizable), tabs right. Every tab is its own `openTermView` embedded
  in a pane (`openView(…, {embed})`), kept alive while hidden, so all open terminals keep receiving
  output. A hidden pane is never fitted (no 0×0 `pty.resize`). Ctrl+Shift+T = new terminal with the last
  shell/folder, Ctrl+Tab cycles tabs, middle-click / × closes a tab (detach — the shell keeps running,
  kill it from the list). Physical keyboard goes straight into xterm; Ctrl+C copies when text is
  selected, Ctrl+V pastes. Right-click copies the selection or pastes (termkeys.js `installRightClick`);
  Shift+Enter in Claude Code and the word / line keys are `editKeys` there. Ctrl+click opens a link (termlinks.js). Extra-keys row and command line are hidden by default (header toggle / menu).
  Ctrl+Shift+T / Ctrl+Tab are reserved by Chrome in a normal tab; they work in the installed app window.
* **Code:** explorer left; editor tabs right (unsaved dot, closing a dirty tab asks); Open editors /
  Problems / Commands in a resizable, collapsible bottom panel. Opening a problem jumps to its line in
  the already-open tab. "Terminal here" opens a tab in the Terminals split view.
* **System:** card row + two columns (power / clipboard / open-on-PC left, processes right).
* **Screen:** large canvas, HD preset (10 fps / q 65 / 1920 px — desktop only), "All displays"
  (monitor −1, falls back to the primary display with a notice when the agent rejects it), the PC's
  pointer drawn from `screen.meta` (also meta-only updates), latency in the stats line.
* **Remote Desktop** (`js/rdp.js`; button, More menu, or Ctrl+Alt+Enter on the Screen tab):
  `requestFullscreen` on `<html>` + `navigator.keyboard.lock()`; the Screen tab is `position: fixed` over
  the app (sheets / popovers / toasts stay on top). If fullscreen is refused it still works "windowed".
  - mouse: pointermove → `input.mouse move` ≤ 30/s, coalesced, ≤ 2 in flight; buttons by diffing
    `PointerEvent.buttons` (so chorded buttons work) → `down`/`up` (left/right/middle); the OS builds
    double-clicks; presses on the letterbox bars are ignored; context menu / middle-click autoscroll off.
  - wheel: pixel deltas (lines × 40 px, pages × view height) accumulate, 120 px = 1 notch, both axes
    (`delta`, `deltaX`), remainder reset after 600 ms or a direction change. A classic wheel event
    (`wheelDelta` a multiple of 120, |delta| ≥ 50 px) counts as whole notches immediately, so Chrome's
    100 px-per-notch never swallows the first notch.
  - keyboard: every keydown/keyup → `input.keyraw {code, down}` + `preventDefault` (auto-repeat sends
    more key-downs). If the agent answers "unknown method" it falls back to `input.key` / `input.text`
    once and says so. Ctrl+Alt+Break leaves Remote Desktop (never sent to the PC); with keyboard lock,
    hold Esc to leave fullscreen (Chrome), which also leaves the mode.
  - `input.releaseAll` on window blur, tab hidden and exit (fallback: release the held keys/buttons).
  - view: Fit (letterbox) / Fit width / 1:1 device pixels; when the picture is larger than the window,
    keeping the pointer at an edge pans it. Coordinates always come from the canvas' on-screen rect.
  - clipboard sync (Settings, default on, secure context only): on focus, local text ≠ last synced →
    `clip.set`; 300 ms after Ctrl+C / Ctrl+X → `clip.get` → `navigator.clipboard.writeText`. A denied
    permission disables the automatic read until re-enabled; toolbar "To PC" / "From PC" force it.
  - toolbar (auto-hides; move to the top edge or pin it): Exit, display, quality (Low/Med/High/HD,
    remembered separately for Remote Desktop, default HD), view, Task Manager (Ctrl+Shift+Esc as a
    keyraw sequence — Ctrl+Alt+Del can't be injected), Win, Alt+Tab, clipboard, live fps · KB/s ·
    latency, keyboard-lock state (Keys locked / Esc exits / Windowed), settings.

## Desktop Code tab: the VS Code workbench (`js/wb/`)

On the desktop layout the Code tab is a VS Code workbench (Dark Modern) for one VS Code window at a time
(title-bar window switcher; per window its own editor tabs, expanded folders, and the tabs come back after a
reload). The phone layout keeps the classic Code tab; switching layouts live swaps them. Without
`vendor/monaco` (agent not installed with `npm install`) the classic desktop split view is used instead.

* **Editor:** Monaco (VS Code's editor component), loaded lazily with its AMD loader from
  `vendor/monaco/vs` (runtime-cached by `sw.js`, never pre-cached). Only the base editor worker runs:
  Monaco's own TS/JSON/CSS/HTML validation and language workers are off, the squiggles are VS Code's
  diagnostics (`diagnostics.list`, refreshed on `diagnostics.changed`). Ctrl+S = `fs.write` after a fresh
  `fs.read` (changed on the PC since it was loaded → "Overwrite?" dialog). Preview tabs (italic, replaced by
  the next single-click open; double-click or editing pins), dirty dot, middle-click close, Ctrl+W,
  Ctrl+Tab (most recently used), Ctrl+PageUp/Down, drag to reorder, breadcrumbs with folder pickers, diff
  editor vs HEAD (`git.show`), "Follow PC" (opens what VS Code shows), Alt+Left/Right history.
* **Explorer:** lazy `fs.list` tree with VS Code keyboard navigation, inline New File / New Folder / Rename
  (F2), Delete (Recycle Bin, confirmed), Copy Path, Reveal in File Explorer / Open in VS Code on the PC,
  problems and Git decorations, auto-reveal of the active file, VS Code's default `files.exclude`.
* **Shell API** (`createWorkbench(rootEl, app, opts?)` → `wb`): `activity`, `panel`, `status`, `commands`, `keys`,
  `editors`, `quickInput` / `setQuickInput`, `call`, `onVsc`, `onWindowChange`, `source`, `can`. Optional modules
  `js/wb/<name>.js` (`C_MODULES` in shell.js: palette, statusbar, panel, wbterminal, scm, search)
  export `register(wb)` (idempotent) and are loaded at start-up; a missing or failing one is skipped and the
  shell falls back to a minimal palette / status bar. `tools/check-refs.mjs` follows `C_MODULES` like imports.
* **Sources** (`createWorkbench(rootEl, app, {source, defaultView, onSettings})`): where windows, files,
  git and terminals come from (`js/wb/source.js`). The default, `source-vscode.js`, is one VS Code window
  through `vsc.call` (the phone app's Code tab). The TermPocket desktop app (`apps/desktop/ui/workbench.js`)
  uses `backend.js` `createWorkspaceSource`: in M1 the PC's durable `pty.*` terminals and no folder, with
  `welcome.js` for the Welcome page. `wb.source` / `wb.can('vscode' | 'fs' | 'git' | 'pty' …)` let modules
  hide VS Code-only items; `wb.windowId` / `wb.windowKey` / `wb.workspace` stay aliases of the source's.
* **Never stuck loading:** every view ends in data, an empty message, or an error with *Retry*; calls carry
  deadlines (15 s in the panel / palette / SCM / search modules, `conn.vsc` 35 s, the extension answers
  within 20–25 s). The phone Code tab drops answers for a previous window or a superseded request
  (`filesSeq` / `cmdSeq`) instead of leaving their spinner behind.
* **Keys:** the workbench takes shortcuts while it is visible and the focus is inside it, on the page body,
  or on the app's own nav (after clicking the Code tab Ctrl+P works at once).
* Shortcuts work in the installed app window; in a normal browser tab Chrome keeps Ctrl+W, Ctrl+Tab,
  Ctrl+PageUp/Down and Ctrl+Shift+T for itself.
