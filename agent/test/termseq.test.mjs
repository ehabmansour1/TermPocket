// The terminal view's stream gate (web/js/termseq.js, PROTOCOL §10.17): queueing during an attach,
// dropping what was already applied, pre-M5 events and replies, delta vs snapshot, and the labels
// the views share. Pure functions: no DOM, no agent.
import test from 'node:test';
import assert from 'node:assert/strict';

import {
  createSeqGate, hhmm, endedText, restoredText, isRestorable, ownerLabel, creatorLabel,
  sessionLabel, sessionTooltip, renamePrefill, canResetName,
} from '../../web/js/termseq.js';

const S = (uid = 'u1') => ({ id: 'p1', uid, createdAt: 1 });
const ev = (seq, d = 'x') => ({ id: 'p1', d, seq });

test('termseq: events during an attach are queued; only those after the reply are applied', () => {
  const g = createSeqGate();
  g.begin();
  assert.equal(g.attaching, true);
  assert.equal(g.accept(ev(90, 'old')), false, 'queued, not applied now');
  assert.equal(g.accept(ev(100, 'dup')), false);
  assert.equal(g.accept(ev(110, 'new')), false);
  assert.equal(g.accept(ev(120, 'newer')), false);
  const r = g.end({ session: S(), seq: 100, snapshot: { vt: '', cols: 80, rows: 24 } });
  assert.equal(r.apply, 'snapshot');
  assert.deepEqual(r.queued.map((e) => e.d), ['new', 'newer'], 'seq <= reply.seq are inside the reply');
  assert.equal(g.lastSeq, 120);
  assert.equal(g.attaching, false);
  assert.equal(g.uid, 'u1');
});

test('termseq: accept drops seq <= lastSeq and advances', () => {
  const g = createSeqGate();
  g.begin();
  g.end({ session: S(), seq: 50, buffer: 'abc', delta: true });
  assert.equal(g.accept(ev(50)), false, 'equal: already applied');
  assert.equal(g.accept(ev(40)), false, 'older');
  assert.equal(g.accept(ev(60)), true);
  assert.equal(g.lastSeq, 60);
  assert.equal(g.accept(ev(60)), false, 'a re-sent chunk');
  assert.equal(g.accept(ev(61)), true);
});

test('termseq: events without seq always pass (pre-M5 servers)', () => {
  const g = createSeqGate();
  assert.equal(g.accept({ id: 'p1', d: 'a' }), true);
  assert.equal(g.accept({ id: 'p1', d: 'b', seq: 'nope' }), true);
  assert.equal(g.lastSeq, null);
  g.begin();
  g.end({ session: S(), seq: 10, delta: true, buffer: '' });
  assert.equal(g.accept({ id: 'p1', d: 'c' }), true, 'still passes after a v2 attach');
  assert.equal(g.lastSeq, 10);
});

test('termseq: a pre-M5 reply {session, buffer} is "legacy" and drops the events of the call', () => {
  const g = createSeqGate();
  g.begin();
  g.accept({ id: 'p1', d: 'during' });
  const r = g.end({ session: { id: 'p1', createdAt: 1 }, buffer: 'ring' });
  assert.equal(r.apply, 'legacy');
  assert.deepEqual(r.queued, [], 'the buffer is the whole truth, as before');
  assert.equal(g.lastSeq, null);
  assert.equal(g.uid, null);
  assert.equal(g.since(null), undefined, 'no position to send');
});

test('termseq: delta vs snapshot vs raw buffer', () => {
  const g = createSeqGate();
  g.begin();
  assert.equal(g.end({ session: S(), seq: 10, delta: true, buffer: 'abc' }).apply, 'delta');
  g.begin();
  assert.equal(g.end({ session: S(), seq: 20, snapshot: { vt: 'x', cols: 80, rows: 24, alt: false, cursor: { x: 0, y: 0, visible: true }, lines: 1 } }).apply, 'snapshot');
  g.begin();
  assert.equal(g.end({ session: S(), seq: 30, buffer: 'raw' }).apply, 'buffer');
  assert.equal(g.lastSeq, 30);
});

