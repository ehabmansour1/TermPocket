// Conformance 74: a ptyd snapshot drawn by xterm.js equals the live stream drawn by xterm.js (m5 spec §11.6).
//   For every stream of fixtures/vtstreams.mjs: `termpocket-ptyd snapshot-file` prints {seq, snapshot};
//   xterm.js A is fed the raw stream; xterm.js B is reset, resized to the snapshot's size and fed `vt`.
//   Lines, cells (text, width, colours, attributes), the cursor, the active buffer and the input modes must match.
// This is the proof that what the phone and the desktop draw from a snapshot equals the live terminal.
// Needs TERMPOCKET_TEST_PTYD_BIN (cargo build -p termpocket-ptyd); no stack, pipe or config folder is used.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { createRequire } from 'node:module';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { STREAMS } from '../fixtures/vtstreams.mjs';

const require = createRequire(import.meta.url);
const { Terminal } = require('@xterm/headless');

const PTYD_BIN = process.env.TERMPOCKET_TEST_PTYD_BIN || '';
const SKIP = PTYD_BIN ? false : 'set TERMPOCKET_TEST_PTYD_BIN to the termpocket-ptyd binary (cargo build -p termpocket-ptyd)';

/** The history ptyd keeps per session (D6); xterm.js gets the same scrollback. */
const HISTORY = 3000;
/** The cap of a snapshot's `vt` (§3.4). */
const MAX_VT = 1 << 20;

const newTerminal = (cols, rows) => new Terminal({ cols, rows, scrollback: HISTORY, allowProposedApi: true });
const write = (term, data) => new Promise((resolve) => term.write(data, resolve));

/** Run `snapshot-file` on `data` and return its `{seq, snapshot}`. */
function snapshotFile(dir, s) {
  const file = path.join(dir, `${s.name.replace(/[^a-z0-9]+/gi, '-')}.bin`);
  fs.writeFileSync(file, s.data, 'utf8');
  const args = ['snapshot-file', '--in', file, '--cols', String(s.cols), '--rows', String(s.rows)];
  if (s.lines !== undefined) args.push('--lines', String(s.lines));
  if (s.resize) args.push('--resize', `${s.resize[0]}x${s.resize[1]}`);
  const r = spawnSync(PTYD_BIN, args, { encoding: 'utf8', maxBuffer: 64 * 1024 * 1024, timeout: 60_000, windowsHide: true });
  assert.equal(r.status, 0, `snapshot-file failed (${r.status}): ${r.stderr || r.error}`);
  const out = JSON.parse(r.stdout.trim());
  assert.equal(out.seq, Buffer.byteLength(s.data, 'utf8'), 'seq counts the bytes fed');
  return out;
}

/** Everything compared about one cell. An erased cell and a printed space are the same thing on screen. */
function cellOf(line, x, nullCell) {
  const c = line.getCell(x, nullCell);
  if (!c) return null;
  return {
    ch: c.getChars() || ' ',
    w: c.getWidth(),
    fg: [c.getFgColorMode(), c.getFgColor()],
    bg: [c.getBgColorMode(), c.getBgColor()],
    bold: !!c.isBold(),
    italic: !!c.isItalic(),
    underline: !!c.isUnderline(),
    inverse: !!c.isInverse(),
    dim: !!c.isDim(),
    strike: !!c.isStrikethrough(),
  };
}

/**
 * The text of a line without trailing blanks. translateToString(true) keeps printed trailing spaces (`$ `) but
 * drops erased cells, and the snapshot leaves out trailing default blanks of either kind.
 */
const textOf = (line) => line.translateToString(true).replace(/ +$/, '');

/** The input modes a snapshot restores (and xterm.js reports). */
function modesOf(term) {
  const m = term.modes;
  return {
    applicationCursorKeysMode: m.applicationCursorKeysMode,
    applicationKeypadMode: m.applicationKeypadMode,
    bracketedPasteMode: m.bracketedPasteMode,
    mouseTrackingMode: m.mouseTrackingMode,
    insertMode: m.insertMode,
    originMode: m.originMode,
    sendFocusMode: m.sendFocusMode,
    wraparoundMode: m.wraparoundMode,
  };
}

/**
 * A and B show the same thing. B may hold fewer history lines (`--lines`, the 1 MiB cap), so lines are
 * matched from the bottom of the buffers.
 */
