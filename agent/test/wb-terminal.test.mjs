// The TERMINAL panel with a folder open (web/js/wb/wbterminal.js): only the folder's terminals are listed
// by default, as in VS Code; "Show Other Terminals on This PC" (a check item in the panel's menus, stored
// in termpocket.wbTermShowOthers) adds the "Other terminals on this PC" group. Covers: off by default and
// terminals.others never asked, `others` of terminals.changed ignored, the item once in each menu, On
// lists the group at once, Off drops it at once (the view of another folder's terminal shown here is
// closed without killing it, the folder's first terminal or the empty state is shown, the keyboard focus
// stays in the panel), a late answer after Off or after a window change is dropped, and a window without a
// folder (every terminal, no item).
// Run in Node: the real panel on a tiny fake DOM, a fake workbench and connection. The terminal views
// (termview.js, vsterm.js: xterm) are replaced by stubs with module hooks (module.registerHooks: Node 22.15
// and later; skipped on an older Node); nothing else is.
import nodeTest from 'node:test';
import assert from 'node:assert/strict';
import * as nodeModule from 'node:module';

const HOOKS = typeof nodeModule.registerHooks === 'function';
const test = HOOKS ? nodeTest : (name, fn) => nodeTest(name, { skip: 'needs module.registerHooks (Node 22.15 or later)' }, fn);

/* ------------------------------------------------------------------ the terminal views (stubs) */

globalThis.__termViews = [];
const STUBS = new Map([
  ['/web/js/termview.js', `
export function hasFeature(conn, feature) {
  if (conn && typeof conn.has === 'function') return conn.has(feature);
  const f = conn && conn.info && Array.isArray(conn.info.features) ? conn.info.features : null;
  return !!f && f.includes(feature);
}
export function openTermView(ctx, o) {
  const api = { id: o.id, host: o.embed && o.embed.host, closed: 0, focused: 0, close() { api.closed++; }, focus() { api.focused++; }, onActivate() {}, onDeactivate() {} };
  globalThis.__termViews.push(api);
  return api;
}
`],
  ['/web/js/vsterm.js', `
export const MIRROR_PROFILE = 'TermPocket (mirrored)';
export async function getMirrorDefault() { return null; }
export async function setMirrorDefault() {}
export function openVsTermView() { throw new Error('the Live view is not used without VS Code'); }
`],
]);
if (HOOKS) {
  nodeModule.registerHooks({
    load(url, context, nextLoad) {
      for (const [tail, source] of STUBS) if (url.endsWith(tail)) return { format: 'module', source, shortCircuit: true };
      return nextLoad(url, context);
    },
  });
}

/* ------------------------------------------------------------------ a tiny DOM */

let docRoot = null;
class FakeNode {
  constructor() { this.parentNode = null; this.childNodes = []; this.listeners = new Map(); }
  get parentElement() { return this.parentNode instanceof FakeElement ? this.parentNode : null; }
  get isConnected() { let n = this; while (n.parentNode) n = n.parentNode; return n === docRoot; }
  get textContent() { return this.childNodes.map((c) => c.textContent).join(''); }
  set textContent(v) { for (const c of this.childNodes) c.parentNode = null; this.childNodes = []; if (String(v)) this.insert(new FakeText(v)); }
  insert(n) {
    if (n.isFragment) { for (const k of [...n.childNodes]) this.insert(k); return; }
    if (n.parentNode) n.remove();
    n.parentNode = this;
    this.childNodes.push(n);
  }
  append(...nodes) { for (const n of nodes) this.insert(n instanceof FakeNode ? n : new FakeText(n)); }
  appendChild(n) { this.insert(n); return n; }
  remove() { const p = this.parentNode; if (p) { p.childNodes = p.childNodes.filter((k) => k !== this); this.parentNode = null; } }
  replaceChildren(...nodes) { for (const k of [...this.childNodes]) k.remove(); this.append(...nodes); }
  contains(n) { for (let x = n; x; x = x.parentNode) if (x === this) return true; return false; }
  addEventListener(type, fn) { if (!this.listeners.has(type)) this.listeners.set(type, new Set()); this.listeners.get(type).add(fn); }
  removeEventListener(type, fn) { const s = this.listeners.get(type); if (s) s.delete(fn); }
}
class FakeText extends FakeNode {
  constructor(s) { super(); this.data = String(s); }
  get textContent() { return this.data; }
  set textContent(v) { this.data = String(v); }
}
class FakeElement extends FakeNode {
  constructor(tag) {
    super();
    this.tagName = String(tag).toUpperCase();
    this.attributes = new Map();
    this.style = {};
    this.dataset = {};
    this.className = '';
    this.hidden = false;
    this.scrollTop = 0;
    this.clientHeight = 0;
    const self = this;
    const list = () => self.className.split(/\s+/).filter(Boolean);
    this.classList = {
      contains: (c) => list().includes(c),
      add: (...cs) => { self.className = [...new Set([...list(), ...cs])].join(' '); },
      remove: (...cs) => { self.className = list().filter((k) => !cs.includes(k)).join(' '); },
      toggle: (c, force) => {
        const on = force === undefined ? !list().includes(c) : !!force;
        if (on) self.classList.add(c); else self.classList.remove(c);
        return on;
      },
    };
  }
  get children() { return this.childNodes.filter((c) => c instanceof FakeElement); }
  setAttribute(k, v) { this.attributes.set(k, String(v)); }
  getAttribute(k) { return this.attributes.has(k) ? this.attributes.get(k) : null; }
  removeAttribute(k) { this.attributes.delete(k); }
  hasAttribute(k) { return this.attributes.has(k); }
  getBoundingClientRect() { return { left: 0, top: 0, right: 0, bottom: 0, width: 0, height: 0 }; }
  scrollIntoView() {}
  focus() {}
  /** Only compound class selectors ('.a.b'): enough for the panel's closest() calls. */
  matches(sel) { return /^(\.[\w-]+)+$/.test(sel) && sel.slice(1).split('.').every((c) => this.classList.contains(c)); }
  closest(sel) { for (let x = this; x instanceof FakeElement; x = x.parentNode) if (x.matches(sel)) return x; return null; }
  querySelectorAll(sel) { return findAll(this, (e) => e.matches(sel)); }
  querySelector(sel) { return this.querySelectorAll(sel)[0] || null; }
}
function findAll(root, pred) {
  const out = [];
  const walk = (n) => { for (const c of n.children) { if (pred(c)) out.push(c); walk(c); } };
  walk(root);
  return out;
}
/** A DOM event that bubbles from `target`. */
function fire(target, type, extra = {}) {
  let stopped = false;
  const ev = { type, target, button: 0, clientX: 0, clientY: 0, preventDefault() {}, stopPropagation() { stopped = true; }, ...extra };
  for (let n = target; n && !stopped; n = n.parentNode) {
    const fns = n.listeners.get(type);
    if (!fns) continue;
    ev.currentTarget = n;
    for (const fn of [...fns]) fn(ev);
  }
  return ev;
}