test('termseq: a snapshot or buffer reply resets lastSeq, even downwards (new timeline after a crash)', () => {
  const g = createSeqGate();
  g.begin();
  g.end({ session: S(), seq: 5000, delta: true, buffer: '' });
  assert.equal(g.accept(ev(5100)), true);
  g.begin();
  const r = g.end({ session: S(), seq: 300, snapshot: { vt: '', cols: 80, rows: 24 } });
  assert.equal(r.apply, 'snapshot');
  assert.equal(g.lastSeq, 300);
  assert.equal(g.accept(ev(310)), true, 'the new timeline is accepted');
  g.begin();
  g.end({ session: S(), seq: 200, buffer: 'raw' });
  assert.equal(g.lastSeq, 200, 'raw buffer resets too');
});

test('termseq: since is sent only for the same uid; another uid clears the position', () => {
  const g = createSeqGate();
  assert.equal(g.since('u1'), undefined, 'nothing seen yet');
  g.begin();
  g.end({ session: S('u1'), seq: 77, delta: true, buffer: '' });
  assert.equal(g.since('u1'), 77);
  assert.equal(g.since(null), undefined, 'unknown shell: no since');
  assert.equal(g.lastSeq, 77, 'an unknown uid does not clear');
  assert.equal(g.since('u2'), undefined, 'another shell under the same id');
  assert.equal(g.lastSeq, null, 'cleared');
  assert.equal(g.uid, null);
  assert.equal(g.since('u1'), undefined, 'gone for good until the next reply');
});

test('termseq: abort stops queueing; a second begin keeps the queue; reset forgets everything', () => {
  const g = createSeqGate();
  g.begin();
  g.accept(ev(5));
  g.abort();
  assert.equal(g.attaching, false);
  assert.equal(g.accept(ev(6)), true, 'applied directly after abort');
  g.begin();
  g.accept(ev(7, 'a'));
  g.begin(); // a newer attach while one is in flight
  g.accept(ev(8, 'b'));
  const r = g.end({ session: S(), seq: 6, delta: true, buffer: '' });
  assert.deepEqual(r.queued.map((e) => e.d), ['a', 'b']);
  g.reset();
  assert.equal(g.lastSeq, null);
  assert.equal(g.uid, null);
  assert.equal(g.attaching, false);
});

test('termseq: duplicate events inside the queue are applied once', () => {
  const g = createSeqGate();
  g.begin();
  g.accept(ev(11, 'a'));
  g.accept(ev(11, 'a again'));
  g.accept(ev(12, 'b'));
  const r = g.end({ session: S(), seq: 10, delta: true, buffer: '' });
  assert.deepEqual(r.queued.map((e) => e.d), ['a', 'b']);
});

test('termseq: labels', () => {
  const at = new Date(2026, 11, 23, 9, 5).getTime(); // local time
  assert.equal(hhmm(at), '09:05');
  assert.equal(hhmm(0), '');
  assert.equal(hhmm(undefined), '');
  assert.equal(endedText({ endedAt: at, reason: 'restart', restorable: true }), 'Ended by restart 09:05');
  assert.equal(endedText({ endedAt: at, reason: 'crash' }), 'Ended unexpectedly 09:05');
  assert.equal(endedText({ endedAt: at, reason: 'restart' }, { lower: true }), 'ended by restart 09:05');
  assert.equal(endedText({ reason: 'restart' }), 'Ended by restart');
  assert.equal(endedText(null), '');
  assert.equal(restoredText({ endedAt: at, at: new Date(2026, 11, 23, 9, 14).getTime(), reason: 'restart' }), 'Restarted after restart at 09:14');
  assert.equal(restoredText(null), '');
  assert.equal(isRestorable({ dormant: { restorable: true } }), true);
  assert.equal(isRestorable({ dormant: { restorable: false } }), false);
  assert.equal(isRestorable({ dormant: null, exited: true }), false);
  assert.equal(ownerLabel({ kind: 'client', clientId: 'c1', device: 'LAPTOP-B', deviceId: 'd' }), 'LAPTOP-B');
  assert.equal(ownerLabel({ kind: 'vscode', windowId: 'w1', device: 'DESKTOP-PC' }), 'VS Code on DESKTOP-PC');
  assert.equal(ownerLabel({ kind: 'client', clientId: 'c1' }), 'another device');
  assert.equal(ownerLabel(null), '');
  assert.equal(creatorLabel({ deviceId: 'd_mac', device: 'MACBOOK' }), 'MACBOOK');
  assert.equal(creatorLabel({ deviceId: 'd_mac', device: ' ' }), 'another device');
  assert.equal(creatorLabel(null), '');
  assert.equal(creatorLabel('MACBOOK'), '');
});

