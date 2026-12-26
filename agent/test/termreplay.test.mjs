// Replays of a terminal's output after the ring wrapped, and the Windows ConPTY cursor (the effort picker
// of Claude Code showed a block cursor hopping after the last cell ConPTY painted):
//   * web/js/termfix.js: ConPTY's `CSI 25 l` → `CSI ? 25 l` (live stream, split chunks), the head of a
//     wrapped ring, and the hidden cursor of a Windows ring without any DECTCEM;
//   * agent/test/legacy/ptycore.js: the modes of the output the ring dropped (ModeTracker) and a ring that never
//     starts inside an escape sequence (Scrollback.replay, the `buffer` op).
// Checked against a real @xterm/headless terminal.
import test from 'node:test';
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

import { createDectcemFix, fixDectcem, prepareReplay, cleanHead, hasDectcem } from '../../web/js/termfix.js';
import { ModeTracker, Scrollback, createPtyCore } from './legacy/ptycore.js';

const require = createRequire(import.meta.url);
const { Terminal } = require('@xterm/headless');

const quietLog = { info() {}, warn() {}, error() {}, debug() {} };

/** Write `chunks` into a fresh headless terminal; resolves with it once parsed. */
async function render(chunks, cols = 80, rows = 12) {
  const t = new Terminal({ cols, rows, allowProposedApi: true, scrollback: 100 });
  for (const c of [].concat(chunks)) await new Promise((r) => t.write(c, r));
  return t;
}
const hidden = (t) => t._core.coreService.isCursorHidden;
const rowText = (t, y) => t.buffer.active.getLine(t.buffer.active.viewportY + y).translateToString(true);
const screen = (t) => Array.from({ length: t.rows }, (_, y) => rowText(t, y));

/**
 * What Windows 10's ConPTY sends for a program that hides its cursor once and then animates one word
 * (as Claude Code's /effort picker does): one `CSI 25 l` (no `?`), modes switched on once, then frames that
 * repaint only the changed cells with truecolor SGR and never mention the cursor again.
 */
function conptyPicker(frames) {
  const head = '\x1b[?9001h\x1b[?1004h\x1b[?25h\x1b[2J\x1b[H'
    + 'PS C:\\work> claude\r\n\r\n'
    + '   Faster                              Smarter\r\n'
    + '   low   medium   high   xhigh   max\r\n'
    + '\x1b[25l\x1b[?2004h';
  const out = [head];
  const words = ['xhigh', 'xHigh', 'xhIgh', 'XHIGH'];
  for (let i = 0; i < frames; i++) {
    out.push(`\x1b[4;28H\x1b[38;2;135;255;${i % 256}m${words[i % words.length]}\x1b[m`);
  }
  return out;
}

test('termfix: CSI 25 l/h becomes DECTCEM, also split across chunks', async () => {
  assert.equal(fixDectcem('a\x1b[25lb\x1b[25hc\x1b[?25l\x1b[250m'), 'a\x1b[?25lb\x1b[?25hc\x1b[?25l\x1b[250m');
  const f = createDectcemFix();
  const parts = ['x\x1b', '[', '2', '5', 'ly', '\x1b[2', 'J', '\x1b[25', 'h'];
  const out = parts.map((p) => f.push(p)).join('');
  assert.equal(out, 'x\x1b[?25ly\x1b[2J\x1b[?25h');
  f.push('\x1b[2');
  f.reset();
  assert.equal(f.push('5l'), '5l', 'reset drops the carry');

  // The live stream of the picker: without the fix xterm keeps showing its cursor.
  const raw = conptyPicker(5);
  assert.equal(hidden(await render(raw.join(''))), false, 'xterm ignores ANSI mode 25');
  const g = createDectcemFix();
  assert.equal(hidden(await render(raw.map((c) => g.push(c)))), true, 'fixed: hidden');
  // ConPTY paints a frame with a visible cursor as CSI 25 l … CSI ? 25 h: it stays visible.
  const h = createDectcemFix();
  assert.equal(hidden(await render(['\x1b[25l', 'abc', '\x1b[?25h'].map((c) => h.push(c)))), false);
});

