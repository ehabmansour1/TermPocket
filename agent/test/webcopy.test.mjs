// Always-on step 3 on the desktop: Welcome › "Server copy for the website" (web/js/wb/webcopy.js),
// run in Node: the status lines of sync.web.get, the budget, the website's waiting changes, the
// browser rows of syncnet.webList, the saved computers the switch is set on, the texts welcome.js
// shows (rotate dialog, "<name> can now open the server copy."), and the switch itself against fake
// sync.web.* / syncnet.web* answers and a fake bridge.pcCall (an older TermPocket, a computer that
// cannot be reached, the question before turning off while changes wait). No DOM, no engine,
// nothing on the network.
import test from 'node:test';
import assert from 'node:assert/strict';

// ui.js listens for popstate at load (as in onewindow.test.mjs).
globalThis.window = globalThis.window || { addEventListener() {}, removeEventListener() {} };

const {
  WEB_FEATURE, STATE_TEXT, REMOVED_TEXT, SWITCH_TEXT, TITLE_TEXT, WARN_TEXT,
  webStatusText, budgetText, mbText, browserRowText, browserRowParts, pendingText, waitingFiles, whyText,
  unreadableText, appliedNotes, peersToSet, offPendingText, rotatePendingText, enrolledText, isBrowserDevice,
  joinNames, switchNote, retryNote, setPeer, applySwitch, retryPeers, loadWeb, webPending, removeWebBrowser, hasFeature,
} = await import('../../web/js/wb/webcopy.js');

const MB = 1048576;
const KID = 'bdf301efdecf499b';
const HOUR = 3600 * 1000;

/** A fake conn: answers[m] is a value, a function (p) → value, or an Error (rejected). */
function fakeConn(answers = {}, features = [WEB_FEATURE]) {
  const calls = [];
  return {
    calls,
    info: { features },
    on() { return () => {}; },
    async request(m, p, o) {
      calls.push({ m, p, timeout: o && o.timeout });
      const a = answers[m];
      if (a instanceof Error) throw a;
      if (typeof a === 'function') return a(p);
      if (a === undefined) throw Object.assign(new Error(`unknown method: ${m}`), { code: 'E_NOMETHOD' });
      return a;
    },
  };
}
const coded = (msg, code) => Object.assign(new Error(msg), code ? { code } : {});
/** A fake bridge: peers[id] = what sync.web.set answers on that PC (value or Error). */
function fakeBridge(machines, peers = {}) {
  const calls = [];
  return {
    calls,
    machinesList: async () => machines,
    async pcCall(id, fn) {
      return fn(async (m, p, o) => {
        calls.push({ id, m, p, timeout: o && o.timeout });
        const a = peers[id];
        if (a instanceof Error) throw a;
        return a;
      });
    },
  };
}
function memPending() {
  const map = new Map();
  return { map, get: (id) => map.get(id) || null, set: (id, on, at) => map.set(id, { on, at }), del: (id) => map.delete(id) };
}

test('webcopy: texts of the card', () => {
  assert.equal(TITLE_TEXT, 'Server copy for the website');
  assert.equal(SWITCH_TEXT, 'Let the website edit my projects when my computers are off');
  assert.equal(REMOVED_TEXT, 'It still knows your sync code. To lock it out for good, rotate the sync key.');
  // D9 (2.4): who serves the website's page
  assert.equal(WARN_TEXT, 'The website copy is served by your server. Anyone who controls your server can change that page and read what you open there. On a shared host, keep this off.');
  assert.equal(enrolledText('Chrome on LAPTOP'), 'Chrome on LAPTOP can now open the server copy.');
  assert.equal(enrolledText('  \u0007'), 'A browser can now open the server copy.');
  assert.equal(offPendingText(3), 'The website has 3 changes waiting for this computer. Turn this off anyway?');
  assert.equal(offPendingText(1), 'The website has 1 change waiting for this computer. Turn this off anyway?');
  assert.equal(rotatePendingText(3), 'The website has 3 changes that no computer has applied yet. They are saved on this computer as copies first.');
  assert.equal(rotatePendingText(0), '');
  assert.equal(rotatePendingText('x'), '');
  assert.equal(joinNames(['A']), 'A');
  assert.equal(joinNames(['A', 'B', 'C']), 'A, B and C');
  assert.equal(joinNames([]), '');
});

