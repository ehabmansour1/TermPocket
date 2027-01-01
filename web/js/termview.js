// Full-screen interactive terminal for an agent PTY (§4.1) rendered with xterm.js.
//
// Features: attach/re-attach with scrollback, extra-keys row with sticky Ctrl/Alt
// (tap = next key only, tap again = lock, third tap = off), key auto-repeat on
// arrows, font size ±, fit-to-screen (pty.resize), a command-line input box,
// paste, copy-out, rename/kill. Falls back to a plain ANSI log if xterm.js is
// missing from web/vendor/.
//
// Terminals v2 (feature `pty2`, PROTOCOL §10.17), used when the PC advertises it:
//  * attach with `since` (termseq.js): a reconnect costs a delta, else a snapshot of the screen;
//  * roles: desktop views are size owners (focus claims the size, pty.claimSize), phones are viewers
//    (rendered at the terminal's size, scaled down) unless "Control size from this phone" is on;
//  * size ranks (Session.size.policy 'rank', PROTOCOL §10.17): a desktop view attaches with
//    viewer.role 'auto' and claims with mode 'auto' on focus; the PC grants it only to the device the
//    terminal runs on, else to the device that created it. Every other screen is a viewer: the grid
//    at the PC's size, its font scaled so the whole grid fits (letterbox), zoomable (+ / − / Ctrl+0),
//    and "Fit to This Window" (mode 'force') resizes the terminal to it. An older PC (pty2 without
//    the policy): the window of the PC itself (ctx.local) or the one that created the terminal
//    (ctx.createdHere) owns the size, the others only view;
//  * a view whose tab or page is hidden stops its pty.data after 2.5 s (pty.setVisible);
//  * a terminal ended by a reboot is dormant: a banner with Restart (pty.restore) / Remove / Close;
//  * the kill confirmation is shown only when something runs (pty.procs).
// Without `pty2` everything behaves as before.
//
// Names (PROTOCOL §10.17): the header and the deck tab show sessionLabel() — the user's name, else the
// title the running program sets (OSC 0/2, Session.programTitle), else the shell. The server is the
// only source of the program title (xterm's onTitleChange is not used: a view built from a snapshot
// never sees the OSC bytes). "Reset name" (feature `ptyTitle`) drops the user's name.
// Arabic / RTL (rtlview.js): rows with RTL text are reordered and joined for display; ⋯ → Arabic/RTL
// display turns it off (shared setting). Claude Code on a Windows host reorders its own output, so
// its rows are only joined ('visual').

import {
  h, iconBtn, btn, store, toast, toastError, openView, actionSheet, promptDialog, confirmDialog,
  sheet, copyText, readClipboard, debounce, clamp, haptic, banner, setChildren,
  TERM_THEME, MONO_FONT, renderAnsi, edgeFade, VSCODE_TERM_THEME, VSCODE_TERM_FONT, VSCODE_TERM_FONT_SIZE, VSCODE_TERM_LOOK,
  OS, termFontKey,
} from './ui.js';
import { createKeyBar, createCmdLine, installRightClick, editKeys } from './termkeys.js';
import { installLinks } from './termlinks.js';
import { createSeqGate, endedText, restoredText, ownerLabel, creatorLabel, sessionLabel, sessionTooltip, renamePrefill, canResetName } from './termseq.js';
import { attachRtl, rtlModeFor, rtlInputs, claudeRunningIn, isWindowsSession, getRtlSetting, toggleRtlSetting, RTL_MENU_LABEL } from './rtlview.js';
import { createDectcemFix, prepareReplay } from './termfix.js';

const FONT_KEY = 'termFontSize';
// desktop (VS Code look): its own size per OS (termFontSizeDesk, .mac, .linux), default 14 (12 on a Mac)
const DESK_FONT_KEY = termFontKey(OS);
const CMDLINE_KEY = 'termCmdline';
const DESK_CMDLINE_KEY = 'termCmdlineDesk';
const DESK_XKEYS_KEY = 'termXkeysDesk';
const MIN_FONT = 8;
const PHONE_MIN_FONT = 7; // a phone showing another device's size: below this the view scrolls
const MAX_FONT = 28;
const VIEW_MIN_FONT = 7;         // a desktop viewer: below this the grid scrolls instead of shrinking
const FIT_WINDOW_TIP = 'Resize the terminal to this window. The other devices then scale it.';
const HIDE_GRACE_MS = 2500;      // a hidden view keeps its stream this long (tab flips stay instant)
const CLAIM_FREE_MS = 300;       // the size owner left: visible owner views claim after this
const RESTORED_NOTE_MS = 10000;
const RESTORED_RECENT_MS = 120000;
const RETRY_MS = 2000;
const SIZE_ECHO_MS = 2000;       // v1: a pty.changed this soon after this view sent a size may predate it
/** store key (localStorage termpocket.ptyOwner.<uid>): this phone controls that terminal's size. */
const ownerKey = (uid) => `ptyOwner.${uid}`;

/**
 * The views of one terminal in this page (the Terminals deck and the Code tab's panel can both show
 * it). The PC keeps ONE attachment per connection and id, so a view must not hide (pty.setVisible
 * false) or detach that attachment while another view of the same terminal still uses it.
 * conn → Map<id, Set<peer>>; peer: { live, shown, conceal() }.
 */
const pageViews = new WeakMap();
function peersOf(conn, id) {
  let byId = pageViews.get(conn);
  if (!byId) { byId = new Map(); pageViews.set(conn, byId); }
  let set = byId.get(id);
  if (!set) { set = new Set(); byId.set(id, set); }
  return set;
}
function dropPeer(conn, id, peer) {
  const byId = pageViews.get(conn);
  const set = byId && byId.get(id);
  if (!set) return;
  set.delete(peer);
  if (!set.size) byId.delete(id);
}

/** conn.has(feature), also for a connection object without it (reads info.features). */
export function hasFeature(conn, feature) {
  if (conn && typeof conn.has === 'function') return conn.has(feature);
  const f = conn && conn.info && Array.isArray(conn.info.features) ? conn.info.features : null;
  return !!f && f.includes(feature);
}

/**
 * Before killing a live terminal: with pty2, ask only when something runs in it (pty.procs) or it is
 * a Claude tab; before pty2, always ask (as before). Resolves true when the kill may go ahead.
 * @param {object} conn  the connection   @param {object} s  the Session   @param {string} [extra] message tail
 */
export async function confirmTerminalKill(conn, s, extra = '') {
  let programs = [];
  if (hasFeature(conn, 'pty2')) {
    let busy = s.profile === 'claude';
    try {
      const r = await conn.request('pty.procs', { id: s.id }, { timeout: 5000 });
      busy = busy || !!(r && (r.busy || (r.claude && r.claude.running)));
      programs = r && Array.isArray(r.programs) ? r.programs.filter((x) => typeof x === 'string' && x).slice(0, 5) : [];
    } catch {
      busy = true; // cannot tell: ask, as before
    }
    if (!busy) return true;
  }
  const running = programs.length ? ` (running ${programs.join(', ')})` : '';
  return confirmDialog({
    title: 'Kill this terminal?',
    message: `“${sessionLabel(s)}”${running} and anything running in it will be terminated${extra}.`,
    confirmText: 'Kill', danger: true, iconName: 'trash',
  });
}

function coarsePointer() {
  try { return !!(window.matchMedia && window.matchMedia('(hover: none) and (pointer: coarse)').matches); } catch { return false; }
}

/**
 * Read-only mode (always-on: a terminal of an offline PC, its last output kept on the relay — the
 * shelf, sync.shelf.get): reset, resize to the snapshot's cols × rows, write its vt. No input, no call
 * to any PC, no fit (the grid keeps the snapshot's size and the pane scrolls); a banner says when the
 * output is from (snap.note, else "Last output at 14:02"). The same API shape as openTermView's.
 * 2.4 (handoff, desktop app): snap.note may be a list of lines, snap.actions [{label, run, primary?}]
 * become the banner's buttons and snap.tone its tone; setBanner({note, tone, actions}) replaces the
 * banner (Continue's progress and errors), setVt(vt) writes another snapshot (Show earlier output).
 * Input stays off (disableStdin): the TERMINAL panel catches Enter on its pane.
 */