docRoot = new FakeElement('html');
const head = docRoot.appendChild(new FakeElement('head'));
const body = docRoot.appendChild(new FakeElement('body'));
globalThis.Node = FakeNode;
globalThis.Element = FakeElement;
globalThis.document = {
  documentElement: docRoot,
  head,
  body,
  activeElement: null,
  visibilityState: 'visible',
  createElement: (t) => new FakeElement(t),
  createElementNS: (ns, t) => new FakeElement(t),
  createTextNode: (s) => new FakeText(s),
  createDocumentFragment: () => { const f = new FakeElement('#fragment'); f.isFragment = true; return f; },
  querySelectorAll: (sel) => docRoot.querySelectorAll(sel),
  querySelector: (sel) => docRoot.querySelector(sel),
  addEventListener() {},
  removeEventListener() {},
};
globalThis.window = {
  innerHeight: 800,
  addEventListener() {},
  removeEventListener() {},
  matchMedia: () => ({ matches: false, addEventListener() {}, removeEventListener() {} }),
};
globalThis.requestAnimationFrame = (fn) => setTimeout(() => fn(0), 0);
globalThis.cancelAnimationFrame = (id) => clearTimeout(id);
const storage = new Map();
const fakeStorage = {
  getItem: (k) => (storage.has(k) ? storage.get(k) : null),
  setItem: (k, v) => { storage.set(k, String(v)); },
  removeItem: (k) => { storage.delete(k); },
  clear: () => { storage.clear(); },
};
Object.defineProperty(globalThis, 'localStorage', { value: fakeStorage, configurable: true, writable: true });

const { register } = HOOKS ? await import('../../web/js/wb/wbterminal.js') : {};
const { terminalOfSession } = await import('../../web/js/wb/backend.js');

/* ------------------------------------------------------------------ the workbench */

const WS = '3f9a0c1d2e4b5a69';
const OTHER = '0123456789abcdef';
const SHOW = 'Show Other Terminals on This PC';
const SHOW_KEY = 'termpocket.wbTermShowOthers';
const tick = () => new Promise((resolve) => { setImmediate(resolve); });
const settle = async () => { for (let i = 0; i < 6; i++) await tick(); };
const sleep = (ms) => new Promise((resolve) => { setTimeout(resolve, ms); });

const session = (id, title, ws, extra = {}) => ({ id, title, titleSet: true, shell: 'pwsh', cwd: 'C:\\proj', createdAt: 1, ...(ws ? { ws } : {}), ...extra });
const A = session('a', 'build', WS);
const B = session('b', 'server', WS);
const X = session('x', 'Claude Code', OTHER, { dormant: { endedAt: Date.UTC(2026, 11, 25, 9, 12), reason: 'restart', restorable: true } });
const Y = session('y', 'notes', null);
const other = (s) => ({ ...terminalOfSession(s), ws: s.ws || null, wsName: s.ws === OTHER ? 'other-app' : null });

/**
 * Mounts the panel for a folder (windowId) or without one (null). answers: wb.call results by method
 * (a value or a function of the params). Returns the handles the tests drive and read.
 */