test('webcopy: budgetText and sizes', () => {
  assert.equal(budgetText({ limit: 64 * MB, used: 42 * MB, files: 900 }), 'Uses 42 MB of 64 MB on your server');
  assert.equal(budgetText({ used: 42 * MB }), 'Uses 42 MB on your server');
  assert.equal(budgetText({ limit: 64 * MB, used: 0 }), 'Uses 0 MB of 64 MB on your server');
  assert.equal(budgetText({ limit: 64 * MB, used: 1000 }), 'Uses less than 1 MB of 64 MB on your server');
  assert.equal(budgetText({ limit: 64 * MB }), '');
  assert.equal(budgetText(null), '');
  assert.equal(budgetText({ used: -1 }), '');
  assert.equal(mbText(1.5 * 1024 * MB), '1.5 GB');
  assert.equal(mbText(12 * 1024 * MB), '12 GB');
  assert.equal(mbText(NaN), '0 MB');
});

test('webcopy: webStatusText for every state of sync.web.get', () => {
  const projects = Array.from({ length: 12 }, (_, i) => ({ key: `k${i}`, name: `p${i}`, state: 'ok' }));
  const ok = { on: true, state: 'ok', budget: { limit: 64 * MB, used: 42 * MB, files: 300 }, projects, edits: [], pending: 0 };
  assert.deepEqual(webStatusText(ok), [{ tone: 'ok', text: 'Uses 42 MB of 64 MB on your server · 12 projects' }]);
  assert.deepEqual(webStatusText({ ...ok, projects: projects.slice(0, 1) })[0].text, 'Uses 42 MB of 64 MB on your server · 1 project');
  assert.deepEqual(webStatusText({ ...ok, projects: [] })[0].text, 'Uses 42 MB of 64 MB on your server · no projects yet');
  // partial: a project only partly kept (no room)
  const partial = webStatusText({ ...ok, projects: [...projects.slice(1), { name: 'big', state: 'partial' }] });
  assert.deepEqual(partial[1], { tone: 'warn', text: 'Some files are not in the copy (no room).' });
  assert.equal(STATE_TEXT.partial, 'Some files are not in the copy (no room).');
  // too big / failed projects (at most 3 lines)
  const odd = webStatusText({ ...ok, projects: [{ name: 'huge', state: 'too-big' }, { name: 'bad', state: 'error', why: 'git failed' }] });
  assert.equal(odd[1].text, 'huge is too big for the copy (more than 20,000 files or 5,000 changed files).');
  assert.equal(odd[2].text, 'bad could not be copied: git failed.');
  const many = webStatusText({ ...ok, projects: Array.from({ length: 6 }, (_, i) => ({ name: `t${i}`, state: 'too-big' })) });
  assert.equal(many.length, 4);
  // old relay, no sync key, no room, off, error
  assert.deepEqual(webStatusText({ ...ok, state: 'old' }), [{ tone: 'warn', text: 'Your server needs relay 1.4 for this.' }]);
  assert.deepEqual(webStatusText({ ...ok, state: 'nokey' }), [{ tone: 'warn', text: 'Set up Upload/Get first: the copy is encrypted with your sync code.' }]);
  const full = webStatusText({ ...ok, state: 'full', projects: [{ name: 'a', state: 'partial' }] });
  assert.deepEqual(full[0], { tone: 'err', text: 'Your server has no room for more copies.' });
  assert.equal(full[1].text, 'Uses 42 MB of 64 MB on your server · 1 project');
  assert.equal(full.length, 2, 'no "no room" twice');
  assert.deepEqual(webStatusText({ on: false, state: 'off', projects: [] }), [{ tone: 'off', text: 'Off on this computer.' }]);
  assert.deepEqual(webStatusText({ ...ok, on: false }), [{ tone: 'off', text: 'Off on this computer.' }]);
  assert.equal(webStatusText({ ...ok, state: 'error', detail: 'E_TOOMANY too many copies' })[0].text, 'The copy could not be updated: E_TOOMANY too many copies');
  assert.equal(webStatusText({ ...ok, state: 'error' })[0].text, 'The copy could not be updated. TermPocket tries again later.');
  assert.deepEqual(webStatusText(null), []);
  // a remote detail cannot carry control characters or a long text
  assert.ok(!/[\u0000-\u001f]/.test(webStatusText({ ...ok, state: 'error', detail: 'a\u0000b\nc' })[0].text));
});

