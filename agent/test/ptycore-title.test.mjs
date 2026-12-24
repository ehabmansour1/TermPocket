// Program titles in the Node terminal host (agent/test/legacy/ptycore.js, PROTOCOL.md §10.17): the OSC 0/2 scanner,
// the cleaning rules shared with termpocket-ptyd (crates/ptyd/src/sniff.rs), the 1 s throttle, titleSet, and
// the `title` event that ptyhost.js passes only to a client that sent the `titles` op.

import { test } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { cleanTitle, createPtyCore, createTitleScanner, isShellTitle, TITLE_EVENT_GAP_MS } from './legacy/ptycore.js';
import { startPtyHost } from './legacy/ptyhost.js';
import { connectPtyHost } from './legacy/ptyhostClient.js';

const quietLog = { info() {}, warn() {}, error() {}, debug() {} };
const delay = (ms) => new Promise((r) => setTimeout(r, ms));

function fakeCore() {
  const procs = [];
  const spawn = () => {
    const p = { pid: 5, cbs: {}, onData: (cb) => (p.cbs.data = cb), onExit: (cb) => (p.cbs.exit = cb), write() {}, resize() {}, kill() {} };
    procs.push(p);
    return p;
  };
  const core = createPtyCore({ spawn, log: quietLog });
  const events = [];
  core.subscribe((e) => events.push(e));
  return { core, procs, events, titles: () => events.filter((e) => e.ev === 'title') };
}

test('cleanTitle: controls, BiDi controls, whitespace, one status glyph, 200 UTF-16 units', () => {
  assert.equal(cleanTitle('\u2733 Fix Arabic'), 'Fix Arabic');
  assert.equal(cleanTitle('\u280b Fix Arabic'), 'Fix Arabic');
  assert.equal(cleanTitle('\u273b \u273d x'), '\u273d x', 'one glyph only');
  assert.equal(cleanTitle('*scratch*'), '*scratch*', 'a glyph needs its space');
  assert.equal(cleanTitle('\u2733'), '\u2733');
  assert.equal(cleanTitle('  a\u0001\u007f\u009bb \u202ec\u2066  \u200dd\u061c  '), 'ab c \u200dd');
  assert.equal(cleanTitle('a\tb'), 'ab', 'a tab is a control');
  assert.equal(cleanTitle(' \u200e '), null);
  assert.equal(cleanTitle(''), null);
  const cut = cleanTitle(`a${'\u{1F600}'.repeat(100)}`);
  assert.equal(cut.length, 199, 'never half a surrogate pair');
  assert.ok(cut.endsWith('\u{1F600}'));
  assert.equal(cleanTitle('é'.repeat(300)).length, 200);
  const arabic = '\u0645\u0631\u062d\u0628\u0627';
  assert.equal(cleanTitle(arabic), arabic, 'logical order, untouched');
});

test('isShellTitle: ConPTY start-up paths and the shell name are no program title', () => {
  assert.ok(isShellTitle('C:\\Windows\\SYSTEM32\\cmd.exe', 'cmd.exe'));
  assert.ok(isShellTitle('Administrator: C:\\Windows\\SYSTEM32\\cmd.exe', 'cmd.exe'));
  assert.ok(isShellTitle('c:\\tools\\Run.BAT', 'powershell.exe'));
  assert.ok(isShellTitle('pwsh', 'C:\\Program Files\\PowerShell\\7\\pwsh.exe'));
  assert.ok(isShellTitle('zsh', '/bin/zsh'));
  assert.ok(!isShellTitle('Fix Arabic', 'cmd.exe'));
  assert.ok(!isShellTitle('C:\\Windows\\SYSTEM32\\cmd.exe - ping', 'cmd.exe'));
  assert.ok(!isShellTitle('x: C:\\a.exe y', 'cmd.exe'));
  assert.ok(!isShellTitle('vim', ''));
});

test('the scanner: BEL and ST, the last title wins, sequences split across chunks, empty is a clear', () => {
  const s = createTitleScanner();
  assert.equal(s.feed('\x1b]0;first\x07x\x1b]2; last; one \x1b\\'), 'last; one');
  assert.equal(s.feed('\x1b]1;icon only\x07plain'), undefined);
  assert.equal(s.feed('\x1b]2;sp'), undefined);
  assert.equal(s.feed('lit\x07'), 'split');
  assert.equal(s.feed('text\x1b'), undefined);
  assert.equal(s.feed(']2;after an ESC\x07'), 'after an ESC');
  assert.equal(s.feed('\x1b]2;\x07'), null);
  assert.equal(s.feed('\x1b]0;  \x1b\\'), null);
  // An unfinished sequence over 4 KiB is dropped; parsing goes on.
  assert.equal(s.feed(`\x1b]2;${'y'.repeat(5000)}`), undefined);
  assert.equal(s.feed('zz\x07\x1b]2;next\x07'), 'next');
});