async function mountPanel({ windowId = WS, mine = [A, B], others = [X], all = null, stored = {}, show = false, answers = {}, replies = {}, state = null } = {}) {
  storage.clear();
  for (const [k, v] of Object.entries(stored)) storage.set(`termpocket.${k}`, JSON.stringify(v)); // ui.js store
  globalThis.__termViews = [];
  const calls = [];
  const requests = [];
  const menus = [];
  const notes = [];
  const picks = [];
  const vscHandlers = new Map();
  const windowChanged = new Set();
  const conn = {
    online: true,
    info: { features: [] },
    on: () => () => {},
    request(m, p) {
      requests.push({ m, p });
      if (m === 'pty.list') return Promise.resolve(all || mine);
      if (m in replies) return Promise.resolve(replies[m]);
      return Promise.reject(Object.assign(new Error(`no ${m} here`), { code: 'E_NOMETHOD' }));
    },
  };
  const base = {
    'terminals.list': () => (all || mine).map(terminalOfSession),
    'terminals.others': () => others.map(other),
  };
  let spec = null;
  const wb = {
    windowId,
    can: (c) => c !== 'vscode',
    app: { conn, vs: null, local: true },
    call(m, p) {
      calls.push({ m, p });
      const a = m in answers ? answers[m] : base[m];
      if (a === undefined) return Promise.reject(Object.assign(new Error(`unexpected ${m}`), { code: 'E_UNSUPPORTED' }));
      try { return Promise.resolve(typeof a === 'function' ? a(p) : a); } catch (err) { return Promise.reject(err); }
    },
    onVsc(ev, fn) {
      if (!vscHandlers.has(ev)) vscHandlers.set(ev, new Set());
      vscHandlers.get(ev).add(fn);
      return () => vscHandlers.get(ev).delete(fn);
    },
    onWindowChange(fn) { windowChanged.add(fn); return () => windowChanged.delete(fn); },
    panel: { register(s) { spec = s; }, show() {}, isVisible: () => true, toggle() {} },
    commands: { has: () => false, register() {}, run() {} },
    contextMenu(at, items) { menus.push(items); return { close() {} }; },
    notify(message, o) { notes.push({ message, severity: o && o.severity }); },
    dialog: async () => 1,
    quickInput: async () => null,
    quickPick: async (items) => { picks.push(items); return items[0]; },
    ...(state ? { state } : {}),
  };
  register(wb);
  const container = document.createElement('div');
  body.append(container);
  const view = spec.mount(container, {});
  if (show) view.show();
  await settle();

  const byTitle = (title) => findAll(container, (e) => e.title === title)[0];
  const othersBox = findAll(container, (e) => e.classList.contains('wbc-term-others') && !e.classList.contains('wbc-term-shelf-box'))[0];
  const folderTree = findAll(container, (e) => e.classList.contains('wbc-term-list') && !e.classList.contains('wbc-term-others-list'))[0];
  const othersTree = othersBox.querySelector('.wbc-term-others-list');
  const rows = (tree) => tree.querySelectorAll('.wbc-row');
  const label = (row) => row.querySelector('.wbc-label').textContent;
  const P = {
    wb, view, container, calls, requests, menus, notes, picks, othersBox, folderTree, othersTree,
    views: () => globalThis.__termViews,
    called: (m) => calls.filter((c) => c.m === m).length,
    folderRows: () => rows(folderTree),
    otherRows: () => rows(othersTree),
    folderLabels: () => rows(folderTree).map(label),
    /** The worktree groups: 'name · branch (count)' for a heading, '  terminal' for a terminal under it. */
    wtBox: container.querySelector('.wbc-term-wts'),
    wtRows: () => rows(container.querySelector('.wbc-term-wts')),
    wtList: () => rows(container.querySelector('.wbc-term-wts')).map((r) => (r.classList.contains('wbc-term-wt-head')
      ? `${label(r)}${(r.querySelector('.wbc-term-desc') || { textContent: '' }).textContent} (${r.querySelector('.wbc-term-others-count').textContent})` : `  ${label(r)}`)),
    otherLabels: () => rows(othersTree).map(label),
    /** The label of the active terminal's row (folder list or other list), or null. */
    active: () => { const r = [...rows(folderTree), ...rows(P.wtBox), ...rows(othersTree)].find((x) => x.classList.contains('active-term')); return r ? label(r) : null; },
    empty: () => container.querySelector('.wbc-term-empty'),
    emitChanged(p) { for (const fn of [...(vscHandlers.get('terminals.changed') || [])]) fn(p, windowId); },
    /** The workbench switches to another folder (wb.onWindowChange). */
    switchWindow(id) { wb.windowId = id; for (const fn of [...windowChanged]) fn(id); },
    /** Opens a menu and returns its items (as the shell's context menu got them). */
    async menu(open) {
      const n = menus.length;
      open();
      await settle();
      assert.equal(menus.length, n + 1, 'a menu opened');
      return menus[n];
    },
    more() { return P.menu(() => fire(byTitle('Views and More Actions...'), 'click')); },
    chevron() { return P.menu(() => fire(byTitle('More Terminal Actions...'), 'click')); },
    rightClick(row) { return P.menu(() => fire(row, 'contextmenu', { clientX: 10, clientY: 10 })); },
    async click(row) { fire(row, 'click'); await settle(); },
  };
  return P;
}

const itemsOf = (menu, label) => menu.filter((it) => it !== 'sep' && it.label === label);
const showItem = (menu) => { const found = itemsOf(menu, SHOW); assert.equal(found.length, 1, `"${SHOW}" once in the menu`); return found[0]; };
const labels = (menu) => menu.filter((it) => it !== 'sep').map((it) => it.label);