test('webcopy: the website\'s waiting changes', () => {
  const edits = [
    {
      tag: 't1', browser: { machine: 'web_0123456789abcdef0123', name: 'Chrome' }, project: { name: 'my-repo', top: 'C:\\src\\my-repo' },
      seq: 5, state: 'waiting', at: 1,
      files: [
        { path: 'src/a.js', how: 'waiting', why: 'sparse' },
        { path: 'src/b.js', how: 'saved' },
        { path: 'src/c.js', how: 'waiting', why: 'missing' },
      ],
    },
    { tag: 't2', project: { name: 'docs' }, state: 'orphan', files: [{ path: 'x.md' }] },
    { tag: 't3', project: { name: 'done' }, state: 'applied', files: [{ path: 'y.md', how: 'copy', copy: 'y (website 2026-12-25 1430).md' }, { path: 'z.md', how: 'kept' }] },
  ];
  assert.deepEqual(waitingFiles(edits), [
    { path: 'my-repo/src/a.js', why: 'sparse' },
    { path: 'my-repo/src/c.js', why: 'missing' },
    { path: 'docs/x.md', why: 'orphan' },
  ]);
  assert.equal(pendingText(edits), '3 changes from the website are waiting: my-repo/src/a.js (outside the sparse checkout) and 2 more');
  assert.equal(pendingText(edits, 5), '5 changes from the website are waiting: my-repo/src/a.js (outside the sparse checkout) and 4 more', 'the count of sync.web.get when the lists are cut');
  assert.equal(pendingText([edits[1]]), '1 change from the website is waiting: docs/x.md (no matching project on this computer)');
  assert.equal(pendingText([{ state: 'waiting', files: [{ path: 'n.txt', how: 'waiting' }] }]), '1 change from the website is waiting: n.txt');
  assert.equal(pendingText([]), '');
  assert.equal(pendingText(null, 2), '2 changes from the website are waiting for this computer.');
  assert.equal(pendingText([edits[2]]), '', 'applied edits do not wait');
  assert.equal(whyText('odd'), 'a folder or link is in the way');
  assert.equal(whyText('unreadable'), 'it cannot be opened here');
  assert.equal(whyText('constructor'), '');
  assert.equal(whyText(undefined), '');
  assert.deepEqual(appliedNotes(edits), [
    "Both versions of done/y.md are kept: the website's is in 'y (website 2026-12-25 1430).md'.",
    'done/z.md was deleted on the website but changed here: it is kept.',
  ]);
  assert.equal(appliedNotes(Array.from({ length: 5 }, () => edits[2])).length, 3);
  assert.equal(unreadableText([{ state: 'unreadable', browser: { name: 'Safari' } }, { state: 'unreadable' }, { state: 'unreadable', browser: { name: 'Safari' } }]),
    'Changes from Safari and a browser cannot be opened on this computer. That browser may use an old sync code.');
  assert.equal(unreadableText(edits), '');
});