test('termfix: prepareReplay cuts a wrapped head and hides the cursor of a Windows ring without DECTCEM', async () => {
  assert.equal(cleanHead('\x1b[mabc'), 0);
  assert.equal(cleanHead('135;255;0me\x1b[4;28Hx'), 11, 'up to the next ESC');
  assert.equal(cleanHead('tle text\x07rest\r\nnext'), 15, 'after the first line feed');
  assert.ok(hasDectcem('a\x1b[25l') && hasDectcem('\x1b[?25h') && !hasDectcem('\x1b[2J'));

  // The tail of the picker's stream: cut inside a truecolor SGR, no DECTCEM left in it.
  const all = conptyPicker(400).join('');
  let tail = all.slice(-6000);
  tail = tail.slice(tail.indexOf('\x1b[38;2;') + 9); // starts with "135;255;…m"
  assert.ok(!hasDectcem(tail));

  const plain = await render(tail);
  assert.equal(hidden(plain), false);
  assert.match(rowText(plain, 0), /^\d+;\d+;\d+m/, 'the cut parameters print as text');

  const fixed = await render(prepareReplay(tail, { windowsHost: true, wrapped: true }));
  assert.equal(hidden(fixed), true, 'Windows ring without DECTCEM: cursor hidden');
  assert.ok(!screen(fixed).some((r) => /\d;\d/.test(r)), screen(fixed).join('\n'));

  const unix = await render(prepareReplay(tail, { windowsHost: false, wrapped: true }));
  assert.equal(hidden(unix), false, 'only a Windows host');
  const shown = await render(prepareReplay(`${tail}\x1b[25lx\x1b[?25h`, { windowsHost: true, wrapped: true }));
  assert.equal(hidden(shown), false, 'a ring painted with a visible cursor keeps it');
  assert.equal(prepareReplay('', { windowsHost: true }), '');
  assert.equal(prepareReplay('hello', { windowsHost: false }), 'hello', 'short ring: untouched');
  // By default only a ring of the Node host's full 256 KiB counts as wrapped: a shorter one holds the
  // session's first line (a Unix login banner), which must stay.
  const body = '\x1b[1m$ \x1b[m' + 'y'.repeat(100 * 1024);
  const banner = 'Last login: today\r\n';
  assert.ok(prepareReplay(banner + body).startsWith(banner), 'not wrapped: the first line stays');
  const big = '5;0mtail\r\n' + 'é'.repeat(128 * 1024); // 256 KiB of UTF-8 in 128 Ki UTF-16 units
  assert.ok(prepareReplay(big).startsWith('é'), 'wrapped (UTF-8 bytes): the cut head goes');
});

test('ModeTracker: modes, ConPTY CSI 25 l, RIS, DECSTR, and the parser position', () => {
  const t = new ModeTracker();
  assert.equal(t.preamble(), '');
  t.feed('\x1b[?1049h\x1b[?1h\x1b=\x1b[?1000;1006h\x1b[?1004h\x1b[?2004h\x1b[5 q\x1b]0;title\x07\x1b[25l');
  assert.equal(t.preamble(), '\x1b[?1049h\x1b[?1h\x1b=\x1b[?1000h\x1b[?1006h\x1b[?1004h\x1b[?2004h\x1b[5 q\x1b[?25l');
  t.feed('\x1b[?1000l\x1b[?2004l\x1b[?1049l\x1b>');
  assert.equal(t.preamble(), '\x1b[?1h\x1b[?1006h\x1b[?1004h\x1b[5 q\x1b[?25l');
  t.feed('\x1b[!p');
  assert.equal(t.preamble(), '\x1b[?1006h\x1b[?1004h\x1b[5 q\x1b[?25h');
  t.feed('\x1bc');
  assert.equal(t.preamble(), '');
  // Split sequences and strings.
  t.feed('\x1b[?20');
  assert.equal(t.ground, false);
  t.feed('04h');
  assert.equal(t.ground, true);
  assert.equal(t.preamble(), '\x1b[?2004h');
  t.feed('\x1b]0;a [?25l inside a title');
  assert.equal(t.ground, false);
  assert.equal(t.preamble(), '\x1b[?2004h', 'an OSC string is not parsed for modes');
  t.feed(' too\x1b\\\x1b[?25l');
  assert.equal(t.ground, true);
  assert.equal(t.preamble(), '\x1b[?2004h\x1b[?25l');
  const c = new ModeTracker();
  c.feed('\x1b[38;2;1');
  assert.equal(c.feedUntilGround('35;255;0mrest'), 9);
  assert.equal(new ModeTracker().feedUntilGround('abc'), 0);
});