/** Fails the test on console.error (a view that could not be shown, a handler that threw). */
function noConsoleErrors(t) {
  const errors = [];
  const orig = console.error;
  console.error = (...a) => { errors.push(a.map(String).join(' ')); };
  t.after(() => { console.error = orig; });
  return () => assert.deepEqual(errors, [], 'no console.error');
}

/* ------------------------------------------------------------------ tests */

test('folder open: only its terminals by default, terminals.others never asked, `others` of terminals.changed ignored', async (t) => {
  const clean = noConsoleErrors(t);
  const P = await mountPanel();
  t.after(() => P.view.dispose());
  assert.deepEqual(P.folderLabels(), ['build', 'server']);
  assert.equal(P.called('terminals.list'), 1);
  assert.equal(P.called('terminals.others'), 0, 'no terminals.others round trip');
  assert.deepEqual(P.requests.filter((r) => r.m === 'pty.list').map((r) => r.p), [{ ws: WS }], 'pty.list of this folder only');
  assert.equal(P.othersBox.hidden, true, 'no "Other terminals on this PC" group');
  assert.equal(P.active(), 'build');

  P.emitChanged({ terminals: [A, B].map(terminalOfSession), others: [X, Y].map(other) });
  await settle();
  assert.equal(P.othersBox.hidden, true, 'the others of terminals.changed are ignored');
  assert.deepEqual(P.otherRows(), []);
  P.emitChanged({ terminals: [A, B].map(terminalOfSession) }); // without others: not asked for either
  await sleep(320);
  assert.equal(P.called('terminals.others'), 0);

  // The item, unchecked, once in each menu: "…" (the active terminal's), "∨" (next to Refresh), a tab's.
  assert.equal(showItem(await P.more()).checked, false);
  const chevron = await P.chevron();
  assert.equal(showItem(chevron).checked, false);
  const names = labels(chevron);
  assert.equal(names[names.indexOf(SHOW) + 1], 'Refresh', 'just above Refresh');
  assert.equal(itemsOf(chevron, 'Restart All Terminals (1)').length, 0, 'another folder\'s dormant terminal is not restarted from here');
  assert.equal(showItem(await P.rightClick(P.folderRows()[1])).checked, false);
  assert.equal(storage.has(SHOW_KEY), false);
  clean();
});

test('Show Other Terminals on This PC: On lists the group at once, keeps the choice, follows terminals.changed', async (t) => {
  const clean = noConsoleErrors(t);
  const P = await mountPanel();
  t.after(() => P.view.dispose());
  showItem(await P.more()).onSelect();
  await settle();
  assert.equal(P.called('terminals.others'), 1, 'asked at once');
  assert.equal(P.othersBox.hidden, false);
  assert.deepEqual(P.otherLabels(), ['Claude Code']);
  assert.match(P.otherRows()[0].textContent, /— other-app/);
  assert.equal(P.othersBox.querySelector('.wbc-term-others-count').textContent, '1');
  assert.equal(storage.get(SHOW_KEY), 'true');
  assert.equal(showItem(await P.chevron()).checked, true);
  assert.equal(itemsOf(P.menus.at(-1), 'Restart All Terminals (1)').length, 1, 'Restart All covers the others while shown');

  P.emitChanged({ terminals: [A, B].map(terminalOfSession), others: [X, Y].map(other) });
  await settle();
  assert.deepEqual(P.otherLabels(), ['Claude Code', 'notes']);
  assert.equal(P.othersBox.querySelector('.wbc-term-others-count').textContent, '2');
  // The other list's own menu offers it too (to hide the group again).
  const om = await P.rightClick(P.otherRows()[0]);
  assert.ok(labels(om).includes('Move to this Folder'));
  assert.equal(showItem(om).checked, true);

  // Kept: the next panel lists the group from the start; the group's collapse key still applies.
  const Q = await mountPanel({ stored: { wbTermShowOthers: true, wbTermOthersCollapsed: true } });
  t.after(() => Q.view.dispose());
  assert.equal(Q.called('terminals.others'), 1);
  assert.equal(Q.othersBox.hidden, false, 'the header is there');
  assert.deepEqual(Q.otherRows(), [], 'collapsed');
  clean();
});

test('Show Other Terminals on This PC: Off drops the group at once; an other terminal shown here is detached, not killed', async (t) => {
  const clean = noConsoleErrors(t);
  const P = await mountPanel({ stored: { wbTermShowOthers: true }, show: true });
  t.after(() => P.view.dispose());
  await P.click(P.folderRows()[1]);
  assert.equal(P.active(), 'server');
  await P.click(P.otherRows()[0]);
  assert.equal(P.active(), 'Claude Code', 'attached here without moving it');
  const [va, vb, vx] = P.views();
  assert.deepEqual([va.id, vb.id, vx.id], ['a', 'b', 'x']);
  assert.equal(vx.host.hidden, false);

  const menu = await P.more(); // the active terminal is another folder's: its menu
  assert.ok(labels(menu).includes('Move to this Folder'));
  const item = showItem(menu);
  assert.equal(item.checked, true);
  item.onSelect();
  await settle();
  assert.equal(P.othersBox.hidden, true, 'gone at once');
  assert.deepEqual(P.otherRows(), []);
  assert.equal(vx.closed, 1, 'its view is closed');
  assert.equal(vx.host.parentNode, null, 'no pane left behind');
  assert.equal(P.called('terminals.dispose'), 0, 'not killed');
  assert.equal(P.requests.filter((r) => r.m === 'pty.kill').length, 0);
  assert.equal(P.active(), 'build', 'the folder\'s first terminal');
  assert.equal(va.closed, 0);
  assert.equal(va.host.hidden, false, 'shown');
  assert.equal(vb.host.hidden, true);
  assert.equal(P.empty().hidden, true);
  assert.equal(storage.get(SHOW_KEY), 'false');
  assert.deepEqual(P.notes.filter((n) => n.severity === 'error'), []);

  const before = P.called('terminals.others');
  P.emitChanged({ terminals: [A, B].map(terminalOfSession), others: [X].map(other) });
  await sleep(320);
  assert.equal(P.othersBox.hidden, true);
  assert.equal(P.called('terminals.others'), before, 'not asked once off');
  assert.equal(showItem(await P.more()).checked, false);
  clean();
});