test('webcopy: browser rows of syncnet.webList and browser devices', () => {
  const now = Date.UTC(2026, 11, 25, 12, 0, 0);
  const b = { id: 'd1', machineId: 'web_0123456789abcdef0123', name: 'Chrome on LAPTOP', lastSeen: now - 2 * HOUR, kid: KID, createdBy: 'c1', mine: true, paired: 'p1' };
  assert.equal(browserRowText(b, now), 'Chrome on LAPTOP · key bdf3 01ef · seen 2 h ago');
  assert.deepEqual(browserRowParts(b, now), { name: 'Chrome on LAPTOP', sub: 'key bdf3 01ef · seen 2 h ago' });
  assert.equal(browserRowText({ ...b, lastSeen: Math.floor((now - 5 * 60000) / 1000) }, now), 'Chrome on LAPTOP · key bdf3 01ef · seen 5 min ago', 'seconds are read as seconds');
  assert.equal(browserRowText({ id: 'd2', name: '', lastSeen: null }, now), 'A browser · not used yet');
  assert.equal(browserRowText({ id: 'd3', name: 'X', kid: 'nothex', lastSeen: now }, now), 'X · seen just now');
  assert.equal(browserRowText({ id: 'd4', name: 'a\u0000\u001bb'.repeat(40), kid: KID, lastSeen: 0 }, now).length <= 64 + ' · key bdf3 01ef · not used yet'.length, true);
  assert.equal(isBrowserDevice({ kind: 'browser' }), true);
  assert.equal(isBrowserDevice({ machineId: 'web_0123456789abcdef0123' }), true);
  assert.equal(isBrowserDevice({ kind: 'computer', machineId: '01JF0000000000000000000000' }), false);
  assert.equal(isBrowserDevice({ machineId: 'web_XYZ' }), false);
  assert.equal(isBrowserDevice(null), false);
});

test('webcopy: peersToSet — the saved computers the switch is set on', () => {
  const machines = [
    { id: 'local', name: 'This PC', local: true },
    { id: 'm1', name: 'MACBOOK', machineId: '01MAC00000000000000000000A' },
    { id: 'm2', name: 'OLD-PC', machineId: '01OLD00000000000000000000A' },
    { id: 'm3', name: '', machineId: '01NEW00000000000000000000A' },
    { id: 'm4', name: 'MACBOOK (address)', machineId: '01MAC00000000000000000000A' }, // the same engine again
    { id: 'm1', name: 'dup' },
    null,
    { name: 'no id' },
    { id: 'm5', name: 'SELF', local: true },
  ];
  assert.deepEqual(peersToSet(machines, { m2: ['sync', 'syncMirror'], m3: ['sync', WEB_FEATURE] }), [
    { id: 'm1', name: 'MACBOOK' },
    { id: 'm3', name: 'PC' },
  ]);
  // unknown features are tried (the call itself tells an older TermPocket)
  assert.deepEqual(peersToSet(machines).map((m) => m.id), ['m1', 'm2', 'm3']);
  assert.deepEqual(peersToSet(machines, (id) => (id === 'm1' ? [] : undefined)).map((m) => m.id), ['m2', 'm3', 'm4']);
  assert.deepEqual(peersToSet(null), []);
});

