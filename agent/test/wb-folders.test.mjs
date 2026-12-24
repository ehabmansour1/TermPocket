// Removing a folder with its terminals (web/js/wb/folders.js endFolder, spec P3: the X of a folder
// row in the switchers) and a folder's open editors on the phone (web/js/conn.js: editor.tabs /
// editor.active of a 'ws:<ws>' window from the folder's shared state). Run in Node with fake calls:
// no agent, no DOM, nothing on the network.
import test from 'node:test';
import assert from 'node:assert/strict';

import { endFolder } from '../../web/js/wb/folders.js';
import { Conn, wsEditorTabs, wsEditorActive } from '../../web/js/conn.js';

const WS = '3f9a0c1d2e4b5a69';
const OTHER = '0123456789abcdef';

/** A fake RPC: answers from `answers[m]` (a value, or a function of the params that may throw). */
function fakeCall(answers = {}) {
  const calls = [];
  const call = (m, p, opts) => {
    calls.push({ m, p, opts });
    const a = answers[m];
    try {
      return Promise.resolve(typeof a === 'function' ? a(p) : a);
    } catch (err) {
      return Promise.reject(err);
    }
  };
  return { call, calls, methods: () => calls.map((c) => c.m) };
}

/** A fake base.js dialog that answers `choice` and records what it was asked. */
function fakeDialog(choice) {
  const asked = [];
  const dialog = async (o) => { asked.push(o); return choice; };
  return { dialog, asked };
}

const sessions = () => [
  { id: 'a', ws: WS, title: 'build', titleSet: true, busy: true },
  { id: 'b', ws: WS, shell: 'pwsh', busy: false },
  { id: 'c', ws: WS, shell: 'bash', exited: true, busy: false },  // ended already: not killed
  { id: 'd', ws: OTHER, shell: 'bash', busy: true },              // another folder's
  { id: 'e', shell: 'cmd', busy: true },                           // no folder
];

/* ---------------------------------------------------------------------- endFolder */

test('endFolder: a busy terminal → asked first; End Terminals and Remove kills, then forgets', async () => {
  const rpc = fakeCall({ 'pty.list': sessions(), 'pty.kill': true, 'workspace.forget': true });
  const d = fakeDialog(0);
  const r = await endFolder({ call: rpc.call, ws: WS, name: 'proj', dialog: d.dialog });
  assert.equal(r, true);
  assert.equal(d.asked.length, 1);
  assert.equal(d.asked[0].message, 'End 2 terminals of "proj"?');
  assert.equal(d.asked[0].detail, 'A program is still running in "build". It will be stopped.');
  assert.deepEqual(d.asked[0].buttons, ['End Terminals and Remove', 'Cancel']);
  assert.deepEqual(rpc.methods(), ['pty.list', 'pty.kill', 'pty.kill', 'workspace.forget'], 'kills, then forget');
  assert.deepEqual(rpc.calls[0].p, { ws: WS });
  assert.deepEqual(rpc.calls.filter((c) => c.m === 'pty.kill').map((c) => c.p), [{ id: 'a' }, { id: 'b' }],
    'only this folder\'s terminals that have not exited');
  assert.deepEqual(rpc.calls[3].p, { ws: WS });
});

test('endFolder: Cancel (or closing the dialog) → nothing killed, nothing forgotten', async () => {
  for (const choice of [1, -1, undefined]) {
    const rpc = fakeCall({ 'pty.list': sessions(), 'pty.kill': true, 'workspace.forget': true });
    const d = fakeDialog(choice);
    const r = await endFolder({ call: rpc.call, ws: WS, name: 'proj', dialog: d.dialog });
    assert.equal(r, false, String(choice));
    assert.equal(d.asked.length, 1);
    assert.deepEqual(rpc.methods(), ['pty.list'], 'only the list');
  }
});