test('termseq: sessionLabel — the user\'s name, then the program title, then the shell', () => {
  // The user renamed it: the program's title does not replace that name.
  assert.equal(sessionLabel({ title: 'build', titleSet: true, programTitle: 'Fix Arabic', shell: 'pwsh.exe' }), 'build');
  // A default title (the shell name, or a create title such as "(VS Code)"): the program title wins.
  assert.equal(sessionLabel({ title: 'PowerShell', titleSet: false, programTitle: 'Fix Arabic', shell: 'powershell.exe' }), 'Fix Arabic');
  assert.equal(sessionLabel({ title: 'proj (VS Code)', titleSet: false, programTitle: 'Claude Code' }), 'Claude Code');
  // No program title (null, absent, blank): the title, then the shell, then 'Terminal'.
  assert.equal(sessionLabel({ title: 'PowerShell', titleSet: false, programTitle: null }), 'PowerShell');
  assert.equal(sessionLabel({ title: 'PowerShell', titleSet: false, programTitle: '  ' }), 'PowerShell');
  assert.equal(sessionLabel({ title: '', shell: 'cmd.exe' }), 'cmd.exe');
  assert.equal(sessionLabel({ id: 'p1' }), 'Terminal');
  assert.equal(sessionLabel(null), 'Terminal');
  // titleSet with an empty title is not a name.
  assert.equal(sessionLabel({ title: '', titleSet: true, programTitle: 'vim', shell: 'bash' }), 'vim');
  // Arabic titles pass through untouched.
  assert.equal(sessionLabel({ title: 'bash', programTitle: 'إصلاح العربية' }), 'إصلاح العربية');
});

test('termseq: an old host without titleSet / programTitle behaves as before (the title)', () => {
  const old = { id: 'p1', title: 'my build', shell: 'powershell.exe', cwd: 'C:\\proj' };
  assert.equal(sessionLabel(old), 'my build');
  assert.equal(renamePrefill(old), 'my build');
  assert.equal(canResetName(old, true), false, 'no titleSet: nothing to reset');
  assert.equal(sessionLabel({ id: 'p1', shell: 'pwsh.exe' }), 'pwsh.exe');
});

test('termseq: sessionTooltip, renamePrefill, canResetName', () => {
  assert.equal(sessionTooltip({ title: 'PowerShell', programTitle: 'Fix Arabic', shell: 'powershell.exe', cwd: 'C:\\proj' }),
    'Fix Arabic · powershell.exe · C:\\proj');
  assert.equal(sessionTooltip({ title: 'cmd.exe', shell: 'cmd.exe', cwd: '' }), 'cmd.exe', 'no repeats, no empty parts');
  assert.equal(sessionTooltip(null), 'Terminal');
  assert.equal(renamePrefill({ title: 'build', titleSet: true, programTitle: 'vim' }), 'build');
  assert.equal(renamePrefill({ title: 'PowerShell', titleSet: false, programTitle: 'vim' }), 'vim', 'starts from what is shown');
  assert.equal(canResetName({ titleSet: true }, true), true);
  assert.equal(canResetName({ titleSet: true }, false), false, 'the host does not have ptyTitle');
  assert.equal(canResetName({ titleSet: false }, true), false);
  assert.equal(canResetName(null, true), false);
});