test('webcopy: setPeer — ok, an older TermPocket, not reached, refused', async () => {
  const known = {};
  const m = { id: 'm1', name: 'MACBOOK' };
  const ok = fakeBridge([], { m1: { on: true, state: 'nokey' } });
  assert.deepEqual(await setPeer(ok, m, true, known), { how: 'ok', state: 'nokey' });
  assert.deepEqual(ok.calls, [{ id: 'm1', m: 'sync.web.set', p: { on: true }, timeout: 45000 }]);
  assert.deepEqual(known.m1, [WEB_FEATURE]);
  assert.deepEqual(await setPeer(fakeBridge([], { m1: coded('unknown method: sync.web.set') }), m, true, known), { how: 'old' });
  assert.deepEqual(known.m1, [], 'remembered without syncWeb');
  assert.deepEqual(await setPeer(fakeBridge([], { m1: coded('x', 'E_NOMETHOD') }), m, false, {}), { how: 'old' });
  assert.deepEqual(await setPeer(fakeBridge([], { m1: coded('Could not reach MACBOOK.', 'E_NOROUTE') }), m, true, {}), { how: 'later', why: 'Could not reach MACBOOK.' });
  assert.deepEqual(await setPeer(fakeBridge([], { m1: new Error('Timed out waiting for the PC (sync.web.set)') }), m, true, {}), { how: 'later', why: 'Timed out waiting for the PC (sync.web.set)' });
  assert.deepEqual(await setPeer(fakeBridge([], { m1: coded('No.', 'E_FORBIDDEN') }), m, true, {}), { how: 'err', why: 'No.' });
  assert.deepEqual(await setPeer({}, m, true, {}), { how: 'old', why: 'not supported here' });
});

test('webcopy: switchNote and retryNote', () => {
  assert.deepEqual(switchNote(true, []), { tone: 'ok', text: 'Server copy is on for this computer.' });
  assert.deepEqual(switchNote(false, [{ name: 'MACBOOK', how: 'ok' }]), { tone: 'ok', text: 'Server copy is off here and on MACBOOK.' });
  const mixed = switchNote(true, [
    { name: 'MACBOOK', how: 'ok', state: 'nokey' }, { name: 'OLD-PC', how: 'old' }, { name: 'FAR', how: 'later', why: 'x' }, { name: 'NO', how: 'err', why: 'refused' },
  ]);
  assert.equal(mixed.tone, 'warn');
  assert.equal(mixed.text, 'Server copy is on here and on MACBOOK. MACBOOK has no sync key yet: set up Upload/Get there. OLD-PC runs an older TermPocket: update it to use this there. FAR could not be reached. It is tried again later. Not changed on NO: refused.');
  assert.deepEqual(retryNote({ name: 'MACBOOK', on: true, how: 'ok' }), { tone: 'ok', text: 'Server copy is on for MACBOOK too.' });
  assert.deepEqual(retryNote({ name: 'OLD-PC', on: false, how: 'old' }), { tone: 'warn', text: 'OLD-PC runs an older TermPocket: update it to use this there.' });
  assert.equal(switchNote(true, [{ name: 'FAR', how: 'err', why: 'FAR refused this computer\'s pairing: pair again (Welcome › PCs).' }]).text,
    'Server copy is on for this computer. Not changed on FAR: FAR refused this computer\'s pairing: pair again (Welcome › PCs).');
});

test('webcopy: applySwitch on — here, then on every saved computer that has it', async () => {
  const get = { on: true, state: 'ok', budget: { limit: 64 * MB, used: 0 }, projects: [], edits: [], pending: 0 };
  const conn = fakeConn({ 'sync.web.set': (p) => ({ ...get, on: p.on }) });
  const machines = [
    { id: 'local', local: true, name: 'This PC' },
    { id: 'm1', name: 'MACBOOK', machineId: '01MAC00000000000000000000A' },
    { id: 'm2', name: 'OLD-PC' },
    { id: 'm3', name: 'FAR' },
    { id: 'm4', name: 'REFUSED' },
  ];
  const bridge = fakeBridge(machines, { m1: get, m2: coded('unknown method: sync.web.set'), m3: coded('Could not reach FAR.', 'E_NOROUTE') });
  const pending = memPending();
  pending.set('m1', false, 1); // an older record for a computer that is reached now
  const known = {};
  let asked = 0;
  const res = await applySwitch({
    on: true, conn, bridge, known, pending, now: () => 1234,
    dialog: async () => { asked++; return 0; },
    rejected: (id) => id === 'm4',
  });
  assert.equal(asked, 0, 'turning on never asks');
  assert.equal(res.cancelled, false);
  assert.deepEqual(conn.calls.map((c) => [c.m, c.p]), [['sync.web.set', { on: true }]]);
  assert.equal(conn.calls[0].timeout, 45000);
  assert.deepEqual(res.answer.on, true);
  assert.deepEqual(bridge.calls.map((c) => [c.id, c.m, c.p]), [['m1', 'sync.web.set', { on: true }], ['m2', 'sync.web.set', { on: true }], ['m3', 'sync.web.set', { on: true }]]);
  assert.deepEqual(res.peers.map((p) => [p.id, p.how]), [['m1', 'ok'], ['m2', 'old'], ['m3', 'later']]);
  assert.deepEqual([...pending.map.entries()], [['m3', { on: true, at: 1234 }]], 'only the computer not reached waits');
  assert.deepEqual(known, { m1: [WEB_FEATURE], m2: [] });
  // the next switch (a user action) tries the older TermPocket again: it may have been updated since
  bridge.calls.length = 0;
  const again = await applySwitch({ on: true, conn, bridge, known, pending, dialog: async () => 0, rejected: () => false });
  assert.deepEqual(again.peers.map((p) => p.id), ['m1', 'm2', 'm3', 'm4']);
});