test('Scrollback.replay: the dropped modes first, never inside an escape sequence; equal to toString() before a wrap', async () => {
  const small = new Scrollback(1 << 20);
  for (const c of conptyPicker(20)) small.push(c);
  assert.equal(small.replay(), small.toString(), 'nothing dropped: unchanged');

  const full = conptyPicker(3000);
  const fullTerm = await render(full.map(fixDectcem).join(''));
  assert.equal(hidden(fullTerm), true);
  for (let limit = 4096; limit < 4096 + 48; limit++) {
    const sb = new Scrollback(limit);
    for (const c of full) sb.push(c);
    const replay = sb.replay();
    assert.ok(replay.startsWith('\x1b[?1004h\x1b[?2004h\x1b[?25l'), JSON.stringify(replay.slice(0, 40)));
    const t = await render(replay);
    assert.equal(hidden(t), true, `limit ${limit}: cursor hidden`);
    assert.equal(t.modes.bracketedPasteMode, true, `limit ${limit}: bracketed paste`);
    assert.equal(t.modes.sendFocusMode, true, `limit ${limit}: focus events`);
    assert.ok(!screen(t).some((r) => /\d;\d|\dm/.test(r)), `limit ${limit}: no cut parameters\n${screen(t).join('\n')}`);
    assert.equal(rowText(t, 3).slice(27, 32), rowText(fullTerm, 3).slice(27, 32), `limit ${limit}: the animated word`);
  }
});

test('ptycore buffer op: a wrapped ring replays with the cursor the program hid', async () => {
  const procs = [];
  const spawn = () => {
    const p = { pid: 5, onData: (cb) => (p.data = cb), onExit: () => {}, write() {}, resize() {}, kill() {} };
    procs.push(p);
    return p;
  };
  const core = createPtyCore({ spawn, log: quietLog, scrollbackBytes: 2048 });
  try {
    const s = core.handle('spawn', { shell: 'powershell.exe', cols: 80, rows: 12 });
    for (const c of conptyPicker(500)) procs[0].data(c);
    const { buffer } = core.handle('buffer', { sid: s.id });
    assert.ok(Buffer.byteLength(buffer) <= 2048 + 64, 'the ring plus a short preamble');
    const t = await render(buffer);
    assert.equal(hidden(t), true);
    assert.equal(t.modes.bracketedPasteMode, true);
  } finally {
    core.dispose();
  }
});

test('restore marker: a live view keeps its cursor after the old output (R3D1)', async () => {
  // ptyd's restore marker as crates/ptyd/src/seed.rs restore_reset and dormant.rs marker write it:
  // an ESC 7 before ESC[?1049l, as xterm.js brings back the saved cursor there on the main screen
  // too, and a view filled from a snapshot saved none (it would draw the marker at the top).
  const pre = '\x1b[?1l\x1b>\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[r\x1b[0m\x1b[?25h';
  const modes = '\x0f\x1b(B\x1b)B\x1b[4l\x1b[20l\x1b[?7h\x1b[?6l\x1b[?9l\x1b[?1005l\x1b[?1015l\x1b[?1007h';
  const pen = '\x0f\x1b(B\x1b)B\x1b[0m\x1b]8;;\x1b\\';
  const reset = `\x1b7\x1b[?1049l\x1b7${pre}${modes}\x1b8${pen}`;
  const rows = 12;
  const old = Array.from({ length: 30 }, (_, i) => `line ${i}`).join('\r\n');
  const marker = `${reset}\r\n\x1b[2m-- restarted --\x1b[22m\r\n${'\r\n'.repeat(rows)}`;
  // ConPTY's first ESC[2J after the restart: the old screen is in the scrollback by then.
  const t = await render([old, marker, '\x1b[2J'], 80, rows);
  const b = t.buffer.active;
  const all = Array.from({ length: b.length }, (_, y) => b.getLine(y).translateToString(true));
  const last = all.indexOf('line 29');
  assert.ok(last >= 0, `the old last line is kept\n${all.join('\n')}`);
  assert.equal(all[last + 1], '-- restarted --');
  for (const i of [0, 18, 19, 28]) assert.ok(all.includes(`line ${i}`), `line ${i}`);
});