test('Show Other Terminals on This PC: Off with no terminal in the folder shows the empty state', async (t) => {
  const clean = noConsoleErrors(t);
  const P = await mountPanel({ mine: [], stored: { wbTermShowOthers: true }, show: true });
  t.after(() => P.view.dispose());
  assert.equal(P.empty().hidden, false);
  await P.click(P.otherRows()[0]);
  assert.equal(P.active(), 'Claude Code');
  assert.equal(P.empty().hidden, true);
  const [vx] = P.views();
  showItem(await P.more()).onSelect();
  await settle();
  assert.equal(vx.closed, 1);
  assert.equal(P.active(), null);
  assert.equal(P.empty().hidden, false);
  assert.match(P.empty().textContent, /No terminals in this folder yet\./);
  assert.equal(P.called('terminals.dispose'), 0);
  // "…" without an active terminal: the panel's own menu, with the item.
  const menu = await P.more();
  assert.ok(labels(menu).includes('Refresh'));
  assert.equal(showItem(menu).checked, false);
  clean();
});

test('Show Other Terminals on This PC: an answer that arrives after Off is dropped', async (t) => {
  let answer = null;
  const P = await mountPanel({ answers: { 'terminals.others': () => new Promise((resolve) => { answer = resolve; }) } });
  t.after(() => P.view.dispose());
  showItem(await P.more()).onSelect();
  await settle();
  assert.equal(typeof answer, 'function', 'asked');
  showItem(await P.more()).onSelect(); // Off before the answer
  answer([X].map(other));
  await settle();
  assert.equal(P.othersBox.hidden, true);
  assert.deepEqual(P.otherRows(), []);
});

test('Show Other Terminals on This PC: Off keeps the keyboard focus in the panel', async (t) => {
  const clean = noConsoleErrors(t);
  const P = await mountPanel({ stored: { wbTermShowOthers: true }, show: true });
  t.after(() => { document.activeElement = null; P.view.dispose(); });
  let listFocused = 0;
  P.folderTree.focus = () => { listFocused++; };

  // Typing in another folder's terminal, then "…" (it keeps the focus) › Off: the folder's terminal takes it.
  await P.click(P.otherRows()[0]);
  const [va, vx] = P.views();
  assert.deepEqual([va.id, vx.id], ['a', 'x']);
  document.activeElement = vx.host;
  showItem(await P.more()).onSelect();
  await sleep(20);
  assert.equal(vx.closed, 1);
  assert.equal(P.active(), 'build');
  assert.equal(va.focused, 1, 'the terminal shown instead has the focus');
  assert.equal(listFocused, 0);

  // In the group's list (its context menu gives the focus back first): the folder's list takes it.
  showItem(await P.more()).onSelect();
  await settle();
  assert.equal(P.othersBox.hidden, false);
  document.activeElement = P.othersTree;
  showItem(await P.rightClick(P.otherRows()[0])).onSelect();
  await sleep(20);
  assert.equal(P.othersBox.hidden, true);
  assert.equal(listFocused, 1, 'the folder\'s list has the focus');
  assert.equal(va.focused, 1);
  clean();
});

test('a terminals.others of the previous folder that arrives after a window change is dropped', async (t) => {
  const clean = noConsoleErrors(t);
  const pending = [];
  const later = () => new Promise((resolve) => { pending.push(resolve); });
  let lists = 0;
  const P = await mountPanel({
    stored: { wbTermShowOthers: true },
    answers: {
      'terminals.list': () => (++lists === 1 ? [A, B].map(terminalOfSession) : later()),
      'terminals.others': later,
    },
  });
  t.after(() => P.view.dispose());
  assert.equal(pending.length, 1, 'the first folder asked for its other terminals');
  P.switchWindow(OTHER);
  await settle();
  assert.equal(pending.length, 2, 'the new folder asked for its terminals');
  pending[0]([X, Y].map(other)); // the first folder's answer, late
  await settle();
  assert.equal(P.othersBox.hidden, true, 'not listed in the new folder');
  assert.deepEqual(P.otherRows(), []);

  pending[1]([X].map(terminalOfSession));
  await settle();
  assert.deepEqual(P.folderLabels(), ['Claude Code']);
  assert.equal(pending.length, 3, 'then its own other terminals');
  pending[2]([A, Y].map(other));
  await settle();
  assert.deepEqual(P.otherLabels(), ['build', 'notes']);
  clean();
});