test('webcopy: applySwitch off — asks first while the website\'s changes wait', async () => {
  const waiting = { on: true, state: 'ok', projects: [], edits: [], pending: 3 };
  const bridge = fakeBridge([{ id: 'm1', name: 'MACBOOK' }], { m1: { on: false } });
  // Cancel: nothing changes anywhere.
  const c1 = fakeConn({ 'sync.web.get': waiting, 'sync.web.set': { on: false } });
  let dialog = null;
  const r1 = await applySwitch({ on: false, conn: c1, bridge, pending: memPending(), rejected: () => false, dialog: async (o) => { dialog = o; return 1; } });
  assert.equal(r1.cancelled, true);
  assert.equal(dialog.message, 'The website has 3 changes waiting for this computer. Turn this off anyway?');
  assert.equal(dialog.detail, 'They are applied first when possible.');
  assert.deepEqual(dialog.buttons, ['Turn Off', 'Cancel']);
  assert.equal(dialog.cancelId, 1);
  assert.deepEqual(c1.calls.map((c) => c.m), ['sync.web.get']);
  assert.equal(bridge.calls.length, 0);
  // Turn Off: here, then the other computer.
  const c2 = fakeConn({ 'sync.web.get': waiting, 'sync.web.set': { on: false, state: 'off' } });
  const r2 = await applySwitch({ on: false, conn: c2, bridge, pending: memPending(), rejected: () => false, dialog: async () => 0 });
  assert.equal(r2.cancelled, false);
  assert.deepEqual(c2.calls.map((c) => [c.m, c.p]), [['sync.web.get', {}], ['sync.web.set', { on: false }]]);
  assert.deepEqual(bridge.calls.map((c) => [c.id, c.p]), [['m1', { on: false }]]);
  // Nothing waits: no question.
  const c3 = fakeConn({ 'sync.web.get': { ...waiting, pending: 0 }, 'sync.web.set': { on: false } });
  let asked = false;
  await applySwitch({ on: false, conn: c3, bridge: fakeBridge([]), pending: memPending(), rejected: () => false, dialog: async () => { asked = true; return 1; } });
  assert.equal(asked, false);
  // This computer refuses: the error comes out, the others are not touched.
  const c4 = fakeConn({ 'sync.web.get': { pending: 0 }, 'sync.web.set': coded('No sync key.', 'E_SYNC_NOKEY') });
  const b4 = fakeBridge([{ id: 'm1', name: 'MACBOOK' }], { m1: {} });
  await assert.rejects(applySwitch({ on: false, conn: c4, bridge: b4, pending: memPending(), rejected: () => false, dialog: async () => 0 }), /No sync key/);
  assert.equal(b4.calls.length, 0);
  // sync.web.get does not answer now: the card's last count still asks first.
  const c5 = fakeConn({ 'sync.web.get': new Error('Timed out'), 'sync.web.set': { on: false } });
  let asked5 = null;
  const r5 = await applySwitch({ on: false, conn: c5, bridge: fakeBridge([]), pending: memPending(), rejected: () => false, pendingNow: 2, dialog: async (o) => { asked5 = o; return 1; } });
  assert.equal(r5.cancelled, true);
  assert.equal(asked5.message, 'The website has 2 changes waiting for this computer. Turn this off anyway?');
  assert.deepEqual(c5.calls.map((c) => c.m), ['sync.web.get']);
});

