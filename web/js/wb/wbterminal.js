// TERMINAL panel view (builder C), VS Code style: the active terminal fills the panel, the
// terminal tabs list sits on the right (icon + name, hover trash, context menu, resizable).
// Terminals are THAT VS Code window's (terminals.list / terminals.changed):
//   * mirrored ones (isMirror + ptyId) → the agent PTY view (termview.js, full history, input);
//   * ordinary ones → the Live view (vsterm.js: terminals.attach / term.raw / terminals.input).
// Both views are reused as-is, embedded into a pane (openView embed), with their own header hidden
// by CSS and the Dark Modern terminal colours passed as ctx.termTheme.
// "+" = terminals.create (mirrored by default, so it has its whole history here); the chevron
// offers an ordinary VS Code terminal; trash = terminals.dispose.
//
// Without a VS Code window (source without the 'vscode' capability, e.g. the desktop app's
// workspace source, backend.js) the panel lists the machine's durable terminals instead (pty.*
// through the backend's terminals.* shim): create / attach / kill / rename, all in the agent PTY
// view. Closing the panel or the window only detaches; the terminals keep running.
// With a folder open (wb.windowId = the workspace id) the list is that folder's terminals only, as in
// VS Code, and under them those of the repository's other worktrees (2.5: git.worktrees), one group per
// worktree that has terminals: "app-fix · fix-login", with a "+". They open here as they are, without
// moving. "New Terminal in Worktree..." starts one in any worktree. "Show Other Terminals on This PC" (a check item in the "…" menu, the "∨" menu and a tab's
// context menu; off by default, store wbTermShowOthers) adds the machine's other terminals as a
// collapsible "Other terminals on this PC" group under them (click: attach here without moving it;
// context menu: Move to this Folder = terminals.assign). While it is off, terminals.others is
// asked only for the worktrees, and the `others` of terminals.changed are ignored. The order and the active terminal live in
// the folder's state document (wb.state key `terminals`), adopted live when another device changes them.
// Terminals v2 (feature `pty2`): a terminal ended by a reboot is dormant ("(ended by restart 09:12)",
// Restart Terminal / Restart All Terminals / Remove Terminal), killing asks only when something runs
// (terminals.procs), "New Claude Terminal", the "After a Restart" setting (terminals.policy), and new
// terminals are created at the panel's size (no fit afterwards).
// Names (PROTOCOL §10.17): a durable terminal's tab shows its sessionLabel() (backend.js `name`: the
// user's name, else the running program's OSC 0/2 title, else the shell), and so does a mirrored VS Code
// terminal once its session has a user name or a program title; pty.changed re-labels the tabs.
// "Reset name" (feature `ptyTitle`) drops the user's name. "Arabic/RTL Display" toggles the shared
// RTL setting (rtlview.js).
// Shells (workspace source): the "+" dropdown lists the PC's shells (pty.shells: "New Terminal: Git Bash",
// "New Terminal: PowerShell", …, the default one marked) and "Set Default Shell…", a quick pick that stores
// the choice in config.json (pty.setDefaultShell); "+" itself starts the default shell. An older PC without
// pty.shells keeps the plain menu.
// Always-on (desktop app: workbench.js app.alwaysOn): while the PC of this window's folder is offline —
// also in a copy on this computer linked to an offline PC — its terminals of that folder are listed
// under "Terminals on <PC>" from the shelf (sync.shelf.list on this computer: the last output each one
// left on the relay, "WINDOWS-PC (offline) · last output 14:02"); one opens read-only (termview.js
// readOnly, sync.shelf.get). The list goes when the PC is back.
// Handoff (2.4, desktop app only, when this computer's engine lists the feature `handoff`): every other
// computer's shelf terminals (sync.handoff.get peers, off or on). This folder's are listed under
// "Terminals on WINDOWS-PC (off)" / "Running on MACBOOK": a shelf terminal of this folder on that
// computer, or one whose folder (Claude's last folder first) maps into this folder or one of its worktree
// copies (sync.handoff.map); without a folder, all of them. The others only with Show Other Terminals on
// This PC, as the collapsed group "Other terminals on WINDOWS-PC (off)" (the user's decision of
// 2026-12-26). A tab "build · from WINDOWS-PC" stays read only (disableStdin); Enter on it, Continue here
// or Continue all start it here (sync.handoff.continue, its progress and notes); a row whose Claude
// conversation a terminal here holds shows "Continue in your terminal <title>" (Take back on it). This
// computer's Claude terminals show the lease banners (sync.handoff.leases: Continued on MACBOOK at
// 14:05 · Take back, the hand-over request), and a tab whose folder is inside a linked worktree says
// " · worktree app-fix" (git.worktrees). The website keeps the 2.3 read-only rows.

import {
  h, store, clamp, resizer, debounce, banner, btn, VSCODE_TERM_THEME, VSCODE_TERM_LOOK, OS, termFont, termFontSize, termFontKey,
} from '../ui.js';
import { openTermView, hasFeature } from '../termview.js';
import {
  endedText, isRestorable, sessionLabel, renamePrefill, canResetName, shellChoices, newTerminalItems, defaultShellPicks,
} from '../termseq.js';
import { getRtlSetting, toggleRtlSetting, RTL_MENU_LABEL } from '../rtlview.js';
import { openVsTermView, setMirrorDefault, getMirrorDefault, MIRROR_PROFILE } from '../vsterm.js';
import {
  ensureCss, useShell, cicon, createTree, contextMenu, onVsc, registerCommand, actionBtn, windowFolders, errText,
  notify, reportError, confirm,
  once,
} from './c-common.js';
import {
  shelfRowText, shelfBannerText,
  hasHandoff, splitShelf, shelfPaths, claudeSid, mergeBySid, mapOk, otherWorktrees, worktreeTabSuffix, worktreeOfTerm,
  readContinued, addContinued, CONTINUED_KEY, SELECT_KEY,
  shelfTabTitle, shelfTabBanner, shelfSectionText, shelfOthersText, shelfRowDesc, carryPreview,
  continueText, noteTexts, notesOf, leaseText, takeBackText, askText, newVersionText,
  CONTINUE_TIMEOUT_MS, LEASE_POLL_MS, ASK_WAIT_MS, TERMINALS_OFF_TEXT,
  CONTINUE_HERE_TEXT, CONTINUE_ALL_TEXT, START_COPY_TEXT, CONTINUE_ANYWAY_TEXT, TAKE_BACK_TEXT, KEEP_BOTH_TEXT,
  HAND_OVER_TEXT, KEEP_HERE_TEXT, CANCEL_TEXT, KEEP_MINE_TEXT, SHOW_EARLIER_TEXT,
} from './alwayson.js';

const TABS_W_KEY = 'wbTermTabsW';
const MIRROR_TIP_KEY = 'wbTermMirrorTip'; // the one-time "make new terminals phone-visible" tip was shown
const CALL_TIMEOUT_MS = 15000;
/** A call that ran out of time (the door's E_TIMEOUT, or this window's own wait): it may still have worked. */
const timedOut = (err) => !!err && (err.code === 'E_TIMEOUT' || /timed out waiting for the pc/i.test(String(err.message || '')));
const CREATE_TIMEOUT_MS = 30000; // terminals.create: pty.create {ws} resolves the workspace first
const CREATED_MAX = 200;         // termpocket.ptyCreated.<uid>: the terminals this device created (newest kept)

/**
 * Remember that this device created the terminal `uid` (store termpocket.ptyCreated.<uid> = 1, at
 * most CREATED_MAX, the oldest dropped). An older PC (no size ranks) lets the creator own the size.
 */
function noteCreated(uid) {
  if (typeof uid !== 'string' || !uid) return;
  const prev = store.get('ptyCreated.index', []);
  const list = (Array.isArray(prev) ? prev : []).filter((u) => typeof u === 'string' && u && u !== uid);
  list.push(uid);
  while (list.length > CREATED_MAX) store.del(`ptyCreated.${list.shift()}`);
  store.set(`ptyCreated.${uid}`, 1);
  store.set('ptyCreated.index', list);
}
const createdHere = (uid) => typeof uid === 'string' && !!uid && store.get(`ptyCreated.${uid}`, 0) === 1;
/** The Zoom to Fit key a viewer handles in the terminal (termview.js desktopKeys). */
const zoomFitKey = () => (OS === 'mac' ? '⌘0' : 'Ctrl+0');
const OTHERS_KEY = 'wbTermOthersCollapsed';
const WT_COLLAPSED_KEY = 'wbTermWtCollapsed'; // the worktrees (paths) whose terminals are folded away
const WT_COLLAPSED_MAX = 200;
const WT_SHOWN_KEY = 'wbTermWtShown'; // [[folder id, tid]]: the worktree's terminal this device shows in a folder
const WT_RETRY_MS = [30000, 120000, 300000]; // after git.worktrees failed once, twice, more often
// git.worktrees answers that mean "no worktrees here"; any other failure says nothing about them.
const WT_NONE = new Set(['E_NOREPO', 'E_NOGIT', 'E_NOMETHOD', 'E_UNSUPPORTED', 'E_BADPARAM']);
const SHOW_OTHERS_KEY = 'wbTermShowOthers'; // the "Other terminals on this PC" group is listed (off by default)
const SHOW_OTHERS_LABEL = 'Show Other Terminals on This PC';
const NARROW_W = 80;
const SHELLS_TIMEOUT_MS = 5000;
const SHELLS_TTL_MS = 60000; // the PC's shells are asked again after this long (or after Set Default Shell)
const SHELF_OTHERS_KEY = 'wbTermShelfOthersCollapsed'; // handoff: "Other terminals on <PC>" is collapsed (default)
const MAP_TTL_MS = 60000;    // handoff: sync.handoff.map answers and the folder's scope are asked again after this long
const SELECT_MAX_AGE_MS = 5 * 60 * 1000;
const WS_ID_RE = /^[0-9a-f]{16}$/;
/** The window's sessionStorage (null in Node or when blocked). */
function session0() { try { return globalThis.sessionStorage || null; } catch { return null; } }
function ssJson(key) { try { const s = session0(); return s ? JSON.parse(s.getItem(key) || 'null') : null; } catch { return null; } }
function ssSet(key, v) { try { const s = session0(); if (s) s.setItem(key, JSON.stringify(v)); } catch { /* storage unavailable */ } }
function ssDel(key) { try { const s = session0(); if (s) s.removeItem(key); } catch { /* storage unavailable */ } }
/** A timer that never keeps Node alive (tests); a plain one in the browser. */
function laterUnref(fn, ms) { const t = setTimeout(fn, ms); if (t && typeof t.unref === 'function') t.unref(); return t; }

/** VS Code "Dark Modern" terminal colours (panel background #181818) — shared with the Terminals tab. */
export { VSCODE_TERM_THEME };

/** The workbench drives a VS Code window (else: the machine's own terminals, see above). */
const vscodeMode = (wb) => typeof wb.can !== 'function' || wb.can('vscode');

/** " (ended by restart 09:12)" / " (exited)" after a durable terminal's name, or ''. */
function termDesc(t) {
  if (!t.pty) return '';
  if (t.dormant) return ` (${endedText(t.dormant, { lower: true })})`;
  return t.exited ? ' (exited)' : '';
}

/** "Ended by restart 09:12 — Restart starts it again in C:\proj and resumes Claude". */
function dormantTip(d) {
  if (d.restorable === false) return `${endedText(d)} — it ran a program, not a shell, so it is not started again`;
  return `${endedText(d)} — Restart starts it again in ${d.lastCwd || 'its folder'}${d.claude ? ' and resumes Claude' : ''}`;
}

function callT(wb, m, p, ms = CALL_TIMEOUT_MS) {
  return new Promise((resolve, reject) => {
    const who = vscodeMode(wb) ? 'VS Code' : 'The PC';
    const t = setTimeout(() => reject(new Error(`${who} did not answer ${m} within ${Math.round(ms / 1000)} s`)), ms);
    Promise.resolve().then(() => wb.call(m, p)).then((r) => { clearTimeout(t); resolve(r); }, (e) => { clearTimeout(t); reject(e); });
  });
}

/* ------------------------------------------------------------------ view */