function openReadOnlyView(ctx, { id, title, embed, onState, snap }) {
  const embedded = !!(embed && embed.host);
  const vsLook = ctx.look ? ctx.look === 'vscode' : embedded;
  const fontKey = vsLook ? DESK_FONT_KEY : FONT_KEY;
  const defFont = vsLook ? VSCODE_TERM_FONT_SIZE : 13;
  let fontSize = clamp(Number(store.get(fontKey, defFont)) || defFont, MIN_FONT, MAX_FONT);
  const cols = Number.isInteger(snap.cols) ? clamp(snap.cols, 2, 1000) : 80;
  const rows = Number.isInteger(snap.rows) ? clamp(snap.rows, 1, 500) : 24;
  const vt = typeof snap.vt === 'string' ? snap.vt : '';
  const at = Number(snap.at);
  const pad = (n) => String(n).padStart(2, '0');
  const hm = Number.isFinite(at) && at > 0 ? `${pad(new Date(at).getHours())}:${pad(new Date(at).getMinutes())}` : '';
  const note = typeof snap.note === 'string' && snap.note ? snap.note : (hm ? `Last output at ${hm}` : 'Last output');
  const noteLines = (n) => (Array.isArray(n) ? n : [n]).filter((x) => typeof x === 'string' && x).slice(0, 8).map((x) => x.slice(0, 600));
  /** The banner: its lines (remote strings stay text), its buttons. */
  const roBanner = ({ note: n, tone = 'info', actions = [] } = {}) => {
    const lines = noteLines(n);
    const text = lines.length > 1 ? h('div', { class: 'banner-lines' }, lines.map((l) => h('div', { dir: 'auto' }, l))) : (lines[0] || '');
    const btns = (Array.isArray(actions) ? actions : []).filter((a) => a && typeof a.label === 'string' && a.label).slice(0, 4)
      .map((a) => btn(a.label, { small: true, variant: a.primary ? 'primary' : 'ghost', onClick: () => { try { if (typeof a.run === 'function') a.run(); } catch (err) { console.error(err); } } }));
    return banner(text, { tone: tone === 'warn' || tone === 'err' ? tone : 'info', actions: btns });
  };
  const bannerSlot = h('div', { class: 'banner-slot' },
    roBanner({ note: noteLines(snap.note).length ? snap.note : note, tone: snap.tone, actions: snap.actions }));

  const host = h('div', { class: 'term-host' });
  const wrap = h('div', { class: ['term-wrap', 'fixed', 'read-only'] }, host);
  const root = h('section', { class: ['term-view', 'term-readonly', vsLook && 'vs-look'], 'aria-label': 'Terminal (read only)' },
    h('header', { class: 'view-head' },
      embedded ? null : iconBtn('back', 'Back', () => view.back(), { cls: 'back' }),
      h('div', { class: 'view-titles' },
        h('div', { class: 'title-row' }, h('div', { class: 'view-title', dir: 'auto' }, title || 'Terminal')),
        h('div', { class: 'view-sub mono' }, 'Read only')),
      h('div', { class: 'view-actions' },
        iconBtn('minus', 'Smaller font', () => setFont(fontSize - 1), { keepFocus: true }),
        iconBtn('plus', 'Larger font', () => setFont(fontSize + 1), { keepFocus: true }))),
    bannerSlot, wrap);
  const view = openView(root, { onClose: cleanup, embed });

  let term = null;
  if (typeof window.Terminal === 'function') {
    try {
      term = new window.Terminal({
        fontFamily: ctx.termFont || (vsLook ? VSCODE_TERM_FONT : MONO_FONT),
        fontSize,
        lineHeight: 1.12,
        cursorStyle: 'block',
        ...(vsLook ? VSCODE_TERM_LOOK : {}),
        cursorBlink: false,
        disableStdin: true,
        cols,
        rows,
        scrollback: 5000,
        theme: ctx.termTheme || (vsLook ? VSCODE_TERM_THEME : TERM_THEME),
        allowProposedApi: false,
        ...(ctx.windowsPty ? { windowsPty: ctx.windowsPty } : {}),
      });
      term.open(host);
      installLinks(host, { term });
      term.reset();
      if (term.cols !== cols || term.rows !== rows) term.resize(cols, rows);
      term.write(vt);
    } catch (err) {
      console.error('[termpocket] xterm init failed', err);
      try { if (term) term.dispose(); } catch { /* ignore */ }
      term = null;
    }
  }
  if (!term) {
    const pre = h('pre', { class: 'term-fallback mono' });
    host.append(pre);
    wrap.classList.add('fallback');
    renderAnsi(pre, vt);
  }
  if (onState) { try { onState(null); } catch { /* ignore */ } }

  function setFont(n) {
    fontSize = clamp(Math.round(n), MIN_FONT, MAX_FONT);
    store.set(fontKey, fontSize);
    if (term) { try { term.options.fontSize = fontSize; } catch { /* ignore */ } }
  }
  function cleanup() {
    try { if (term) term.dispose(); } catch { /* ignore */ }
    term = null;
  }
  const noop = () => {};
  return {
    id,
    readOnly: true,
    close: () => view.close(),
    back: () => (view.embedded ? view.back() : (view.back(), true)),
    focus: () => { if (!view.closed && term) { try { term.focus(); } catch { /* ignore */ } } },
    onActivate: noop,
    onDeactivate: noop,
    fit: noop,
    setFont: (n) => { if (!view.closed) setFont(n); },
    get viewing() { return false; },
    zoomIn: () => { if (!view.closed) setFont(fontSize + 1); },
    zoomOut: () => { if (!view.closed) setFont(fontSize - 1); },
    zoomToFit: noop,
    restart: noop,
    toggleKeys: noop,
    get keysShown() { return false; },
    get fontSize() { return fontSize; },
    get gone() { return false; },
    get closed() { return view.closed; },
    /** Replace the banner ({note: text or lines, tone, actions}); null: the snapshot's own banner again. */
    setBanner: (b) => { if (!view.closed) setChildren(bannerSlot, roBanner(b && typeof b === 'object' ? b : { note: noteLines(snap.note).length ? snap.note : note, tone: snap.tone, actions: snap.actions })); },
    /** Write another snapshot of the same terminal (its whole kept output). */
    setVt: (next) => {
      if (view.closed || typeof next !== 'string') return;
      if (term) { try { term.reset(); if (term.cols !== cols || term.rows !== rows) term.resize(cols, rows); term.write(next); } catch (err) { console.error(err); } }
      else { const pre = host.querySelector('pre'); if (pre) renderAnsi(pre, next); }
    },
  };
}

/**
 * Open the terminal view.
 * @param {object} ctx   { conn, getSession(id), windowsPty?, vs, look?: 'vscode'|'app' (default: 'vscode' when embedded,
 *                        i.e. desktop), termTheme? (xterm theme), termFont? (font family), phone? (role default),
 *                        local? (this window is on the terminal's PC), createdHere?(uid) (this device created it) }
 * @param {{ id: string, title?: string, embed?: {host: HTMLElement, onClosed?: Function},
 *           onTitle?: (title: string, tip: string) => void, onState?: (tone: string|null) => void }} opts
 *   embed → desktop split view: the terminal lives in a tab pane, the physical keyboard goes straight
 *   into xterm, the extra-keys row and command line start hidden (toggle in the header / menu).
 *   readOnly → read-only mode (openReadOnlyView): {cols, rows, vt, at, note? (text or lines), tone?, actions?};
 *   no PC is called at all.
 */
