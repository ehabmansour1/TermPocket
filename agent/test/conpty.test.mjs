// The bundled ConPTY of the Node terminal host (agent/test/legacy/ptycore.js, ptyhost.js): its start-up DA1 query
// answered by the host (and replaced by CSI ? 25 h, so a replay states the cursor), one terminal reply per
// query (createReplyGate, as crates/ptyd/src/replygate.rs), and (Windows) a real terminal on node-pty's
// conpty.dll.

import { test, describe } from 'node:test';
import assert from 'node:assert/strict';

import { createConptyHandshake, createPtyCore, createReplyGate, CURSOR_SHOWN, DA1_REPLY, HANDSHAKE_SCAN, KILLED_EXIT_CODE_WIN, Scrollback } from './legacy/ptycore.js';
import { bundledConptyAvailable } from './legacy/ptyhost.js';
import { prepareReplay } from '../../web/js/termfix.js';

const IS_WIN = process.platform === 'win32';
const delay = (ms) => new Promise((r) => setTimeout(r, ms));
const quietLog = { info() {}, warn() {}, error() {}, debug() {} };

describe('bundled ConPTY start-up query', () => {
  test('answered once and replaced by CSI ? 25 h, also when cut across chunks', () => {
    const sent = [];
    const h = createConptyHandshake((r) => sent.push(r));
    assert.equal(h.feed('\x1b[1t'), '\x1b[1t');
    assert.equal(h.feed('\x1b'), '');
    assert.equal(h.feed('[c\x1b[?1004h\x1b[?9001h'), `${CURSOR_SHOWN}\x1b[?1004h\x1b[?9001h`);
    assert.deepEqual(sent, [DA1_REPLY]);
    assert.equal(h.active, false);
    // A program's own query later is the viewers' to answer.
    assert.equal(h.feed('A\x1b[c'), 'A\x1b[c');
    assert.deepEqual(sent, [DA1_REPLY]);
  });

  test('no query in the first bytes: nothing answered, nothing lost', () => {
    const sent = [];
    const h = createConptyHandshake((r) => sent.push(r));
    assert.equal(h.feed('ab\x1b['), 'ab');
    assert.equal(h.feed('2m' + 'x'.repeat(HANDSHAKE_SCAN)), '\x1b[2m' + 'x'.repeat(HANDSHAKE_SCAN));
    assert.equal(h.feed('\x1b[c'), '\x1b[c');
    assert.deepEqual(sent, []);
    const h2 = createConptyHandshake(() => {});
    assert.equal(h2.feed('z\x1b'), 'z');
    assert.equal(h2.flush(), '\x1b');
  });
});

describe('reply gate', () => {
  const clock = () => {
    let t = 1_000_000;
    const now = () => t;
    now.add = (ms) => (t += ms);
    return now;
  };

  test('one reply per query; a second viewer, a replay or the late VT is dropped', () => {
    const g = createReplyGate(clock());
    g.onOutput('text\x1b[6n');
    assert.equal(g.filterInput('\x1b[3;1R'), '\x1b[3;1R');
    assert.equal(g.filterInput('\x1b[3;1R'), '');
    g.onOutput('\x1b[c\x1b[>c');
    assert.equal(g.filterInput('\x1b[?1;2c\x1b[>0;276;0c'), '\x1b[?1;2c\x1b[>0;276;0c');
    assert.equal(g.filterInput('a\x1b[?1;2cb\x1b[>0;276;0cc'), 'abc');
  });

  test('unasked replies dropped, keys kept (F3 with modifiers unless a CPR was just asked)', () => {
    const g = createReplyGate(clock());
    for (const r of ['\x1b[?6c', '\x1b[0n', '\x1b[?2004;1$y', '\x1b]11;rgb:1e1e/1e1e/1e1e\x1b\\', '\x1b[5;12R', '\x1b[1;1R', '\x1b[1;40R']) assert.equal(g.filterInput(r), '', JSON.stringify(r));
    for (const k of ['\x1b[1;5R', '\x1b[A\x1b[1;5Cx', 'ls\r', '\x1b\x1b[A', '\x03']) assert.equal(g.filterInput(k), k, JSON.stringify(k));
    g.onOutput('\x1b[6n');
    assert.equal(g.filterInput('\x1b[1;5R'), '\x1b[1;5R');
    assert.equal(g.filterInput('\x1b[1;5R'), '');
  });

  test('queries across chunks; a reply long after its query is dropped', () => {
    const now = clock();
    const g = createReplyGate(now);
    for (const part of ['a\x1b', '[6', 'n\x1b]11', ';?\x1b', '\\b']) g.onOutput(part);
    assert.equal(g.filterInput('\x1b[2;2R'), '\x1b[2;2R');
    assert.equal(g.filterInput('\x1b]11;rgb:0000/0000/0000\x07'), '\x1b]11;rgb:0000/0000/0000\x07');
    g.onOutput('\x1b[?2004$p\x1b[5n');
    assert.equal(g.filterInput('\x1b[?2004;2$y\x1b[0n'), '\x1b[?2004;2$y\x1b[0n');
    g.onOutput('\x1b[c');
    now.add(11_000);
    assert.equal(g.filterInput('\x1b[?1;2c'), '');
    g.onOutput('\x1b[?25l\x1b[2J\x1b]0;title\x07\x1b[1;1H');
    assert.equal(g.filterInput('\x1b[?1;2c'), '');
  });
});