function assertSameScreen(a, b, what, { capped = false } = {}) {
  const ba = a.buffer.active;
  const bb = b.buffer.active;
  assert.equal(bb.type, ba.type, `${what}: active buffer`);
  if (capped) assert.ok(bb.length <= ba.length, `${what}: B holds more lines than A`);
  else assert.equal(bb.length, ba.length, `${what}: lines in the buffer`);
  const nullA = a.buffer.active.getNullCell();
  const nullB = b.buffer.active.getNullCell();
  const cols = a.cols;
  for (let k = 1; k <= bb.length; k++) {
    const la = ba.getLine(ba.length - k);
    const lb = bb.getLine(bb.length - k);
    const where = `${what}: line ${bb.length - k} (from the bottom: ${k})`;
    assert.equal(textOf(lb), textOf(la), `${where}: text`);
    // The top line of a capped snapshot may continue a dropped one.
    if (!(capped && k === bb.length)) assert.equal(lb.isWrapped, la.isWrapped, `${where}: wrapped`);
    for (let x = 0; x < cols; x++) {
      assert.deepEqual(cellOf(lb, x, nullB), cellOf(la, x, nullA), `${where}, column ${x}`);
    }
  }
  assert.equal(bb.cursorX, ba.cursorX, `${what}: cursor x`);
  assert.equal(bb.cursorY, ba.cursorY, `${what}: cursor y`);
  assert.deepEqual(modesOf(b), modesOf(a), `${what}: modes`);
}

/** The text of the logical lines (soft-wrapped rows joined), empty ones dropped. */
function logicalLines(term) {
  const buf = term.buffer.active;
  const out = [];
  for (let y = 0; y < buf.length; y++) {
    const line = buf.getLine(y);
    const text = line.translateToString(false);
    if (line.isWrapped && out.length) out[out.length - 1] += text;
    else out.push(text);
  }
  return out.map((l) => l.trimEnd()).filter((l) => l !== '');
}

describe('74 snapshot <-> xterm.js', { skip: SKIP }, () => {
  let dir;

  before(() => {
    dir = fs.mkdtempSync(path.join(os.tmpdir(), 'tp-74-'));
  });

  after(() => {
    if (dir) fs.rmSync(dir, { recursive: true, force: true });
  });

  for (const s of STREAMS) {
    test(s.name, async () => {
      const { snapshot } = snapshotFile(dir, s);
      assert.equal(typeof snapshot.vt, 'string');
      assert.ok(Buffer.byteLength(snapshot.vt, 'utf8') <= MAX_VT, 'vt stays within 1 MiB');
      const [cols, rows] = s.resize || [s.cols, s.rows];
      assert.equal(snapshot.cols, cols);
      assert.equal(snapshot.rows, rows);

      // A: the live stream.
      const a = newTerminal(s.cols, s.rows);
      await write(a, s.data);
      if (s.resize) a.resize(cols, rows);

      // B: what a client that attaches late does with the snapshot.
      const b = newTerminal(80, 24);
      b.reset();
      b.resize(snapshot.cols, snapshot.rows);
      await write(b, snapshot.vt);

      try {
        if (s.logical) {
          assert.deepEqual(logicalLines(b), logicalLines(a), 'logical lines');
          return;
        }
        assert.equal(snapshot.alt, a.buffer.active.type === 'alternate', 'snapshot.alt');
        assert.equal(snapshot.cursor.x, Math.min(a.buffer.active.cursorX, cols - 1), 'snapshot.cursor.x');
        assert.equal(snapshot.cursor.y, a.buffer.active.cursorY, 'snapshot.cursor.y');
        if (!snapshot.alt) {
          assert.equal(snapshot.lines, b.buffer.active.length - rows, 'snapshot.lines = the history B received');
          if (s.lines !== undefined) assert.equal(snapshot.lines, s.lines);
        }
        assertSameScreen(a, b, 'after the snapshot', { capped: Boolean(s.capped) || s.lines !== undefined });
        if (s.after !== undefined) {
          await write(a, s.after);
          await write(b, s.after);
          assertSameScreen(a, b, 'after more output', { capped: Boolean(s.capped) || s.lines !== undefined });
        }
      } finally {
        a.dispose();
        b.dispose();
      }
    });
  }
});