test('webcopy: retryPeers — a computer not reached is tried again, at most every 10 minutes', async () => {
  const DAY = 24 * HOUR;
  const machines = [{ id: 'm1', name: 'MACBOOK' }, { id: 'm2', name: 'NOTHING' }, { id: 'm3', name: 'OLDREC' }, { id: 'm4', name: 'REFUSED' }];
  let t = 8 * DAY;
  const pending = memPending();
  pending.set('m1', true, t - 1000);
  pending.set('m3', true, 1);          // over 7 days old: dropped, not tried
  pending.set('m4', true, t - 1000);   // its pairing was refused: not tried
  pending.set('m2', false, t - 1000);  // an "off" while this computer is on now: dropped, not tried
  const tried = new Map();
  const done = [];
  const rejected = (id) => id === 'm4';
  // This computer's switch is not known (no status): nothing is tried.
  const blind = fakeBridge(machines, {});
  await retryPeers({ bridge: blind, pending, tried, now: () => t, rejected });
  assert.equal(blind.calls.length, 0);
  assert.ok(pending.get('m2'));
  // Not reached: it stays waiting.
  const far = fakeBridge(machines, { m1: coded('Could not reach MACBOOK.', 'E_NOROUTE') });
  await retryPeers({ bridge: far, localOn: true, pending, tried, now: () => t, rejected, onDone: (r) => done.push(r) });
  assert.deepEqual(far.calls.map((c) => [c.id, c.p]), [['m1', { on: true }]]);
  assert.equal(pending.get('m3'), null);
  assert.equal(pending.get('m2'), null, 'an old "off" never reaches a computer while this one is on');
  assert.ok(pending.get('m1') && pending.get('m4'));
  assert.deepEqual(done, []);
  // 5 minutes later: not again.
  t += 5 * 60000;
  const near = fakeBridge(machines, { m1: { on: true } });
  await retryPeers({ bridge: near, localOn: true, pending, tried, now: () => t, rejected, onDone: (r) => done.push(r) });
  assert.equal(near.calls.length, 0);
  // 11 minutes after the first try: reached, done.
  t += 6 * 60000;
  await retryPeers({ bridge: near, localOn: true, pending, tried, now: () => t, rejected, onDone: (r) => done.push(r) });
  assert.deepEqual(near.calls.map((c) => c.id), ['m1']);
  assert.equal(pending.get('m1'), null);
  assert.deepEqual(done, [{ id: 'm1', name: 'MACBOOK', on: true, how: 'ok', state: null }]);
  // The switch was turned off since (here or from another computer): an old "on" is dropped.
  pending.set('m1', true, t);
  await retryPeers({ bridge: near, localOn: false, pending, tried: new Map(), now: () => t, rejected });
  assert.equal(near.calls.length, 1, 'not turned on again');
  assert.equal(pending.get('m1'), null);
  // A switch made while the retry ran keeps its own record.
  pending.set('m1', true, t);
  const racing = {
    machinesList: async () => machines,
    async pcCall(id, fn) { pending.set(id, false, t + 1); return fn(async () => ({ on: true })); },
  };
  await retryPeers({ bridge: racing, localOn: true, pending, tried: new Map(), now: () => t, rejected });
  assert.deepEqual(pending.get('m1'), { on: false, at: t + 1 });
  // Without pcCall nothing happens.
  await retryPeers({ bridge: { machinesList: async () => machines }, localOn: true, pending, tried, now: () => t, rejected });
});