test('program titles: shell titles ignored, cleared on exit, at most one event per second (the latest)', async () => {
  const { core, procs, titles } = fakeCore();
  const m = core.handle('spawn', { shell: 'cmd.exe', cwd: os.tmpdir() });
  const p = procs[0];
  p.cbs.data('\x1b]0;C:\\Windows\\SYSTEM32\\cmd.exe\x07prompt>');
  assert.deepEqual(titles(), [], 'the ConPTY start-up title is not a program title');
  p.cbs.data('\x1b]2;\u2733 Fix Arabic\x07');
  assert.deepEqual(titles(), [{ ev: 'title', sid: m.id, titleSet: false, programTitle: 'Fix Arabic' }]);
  p.cbs.data('\x1b]2;one\x07');
  p.cbs.data('\x1b]2;two\x07');
  assert.equal(titles().length, 1, 'throttled');
  assert.deepEqual(core.handle('titles').sessions, [{ sid: m.id, titleSet: false, programTitle: 'two' }]);
  await delay(TITLE_EVENT_GAP_MS + 200);
  assert.deepEqual(titles().map((e) => e.programTitle), ['Fix Arabic', 'two'], 'the latest, once');
  // The v1 Meta keeps its keys and its title.
  const listed = core.handle('list').sessions[0];
  assert.deepEqual(Object.keys(listed), ['id', 'title', 'shell', 'cwd', 'cols', 'rows', 'pid', 'createdAt', 'exited', 'exitCode', 'mirrorWindowId']);
  assert.equal(listed.title, 'Command Prompt');
  p.cbs.exit({ exitCode: 0 });
  assert.deepEqual(titles().at(-1), { ev: 'title', sid: m.id, titleSet: false, programTitle: null }, 'cleared on exit');
  core.dispose();
});

test('titleSet: a rename sets it, resetTitle clears it and names the session after its shell; userTitle at spawn', async () => {
  const { core, events, titles } = fakeCore();
  const a = core.handle('spawn', { shell: 'cmd.exe', cwd: os.tmpdir(), title: 'Default' });
  core.handle('meta', { sid: a.id, title: 'Build' });
  assert.deepEqual(titles().at(-1), { ev: 'title', sid: a.id, titleSet: true, programTitle: null });
  assert.equal(events.at(-1).ev, 'meta', 'the title event comes first');
  core.handle('meta', { sid: a.id, resetTitle: true });
  assert.equal(events.at(-1).session.title, 'Command Prompt');
  assert.equal(titles().at(-1).titleSet, false);
  const before = titles().length;
  core.handle('meta', { sid: a.id, mirrorWindowId: 'w1' });
  assert.equal(titles().length, before, 'no title event when nothing about titles changed');
  const b = core.handle('spawn', { shell: 'cmd.exe', cwd: os.tmpdir(), title: 'Mine', userTitle: true });
  assert.equal(b.title, 'Mine');
  assert.deepEqual(core.handle('titles').sessions.find((x) => x.sid === b.id), { sid: b.id, titleSet: true, programTitle: null });
  await Promise.resolve();
  assert.deepEqual(titles().at(-1), { ev: 'title', sid: b.id, titleSet: true, programTitle: null });
  core.dispose();
});

test('ptyhost.js: title events only for a client that sent the titles op', async () => {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'tp-title-'));
  const pipe =
    process.platform === 'win32'
      ? `\\\\.\\pipe\\termpocket-ptyhost-test-title-${process.pid}-${crypto.randomBytes(6).toString('hex')}`
      : path.join(os.tmpdir(), `termpocket-ptyhost-test-title-${process.pid}.sock`);
  const procs = [];
  const spawn = () => {
    const p = { pid: 7, cbs: {}, onData: (cb) => (p.cbs.data = cb), onExit: (cb) => (p.cbs.exit = cb), write() {}, resize() {}, kill() {} };
    procs.push(p);
    return p;
  };
  const host = await startPtyHost({ pipe, configDir: home, log: quietLog, spawn });
  try {
    const plain = await connectPtyHost({ pipe, configDir: home });
    const titled = await connectPtyHost({ pipe, configDir: home });
    const seen = { plain: [], titled: [] };
    plain.onEvent((e) => seen.plain.push(e));
    titled.onEvent((e) => seen.titled.push(e));
    const s = await plain.request('spawn', { shell: 'cmd.exe', cwd: home });
    assert.deepEqual(await titled.request('titles'), { sessions: [{ sid: s.id, titleSet: false, programTitle: null }] });
    procs[0].cbs.data('\x1b]2;vim notes.txt\x07');
    await plain.request('meta', { sid: s.id, title: 'Notes' });
    await delay(100);
    assert.ok(!seen.plain.some((e) => e.ev === 'title'), 'a v1 client never sees title events');
    const got = seen.titled.filter((e) => e.ev === 'title').map((e) => [e.titleSet, e.programTitle]);
    assert.deepEqual(got, [
      [false, 'vim notes.txt'],
      [true, 'vim notes.txt'],
    ]);
    plain.close();
    titled.close();
  } finally {
    await host.close();
    fs.rmSync(home, { recursive: true, force: true });
  }
});