test('endFolder: no busy terminal → no question; idle ones are ended and the folder forgotten', async () => {
  const rpc = fakeCall({
    'pty.list': [{ id: 'b', ws: WS, busy: false }, { id: 'd', ws: OTHER, busy: true }],
    'pty.kill': true,
    'workspace.forget': true,
  });
  const d = fakeDialog(1);
  assert.equal(await endFolder({ call: rpc.call, ws: WS, name: 'proj', dialog: d.dialog }), true);
  assert.equal(d.asked.length, 0);
  assert.deepEqual(rpc.methods(), ['pty.list', 'pty.kill', 'workspace.forget']);

  // No terminal at all: only forgotten.
  const empty = fakeCall({ 'pty.list': [], 'workspace.forget': true });
  assert.equal(await endFolder({ call: empty.call, ws: WS, name: 'proj', dialog: d.dialog }), true);
  assert.deepEqual(empty.methods(), ['pty.list', 'workspace.forget']);
});

test('endFolder: the question names several busy terminals', async () => {
  const rpc = fakeCall({
    'pty.list': [
      { id: '1', ws: WS, title: 'dev server', titleSet: true, busy: true },
      { id: '2', ws: WS, programTitle: 'claude', busy: true },
      { id: '3', ws: WS, shell: 'pwsh', busy: false },
    ],
  });
  const d = fakeDialog(1);
  await endFolder({ call: rpc.call, ws: WS, name: 'proj', dialog: d.dialog });
  assert.equal(d.asked[0].message, 'End 3 terminals of "proj"?');
  assert.equal(d.asked[0].detail, 'Programs are still running in "dev server" and "claude". They will be stopped.');

  const one = fakeCall({ 'pty.list': [{ id: '1', ws: WS, shell: 'bash', busy: true }] });
  const d1 = fakeDialog(1);
  await endFolder({ call: one.call, ws: WS, name: 'proj', dialog: d1.dialog });
  assert.equal(d1.asked[0].message, 'End 1 terminal of "proj"?');
});

test('endFolder: a terminal that is gone already is ignored; another kill error stops it', async () => {
  const gone = Object.assign(new Error('no such session'), { code: 'E_BADPARAM' });
  const rpc = fakeCall({
    'pty.list': [{ id: 'x', ws: WS, busy: false }, { id: 'y', ws: WS, busy: false }],
    'pty.kill': (p) => { if (p.id === 'x') throw gone; return true; },
    'workspace.forget': true,
  });
  assert.equal(await endFolder({ call: rpc.call, ws: WS, name: 'proj', dialog: fakeDialog(0).dialog }), true);
  assert.deepEqual(rpc.methods(), ['pty.list', 'pty.kill', 'pty.kill', 'workspace.forget']);

  const denied = fakeCall({
    'pty.list': [{ id: 'x', ws: WS, busy: false }],
    'pty.kill': () => { throw Object.assign(new Error('not allowed'), { code: 'E_DENIED' }); },
    'workspace.forget': true,
  });
  await assert.rejects(endFolder({ call: denied.call, ws: WS, name: 'proj', dialog: fakeDialog(0).dialog }), /not allowed/);
  assert.deepEqual(denied.methods(), ['pty.list', 'pty.kill'], 'not forgotten while a terminal still runs');
});

test('endFolder: a failing workspace.forget is thrown (the switcher shows it)', async () => {
  const rpc = fakeCall({
    'pty.list': [],
    'workspace.forget': () => { throw Object.assign(new Error('unknown folder'), { code: 'E_NOWS' }); },
  });
  await assert.rejects(endFolder({ call: rpc.call, ws: WS, name: 'proj', dialog: fakeDialog(0).dialog }), /unknown folder/);
});

test('endFolder: needs call and ws', async () => {
  await assert.rejects(endFolder({ ws: WS }), /call/);
  await assert.rejects(endFolder({ call: fakeCall().call, ws: '' }), /ws/);
});

/* ---------------------------------------------------------------------- conn.js: a folder's tabs */

const P1 = 'C:\\Users\\me\\proj\\src\\app.js';
const P2 = 'C:\\Users\\me\\proj\\README.md';
const HASH_A = '1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d';
const HASH_B = 'aabbccddeeff00112233445566778899aabbccdd';
const key = (p) => p.toLowerCase();

const DOC = {
  editors: {
    v: 1,
    tabs: [
      { path: P1 },
      { path: P2, preview: true },
      { path: P1, ref: '~' },
      { path: P1, ref: 'disk' },
      { path: P1, ref: 'sync:s1' },
      { path: P1, ref: 'sync:s1:merged' },
      { path: P1, ref: `range:${HASH_A}^..${HASH_A}` },
      { path: P1, ref: `range:${HASH_A}..${HASH_B}|old.js` },
      { path: P1 },                   // a repeat
      { nopath: true },               // not a tab
    ],
    active: `file:${key(P1)}`,
  },
  viewState: { [key(P1)]: { line: 42, column: 7, scrollTop: 300, at: 1 } },
};