test('no folder: every terminal of the PC, no Show Other Terminals item, never terminals.others', async (t) => {
  const P = await mountPanel({ windowId: null, all: [A, X, Y], stored: { wbTermShowOthers: true } });
  t.after(() => P.view.dispose());
  assert.deepEqual(P.folderLabels(), ['build', 'Claude Code', 'notes']);
  assert.deepEqual(P.requests.filter((r) => r.m === 'pty.list').map((r) => r.p), [undefined]);
  assert.equal(P.othersBox.hidden, true);
  assert.equal(itemsOf(await P.more(), SHOW).length, 0);
  assert.equal(itemsOf(await P.chevron(), SHOW).length, 0);
  P.emitChanged({ terminals: [A, X].map(terminalOfSession) });
  await sleep(320);
  assert.deepEqual(P.folderLabels(), ['build', 'Claude Code']);
  assert.equal(P.called('terminals.others'), 0);
});

/* ------------------------------------------------------------------ the repository's other worktrees */

const WT = 'aaaaaaaaaaaaaaaa';
const MAIN_WS = 'bbbbbbbbbbbbbbbb';
const wtEntry = (path, branch, extra = {}) => ({ path, name: path.split('\\').pop(), branch, head: '1', detached: false, locked: false, prunable: false, main: false, current: false, ...extra });
const WORKTREES = {
  repo: { top: 'C:\\proj', main: 'C:\\app' },
  list: [
    wtEntry('C:\\app', 'main', { main: true, ws: MAIN_WS }),
    wtEntry('C:\\proj', 'dev', { current: true, ws: WS }),
    wtEntry('C:\\app-fix', 'fix-login', { ws: WT }),
    wtEntry('C:\\app\\.claude\\worktrees\\x', 'claude-x'),
    wtEntry('C:\\app-gone', 'gone', { prunable: true }),
  ],
};
const M = session('m', 'main shell', MAIN_WS, { cwd: 'C:\\app' });
const F = session('f', 'fix tests', WT, { cwd: 'C:\\app-fix' });
const C = session('c', 'Claude', null, { cwd: 'C:\\app', cwdNow: 'C:\\app\\.claude\\worktrees\\x\\src' });
const otherAt = (s) => ({ ...other(s), cwdNow: s.cwdNow || null });
const wtPanel = (o = {}) => mountPanel({
  others: [F, C, M, X, Y], show: true, ...o,
  answers: { 'git.worktrees': WORKTREES, 'terminals.others': () => (o.others || [F, C, M, X, Y]).map(otherAt), ...(o.answers || {}) },
});

test('worktrees: the terminals of every other worktree are listed by worktree, the rest stays away', async (t) => {
  const clean = noConsoleErrors(t);
  const P = await wtPanel();
  t.after(() => P.view.dispose());
  assert.deepEqual(P.folderLabels(), ['build', 'server']);
  assert.equal(P.wtBox.hidden, false);
  assert.deepEqual(P.wtList(), ['app · main (1)', '  main shell', 'app-fix · fix-login (1)', '  fix tests', 'x · claude-x (1)', '  Claude'],
    'by folder id, by the folder Claude is in now (the innermost worktree); the main folder first');
  assert.equal(P.othersBox.hidden, true, 'other folders only with Show Other Terminals');
  assert.deepEqual(P.calls.find((c) => c.m === 'git.worktrees').p, { counts: false });
  assert.equal(P.active(), 'build');

  // One opens here without moving, next goes through them, and another folder's group has the rest.
  await P.click(P.wtRows()[3]);
  assert.equal(P.active(), 'fix tests');
  assert.equal(P.views().at(-1).id, 'f');
  assert.equal(P.called('terminals.assign'), 0);
  P.view.next(1);
  assert.equal(P.active(), 'Claude');
  showItem(await P.more()).onSelect();
  await settle();
  assert.deepEqual(P.otherLabels(), ['Claude Code', 'notes']);
  assert.equal(P.wtList().length, 6);
  showItem(await P.more()).onSelect();
  await settle();
  assert.deepEqual([P.othersBox.hidden, P.wtList().length, P.active()], [true, 6, 'Claude'], 'Off leaves the worktrees');
  clean();
});

test('worktrees: a group folds and stays folded; terminals.changed is followed; a kill takes the row away', async (t) => {
  const clean = noConsoleErrors(t);
  const P = await wtPanel({ answers: { 'terminals.dispose': true } });
  t.after(() => P.view.dispose());
  await P.click(P.wtRows()[0]);
  assert.deepEqual(P.wtList().slice(0, 2), ['app · main (1)', 'app-fix · fix-login (1)']);
  assert.deepEqual(JSON.parse(storage.get('termpocket.wbTermWtCollapsed')), ['C:\\app']);
  const F2 = session('f2', 'server 2', WT);
  P.emitChanged({ terminals: [A, B].map(terminalOfSession), others: [F, F2, X].map(otherAt) });
  assert.deepEqual(P.wtList(), ['app-fix · fix-login (2)', '  fix tests', '  server 2']);
  P.wb.dialog = async () => 0; // Kill Terminal
  fire(P.wtRows()[1].querySelector('.wbc-action'), 'click');
  await settle();
  assert.deepEqual(P.calls.find((c) => c.m === 'terminals.dispose').p, { tid: 'f' });
  assert.deepEqual(P.wtList(), ['app-fix · fix-login (1)', '  server 2']);
  P.emitChanged({ terminals: [A, B].map(terminalOfSession), others: [otherAt(X)] });
  assert.equal(P.wtBox.hidden, true);
  clean();
});