function mountTerminal(wb, container, hooks, panelCtx) {
  ensureCss();
  const app = wb.app;
  const conn = app.conn;
  const vsc = vscodeMode(wb); // fixed for the workbench's life (one source per workbench)
  let terms = [];          // terminals.list of the current window
  let loaded = false;
  let loading = false;
  let listError = null;
  let sessions = [];       // pty.list (for mirrored terminals)
  let others = [];         // terminals.others: the machine's terminals outside this folder (only while shown)
  let elsewhere = [];      // terminals.others as it came, before it is split into the next one and `others`
  let wtTerms = [];        // the terminals of the repository's other worktrees: {…, wt: the git.worktrees entry}
  const wtCollapsed = new Set([].concat(store.get(WT_COLLAPSED_KEY, []) || []).filter((p) => typeof p === 'string'));
  // The worktree's terminal this device showed last in the folder, until it is listed. Kept on the device, never in
  // the shared state document: another device may not list it, and the two would write against each other.
  let wantTid = null;
  let wtFocusId = null;    // the worktrees' row last marked as the active terminal
  const wtChecked = new Set(); // places git.worktrees was asked again for
  let othersCollapsed = !!store.get(OTHERS_KEY, false);
  let othersShown = store.get(SHOW_OTHERS_KEY, false) === true;
  // Always-on: the offline PC's shelf terminals of this folder (see the header).
  const ao = !vsc && app && app.alwaysOn && typeof app.alwaysOn.offlinePc === 'function' && app.thisComputer ? app.alwaysOn : null;
  let shelf = [];          // [{tid: 'shelf:<id>', shelf: true, id, ws, name, cwd, cols, rows, at}], newest output first
  let shelfPc = null;      // {engineId, name, ws}: the offline PC they are of
  let shelfSeq = 0;
  let shelfWatch = null;   // {id, off}: sync.shelf.changed of that PC (this computer's engine)
  // Handoff (see the header): the feature, the other computers' sections, Continue and the leases.
  let handoff = false;     // this computer's engine continues terminals (desktop app, feature `handoff`)
  let handoffKnown = false;
  let shelfGroups = [];    // [{key, pc: {engineId, name, online}, mine: [items], rest: [items]}], off computers first
  let shelfHeld = new Map(); // shelf tid → {id, title}: a terminal here holds its Claude conversation
  let shelfOthersCollapsed = store.get(SHELF_OTHERS_KEY, true) !== false;
  let claudeLaunch = {};   // sync.handoff.get claudeLaunch: config dir name → the command that starts Claude here
  let shelfStatus = null;  // sync.shelf.status state of this computer ('on', 'off', 'consent', …)
  let scopeCache = null;   // the folder's scope (folderScope), asked again after MAP_TTL_MS
  const mapCache = new Map(); // `${machineId}\n${path}` → {at, ans}: sync.handoff.map
  let worktrees = [];      // git.worktrees list of this folder (the worktrees' terminals, tab suffixes)
  let worktreesAt = 0;
  let worktreesFailedAt = 0; // the last git.worktrees had no answer (connection, timeout): the list before it stays
  let worktreesFails = 0;    // in a row
  let worktreesSlow = false; // an older PC counts changes in every worktree all the same: ask it rarely
  let worktreesP = null;   // the git.worktrees on its way
  const busy = new Map();  // shelf tid → its Continue on the way
  const confirmed = new Set();  // shelf tids whose unchecked copy the person chose to continue
  let continuingAll = false;
  let progressTid = null;  // the shelf tab whose Continue shows sync.handoff.progress
  let progressTerm = null; // the terminal whose Take back shows it
  // shelf tid of a computer that is on → {at, sid, name, stopped}: "Ask … to hand it over" was sent
  const asked = new Map();
  let leases = new Map();  // this computer's Claude terminals: pty id → sync.handoff.leases entry (+ ask)
  let handRequests = [];   // sync.handoff.get claudeStatus.requests: the other computers asking for ours
  const leaseUi = new Map(); // pty id → the banner of its Take back on the way, or its answer
  const keptBoth = new Set(); // Keep both pressed: the instant echo until the lease says kept
  const waitingBack = new Map(); // pty id → {at, name, sid}: Take back waits for the holder to hand it over
  let featWatch = null;    // features.changed of this computer's engine while `handoff` is not listed
  const tbBusy = new Set();
  let leaseTimer = 0;
  let termState = null;    // wb.state 'terminals' {order, active} last read or written
  let stateReady = false;
  let lastSavedState = '';
  let activeTid = null;
  let pendingSelect = null; // tid created from here: select it when it shows up
  // The terminal last shown per VS Code window. While the agent restarts the window list empties and
  // the window comes back: the panel then returns to the same terminal (not VS Code's active one).
  const lastActive = new Map(); // windowId → tid
  let restoreTid = null;    // consumed by the first list after a window change
  let visible = false;
  let disposed = false;
  let windowId = wb.windowId;
  let seq = 0;
  const views = new Map(); // tid → { pane, api, kind, state }
  const fitOnOpen = new Set(); // tids of mirrored terminals created here: fit them to the panel once
  const offs = [];
  /** The PC's terminal host speaks terminals v2 (dormant / restore / procs / policy / Claude). */
  const pty2 = () => !vsc && hasFeature(conn, 'pty2');
  /** The host names terminals by the program's title and resets user names (PROTOCOL §10.17). */
  const ptyTitle = () => hasFeature(conn, 'ptyTitle');
  /** The pty session behind a mirrored VS Code terminal (pty.list / pty.changed), or null. */
  const mirrorSession = (t) => (t && t.isMirror && t.ptyId ? sessions.find((s) => s.id === t.ptyId) || null : null);
  /**
   * The name a tab shows: a durable terminal's sessionLabel (backend.js), a mirrored terminal's session
   * label once the host names it (a user name or a program title), else VS Code's own name.
   */
  function labelOf(t) {
    if (!t) return 'Terminal';
    const ms = mirrorSession(t);
    if (ms && (ms.titleSet === true || (typeof ms.programTitle === 'string' && ms.programTitle))) return sessionLabel(ms);
    return t.name || 'Terminal';
  }
  /** The user named this terminal (Reset name can drop that name). */
  const userNamed = (t) => (t && t.pty ? t.titleSet === true : !!(mirrorSession(t) && mirrorSession(t).titleSet === true));
  let restoringAll = false;
  /** pty.shells as shellChoices() made it (null: not loaded, or an older PC), and when it was asked. */
  let shells = null;
  let shellsAt = 0;
  let shellsLoading = null;

  const ctx = {
    conn,
    vs: app.vs,
    getSession: (id) => sessions.find((s) => s.id === id) || sessionOfOther(id),
    get windowsPty() { return app.windowsPty; },
    // VS Code's terminal look: Dark Modern colours, the editor font of the OS (Consolas 14 px on
    // Windows, Menlo 12 px on a Mac; ui.js termFont), line height 1, a steady block cursor.
    look: 'vscode',
    termTheme: VSCODE_TERM_THEME,
    termFont: termFont(),
    // Size owners on a PC without size ranks (termview.js): this window is on the terminal's PC, or
    // this device created the terminal.
    local: !!(app && app.local),
    createdHere,
    // The Live view's "reload this window" confirmation, in VS Code's modal style.
    confirm: ({ title, message, confirmText }) => confirm({ message: title, detail: message, primary: confirmText, type: 'info' }),
    // "Open a phone-visible terminal" (Live view notice): create a mirrored one here and switch to it.
    openPhoneVisible: () => createTerminal({ mirror: true }),
  };

  /* ---------------------------------------------------------------- DOM */

  const main = h('div', { class: 'wbc-term-main' });
  const empty = h('div', { class: 'wbc-term-empty', hidden: true });
  main.append(empty);
  const sash = h('div', { class: 'wbc-term-sash', role: 'separator', 'aria-orientation': 'vertical', 'aria-label': 'Resize terminal tabs' });
  const newBtn = actionBtn('add', 'New Terminal (Ctrl+Shift+`)', () => createTerminal({ mirror: true }));
  const moreBtn = actionBtn('chevronDown', vsc ? 'Launch Profile...' : 'More Terminal Actions...', (e) => profileMenu(e.currentTarget));
  const killBtn = actionBtn('trash', 'Kill the Active Terminal Instance', () => { if (activeTid && !isShelf(activeTid)) killTerminal(activeTid); });
  // VS Code shows these in the panel's title bar (next to maximize / close).
  const tabsBar = h('div', { class: 'wbc-panel-actions wbc-term-actions' }, newBtn, moreBtn, killBtn,
    actionBtn('ellipsis', 'Views and More Actions...', (e) => moreMenu(e.currentTarget)));
  const actionsInTitle = !!(panelCtx && panelCtx.actions instanceof Element);
  if (actionsInTitle) panelCtx.actions.append(tabsBar);
  const tabsScroll = h('div', { class: 'wbc-scroll' });
  const tabs = h('div', { class: 'wbc-term-tabs', role: 'region', 'aria-label': 'Terminal tabs' },
    actionsInTitle ? null : h('div', { class: 'wbc-term-tabs-bar' }, tabsBar), tabsScroll);
  const root = h('div', { class: 'wbc-view wbc-term', 'aria-label': 'Terminal' }, main, sash, tabs);
  container.append(root);

  const tabsW = () => clamp(Number(store.get(TABS_W_KEY, 170)) || 170, 46, 480);
  tabs.style.width = `${tabsW()}px`;
  resizer(sash, {
    get: () => tabs.getBoundingClientRect().width,
    set: (w) => { tabs.style.width = `${w}px`; renderTabs(); },
    min: 46,
    max: 480,
    invert: true,
    onEnd: (w) => store.set(TABS_W_KEY, Math.round(w)),
  });

  const tree = createTree({
    label: 'Terminals',
    roots: () => terms.map((t) => ({ id: t.tid, t })),
    twistieless: true,
    rowClass: (n) => ['wbc-term-tab', n.id === activeTid && 'active-term', narrow() && 'narrow'],
    renderRow: (n, row) => {
      const t = n.t;
      const v = views.get(t.tid);
      row.title = tabTooltip(t);
      row.append(
        h('span', { class: 'wbc-term-ico' }, cicon(t.isMirror ? 'remote' : 'terminal', { size: 16 })),
        h('span', { class: 'wbc-label', dir: 'auto' }, `${labelOf(t)}${wtSuffix(t)}`),
        termDesc(t) ? h('span', { class: ['wbc-term-desc', t.dormant && 'dormant'] }, termDesc(t)) : null,
        v && v.state ? h('span', { class: ['wbc-term-dot', v.state === 'err' ? 'err' : 'warn'], title: v.state === 'err' ? 'Disconnected' : 'Needs attention' }) : null,
        h('span', { class: 'wbc-row-end wbc-hover-actions' },
          actionBtn('trash', 'Kill Terminal', () => killTerminal(t.tid))));
    },
    onOpen: (n) => select(n.id, { focus: true }),
    onContext: (n, e) => tabMenu(n.t, e.clientX, e.clientY),
    onKey: (n, e) => {
      if (e.key === 'Delete') { killTerminal(n.id); return true; }
      if (e.key === 'F2') { renameTerminal(n.t); return true; }
      return false;
    },
  });
  tree.el.classList.add('wbc-term-list');
  tabsScroll.append(tree.el);

  // The repository's other worktrees: one collapsible group for each that has terminals.
  const wtTree = createTree({
    label: 'Terminals of the other worktrees',
    roots: () => {
      const groups = new Map();
      for (const t of wtTerms) {
        if (!groups.has(t.wt.path)) groups.set(t.wt.path, { id: `wt:${t.wt.path}`, w: t.wt, expanded: !wtCollapsed.has(t.wt.path), children: [] });
        groups.get(t.wt.path).children.push({ id: `w:${t.tid}`, t });
      }
      return [...groups.values()];
    },
    rowClass: (n) => [n.t ? 'wbc-term-tab' : 'wbc-term-wt-head', n.t && 'wbc-term-other', n.t && n.t.tid === activeTid && 'active-term', narrow() && 'narrow'],
    renderRow: (n, row) => {
      if (n.w) {
        const branch = n.w.detached ? 'detached' : n.w.branch || '';
        row.title = [`${n.w.main ? 'Main folder of this repository' : 'Worktree of this repository'}: ${n.w.path}`, branch ? `Branch: ${branch}` : ''].filter(Boolean).join('\n');
        row.append(
          h('span', { class: 'wbc-label', dir: 'auto' }, wtName(n.w)),
          branch ? h('span', { class: 'wbc-term-desc', dir: 'auto' }, ` · ${branch}`) : null,
          h('span', { class: 'wbc-row-end wbc-hover-actions' }, actionBtn('add', `New Terminal in ${wtName(n.w)}`, () => createInWorktree(n.w))),
          h('span', { class: 'wbc-term-others-count' }, String(n.children.length)));
        return;
      }
      const t = n.t;
      const v = views.get(t.tid);
      row.title = tabTooltip(t);
      row.append(
        h('span', { class: 'wbc-term-ico' }, cicon('terminal', { size: 16 })),
        h('span', { class: 'wbc-label', dir: 'auto' }, labelOf(t)),
        termDesc(t) ? h('span', { class: ['wbc-term-desc', t.dormant && 'dormant'] }, termDesc(t)) : null,
        v && v.state ? h('span', { class: ['wbc-term-dot', v.state === 'err' ? 'err' : 'warn'], title: v.state === 'err' ? 'Disconnected' : 'Needs attention' }) : null,
        h('span', { class: 'wbc-row-end wbc-hover-actions' }, actionBtn('trash', 'Kill Terminal', () => killTerminal(t.tid))));
    },
    onOpen: (n) => { if (n.t) select(n.t.tid, { focus: true }); },
    onToggle: (n, open) => {
      if (open) wtCollapsed.delete(n.w.path); else wtCollapsed.add(n.w.path);
      store.set(WT_COLLAPSED_KEY, [...wtCollapsed].slice(-WT_COLLAPSED_MAX));
    },
    onContext: (n, e) => { if (n.t) otherMenu(n.t, e.clientX, e.clientY); else worktreeMenu(n.w, e.clientX, e.clientY); },
    onKey: (n, e) => {
      if (!n.t) return false;
      if (e.key === 'Delete') { killTerminal(n.t.tid); return true; }
      if (e.key === 'F2') { renameTerminal(n.t); return true; }
      return false;
    },
  });
  wtTree.el.classList.add('wbc-term-list', 'wbc-term-others-list');
  const wtBox = h('div', { class: 'wbc-term-wts', hidden: true }, wtTree.el);
  tabsScroll.append(wtBox);

  // "Other terminals on this PC" (a folder is open, Show Other Terminals on This PC is on): a header that
  // collapses, and its own list.
  const othersChevron = h('span', { class: 'wbc-term-others-chevron', 'aria-hidden': 'true' }, cicon('chevronRight', { size: 16 }));
  const othersCount = h('span', { class: 'wbc-term-others-count' });
  const othersHead = h('div', {
    class: 'wbc-term-others-head', role: 'button', tabindex: '0', title: 'Terminals of other folders, or of no folder, on this PC',
  }, othersChevron, h('span', { class: 'wbc-label' }, 'Other terminals on this PC'), othersCount);
  othersHead.addEventListener('click', () => setOthersCollapsed(!othersCollapsed));
  othersHead.addEventListener('keydown', (e) => {
    if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); setOthersCollapsed(!othersCollapsed); }
  });
  const othersTree = createTree({
    label: 'Other terminals on this PC',
    roots: () => (othersCollapsed ? [] : others.map((t) => ({ id: `o:${t.tid}`, t }))),
    twistieless: true,
    rowClass: (n) => ['wbc-term-tab', 'wbc-term-other', n.t.tid === activeTid && 'active-term', narrow() && 'narrow'],
    renderRow: (n, row) => {
      const t = n.t;
      const v = views.get(t.tid);
      row.title = tabTooltip(t);
      row.append(
        h('span', { class: 'wbc-term-ico' }, cicon('terminal', { size: 16 })),
        h('span', { class: 'wbc-label', dir: 'auto' }, labelOf(t)),
        h('span', { class: 'wbc-term-desc' }, ` — ${folderLabel(t)}`),
        termDesc(t) ? h('span', { class: ['wbc-term-desc', t.dormant && 'dormant'] }, termDesc(t)) : null,
        v && v.state ? h('span', { class: ['wbc-term-dot', v.state === 'err' ? 'err' : 'warn'], title: v.state === 'err' ? 'Disconnected' : 'Needs attention' }) : null);
    },
    onOpen: (n) => select(n.t.tid, { focus: true }),
    onContext: (n, e) => otherMenu(n.t, e.clientX, e.clientY),
    onKey: (n, e) => {
      if (e.key === 'Delete') { killTerminal(n.t.tid); return true; }
      return false;
    },
  });
  othersTree.el.classList.add('wbc-term-list', 'wbc-term-others-list');
  const othersBox = h('div', { class: 'wbc-term-others', hidden: true }, othersHead, othersTree.el);
  tabsScroll.append(othersBox);

  // "Terminals on <PC>" (always-on): the offline PC's shelf terminals of this folder, read only.
  const shelfLabel = h('span', { class: 'wbc-label' });
  const shelfCount = h('span', { class: 'wbc-term-others-count' });
  const shelfHead = h('div', { class: 'wbc-term-others-head wbc-term-shelf-head' },
    h('span', { class: 'wbc-term-others-chevron', 'aria-hidden': 'true' }, cicon('debug-disconnect', { size: 16 })), shelfLabel, shelfCount);
  const shelfTree = createTree({
    label: 'Terminals of the offline PC',
    roots: () => shelf.map((t) => ({ id: t.tid, t })),
    twistieless: true,
    rowClass: (n) => ['wbc-term-tab', 'wbc-term-other', 'wbc-term-shelf', n.t.tid === activeTid && 'active-term', narrow() && 'narrow'],
    renderRow: (n, row) => {
      const t = n.t;
      const pcName = shelfPc ? shelfPc.name : 'The PC';
      row.title = [t.name, `${pcName} is offline: open it to read its last output (read only).`, t.cwd ? `Started in: ${t.cwd}` : ''].filter(Boolean).join('\n');
      row.append(
        h('span', { class: 'wbc-term-ico' }, cicon('terminal', { size: 16 })),
        h('span', { class: 'wbc-label', dir: 'auto' }, t.name),
        h('span', { class: 'wbc-term-desc' }, ` — ${shelfRowText(pcName, t.at)}`));
    },
    onOpen: (n) => select(n.t.tid, { focus: true }),
  });
  shelfTree.el.classList.add('wbc-term-list', 'wbc-term-others-list');
  const shelfBox = h('div', { class: 'wbc-term-others wbc-term-shelf-box', hidden: true }, shelfHead, shelfTree.el);
  tabsScroll.append(shelfBox);
  // Handoff: one section per other computer (this folder's terminals), each with its collapsed "Other
  // terminals on <PC>" group (only with Show Other Terminals on This PC).
  const shelfArea = h('div', { class: 'wbc-term-shelf-area' });
  tabsScroll.append(shelfArea);
  const groupViews = new Map(); // engineId → {box, head, label, count, tree, items, restBox, …}

  /** A folder is open (the PC's file services): this panel shows that folder's terminals only. */
  const folderMode = () => !vsc && !!wb.windowId;
  /** The machine's other terminals are listed: a folder is open and Show Other Terminals on This PC is on. */
  const othersOn = () => folderMode() && othersShown;
  const wtName = (w) => (w && typeof w.name === 'string' && w.name) || 'worktree';
  /** The repository's other worktrees that are there (not this folder's own). */
  const otherWts = () => (folderMode() ? otherWorktrees({ list: worktrees }) : []);
  const folderLabel = (t) => t.wsName || (t.ws ? 'another folder' : 'no folder');
  const isShelf = (tid) => typeof tid === 'string' && tid.startsWith('shelf:');
  /**
   * Every terminal this panel can show: the folder's own, then the other worktrees', then the others (empty
   * unless shown), then the offline PC's shelf.
   */
  const findTerm = (tid) => terms.find((t) => t.tid === tid) || wtTerms.find((t) => t.tid === tid) || others.find((t) => t.tid === tid) || shelf.find((t) => t.tid === tid) || null;
  /** termview.js metadata of another folder's terminal (until pty.changed brings its session). */
  function sessionOfOther(id) {
    const t = [...wtTerms, ...others].find((x) => x.ptyId === id || x.tid === id);
    if (!t) return null;
    return {
      id: t.ptyId || t.tid, title: t.userTitle || t.name, titleSet: t.titleSet === true, programTitle: t.programTitle || null, cwd: t.cwd, shell: t.shell, pid: t.pid, exited: t.exited,
      exitCode: t.exitCode, createdAt: t.createdAt, mirror: !!t.inVscode,
      uid: t.uid || undefined, dormant: t.dormant || null, restored: t.restored || null, size: t.size || undefined,
      profile: t.profile, startedAt: t.startedAt || undefined,
    };
  }
  function setOthersCollapsed(on) {
    othersCollapsed = !!on;
    store.set(OTHERS_KEY, othersCollapsed);
    renderOthers();
  }
  /**
   * Show Other Terminals on This PC. On: the group is asked for at once. Off: it goes at once; the view of
   * another folder's terminal shown here is closed (detached: the terminal keeps running) and the folder's
   * first terminal is shown instead. The keyboard focus stays in the panel: in the group, it goes to the
   * folder's list; in the closed view, to the terminal shown instead.
   */
  function setOthersShown(on) {
    othersShown = !!on;
    store.set(SHOW_OTHERS_KEY, othersShown);
    if (othersShown) { if (handoff) applyShelf(); loadOthers(); return; }
    othersSeq++; // a terminals.others still on its way is dropped
    loadOthersSoon.cancel();
    const ae = document.activeElement;
    const inGroup = !!ae && (othersBox.contains(ae) || [...groupViews.values()].some((g) => g.restBox.contains(ae)));
    const v = activeTid && (others.some((t) => t.tid === activeTid) || isRestShelf(activeTid)) ? views.get(activeTid) : null;
    const inView = !!ae && !!v && v.pane.contains(ae);
    setOthers(elsewhere); // the worktrees' terminals stay
    if (otherWts().length) loadOthers(); // the one dropped above may have been for them
    if (handoff) applyShelf({ quiet: true }); // the other computers' other terminals go too
    render();
    if (inGroup) tree.focus();
    else if (inView) requestAnimationFrame(() => { if (!disposed) api.focus(); });
  }
  /** The "Show Other Terminals on This PC" check item for a menu (a folder is open), or nothing. */
  function othersItems() {
    if (!folderMode()) return [];
    return ['sep', { label: SHOW_OTHERS_LABEL, checked: othersShown, onSelect: () => setOthersShown(!othersShown) }];
  }

  const narrow = () => tabs.getBoundingClientRect().width < NARROW_W && tabs.getBoundingClientRect().width > 0;

  function tabTooltip(t) {
    const lines = [labelOf(t)];
    const ms = t.pty ? t : mirrorSession(t);
    if (ms && ms.titleSet !== true && typeof ms.programTitle === 'string' && ms.programTitle) lines.push('Title set by the running program');
    if (t.pty) {
      if (t.dormant) lines.push(dormantTip(t.dormant));
      else lines.push(t.exited ? `Exited${t.exitCode != null ? ` with code ${t.exitCode}` : ''}` : 'Runs on the PC: closing this window or the app does not end it');
      if (t.profile === 'claude') lines.push('Claude terminal: after a restart it resumes the conversation');
      if (t.inVscode) lines.push('Also shown in a VS Code window');
      if (t.shell) lines.push(`Shell: ${t.shell}`);
      if (t.pid) lines.push(`Process ID (PID): ${t.pid}`);
      if (t.cwd) lines.push(`Started in: ${t.cwd}`);
      if (t.wt) lines.push(`${t.wt.main ? 'Main folder' : 'Worktree'}: ${t.wt.path}`);
      if (folderMode() && others.includes(t)) lines.push(`Folder: ${folderLabel(t)} (Move to this Folder from its menu)`);
      return lines.join('\n');
    }
    if (t.isMirror) lines.push('Phone-visible (mirrored by TermPocket): exactly as in VS Code, with its whole history');
    else lines.push(t.hasShellIntegration ? 'VS Code terminal (live view through shell integration)' : 'VS Code terminal without shell integration: its screen is read on open and after typing');
    if (t.pid) lines.push(`Process ID (PID): ${t.pid}`);
    if (t.cwd) lines.push(`Current working directory: ${t.cwd}`);
    return lines.join('\n');
  }

  /* ---------------------------------------------------------------- data */

  async function refresh({ quiet = false } = {}) {
    const my = ++seq;
    const wid = wb.windowId;
    windowId = wid;
    if (!wid && vsc) { terms = []; loaded = true; listError = null; render(); return; }
    loading = !quiet;
    if (!quiet) render();
    try {
      // With a folder, pty.list {ws}: only this folder's sessions (never other folders' terminals).
      const [list, ptys] = await Promise.all([
        callT(wb, 'terminals.list', {}),
        conn.request('pty.list', folderMode() ? { ws: wb.windowId } : undefined).catch(() => sessions),
      ]);
      if (my !== seq || disposed) return;
      sessions = Array.isArray(ptys) ? ptys : sessions;
      setTerms(Array.isArray(list) ? list : []);
      listError = null;
      loadOthers();
      loadWorktrees();
    } catch (err) {
      if (my !== seq || disposed) return;
      listError = errText(err);
    }
    loaded = true;
    loading = false;
    render();
  }

  function setTerms(list) {
    terms = orderTerms(list.filter((t) => t && t.tid));
    const ids = new Set(terms.map((t) => t.tid));
    closeStaleViews();
    if (pendingSelect && ids.has(pendingSelect)) {
      const tid = pendingSelect;
      pendingSelect = null;
      activeTid = tid;
      wantTid = null; // asked for: a worktree's terminal shown before does not replace it
      keepWtShown(null);
    }
    if (restoreTid) {
      if (!activeTid && ids.has(restoreTid)) activeTid = restoreTid;
      restoreTid = null;
    }
    if (!activeTid || !findTerm(activeTid)) {
      // The folder's state document names the active terminal (it may have been read before the list).
      const saved = termState && termState.active && ids.has(termState.active) ? termState.active : null;
      const vsActive = terms.find((t) => t.active);
      activeTid = saved || (vsActive || terms[0] || {}).tid || null;
    }
  }

  /** Close the views of terminals that are in neither list any more. */
  function closeStaleViews() {
    for (const [tid, v] of [...views]) if (!findTerm(tid)) closeView(tid, v);
  }

  /**
   * The terminals outside this folder: those of the repository's other worktrees (always listed), and the
   * rest (none unless shown). An active one that went: the folder's first, or none.
   */
  function setOthers(list) {
    elsewhere = folderMode() && Array.isArray(list) ? list.filter((t) => t && t.tid) : [];
    const order = otherWts();
    const shown = wtTerms.find((t) => t.tid === activeTid);
    const inWt = [];
    const rest = [];
    for (const t of elsewhere) {
      if (terms.some((x) => x.tid === t.tid)) continue;
      let w = order.length ? worktreeOfTerm(t, worktrees) : null;
      // The one in use stays in its group when its shell leaves the worktree (cd ..).
      if (shown && shown.tid === t.tid && !order.includes(w)) w = order.find((x) => x.path === shown.wt.path) || null;
      if (w && order.includes(w)) inWt.push({ ...t, wt: w });
      else rest.push(t);
    }
    // The main folder first, then as git lists them; inside one, as the PC lists them.
    wtTerms = order.flatMap((w) => inWt.filter((t) => t.wt === w));
    others = othersOn() ? rest : [];
    closeStaleViews();
    for (const tid of [pendingSelect, wantTid]) {
      if (!tid || !wtTerms.some((t) => t.tid === tid)) continue;
      if (tid === wantTid && main.contains(document.activeElement)) focusSoon(tid);
      activeTid = tid;
      if (tid === pendingSelect) pendingSelect = null;
      wantTid = null;
      break;
    }
    if (activeTid && !findTerm(activeTid)) activeTid = (terms[0] || {}).tid || null;
  }

  /**
   * terminals.others (a folder is open, and the group is shown or the repository has other worktrees;
   * otherwise never asked). Never fails loudly: the groups just stay as they were.
   */
  let othersSeq = 0;
  async function loadOthers() {
    if (!othersOn() && !otherWts().length) { if (elsewhere.length) { setOthers([]); render(); } return; }
    const my = ++othersSeq;
    try {
      const list = await callT(wb, 'terminals.others', {});
      if (my !== othersSeq || disposed) return;
      setOthers(list);
      if (worktreesAt && !worktreesFailedAt) wantTid = null; // it is not there any more
      render();
    } catch (err) {
      console.warn('[wb] terminals.others failed', err && err.message);
    }
  }
  const loadOthersSoon = debounce(() => { loadOthers(); }, 250);
  const recheckWorktrees = debounce(() => { loadWorktrees({ force: true }); }, 1500);
  /**
   * The place of a terminal that may be in a worktree made since git.worktrees was asked (Claude makes them, also
   * inside the main folder, and works there), or null: a folder id no listed worktree has, a folder outside all of
   * them, or one inside (its first three levels: .claude/worktrees/name).
   */
  function placeOf(t) {
    if (t.ws) return worktrees.some((w) => w.ws === t.ws) ? null : `ws:${t.ws}`;
    const at = String(t.cwdNow || t.cwd || '').replace(/[\\/]+/g, '/');
    if (!at) return null;
    const w = worktreeOfTerm(t, worktrees);
    if (!w) return at;
    const top = String(w.path).replace(/[\\/]+/g, '/').replace(/\/$/, '');
    if (!`${at}/`.toLowerCase().startsWith(`${top}/`.toLowerCase())) return at; // it started in there and is elsewhere now
    const below = at.slice(top.length).split('/').filter(Boolean).slice(0, 3);
    return below.length ? `${top}/${below.join('/')}` : null;
  }
  /** Ask git.worktrees again, once for each new place; after a failure in 30 s, then 2 and 5 minutes. */
  function noteNewPlaces(list) {
    if (worktreesFailedAt) {
      // At once: a debounce would wait for as long as the terminals are busy.
      if (Date.now() - worktreesFailedAt > WT_RETRY_MS[Math.min(worktreesFails, WT_RETRY_MS.length) - 1]) loadWorktrees({ force: true });
      return;
    }
    if (!worktrees.length || !Array.isArray(list)) return;
    if (worktreesSlow && Date.now() - worktreesAt < 5 * 60000) return;
    let fresh = false;
    for (const t of list) {
      const k = t && t.tid ? placeOf(t) : null;
      if (!k || wtChecked.has(k)) continue;
      wtChecked.add(k);
      fresh = true;
    }
    if (wtChecked.size > 2000) wtChecked.clear();
    if (fresh) recheckWorktrees();
  }

  /** Always-on: the offline PC's shelf terminals of this folder (none while no PC is offline). */
  async function loadShelf() {
    if (!ao || disposed) return;
    const my = ++shelfSeq;
    if (!handoffKnown) {
      const on = await checkHandoff();
      if (my !== shelfSeq || disposed) return;
      if (on !== null) {
        handoffKnown = true;
        if (on) startHandoff();
      }
      if (!handoff) watchFeatures();
    }
    if (handoff) { await loadHandoffShelf(my); return; }
    let pc = null;
    try { pc = ao.offlinePc(); } catch { pc = null; }
    if (!pc || typeof pc.engineId !== 'string' || !pc.engineId || typeof pc.ws !== 'string' || !pc.ws) { setShelf(null, []); return; }
    try {
      const r = await app.thisComputer.call('sync.shelf.list', { machineId: pc.engineId }, { timeout: CALL_TIMEOUT_MS });
      if (my !== shelfSeq || disposed) return;
      const list = (r && Array.isArray(r.terms) ? r.terms : [])
        .filter((t) => t && typeof t.id === 'string' && t.id && t.ws === pc.ws)
        .map((t) => ({
          tid: `shelf:${t.id}`, shelf: true, id: t.id, ws: t.ws, name: (typeof t.title === 'string' && t.title.trim()) || 'Terminal',
          cwd: typeof t.cwd === 'string' ? t.cwd : '', cols: t.cols, rows: t.rows, at: Number(t.at) || 0,
        }))
        .sort((a, b) => b.at - a.at);
      setShelf(pc, list);
    } catch (err) {
      if (my !== shelfSeq || disposed) return;
      // This computer's engine has no shelf (an older one), or none for that PC yet: nothing to list.
      console.warn('[wb] sync.shelf.list failed', err && err.message);
      setShelf(pc, []);
    }
  }
  const loadShelfSoon = debounce(() => { loadShelf(); }, 500);
  function setShelf(pc, list) {
    shelfPc = pc;
    shelf = list;
    const want = pc ? pc.engineId : null;
    if (shelfWatch && shelfWatch.id !== want) { try { shelfWatch.off(); } catch { /* ignore */ } shelfWatch = null; }
    if (want && !shelfWatch) {
      let off = null;
      try { off = app.thisComputer.on('sync.shelf.changed', (p) => { if (!p || !p.machineId || p.machineId === want) loadShelfSoon(); }); } catch { off = null; }
      if (typeof off === 'function') shelfWatch = { id: want, off };
    }
    // A newer snapshot of an open terminal: its view is made again with it.
    for (const [tid, v] of [...views]) {
      if (v.kind !== 'shelf') continue;
      const t = shelf.find((x) => x.tid === tid);
      if (!t || t.at !== v.at) closeView(tid, v);
    }
    closeStaleViews();
    if (activeTid && !findTerm(activeTid)) activeTid = (terms[0] || {}).tid || null;
    render();
  }

  /* ---------------------------------------------------------------- handoff (2.4) */

  /** The feature `handoff` of this computer's engine (desktop app only): true / false, null when it cannot tell. */
  async function checkHandoff() {
    if (!ao || vsc || app.desktop !== true || typeof app.thisComputer.features !== 'function') return false;
    try { return hasHandoff(await app.thisComputer.features()); } catch { return null; }
  }
  /**
   * The feature `handoff` appears when the services connect, after this panel asked: while it is not
   * listed, features.changed of this computer's engine asks again (desktop app only; once on, the watch
   * goes and startHandoff's events take over).
   */
  function watchFeatures() {
    if (featWatch || handoff || disposed || !ao || vsc || app.desktop !== true || typeof app.thisComputer.on !== 'function') return;
    let off = null;
    try {
      off = app.thisComputer.on('features.changed', () => {
        if (handoff || disposed) return;
        handoffKnown = false;
        loadShelfSoon();
      });
    } catch { off = null; }
    featWatch = typeof off === 'function' ? off : null;
  }
  function unwatchFeatures() {
    if (!featWatch) return;
    try { featWatch(); } catch { /* ignore */ }
    featWatch = null;
  }
  /** Handoff on: the events of this computer's engine, the leases and the shelf's status. */
  function startHandoff() {
    if (handoff) return;
    handoff = true;
    unwatchFeatures();
    if (shelfWatch) { try { shelfWatch.off(); } catch { /* ignore */ } shelfWatch = null; }
    const on = (ev, fn) => {
      try { const off = app.thisComputer.on(ev, fn); if (typeof off === 'function') offs.push(off); } catch { /* ignore */ }
    };
    on('sync.shelf.changed', () => { loadShelfSoon(); });
    // Every payload means "reload"; {sid, handOver: "stopped"} also lets a waiting Take back (or an asked
    // row) go on, and the other answers are read from claudeStatus.asks (onHandOver).
    on('sync.handoff.changed', (p) => { scopeCache = null; loadShelfSoon(); loadLeasesSoon(); onHandOver(p); });
    on('sync.handoff.progress', (p) => onProgress(p));
    loadLeases();
    loadStatus();
  }
  /** The other computer this window's folder is of (workbench.js app.alwaysOn.pcOfFolder), or null. */
  function pcOfFolder() {
    try {
      const p = typeof ao.pcOfFolder === 'function' ? ao.pcOfFolder() : null;
      return p && typeof p.engineId === 'string' && p.engineId ? p : null;
    } catch { return null; }
  }
  const pcLabel = () => (typeof app.thisComputerLabel === 'function' ? app.thisComputerLabel() : 'this computer');

  /**
   * The other computers whose terminals are listed: sync.handoff.get peers, the window's own computer and
   * the offline PC; never this computer, nor the computer a window shows while it is on (its terminals
   * are the window's own). Computers that are off first.
   */
  function peersOf(get) {
    const out = new Map();
    const add = (id, name, online) => {
      if (typeof id !== 'string' || !id) return;
      const prev = out.get(id);
      out.set(id, { engineId: id, name: (typeof name === 'string' && name.trim()) || (prev && prev.name) || 'The PC', online: !!online });
    };
    for (const p of get && Array.isArray(get.peers) ? get.peers : []) if (p && typeof p === 'object') add(p.machineId, p.name, p.online === true);
    const own = pcOfFolder();
    if (own) add(own.engineId, own.name, own.online !== false);
    let off = null;
    try { off = ao.offlinePc(); } catch { off = null; }
    if (off && typeof off.engineId === 'string') add(off.engineId, off.name, false);
    const self = typeof app.thisEngineId === 'function' ? app.thisEngineId() : null;
    return [...out.values()]
      .filter((p) => p.engineId !== self && !(own && own.remote && own.engineId === p.engineId && p.online))
      .sort((a, b) => Number(a.online) - Number(b.online));
  }

  /** sync.handoff.map of a path of another computer (cached MAP_TTL_MS), or null. */
  async function mapOf(machineId, path) {
    const k = `${machineId}\n${path}`;
    const hit = mapCache.get(k);
    if (hit && Date.now() - hit.at < MAP_TTL_MS) return hit.ans;
    let ans = null;
    try { ans = await app.thisComputer.call('sync.handoff.map', { machineId, path }, { timeout: CALL_TIMEOUT_MS }); } catch { ans = null; }
    mapCache.set(k, { at: Date.now(), ans });
    while (mapCache.size > 512) mapCache.delete(mapCache.keys().next().value);
    return ans;
  }
  async function mapAll(machineId, paths) {
    const out = new Map();
    for (let i = 0; i < paths.length; i += 6) {
      const part = paths.slice(i, i + 6);
      const answers = await Promise.all(part.map((p) => mapOf(machineId, p)));
      part.forEach((p, k) => { if (answers[k]) out.set(p, answers[k]); });
    }
    return out;
  }

  /**
   * git.worktrees of this folder (cached MAP_TTL_MS): the worktrees' terminals, the tab suffixes and the
   * folder's scope. counts:false: only the list, without a git status in every worktree.
   */
  async function loadWorktrees({ force = false } = {}) {
    if (vsc || !folderMode()) { worktrees = []; return []; }
    if (worktreesP) return worktreesP; // one git.worktrees at a time: a caller meanwhile gets its answer
    if (!force && worktreesAt && Date.now() - worktreesAt < MAP_TTL_MS) return otherWorktrees({ list: worktrees });
    const wid = wb.windowId;
    const p = (async () => {
      let list = [];
      try {
        const res = await callT(wb, 'git.worktrees', { counts: false });
        list = res && Array.isArray(res.list) ? res.list.filter((w) => w && typeof w === 'object') : [];
        worktreesSlow = list.some((w) => 'changes' in w);
      } catch (err) {
        if (disposed || wid !== wb.windowId) return [];
        // Not a repository, or a PC without the call: none. No answer at all says nothing: the list stays.
        if (!WT_NONE.has(err && err.code)) {
          worktreesFailedAt = Date.now();
          worktreesFails++;
          worktreesAt = 0;
          return otherWorktrees({ list: worktrees });
        }
      }
      if (disposed || wid !== wb.windowId) return [];
      worktreesAt = Date.now();
      worktreesFailedAt = 0;
      worktreesFails = 0;
      const key = (l) => JSON.stringify(l.map((w) => [w.path, w.name, w.branch, w.ws, w.prunable]));
      const changed = key(list) !== key(worktrees);
      worktrees = list;
      if (!otherWts().length) wantTid = null;
      if (changed) { setOthers(elsewhere); render(); loadOthers(); }
      return otherWorktrees({ list });
    })();
    worktreesP = p;
    try { return await p; } finally { if (worktreesP === p) worktreesP = null; }
  }
  /** " · worktree app-fix" for a terminal of this computer inside a linked worktree (D7), else ''. */
  function wtSuffix(t) {
    if (!worktrees.length || !t || !t.pty) return '';
    const s = sessions.find((x) => x.id === (t.ptyId || t.tid));
    const paths = [s && s.cwdNow, t.dormant && t.dormant.lastCwd, t.cwd].filter((p) => typeof p === 'string' && p);
    return worktreeTabSuffix(paths, worktrees);
  }

  /**
   * This folder as the shelf split reads it (splitShelf): the other computers' folder ids of it (this
   * computer's sync.links), its roots on the computer a window shows, and its copies here with their
   * worktrees (the folder itself in a window of this computer; sync.handoff.map of the roots in a window
   * of another one). Cached MAP_TTL_MS.
   */
  async function folderScope() {
    const key = `${wb.windowId || ''}|${app.local ? 1 : 0}`;
    if (scopeCache && scopeCache.key === key && Date.now() - scopeCache.at < MAP_TTL_MS) return scopeCache;
    const sc = { key, at: Date.now(), folder: folderMode(), roots: windowFolders(wb).filter((r) => typeof r === 'string' && r), localWs: [], localPaths: [], pcWs: new Map(), own: pcOfFolder() };
    if (sc.folder) {
      if (app.local) {
        sc.localWs.push(wb.windowId);
        sc.localPaths.push(...sc.roots);
        for (const w of await loadWorktrees()) { if (typeof w.ws === 'string' && w.ws) sc.localWs.push(w.ws); sc.localPaths.push(w.path); }
        try {
          const r = await app.thisComputer.call('sync.links', { ws: wb.windowId }, { timeout: CALL_TIMEOUT_MS });
          for (const l of r && Array.isArray(r.links) ? r.links : []) {
            if (l && l.ws === wb.windowId && l.peer && typeof l.peer.machineId === 'string' && typeof l.peer.ws === 'string' && l.peer.ws) sc.pcWs.set(l.peer.machineId, l.peer.ws);
          }
        } catch { /* no links: paths and maps only */ }
      } else if (sc.own) {
        for (const root of sc.roots.slice(0, 8)) {
          const ans = await mapOf(sc.own.engineId, root);
          if (!mapOk(ans)) continue;
          sc.localWs.push(ans.ws);
          sc.localPaths.push(ans.path);
          try {
            const res = await app.thisComputer.call('git.worktrees', { ws: ans.ws }, { timeout: CALL_TIMEOUT_MS });
            for (const w of otherWorktrees(res)) { if (typeof w.ws === 'string' && w.ws) sc.localWs.push(w.ws); sc.localPaths.push(w.path); }
          } catch { /* the copy itself only */ }
        }
      }
      if (sc.own && typeof sc.own.ws === 'string' && sc.own.ws && !sc.pcWs.has(sc.own.engineId)) sc.pcWs.set(sc.own.engineId, sc.own.ws);
    }
    scopeCache = sc;
    return sc;
  }
  const scopeFor = (sc, pc) => ({
    folder: sc.folder,
    pcWs: sc.pcWs.get(pc.engineId) || null,
    remoteRoots: sc.own && sc.own.remote && sc.own.engineId === pc.engineId ? sc.roots : [],
    localWs: sc.localWs,
    localPaths: sc.localPaths,
  });

  /** This computer's terminals by the Claude conversation they hold: sid → {id, title} (pty.list, leases). */
  async function loadHolders() {
    const out = new Map();
    let list = [];
    try { list = await app.thisComputer.call('pty.list', {}, { timeout: CALL_TIMEOUT_MS }); } catch { list = []; }
    const all = Array.isArray(list) ? list.filter((s) => s && typeof s.id === 'string') : [];
    for (const s of all) {
      const sid = s.claude && typeof s.claude.sessionId === 'string' ? s.claude.sessionId.toLowerCase() : '';
      if (sid) out.set(sid, { id: s.id, title: sessionLabel(s) });
    }
    for (const l of leases.values()) {
      const sid = typeof l.sid === 'string' ? l.sid.toLowerCase() : '';
      if (!sid || out.has(sid)) continue;
      const s = all.find((x) => x.id === l.id);
      out.set(sid, { id: l.id, title: s ? sessionLabel(s) : 'Terminal' });
    }
    return out;
  }

  /** The terminals this window continued (sessionStorage), and one more. */
  function continuedList() {
    try { const s = session0(); return s ? readContinued(s.getItem(CONTINUED_KEY)) : []; } catch { return []; }
  }
  function rememberContinued(rec) { ssSet(CONTINUED_KEY, addContinued(continuedList(), rec)); }

  /** One computer's shelf terminals (sync.shelf.list) as rows; the ones continued here are left out. */
  function shelfItems(pc, r) {
    const done = continuedList();
    return (r && Array.isArray(r.terms) ? r.terms : [])
      .filter((t) => t && typeof t.id === 'string' && t.id)
      .filter((t) => !done.some((c) => c.from === pc.engineId && c.id === t.id && (Number(t.at) || 0) <= c.at))
      .map((t) => ({
        tid: `shelf:${pc.engineId}:${t.id}`, shelf: true, id: t.id, ws: typeof t.ws === 'string' ? t.ws : null,
        name: (typeof t.title === 'string' && t.title.trim()) || 'Terminal', cwd: typeof t.cwd === 'string' ? t.cwd : '',
        cols: t.cols, rows: t.rows, at: Number(t.at) || 0, pc, online: pc.online,
        claude: t.claude && typeof t.claude === 'object' ? t.claude : null, trusted: t.trusted !== false,
        hasFull: t.hasFull === true, conv: t.conv && typeof t.conv === 'object' ? t.conv : null,
      }))
      .sort((a, b) => b.at - a.at);
  }

  /** Handoff: every other computer's shelf terminals, split into this folder's and the rest. */
  async function loadHandoffShelf(my) {
    const stale = () => my !== shelfSeq || disposed;
    let get = null;
    try { get = await app.thisComputer.call('sync.handoff.get', {}, { timeout: CALL_TIMEOUT_MS }); } catch (err) { console.warn('[wb] sync.handoff.get failed', err && err.message); }
    if (stale()) return;
    claudeLaunch = get && get.claudeLaunch && typeof get.claudeLaunch === 'object' ? get.claudeLaunch : {};
    const peers = peersOf(get);
    const [scope, holders] = await Promise.all([folderScope(), loadHolders()]);
    if (stale()) return;
    const groups = [];
    for (const pc of peers) {
      let r = null;
      try { r = await app.thisComputer.call('sync.shelf.list', { machineId: pc.engineId }, { timeout: CALL_TIMEOUT_MS }); } catch (err) {
        console.warn('[wb] sync.shelf.list failed', err && err.message);
      }
      if (stale()) return;
      const items = shelfItems(pc, r);
      if (!items.length) continue;
      const sc = scopeFor(scope, pc);
      let split = splitShelf(items, sc);
      if (split.rest.length && sc.folder) {
        const paths = [...new Set(split.rest.flatMap((t) => shelfPaths(t)))].slice(0, 96);
        const maps = await mapAll(pc.engineId, paths);
        if (stale()) return;
        split = splitShelf(items, { ...sc, maps });
      }
      groups.push({ key: pc.engineId, pc, mine: split.mine, rest: split.rest });
    }
    setHandoffShelf(groups, holders);
  }

  function setHandoffShelf(groups, holders) {
    shelfGroups = groups;
    shelfHeld = new Map();
    for (const g of groups) {
      for (const [id, hold] of mergeBySid([...g.mine, ...g.rest], holders)) shelfHeld.set(`shelf:${g.key}:${id}`, hold);
    }
    applyShelf();
    // A computer that is on handed a conversation over ("Ask … to hand it over"; sync.handoff.changed
    // {sid, handOver: "stopped"}, or the row's conv.live false): continue it now.
    for (const [tid, a] of [...asked]) {
      const t = findTerm(tid);
      if (Date.now() - a.at > ASK_WAIT_MS) { asked.delete(tid); if (t) setShelfBanner(t, null); continue; }
      if (t && (a.stopped || (t.conv && t.conv.live === false))) { asked.delete(tid); continueShelf(t, { force: true }); }
      else if (!t && a.stopped) asked.delete(tid);
    }
  }

  /** The rows listed (this folder's, plus the rest while shown); views of rows that went are closed. */
  function applyShelf({ quiet = false } = {}) {
    const restOn = othersOn();
    shelf = shelfGroups.flatMap((g) => [...g.mine, ...(restOn ? g.rest : [])]);
    shelfPc = null;
    for (const [tid, v] of [...views]) {
      if (v.kind !== 'shelf') continue;
      const t = shelf.find((x) => x.tid === tid);
      if (!t || (t.at !== v.at && !busy.has(tid))) closeView(tid, v);
      else renderShelfBanner(t);
    }
    closeStaleViews();
    if (activeTid && !findTerm(activeTid)) activeTid = (terms[0] || {}).tid || null;
    if (!quiet) render();
  }
  const isRestShelf = (tid) => shelfGroups.some((g) => g.rest.some((t) => t.tid === tid));
  /** This folder's section of a row's computer (Continue all), or [] for a row of the rest. */
  function sectionOf(t) {
    const g = t ? shelfGroups.find((x) => x.mine.some((m) => m.tid === t.tid)) : null;
    return g ? g.mine : [];
  }
  /** A shelf row Continue can start here: handoff, its computer is off (or handed it over), trusted, not held here. */
  function canContinue(t, { force = false } = {}) {
    if (!handoff || !t || !t.shelf || t.trusted === false || shelfHeld.has(t.tid)) return false;
    return !t.online || force;
  }

  /* ------------------------------------------------------------ handoff: the sections */

  function shelfTreeOf(getItems, label) {
    const tr = createTree({
      label,
      roots: () => getItems().map((t) => ({ id: t.tid, t })),
      twistieless: true,
      rowClass: (n) => ['wbc-term-tab', 'wbc-term-other', 'wbc-term-shelf', n.t.tid === activeTid && 'active-term', narrow() && 'narrow'],
      renderRow: (n, row) => {
        const t = n.t;
        const held = shelfHeld.get(t.tid) || null;
        row.title = [t.name,
          t.online ? `${t.pc.name} is on: open it to read its last output (read only).` : `${t.pc.name} is off: open it to read its last output, press Enter to continue it here.`,
          t.cwd ? `Started in: ${t.cwd}` : ''].filter(Boolean).join('\n');
        row.append(
          h('span', { class: 'wbc-term-ico' }, cicon(t.online ? 'remote' : 'terminal', { size: 16 })),
          h('span', { class: 'wbc-label', dir: 'auto' }, t.name),
          h('span', { class: 'wbc-term-desc' }, ` ${shelfRowDesc(t, { pcName: t.pc.name, online: t.online, held })}`));
      },
      onOpen: (n) => select(n.t.tid, { focus: true }),
      onContext: (n, e) => shelfMenu(n.t, e.clientX, e.clientY),
      onKey: (n, e) => {
        if (e.key !== 'Enter' || e.shiftKey || e.ctrlKey || e.altKey || e.metaKey) return false;
        select(n.t.tid, { focus: true });
        return true;
      },
    });
    tr.el.classList.add('wbc-term-list', 'wbc-term-others-list');
    return tr;
  }
  function groupView(key) {
    let g = groupViews.get(key);
    if (g) return g;
    g = { key, items: [], restItems: [] };
    g.label = h('span', { class: 'wbc-label' });
    g.count = h('span', { class: 'wbc-term-others-count' });
    g.head = h('div', { class: 'wbc-term-others-head wbc-term-shelf-head' },
      h('span', { class: 'wbc-term-others-chevron', 'aria-hidden': 'true' }, cicon('debug-disconnect', { size: 16 })), g.label, g.count);
    g.tree = shelfTreeOf(() => g.items, 'Terminals of another computer');
    g.box = h('div', { class: 'wbc-term-others wbc-term-shelf-box', hidden: true, 'data-pc': key }, g.head, g.tree.el);
    g.restChevron = h('span', { class: 'wbc-term-others-chevron', 'aria-hidden': 'true' }, cicon('chevronRight', { size: 16 }));
    g.restLabel = h('span', { class: 'wbc-label' });
    g.restCount = h('span', { class: 'wbc-term-others-count' });
    g.restHead = h('div', { class: 'wbc-term-others-head', role: 'button', tabindex: '0' }, g.restChevron, g.restLabel, g.restCount);
    g.restHead.addEventListener('click', () => setShelfOthersCollapsed(!shelfOthersCollapsed));
    g.restHead.addEventListener('keydown', (e) => {
      if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); setShelfOthersCollapsed(!shelfOthersCollapsed); }
    });
    g.restTree = shelfTreeOf(() => (shelfOthersCollapsed ? [] : g.restItems), 'Other terminals of another computer');
    g.restBox = h('div', { class: 'wbc-term-others wbc-term-shelf-box wbc-term-shelf-rest', hidden: true, 'data-pc': key }, g.restHead, g.restTree.el);
    groupViews.set(key, g);
    return g;
  }
  function setShelfOthersCollapsed(on) {
    shelfOthersCollapsed = !!on;
    store.set(SHELF_OTHERS_KEY, shelfOthersCollapsed);
    renderShelfGroups();
  }
  function renderShelfGroups() {
    const restOn = othersOn();
    const want = [];
    const keep = new Set();
    for (const grp of shelfGroups) {
      const g = groupView(grp.key);
      keep.add(grp.key);
      const name = grp.pc.name;
      g.items = grp.mine;
      g.restItems = restOn ? grp.rest : [];
      g.box.hidden = !g.items.length;
      g.label.textContent = shelfSectionText(name, grp.pc.online);
      g.head.title = grp.pc.online ? `${name} is on: the last output of its terminals of this folder (read only)`
        : `${name} is off: the last output of its terminals of this folder. Open one and press Enter to continue it here.`;
      g.count.textContent = String(g.items.length);
      g.tree.render();
      if (g.items.some((t) => t.tid === activeTid) && g.tree.selectedId !== activeTid) g.tree.setFocus(activeTid, { reveal: true });
      g.restBox.hidden = !g.restItems.length;
      g.restLabel.textContent = shelfOthersText(name, grp.pc.online);
      g.restHead.title = `${name}'s terminals of other folders, or of no folder`;
      g.restHead.setAttribute('aria-expanded', String(!shelfOthersCollapsed));
      g.restChevron.classList.toggle('open', !shelfOthersCollapsed);
      g.restCount.textContent = String(g.restItems.length);
      g.restTree.render();
      if (g.restItems.some((t) => t.tid === activeTid) && g.restTree.selectedId !== activeTid) g.restTree.setFocus(activeTid, { reveal: true });
      want.push(g.box, g.restBox);
    }
    for (const [key, g] of [...groupViews]) if (!keep.has(key)) { g.box.remove(); g.restBox.remove(); groupViews.delete(key); }
    const kids = shelfArea.children;
    if (kids.length !== want.length || want.some((el, i) => kids[i] !== el)) shelfArea.replaceChildren(...want);
  }

  /* ------------------------------------------------------------ handoff: a shelf tab */

  /** What a Claude resume here carries of the other computer's flags (--add-dir mapped), and its command. */
  async function carryOf(t, snap) {
    const c = (snap && snap.claude && typeof snap.claude === 'object' ? snap.claude : t.claude) || null;
    if (!c || !claudeSid(t)) return null;
    const args = Array.isArray(c.args) ? c.args.filter((a) => typeof a === 'string').slice(0, 32) : [];
    const dirs = [];
    args.forEach((a, i) => {
      if (a === '--add-dir' && typeof args[i + 1] === 'string') dirs.push(args[i + 1]);
      else if (a.startsWith('--add-dir=')) dirs.push(a.slice(10));
    });
    const mapped = {};
    for (const d of dirs.slice(0, 8)) { const ans = await mapOf(t.pc.engineId, d); if (mapOk(ans)) mapped[d] = ans.path; }
    const { kept, dropped } = carryPreview(args, mapped);
    const cfg = typeof c.cfgName === 'string' ? c.cfgName : '';
    let cmd = '';
    if (Array.isArray(claudeLaunch)) {
      const hit = claudeLaunch.find((x) => x && (x.cfgName === cfg || x.cfg === cfg || x.name === cfg));
      cmd = hit && typeof (hit.cmd || hit.command) === 'string' ? (hit.cmd || hit.command) : '';
    } else if (cfg && typeof claudeLaunch[cfg] === 'string') cmd = claudeLaunch[cfg];
    return { kept, dropped, cmd };
  }
  /** The banner of a shelf tab (lines and buttons); a Continue on its way or its answer wins. */
  function shelfBannerOf(t, v) {
    if (v && v.banner) return v.banner;
    const c = (v && v.carry) || {};
    if (!handoff) return { note: shelfBannerText(t.pc ? t.pc.name : '', t.at), tone: 'info', actions: [] };
    return {
      note: shelfTabBanner(t, { pcName: t.pc.name, online: t.online, cmd: c.cmd, kept: c.kept, dropped: c.dropped }),
      tone: 'info',
      actions: shelfActions(t, v),
    };
  }
  function shelfActions(t, v) {
    const acts = [];
    const held = shelfHeld.get(t.tid);
    if (held && t.trusted !== false) acts.push({ label: continueText('sameHere', { title: held.title }), primary: true, run: () => continueInLocal(held, t) });
    else if (canContinue(t)) {
      acts.push({ label: CONTINUE_HERE_TEXT, primary: true, run: () => continueShelf(t) });
      if (sectionOf(t).filter((x) => canContinue(x)).length > 1) acts.push({ label: CONTINUE_ALL_TEXT, run: () => continueAll(t) });
    } else if (t.online && t.trusted !== false && claudeSid(t) && !asked.has(t.tid)) {
      acts.push({ label: askText(t.pc.name), run: () => askHandOver(t) });
    }
    if (v && v.hasFull && !v.full) acts.push({ label: SHOW_EARLIER_TEXT, run: () => showEarlier(t) });
    return acts;
  }
  /** A shelf tab's banner: b (progress, an error), or null for its own again. */
  function setShelfBanner(t, b) {
    const v = views.get(t.tid);
    if (!v || v.kind !== 'shelf') return;
    v.banner = b || null;
    renderShelfBanner(t);
  }
  function renderShelfBanner(t) {
    const v = views.get(t.tid);
    if (!v || !v.api || typeof v.api.setBanner !== 'function') return;
    try { v.api.setBanner(shelfBannerOf(t, v)); } catch (err) { console.error(err); }
  }
  /** "Show earlier output": the whole kept output (sync.shelf.get full). */
  async function showEarlier(t) {
    const v = views.get(t.tid);
    if (!v || v.kind !== 'shelf') return;
    try {
      const s = await app.thisComputer.call('sync.shelf.get', { machineId: t.pc.engineId, id: t.id, full: true }, { timeout: CALL_TIMEOUT_MS });
      if (views.get(t.tid) !== v || !v.api || typeof v.api.setVt !== 'function') return;
      v.full = true;
      v.api.setVt(s && typeof s.vt === 'string' ? s.vt : '');
      renderShelfBanner(t);
    } catch (err) { reportError(err, SHOW_EARLIER_TEXT); }
  }
  /** Enter on a shelf tab (no modifiers): Continue (caught before the read-only xterm sees it). */
  function onShelfKey(tid, e) {
    if (e.key !== 'Enter' || e.shiftKey || e.ctrlKey || e.altKey || e.metaKey || e.isComposing) return;
    const t = findTerm(tid);
    if (!t || !t.shelf) return;
    const held = shelfHeld.get(t.tid);
    if (!held && !canContinue(t)) return;
    e.preventDefault();
    e.stopPropagation();
    if (held) continueInLocal(held, t);
    else continueShelf(t);
  }
  function shelfMenu(t, x, y) {
    const held = shelfHeld.get(t.tid);
    const items = [{ label: 'Open', onSelect: () => select(t.tid, { focus: true }) }];
    if (handoff) {
      if (held && t.trusted !== false) items.push({ label: continueText('sameHere', { title: held.title }), onSelect: () => continueInLocal(held, t) });
      else if (canContinue(t)) {
        items.push({ label: CONTINUE_HERE_TEXT, onSelect: () => { select(t.tid); continueShelf(t); } });
        if (sectionOf(t).filter((s) => canContinue(s)).length > 1) items.push({ label: CONTINUE_ALL_TEXT, onSelect: () => continueAll(t) });
      } else if (t.online && t.trusted !== false && claudeSid(t)) items.push({ label: askText(t.pc.name), disabled: asked.has(t.tid), onSelect: () => askHandOver(t) });
    }
    items.push(...othersItems());
    contextMenu(x, y, items);
  }

  /* ------------------------------------------------------------ handoff: Continue */

  /** Continue a shelf terminal here (sync.handoff.continue): → {ans} or {err}; one at a time per row. */
  function continueShelf(t, opts = {}) {
    if (!canContinue(t, { force: !!opts.force })) return Promise.resolve(null);
    if (busy.has(t.tid)) return busy.get(t.tid);
    const p = runContinue(t, opts).finally(() => { busy.delete(t.tid); });
    busy.set(t.tid, p);
    return p;
  }
  async function runContinue(t, { anyway = false, fork = false, keepLocal = false, all = false, confirm = false } = {}) {
    const p = { machineId: t.pc.engineId, id: t.id };
    const size = paneSize();
    if (size) { p.cols = size.cols; p.rows = size.rows; }
    if (app.local && folderMode() && sectionOf(t).some((x) => x.tid === t.tid)) p.ws = wb.windowId;
    if (anyway) p.anyway = true;
    if (fork) p.fork = true;
    if (keepLocal) p.keepLocal = true;
    if (confirm) confirmed.add(t.tid);
    if (confirmed.has(t.tid)) p.confirm = true;
    progressTid = t.tid;
    const v = views.get(t.tid);
    if (v) setShelfBanner(t, { ...shelfBannerOf(t, { ...v, banner: null }), actions: [] });
    let ans;
    try {
      ans = await app.thisComputer.call('sync.handoff.continue', p, { timeout: CONTINUE_TIMEOUT_MS });
    } catch (err) {
      let e = err;
      // Out of time: the services go on. The same call again waits for the first one and gets its
      // answer or its error (retry), so no second terminal is started.
      if (!disposed && timedOut(e)) {
        try {
          ans = await app.thisComputer.call('sync.handoff.continue', { ...p, retry: true }, { timeout: CONTINUE_TIMEOUT_MS });
          e = null;
        } catch (err2) { e = err2; }
      }
      if (e) {
        if (progressTid === t.tid) progressTid = null;
        if (disposed) return { err: e };
        // Out of time again: the terminal may be here already.
        const late = timedOut(e) ? await continuedAnyway(t) : null;
        if (disposed) return { err: e };
        if (!late) return { err: e, banner: continueFailed(t, e) };
        ans = late;
      }
    }
    if (progressTid === t.tid) progressTid = null;
    if (disposed) return { ans };
    const done = await afterContinue(t, ans, { all });
    return { ans, done };
  }
  /**
   * A Continue whose retry ran out of time too may have started its terminal all the same: this
   * computer's running terminal that holds the conversation → an answer as the services give it, or
   * null. A title is no proof (a new terminal with the same name may be another one): a shell is not
   * looked for.
   */
  async function continuedAnyway(t) {
    const sid = claudeSid(t);
    if (!sid) return null;
    let list = null;
    try { list = await app.thisComputer.call('pty.list', {}, { timeout: CALL_TIMEOUT_MS }); } catch { return null; }
    loadLeasesSoon();
    const live = (Array.isArray(list) ? list : []).filter((s) => s && typeof s.id === 'string' && s.id
      && s.exited !== true && !(s.dormant && typeof s.dormant === 'object'));
    const sidOfS = (s) => (s.claude && typeof s.claude.sessionId === 'string' ? s.claude.sessionId.toLowerCase() : '');
    const hit = live.find((s) => sidOfS(s) === sid);
    if (!hit) return null;
    const ws = typeof hit.ws === 'string' && WS_ID_RE.test(hit.ws) ? hit.ws : null;
    return { id: hit.id, ws, claude: 'resumed', notes: [] };
  }
  /** The banner of a Continue that failed (spec C14), shown on its tab. */
  function continueFailed(t, err) {
    const d = err && err.data && typeof err.data === 'object' ? err.data : {};
    const name = (typeof d.name === 'string' && d.name) || t.pc.name;
    let b;
    switch (err && err.code) {
      case 'E_MAYBE_RUNNING':
        b = { note: continueText('maybeRunning', { name }), tone: 'warn', actions: [
          { label: START_COPY_TEXT, primary: true, run: () => continueShelf(t, { fork: true }) },
          { label: CONTINUE_ANYWAY_TEXT, run: () => continueShelf(t, { anyway: true }) }] };
        break;
      case 'E_TX_LOCAL': {
        // data {term: this computer's terminal of that conversation, title}
        const hold = localHolder({ id: d.term, title: d.title });
        b = { note: continueText('sameHere', { title: hold.title }), tone: 'info', actions: hold.id ? [
          { label: TAKE_BACK_TEXT, primary: true, run: () => continueInLocal(hold, t) }] : [] };
        break;
      }
      case 'E_TX_BUSY': b = { note: continueText('busy'), tone: 'warn', actions: [] }; break;
      case 'E_LEASE': b = { note: continueText('lease', { name: d.name || 'another computer', at: d.at }), tone: 'info', actions: [] }; break;
      case 'E_UNTRUSTED': b = { note: continueText('untrusted', { name: t.pc.name }), tone: 'warn', actions: [] }; break;
      // A relay 1.3 cannot say who wrote the copy: its Claude conversation is resumed once confirmed.
      case 'E_CONFIRM':
        b = { note: errText(err), tone: 'warn', actions: [
          { label: CONTINUE_HERE_TEXT, primary: true, run: () => continueShelf(t, { confirm: true }) }] };
        break;
      // Both computers changed the conversation (data {saved, name, machineId}); nothing was started.
      case 'E_TX_DIVERGED':
        b = { note: continueText('diverged'), tone: 'warn', actions: [
          { label: newVersionText(name), primary: true, run: () => continueShelf(t, { fork: true }) },
          { label: KEEP_MINE_TEXT, run: () => continueShelf(t, { keepLocal: true }) }] };
        break;
      default:
        b = { note: `Could not continue ${t.name}: ${errText(err)}`, tone: 'err', actions: [
          { label: CONTINUE_HERE_TEXT, primary: true, run: () => continueShelf(t) }] };
    }
    setShelfBanner(t, b);
    return b;
  }
  /** A terminal here (E_TX_LOCAL term: its id or {id, title}) → {id, title}. */
  function localHolder(term) {
    const id = typeof term === 'string' ? term : term && typeof term === 'object' && typeof term.id === 'string' ? term.id : '';
    const lt = id ? findTerm(id) : null;
    const title = (term && typeof term === 'object' && typeof term.title === 'string' && term.title) || (lt ? labelOf(lt) : '') || 'Terminal';
    return { id, title };
  }
  /**
   * After a Continue: remember it (the row goes), then show the new terminal — here, or (a window of
   * another computer) in the copy on this computer the window switches to; the notes (the answer's
   * notes [{code, text}], told as the services wrote them) say what to know. → {id, ws, notes}.
   */
  async function afterContinue(t, ans, { all = false } = {}) {
    const a = ans && typeof ans === 'object' ? ans : {};
    const id = typeof a.id === 'string' && a.id ? a.id : null;
    const ws = typeof a.ws === 'string' && WS_ID_RE.test(a.ws) ? a.ws : null;
    if (id) rememberContinued({ from: t.pc.engineId, id: t.id, term: id, at: t.at });
    const notes = noteTexts(notesOf(a), { here: pcLabel(), name: t.pc.name, cfg: t.claude && typeof t.claude.cfgName === 'string' ? t.claude.cfgName : '' });
    const done = { id, ws, notes };
    for (const g of shelfGroups) { g.mine = g.mine.filter((x) => x.tid !== t.tid); g.rest = g.rest.filter((x) => x.tid !== t.tid); }
    if (all) return done;
    if (!app.local && ws && await switchToCopy(done)) return done;
    showContinueNotes(notes);
    await showContinued([done]);
    return done;
  }
  /** A window of another computer: switch to the copy on this computer that holds the continued terminal(s). */
  async function switchToCopy(done) {
    if (typeof app.switchTo !== 'function' || !done.ws) return false;
    ssSet(SELECT_KEY, { id: done.id, notes: done.notes, at: Date.now() });
    let ok = false;
    try { ok = (await app.switchTo('local', done.ws, {})) !== false; } catch { ok = false; }
    if (!ok) ssDel(SELECT_KEY);
    return ok;
  }
  /** The continued terminals in this panel: the list again, the first one selected. */
  async function showContinued(list) {
    applyShelf({ quiet: true });
    const first = list.find((d) => d && d.id);
    if (!app.local) { render(); loadShelfSoon(); return; }
    if (first) pendingSelect = first.id;
    await refresh({ quiet: true });
    await loadOthers();
    if (first && findTerm(first.id)) select(first.id, { focus: true });
    else render();
    loadShelfSoon();
  }
  /** The notes of a Continue (a diverged conversation is an error now: E_TX_DIVERGED, continueFailed). */
  function showContinueNotes(notes) {
    for (const n of notes) notify(n, 'info', { timeout: 20000 });
  }
  /** Continue all: this folder's section of that computer, in order, once each; failures are told after. */
  async function continueAll(from) {
    if (continuingAll) return;
    const list = sectionOf(from).filter((t) => canContinue(t));
    if (!list.length) return;
    continuingAll = true;
    const done = [];
    const failed = [];
    try {
      for (const t of list) {
        if (disposed) return;
        const r = await continueShelf(t, { all: true });
        if (r && r.err) failed.push({ t, b: r.banner });
        else if (r && r.done) done.push(r.done);
      }
    } finally { continuingAll = false; }
    if (disposed) return;
    const notes = [...new Set(done.flatMap((d) => d.notes))];
    const first = done.find((d) => d.id && d.ws);
    if (!app.local && first && await switchToCopy({ ...first, notes })) return;
    showContinueNotes(notes);
    for (const f of failed) {
      const n = f.b && (Array.isArray(f.b.note) ? f.b.note[0] : f.b.note);
      notify(`${f.t.name}: ${n || 'not continued'}`, 'warning', { timeout: 20000 });
    }
    if (done.length) await showContinued(done);
  }
  /** A row whose conversation a terminal here holds: that terminal, and Take back on it. */
  async function continueInLocal(hold, t) {
    const lt = hold && hold.id ? findTerm(hold.id) : null;
    if (lt && !lt.shelf) select(lt.tid, { focus: true });
    if (hold && hold.id) await takeBack(hold.id, {}, { name: t ? t.pc.name : '' });
  }
  /** "Ask MACBOOK to hand it over" on a row of a computer that is on (sync.handoff.ask). */
  async function askHandOver(t) {
    const sid = claudeSid(t);
    if (!sid || asked.has(t.tid)) return;
    try {
      await app.thisComputer.call('sync.handoff.ask', { machineId: t.pc.engineId, sid }, { timeout: CALL_TIMEOUT_MS });
      asked.set(t.tid, { at: Date.now(), sid, name: t.pc.name, stopped: false });
      setShelfBanner(t, { note: takeBackText('waiting', { name: t.pc.name }), tone: 'info', actions: [
        { label: CANCEL_TEXT, run: () => { asked.delete(t.tid); setShelfBanner(t, null); } }] });
      renderTabs();
    } catch (err) { reportError(err, askText(t.pc.name)); }
  }
  /**
   * sync.handoff.progress: the Continue (or Take back) on its way shows it. Catch-up {id, phase,
   * done, total, waited}: `id` is the shelf terminal of the Continue, or this computer's terminal of the
   * Take back; the conversation {sid, phase, done, total}: matched by its sid.
   */
  function onProgress(p) {
    if (!p || typeof p !== 'object') return;
    const text = p.phase === 'catchup' ? continueText('catchup', p) : p.phase === 'conversation' ? continueText('conversation', p) : '';
    if (!text) return;
    const pid = typeof p.id === 'string' && p.id ? p.id : '';
    const sid = typeof p.sid === 'string' ? p.sid.toLowerCase() : '';
    const t = progressTid ? findTerm(progressTid) : null;
    if (t && (pid ? t.id === pid : (!sid || claudeSid(t) === sid))) setShelfBanner(t, { note: text, tone: 'info', actions: [] });
    if (progressTerm) {
      const l = leases.get(progressTerm);
      const hit = pid ? pid === progressTerm : (!sid || !l || typeof l.sid !== 'string' || l.sid.toLowerCase() === sid);
      if (hit) setLeaseUi(progressTerm, { note: text, tone: 'info', actions: [] });
    }
  }
  /** sync.shelf.status of this computer ("Terminals off" in the empty panel). */
  async function loadStatus() {
    try {
      const r = await app.thisComputer.call('sync.shelf.status', {}, { timeout: CALL_TIMEOUT_MS });
      shelfStatus = r && typeof r.state === 'string' ? r.state : null;
    } catch { shelfStatus = null; }
    if (!disposed) render();
  }
  /** The terminal a Continue in a window of another computer switched here for (sessionStorage), once. */
  function takeSelect() {
    const rec = ssJson(SELECT_KEY);
    if (!rec) return;
    ssDel(SELECT_KEY);
    if (typeof rec !== 'object' || !(Date.now() - Number(rec.at) < SELECT_MAX_AGE_MS)) return;
    if (typeof rec.id === 'string' && rec.id) pendingSelect = rec.id;
    const notes = Array.isArray(rec.notes) ? rec.notes.filter((n) => typeof n === 'string' && n).slice(0, 8).map((n) => n.slice(0, 300)) : [];
    setTimeout(() => { if (!disposed) showContinueNotes(notes); }, 0);
  }

  /* ------------------------------------------------------------ handoff: leases and Take back */

  /** The lease banners are shown in windows of this computer (its own Claude terminals). */
  const leasesOn = () => handoff && app.local === true;
  /** sync.handoff.get claudeStatus (the conversations' status; `claude` is the boolean setting), or {}. */
  const claudeStatusOf = (get) => (get && typeof get === 'object' && get.claudeStatus && typeof get.claudeStatus === 'object' ? get.claudeStatus : {});
  const sidOf = (v) => (typeof v === 'string' ? v.toLowerCase() : '');
  /**
   * The leases of this computer's Claude terminals (sync.handoff.leases terms), and on the holder the
   * hand-over requests (sync.handoff.get claudeStatus.requests [{sid, machineId, name, at}]): a request
   * becomes `ask` {machineId, name, at} of the lease of that sid that is ours ("WINDOWS-PC asks to
   * continue this conversation." [Hand over] [Keep here]).
   */
  function setLeases(terms) {
    leases = new Map((Array.isArray(terms) ? terms : [])
      .filter((l) => l && typeof l === 'object' && typeof l.id === 'string' && l.id)
      .map((l) => {
        const req = l.state === 'mine' ? handRequests.find((q) => sidOf(q.sid) === sidOf(l.sid) && sidOf(l.sid)) : null;
        return [l.id, req ? { ...l, ask: { machineId: req.machineId, name: req.name, at: req.at } } : l];
      }));
    for (const id of [...keptBoth]) { const l = leases.get(id); if (!l || l.state === 'mine' || l.kept === true) keptBoth.delete(id); }
  }
  async function loadLeases() {
    clearTimeout(leaseTimer);
    leaseTimer = 0;
    if (!leasesOn() || disposed) return;
    const [r, get] = await Promise.all([
      app.thisComputer.call('sync.handoff.leases', {}, { timeout: CALL_TIMEOUT_MS }).catch((err) => {
        console.warn('[wb] sync.handoff.leases failed', err && err.message);
        return null;
      }),
      app.thisComputer.call('sync.handoff.get', {}, { timeout: CALL_TIMEOUT_MS }).catch(() => null),
    ]);
    if (disposed) return;
    if (get) {
      const reqs = claudeStatusOf(get).requests;
      handRequests = (Array.isArray(reqs) ? reqs : []).filter((q) => q && typeof q === 'object' && typeof q.sid === 'string' && q.sid);
    }
    if (r && Array.isArray(r.terms)) {
      setLeases(r.terms);
      renderLeases();
    }
    if (visible && !leaseTimer) leaseTimer = laterUnref(() => { leaseTimer = 0; loadLeases(); }, LEASE_POLL_MS);
  }
  const loadLeasesSoon = debounce(() => { loadLeases(); }, 300);
  /** A terminal's lease banner: a Take back on its way, else its lease (leaseText), else none. */
  function leaseBannerOf(t) {
    const id = t.ptyId || t.tid;
    if (leaseUi.has(id)) return leaseUi.get(id);
    const l = leases.get(id);
    if (!l) return null;
    const s = sessions.find((x) => x.id === id);
    const lt = leaseText(l, { running: !!(s && s.claude && s.claude.running === true), kept: keptBoth.has(id) });
    if (!lt) return null;
    return { note: lt.text, tone: lt.tone, actions: lt.actions.map((k) => leaseAction(k, id, l)).filter(Boolean) };
  }
  function leaseAction(kind, id, l) {
    const name = (typeof l.name === 'string' && l.name) || 'the other computer';
    switch (kind) {
      case 'takeBack': return { label: TAKE_BACK_TEXT, primary: true, run: () => takeBack(id, {}, { name }) };
      case 'continueHere': return { label: CONTINUE_HERE_TEXT, primary: true, run: () => takeBack(id, {}, { name }) };
      case 'keepBoth': return { label: KEEP_BOTH_TEXT, run: () => keepBoth(id) };
      case 'handOver': return { label: HAND_OVER_TEXT, primary: true, run: () => handOver(l, true) };
      case 'keepHere': return { label: KEEP_HERE_TEXT, run: () => handOver(l, false) };
      default: return null;
    }
  }
  function bannerNode(b) {
    const lines = (Array.isArray(b.note) ? b.note : [b.note]).filter((x) => typeof x === 'string' && x);
    const text = lines.length > 1 ? h('div', { class: 'banner-lines' }, lines.map((l) => h('div', { dir: 'auto' }, l))) : (lines[0] || '');
    const acts = (b.actions || []).map((a) => btn(a.label, { small: true, variant: a.primary ? 'primary' : 'ghost', onClick: () => { try { a.run(); } catch (err) { console.error(err); } } }));
    return banner(text, { tone: b.tone === 'warn' || b.tone === 'err' ? b.tone : 'info', actions: acts });
  }
  function renderLeaseSlot(t, v) {
    if (!v || !v.leaseSlot) return;
    const b = leasesOn() ? leaseBannerOf(t) : null;
    const key = b ? JSON.stringify([b.note, b.tone, (b.actions || []).map((a) => a.label)]) : '';
    if (key === v.leaseKey) return;
    v.leaseKey = key;
    v.leaseSlot.replaceChildren(...(b ? [bannerNode(b)] : []));
  }
  function renderLeases() {
    for (const [tid, v] of views) {
      if (v.kind !== 'pty') continue;
      const t = findTerm(tid);
      if (t) renderLeaseSlot(t, v);
    }
  }
  /** A Take back's banner on its terminal (null: its lease again); told as a notification when it is not shown here. */
  function setLeaseUi(id, b) {
    if (b) leaseUi.set(id, b); else leaseUi.delete(id);
    const shown = [...views.entries()].some(([tid, v]) => v.kind === 'pty' && (v.ptyId === id || tid === id) && v.leaseSlot);
    if (!shown && b && b.actions && b.actions.length) {
      notify(Array.isArray(b.note) ? b.note.join(' ') : b.note, b.tone === 'warn' ? 'warning' : 'info', {
        timeout: 120000, actions: b.actions.map((a) => ({ label: a.label, run: a.run })),
      });
    }
    renderLeases();
  }
  /** Take back (sync.handoff.takeBack {id, fork?, keepLocal?, fromSaved?}) and its answers (spec C14). */
  async function takeBack(id, opts = {}, { name = '' } = {}) {
    if (!id || tbBusy.has(id)) return;
    tbBusy.add(id);
    const l = leases.get(id) || {};
    const who = name || (typeof l.name === 'string' && l.name) || 'the other computer';
    setLeaseUi(id, { note: takeBackText('getting', { name: who }), tone: 'info', actions: [] });
    progressTerm = id;
    try {
      let r;
      try {
        r = await app.thisComputer.call('sync.handoff.takeBack', { id, ...opts }, { timeout: CONTINUE_TIMEOUT_MS });
      } catch (err) {
        // Out of time: the services go on. The same call again waits for the first one and gets its
        // answer or its error (retry), so nothing is downloaded twice.
        if (disposed || !timedOut(err)) throw err;
        r = await app.thisComputer.call('sync.handoff.takeBack', { id, ...opts, retry: true }, { timeout: CONTINUE_TIMEOUT_MS });
      }
      waitingBack.delete(id);
      setLeaseUi(id, null);
      for (const n of noteTexts(notesOf(r), { here: pcLabel(), name: who })) notify(n, 'info', { timeout: 20000 });
      loadLeasesSoon();
    } catch (err) {
      // Out of time again: it may be back here already (its lease is this computer's).
      if (!disposed && timedOut(err) && await takenBackAnyway(id)) {
        waitingBack.delete(id);
        setLeaseUi(id, null);
      } else if (!disposed) takeBackFailed(id, err, who, opts);
    } finally {
      tbBusy.delete(id);
      if (progressTerm === id) progressTerm = null;
    }
  }
  /** A Take back that ran out of time: the leases again; true when terminal `id`'s is this computer's now. */
  async function takenBackAnyway(id) {
    let r = null;
    try { r = await app.thisComputer.call('sync.handoff.leases', {}, { timeout: CALL_TIMEOUT_MS }); } catch { return false; }
    if (disposed || !r || !Array.isArray(r.terms)) return false;
    setLeases(r.terms);
    renderLeases();
    const l = leases.get(id);
    return !!l && l.state === 'mine';
  }
  function takeBackFailed(id, err, who, opts) {
    const d = err && err.data && typeof err.data === 'object' ? err.data : {};
    const name = (typeof d.name === 'string' && d.name) || who;
    const cancel = { label: CANCEL_TEXT, run: () => { waitingBack.delete(id); setLeaseUi(id, null); } };
    const copy = { label: START_COPY_TEXT, run: () => { waitingBack.delete(id); takeBack(id, { fork: true }, { name }); } };
    switch (err && err.code) {
      case 'E_HOLDER_LIVE': // data {name, machineId}; the answer to a hand-over request is in claudeStatus.asks
        if (waitingBack.has(id)) {
          setLeaseUi(id, { note: takeBackText('waiting', { name }), tone: 'info', actions: [cancel] });
          return;
        }
        setLeaseUi(id, { note: takeBackText('holderLive', { name }), tone: 'warn', actions: [
          { label: askText(name), primary: true, run: () => askBack(id, d.machineId, name) }, copy, cancel] });
        return;
      case 'E_CLAUDE_RUNNING':
        setLeaseUi(id, { note: takeBackText('exitFirst'), tone: 'warn', actions: [{ label: TAKE_BACK_TEXT, primary: true, run: () => takeBack(id, opts, { name }) }] });
        return;
      case 'E_SHELL_BUSY': // another program runs in front of the shell: nothing was downloaded
        setLeaseUi(id, { note: takeBackText('shellBusy'), tone: 'warn', actions: [{ label: TAKE_BACK_TEXT, primary: true, run: () => takeBack(id, opts, { name }) }] });
        return;
      case 'E_TX_DIVERGED':
        setLeaseUi(id, { note: continueText('diverged'), tone: 'warn', actions: [
          { label: newVersionText(name), primary: true, run: () => takeBack(id, { fromSaved: true }, { name }) },
          { label: KEEP_MINE_TEXT, run: () => takeBack(id, { keepLocal: true }, { name }) }] });
        return;
      case 'E_UNTRUSTED':
        setLeaseUi(id, { note: continueText('untrusted', { name }), tone: 'warn', actions: [] });
        return;
      default:
        waitingBack.delete(id);
        setLeaseUi(id, null);
        reportError(err, `Could not take back ${termTitle(id)}`);
        // data.notes: what the install did before the resume failed (a copy that was saved).
        for (const n of noteTexts(notesOf(d), { here: pcLabel(), name })) notify(n, 'info', { timeout: 20000 });
    }
  }
  const termTitle = (id) => { const t = findTerm(id); return t ? labelOf(t) : 'the terminal'; };
  /** "Ask MACBOOK to hand it over" on Take back: sync.handoff.ask; the Take back goes on once it is given. */
  async function askBack(id, machineId, name) {
    const l = leases.get(id) || {};
    const mid = typeof machineId === 'string' && machineId ? machineId : l.holder;
    if (typeof l.sid !== 'string' || !l.sid || typeof mid !== 'string' || !mid) { setLeaseUi(id, null); return; }
    try {
      await app.thisComputer.call('sync.handoff.ask', { machineId: mid, sid: l.sid }, { timeout: CALL_TIMEOUT_MS });
      waitingBack.set(id, { at: Date.now(), name, sid: sidOf(l.sid) });
      setLeaseUi(id, { note: takeBackText('waiting', { name }), tone: 'info', actions: [
        { label: CANCEL_TEXT, run: () => { waitingBack.delete(id); setLeaseUi(id, null); } }] });
    } catch (err) {
      setLeaseUi(id, null);
      reportError(err, askText(name));
    }
  }
  /**
   * sync.handoff.changed on the asker (contract §11): {sid, handOver: "stopped"} — the conversation stopped
   * on the holder — lets the Take back waiting for that sid go on (an asked shelf row is continued once
   * the shelf is read again); any other payload: the answers in claudeStatus.asks (checkAsks, 300 ms).
   */
  function onHandOver(p) {
    if (!waitingBack.size && !asked.size) return;
    const sid = p && typeof p === 'object' ? sidOf(p.sid) : '';
    if (sid && p.handOver === 'stopped') {
      for (const [id, w] of [...waitingBack]) {
        if (w.sid !== sid) continue;
        waitingBack.delete(id);
        takeBack(id, {}, { name: w.name });
      }
      for (const a of asked.values()) if (a.sid === sid) a.stopped = true;
      return;
    }
    checkAsksSoon();
  }
  /**
   * The answers to this computer's hand-over requests (sync.handoff.get claudeStatus.asks [{sid, machineId,
   * at, answer: "give"|"keep"|null}]): "keep" → "MACBOOK keeps this conversation." [Start a copy]; "give"
   * or none yet → still "Waiting for MACBOOK to hand it over…"; no entry any more (given up, or older
   * than 10 minutes) → the waiting stops and its banner goes.
   */
  async function checkAsks() {
    if (disposed || (!waitingBack.size && !asked.size)) return;
    let get = null;
    try { get = await app.thisComputer.call('sync.handoff.get', {}, { timeout: CALL_TIMEOUT_MS }); } catch { return; }
    if (disposed) return;
    const list = claudeStatusOf(get).asks;
    const asks = new Map((Array.isArray(list) ? list : []).filter((a) => a && typeof a === 'object' && sidOf(a.sid)).map((a) => [sidOf(a.sid), a]));
    for (const [id, w] of [...waitingBack]) {
      const a = asks.get(w.sid);
      if (!a || Date.now() - w.at > ASK_WAIT_MS) { waitingBack.delete(id); setLeaseUi(id, null); continue; }
      if (a.answer !== 'keep') continue;
      waitingBack.delete(id);
      setLeaseUi(id, { note: takeBackText('kept', { name: w.name }), tone: 'info', actions: [
        { label: START_COPY_TEXT, primary: true, run: () => takeBack(id, { fork: true }, { name: w.name }) }] });
    }
    let rows = false;
    for (const [tid, x] of [...asked]) {
      if (x.stopped) continue; // continued once the shelf is read again
      const t = findTerm(tid);
      const a = asks.get(x.sid);
      if (a && a.answer !== 'keep' && Date.now() - x.at <= ASK_WAIT_MS) continue;
      asked.delete(tid);
      rows = true;
      if (!t) continue;
      if (a && a.answer === 'keep') {
        setShelfBanner(t, { note: takeBackText('kept', { name: x.name }), tone: 'info', actions: [
          { label: START_COPY_TEXT, primary: true, run: () => continueShelf(t, { fork: true, force: true }) }] });
      } else setShelfBanner(t, null);
    }
    if (rows) renderTabs();
  }
  const checkAsksSoon = debounce(() => { checkAsks(); }, 300);
  /**
   * Keep both (sync.handoff.leases {keepBoth: id}): the hold is released, this copy's conversation stays
   * here only. The answer's terms are the leases now; the lease's `kept` shows the banner (keptBoth: the
   * instant echo until then).
   */
  async function keepBoth(id) {
    keptBoth.add(id);
    renderLeases();
    try {
      const r = await app.thisComputer.call('sync.handoff.leases', { keepBoth: id }, { timeout: CALL_TIMEOUT_MS });
      if (disposed) return;
      if (r && Array.isArray(r.terms)) setLeases(r.terms);
      renderLeases();
    } catch (err) {
      keptBoth.delete(id);
      renderLeases();
      reportError(err, KEEP_BOTH_TEXT);
    }
  }
  /** On the holder: Hand over / Keep here (sync.handoff.handOver {sid, give}). */
  async function handOver(l, give) {
    if (!l || typeof l.sid !== 'string' || !l.sid) return;
    try {
      await app.thisComputer.call('sync.handoff.handOver', { sid: l.sid, give: !!give }, { timeout: 60000 });
      loadLeasesSoon();
    } catch (err) { reportError(err, give ? HAND_OVER_TEXT : KEEP_HERE_TEXT); }
  }

  /* ---------------------------------------------------------------- order (wb.state) */

  function stateStore() {
    const st = wb.state;
    return folderMode() && st && st.shared === true && typeof st.get === 'function' ? st : null;
  }
  /** The terminals in the order of the state document; unknown ones after, as listed. */
  function orderTerms(list) {
    const order = termState && Array.isArray(termState.order) ? termState.order.map(String) : null;
    if (!order || !order.length) return list;
    const idx = new Map(order.map((id, i) => [id, i]));
    return list.map((t, i) => ({ t, i }))
      .sort((a, b) => (idx.has(a.t.tid) ? idx.get(a.t.tid) : 1e9 + a.i) - (idx.has(b.t.tid) ? idx.get(b.t.tid) : 1e9 + b.i))
      .map((x) => x.t);
  }
  function normState(v) {
    const o = v && typeof v === 'object' ? v : {};
    return {
      order: Array.isArray(o.order) ? o.order.filter((x) => typeof x === 'string' && x).slice(0, 2000) : [],
      active: typeof o.active === 'string' && o.active ? o.active : null,
    };
  }
  /** Write {order, active} when it changed (only with a loaded list: never an empty one by accident). */
  function saveTermState() {
    const st = stateStore();
    if (!st || !stateReady || !loaded || listError) return;
    // A shelf terminal shown (always-on), or a worktree's, leaves the folder's active terminal as it was.
    const keep = (isShelf(activeTid) || wtTerms.some((t) => t.tid === activeTid)) && termState ? termState.active : null;
    const doc = {
      order: terms.map((t) => String(t.tid)),
      active: activeTid && terms.some((t) => t.tid === activeTid) ? String(activeTid) : keep,
    };
    const j = JSON.stringify(doc);
    if (j === lastSavedState) return;
    lastSavedState = j;
    termState = doc;
    try { st.set('terminals', doc); } catch (err) { console.warn('[wb] terminals state', err && err.message); }
  }
  /** Take the state document's order and active terminal (at start, and live from other devices). */
  function adoptTermState() {
    const st = stateStore();
    if (!st) return;
    termState = normState(st.get('terminals'));
    lastSavedState = JSON.stringify(termState);
    terms = orderTerms(terms);
    // A worktree's terminal shown here stays: the document is about the folder's own.
    if (termState.active && terms.some((t) => t.tid === termState.active) && !wtTerms.some((t) => t.tid === activeTid)) activeTid = termState.active;
    render();
  }
  async function initTermState() {
    const st = stateStore();
    if (!st) return;
    try { await st.ready; } catch { /* stays local */ }
    if (disposed || !stateStore()) return;
    stateReady = true;
    adoptTermState();
    if (typeof st.onChange === 'function') {
      const off = st.onChange((keys, by) => {
        if (disposed || (by && by.self) || !Array.isArray(keys) || !keys.includes('terminals')) return;
        adoptTermState();
      });
      if (typeof off === 'function') offs.push(off);
    }
  }

  /* ---------------------------------------------------------------- views */

  function ensureView(t) {
    if (t.shelf) return ensureShelfView(t);
    let v = views.get(t.tid);
    // Mirrored (or a durable terminal of the machine) → agent PTY view; a mirrored terminal whose PTY
    // is still starting (no ptyId yet) waits; ordinary → Live view. A view of the wrong kind (or of
    // another PTY) is replaced.
    const kind = t.isMirror || t.pty ? (t.ptyId ? 'pty' : 'wait') : 'vst';
    if (v && (v.kind !== kind || (kind === 'pty' && v.ptyId !== t.ptyId))) { closeView(t.tid, v); v = null; }
    if (v) return v;
    const pane = h('div', { class: 'wbc-term-pane', hidden: true });
    main.append(pane);
    v = { pane, api: null, kind, ptyId: t.ptyId || null, state: null };
    views.set(t.tid, v);
    if (kind === 'wait') {
      pane.append(h('div', { class: 'wbc-message dim' }, 'Starting the mirrored terminal…'));
      return v;
    }
    const onState = (tone) => {
      const next = tone === 'err' || tone === 'warn' ? tone : null;
      if (next !== v.state) { v.state = next; renderTabs(); }
    };
    // Handoff: the lease banner of a terminal of this computer (empty until sync.handoff.leases says more).
    if (ao && t.pty) {
      v.leaseSlot = h('div', { class: 'banner-slot wbc-term-lease' });
      pane.append(v.leaseSlot);
    }
    try {
      if (v.kind === 'pty') {
        v.api = openTermView(ctx, {
          id: t.ptyId, title: labelOf(t),
          embed: { host: pane, onClosed: () => { if (views.get(t.tid) === v) { views.delete(t.tid); pane.remove(); } } },
          onState,
        });
        // A terminal created from this panel takes the panel's size (resizes its VS Code twin too).
        if (fitOnOpen.delete(t.tid) && v.api && v.api.fit) {
          setTimeout(() => { if (views.get(t.tid) === v && !v.pane.hidden) v.api.fit({ quiet: true }); }, 700);
        }
        if (v.leaseSlot) renderLeaseSlot(t, v);
      } else {
        v.api = openVsTermView(ctx, {
          windowId, tid: t.tid, name: t.name, hasShellIntegration: t.hasShellIntegration,
          embed: { host: pane, onClosed: () => { if (views.get(t.tid) === v) { views.delete(t.tid); pane.remove(); } } },
          onState,
        });
        setTimeout(() => { maybeMirrorTip().catch(() => {}); }, 1500);
      }
    } catch (err) {
      console.error('[wb] terminal view failed', err);
      pane.append(h('div', { class: 'wbc-message' }, `This terminal could not be shown: ${errText(err)}`));
    }
    return v;
  }

  /** A shelf terminal (always-on): its last output from this computer's engine, opened read-only. */
  function ensureShelfView(t) {
    let v = views.get(t.tid);
    if (v && v.at === t.at) return v;
    if (v) closeView(t.tid, v);
    const pane = h('div', { class: 'wbc-term-pane', hidden: true });
    main.append(pane);
    v = { pane, api: null, kind: 'shelf', ptyId: null, state: null, at: t.at };
    views.set(t.tid, v);
    const msg = h('div', { class: 'wbc-message dim' }, 'Reading its last output…');
    pane.append(msg);
    const pc = t.pc || shelfPc || { engineId: '', name: 'The PC' };
    const view = v;
    // Handoff: Enter continues it here (the xterm stays read only, so the key is caught on its pane first).
    if (handoff) pane.addEventListener('keydown', (e) => onShelfKey(t.tid, e), true);
    app.thisComputer.call('sync.shelf.get', { machineId: pc.engineId, id: t.id }, { timeout: CALL_TIMEOUT_MS }).then(async (snap) => {
      if (views.get(t.tid) !== view || disposed) return;
      const s = snap && typeof snap === 'object' ? snap : {};
      const at = Number(s.at) || t.at;
      let ro = { cols: Number(s.cols) || t.cols, rows: Number(s.rows) || t.rows, vt: typeof s.vt === 'string' ? s.vt : '', at, note: shelfBannerText(pc.name, at) };
      if (handoff) {
        try { view.carry = await carryOf(t, s); } catch { view.carry = null; }
        if (views.get(t.tid) !== view || disposed) return;
        view.hasFull = s.hasFull === true || t.hasFull === true;
        const cur = findTerm(t.tid) || t;
        ro = { ...ro, ...shelfBannerOf(cur, view) };
      }
      msg.remove();
      try {
        view.api = openTermView(ctx, {
          id: t.tid, title: handoff ? shelfTabTitle(t.name, pc.name) : t.name,
          embed: { host: pane, onClosed: () => { if (views.get(t.tid) === view) { views.delete(t.tid); pane.remove(); } } },
          readOnly: ro,
        });
      } catch (err) {
        console.error('[wb] read-only terminal view failed', err);
        pane.append(h('div', { class: 'wbc-message' }, `This terminal could not be shown: ${errText(err)}`));
      }
    }, (err) => {
      if (views.get(t.tid) !== view) return;
      msg.textContent = `The last output of this terminal could not be read: ${errText(err)}`;
    });
    return v;
  }

  function closeView(tid, v = views.get(tid)) {
    if (!v) return;
    views.delete(tid);
    try { if (v.api) v.api.close(); } catch (err) { console.error(err); }
    v.pane.remove();
  }

  function closeAll() {
    for (const [tid, v] of [...views]) closeView(tid, v);
  }

  function select(tid, { focus = false } = {}) {
    if (!findTerm(tid)) return;
    wantTid = null;
    activeTid = tid;
    if (!isShelf(tid)) keepWtShown(wtTerms.some((t) => t.tid === tid) ? tid : null);
    render();
    if (focus) focusSoon(tid);
  }
  function focusSoon(tid) {
    requestAnimationFrame(() => { try { const v = views.get(tid); if (v && v.api) v.api.focus(); } catch { /* ignore */ } });
  }
  /** This device's worktree terminal of each folder: [[folder id, tid]], the latest last. */
  function wtShownList() {
    const l = store.get(WT_SHOWN_KEY, []);
    return Array.isArray(l) ? l.filter((x) => Array.isArray(x) && typeof x[0] === 'string' && typeof x[1] === 'string') : [];
  }
  function wtShownHere() { const x = folderMode() && wtShownList().find((e) => e[0] === wb.windowId); return x ? x[1] : null; }
  function keepWtShown(tid) {
    if (!folderMode() || wtShownHere() === tid) return;
    const l = wtShownList().filter((e) => e[0] !== wb.windowId);
    if (tid) l.push([wb.windowId, String(tid)]);
    store.set(WT_SHOWN_KEY, l.slice(-50));
  }

  /* ---------------------------------------------------------------- render */

  function render() {
    if (disposed) return;
    renderTabs();
    const t = findTerm(activeTid);
    const showEmpty = !t;
    empty.hidden = !showEmpty;
    if (showEmpty) renderEmpty();
    killBtn.disabled = !t || !!t.shelf;
    for (const [tid, v] of views) {
      const on = !!t && tid === t.tid && visible;
      if (v.pane.hidden === !on) continue;
      v.pane.hidden = !on;
      try {
        if (on && v.api && v.api.onActivate) v.api.onActivate();
        if (!on && v.api && v.api.onDeactivate) v.api.onDeactivate();
      } catch (err) { console.error(err); }
    }
    if (t && visible) {
      const v = ensureView(t);
      if (v.pane.hidden) {
        v.pane.hidden = false;
        try { if (v.api && v.api.onActivate) v.api.onActivate(); } catch (err) { console.error(err); }
      }
    }
    saveTermState();
  }

  function renderTabs() {
    tree.render();
    if (activeTid && terms.some((t) => t.tid === activeTid) && tree.selectedId !== activeTid) tree.setFocus(activeTid, { reveal: true });
    renderWorktrees();
    renderOthers();
    renderShelf();
  }

  function renderWorktrees() {
    wtBox.hidden = !wtTerms.length;
    wtTree.render();
    const id = wtTerms.some((t) => t.tid === activeTid) ? `w:${activeTid}` : null;
    if (id) keepWtShown(activeTid);
    // Only when another terminal became active: the row the arrow keys are on stays.
    if (id === wtFocusId) return;
    wtFocusId = id;
    wtTree.setFocus(id, { reveal: !!id });
  }

  function renderShelf() {
    if (handoff) { shelfBox.hidden = true; renderShelfGroups(); return; }
    const show = !!shelfPc && shelf.length > 0;
    shelfBox.hidden = !show;
    if (!show) return;
    shelfLabel.textContent = `Terminals on ${shelfPc.name || 'the PC'}`;
    shelfHead.title = `${shelfPc.name || 'The PC'} is offline: the last output of its terminals of this folder (read only)`;
    shelfCount.textContent = String(shelf.length);
    shelfTree.render();
    if (isShelf(activeTid) && shelfTree.selectedId !== activeTid) shelfTree.setFocus(activeTid, { reveal: true });
  }

  function renderOthers() {
    const show = othersOn() && others.length > 0;
    othersBox.hidden = !show;
    if (!show) {
      // No rows left behind once it goes, and no stale selection ("o:<tid>") when it comes back.
      if (othersTree.size) othersTree.render();
      if (othersTree.selectedId) othersTree.setFocus(null, { reveal: false });
      return;
    }
    othersHead.setAttribute('aria-expanded', String(!othersCollapsed));
    othersChevron.classList.toggle('open', !othersCollapsed);
    othersCount.textContent = String(others.length);
    othersTree.render();
    const oid = activeTid && others.some((t) => t.tid === activeTid) ? `o:${activeTid}` : null;
    if (oid && othersTree.selectedId !== oid) othersTree.setFocus(oid, { reveal: true });
  }

  function renderEmpty() {
    const kids = [];
    if (!vsc) {
      if (!conn.online) kids.push(h('div', 'Not connected to the PC.'));
      else if (listError && !terms.length) {
        kids.push(h('div', `Could not list the terminals of this PC: ${listError}`));
        kids.push(h('button', { type: 'button', class: 'wbc-button', onClick: () => refresh() }, 'Retry'));
      } else if (!loaded || loading) kids.push(h('div', 'Loading terminals…'));
      else {
        kids.push(h('div', folderMode() ? 'No terminals in this folder yet.'
          : 'There are no terminals on this PC yet. They keep running when you close this window.'));
        kids.push(h('button', { type: 'button', class: 'wbc-button', onClick: () => createTerminal() }, cicon('add', { size: 16 }), 'New Terminal'));
      }
      if (shelfPc && shelf.length) {
        kids.push(h('div', { class: 'wbc-term-shelf-note' }, `${shelfPc.name || 'The PC'} is offline. Its terminals of this folder are listed on the right: open one to read its last output.`));
      }
      if (handoff && (shelfStatus === 'off' || shelfStatus === 'consent')) kids.push(h('div', { class: 'wbc-term-shelf-note' }, TERMINALS_OFF_TEXT));
      empty.replaceChildren(...kids);
      return;
    }
    if (!wb.windowId) kids.push(h('div', 'No VS Code window is selected.'));
    else if (!conn.online) kids.push(h('div', 'Not connected to the PC.'));
    else if (listError && !terms.length) {
      kids.push(h('div', `Could not list the terminals of this VS Code window: ${listError}`));
      kids.push(h('button', { type: 'button', class: 'wbc-button', onClick: () => refresh() }, 'Retry'));
    } else if (!loaded || loading) kids.push(h('div', 'Loading terminals…'));
    else {
      kids.push(h('div', 'There are no terminals in this VS Code window.'));
      kids.push(h('button', { type: 'button', class: 'wbc-button', onClick: () => createTerminal({ mirror: true }) }, cicon('add', { size: 16 }), 'New Terminal'));
    }
    empty.replaceChildren(...kids);
  }

  /* ---------------------------------------------------------------- actions */

  /**
   * The terminal grid that fits the panel at the desktop terminal font of this OS (Consolas 14 px,
   * Menlo 12 px on a Mac, line height 1; termview.js): sent with terminals.create so the shell starts
   * at its final size (and this device, its creator, keeps it). null while the panel has no size.
   */
  function paneSize() {
    const r = main.getBoundingClientRect();
    if (r.width < 120 || r.height < 60) return null;
    const def = termFontSize();
    const fs = clamp(Number(store.get(termFontKey(), def)) || def, 8, 28);
    const probe = h('span', {
      'aria-hidden': 'true',
      style: { position: 'absolute', left: '-9999px', top: '0', visibility: 'hidden', whiteSpace: 'pre', font: `${fs}px ${termFont()}`, lineHeight: 'normal' },
    }, 'W'.repeat(32));
    document.body.append(probe);
    const cell = probe.getBoundingClientRect();
    probe.remove();
    const cw = cell.width / 32;
    const ch = Math.floor(cell.height * (Number(VSCODE_TERM_LOOK.lineHeight) || 1));
    if (!(cw > 0) || !(ch > 0)) return null;
    // .wbc-term-pane .term-wrap has 20 px on the left; xterm keeps room for its scrollbar (~14 px).
    return { cols: clamp(Math.floor((r.width - 20 - 14) / cw), 20, 500), rows: clamp(Math.floor(r.height / ch), 4, 300) };
  }

  async function createTerminal({ mirror = true, cwd = null, profile = null, shell = null } = {}) {
    if (!vsc) { createPtyTerminal(cwd, profile, shell); return; }
    if (!wb.windowId) { notify('Choose a VS Code window first (title bar).', 'warning'); return; }
    const folders = windowFolders(wb);
    const p = { mirror };
    if (cwd) p.cwd = cwd;
    else if (folders[0]) p.cwd = folders[0];
    try {
      const r = await callT(wb, 'terminals.create', p, CREATE_TIMEOUT_MS);
      if (r && r.tid) {
        pendingSelect = r.tid;
        if (r.ptyId) fitOnOpen.add(r.tid);
        if (!visible) wb.panel.show('terminal');
        await refresh({ quiet: true });
        select(r.tid, { focus: true });
        // terminals.changed may have created the view before this answer arrived: fit it now.
        const v = views.get(r.tid);
        if (v && v.api && v.api.fit && fitOnOpen.delete(r.tid)) {
          setTimeout(() => { if (views.get(r.tid) === v && !v.pane.hidden) v.api.fit({ quiet: true }); }, 700);
        }
      }
    } catch (err) {
      reportError(err, 'Could not create a terminal');
    }
  }

  /**
   * A new durable terminal of the machine (workspace source): pty.create at the panel's size. Before
   * pty2 it is fitted to the panel afterwards; with pty2 the view owns the size from its attach.
   * profile 'claude' (pty2): the shell starts `claude` in it ("New Claude Terminal"). shell: a path from
   * pty.shells ("New Terminal: Git Bash"); none = the PC's default shell.
   */
  async function createPtyTerminal(cwd = null, profile = null, shell = null, ws = null) {
    if (!conn.online) { notify('Not connected to the PC.', 'warning'); return; }
    const v2 = pty2();
    if (profile === 'claude' && !v2) { notify('Claude terminals need the TermPocket app on the PC (its terminal host).', 'warning'); return; }
    const p = {};
    const folders = windowFolders(wb);
    if (cwd) p.cwd = cwd;
    else if (folders[0]) p.cwd = folders[0];
    if (profile === 'claude') p.profile = 'claude';
    else if (typeof shell === 'string' && shell) p.shell = shell;
    if (ws) p.ws = ws;
    if (!visible) wb.panel.show('terminal'); // shown first, so that the size below is the panel's
    const size = paneSize();
    if (size) { p.cols = size.cols; p.rows = size.rows; }
    try {
      const r = await callT(wb, 'terminals.create', p, CREATE_TIMEOUT_MS);
      if (r && r.session && typeof r.session === 'object') noteCreated(r.session.uid);
      if (r && r.tid) {
        pendingSelect = r.tid;
        if (!v2) fitOnOpen.add(r.tid);
        if (!visible) wb.panel.show('terminal');
        await refresh({ quiet: true });
        if (ws) await loadOthers(); // a worktree's terminal is listed from there
        select(r.tid, { focus: true });
        const v = views.get(r.tid);
        if (v && v.api && v.api.fit && fitOnOpen.delete(r.tid)) {
          setTimeout(() => { if (views.get(r.tid) === v && !v.pane.hidden) v.api.fit({ quiet: true }); }, 300);
        }
      }
    } catch (err) {
      reportError(err, 'Could not create a terminal');
    }
  }

  /**
   * A new terminal in another worktree of the repository. It belongs to that folder (opened on the PC
   * first when it has no folder id yet, as Source Control's Open does), so a window of it lists it too.
   */
  async function createInWorktree(w, { profile = null } = {}) {
    if (!conn.online) { notify('Not connected to the PC.', 'warning'); return; }
    let ws = typeof w.ws === 'string' && WS_ID_RE.test(w.ws) ? w.ws : null;
    try {
      if (!ws) {
        const info = await conn.request('workspace.open', { path: String(w.path) }, { timeout: CREATE_TIMEOUT_MS });
        ws = info && typeof info.ws === 'string' && WS_ID_RE.test(info.ws) ? info.ws : null;
        if (!ws) throw new Error('The PC did not open that folder.');
        w.ws = ws;
        // Opened only for its id: this window does not need that folder's events.
        conn.request('workspace.close', { ws }).catch(() => {});
      }
    } catch (err) {
      reportError(err, `Could not create a terminal in ${wtName(w)}`);
      return;
    }
    await createPtyTerminal(String(w.path), profile, null, ws);
  }

  /** "New Terminal in Worktree...": a quick pick of every other worktree. */
  async function pickWorktree() {
    const list = otherWorktrees({ list: await loadWorktrees({ force: true }) });
    if (disposed) return;
    if (!list.length) { notify('This repository has no other worktree.', 'info'); return; }
    const it = await wb.quickPick(list.map((w) => ({
      label: wtName(w), description: w.detached ? 'detached' : w.branch || '', detail: String(w.path), value: w,
    })), { placeholder: 'Select the worktree for the new terminal', title: 'New Terminal in Worktree' });
    if (it && !disposed) await createInWorktree(it.value);
  }
  function worktreeItems() {
    return otherWts().length ? [{ label: 'New Terminal in Worktree...', onSelect: () => { pickWorktree(); } }] : [];
  }
  function worktreeMenu(w, x, y) {
    contextMenu(x, y, [
      { label: 'New Terminal', onSelect: () => createInWorktree(w) },
      pty2() ? { label: 'New Claude Terminal', onSelect: () => createInWorktree(w, { profile: 'claude' }) } : null,
      ...othersItems(),
    ]);
  }

  /**
   * A live durable terminal may be running something long (Claude, a build) that the phone also
   * shows: ask first. With pty2 only when something runs in it (terminals.procs) or it is a Claude
   * terminal; before, always. A dormant or exited one is removed without asking.
   */
  async function confirmKill(t) {
    if (!t.pty || t.exited) return true;
    let programs = [];
    if (pty2()) {
      let busy = t.profile === 'claude';
      try {
        const r = await callT(wb, 'terminals.procs', { tid: t.tid }, 6000);
        busy = busy || !!(r && (r.busy || (r.claude && r.claude.running)));
        programs = r && Array.isArray(r.programs) ? r.programs.filter((x) => typeof x === 'string' && x).slice(0, 5) : [];
      } catch {
        busy = true; // cannot tell: ask
      }
      if (!busy) return true;
    }
    return confirm({
      message: `Kill the terminal “${labelOf(t)}”?`,
      detail: `The shell${programs.length ? ` and ${programs.join(', ')}` : ' and any program running in it'} end${t.inVscode ? ', also in VS Code' : ''} and on your phone.`,
      primary: 'Kill Terminal',
    });
  }

  async function killTerminal(tid) {
    const t = findTerm(tid);
    if (!t || t.shelf) return;
    if (!(await confirmKill(t))) return;
    try {
      await callT(wb, 'terminals.dispose', { tid });
      // terminals.changed follows; drop it locally right away so the panel reacts instantly.
      const idx = terms.findIndex((x) => x.tid === tid);
      terms = terms.filter((x) => x.tid !== tid);
      others = others.filter((x) => x.tid !== tid);
      wtTerms = wtTerms.filter((x) => x.tid !== tid);
      elsewhere = elsewhere.filter((x) => x.tid !== tid);
      closeView(tid);
      if (activeTid === tid) activeTid = (terms[Math.min(Math.max(idx, 0), terms.length - 1)] || {}).tid || null;
      render();
    } catch (err) {
      reportError(err, `Could not ${t.dormant ? 'remove' : 'kill'} ${labelOf(t)}`);
    }
  }

  /** Every dormant terminal Restart can bring back: this folder's, the worktrees', then the other ones (only while shown). */
  const restorableTerms = () => [...terms, ...wtTerms, ...others].filter((t) => t.pty && isRestorable(t));

  /** terminals.restore: a terminal ended by a reboot starts again (its shell, folder and Claude). */
  async function restartTerminal(tid, { quiet = false } = {}) {
    const t = findTerm(tid);
    if (!t || !t.dormant) return false;
    try {
      await callT(wb, 'terminals.restore', { tid }, CREATE_TIMEOUT_MS + 5000);
      if (!quiet) { setTimeout(() => refresh({ quiet: true }), 200); select(tid, { focus: true }); }
      return true;
    } catch (err) {
      if (!quiet) reportError(err, `Could not restart ${labelOf(t)}`);
      throw err;
    }
  }

  /** "Restart All Terminals": the dormant ones, one after the other. */
  async function restartAll() {
    if (restoringAll) return;
    const list = restorableTerms();
    if (!list.length) return;
    restoringAll = true;
    let ok = 0;
    let failed = null;
    try {
      for (const t of list) {
        if (!conn.online) break;
        try { if (await restartTerminal(t.tid, { quiet: true })) ok++; } catch (err) { failed = failed || err; }
      }
    } finally {
      restoringAll = false;
      refresh({ quiet: true });
    }
    if (failed) reportError(failed, ok ? `Restarted ${ok} of ${list.length} terminals` : 'Could not restart the terminals');
  }

  /** The "After a Restart" setting (pty2), or null when it cannot be read. */
  async function readPolicy() {
    if (!pty2()) return null;
    try {
      const r = await callT(wb, 'terminals.policy', {}, 2500);
      return r && r.restoreAfterRestart === 'ask' ? 'ask' : 'all';
    } catch (err) {
      console.warn('[wb] terminals.policy failed', err && err.message);
      return null;
    }
  }

  /** Menu items: what happens to the terminals after the PC restarts. */
  function policyItems(cur) {
    if (!cur) return [];
    const set = (v) => async () => {
      if (v === cur) return;
      try {
        await callT(wb, 'terminals.policy', { restoreAfterRestart: v });
        notify(v === 'all' ? 'After a restart, terminals start again by themselves.' : 'After a restart, terminals wait for you to restart them.', 'info');
      } catch (err) { reportError(err, 'Could not change the setting'); }
    };
    return ['sep',
      { label: 'After a Restart: Restart Terminals', checked: cur === 'all', onSelect: set('all') },
      { label: 'After a Restart: Ask First', checked: cur === 'ask', onSelect: set('ask') }];
  }

  /** Restart Terminal / Restart All Terminals for a terminal's menu. */
  function restartItems(t) {
    const items = [];
    if (t.pty && isRestorable(t)) items.push({ label: 'Restart Terminal', onSelect: () => { restartTerminal(t.tid).catch(() => {}); } });
    const n = restorableTerms().length;
    if (n > 1 || (n === 1 && !(t.pty && isRestorable(t)))) items.push({ label: `Restart All Terminals (${n})`, disabled: restoringAll, onSelect: () => restartAll() });
    return items.length ? ['sep', ...items] : [];
  }

  async function renameTerminal(t) {
    if (!t || t.shelf) return;
    const ms = mirrorSession(t);
    // Starts from the user's name, else from what the tab shows (the program's title, the shell).
    const prefill = t.pty ? (t.titleSet === true && t.userTitle ? t.userTitle : (t.name || '')) : (ms && (ms.titleSet === true || ms.programTitle) ? renamePrefill(ms) : (t.name || ''));
    // The tab shows the program's title: keeping that text still makes it the user's own name (pinned).
    const shownByProgram = ptyTitle() && !userNamed(t)
      && !!(t.pty ? t.programTitle : (ms && typeof ms.programTitle === 'string' && ms.programTitle.trim()));
    const name = await wb.quickInput({ input: true, value: prefill, prompt: 'Enter a new name for the terminal', placeholder: 'Terminal name', validate: (v) => (v.trim() ? null : 'A name is required') });
    if (typeof name !== 'string' || !name.trim() || (name.trim() === prefill && !shownByProgram)) return;
    try {
      if (t.pty) {
        await callT(wb, 'terminals.rename', { tid: t.tid, name: name.trim() });
        t.name = name.trim();
        t.userTitle = name.trim();
        t.titleSet = true;
        renderTabs();
        setTimeout(() => refresh({ quiet: true }), 200);
        return;
      }
      if (t.isMirror && t.ptyId) {
        await conn.request('pty.rename', { id: t.ptyId, title: name.trim() });
      }
      // VS Code renames its ACTIVE terminal: make this one active first.
      await callT(wb, 'terminals.show', { tid: t.tid });
      await callT(wb, 'commands.run', { command: 'workbench.action.terminal.renameWithArg', args: [{ name: name.trim() }] });
      t.name = name.trim();
      renderTabs();
      setTimeout(() => refresh({ quiet: true }), 400);
    } catch (err) {
      reportError(err, 'Could not rename the terminal');
    }
  }

  /** "Reset name" (feature ptyTitle): the host drops the user's name; pty.changed re-labels the tab. */
  async function resetName(t) {
    try {
      if (t.pty) await callT(wb, 'terminals.rename', { tid: t.tid, reset: true });
      else if (t.isMirror && t.ptyId) await conn.request('pty.rename', { id: t.ptyId, reset: true });
      setTimeout(() => refresh({ quiet: true }), 200);
    } catch (err) {
      reportError(err, 'Could not reset the name of the terminal');
    }
  }

  async function showOnPc(t) {
    try { await callT(wb, 'terminals.show', { tid: t.tid }); } catch (err) { reportError(err, 'Could not show it in VS Code'); }
  }

  function tabMenu(t, x, y, { keys = false, policy = null } = {}) {
    const v = views.get(t.tid);
    const items = [
      vsc ? { label: 'Show in VS Code', onSelect: () => showOnPc(t) } : null,
      ...restartItems(t),
      'sep',
      { label: 'Rename...', kbd: 'F2', onSelect: () => renameTerminal(t) },
      (t.pty || t.isMirror) && canResetName({ titleSet: userNamed(t) }, ptyTitle()) ? { label: 'Reset Name', onSelect: () => resetName(t) } : null,
    ];
    if (!t.isMirror && v && v.api && v.api.needsReload) {
      items.push({ label: 'Reload VS Code Window (update TermPocket)', onSelect: () => { select(t.tid); v.api.reloadWindow(); } });
    } else if (!t.isMirror && v && v.api && v.api.refresh) {
      items.push({ label: 'Reload Live View', onSelect: () => { select(t.tid); v.api.refresh(); } });
    }
    if (!t.isMirror && v && v.api && v.api.selectTab) {
      items.push({ label: v.api.tab === 'history' ? 'Show Live Output' : 'Show Command History', onSelect: () => { select(t.tid); v.api.selectTab(v.api.tab === 'history' ? 'live' : 'history'); } });
      if (v.api.zoom) {
        items.push('sep',
          { label: 'Zoom In', kbd: 'Ctrl+Wheel', onSelect: () => v.api.zoom(1) },
          { label: 'Zoom Out', onSelect: () => v.api.zoom(-1) },
          { label: 'Fit to Panel', onSelect: () => v.api.zoom(0) });
      }
    }
    if ((t.isMirror || t.pty) && v && v.api && v.api.fit) {
      items.push('sep', { label: 'Fit Terminal to This Window', onSelect: () => { select(t.tid); v.api.fit(); } });
      if (v.api.viewing) items.push({ label: 'Zoom to Fit', kbd: zoomFitKey(), onSelect: () => { select(t.tid); v.api.zoomToFit(); } });
      if (v.api.setFont) {
        items.push({ label: 'Increase Font Size', onSelect: () => v.api.setFont(v.api.fontSize + 1) },
          { label: 'Decrease Font Size', onSelect: () => v.api.setFont(v.api.fontSize - 1) });
      }
    }
    if (v && v.api) {
      // Shared with the phone and every other terminal view (rtlview.js).
      items.push('sep', { label: RTL_MENU_LABEL.replace('display', 'Display'), checked: getRtlSetting() !== 'off', onSelect: () => { toggleRtlSetting(); } });
    }
    if (keys && v && v.api && v.api.toggleKeys) {
      // Desktop: no extra-keys row by default (a physical keyboard is there); this brings it back.
      items.push('sep', { label: 'Show Extra Keys', checked: !!v.api.keysShown, onSelect: () => { v.api.toggleKeys(); } });
    }
    items.push(...policyItems(policy));
    items.push(...othersItems());
    items.push('sep', { label: t.pty && t.dormant ? 'Remove Terminal' : 'Kill Terminal', kbd: 'Delete', onSelect: () => killTerminal(t.tid) });
    contextMenu(x, y, items);
  }

  /** Move another folder's (or no folder's) terminal into this folder: terminals.assign. */
  async function moveHere(t) {
    try {
      await callT(wb, 'terminals.assign', { tid: t.tid });
      pendingSelect = t.tid;
      await refresh({ quiet: true });
      select(t.tid, { focus: true });
    } catch (err) {
      reportError(err, `Could not move ${labelOf(t)} to this folder`);
    }
  }

  function otherMenu(t, x, y, { policy = null } = {}) {
    const v = views.get(t.tid);
    const items = [
      { label: 'Open Here', onSelect: () => select(t.tid, { focus: true }) },
      { label: 'Move to this Folder', onSelect: () => moveHere(t) },
      ...(t.wt ? [
        { label: `New Terminal in ${wtName(t.wt)}`, onSelect: () => createInWorktree(t.wt) },
        'sep',
        { label: 'Rename...', kbd: 'F2', onSelect: () => renameTerminal(t) },
        canResetName({ titleSet: userNamed(t) }, ptyTitle()) ? { label: 'Reset Name', onSelect: () => resetName(t) } : null,
      ] : []),
      ...restartItems(t),
    ];
    if (v && v.api && v.api.fit) items.push('sep', { label: 'Fit Terminal to This Window', onSelect: () => { select(t.tid); v.api.fit(); } });
    if (v && v.api && v.api.viewing) items.push({ label: 'Zoom to Fit', kbd: zoomFitKey(), onSelect: () => { select(t.tid); v.api.zoomToFit(); } });
    // ⋯ on another folder's open terminal: the same shared Arabic/RTL setting as tabMenu.
    if (v && v.api) items.push('sep', { label: RTL_MENU_LABEL.replace('display', 'Display'), checked: getRtlSetting() !== 'off', onSelect: () => { toggleRtlSetting(); } });
    items.push(...policyItems(policy));
    items.push(...othersItems());
    items.push('sep', { label: t.dormant ? 'Remove Terminal' : 'Kill Terminal', kbd: 'Delete', onSelect: () => killTerminal(t.tid) });
    contextMenu(x, y, items);
  }

  /** The PC's shells (pty.shells), asked at most every SHELLS_TTL_MS; null on an older PC or an error. */
  function loadShells({ force = false } = {}) {
    if (vsc || !conn.online) return Promise.resolve(shells);
    if (!force && shellsAt && Date.now() - shellsAt < SHELLS_TTL_MS) return Promise.resolve(shells);
    if (shellsLoading) return shellsLoading;
    // A failed call is asked again next time; an older PC (no pty.shells) answers E_NOMETHOD at once.
    shellsLoading = conn.request('pty.shells', {}, { timeout: SHELLS_TIMEOUT_MS })
      .then((r) => { shells = shellChoices(r); shellsAt = Date.now(); return shells; }, () => shells)
      .finally(() => { shellsLoading = null; });
    return shellsLoading;
  }

  /** "Set Default Shell…": the shell "+" and new terminals start, stored in the PC's config.json. */
  async function selectDefaultShell() {
    const choices = await loadShells({ force: true });
    if (disposed) return;
    if (!choices || !choices.shells.length) { notify('This PC cannot list its shells. Update TermPocket on the PC.', 'warning'); return; }
    const it = await wb.quickPick(defaultShellPicks(choices), { placeholder: 'Select the default shell for new terminals', title: 'Set Default Shell' });
    if (!it || disposed) return;
    try {
      await conn.request('pty.setDefaultShell', { shell: it.value });
      shellsAt = 0;
      loadShells();
      notify(`New terminals now start ${it.label}.`, 'info');
    } catch (err) {
      reportError(err, 'Could not set the default shell');
    }
  }

  async function profileMenu(anchor, { policy = null } = {}) {
    const r = anchor.getBoundingClientRect();
    if (!vsc) {
      const n = restorableTerms().length;
      const choices = await loadShells();
      if (disposed) return;
      const shellItems = newTerminalItems(choices).map((s) => ({ label: s.label, onSelect: () => createTerminal({ shell: s.path }) }));
      contextMenu(r.left, r.bottom + 2, [
        { label: 'New Terminal', kbd: 'Ctrl+Shift+`', onSelect: () => createTerminal() },
        ...shellItems,
        pty2() ? { label: 'New Claude Terminal', onSelect: () => createTerminal({ profile: 'claude' }) } : null,
        ...worktreeItems(),
        choices ? 'sep' : null,
        choices ? { label: 'Set Default Shell...', onSelect: () => selectDefaultShell() } : null,
        n ? 'sep' : null,
        n ? { label: `Restart All Terminals (${n})`, disabled: restoringAll, onSelect: () => restartAll() } : null,
        ...policyItems(policy),
        ...othersItems(),
        'sep',
        { label: 'Refresh', onSelect: () => refresh() },
      ]);
      return;
    }
    const mirrorDefault = await getMirrorDefault(conn, app.vs, wb.windowId);
    contextMenu(r.left, r.bottom + 2, [
      // Phone-visible (mirrored) = one shell shown in VS Code and here, exactly as it is, with its
      // whole history; an ordinary VS Code terminal is only readable through shell integration.
      { label: 'New Phone-Visible Terminal', kbd: 'Ctrl+Shift+`', onSelect: () => createTerminal({ mirror: true }) },
      { label: 'New VS Code Terminal', onSelect: () => createTerminal({ mirror: false }) },
      'sep',
      {
        label: 'Make New Terminals Phone-Visible',
        checked: mirrorDefault === true,
        disabled: mirrorDefault === null,
        onSelect: () => setMirrorDefault(conn, app.vs, !mirrorDefault, wb.windowId),
      },
      'sep',
      { label: 'Refresh', onSelect: () => refresh() },
    ]);
  }

  /**
   * "…" in the panel title: the active terminal's actions, plus the extra-keys row toggle, (pty2) the
   * "After a Restart" setting and (a folder is open) Show Other Terminals on This PC.
   */
  async function moreMenu(anchor) {
    const policy = await readPolicy();
    if (disposed) return;
    const t = findTerm(activeTid);
    const r = anchor.getBoundingClientRect();
    if (t && (t.wt || others.includes(t))) otherMenu(t, r.left, r.bottom + 2, { policy });
    else if (t && !t.shelf) tabMenu(t, r.left, r.bottom + 2, { keys: true, policy });
    else profileMenu(anchor, { policy });
  }

  /** Once ever: an ordinary terminal opened here while new terminals are not phone-visible → tip. */
  let tipChecked = false;
  async function maybeMirrorTip() {
    if (!vsc || tipChecked || store.get(MIRROR_TIP_KEY, false)) return;
    tipChecked = true;
    const on = await getMirrorDefault(conn, app.vs, wb.windowId);
    if (on !== false || disposed) return; // already on, or that window can't tell (older extension)
    store.set(MIRROR_TIP_KEY, true);
    notify('Tip: make new VS Code terminals phone-visible. They then show here exactly as in VS Code — '
      + 'full-screen programs such as Claude Code included — with their whole history.', 'info', {
      source: 'TermPocket',
      actions: [
        { label: 'Not Now' },
        { label: 'Make New Terminals Phone-Visible', run: () => setMirrorDefault(conn, app.vs, true, wb.windowId) },
      ],
    });
  }

  /* ---------------------------------------------------------------- events */

  // Subscribed before terminals.changed (the workspace source derives that one from pty.changed, and
  // listeners run in subscription order): a view created for a new terminal finds its session.
  offs.push(conn.on('pty.changed', (p) => {
    if (p && Array.isArray(p.sessions)) sessions = p.sessions;
    // VS Code mode: mirrored terminals take their session's name (no terminals.changed follows).
    if (vsc && !disposed && terms.some((t) => t.isMirror)) renderTabs();
    // Handoff: Claude started or ended here (the sleep-case text of a lease banner).
    if (!disposed && leasesOn() && leases.size) renderLeases();
  }));
  offs.push(onVsc(wb, 'terminals.changed', (p) => {
    if (!p || !Array.isArray(p.terminals)) { refresh({ quiet: true }); return; }
    setTerms(p.terminals);
    loaded = true;
    listError = null;
    // Other folders' terminals only for the worktrees and while they are shown (ignored otherwise).
    noteNewPlaces(p.others);
    if (othersOn() || otherWts().length) { if (Array.isArray(p.others)) setOthers(p.others); else loadOthersSoon(); }
    render();
  }));
  offs.push(conn.on('ready', () => refresh({ quiet: true })));
  // Always-on: the window's PC (or the PC of this copy) went offline or came back.
  if (ao) {
    try { const off = ao.onChange(() => loadShelf()); if (typeof off === 'function') offs.push(off); } catch { /* ignore */ }
    offs.push(() => { if (shelfWatch) { try { shelfWatch.off(); } catch { /* ignore */ } shelfWatch = null; } });
  }
  // The PC (or its app) may have changed: its shells are asked again, ahead of the "+" dropdown.
  if (!vsc) offs.push(conn.on('ready', () => { shellsAt = 0; worktreesFails = 0; loadShells(); }));
  try {
    const off = wb.onWindowChange(() => {
      if (windowId && activeTid) lastActive.set(windowId, activeTid);
      closeAll();
      terms = [];
      others = [];
      wtTerms = [];
      elsewhere = [];
      wantTid = wtShownHere();
      wtChecked.clear();
      recheckWorktrees.cancel();
      othersSeq++; // a terminals.others of the previous window still on its way is dropped
      loadOthersSoon.cancel();
      activeTid = null;
      pendingSelect = null;
      restoreTid = (wb.windowId && lastActive.get(wb.windowId)) || null;
      loaded = false;
      listError = null;
      scopeCache = null; // handoff: the new folder's sections
      worktrees = [];
      worktreesAt = 0;
      worktreesFailedAt = 0;
      worktreesFails = 0;
      worktreesSlow = false;
      worktreesP = null;
      refresh();
      if (handoff) loadShelf();
    });
    if (typeof off === 'function') offs.push(off);
  } catch { /* shell without onWindowChange */ }
  const onResize = debounce(() => { if (visible) renderTabs(); }, 100);
  window.addEventListener('resize', onResize);

  if (ao) takeSelect(); // a Continue in a window of another computer switched here for a terminal
  wantTid = wtShownHere();
  // Typing in (or clicking) the terminal on screen: it stays.
  for (const ev of ['keydown', 'pointerdown']) main.addEventListener(ev, () => { wantTid = null; }, true);
  refresh();
  if (!vsc) loadShells();
  loadShelf();
  initTermState().catch((err) => console.warn('[wb] terminals state', err && err.message));

  const api = {
    show(o) {
      visible = true;
      hooks.onShown(true);
      render();
      if (!loaded && !loading) refresh();
      if (shelfPc || handoff) loadShelfSoon();
      if (leasesOn()) loadLeasesSoon();
      if (o && o.focus) requestAnimationFrame(() => requestAnimationFrame(() => api.focus()));
    },
    hide() {
      visible = false;
      hooks.onShown(false);
      render();
    },
    focus() {
      const v = activeTid && views.get(activeTid);
      if (v && v.api) v.api.focus();
      else tree.focus();
    },
    createTerminal,
    selectDefaultShell,
    killActive() { if (activeTid) killTerminal(activeTid); },
    /** Fit Terminal to This Window: resize the active terminal to this panel (pty.claimSize force). */
    fitActive() {
      const v = activeTid && views.get(activeTid);
      if (v && v.api && v.api.fit) v.api.fit();
      else notify('No terminal to fit.', 'info');
    },
    renameActive() { const t = findTerm(activeTid); if (t) renameTerminal(t); },
    showActiveOnPc() { const t = terms.find((x) => x.tid === activeTid); if (t && vsc) showOnPc(t); },
    next(delta = 1) {
      const all = [...terms, ...wtTerms];
      if (!all.length) return;
      const i = all.findIndex((t) => t.tid === activeTid);
      select(all[(i + delta + all.length) % all.length].tid, { focus: true });
    },
    get visible() { return visible; },
    dispose() {
      disposed = true;
      for (const off of offs) { try { off(); } catch { /* ignore */ } }
      window.removeEventListener('resize', onResize);
      loadOthersSoon.cancel && loadOthersSoon.cancel();
      recheckWorktrees.cancel && recheckWorktrees.cancel();
      loadShelfSoon.cancel && loadShelfSoon.cancel();
      loadLeasesSoon.cancel && loadLeasesSoon.cancel();
      checkAsksSoon.cancel && checkAsksSoon.cancel();
      unwatchFeatures();
      clearTimeout(leaseTimer);
      leaseTimer = 0;
      closeAll();
      tabsBar.remove();
      root.remove();
    },
  };
  return api;
}