describe('ring replay of a bundled ConPTY', () => {
  test('states the cursor (the start-up CSI ? 25 h), so a client does not hide it for want of DECTCEM', () => {
    const h = createConptyHandshake(() => {});
    const plain = new Scrollback(1024);
    plain.push(h.feed('\x1b[1t\x1b[c\x1b[?1004hPS C:\\> dir\r\n'));
    assert.equal(prepareReplay(plain.replay(), { windowsHost: true }), plain.replay());
    // Wrapped: the dropped head's cursor state comes first (ModeTracker).
    const wrapped = new Scrollback(1024);
    wrapped.push(createConptyHandshake(() => {}).feed('\x1b[c'));
    wrapped.push('x'.repeat(1100));
    assert.ok(wrapped.replay().startsWith(CURSOR_SHOWN), JSON.stringify(wrapped.replay().slice(0, 20)));
    assert.ok(!prepareReplay(wrapped.replay(), { windowsHost: true }).endsWith('\x1b[?25l'));
    // Windows 10's ConPTY: no DECTCEM means hidden (termfix.js), unchanged.
    const inbox = new Scrollback(1024);
    inbox.push('PS C:\\> dir\r\n');
    assert.ok(prepareReplay(inbox.replay(), { windowsHost: true }).endsWith('\x1b[?25l'));
  });

  test('prepareReplay leaves a bundled session alone', () => {
    assert.equal(prepareReplay('plain', { windowsHost: true, conpty: 'bundled' }), 'plain');
    assert.equal(prepareReplay('plain', { windowsHost: true, conpty: 'inbox' }), 'plain\x1b[?25l');
    assert.equal(prepareReplay('a\x1b[25lb', { windowsHost: true, conpty: 'bundled' }), 'a\x1b[?25lb');
  });
});