test('worktrees: a new terminal in a worktree belongs to its folder (opened on the PC when it has no id)', async (t) => {
  const clean = noConsoleErrors(t);
  const NEW = session('n', 'new one', 'cccccccccccccccc', { cwd: 'C:\\app\\.claude\\worktrees\\x' });
  let made = false;
  const P = await wtPanel({
    replies: { 'workspace.open': { ws: 'cccccccccccccccc' }, 'workspace.close': true },
    answers: {
      'terminals.create': () => { made = true; return { tid: 'n', ptyId: 'n', session: NEW }; },
      'terminals.others': () => (made ? [F, C, M, NEW] : [F, C, M]).map(otherAt),
    },
  });
  t.after(() => P.view.dispose());
  const head = P.wtRows().find((r) => /^x/.test(r.querySelector('.wbc-label').textContent));
  fire(head.querySelector('.wbc-action'), 'click');
  await settle(); await settle();
  assert.deepEqual(P.requests.filter((r) => r.m.startsWith('workspace.')), [
    { m: 'workspace.open', p: { path: 'C:\\app\\.claude\\worktrees\\x' } }, { m: 'workspace.close', p: { ws: 'cccccccccccccccc' } }]);
  const p = P.calls.find((c) => c.m === 'terminals.create').p;
  assert.deepEqual([p.cwd, p.ws], ['C:\\app\\.claude\\worktrees\\x', 'cccccccccccccccc']);
  assert.equal(P.active(), 'new one');
  // A known folder is not opened again, and the menu's pick lists every worktree that is there.
  const item = itemsOf(await P.chevron(), 'New Terminal in Worktree...')[0];
  item.onSelect();
  await settle(); await settle();
  assert.deepEqual(P.picks[0].map((i) => i.label), ['app', 'app-fix', 'x']);
  assert.equal(P.requests.filter((r) => r.m === 'workspace.open').length, 1);
  assert.equal(P.calls.filter((c) => c.m === 'terminals.create')[1].p.ws, MAIN_WS);
  clean();
});

test('worktrees: a worktree made later is found when a terminal shows up in it', async (t) => {
  const clean = noConsoleErrors(t);
  let list = WORKTREES.list.slice(0, 2);
  const P = await wtPanel({ others: [], answers: { 'git.worktrees': () => ({ ...WORKTREES, list }) } });
  t.after(() => P.view.dispose());
  assert.equal(P.wtBox.hidden, true);
  list = WORKTREES.list;
  P.emitChanged({ terminals: [A, B].map(terminalOfSession), others: [otherAt(F)] });
  await sleep(1700);
  await settle();
  assert.equal(P.called('git.worktrees'), 2);
  P.emitChanged({ terminals: [A, B].map(terminalOfSession), others: [otherAt(F)] });
  assert.deepEqual(P.wtList(), ['app-fix · fix-login (1)', '  fix tests']);
  clean();
});

/** A folder state document like wb.state's: sets is what this panel wrote, remote(doc) another device's change. */
function sharedDoc(doc) {
  const changed = new Set();
  const d = {
    sets: [],
    remote: (v) => { doc = v; for (const fn of changed) fn(['terminals'], { self: false }); },
    state: {
      shared: true, ready: Promise.resolve(), get: () => doc,
      set: (k, v) => { d.sets.push(v); doc = v; },
      onChange: (fn) => { changed.add(fn); return () => changed.delete(fn); },
    },
  };
  return d;
}

test('worktrees: this device keeps which worktree terminal is shown; the shared document never has it', async (t) => {
  const clean = noConsoleErrors(t);
  const D = sharedDoc({ order: ['a', 'b'], active: 'b' });
  const P = await wtPanel({ state: D.state, stored: { wbTermWtShown: [[WS, 'f']] } });
  t.after(() => P.view.dispose());
  assert.equal(P.active(), 'fix tests', 'shown again after a reload');
  assert.deepEqual(D.sets, [], 'nothing written for it');
  await P.click(P.folderRows()[0]);
  assert.deepEqual(D.sets, [{ order: ['a', 'b'], active: 'a' }]);
  assert.deepEqual(JSON.parse(storage.get('termpocket.wbTermWtShown')), []);
  await P.click(P.wtRows()[1]);
  assert.equal(D.sets.length, 1, 'a worktree terminal changes nothing in the document');
  assert.deepEqual(JSON.parse(storage.get('termpocket.wbTermWtShown')), [[WS, 'm']]);
  // Another device (of any version) writes the folder's order and terminal: this one stays where it is.
  D.remote({ order: ['b', 'a'], active: 'b' });
  assert.equal(P.active(), 'main shell');
  assert.deepEqual(P.folderLabels(), ['server', 'build']);
  assert.equal(D.sets.length, 1);
  clean();
});