export function openTermView(ctx, { id, title, embed, onTitle, onState, readOnly }) {
  if (readOnly && typeof readOnly === 'object') return openReadOnlyView(ctx, { id, title, embed, onState, snap: readOnly });
  const { conn } = ctx;
  const embedded = !!(embed && embed.host);
  // Desktop terminals look like VS Code's integrated terminal (colours, Consolas 14 px, cursor).
  const vsLook = ctx.look ? ctx.look === 'vscode' : embedded;
  const fontKey = vsLook ? DESK_FONT_KEY : FONT_KEY;
  // A phone views another device's size by default (pty2); a desktop (or a laptop browser) owns it.
  const phone = !embedded && (typeof ctx.phone === 'boolean' ? ctx.phone : coarsePointer());
  let session = (ctx.getSession && ctx.getSession(id)) || { id, title: title || id };
  let fitMode = !session.mirror; // pre-pty2: mirrored PTYs keep VS Code's size until the user fits
  let userChoseFit = false;
  const defFont = vsLook ? VSCODE_TERM_FONT_SIZE : 13;
  let fontSize = clamp(Number(store.get(fontKey, defFont)) || defFont, MIN_FONT, MAX_FONT);
  let attached = false;
  let exited = !!session.exited;
  let removed = false;
  let lastSent = { cols: session.cols || 0, rows: session.rows || 0 };
  let lastInputErr = 0;
  const cmdKey = embedded ? DESK_CMDLINE_KEY : CMDLINE_KEY;
  let showCmdline = embedded ? store.get(cmdKey, false) === true : store.get(cmdKey, true) !== false;
  let showKeys = embedded ? store.get(DESK_XKEYS_KEY, false) === true : true;
  const offs = [];
  let fitRaf = 0;
  // Desktop, fixed size (a mirrored PTY keeps VS Code's grid): the font shrinks so that grid fits the
  // pane like the Live view does (never above the chosen size; rows that do not fit at >= 11 px
  // scroll, pinned to the cursor row — the prompt or a TUI's input box).
  let shrinkRaf = 0;
  let stickRaf = 0;
  let followOut = true;
  // Identity of the shell behind `id`: its uid (pty2), else createdAt. A restarted pre-M5 agent
  // numbered its sessions from p1 again, so the id alone could silently re-attach this view to an
  // unrelated new shell after a reconnect.
  const identity = { uid: session.uid || null, createdAt: session.createdAt || null };
  const sameShell = (s) => {
    if (!s) return true;
    if (identity.uid && s.uid) return s.uid === identity.uid;
    return !identity.createdAt || !s.createdAt || s.createdAt === identity.createdAt;
  };

  /* -------------------------------------------------------- terminals v2 state */

  const gate = createSeqGate();
  const has = (f) => hasFeature(conn, f);
  let v2 = has('pty2');      // the last attach used terminals v2
  let attachToken = 0;
  let settledToken = 0;      // the last attach call that finished (attachToken > it: one is in flight)
  let paneActive = true;     // deck / panel: this view's tab is the one shown
  let docVisible = typeof document === 'undefined' || document.visibilityState !== 'hidden';
  let hostVisible = true;    // what the PC was last told (pty.setVisible)
  let deferred = false;      // reconnected while hidden: attach when shown again
  let hideTimer = 0;
  let retryTimer = 0;
  let holdFit = 0;           // a snapshot is being written at its own size: no resize until done
  let claimDims = null;      // a pty.claimSize in flight: render at that size meanwhile
  let roleOverride = null;   // desktop "Stop controlling the size from here" (this view only)
  let zoomed = null;         // desktop viewer: the font the user zoomed to (null: the whole grid fits)
  let fitFont = 0;           // desktop viewer: the font that fits the whole grid (last layout)
  let restoredSeenAt = null;
  let restoredUntil = 0;
  let restoredTimer = 0;
  let subKey = '';
  let reclaimKey = '';       // pty2 owner: the PC's size this view last re-claimed over (once per size)
  // Terminals v1: another client (phone, VS Code, another window) resized the PTY. This view renders at
  // that size (scaled, like a pty2 viewer) until it is focused or "Fit here" is used, instead of keeping
  // its own grid while the program draws for another width (wrapped and shifted rows).
  let elsewhere = false;
  let sizeSentAt = 0;        // v1: when this view last sent a size (its echo may lag behind other events)
  let echoTimer = 0;         // v1: look at the PTY's size again once that echo window is over
  // ConPTY's `CSI 25 l` → `CSI ? 25 l` (termfix.js), so a program's hidden cursor stays hidden.
  const dectcem = createDectcemFix();

  const myClient = () => (conn.info && typeof conn.info.clientId === 'string' ? conn.info.clientId : null);
  let ownerPrefOf = { uid: null, on: false }; // cached: role() runs for every chunk of output
  const ownerPref = () => {
    const u = session.uid || null;
    if (!u) return false;
    if (ownerPrefOf.uid !== u) ownerPrefOf = { uid: u, on: store.get(ownerKey(u), false) === true };
    return ownerPrefOf.on;
  };
  /** The PC ranks the size claims (Session.size.policy 'rank'): a desktop view asks with mode 'auto'. */
  const ranked = () => !!(session.size && typeof session.size === 'object' && session.size.policy === 'rank');
  function role() {
    if (phone) return ownerPref() ? 'owner' : 'view';
    if (roleOverride) return roleOverride;
    // An older PC (pty2, no ranks): only the PC's own window and the one that created the terminal own it.
    if (v2 && !ranked() && typeof ctx.local === 'boolean') {
      const mine = ctx.local || (typeof ctx.createdHere === 'function' && !!session.uid && ctx.createdHere(session.uid));
      return mine ? 'owner' : 'view';
    }
    return 'owner';
  }
  /** A desktop view on a ranking PC: attaches with role 'auto', claims with mode 'auto'. */
  const autoMode = () => v2 && !phone && !roleOverride && ranked();
  const dormantOf = () => (session.dormant && typeof session.dormant === 'object' ? session.dormant : null);
  /** This connection holds the size of Session s (Session.size.owner). */
  function ownsSizeOf(s) {
    const o = s && s.size && s.size.owner;
    const me = myClient();
    return !!(o && o.kind !== 'vscode' && me && o.clientId === me);
  }
  const ownsSize = () => ownsSizeOf(session);
  /** The terminal's size on the PC (Session.size, else cols/rows), or the size being claimed. */
  function shownSize() {
    if (claimDims) return claimDims;
    const s = session.size && typeof session.size === 'object' ? session.size : null;
    return { cols: (s && s.cols) || session.cols || 0, rows: (s && s.rows) || session.rows || 0 };
  }
  const shown = () => paneActive && (embedded || docVisible);

  // This view among the page's views of the same terminal (they share the PC's attachment).
  const peer = {
    get live() { return (attached || attachToken > settledToken) && !removed && !view.closed; },
    get shown() { return peer.live && shown(); },
    /** Another view hid the shared attachment: this one catches up (since) when it is shown. */
    conceal() {
      hostVisible = false;
      if (hideTimer) { clearTimeout(hideTimer); hideTimer = 0; }
    },
  };
  const peers = peersOf(conn, id); // joined once the view exists (below)
  const otherPeers = () => [...peers].filter((x) => x !== peer);

  /* ---------------------------------------------------------------- DOM */

  const titleEl = h('div', { class: 'view-title', dir: 'auto' });
  const subEl = h('div', { class: 'view-sub mono' });
  // Connection state chip next to the title. The full-screen view hides the app's offline bar, so
  // tapping the chip is the way to retry right away instead of waiting for the backoff timer.
  const statusEl = h('button', {
    type: 'button', class: 'term-status', hidden: true, title: 'Reconnect now',
    onClick: () => { if (!conn.online) conn.reconnectNow(); },
  });
  const bannerSlot = h('div', { class: 'banner-slot' });
  const host = h('div', { class: 'term-host' });
  const wrap = h('div', { class: 'term-wrap' }, host);
  const overlay = h('div', { class: 'term-overlay', hidden: true });
  wrap.append(overlay);
  // The size chip and the "restarted" note where the header is hidden (workbench panel, CSS).
  const floatEl = h('div', { class: 'term-float', hidden: true });

  const keyBar = createKeyBar({ send: (d) => sendInput(d), getTerm: () => term, paste: () => paste(), focus: () => focusTerminal() });
  const keysRow = keyBar.el;
  const applyMods = keyBar.applyMods;

  const cmd = createCmdLine({ submit: (text) => submitCmd(text), hidden: !showCmdline });
  const cmdInput = cmd.input;
  const cmdForm = cmd.form;

  keysRow.hidden = !showKeys;
  const keysToggle = embedded
    ? iconBtn('keyboard', 'Extra keys', () => setShowKeys(!showKeys), { keepFocus: true, cls: 'keys-toggle' })
    : null;
  if (keysToggle) keysToggle.setAttribute('aria-pressed', String(showKeys));

  // A desktop viewer: − / + zoom the grid and the fit glyph is Zoom to Fit (the terminal keeps its size).
  const root = h('section', { class: ['term-view', vsLook && 'vs-look'], 'aria-label': 'Terminal' },
    h('header', { class: 'view-head' },
      embedded ? null : iconBtn('back', 'Back', () => view.back(), { cls: 'back' }),
      h('div', { class: 'view-titles' }, h('div', { class: 'title-row' }, titleEl, statusEl), subEl),
      h('div', { class: 'view-actions' },
        iconBtn('minus', 'Smaller font', () => { if (viewing()) zoomBy(-1); else setFont(fontSize - 1); }, { keepFocus: true }),
        iconBtn('plus', 'Larger font', () => { if (viewing()) zoomBy(1); else setFont(fontSize + 1); }, { keepFocus: true }),
        iconBtn('fit', 'Fit to screen', () => { if (viewing()) zoomToFit(); else fitNow(); }, { keepFocus: true }),
        keysToggle,
        iconBtn('more', 'More', () => showMenu()))),
    bannerSlot, wrap, keysRow, cmdForm, floatEl);

  const view = openView(root, { onClose: cleanup, embed });
  peers.add(peer);

  function setShowKeys(on) {
    showKeys = !!on;
    keysRow.hidden = !showKeys;
    if (embedded) store.set(DESK_XKEYS_KEY, showKeys);
    if (keysToggle) { keysToggle.setAttribute('aria-pressed', String(showKeys)); keysToggle.classList.toggle('on', showKeys); }
    if (showKeys) requestAnimationFrame(() => edgeFade(keysRow, { observe: false }));
    scheduleFit();
  }
  if (keysToggle) keysToggle.classList.toggle('on', showKeys);

  /* --------------------------------------------------------------- xterm */

  let term = null;
  let fit = null;
  let rtl = null;            // the Arabic / RTL overlay (rtlview.js)
  let rtlKey = '';           // the inputs of its mode last time (refresh when they change)
  let fallbackEl = null;
  let fallbackText = '';
  let fallbackRaf = 0;

  if (typeof window.Terminal === 'function') {
    try {
      term = new window.Terminal({
        fontFamily: ctx.termFont || (vsLook ? VSCODE_TERM_FONT : MONO_FONT),
        fontSize,
        lineHeight: 1.12,
        cursorBlink: true,
        cursorStyle: 'block',
        ...(vsLook ? VSCODE_TERM_LOOK : {}),
        scrollback: 5000,
        theme: ctx.termTheme || (vsLook ? VSCODE_TERM_THEME : TERM_THEME),
        macOptionIsMeta: true,
        smoothScrollDuration: 0,
        allowProposedApi: false,
        ...(ctx.windowsPty ? { windowsPty: ctx.windowsPty } : {}),
      });
      if (window.FitAddon && typeof window.FitAddon.FitAddon === 'function') {
        fit = new window.FitAddon.FitAddon();
        term.loadAddon(fit);
      }
      term.open(host);
      try {
        rtl = attachRtl(term, {
          getMode: rtlMode,
          windowsHost: () => rtlInputs({ windowsPty: ctx.windowsPty, session }).windowsHost,
          screenEl: host.querySelector('.xterm-screen') || undefined,
        });
      } catch (err) {
        console.warn('[termpocket] RTL display unavailable', err);
        rtl = null;
      }
      rtlKey = rtlModeKey();
      term.onData((d) => sendInput(applyMods(d)));
      term.onBinary((d) => sendInput(d));
      if (embedded) term.attachCustomKeyEventHandler(desktopKeys);
      installRightClick(host, { getTerm: () => (view.closed ? null : term) });
      installLinks(host, { term, getRtl: () => rtl });
    } catch (err) {
      console.error('[termpocket] xterm init failed', err);
      try { rtl && rtl.dispose(); } catch { /* ignore */ }
      rtl = null;
      term = null;
    }
  }
  if (!term) {
    fallbackEl = h('pre', { class: 'term-fallback mono' });
    host.append(fallbackEl);
    wrap.classList.add('fallback');
    showBanner(banner('xterm.js was not found in web/vendor — showing plain output. Run “npm run vendor” in agent/.', { tone: 'warn' }));
  }
  if (!fit) wrap.classList.add('fixed');

  updateTitle();
  applyLayoutMode();

  /** Display mode of the RTL overlay (spec B.4): 'off', 'visual' (Claude on a Windows host), else 'implicit'. */
  function rtlMode(hints) {
    return rtlModeFor(rtlInputs({ windowsPty: ctx.windowsPty, session, hints }));
  }
  function rtlModeKey() {
    const i = rtlInputs({ windowsPty: ctx.windowsPty, session });
    return `${i.windowsHost}|${i.claudeRunning}`;
  }
  /** Re-lay the RTL rows (font, fit, or a change of what rtlMode() answers). */
  function refreshRtl() {
    rtlKey = rtlModeKey();
    if (rtl) { try { rtl.refresh(); } catch { /* ignore */ } }
  }

  const ro = new ResizeObserver(() => scheduleFit());
  ro.observe(wrap);

  // Moving the window between a Retina and an external display changes devicePixelRatio: measure the
  // glyphs again (same font size), repaint, and fit.
  let dprQuery = null;
  const onDpr = () => {
    watchDpr();
    if (!term || view.closed) return;
    const f = term.options.fontSize;
    term.options.fontSize = f + 0.5;
    term.options.fontSize = f;
    try { term.refresh(0, term.rows - 1); } catch { /* ignore */ }
    refreshRtl();
    scheduleFit();
  };
  function watchDpr() {
    if (dprQuery) { dprQuery.removeEventListener('change', onDpr); dprQuery = null; }
    if (view.closed || typeof window.matchMedia !== 'function') return;
    try {
      dprQuery = window.matchMedia(`(resolution: ${window.devicePixelRatio || 1}dppx)`);
      dprQuery.addEventListener('change', onDpr);
    } catch { dprQuery = null; }
  }
  watchDpr();
  offs.push(() => { if (dprQuery) dprQuery.removeEventListener('change', onDpr); dprQuery = null; });

  // The focused device owns the size: focusing this terminal (or its window) fits it again. With
  // pty2 that is a pty.claimSize with the fitted size; before, a pty.resize even when the local size
  // did not change, so a terminal another device resized meanwhile gets this view's size back. A
  // ranking PC grants a focus claim (mode 'auto') only to the PC's own window or the creator.
  let lastClaim = 0;
  const claimOnFocus = () => {
    const now = Date.now();
    if (now - lastClaim < 500) return;
    lastClaim = now;
    if (!attached || exited || removed || view.closed || holdFit) return;
    if (!v2) { if (fitMode) reclaimV1(); return; }
    if (!fit || !paneActive || dormantOf()) return;
    const auto = autoMode();
    if (!auto && role() !== 'owner') return;
    const want = fittedSize();
    if (!want) return;
    const cur = shownSize();
    if (ownsSize() && want.cols === cur.cols && want.rows === cur.rows) return;
    claim(want, auto ? 'auto' : 'force');
  };
  window.addEventListener('focus', claimOnFocus);
  wrap.addEventListener('focusin', claimOnFocus);
  offs.push(() => window.removeEventListener('focus', claimOnFocus));

  /* ------------------------------------------------------------- events */

  offs.push(conn.on('pty.data', (p) => {
    if (!p || p.id !== id) return;
    if (gate.attaching) { gate.accept(p); return; } // applied after the attach reply, if newer
    if (!attached) return;
    // Hidden (pty.setVisible false): output still in flight, or resumed by another view of this
    // terminal in the page, is skipped; showing the view catches up from lastSeq (a delta).
    if (v2 && !hostVisible) return;
    if (gate.accept(p)) write(p.d);
  }));
  offs.push(conn.on('pty.exit', (p) => {
    if (!p || p.id !== id) return;
    exited = true;
    session = { ...session, exited: true, exitCode: p.exitCode };
    // A terminal ended by a reboot is dormant: its banner says so, no "process exited" line.
    if (!dormantOf() && !p.dormant) write(`\r\n\x1b[2m[process exited with code ${p.exitCode ?? '?'}]\x1b[0m\r\n`);
    renderState();
  }));
  offs.push(conn.on('pty.changed', (p) => {
    const list = p && Array.isArray(p.sessions) ? p.sessions : [];
    const s = list.find((x) => x && x.id === id);
    if (!s || !sameShell(s)) {
      if (!removed) { removed = true; attached = false; gate.reset(); renderState(); }
      return;
    }
    applySession(s);
  }));
  // The PC's terminal host reconnected and could not send this view a delta: attach again.
  offs.push(conn.on('pty.resync', (p) => {
    if (!p || p.id !== id || removed || view.closed || !conn.online) return;
    // Hidden: attach (with since) when shown again; the PC may have lost the attachment.
    if (!hostVisible) { deferred = true; return; }
    attach();
  }));
  // pty2 comes and goes with the app's terminal host: switch protocols when it changes.
  offs.push(conn.on('features.changed', () => {
    if (removed || view.closed || !conn.online || has('pty2') === v2) return;
    if (!shown()) { deferred = true; hostVisible = false; attached = false; return; }
    attach();
  }));
  offs.push(conn.on('ready', () => {
    // A view on a hidden tab waits until it is shown (pty2): every hidden tab re-attaching at once
    // would replay their screens for nothing.
    if (has('pty2') && !shown() && !removed) { deferred = true; hostVisible = false; attached = false; return; }
    attach();
  }));
  offs.push(conn.on('down', () => {
    attached = false;
    setStatus('reconnecting…', 'warn');
  }));
  const onDocVisibility = () => {
    docVisible = document.visibilityState !== 'hidden';
    visibilityChanged();
  };
  if (!embedded) {
    document.addEventListener('visibilitychange', onDocVisibility);
    offs.push(() => document.removeEventListener('visibilitychange', onDocVisibility));
  }

  if (conn.online) attach();
  else setStatus('offline', 'warn');

  /* ------------------------------------------------------------ attach */

  /** pty.attach (or, for a view coming back from hidden, pty.setVisible {visible:true}). */
  async function attach({ reveal = false } = {}) {
    const my = ++attachToken;
    clearTimeout(retryTimer);
    retryTimer = 0;
    v2 = has('pty2');
    if (!attached && (!v2 || gate.lastSeq == null)) setOverlay('Attaching…');
    attached = false;
    let method = 'pty.attach';
    const params = { id };
    if (v2) {
      if (reveal) { method = 'pty.setVisible'; params.visible = true; }
      const since = gate.since(session.uid || null);
      if (since !== undefined) params.since = since;
      params.viewer = viewerInfo();
      gate.begin();
    } else {
      // Terminals v1 (no seq): no queue, and a later v2 attach must not send a stale `since` (the
      // stream was applied without positions meanwhile). Also ends a queue a v2 call left open.
      gate.reset();
    }
    try {
      let res = await conn.request(method, params);
      if (my !== attachToken) return; // a newer attach owns the view (and the gate's queue)
      if (reveal && v2 && !(res && typeof res === 'object' && res.session && typeof res.session === 'object')) {
        // pty.setVisible {visible:true} did not answer like an attach: attach for real.
        const again = { ...params };
        delete again.visible;
        res = await conn.request('pty.attach', again);
        if (my !== attachToken) return;
      }
      if (view.closed) { gate.abort(); releaseAttachment(); return; }
      if (res && res.session && !sameShell(res.session)) {
        // Same id, different shell (the agent restarted): the terminal this view showed is gone.
        gate.reset();
        releaseAttachment();
        setOverlay(null);
        setStatus(null);
        removed = true;
        renderState();
        return;
      }
      const r = res && typeof res === 'object' ? res : {};
      const { apply, queued } = v2 ? gate.end(r) : { apply: 'legacy', queued: [] };
      const wasDormant = !!dormantOf();
      if (r.session && typeof r.session === 'object') session = r.session;
      if (session.uid) identity.uid = session.uid;
      if (session.createdAt) identity.createdAt = session.createdAt;
      exited = !!session.exited;
      removed = false;
      if (!v2 && !userChoseFit && fitMode !== !session.mirror) fitMode = !session.mirror;
      if (!v2) elsewhere = false; // attaching takes the size back (the fit after it), as before
      if (apply === 'delta') write(typeof r.buffer === 'string' ? r.buffer : '');
      else if (apply === 'snapshot') applySnapshot(r.snapshot);
      else applyReplay(typeof r.buffer === 'string' ? r.buffer : '');
      for (const e of queued) write(e && e.d);
      attached = true;
      hostVisible = true;
      deferred = false;
      lastSent = shownSize();
      setOverlay(null);
      setStatus(null);
      updateTitle();
      if (rtlModeKey() !== rtlKey) refreshRtl();
      noteRestored(wasDormant);
      renderState();
      applyLayoutMode();
      if (v2) claimIfFree();
      if (!shown()) visibilityChanged(); // hidden meanwhile: stop the stream after the grace period
    } catch (err) {
      if (my !== attachToken) return;
      gate.abort();
      setOverlay(null);
      if (view.closed) return;
      if (!conn.online) { setStatus('offline', 'warn'); return; }
      if (err && (err.code === 'E_PTYHOST' || err.code === 'E_NOSVC')) {
        // The terminal host is (re)starting: try again shortly, the terminal is not gone.
        setStatus('terminal host reconnecting…', 'warn');
        retryTimer = setTimeout(() => {
          retryTimer = 0;
          if (view.closed || !conn.online || attached) return;
          if (shown()) attach();
          else { deferred = true; hostVisible = false; } // attach when shown again
        }, RETRY_MS);
        return;
      }
      if (reveal && v2) {
        // pty.setVisible {visible:true} was refused (the attachment may be gone): attach instead.
        attach();
        return;
      }
      removed = true;
      renderState(err && err.message);
    } finally {
      if (my === attachToken) settledToken = my;
    }
  }

  /**
   * This view no longer needs the PC's attachment: detach it, unless another view of this terminal in
   * the page still uses it (then only hide the stream when none of those is shown).
   */
  function releaseAttachment() {
    if (!conn.online) return;
    const others = otherPeers().filter((x) => x.live);
    if (!others.length) { conn.request('pty.detach', { id }).catch(() => {}); return; }
    if (v2 && !others.some((x) => x.shown)) {
      for (const x of others) x.conceal();
      conn.request('pty.setVisible', { id, visible: false }).catch(() => {});
    }
  }

  /**
   * viewer of an attach: this view's size and role, and how much history it wants. A desktop view
   * on a ranking PC asks with role 'auto' (the PC grants the size by rank).
   */
  function viewerInfo() {
    const r = autoMode() ? 'auto' : role();
    let d = (r === 'owner' || r === 'auto') && fit && !dormantOf() ? fittedSize() : null;
    if (!d) {
      const s = shownSize();
      d = { cols: s.cols || (term ? term.cols : 80), rows: s.rows || (term ? term.rows : 24) };
    }
    return { cols: d.cols, rows: d.rows, role: r, lines: phone ? 1000 : 3000 };
  }

  /**
   * A snapshot reply: reset, take the snapshot's exact size, then write its vt (built for that size:
   * its rows rely on autowrap at `cols`). Only after it was parsed may the view fit or claim.
   */
  function applySnapshot(snap) {
    const s = snap && typeof snap === 'object' ? snap : {};
    const vt = typeof s.vt === 'string' ? s.vt : '';
    resetScreen();
    if (!term) { write(vt); return; }
    const cols = Number.isInteger(s.cols) ? clamp(s.cols, 2, 1000) : 0;
    const rows = Number.isInteger(s.rows) ? clamp(s.rows, 1, 500) : 0;
    if (cols && rows && (term.cols !== cols || term.rows !== rows)) term.resize(cols, rows);
    holdFit++;
    term.write(vt, () => {
      holdFit = Math.max(0, holdFit - 1);
      if (view.closed) return;
      scheduleFit();
      scheduleStick(true);
      if (!holdFit) claimIfFree();
    });
  }

  /**
   * A raw ring (pre-pty2 `buffer`, or pty2's `buffer` mode): reset, take the terminal's size (the ring
   * was written for it, not for this pane), then write it repaired (termfix.js prepareReplay: a sequence
   * cut at its head, the hidden cursor of a Windows 10 ConPTY, not of the bundled one). Fit only after it
   * was parsed.
   */
  function applyReplay(buffer) {
    resetScreen();
    const fixed = prepareReplay(buffer, { windowsHost: !!ctx.windowsPty, conpty: session && session.conpty });
    if (!term) { write(fixed); return; } // write() runs it through `dectcem` (once: no carry reordered)
    const data = dectcem.push(fixed);
    const sz = shownSize();
    const cols = sz.cols ? clamp(sz.cols, 2, 1000) : 0;
    const rows = sz.rows ? clamp(sz.rows, 1, 500) : 0;
    if (cols && rows && (term.cols !== cols || term.rows !== rows)) term.resize(cols, rows);
    if (!data) return;
    holdFit++;
    term.write(data, () => {
      holdFit = Math.max(0, holdFit - 1);
      if (view.closed) return;
      scheduleFit();
      scheduleStick(true);
      if (!holdFit) claimIfFree();
    });
  }

  function resetScreen() {
    dectcem.reset();
    if (term) term.reset();
    else { fallbackText = ''; scheduleFallbackRender(); }
  }

  function write(d) {
    if (!d) return;
    d = dectcem.push(d);
    if (!d) return;
    if (term) { if (shrinks()) term.write(d, scheduleStick); else term.write(d); return; }
    fallbackText += d;
    if (fallbackText.length > 300000) fallbackText = fallbackText.slice(-200000);
    scheduleFallbackRender();
  }

  function scheduleFallbackRender() {
    if (fallbackRaf) return;
    fallbackRaf = requestAnimationFrame(() => {
      fallbackRaf = 0;
      const nearBottom = wrap.scrollHeight - wrap.scrollTop - wrap.clientHeight < 60;
      renderAnsi(fallbackEl, fallbackText);
      if (nearBottom) wrap.scrollTop = wrap.scrollHeight;
    });
  }

  /** A newer Session for this view (pty.changed, a claim or restore reply). */
  function applySession(s) {
    const prev = shownSize();
    const wasFitting = isFitting();
    const wasDormant = !!dormantOf();
    session = s;
    if (s.uid) identity.uid = s.uid;
    if (s.createdAt) identity.createdAt = s.createdAt;
    exited = !!s.exited;
    updateTitle();
    if (rtlModeKey() !== rtlKey) refreshRtl(); // Claude started or stopped: 'visual' ↔ 'implicit'
    if (!v2) noteSizeV1();
    if (isFitting() !== wasFitting) applyLayoutMode();
    else {
      const now = shownSize();
      if (!wasFitting && (now.cols !== prev.cols || now.rows !== prev.rows)) scheduleFit();
    }
    if (v2) reclaimIfDrifted();
    noteRestored(wasDormant);
    renderState();
    // Restarted (here, in a list, or by another device): attach again, so the stream of the new
    // shell surely reaches this view (a delta from the marker line on), and take the size if free.
    if (wasDormant && !dormantOf() && v2 && attached && !removed && !view.closed && conn.online) {
      if (shown()) attach();
      else {
        // Hidden: stop the stream now; showing the view catches up from lastSeq.
        clearTimeout(hideTimer);
        hideTimer = 0;
        conceal();
        hostVisible = false;
      }
      return;
    }
    claimIfFree();
  }

  /* ------------------------------------------------------------ visibility (pty2) */

  /** The tab or the page was shown or hidden: stop the stream after a grace period, or resume it. */
  function visibilityChanged() {
    if (shown()) {
      if (hideTimer) { clearTimeout(hideTimer); hideTimer = 0; }
      if (!hostVisible && !removed && !view.closed && conn.online) reveal();
      return;
    }
    if (hideTimer || !hostVisible) return;
    hideTimer = setTimeout(() => { hideTimer = 0; conceal(); }, HIDE_GRACE_MS);
  }

  function conceal() {
    if (shown() || !v2 || !attached || !hostVisible || removed || view.closed || !conn.online) return;
    // Another view of this terminal in the page is shown: the shared attachment keeps streaming
    // (that view hides it, for both, once it is hidden too).
    if (otherPeers().some((x) => x.shown)) return;
    hostVisible = false;
    for (const x of otherPeers()) if (x.live) x.conceal();
    conn.request('pty.setVisible', { id, visible: false }).catch(() => {});
  }

  function reveal() {
    const fresh = deferred; // reconnected while hidden: no attachment exists on the PC yet
    hostVisible = true;
    deferred = false;
    attach({ reveal: !fresh });
  }

  /* ------------------------------------------------------------ size owner (pty2) */

  /** The size that fits this pane at the chosen font, or null when it has no size (hidden). */
  function fittedSize() {
    if (!term || !fit || !wrap.clientWidth || !wrap.clientHeight) return null;
    if (term.options.fontSize !== fontSize) { term.options.fontSize = fontSize; refreshRtl(); } // fit at the chosen font
    let dims;
    try { dims = fit.proposeDimensions(); } catch { dims = null; }
    if (!dims || !Number.isFinite(dims.cols) || !Number.isFinite(dims.rows)) return null;
    return { cols: clamp(Math.floor(dims.cols), 20, 500), rows: clamp(Math.floor(dims.rows), 4, 300) };
  }

  /**
   * pty.claimSize. mode 'force' (Fit to This Window, a phone that controls the size, an older PC):
   * this view takes the terminal's size and renders at it right away. mode 'auto' (a desktop view on
   * a ranking PC): the PC decides by rank, so the view renders the reply's size (no pre-resize).
   * Resolves true when this view holds the size afterwards (force: when the PC answered).
   */
  async function claim(dims, mode = 'force') {
    if (!v2 || !attached || removed || exited || view.closed || !conn.online) return false;
    const d = dims || fittedSize();
    if (!d) return false;
    const auto = mode === 'auto';
    const wasFitting = isFitting();
    if (!auto) {
      claimDims = d;
      lastSent = d;
      if (term && (term.cols !== d.cols || term.rows !== d.rows)) term.resize(d.cols, d.rows);
      if (isFitting() !== wasFitting) applyLayoutMode();
    }
    try {
      const s = await conn.request('pty.claimSize', { id, cols: d.cols, rows: d.rows, mode });
      claimDims = null;
      if (s && typeof s === 'object' && s.id === id && sameShell(s)) {
        if (auto && ownsSizeOf(s)) lastSent = d;
        applySession(s);
      } else { applyLayoutMode(); updateSub(); }
      return auto ? ownsSize() : true;
    } catch (err) {
      claimDims = null;
      // The terminal kept its size (e.g. its host was reconnecting). Not retried from here (that would
      // loop while the host is down): the pty.changed that follows the reconnect claims again
      // (reclaimIfDrifted), or this view renders at the PC's size when it no longer owns it.
      reclaimKey = '';
      applyLayoutMode();
      console.warn('[termpocket] pty.claimSize failed', err);
      return false;
    }
  }

  /**
   * pty2: this view owns the size but the PC reports another one (a claim that failed, a host that came
   * back with its old size): claim again, once per reported size (no loop with a host that keeps
   * answering another size).
   */
  function reclaimIfDrifted() {
    if (!term || !attached || exited || removed || view.closed || claimDims || holdFit || !isFitting()) return;
    const now = shownSize();
    if (!now.cols || !now.rows) return;
    if (now.cols === term.cols && now.rows === term.rows) { reclaimKey = ''; return; }
    const key = `${now.cols}x${now.rows}`;
    if (reclaimKey === key) return;
    reclaimKey = key;
    lastSent = now; // so doFit sends the fitted size
    scheduleFit();
  }

  /** Terminals v1: a pty.changed size this view did not send means another client resized the PTY. */
  function noteSizeV1() {
    if (!fitMode || !fit || !term || !attached || exited) return;
    const now = shownSize();
    if (!now.cols || !now.rows) return;
    if (now.cols === lastSent.cols && now.rows === lastSent.rows) { elsewhere = false; return; }
    // A resize of this view is still on its way (debounce, round trip): the old size is not "elsewhere".
    // Look again once that window is over (another client's resize may have landed inside it, and no
    // later pty.changed may come).
    const wait = SIZE_ECHO_MS - (Date.now() - sizeSentAt);
    if (wait > 0) {
      if (!echoTimer) {
        echoTimer = setTimeout(() => {
          echoTimer = 0;
          if (view.closed || v2) return;
          const was = isFitting();
          noteSizeV1();
          if (isFitting() !== was) applyLayoutMode();
          updateSub();
        }, wait + 50);
      }
      return;
    }
    if (now.cols !== term.cols || now.rows !== term.rows) elsewhere = true;
  }

  /** Terminals v1: take the size back (focus, showing the tab again). */
  function reclaimV1() {
    if (v2 || !fitMode) return;
    const was = elsewhere;
    elsewhere = false;
    if (was) applyLayoutMode();
    doFit(true);
  }

  /**
   * Nobody owns the size (the owner left): a visible owner view takes it. Not on a ranking PC: there
   * the size stays until a ranked device attaches visibly or is focused (no claims from events).
   */
  const claimFree = debounce(() => {
    if (!v2 || autoMode() || role() !== 'owner' || !shown() || !attached || exited || removed || view.closed || claimDims || holdFit) return;
    const sz = session.size && typeof session.size === 'object' ? session.size : null;
    if (!sz || sz.owner) return;
    claim();
  }, CLAIM_FREE_MS);
  function claimIfFree() {
    const sz = session.size && typeof session.size === 'object' ? session.size : null;
    if (v2 && sz && !sz.owner && !exited && !autoMode() && role() === 'owner') claimFree();
  }

  /* ------------------------------------------------------------- input */

  function sendInput(d) {
    if (!d) return;
    if (exited || removed) { haptic(20); return; }
    if (!conn.online) {
      if (Date.now() - lastInputErr > 3000) { lastInputErr = Date.now(); toast('Not connected — input dropped', { type: 'warn' }); }
      return;
    }
    conn.request('pty.input', { id, d }).catch((err) => {
      if (Date.now() - lastInputErr > 3000) { lastInputErr = Date.now(); toastError(err, 'Input failed'); }
    });
  }

  /**
   * Desktop clipboard keys, like Windows Terminal: Ctrl+C copies when text is selected (otherwise it
   * is the usual interrupt), Ctrl+Shift+C copies, Ctrl+V / Ctrl+Shift+V paste through the browser's
   * own paste event (xterm turns it into input, honouring bracketed-paste mode). On a Mac, Control+C
   * always goes to the shell and ⌘C / ⌘V are the browser's copy and paste. A viewer's zoom keys:
   * Ctrl+= / Ctrl+− / Ctrl+0 (⌘ on a Mac). Shift+Enter in Claude and the word / line keys: editKeys.
   */
  function desktopKeys(e) {
    if (e.type !== 'keydown') return true;
    const mac = OS === 'mac';
    const zoomMod = mac ? e.metaKey && !e.ctrlKey : e.ctrlKey && !e.metaKey;
    if (zoomMod && !e.altKey && !e.shiftKey && viewing()) {
      const z = e.key === '=' || e.key === '+' ? 1 : e.key === '-' ? -1 : e.key === '0' ? 0 : null;
      if (z !== null) {
        if (z === 0) zoomToFit(); else zoomBy(z);
        e.preventDefault();
        e.stopPropagation();
        return false;
      }
    }
    const hints = rtl && rtl.hints;
    const claude = claudeRunningIn(session) || !!(hints && (hints.claudeTitle || hints.claudeScreen));
    const seq = editKeys(e, {
      mac, claude, windows: !!ctx.windowsPty || isWindowsSession(session), shell: String(session.shell || ''),
    });
    if (seq) { e.preventDefault(); e.stopPropagation(); term.input(seq); return false; }
    if (mac) return true;
    if (!e.ctrlKey || e.altKey || e.metaKey) return true;
    const k = (e.key || '').toLowerCase();
    if (k === 'c' && (e.shiftKey || term.hasSelection())) {
      if (term.hasSelection()) {
        copyText(term.getSelection()).then((ok) => { if (!ok) toast('Copy failed', { type: 'err' }); });
        term.clearSelection();
      }
      e.preventDefault();
      return false;
    }
    if (k === 'v') return false;
    return true;
  }

  function focusTerminal() {
    if (term) term.focus();
    else cmdInput.focus();
  }

  async function paste() {
    let text = await readClipboard();
    if (text == null) {
      text = await promptDialog({ title: 'Paste into terminal', message: 'Clipboard access isn’t available here — paste the text below.', multiline: true, mono: true, confirmText: 'Paste' });
    }
    if (!text) return;
    if (term) term.paste(text); // honours bracketed-paste mode; routes through onData
    else sendInput(text);
  }

  function submitCmd(text) {
    if (dormantOf()) { toast('This terminal ended with a restart — restart it first', { type: 'warn' }); return false; }
    if (exited || removed) { toast('This terminal has exited', { type: 'warn' }); return false; }
    sendInput(text + '\r');
    return true;
  }

  /* --------------------------------------------------------- sizing */

  /** This view fits the terminal to its pane (else: renders at the terminal's size). */
  function isFitting() {
    if (!fit) return false;
    if (!v2) return fitMode && !elsewhere;
    if (dormantOf()) return false;
    if (autoMode()) return ownsSize() || !!claimDims; // claimDims: a Fit to This Window in flight
    return role() === 'owner' && (ownsSize() || !!claimDims);
  }
  /** A desktop view that shows another device's size (zoom instead of font size; never resizes). */
  const viewing = () => !!term && !phone && v2 && attached && !isFitting();
  /** Fixed rendering that scales the font down to the pane (desktop look, or any pty2 viewer). */
  const shrinks = () => !!term && !isFitting() && (vsLook || v2);

  function scheduleFit() {
    if (fitRaf) return;
    fitRaf = requestAnimationFrame(() => { fitRaf = 0; doFit(false); });
  }

  const sendResize = debounce((cols, rows) => {
    if (!attached || exited || removed || !conn.online) return;
    if (v2) {
      // Only the size owner sends sizes; pty.claimSize keeps it the owner (a ranked desktop view
      // asks with mode 'auto', so a device of a higher rank that took the size meanwhile keeps it).
      if (ownsSize()) claim({ cols, rows }, autoMode() ? 'auto' : 'force');
      return;
    }
    conn.request('pty.resize', { id, cols, rows }).catch((err) => console.warn('[termpocket] pty.resize failed', err));
  }, 150);

  function doFit(force) {
    if (!term) return;
    // A hidden tab (display:none) has no size: never shrink the PC terminal to nothing.
    if (!wrap.clientWidth || !wrap.clientHeight) return;
    if (holdFit) return; // a snapshot is being parsed at its own size; its callback fits again
    if (isFitting()) {
      const dims = fittedSize();
      if (!dims) return;
      const { cols, rows } = dims;
      if (term.cols !== cols || term.rows !== rows) term.resize(cols, rows);
      if (!claimDims && (force || cols !== lastSent.cols || rows !== lastSent.rows)) {
        lastSent = { cols, rows };
        sizeSentAt = Date.now();
        sendResize(cols, rows);
      }
    } else {
      const sz = shownSize();
      const cols = sz.cols || term.cols;
      const rows = sz.rows || term.rows;
      if (term.cols !== cols || term.rows !== rows) term.resize(cols, rows);
      if (shrinks()) scheduleShrink();
    }
    updateSub();
  }

  function scheduleShrink(pass = 0) {
    if (shrinkRaf) return;
    shrinkRaf = requestAnimationFrame(() => { shrinkRaf = 0; shrinkToPane(pass); });
  }

  /**
   * Fixed size: the font that makes the PTY's grid fit the pane (at most fontSize). A desktop
   * viewer: the whole grid (both ways) at 7 px or more in 0.5 px steps, centred (letterbox) when it
   * is smaller than the pane; below 7 px it scrolls, pinned to the cursor row. A zoomed viewer uses
   * its zoom font and scrolls both ways. A phone: as before (quarter pixels).
   */
  function shrinkToPane(pass) {
    if (!term || isFitting() || view.closed) return;
    const xt = host.querySelector('.xterm');
    const r = xt && xt.getBoundingClientRect();
    if (!r || !r.width || !r.height || !wrap.clientWidth) return;
    const cs = getComputedStyle(wrap);
    const w = wrap.clientWidth - parseFloat(cs.paddingLeft || 0) - parseFloat(cs.paddingRight || 0);
    const hh = wrap.clientHeight - parseFloat(cs.paddingTop || 0) - parseFloat(cs.paddingBottom || 0);
    const cur = term.options.fontSize || fontSize;
    let next;
    let step = 0.25;
    if (!phone) {
      const byW = (cur * w) / r.width;
      const byH = (cur * hh) / r.height;
      const cap = Math.max(fontSize, VIEW_MIN_FONT);
      fitFont = Math.floor(clamp(Math.min(byW, byH), VIEW_MIN_FONT, cap) * 2) / 2;
      // The pane grew past the zoom: the whole grid fits again.
      if (zoomed != null && zoomed <= fitFont) zoomed = null;
      next = zoomed != null ? zoomed : fitFont;
      wrap.classList.toggle('letterbox', zoomed == null && Math.min(byW, byH) >= VIEW_MIN_FONT);
      step = 0.5;
    } else {
      const minFont = Math.min(PHONE_MIN_FONT, fontSize);
      const byW = (cur * w) / r.width;
      const byH = Math.max((cur * hh) / r.height, Math.min(11, fontSize));
      next = Math.floor(clamp(Math.min(byW, byH, fontSize), minFont, fontSize) * 4) / 4;
    }
    if (Math.abs(next - cur) >= step) {
      term.options.fontSize = next;
      refreshRtl();
      if (pass < 4) scheduleShrink(pass + 1);
    }
    scheduleStick(pass === 0);
  }

  /** Viewer zoom: +1 from the fitting size, −1 back down (below the fitting size: fit again). */
  function zoomBy(delta) {
    if (!viewing()) return;
    const cur = zoomed != null ? zoomed : (fitFont || term.options.fontSize || fontSize);
    const next = clamp(Math.round(cur) + (delta > 0 ? 1 : -1), VIEW_MIN_FONT, MAX_FONT);
    zoomed = delta < 0 && next <= fitFont ? null : next;
    if (zoomed == null) followOut = true;
    scheduleShrink();
    updateSub();
  }

  /** Viewer: Zoom to Fit (the whole grid in the pane again). */
  function zoomToFit() {
    if (!viewing()) return;
    zoomed = null;
    followOut = true;
    scheduleShrink();
    updateSub();
  }

  /** true when the cursor row is inside the wrap's visible area, else {top, ch} of that row. */
  function cursorInView() {
    if (!term) return true;
    const screen = host.querySelector('.xterm-screen');
    const r = screen && screen.getBoundingClientRect();
    if (!r || !r.height) return true;
    const ch = r.height / term.rows;
    const top = r.top - wrap.getBoundingClientRect().top + wrap.scrollTop + term.buffer.active.cursorY * ch;
    return top >= wrap.scrollTop - 1 && top + ch <= wrap.scrollTop + wrap.clientHeight + 1 ? true : { top, ch };
  }

  function scheduleStick(force = false) {
    if (force === true) followOut = true;
    if (stickRaf || !shrinks()) return;
    stickRaf = requestAnimationFrame(() => {
      stickRaf = 0;
      if (!followOut || wrap.scrollHeight <= wrap.clientHeight + 2) return;
      const c = cursorInView();
      if (c !== true) wrap.scrollTop = Math.max(0, c.top + c.ch * 2 - wrap.clientHeight);
    });
  }
  wrap.addEventListener('scroll', () => { if (shrinks()) followOut = cursorInView() === true; }, { passive: true });

  function fitNow({ quiet = false } = {}) {
    if (!fit) { if (!quiet) toast('Fit addon missing — cannot fit', { type: 'warn' }); return; }
    if (v2) {
      // "Fit here": claim the size once (a phone viewer stays a viewer afterwards).
      if (dormantOf() || exited) return;
      requestAnimationFrame(() => {
        const d = fittedSize();
        if (!d) return;
        claim(d).then((ok) => { if (ok && !quiet) toast(`Resized to ${d.cols}×${d.rows}`, { timeout: 1400 }); });
      });
      return;
    }
    fitMode = true;
    userChoseFit = true;
    elsewhere = false;
    applyLayoutMode();
    requestAnimationFrame(() => {
      doFit(true);
      if (!quiet) toast(`Resized to ${term.cols}×${term.rows}`, { timeout: 1400 });
    });
  }

  function applyLayoutMode() {
    const fitting = isFitting();
    wrap.classList.toggle('fixed', !fitting);
    if (fitting) { wrap.classList.remove('letterbox'); zoomed = null; }
    scheduleFit();
  }

  function setFont(n) {
    const next = clamp(n, MIN_FONT, MAX_FONT);
    if (next === fontSize) return;
    fontSize = next;
    store.set(fontKey, fontSize);
    if (term) { term.options.fontSize = fontSize; refreshRtl(); }
    else if (fallbackEl) fallbackEl.style.fontSize = `${fontSize}px`;
    scheduleFit();
  }
  if (fallbackEl) fallbackEl.style.fontSize = `${fontSize}px`;

  /** "Control size from this phone" (remembered per terminal), or this desktop view's role. */
  function toggleOwner() {
    if (phone) {
      const u = session.uid;
      if (!u) return;
      const on = !ownerPref();
      if (on) store.set(ownerKey(u), true);
      else store.del(ownerKey(u));
      ownerPrefOf = { uid: u, on };
      applyLayoutMode();
      if (!on) { updateSub(); return; }
      attach().then(() => { if (attached && !ownsSize()) claim(); });
      return;
    }
    roleOverride = role() === 'owner' ? 'view' : null;
    applyLayoutMode();
    if (role() === 'owner') claim();
    else updateSub();
  }

  /* --------------------------------------------------------- chrome */

  function updateTitle() {
    const t = sessionLabel(session);
    titleEl.textContent = t;
    titleEl.title = t;
    updateSub();
    const d = dormantOf();
    if (onTitle) onTitle(t, [sessionTooltip(session), d ? endedText(d) : ''].filter(Boolean).join(' · '));
  }

  /**
   * The size chip while another device (or nobody, for a viewer) holds the size. Phone: "Size set by
   * LAPTOP-B · Fit here". Desktop: "Sized by WINDOWS-PC" (or "Sized for MACBOOK", the creator, when
   * nobody holds it) · Fit to This Window.
   */
  function sizeChip() {
    if (!v2) return elsewhere && attached && !exited && !removed && fit ? { text: 'Size set by another device' } : null;
    if (!attached || exited || removed || !fit || claimDims || ownsSize()) return null;
    const sz = session.size && typeof session.size === 'object' ? session.size : null;
    if (!sz) return null;
    const who = ownerLabel(sz.owner);
    if (phone) {
      if (!who && role() === 'owner') return null; // nobody owns it: this view claims it in a moment
      return { text: who ? `Size set by ${who}` : '' };
    }
    if (!who && !autoMode() && role() === 'owner') return null; // this view claims it in a moment
    const text = who ? `Sized by ${who}` : `Sized for ${creatorLabel(sz.creator) || 'another screen'}`;
    return { text, desk: true };
  }

  function updateSub() {
    const parts = [];
    const cols = term ? term.cols : session.cols;
    const rows = term ? term.rows : session.rows;
    if (cols && rows) parts.push(`${cols}×${rows}`);
    if (session.shell) parts.push(session.shell);
    if (session.mirror) parts.push('mirrored in VS Code');
    if (!v2 && !fitMode && fit) parts.push('fixed size');
    const note = restoredUntil > Date.now() ? restoredText(session.restored) : '';
    const chip = sizeChip();
    const key = JSON.stringify([parts, note, chip]);
    if (key === subKey) return;
    subKey = key;
    const chipEl = () => (chip ? h('span', { class: 'term-size-chip' },
      chip.text ? h('span', { class: 'term-size-who' }, chip.text) : null,
      chip.desk
        ? h('button', { type: 'button', class: 'term-size-fit', title: FIT_WINDOW_TIP, onClick: () => fitNow() }, 'Fit to This Window')
        : h('button', { type: 'button', class: 'term-size-fit', title: 'Resize the terminal to this view', onClick: () => fitNow() }, 'Fit here')) : null);
    setChildren(subEl,
      note ? h('span', { class: 'term-sub-note' }, note) : null,
      h('span', { class: 'term-sub-text' }, (note && parts.length ? ' · ' : '') + parts.join(' · ')),
      chipEl());
    setChildren(floatEl, note ? h('span', { class: 'term-sub-note' }, note) : null, chipEl());
    floatEl.hidden = !note && !chip;
  }

  /** A restart brought this terminal back: say so in the sub-line for 10 s. */
  function noteRestored(wasDormant) {
    const r = session.restored && typeof session.restored === 'object' ? session.restored : null;
    if (!r || !r.at || r.at === restoredSeenAt) return;
    restoredSeenAt = r.at;
    if (!wasDormant && Math.abs(Date.now() - r.at) > RESTORED_RECENT_MS) return; // an old restart
    restoredUntil = Date.now() + RESTORED_NOTE_MS;
    clearTimeout(restoredTimer);
    restoredTimer = setTimeout(() => { restoredTimer = 0; restoredUntil = 0; updateSub(); }, RESTORED_NOTE_MS);
    updateSub();
  }

  function setStatus(text, tone = '') {
    statusEl.hidden = !text;
    statusEl.textContent = text || '';
    statusEl.className = `term-status ${tone}`;
  }

  function setOverlay(text) {
    overlay.hidden = !text;
    setChildren(overlay, text ? [h('span', { class: 'spinner' }), h('span', text)] : []);
  }

  function showBanner(node) {
    setChildren(bannerSlot, node);
  }

  function renderState(errMsg) {
    const dormant = dormantOf();
    if (onState) onState(removed ? 'err' : (exited || dormant) ? 'exited' : null);
    updateSub();
    if (removed) {
      showBanner(banner(errMsg ? `Terminal unavailable: ${errMsg}` : 'This terminal was closed on the PC.', {
        tone: 'err',
        actions: [btn('Close', { small: true, onClick: () => view.close() })],
      }));
      cmdInput.disabled = true;
      return;
    }
    if (dormant) {
      // Ended by a reboot: the last screen stays readable; Restart starts the shell again.
      const restorable = dormant.restorable !== false;
      const where = typeof dormant.lastCwd === 'string' && dormant.lastCwd ? ` in ${dormant.lastCwd}` : '';
      const text = restorable
        ? `${endedText(dormant)}. Restart starts it again${where}${dormant.claude ? ' and resumes Claude' : ''}.`
        : `${endedText(dormant)}. It ran a program, not a shell, so it is not started again.`;
      showBanner(banner(text, {
        tone: 'warn', iconName: 'restart',
        actions: [
          restorable ? btn('Restart', { small: true, variant: 'primary', onClick: () => restart() }) : null,
          btn('Remove', { small: true, variant: 'ghost', onClick: () => killSession(false) }),
          btn('Close', { small: true, onClick: () => view.close() }),
        ].filter(Boolean),
      }));
      cmdInput.disabled = true;
      return;
    }
    cmdInput.disabled = false;
    if (exited) {
      const code = session.exitCode;
      showBanner(banner(`Process exited${code != null ? ` with code ${code}` : ''}.`, {
        tone: code === 0 ? 'info' : 'warn',
        actions: [
          btn('Remove', { small: true, variant: 'ghost', onClick: () => killSession(false) }),
          btn('Close', { small: true, onClick: () => view.close() }),
        ],
      }));
      return;
    }
    if (!fallbackEl) showBanner(null);
  }

  /** pty.restore: the shell starts again in its last folder (a Claude tab resumes its conversation). */
  let restarting = false;
  async function restart() {
    if (restarting || !conn.online) { if (!conn.online) toast('Not connected to the PC', { type: 'warn' }); return; }
    restarting = true;
    try {
      const s = await conn.request('pty.restore', { id }, { timeout: 30000 });
      // applySession attaches again when it sees the terminal come back (a delta from the marker
      // line on); a pty.changed that came first already did.
      if (s && typeof s === 'object' && s.id === id && sameShell(s)) applySession(s);
      else attach();
      requestAnimationFrame(() => focusTerminal());
    } catch (err) {
      toastError(err, 'Restart failed');
    } finally {
      restarting = false;
    }
  }

  async function killSession(ask) {
    // Ask only when something runs in it (pty2: pty.procs), or for a Claude tab; before pty2, always.
    if (ask && !(await confirmTerminalKill(conn, { ...session, id }, session.mirror ? ' (also in VS Code)' : ''))) return;
    try {
      await conn.request('pty.kill', { id });
      removed = true;
      view.close();
    } catch (err) { toastError(err, dormantOf() ? 'Remove failed' : 'Kill failed'); }
  }

  async function rename() {
    const name = await promptDialog({ title: 'Rename terminal', value: renamePrefill(session), confirmText: 'Rename', validate: (v) => (v.trim() ? null : 'Name can’t be empty') });
    if (name == null) return;
    try {
      await conn.request('pty.rename', { id, title: name.trim() });
      session = { ...session, title: name.trim(), titleSet: true };
      updateTitle();
    } catch (err) { toastError(err, 'Rename failed'); }
  }

  /** "Reset name" (feature ptyTitle): the host drops the user's name; pty.changed brings the new label. */
  async function resetName() {
    try {
      await conn.request('pty.rename', { id, reset: true });
      session = { ...session, titleSet: false };
      updateTitle();
    } catch (err) { toastError(err, 'Reset name failed'); }
  }

  /** ⋯ → Arabic/RTL display: the shared setting (every terminal in the app follows it). */
  function rtlAction() {
    if (!term) return null;
    const on = getRtlSetting() !== 'off';
    return {
      label: `${RTL_MENU_LABEL}: ${on ? 'on' : 'off'}`,
      sub: on ? 'Arabic, Persian and Hebrew rows are reordered and joined. Tap to show text as the program wrote it'
        : 'Text is shown as the program wrote it. Tap to reorder and join Arabic, Persian and Hebrew',
      iconName: 'globe',
      onSelect: () => toggleRtlSetting(),
    };
  }

  function bufferText(maxLines = 3000) {
    if (!term) return fallbackText.replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, '');
    const buf = term.buffer.active;
    const start = Math.max(0, buf.length - maxLines);
    const lines = [];
    for (let i = start; i < buf.length; i++) {
      const line = buf.getLine(i);
      lines.push(line ? line.translateToString(true) : '');
    }
    return lines.join('\n').replace(/\s+$/, '');
  }

  async function copyOut() {
    if (term && term.hasSelection()) {
      const ok = await copyText(term.getSelection());
      toast(ok ? 'Selection copied' : 'Copy failed', { type: ok ? 'ok' : 'err' });
      return;
    }
    const text = bufferText();
    const ta = h('textarea', { class: 'input textarea mono copy-area', readOnly: true, spellcheck: false });
    ta.value = text;
    const s = sheet({
      title: 'Terminal text',
      subtitle: 'Select a part, or copy everything',
      content: [ta, h('div', { class: 'sheet-actions' },
        btn('Copy all', {
          variant: 'primary', iconName: 'copy',
          onClick: async () => {
            const ok = await copyText(text);
            toast(ok ? 'Copied to phone clipboard' : 'Copy failed', { type: ok ? 'ok' : 'err' });
            if (ok) s.close();
          },
        }))],
    });
    requestAnimationFrame(() => { ta.scrollTop = ta.scrollHeight; });
  }

  /** The size items of the menu: pty2 roles, or the pre-pty2 fit toggle. */
  function sizeActions() {
    if (!v2) {
      return [
        { label: 'Fit to screen', sub: embedded ? 'Resize the PC terminal to this pane' : 'Resize the PC terminal to this phone', iconName: 'fit', onSelect: fitNow },
        fit && {
          label: fitMode ? 'Keep PC size (stop auto-fit)' : 'Auto-fit on rotate / keyboard',
          iconName: 'maximize',
          onSelect: () => { fitMode = !fitMode; userChoseFit = true; applyLayoutMode(); if (fitMode) doFit(true); else updateSub(); },
        },
      ];
    }
    if (dormantOf() || exited || removed) return [];
    const who = ownerLabel(session.size && session.size.owner);
    const holder = ownsSize() ? 'This view sets the size' : (who ? `Size set by ${who}` : 'Nobody sets the size now');
    if (phone) {
      return [
        { label: 'Fit to this phone', sub: `${holder}; resize the terminal to this phone once`, iconName: 'fit', onSelect: fitNow },
        session.uid && fit && {
          label: role() === 'owner' ? 'Stop controlling size from this phone' : 'Control size from this phone',
          sub: role() === 'owner' ? 'Show the size other devices set, scaled to fit' : 'This phone sets the size whenever you use this terminal',
          iconName: 'maximize', onSelect: toggleOwner,
        },
      ];
    }
    return [
      { label: 'Fit to This Window', sub: `${holder}. ${FIT_WINDOW_TIP}`, iconName: 'fit', onSelect: fitNow },
      viewing() && { label: 'Zoom to Fit', sub: 'Show the whole terminal in this window', iconName: 'maximize', onSelect: zoomToFit },
      fit && {
        label: role() === 'owner' ? 'Keep the size other devices set' : 'Control the size from here',
        sub: role() === 'owner' ? 'This view stops resizing the terminal' : 'Clicking into this terminal resizes it to this pane',
        iconName: 'maximize', onSelect: toggleOwner,
      },
    ];
  }

  function showMenu() {
    const dormant = dormantOf();
    const restorable = !!dormant && dormant.restorable !== false;
    actionSheet({
      title: sessionLabel(session),
      subtitle: dormant ? endedText(dormant) : [session.shell, session.cwd, session.pid ? `pid ${session.pid}` : ''].filter(Boolean).join(' · '),
      actions: [
        restorable && { label: 'Restart', sub: dormant.claude ? 'Start the shell again and resume Claude' : 'Start the shell again in its last folder', iconName: 'restart', onSelect: restart },
        ...sizeActions(),
        { label: showCmdline ? 'Hide command line' : 'Show command line', iconName: 'type',
          onSelect: () => { showCmdline = !showCmdline; cmdForm.hidden = !showCmdline; store.set(cmdKey, showCmdline); scheduleFit(); } },
        embedded && { label: showKeys ? 'Hide extra keys' : 'Show extra keys', iconName: 'keyboard', onSelect: () => setShowKeys(!showKeys) },
        { label: 'Copy text', sub: term && term.hasSelection() ? 'Copy the current selection' : 'Open the scrollback as text', iconName: 'copy', onSelect: copyOut },
        { label: 'Paste', iconName: 'paste', onSelect: paste },
        { label: 'Clear screen (phone only)', iconName: 'x', onSelect: () => { if (term) term.clear(); else { fallbackText = ''; scheduleFallbackRender(); } } },
        rtlAction(),
        { label: 'Rename…', iconName: 'edit', onSelect: rename, disabled: removed },
        canResetName(session, has('ptyTitle')) && !removed
          && { label: 'Reset name', sub: 'Show the running program’s title, or the shell name', iconName: 'restart', onSelect: resetName },
        dormant
          ? { label: 'Remove', sub: 'Forget this terminal and its output', iconName: 'trash', danger: true, onSelect: () => killSession(false) }
          : exited
            ? { label: 'Remove from list', iconName: 'trash', danger: true, onSelect: () => killSession(false) }
            : { label: 'Kill terminal', iconName: 'trash', danger: true, onSelect: () => killSession(true), disabled: removed },
      ],
    });
  }

  /* --------------------------------------------------------- teardown */

  function cleanup() {
    for (const off of offs) off();
    ro.disconnect();
    sendResize.cancel();
    claimFree.cancel();
    clearTimeout(hideTimer);
    clearTimeout(retryTimer);
    clearTimeout(restoredTimer);
    clearTimeout(echoTimer);
    if (fitRaf) cancelAnimationFrame(fitRaf);
    if (shrinkRaf) cancelAnimationFrame(shrinkRaf);
    if (stickRaf) cancelAnimationFrame(stickRaf);
    if (fallbackRaf) cancelAnimationFrame(fallbackRaf);
    if (attached && !removed) releaseAttachment();
    attached = false;
    dropPeer(conn, id, peer);
    gate.reset();
    try { rtl && rtl.dispose(); } catch { /* ignore */ }
    rtl = null;
    try { term && term.dispose(); } catch { /* ignore */ }
  }

  return {
    id,
    close: () => view.close(),
    back: () => (view.embedded ? view.back() : (view.back(), true)),
    focus: () => { if (!view.closed) focusTerminal(); },
    /** The view's tab or panel is shown again: resume the stream (pty2) and fit. */
    onActivate: () => {
      if (view.closed) return;
      paneActive = true;
      visibilityChanged();
      // Pre-pty2: showing the terminal again takes its size back from another client (as focus does).
      if (!v2 && elsewhere && attached && !holdFit && document.hasFocus()) reclaimV1();
      else scheduleFit();
    },
    /** The view's tab or panel was hidden: after 2.5 s the PC stops sending its output (pty2). */
    onDeactivate: () => {
      if (view.closed) return;
      paneActive = false;
      visibilityChanged();
    },
    /** Resize the PTY (and a mirroring VS Code terminal) to this view: Fit to This Window (mode 'force'). */
    fit: (o) => { if (!view.closed) fitNow(o && typeof o === 'object' ? o : {}); },
    setFont: (n) => { if (!view.closed) setFont(n); },
    /** A desktop view showing another device's size: zoom, never resizing the terminal. */
    get viewing() { return !view.closed && viewing(); },
    zoomIn: () => { if (!view.closed) zoomBy(1); },
    zoomOut: () => { if (!view.closed) zoomBy(-1); },
    zoomToFit: () => { if (!view.closed) zoomToFit(); },
    /** Restart a dormant terminal (pty.restore). */
    restart: () => { if (!view.closed && dormantOf()) restart(); },
    /** Extra-keys row (desktop: hidden by default; the workbench panel's "…" menu toggles it). */
    toggleKeys: () => { if (!view.closed) setShowKeys(!showKeys); },
    get keysShown() { return showKeys; },
    get fontSize() { return fontSize; },
    /** The shell behind this view no longer exists (killed, or the agent restarted). */
    get gone() { return removed; },
    get closed() { return view.closed; },
  };
}