describe('a real terminal on the bundled ConPTY', { skip: !IS_WIN || !bundledConptyAvailable() ? 'needs Windows and node-pty conpty.dll' : false }, () => {
  test('SGR 2 and CSI ? 25 l survive, no start-up stall, input, Ctrl+C, resize, stray replies, exit', { timeout: 30_000 }, async () => {
    const { default: pty } = await import('@lydell/node-pty');
    const core = createPtyCore({ spawn: pty.spawn, log: quietLog, conptyDll: true });
    const events = [];
    core.subscribe((e) => events.push(e));
    const out = (sid) => events.filter((e) => e.ev === 'data' && e.sid === sid).map((e) => e.d).join('');
    const child = [
      "process.stdout.write('A\\x1b[2mDIM\\x1b[22mB\\x1b[?25lHID\\x1b[?25hSHOW\\r\\n');",
      "process.stdin.setRawMode(true);process.stdin.on('data',b=>{process.stdout.write('IN['+b.toString('hex')+']\\r\\n');if(b.includes(113))process.exit(7)});",
      "process.stdout.on('resize',()=>process.stdout.write('SIZE '+process.stdout.columns+'x'+process.stdout.rows+'\\r\\n'));",
    ].join('');
    const t0 = Date.now();
    const s = core.handle('spawn', { shell: process.execPath, args: ['-e', child], cols: 80, rows: 10 });
    const wait = async (re, what, ms = 10_000) => {
      const end = Date.now() + ms;
      while (!re.test(out(s.id))) {
        if (Date.now() > end) throw new Error(`timed out waiting for ${what}: ${JSON.stringify(out(s.id).slice(-300))}`);
        await delay(20);
      }
    };
    try {
      await wait(/SHOW/, 'first output');
      const firstMs = Date.now() - t0;
      assert.ok(firstMs < 2500, `output after ${firstMs} ms: the start-up query was not answered`);
      const text = out(s.id);
      assert.ok(text.includes('\x1b[2mDIM\x1b[22m'), 'SGR 2 kept');
      assert.ok(text.includes('\x1b[?25lHID\x1b[?25h'), 'DECTCEM with ?');
      assert.ok(!text.includes('\x1b[c'), 'the start-up query is not in the output');
      assert.ok(text.startsWith(`\x1b[1t${CURSOR_SHOWN}`) || text.startsWith(CURSOR_SHOWN), JSON.stringify(text.slice(0, 40)));
      core.handle('input', { sid: s.id, d: 'ab' });
      await wait(/IN\[6162\]/, 'plain input');
      core.handle('input', { sid: s.id, d: '\x1b[?1;2c' }); // a stray DA1 reply: dropped
      core.handle('input', { sid: s.id, d: '\x03' });
      await wait(/IN\[03\]/, 'Ctrl+C as input in raw mode');
      assert.ok(!out(s.id).includes('IN[1b5b3f313b3263]'), 'a stray DA1 reply reached the program');
      core.handle('resize', { sid: s.id, cols: 100, rows: 20 });
      await wait(/\x1b\[6n/, 'ConPTY asks for the cursor after a resize');
      core.handle('input', { sid: s.id, d: '\x1b[3;1R' }); // the viewer's answer
      core.handle('input', { sid: s.id, d: '\x1b[3;1R' }); // a second viewer's: dropped
      await wait(/SIZE 100x20/, 'resize');
      core.handle('input', { sid: s.id, d: 'q' });
      await wait(/IN\[71\]/, 'q');
      const end = Date.now() + 10_000;
      while (!events.some((e) => e.ev === 'exit' && e.sid === s.id)) {
        if (Date.now() > end) throw new Error('no exit');
        await delay(20);
      }
      assert.equal(events.find((e) => e.ev === 'exit').exitCode, 7);
      assert.ok(!out(s.id).includes('IN[1b5b333b3152]'), 'a second CPR reached the program');
    } finally {
      core.dispose();
    }
  });

  test('kill reports STATUS_CONTROL_C_EXIT, as on Windows\' own ConPTY and from ptyd', { timeout: 20_000 }, async () => {
    const { default: pty } = await import('@lydell/node-pty');
    const core = createPtyCore({ spawn: pty.spawn, log: quietLog, conptyDll: true });
    const events = [];
    core.subscribe((e) => events.push(e));
    try {
      const s = core.handle('spawn', { shell: 'cmd.exe', args: [], cols: 80, rows: 10 });
      const end = Date.now() + 10_000;
      while (!events.some((e) => e.ev === 'data' && e.sid === s.id && e.d.includes('>'))) {
        if (Date.now() > end) throw new Error('no prompt');
        await delay(20);
      }
      core.handle('kill', { sid: s.id });
      while (!events.some((e) => e.ev === 'exit' && e.sid === s.id)) {
        if (Date.now() > end) throw new Error('no exit');
        await delay(20);
      }
      assert.equal(events.find((e) => e.ev === 'exit' && e.sid === s.id).exitCode, KILLED_EXIT_CODE_WIN);
    } finally {
      core.dispose();
    }
  });
});