/* ------------------------------------------------------------------ register */

export function register(wb) {
  return once(wb, 'terminal', () => registerImpl(wb));
}

function registerImpl(wb) {
  ensureCss();
  useShell(wb);
  let view = null;
  let shown = false;
  const hooks = { onShown: (on) => { shown = on; } };
  wb.panel.register({
    id: 'terminal',
    title: 'Terminal',
    order: 30,
    kb: 'ctrl+`',
    mount(container, ctx) {
      view = mountTerminal(wb, container, hooks, ctx);
      return view;
    },
  });

  const focusTerminal = () => requestAnimationFrame(() => requestAnimationFrame(() => { if (view) view.focus(); }));
  const show = () => { wb.panel.show('terminal', { focus: true }); };
  // The shell owns "Toggle Terminal" (Ctrl+`); this only fills the gap without it.
  registerCommand(wb, 'workbench.action.terminal.toggleTerminal', 'Toggle Terminal', () => {
    if (wb.panel.isVisible() && shown) { wb.panel.toggle(); return; }
    show();
    focusTerminal();
  }, { keybinding: 'ctrl+`', category: 'View', terminal: true });
  registerCommand(wb, 'workbench.action.terminal.new', 'Create New Terminal', () => {
    show();
    if (view) view.createTerminal({ mirror: true });
  }, { keybinding: 'ctrl+shift+`', category: 'Terminal', terminal: true });
  const vsc = vscodeMode(wb);
  if (vsc) {
    registerCommand(wb, 'workbench.action.terminal.newOrdinary', 'Create New Ordinary VS Code Terminal', () => {
      show();
      if (view) view.createTerminal({ mirror: false });
    }, { category: 'Terminal' });
  }
  if (!vsc) {
    // VS Code's "Terminal: Select Default Profile": the shell new terminals start (pty.setDefaultShell).
    registerCommand(wb, 'workbench.action.terminal.selectDefaultProfile', 'Select Default Profile', () => {
      show();
      if (view) view.selectDefaultShell();
    }, { category: 'Terminal' });
  }
  registerCommand(wb, 'workbench.action.terminal.focus', 'Focus Terminal', () => { show(); focusTerminal(); }, { category: 'Terminal' });
  registerCommand(wb, 'workbench.action.terminal.kill', 'Kill the Active Terminal Instance', () => { if (view) view.killActive(); }, { category: 'Terminal' });
  // Size ranks (termview.js): the other devices then scale the terminal to their windows.
  registerCommand(wb, 'workbench.action.terminal.fitToWindow', 'Fit Terminal to This Window', () => { show(); if (view) view.fitActive(); }, { category: 'Terminal' });
  registerCommand(wb, 'workbench.action.terminal.rename', 'Rename...', () => { if (view) view.renameActive(); }, { category: 'Terminal' });
  registerCommand(wb, 'workbench.action.terminal.focusNext', 'Focus Next Terminal Group', () => { if (view) { show(); view.next(1); } }, { category: 'Terminal' });
  registerCommand(wb, 'workbench.action.terminal.focusPrevious', 'Focus Previous Terminal Group', () => { if (view) { show(); view.next(-1); } }, { category: 'Terminal' });
  if (!vsc) {
    // Terminals v2: a shell that starts Claude Code (and resumes its conversation after a restart).
    registerCommand(wb, 'workbench.action.terminal.newClaude', 'Create New Claude Terminal', () => {
      show();
      if (view) view.createTerminal({ profile: 'claude' });
    }, { category: 'Terminal' });
  }
  if (vsc) registerCommand(wb, 'workbench.action.terminal.showInVsCode', 'Show Active Terminal in VS Code on the PC', () => { if (view) view.showActiveOnPc(); }, { category: 'Terminal' });
  // Explorer "Open in Integrated Terminal": a terminal started in that folder (arg {path} or a path).
  if (typeof wb.can === 'function' && wb.can('pty')) {
    registerCommand(wb, 'workbench.action.terminal.newInFolder', 'Open in Integrated Terminal', (arg) => {
      const cwd = typeof arg === 'string' ? arg : arg && typeof arg.path === 'string' ? arg.path : null;
      show();
      if (view) view.createTerminal({ mirror: true, cwd: cwd || null });
    }, { category: 'Terminal' });
  }
  return { get view() { return view; } };
}