test('worktrees: a saved worktree terminal does not take the panel from somebody who types', async (t) => {
  const D = sharedDoc({ order: ['a', 'b'], active: 'a' });
  let answer;
  const P = await wtPanel({ state: D.state, stored: { wbTermWtShown: [[WS, 'f']] }, answers: { 'git.worktrees': () => new Promise((r) => { answer = r; }) } });
  t.after(() => P.view.dispose());
  assert.equal(P.active(), 'build');
  fire(P.container.querySelector('.wbc-term-main'), 'keydown');
  answer(WORKTREES);
  await settle(); await settle();
  assert.equal(P.wtList().length, 6);
  assert.equal(P.active(), 'build');
});

test('worktrees: no answer from the PC keeps the groups; asked again on Refresh', async (t) => {
  let fail = false;
  const P = await wtPanel({ answers: { 'git.worktrees': () => { if (fail) throw new Error('Connection to the PC was lost'); return WORKTREES; } } });
  t.after(() => P.view.dispose());
  await P.click(P.wtRows()[3]);
  fail = true;
  const NEW = session('n', 'n', 'dddddddddddddddd', { cwd: 'C:\\app\\.claude\\worktrees\\n' });
  const change = () => P.emitChanged({ terminals: [A, B].map(terminalOfSession), others: [F, C, M, NEW].map(otherAt) });
  change();
  await sleep(1700);
  await settle();
  assert.equal(P.called('git.worktrees'), 2, 'a new worktree inside the main folder is asked for');
  assert.deepEqual([P.active(), P.wtList().filter((x) => x[0] !== ' ').length], ['fix tests', 3]);
  change();
  await sleep(1700);
  assert.equal(P.called('git.worktrees'), 2, 'not again at once');
  fail = false;
  itemsOf(await P.chevron(), 'Refresh')[0].onSelect();
  await settle(); await settle();
  assert.equal(P.called('git.worktrees'), 3);
  assert.equal(P.active(), 'fix tests');
});

test('worktrees: busy terminals do not hold back the next try after a failure; the tries get rarer', async (t) => {
  let fail = true;
  const P = await wtPanel({ answers: { 'git.worktrees': () => { if (fail) throw new Error('timeout'); return WORKTREES; } } });
  t.after(() => P.view.dispose());
  assert.deepEqual([P.called('git.worktrees'), P.wtList().length], [1, 0]);
  const real = Date.now;
  let ahead = 0;
  Date.now = () => real() + ahead;
  t.after(() => { Date.now = real; });
  const change = async () => { P.emitChanged({ terminals: [A, B].map(terminalOfSession), others: [F, C, M].map(otherAt) }); await settle(); };
  ahead = 31000; await change(); await change();
  assert.equal(P.called('git.worktrees'), 2);
  ahead = 65000; await change();
  assert.equal(P.called('git.worktrees'), 2, 'the second wait is 2 minutes');
  fail = false;
  ahead = 155000; await change(); await settle();
  assert.equal(P.called('git.worktrees'), 3);
  assert.equal(P.wtList().length, 6);
});

test('worktrees: a shell that went from the main folder to a new worktree beside it, with a shorter path', async (t) => {
  const P = await wtPanel({ others: [M] });
  t.after(() => P.view.dispose());
  const moved = { ...otherAt(C), ws: null, cwd: 'C:\\app', cwdNow: 'C:\\fx' };
  P.emitChanged({ terminals: [A, B].map(terminalOfSession), others: [otherAt(M), moved] });
  await sleep(1700);
  assert.equal(P.called('git.worktrees'), 2);
});

test('worktrees: the terminal in use stays when its shell leaves the worktree', async (t) => {
  const P = await wtPanel();
  t.after(() => P.view.dispose());
  await P.click(P.wtRows()[5]);
  assert.equal(P.active(), 'Claude');
  const away = { ...otherAt(C), cwdNow: 'C:\\Users\\me', cwd: 'C:\\Users\\me' };
  P.emitChanged({ terminals: [A, B].map(terminalOfSession), others: [otherAt(F), away] });
  assert.equal(P.active(), 'Claude');
  assert.deepEqual(P.wtList().slice(-2), ['x · claude-x (1)', '  Claude']);
  await P.click(P.folderRows()[0]);
  P.emitChanged({ terminals: [A, B].map(terminalOfSession), others: [otherAt(F), away] });
  assert.deepEqual(P.wtList(), ['app-fix · fix-login (1)', '  fix tests']);
});

test('worktrees: an older PC that counts changes all the same is not asked for every new folder', async (t) => {
  const P = await wtPanel({ answers: { 'git.worktrees': { ...WORKTREES, list: WORKTREES.list.map((w) => ({ ...w, changes: 0, ahead: 0 })) } } });
  t.after(() => P.view.dispose());
  P.emitChanged({ terminals: [A, B].map(terminalOfSession), others: [F, { ...X, cwdNow: 'D:\\d1' }].map(otherAt) });
  await sleep(1700);
  assert.equal(P.called('git.worktrees'), 1);
});

test('worktrees: not a repository, or an older PC: nothing changes', async (t) => {
  const P = await mountPanel({ show: true, stored: {} });
  t.after(() => P.view.dispose());
  assert.equal(P.wtBox.hidden, true);
  assert.equal(P.called('terminals.others'), 0);
  assert.equal(itemsOf(await P.chevron(), 'New Terminal in Worktree...').length, 0);
});