test('webcopy: loadWeb, webPending and removeWebBrowser against fake answers', async () => {
  const get = { on: true, state: 'ok', projects: [], edits: [], pending: 2 };
  const browsers = [{ id: 'd1', name: 'Chrome', kid: KID, lastSeen: 1 }, { name: 'no id' }, null];
  const conn = fakeConn({ 'sync.web.get': get, 'syncnet.webList': { browsers }, 'syncnet.webRemove': {} });
  const r = await loadWeb(conn);
  assert.equal(r.get, get);
  assert.equal(r.error, '');
  assert.deepEqual(r.browsers, [browsers[0]]);
  assert.equal(r.browsersError, '');
  // The list can fail alone (E_RELAY_OLD).
  const old = await loadWeb(fakeConn({ 'sync.web.get': get, 'syncnet.webList': coded('Your server needs relay 1.4 for the server copy.', 'E_RELAY_OLD') }));
  assert.equal(old.get, get);
  assert.equal(old.browsers, null);
  assert.equal(old.browsersError, 'Your server needs relay 1.4 for the server copy.');
  // No status: the relay is not asked, the card keeps its list.
  const downConn = fakeConn({ 'sync.web.get': new Error('Timed out'), 'syncnet.webList': [browsers[0]] });
  const down = await loadWeb(downConn);
  assert.equal(down.get, null);
  assert.equal(down.error, 'Timed out');
  assert.equal('browsers' in down, false);
  assert.deepEqual(downConn.calls.map((c) => c.m), ['sync.web.get']);
  // Off (never turned on): the relay is not asked.
  const offConn = fakeConn({ 'sync.web.get': { on: false, state: 'off', projects: [], edits: [], pending: 0 }, 'syncnet.webList': { browsers } });
  const off = await loadWeb(offConn);
  assert.equal(off.browsers, null);
  assert.deepEqual(offConn.calls.map((c) => c.m), ['sync.web.get']);
  // A status event: sync.web.get only.
  const evConn = fakeConn({ 'sync.web.get': get, 'syncnet.webList': { browsers } });
  const ev = await loadWeb(evConn, { browsers: false });
  assert.equal(ev.get, get);
  assert.equal('browsers' in ev, false);
  assert.deepEqual(evConn.calls.map((c) => c.m), ['sync.web.get']);
  // webPending: sync.web.get pending, 0 without the feature (no request) or on errors.
  assert.equal(await webPending(conn), 2);
  const none = fakeConn({ 'sync.web.get': get }, ['sync']);
  assert.equal(await webPending(none), 0);
  assert.equal(none.calls.length, 0);
  assert.equal(await webPending(fakeConn({ 'sync.web.get': new Error('x') })), 0);
  assert.equal(await webPending(null), 0);
  assert.equal(hasFeature(conn, WEB_FEATURE), true);
  assert.equal(hasFeature({ info: {} }, WEB_FEATURE), false);
  // removeWebBrowser: syncnet.webRemove {id}
  await removeWebBrowser(conn, 'd1');
  assert.deepEqual(conn.calls.at(-1), { m: 'syncnet.webRemove', p: { id: 'd1' }, timeout: 20000 });
});

test('webcopy: the module has no DOM, storage or network at load, and never handles the sync code', async () => {
  const fs = await import('node:fs');
  const src = fs.readFileSync(new URL('../../web/js/wb/webcopy.js', import.meta.url), 'utf8');
  assert.doesNotMatch(src, /syncKey|sync\.code|syncnet\.enrollWeb|sync\.web\.proof/, 'the key, the code and the enrolment stay elsewhere');
  assert.doesNotMatch(src, /\bfetch\(|new WebSocket|innerHTML/);
  assert.match(src, /bridge\.pcCall\(m\.id, \(call\) => call\('sync\.web\.set', \{ on: on === true \}/);
});