test('conn: wsEditorTabs maps the shared editors document to the extension\'s editor.tabs', () => {
  const tabs = wsEditorTabs(DOC);
  assert.deepEqual(tabs.map((t) => t.label), [
    'app.js',
    'README.md',
    'app.js (Working Tree)',
    'app.js (On Disk ↔ Unsaved)',
    'app.js (Upload ↔ Working Tree)',
    'app.js (merge preview ↔ Working Tree)',
    'app.js (1a2b3c4^ ↔ 1a2b3c4)',
    'app.js (1a2b3c4 ↔ aabbccd)',
  ]);
  assert.deepEqual(tabs[0], { path: P1, label: 'app.js', isActive: true, isPreview: false, group: 0, line: 42, column: 7 });
  assert.deepEqual(tabs[1], { path: P2, label: 'README.md', isActive: false, isPreview: true, group: 0 }, 'no view state: no line');
  assert.equal(tabs[2].ref, '~');
  assert.equal(tabs[2].isActive, false, 'a diff of the active file is another tab');
  assert.equal(tabs.filter((t) => t.isActive).length, 1);
});

test('conn: wsEditorTabs keeps at most 40 tabs and survives a missing or odd document', () => {
  const many = { editors: { v: 1, tabs: Array.from({ length: 50 }, (_, i) => ({ path: `/p/f${i}.txt` })), active: null } };
  assert.equal(wsEditorTabs(many).length, 40);
  for (const doc of [null, undefined, {}, { editors: null }, { editors: { tabs: 'x' } }, 'nope']) {
    assert.deepEqual(wsEditorTabs(doc), []);
    assert.equal(wsEditorActive(doc), null);
  }
});

test('conn: wsEditorActive gives the active tab with its line and column', () => {
  assert.deepEqual(wsEditorActive(DOC), { path: P1, line: 42, column: 7 });
  const noView = { editors: { ...DOC.editors, active: `file:${key(P2)}` } };
  assert.deepEqual(wsEditorActive(noView), { path: P2, line: 1, column: 1 });
  const diff = { editors: { ...DOC.editors, active: `diff:disk:${key(P1)}` } };
  assert.deepEqual(wsEditorActive(diff), { path: P1, line: 1, column: 1 }, 'no view state in the document: line 1');
});

/** A Conn without a socket: request() records and answers from `answers`. */
function stubbedConn(features, answers = {}) {
  const c = Object.create(Conn.prototype);
  c.info = { features };
  c.calls = [];
  c.request = (m, p, opts) => {
    c.calls.push({ m, p, opts });
    const a = answers[m];
    return new Promise((resolve) => { setImmediate(() => resolve(typeof a === 'function' ? a(p) : a)); });
  };
  return c;
}

test('conn: editor.tabs / editor.active of a ws: window come from one state.get {ws}', async () => {
  const c = stubbedConn(['fs', 'workspace', 'state'], { 'state.get': { rev: 3, doc: DOC } });
  const [tabs, active] = await Promise.all([c.vsc(`ws:${WS}`, 'editor.tabs'), c.vsc(`ws:${WS}`, 'editor.active')]);
  assert.equal(tabs.length, 8);
  assert.deepEqual(active, { path: P1, line: 42, column: 7 });
  assert.deepEqual(c.calls.map((x) => [x.m, x.p]), [['state.get', { ws: WS }]], 'one call for both');
  // Later calls read it again (the tabs changed on the PC).
  await c.vsc(`ws:${WS}`, 'editor.tabs');
  assert.equal(c.calls.length, 2);
});

test('conn: without the shared state a ws: window has no tabs (as before)', async () => {
  const c = stubbedConn(['fs', 'workspace']);
  assert.deepEqual(await c.vsc(`ws:${WS}`, 'editor.tabs'), []);
  assert.equal(await c.vsc(`ws:${WS}`, 'editor.active'), null);
  assert.equal(c.calls.length, 0);
});
