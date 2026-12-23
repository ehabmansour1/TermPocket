// Arabic / RTL display (web/js/bidi.js, web/js/rtlview.js; spec B): the per-row BiDi reorder,
// Arabic shaping with presentation forms, cursor mapping, the colour resolver, and the overlay
// driven by a real @xterm/headless buffer with a tiny fake DOM. No browser.
import test from 'node:test';
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

import {
  hasRtl, layoutRow, shape, cursorVisual, bidiClass, joiningType, presentationForms, resolveLevels, reorder,
  mirrorOf, L, R, AL, EN, AN, ON, WS, NSM, CS, ES, ET,
} from '../../web/js/bidi.js';
import {
  attachRtl, buildPalette, resolveCellStyle, readLine, rtlModeFor, getRtlSetting, setRtlSetting, toggleRtlSetting,
  onRtlSettingChange, RTL_MENU_LABEL, RTL_TOOLTIP, windowsPtyOf, isWindowsSession, claudeRunningIn, rtlInputs,
  isClaudeTitle, screenSays,
} from '../../web/js/rtlview.js';

const require = createRequire(import.meta.url);
const { Terminal: Headless } = require('@xterm/headless');

/* ------------------------------------------------------------------ helpers */

/** One cell per code point (combining marks join the previous cell, like xterm). */
function cellsOf(s, { blankSpaces = false } = {}) {
  const out = [];
  for (const ch of s) {
    const cp = ch.codePointAt(0);
    if (out.length && bidiClass(cp) === NSM) { out[out.length - 1].ch += ch; continue; }
    if (isWide(cp)) { out.push({ ch, w: 2 }, { ch: '', w: 0 }); continue; }
    out.push({ ch: ch === ' ' && blankSpaces ? '' : ch, w: 1 });
  }
  return out;
}
const isWide = (cp) => (cp >= 0x4E00 && cp <= 0x9FFF) || (cp >= 0x3040 && cp <= 0x30FF) || (cp >= 0xAC00 && cp <= 0xD7A3);
const pad = (cells, n) => { while (cells.length < n) cells.push({ ch: '', w: 1 }); return cells; };
const text = (layout) => layout.visual.map((v) => (v.w === 0 ? '' : (v.ch || ' '))).join('');
const hex = (s) => [...s].map((c) => c.codePointAt(0).toString(16).toUpperCase().padStart(4, '0')).join(' ');
const nfkc = (s) => s.normalize('NFKC');
/** Undo shaping, for comparing order: presentation forms back to the base letters. */
const base = (s) => [...s].map((c) => { const cp = c.codePointAt(0); return (cp >= 0xFB50 && cp <= 0xFEFF) ? nfkc(c) : c; }).join('');
const rev = (s) => [...s].reverse().join('');

function assertInverse(layout, n) {
  assert.equal(layout.v2l.length, n);
  assert.equal(layout.l2v.length, n);
  for (let v = 0; v < n; v++) assert.equal(layout.l2v[layout.v2l[v]], v, `l2v(v2l(${v}))`);
  for (let x = 0; x < n; x++) assert.equal(layout.v2l[layout.l2v[x]], x, `v2l(l2v(${x}))`);
  const seen = new Set(layout.v2l);
  assert.equal(seen.size, n, 'v2l is a permutation');
}

/* ------------------------------------------------------------------ fast path */

test('bidi: no RTL text → hasRtl false and layoutRow null', () => {
  assert.equal(hasRtl('ls -la 123'), false);
  assert.equal(hasRtl(''), false);
  assert.equal(hasRtl(null), false);
  assert.equal(layoutRow(cellsOf('ls -la 123')), null);
  assert.equal(layoutRow(cellsOf('│ box ─ 中文 ⠋')), null);
  assert.equal(layoutRow([]), null);
  assert.equal(hasRtl('abc مرحبا'), true);
  assert.equal(hasRtl('שלום'), true);
  assert.equal(hasRtl('\uFEB3'), true, 'presentation forms count');
  assert.equal(hasRtl('\u{10900}'), true, 'supplementary RTL (Phoenician)');
});

test('bidi: mode off → null even with Arabic', () => {
  assert.equal(layoutRow(cellsOf('مرحبا'), { mode: 'off' }), null);
});

/* ------------------------------------------------------------------ classes */

test('bidi: classes of common characters', () => {
  assert.equal(bidiClass('a'.codePointAt(0)), L);
  assert.equal(bidiClass('ש'.codePointAt(0)), R);
  assert.equal(bidiClass('م'.codePointAt(0)), AL);
  assert.equal(bidiClass('1'.codePointAt(0)), EN);
  assert.equal(bidiClass('۱'.codePointAt(0)), EN, 'Extended Arabic-Indic (Persian) digits are EN');
  assert.equal(bidiClass('١'.codePointAt(0)), AN, 'Arabic-Indic digits are AN');
  assert.equal(bidiClass(0x064E), NSM, 'fatha');
  assert.equal(bidiClass(0x2502), ON, 'box drawing │');
  assert.equal(bidiClass(0x2800), L, 'Braille spinner');
  assert.equal(bidiClass(0x20), WS);
  assert.equal(bidiClass('+'.codePointAt(0)), ES);
  assert.equal(bidiClass('%'.codePointAt(0)), ET);
  assert.equal(bidiClass(','.codePointAt(0)), CS);
  assert.equal(bidiClass(0x4E2D), L, 'CJK');
  assert.equal(bidiClass(0x202E), ON, 'explicit overrides are treated as neutrals');
  assert.equal(mirrorOf('('), ')');
  assert.equal(mirrorOf('»'), '«');
  assert.equal(mirrorOf('a'), null);
});

test('bidi: resolveLevels / reorder on class sequences', () => {
  // L WS R R WS L → 0 0 1 1 0 0 ; order swaps the R pair
  const lv = resolveLevels([L, WS, AL, AL, WS, L]);
  assert.deepEqual([...lv], [0, 0, 1, 1, 0, 0]);
  assert.deepEqual(reorder(lv), [0, 1, 3, 2, 4, 5]);
  // R WS EN EN WS R: the numbers are level 2, the spaces join the RTL run
  const lv2 = resolveLevels([AL, WS, EN, EN, WS, AL]);
  assert.deepEqual([...lv2], [1, 1, 2, 2, 1, 1]);
  assert.deepEqual(reorder(lv2), [5, 4, 2, 3, 1, 0]);
  // W2: EN after AL becomes AN; W4: CS between ENs
  assert.deepEqual([...resolveLevels([EN, CS, EN])], [0, 0, 0]);
  // L1: trailing whitespace goes back to level 0
  assert.deepEqual([...resolveLevels([AL, WS, AL, WS, WS])], [1, 1, 1, 0, 0]);
});

/* ------------------------------------------------------------------ reorder */

test('bidi: "hello مرحبا world" → the RTL run is reversed and shaped, the rest stays', () => {
  const s = 'hello مرحبا world';
  const cells = cellsOf(s);
  const l = layoutRow(cells);
  assert.ok(l);
  assertInverse(l, cells.length);
  const t = text(l);
  assert.equal(t.slice(0, 6), 'hello ');
  assert.equal(t.slice(11), ' world');
  assert.equal(base(t.slice(6, 11)), rev('مرحبا'));
  assert.equal(hex(t.slice(6, 11)), hex(rev(shape('مرحبا'))));
  // the Arabic letters are marked rtl, the Latin ones not
  assert.equal(l.visual[6].rtl, true);
  assert.equal(l.visual[0].rtl, false);
  // mapping: logical 6 (م) is shown at visual 10
  assert.equal(l.l2v[6], 10);
  assert.equal(l.v2l[10], 6);
  assert.equal(l.l2v[0], 0);
  assert.equal(l.l2v[16], 16);
});

test('bidi: "عدد 123 ملفات" → RTL runs reversed, 123 stays left to right inside them', () => {
  const s = 'عدد 123 ملفات';
  const cells = cellsOf(s);
  const l = layoutRow(cells);
  assertInverse(l, cells.length);
  const t = base(text(l));
  assert.equal(t, rev('ملفات') + ' 123 ' + rev('عدد'));
  assert.ok(t.includes('123'), 'digits keep their order');
  // logical "1" (col 4) lands before "2" (col 5) visually
  assert.ok(l.l2v[4] < l.l2v[5] && l.l2v[5] < l.l2v[6]);
});

test('bidi: Arabic-Indic and Persian digits inside Arabic text', () => {
  const t1 = base(text(layoutRow(cellsOf('عدد ١٢٣ ملف'))));
  assert.equal(t1, rev('ملف') + ' ١٢٣ ' + rev('عدد'));
  const t2 = base(text(layoutRow(cellsOf('سال ۱۴۰۲ است'))));
  assert.equal(t2, rev('است') + ' ۱۴۰۲ ' + rev('سال'));
});

test('bidi: numbers with separators and signs stay one LTR number', () => {
  const t = base(text(layoutRow(cellsOf('السعر 1,250.50 دولار'))));
  assert.equal(t, rev('دولار') + ' 1,250.50 ' + rev('السعر'));
  // W2: digits after Arabic letters are AN, so "%" is a neutral that joins the RTL run and is
  // shown on the left of the number, as in any UBA implementation.
  const t2 = base(text(layoutRow(cellsOf('نسبة 50% فقط'))));
  assert.equal(t2, rev('فقط') + ' %50 ' + rev('نسبة'));
  // after Latin text, "%" stays with the number (W5)
  assert.equal(base(text(layoutRow(cellsOf('cpu 50% حمل')))), 'cpu 50% ' + rev('حمل'));
});

test('bidi: brackets in an LTR paragraph do not move; brackets resolved to R are mirrored', () => {
  const s = '(مرحبا)';
  const l = layoutRow(cellsOf(s));
  const t = text(l);
  assert.equal(t[0], '(');
  assert.equal(t[6], ')');
  assert.equal(l.visual[0].mirrored, false);
  assert.equal(base(t.slice(1, 6)), rev('مرحبا'));

  // "مرحبا (عالم) يا": both brackets sit between RTL letters → R → reversed and mirrored,
  // so the visual text still reads "(…)" with the opening bracket on the right of the word.
  const s2 = 'مرحبا (عالم) يا';
  const l2 = layoutRow(cellsOf(s2));
  assertInverse(l2, [...s2].length);
  const t2 = text(l2);
  assert.equal(base(t2), rev('يا') + ' (' + rev('عالم') + ') ' + rev('مرحبا'));
  const open = l2.visual.find((v) => v.logical === 6); // logical "("
  assert.equal(open.mirrored, true);
  assert.equal(open.ch, ')');
  // mixed: «» around Arabic in an RTL sentence
  const t3 = base(text(layoutRow(cellsOf('قال «نعم» له'))));
  assert.equal(t3, rev('له') + ' «' + rev('نعم') + '» ' + rev('قال'));
});

test('bidi: N0 bracket pairs: a pair that ends the Arabic text stays balanced', () => {
  // ")" is followed by the end of the row (L), so without N0 it would stay LTR and the visual text
  // would read "…) …)". N0: R inside, R before the "(" → both R, reversed and mirrored.
  const s = 'مرحبا (عالم)';
  const l = layoutRow(cellsOf(s));
  assertInverse(l, [...s].length);
  assert.equal(base(text(l)), '(' + rev('عالم') + ') ' + rev('مرحبا'));
  assert.equal(l.visual[0].logical, 11, 'the logical ")" is drawn first, mirrored to "("');
  assert.equal(l.visual[0].mirrored, true);
  // a label in brackets at the start of an Arabic message: context is the row start (L) → L
  assert.equal(base(text(layoutRow(cellsOf('[خطأ] فشل')))), '[' + rev('خطأ') + '] ' + rev('فشل'));
  // a number in brackets inside Arabic text (AN/EN count as R)
  assert.equal(base(text(layoutRow(cellsOf('الإصدار (2.1)')))), '(2.1) ' + rev('الإصدار'));
  // Latin inside the pair → the paragraph direction, nothing moves
  assert.equal(base(text(layoutRow(cellsOf('مرحبا (ok)')))), rev('مرحبا') + ' (ok)');
  // Hebrew too
  assert.equal(text(layoutRow(cellsOf('שלום (עולם)'))), '(' + rev('עולם') + ') ' + rev('שלום'));
  // unmatched brackets are plain neutrals
  assert.equal(base(text(layoutRow(cellsOf('abc (مرحبا')))), 'abc (' + rev('مرحبا'));
});

test('bidi: real sentences mixing Arabic, English, numbers and punctuation', () => {
  const t = (s) => base(text(layoutRow(cellsOf(s))));
  assert.equal(t('تم حفظ الملف config.json بنجاح'), rev('تم حفظ الملف') + ' config.json ' + rev('بنجاح'));
  assert.equal(t('الإصدار 2.1.74 متاح'), rev('متاح') + ' 2.1.74 ' + rev('الإصدار'));
  assert.equal(t('كيف حالك؟'), rev('كيف حالك؟'));
  assert.equal(t('> اكتب: npm install'), '> ' + rev('اكتب') + ': npm install');
  assert.equal(t('عدد الملفات: ٣ من 10'), '10 ' + rev('من') + ' ٣ :' + rev('الملفات') + ' ' + rev('عدد'));
});

test('bidi: mixed English inside Arabic keeps the English word LTR (paragraph level 0)', () => {
  // the row is an LTR paragraph: each RTL run is reversed in place, runs keep their order
  const t = base(text(layoutRow(cellsOf('افتح ملف README الآن'))));
  assert.equal(t, rev('افتح ملف') + ' README ' + rev('الآن'));
});

test('bidi: Hebrew is reordered and not shaped', () => {
  const l = layoutRow(cellsOf('git שלום ok'));
  assert.equal(text(l), 'git ' + rev('שלום') + ' ok');
});

test('bidi: box rows keep both │ in place', () => {
  const s = '│ مرحبا │';
  const l = layoutRow(cellsOf(s));
  const t = text(l);
  assert.equal(t[0], '│');
  assert.equal(t[t.length - 1], '│');
  assert.equal(base(t), '│ ' + rev('مرحبا') + ' │');
  // a padded Claude-style box row with blank cells after it
  const cells = pad(cellsOf('│ مرحبا بالعالم        │'), 40);
  const l2 = layoutRow(cells);
  assert.equal(l2.l2v[0], 0);
  const last = [...'│ مرحبا بالعالم        │'].length - 1;
  assert.equal(l2.l2v[last], last);
  assert.equal(base(text(l2).slice(2, 15)), rev('مرحبا بالعالم'));
  // a border made of box drawing
  assert.equal(layoutRow(cellsOf('╭────────╮')), null);
});

test('bidi: trailing blank cells stay at the end', () => {
  const cells = pad(cellsOf('$ مرحبا'), 20);
  const l = layoutRow(cells);
  for (let x = 7; x < 20; x++) assert.equal(l.l2v[x], x);
  assertInverse(l, 20);
});

/* ------------------------------------------------------------------ shaping */

test('shape: "سلام" → FEB3 FEE0 FE8E FEE1 (alef breaks the join, meem isolated)', () => {
  assert.equal(hex(shape('سلام')), 'FEB3 FEE0 FE8E FEE1');
});

test('shape: lam-alef stays two cells (no ligature)', () => {
  assert.equal(hex(shape('لا')), 'FEDF FE8E');
  assert.equal(hex(shape('سلا')), 'FEB3 FEE0 FE8E', 'medial lam + final alef');
  const l = layoutRow(cellsOf('لا'));
  assert.equal(l.visual.length, 2);
  assert.equal(hex(text(l)), 'FE8E FEDF', 'visual: alef left, lam right');
  assert.ok(!text(l).includes('\uFEFB'), 'no lam-alef ligature');
});

test('shape: forms of a dual-joining letter, hamza, tatweel', () => {
  assert.equal(hex(shape('ببب')), 'FE91 FE92 FE90');
  assert.equal(hex(shape('ب')), 'FE8F');
  assert.equal(hex(shape('ءب')), 'FE80 FE8F', 'hamza never joins');
  assert.equal(hex(shape('بـب')), 'FE91 0640 FE90', 'tatweel joins on both sides');
  assert.equal(hex(shape('دب')), 'FEA9 FE8F', 'dal does not join to the next letter');
  assert.equal(hex(shape('بد')), 'FE91 FEAA');
  assert.equal(hex(shape('a ب')), '0061 0020 FE8F');
});

test('shape: harakat stay with their letters and do not break the join', () => {
  const s = 'مُحَمَّد';
  const out = shape(s);
  // m-u h-a m-a-shadda d → initial, medial, medial, final
  assert.equal(hex(out), 'FEE3 064F FEA4 064E FEE4 064E 0651 FEAA');
  const cells = cellsOf(s);
  assert.equal(cells.length, 4, 'four cells: marks are in their base cells');
  const l = layoutRow(cells);
  assert.equal(l.visual.length, 4);
  // visual order: dal, meem+fatha+shadda, hah+fatha, meem+damma
  assert.deepEqual(l.visual.map((v) => hex(v.ch)), ['FEAA', 'FEE4 064E 0651', 'FEA4 064E', 'FEE3 064F']);
  shape(['م', 'ُ']); // an array input works too
  assert.deepEqual(shape(['ب', 'ب']).map(hex), ['FE91', 'FE90']);
});

test('shape: Persian "پیگیری" uses the Forms-A shapes', () => {
  assert.equal(hex(shape('پیگیری')), 'FB58 FBFF FB95 FBFF FEAE FBFC');
  assert.equal(hex(shape('چک')), 'FB7C FB8F');
  assert.equal(hex(shape('ژ')), 'FB8A');
  assert.equal(hex(shape('ہھے')), 'FBA8 FBAD FBAF');
  assert.equal(joiningType(0x0698), 'R');
  assert.equal(joiningType(0x064E), 'T');
  assert.equal(joiningType(0x0041), 'X');
});

test('shape: non-joining letters, punctuation and ZWNJ / ZWJ kept in the previous cell', () => {
  // the six non-joining letters ا د ذ ر ز و end a join: the letter after them starts again
  for (const ch of 'ادذرزو') {
    const out = [...shape('ب' + ch + 'ب')].map((c) => c.codePointAt(0));
    assert.equal(out[0], 0xFE91, `initial beh before ${ch}`);
    assert.equal(out[2], 0xFE8F, `isolated beh after ${ch}`);
  }
  // Kurdish ae (U+06D5, right-joining, no forms here) and the Urdu full stop (not a letter)
  assert.equal(hex(shape('بەب')), 'FE91 06D5 FE8F');
  assert.equal(hex(shape('ب۔')), 'FE8F 06D4');
  assert.equal(joiningType(0x06D4), 'U');
  assert.equal(joiningType(0x06D5), 'R');
  assert.equal(hex(shape('كيف؟')), 'FEDB FEF4 FED2 061F');
  // xterm keeps U+200C / U+200D in the cell before it: the cluster must still cut / force the join
  const cells = [{ ch: 'م', w: 1 }, { ch: 'ی\u200C', w: 1 }, { ch: 'خ', w: 1 }, { ch: 'و', w: 1 }];
  assert.deepEqual(shape(cells.map((c) => c.ch)).map(hex), ['FEE3', 'FBFD 200C', 'FEA7', 'FEEE']);
  assert.equal(hex(shape('ب\u200D')), 'FE91 200D', 'ZWJ forces the joining form');
  assert.deepEqual(shape(['x\u200D', 'ب']).map(hex), ['0078 200D', 'FE90']);
  const l = layoutRow(cells);
  assert.equal(hex(text(l)), 'FEEE FEA7 FBFD 200C FEE3');
});

test('shape: every presentation form in the table decomposes (NFKC) to its letter', () => {
  let count = 0;
  for (let cp = 0x0600; cp <= 0x06FF; cp++) {
    const f = presentationForms(cp);
    if (!f) continue;
    for (const g of f) {
      if (!g) continue;
      assert.equal(nfkc(String.fromCodePoint(g)), String.fromCodePoint(cp), `U+${g.toString(16)} ↔ U+${cp.toString(16)}`);
      count++;
    }
  }
  assert.ok(count > 150, `checked ${count} forms`);
});

/* ------------------------------------------------------------------ wide cells */

test('bidi: wide CJK cells next to Arabic keep their two columns together', () => {
  const cells = cellsOf('中文 مرحبا 日本');
  assert.equal(cells[0].w, 2);
  assert.equal(cells[1].w, 0);
  const l = layoutRow(cells);
  assertInverse(l, cells.length);
  // the wide cells stay where they are (LTR), each followed by its continuation column
  assert.equal(l.visual[0].ch, '中'); assert.equal(l.visual[0].w, 2);
  assert.equal(l.visual[1].w, 0); assert.equal(l.visual[1].logical, 1);
  assert.equal(l.visual[2].ch, '文');
  // Arabic reversed between them
  assert.equal(base(text(l)), '中文 ' + rev('مرحبا') + ' 日本');
  // inside an RTL run a wide cell is moved as one unit
  const cells2 = cellsOf('مر 中 حبا');
  const l2 = layoutRow(cells2);
  assertInverse(l2, cells2.length);
  const wi = l2.visual.findIndex((v) => v.ch === '中');
  assert.equal(l2.visual[wi].w, 2);
  assert.equal(l2.visual[wi + 1].w, 0);
  assert.equal(l2.visual[wi + 1].logical, l2.visual[wi].logical + 1);
});

/* ------------------------------------------------------------------ cursor */

test('cursor: inside a run → l2v; after an RTL run at the end → the run\'s left edge; LTR → identity', () => {
  const cells = pad(cellsOf('ab مرحبا'), 20);
  const l = layoutRow(cells);
  // in the middle of the run
  assert.equal(cursorVisual(l, 4), l.l2v[4]);
  assert.equal(cursorVisual(l.l2v, l, 4), l.l2v[4], 'spec argument order');
  // right after the run at the end of the text: the run's left edge (col 3)
  assert.equal(cursorVisual(l, 8), 3);
  // after a space typed after the run: still the left edge
  const l2 = layoutRow(pad(cellsOf('ab مرحبا ', { blankSpaces: true }), 20));
  assert.equal(cursorVisual(l2, 9), 3);
  // in LTR text: identity
  assert.equal(cursorVisual(l, 1), 1);
  assert.equal(cursorVisual(l, 0), 0);
  // no layout: identity
  assert.equal(cursorVisual(null, 7), 7);
  // past the row: clamped
  assert.equal(cursorVisual(l, 99) <= 19, true);
  // after an LTR word that follows the Arabic: identity
  const l3 = layoutRow(pad(cellsOf('مرحبا ok'), 12));
  assert.equal(cursorVisual(l3, 8), 8);
  // a number ending the RTL run belongs to it
  const l4 = layoutRow(pad(cellsOf('عدد 12'), 10));
  assert.equal(cursorVisual(l4, 6), 0);
});

/* ------------------------------------------------------------------ visual mode */

test('mode visual: no reordering, letters joined right to left', () => {
  // the program already reversed "سلام" → "مالس" in visual order
  const vis = rev('سلام');
  const l = layoutRow(cellsOf('> ' + vis), { mode: 'visual' });
  assert.ok(l);
  for (let i = 0; i < l.v2l.length; i++) assert.equal(l.v2l[i], i, 'v2l is the identity');
  const t = text(l);
  assert.equal(t.slice(0, 2), '> ');
  // reading right to left: seen (initial) at the right edge, meem isolated at the left
  assert.equal(hex(t.slice(2)), hex(rev(shape('سلام'))));
  assert.equal(hex(t.slice(2)), 'FEE1 FE8E FEE0 FEB3');
  // cursor is not moved in visual mode
  assert.equal(cursorVisual(l, 4), 4);
  assert.equal(cursorVisual(l, 6), 5, 'clamped to the row');
  // brackets are not mirrored in visual mode
  const lb = layoutRow(cellsOf('(' + rev('مرحبا') + ')'), { mode: 'visual' });
  assert.equal(text(lb)[0], '(');
  assert.equal(lb.visual[0].mirrored, false);
  // Hebrew only: nothing to shape, nothing moves → null
  assert.equal(layoutRow(cellsOf('שלום'), { mode: 'visual' }), null);
});

// Rows captured from claude.exe 2.x through ConPTY (raw bytes): Claude already sends visual order.
const CLAUDE_ROW_1 = ' abc مكيلع مالسلا';            // typed: "السلام عليكم abc" (base RTL)
const CLAUDE_ROW_2 = 'echo 123 ملاعلاب ابحرم';       // typed: "!echo مرحبا بالعالم 123" (base LTR)
/** Read a layout's cells right to left and undo the shaping: what an Arabic reader reads. */
const readRtl = (l) => base(rev(text(l)));

test('Claude Code rows (captured): mode visual joins the words in place, implicit reverses them', () => {
  const l1 = layoutRow(cellsOf(CLAUDE_ROW_1), { mode: 'visual' });
  assert.ok(l1);
  for (let i = 0; i < l1.v2l.length; i++) assert.equal(l1.v2l[i], i, 'nothing moves');
  assert.equal(readRtl(l1), 'السلام عليكم cba ');
  // each word is joined right to left: its cells, read right to left, are shape(word)
  assert.equal(hex(rev(text(l1).slice(5, 10))), hex(shape('عليكم')));
  assert.equal(hex(rev(text(l1).slice(11))), hex(shape('السلام')));
  assert.equal(hex(text(l1)), '0020 0061 0062 0063 0020 FEE2 FEDC FEF4 FEE0 FECB 0020 FEE1 FE8E FEE0 FEB4 FEDF FE8D');
  assert.ok(l1.visual.every((v) => !v.mirrored));

  const l2 = layoutRow(cellsOf(CLAUDE_ROW_2), { mode: 'visual' });
  assert.equal(text(l2).slice(0, 9), 'echo 123 ', 'the LTR part and the number stay as drawn');
  assert.equal(hex(rev(text(l2).slice(9, 16))), hex(shape('بالعالم')));
  assert.equal(hex(rev(text(l2).slice(17))), hex(shape('مرحبا')));
  assert.equal(readRtl(l2), 'مرحبا بالعالم 321 ohce');

  // the cursor stays where Claude put it (its input caret)
  for (const x of [0, 5, 10, 16]) assert.equal(cursorVisual(l1, x), x);
  assert.equal(cursorVisual(l1, CLAUDE_ROW_1.length), CLAUDE_ROW_1.length - 1, 'clamped to the row');

  // the bug: laid out 'implicit', Claude's text is reversed a second time
  assert.equal(readRtl(layoutRow(cellsOf(CLAUDE_ROW_1), { mode: 'implicit' })), 'مكيلع مالسلا cba ');
  assert.equal(readRtl(layoutRow(cellsOf(CLAUDE_ROW_2), { mode: 'implicit' })), 'ملاعلاب ابحرم 321 ohce');
});

test('rtlview: Windows host and Claude detection (sys.info, Session, titles, footer)', () => {
  // sys.info: Windows by platform or os; a Mac ("Darwin …") is not Windows
  assert.deepEqual(windowsPtyOf({ os: 'Windows 10 Enterprise LTSC 2021', release: '10.0.19044' }), { backend: 'conpty', buildNumber: 19044 });
  assert.deepEqual(windowsPtyOf({ os: 'Windows_NT', release: '10.0.22631' }), { backend: 'conpty', buildNumber: 22631 });
  assert.deepEqual(windowsPtyOf({ release: '10.0.19045' }), { backend: 'conpty', buildNumber: 19045 }, 'old Windows-only host');
  assert.equal(windowsPtyOf({ os: 'Darwin Kernel Version 23.1.0: Mon Oct 9', release: '23.1.0' }), null);
  assert.equal(windowsPtyOf({ os: 'Windows 11 Pro', release: '10.0.22631' }, 'darwin'), null, 'the platform decides');
  assert.deepEqual(windowsPtyOf({ os: 'x', release: '10.0.26100' }, 'win32'), { backend: 'conpty', buildNumber: 26100 });
  assert.equal(windowsPtyOf({ os: '#1 SMP Linux', release: '6.8.0' }), null);
  assert.equal(windowsPtyOf(null), null);

  // Session: Windows before sys.info answers
  assert.equal(isWindowsSession({ conpty: 'bundled' }), true);
  assert.equal(isWindowsSession({ shell: 'C:\\Program Files\\Git\\bin\\bash.exe' }), true);
  assert.equal(isWindowsSession({ shell: 'powershell.exe' }), true);
  assert.equal(isWindowsSession({ shell: 'bash', cwd: 'E:\\projects' }), true);
  assert.equal(isWindowsSession({ shell: '/bin/zsh', cwd: '/Users/a' }), false);
  assert.equal(isWindowsSession(null), false);

  assert.equal(claudeRunningIn({ claude: { running: true } }), true);
  assert.equal(claudeRunningIn({ claude: { running: false } }), false);
  assert.equal(claudeRunningIn({ claude: null, programTitle: 'Claude Code' }), true);
  assert.equal(claudeRunningIn({ claude: { running: true }, exited: true }), false);
  assert.equal(claudeRunningIn(undefined), false);

  // titles Claude Code sets
  for (const t of ['✳ Claude Code', '✳ Fix Arabic', '⠐ Fix Arabic', '⠂ Fix Arabic', '✶ x', 'Claude Code', 'claude']) {
    assert.equal(isClaudeTitle(t), true, t);
  }
  for (const t of ['MINGW64:/e/projects', 'C:\\Windows\\System32\\cmd.exe', 'Windows PowerShell', 'claudette', 'vim x', '']) {
    assert.equal(isClaudeTitle(t), false, t);
  }

  // the footer under the cursor; a shell prompt on the cursor row
  assert.equal(screenSays(['> ' + CLAUDE_ROW_1, '────', '  ? for shortcuts']), 'claude');
  assert.equal(screenSays(['> x', '  ⏵⏵ bypass permissions on (shift+tab to cycle)']), 'claude');
  assert.equal(screenSays(['PS C:\\Users\\a> ', '']), 'shell');
  assert.equal(screenSays(['C:\\Users\\a>dir']), 'shell');
  assert.equal(screenSays(['$ ']), 'shell');
  assert.equal(screenSays(['> ' + CLAUDE_ROW_1, '']), null);
  assert.equal(screenSays([]), null);

  // the mode rule with hints
  const auto = { setting: 'auto' };
  assert.equal(rtlModeFor({ ...auto, windowsHost: true, claudeRunning: false, claudeHint: { claudeTitle: true } }), 'visual');
  assert.equal(rtlModeFor({ ...auto, windowsHost: true, claudeHint: { claudeScreen: true } }), 'visual');
  assert.equal(rtlModeFor({ ...auto, windowsHost: true, claudeHint: true }), 'visual');
  assert.equal(rtlModeFor({ ...auto, windowsHost: true, claudeHint: { claudeTitle: false, claudeScreen: false } }), 'implicit');
  assert.equal(rtlModeFor({ ...auto, windowsHost: false, claudeHint: { claudeTitle: true } }), 'implicit', 'Claude on a Mac sends logical order');
  // rtlInputs: a Git Bash session the host did not see Claude in, before sys.info answered
  const s = { shell: 'C:\\Program Files\\Git\\bin\\bash.exe', claude: null };
  assert.deepEqual(rtlInputs({ windowsPty: null, session: s }), { windowsHost: true, claudeRunning: false, claudeHint: undefined });
  assert.equal(rtlModeFor({ ...auto, ...rtlInputs({ windowsPty: null, session: s, hints: { claudeTitle: true } }) }), 'visual');
  assert.equal(rtlModeFor({ ...auto, ...rtlInputs({ windowsPty: { backend: 'conpty' }, session: { claude: { running: true } } }) }), 'visual');
});

/* ------------------------------------------------------------------ colours */

test('rtlview: palette and cell styles (theme ANSI, 256 cube, RGB, bold, inverse, dim, invisible)', () => {
  const theme = { foreground: '#cccccc', background: '#181818', red: '#cd3131', brightRed: '#f14c4c', cursor: '#aeafad' };
  const p = buildPalette(theme);
  assert.equal(p.pal[1], '#cd3131');
  assert.equal(p.pal[0], '#2e3436', 'xterm default for a missing ANSI colour');
  assert.equal(p.pal[16], '#000000');
  assert.equal(p.pal[196], '#ff0000');
  assert.equal(p.pal[231], '#ffffff');
  assert.equal(p.pal[232], '#080808');
  assert.equal(p.pal[255], '#eeeeee');
  assert.equal(buildPalette({ extendedAnsi: ['#123456'] }).pal[16], '#123456');
  const a = (o) => ({ fgMode: 'def', fg: 0, bgMode: 'def', bg: 0, bold: 0, italic: 0, dim: 0, underline: 0, inverse: 0, invisible: 0, strike: 0, overline: 0, ...o });
  assert.deepEqual(
    { fg: resolveCellStyle(a({}), p).fg, bg: resolveCellStyle(a({}), p).bg },
    { fg: '#cccccc', bg: null });
  assert.equal(resolveCellStyle(a({ fgMode: 'pal', fg: 1 }), p).fg, '#cd3131');
  assert.equal(resolveCellStyle(a({ fgMode: 'pal', fg: 1, bold: 1 }), p).fg, '#f14c4c', 'bold → bright');
  assert.equal(resolveCellStyle(a({ fgMode: 'pal', fg: 1, bold: 1 }), p, { drawBoldTextInBrightColors: false }).fg, '#cd3131');
  assert.equal(resolveCellStyle(a({ fgMode: 'rgb', fg: 0x10ff80 }), p).fg, '#10ff80');
  assert.equal(resolveCellStyle(a({ bgMode: 'pal', bg: 196 }), p).bg, '#ff0000');
  const inv = resolveCellStyle(a({ inverse: 1 }), p);
  assert.equal(inv.fg, '#181818');
  assert.equal(inv.bg, '#cccccc');
  const inv2 = resolveCellStyle(a({ inverse: 1, fgMode: 'pal', fg: 1, bgMode: 'rgb', bg: 0x000080 }), p);
  assert.equal(inv2.fg, '#000080');
  assert.equal(inv2.bg, '#cd3131');
  // as xterm: inverse swaps first, then bold brightens the new foreground (the old background)
  const inv3 = resolveCellStyle(a({ inverse: 1, bold: 1, fgMode: 'pal', fg: 2, bgMode: 'pal', bg: 1 }), p);
  assert.equal(inv3.fg, '#f14c4c');
  assert.equal(inv3.bg, p.pal[2]);
  // xterm's cursor defaults do not follow the theme's fg/bg
  assert.equal(buildPalette({ foreground: '#333333', background: '#fafafa' }).cursor, '#ffffff');
  assert.equal(buildPalette({ foreground: '#333333', background: '#fafafa' }).cursorAccent, '#000000');
  assert.equal(p.cursor, '#aeafad');
  assert.equal(resolveCellStyle(a({ dim: 1 }), p).fg, '#cccccc80');
  assert.equal(resolveCellStyle(a({ invisible: 1 }), p).fg, 'transparent');
  const st = resolveCellStyle(a({ bold: 1, italic: 1, underline: 1, strike: 1 }), p);
  assert.equal(st.bold && st.italic && st.underline && st.strike, true);
});

/* ------------------------------------------------------------------ setting / mode */

function fakeStorage() {
  const m = new Map();
  return { getItem: (k) => (m.has(k) ? m.get(k) : null), setItem: (k, v) => m.set(k, String(v)), removeItem: (k) => m.delete(k), _m: m };
}

test('rtlview: setting (termpocket.termRtl), toggle and mode rule', () => {
  const saved = globalThis.localStorage;
  globalThis.localStorage = fakeStorage();
  try {
    assert.equal(getRtlSetting(), 'auto', 'default on');
    const seen = [];
    const off = onRtlSettingChange((v) => seen.push(v));
    assert.equal(toggleRtlSetting(), 'off');
    assert.equal(globalThis.localStorage.getItem('termpocket.termRtl'), '"off"', 'the ui.js store format');
    assert.equal(getRtlSetting(), 'off');
    assert.equal(rtlModeFor({ windowsHost: true, claudeRunning: true }), 'off');
    assert.equal(setRtlSetting('auto'), 'auto');
    off();
    toggleRtlSetting();
    assert.deepEqual(seen, ['off', 'auto']);
    globalThis.localStorage = fakeStorage();
    globalThis.localStorage.setItem('termRtl', 'off');
    assert.equal(getRtlSetting(), 'off', 'the bare key is honoured too');
  } finally {
    globalThis.localStorage = saved;
  }
  assert.equal(rtlModeFor({ setting: 'auto', windowsHost: true, claudeRunning: true }), 'visual');
  assert.equal(rtlModeFor({ setting: 'auto', windowsHost: true, claudeRunning: false }), 'implicit');
  assert.equal(rtlModeFor({ setting: 'auto', windowsHost: false, claudeRunning: true }), 'implicit');
  assert.equal(rtlModeFor({ setting: 'off' }), 'off');
  assert.equal(RTL_MENU_LABEL, 'Arabic/RTL display');
  assert.match(RTL_TOOLTIP, /logical/);
});

/* ------------------------------------------------------------------ xterm buffer + overlay */

const write = (term, data) => new Promise((res) => term.write(data, res));

test('rtlview: readLine on a real xterm buffer gives clusters and widths bidi.js expects', async () => {
  const term = new Headless({ cols: 30, rows: 4, allowProposedApi: true });
  await write(term, 'ab \x1b[31mمُحَمَّد\x1b[0m 中文');
  const buf = term.buffer.active;
  const { cells, attrs } = readLine(buf.getLine(0), term.cols, buf.getNullCell());
  assert.equal(cells.length, 30);
  assert.equal(cells[3].ch, 'مُ', 'harakat in the base cell');
  assert.equal(cells[6].ch, 'د');
  assert.equal(cells[8].w, 2);
  assert.equal(cells[9].w, 0);
  assert.equal(attrs[3].fgMode, 'pal');
  assert.equal(attrs[3].fg, 1);
  assert.equal(attrs[0].fgMode, 'def');
  const l = layoutRow(cells);
  assertInverse(l, 30);
  assert.equal(base(text(l)).trimEnd(), 'ab ' + 'د' + 'مَّ' + 'حَ' + 'مُ' + ' 中文', 'clusters reversed, marks kept');
  // Persian ZWNJ has no cell: xterm keeps it after the letter before it, and the join is still cut
  await write(term, '\r\nمی\u200Cخوا');
  const z = readLine(buf.getLine(1), term.cols, buf.getNullCell()).cells;
  assert.equal(z[1].ch, 'ی\u200C');
  assert.equal(hex(text(layoutRow(z)).trim()), 'FE8D FEEE FEA7 FBFD 200C FEE3', 'waw does not join: alef isolated');
  term.dispose();
});

/* A tiny DOM: enough for rtlview (createElement, style, classList, children, querySelector by class). */
function fakeDom() {
  class El {
    constructor(doc, tag) {
      this.ownerDocument = doc; this.tagName = tag.toUpperCase(); this.children = []; this.parentNode = null;
      this.style = {}; this.className = ''; this.attrs = {}; this._text = ''; this.id = '';
      const self = this;
      this.classList = {
        contains: (c) => self.className.split(/\s+/).includes(c),
        add: (c) => { if (!self.classList.contains(c)) self.className = (self.className + ' ' + c).trim(); },
        remove: (c) => { self.className = self.className.split(/\s+/).filter((k) => k && k !== c).join(' '); },
      };
    }
    get isConnected() { let n = this; while (n.parentNode) n = n.parentNode; return n === this.ownerDocument.root; }
    appendChild(c) {
      if (c.isFragment) { for (const k of [...c.children]) this.appendChild(k); c.children = []; return c; }
      if (c.parentNode) c.remove();
      c.parentNode = this; this.children.push(c); return c;
    }
    remove() { if (this.parentNode) { const p = this.parentNode; p.children = p.children.filter((k) => k !== this); this.parentNode = null; } }
    replaceChildren(...nodes) { for (const k of [...this.children]) k.remove(); for (const n of nodes) this.appendChild(n); }
    setAttribute(k, v) { this.attrs[k] = v; }
    set textContent(v) { this._text = String(v); this.children = []; }
    get textContent() { return this._text + this.children.map((c) => c.textContent).join(''); }
    querySelector(sel) {
      const cls = sel.replace(/^\./, '');
      for (const c of this.children) {
        if (c.classList.contains(cls)) return c;
        const d = c.querySelector(sel);
        if (d) return d;
      }
      return null;
    }
    get offsetWidth() { return parseFloat(this.style.width) || 0; }
    get offsetHeight() { return parseFloat(this.style.height) || 0; }
  }
  const doc = {
    createElement: (t) => new El(doc, t),
    createDocumentFragment: () => { const f = new El(doc, '#fragment'); f.isFragment = true; return f; },
    getElementById: (id) => (doc.head.children.find((c) => c.id === id) || null),
    activeElement: null,
  };
  doc.root = new El(doc, 'html');
  doc.head = doc.root.appendChild(new El(doc, 'head'));
  return doc;
}

/** A headless terminal dressed with the bits of the browser Terminal that rtlview reads. */
function dressed(term, doc, { cols, rows }) {
  const element = doc.createElement('div');
  element.className = 'terminal xterm focus';
  doc.root.appendChild(element);
  const screen = doc.createElement('div');
  screen.className = 'xterm-screen';
  screen.style.width = `${cols * 9}px`;
  screen.style.height = `${rows * 18}px`;
  element.appendChild(screen);
  const rowsBox = doc.createElement('div');
  rowsBox.className = 'xterm-rows';
  screen.appendChild(rowsBox);
  for (let y = 0; y < rows; y++) rowsBox.appendChild(doc.createElement('div'));
  let selection = null;
  const renderSubs = new Set();
  const selSubs = new Set();
  const proxy = new Proxy(term, {
    get(t, k) {
      if (k === 'element') return element;
      if (k === 'textarea') return null;
      if (k === 'onRender') return (fn) => { renderSubs.add(fn); return { dispose: () => renderSubs.delete(fn) }; };
      if (k === 'onSelectionChange') return (fn) => { selSubs.add(fn); return { dispose: () => selSubs.delete(fn) }; };
      if (k === 'hasSelection') return () => !!selection;
      if (k === 'getSelectionPosition') return () => selection || undefined;
      const v = Reflect.get(t, k);
      return typeof v === 'function' ? v.bind(t) : v;
    },
  });
  return {
    term: proxy, screen, rowsBox,
    render: (start = 0, end = rows - 1) => { for (const fn of renderSubs) fn({ start, end }); },
    select: (sel) => { selection = sel; for (const fn of selSubs) fn(); },
    /** Mark where xterm's DOM renderer would draw the cursor. */
    cursorAt: (y, cls = 'xterm-cursor-block') => {
      for (const r of rowsBox.children) r.replaceChildren();
      const c = doc.createElement('span');
      c.className = `xterm-cursor ${cls}`;
      rowsBox.children[y].appendChild(c);
    },
  };
}

const overlayText = (rowEl) => {
  // spans are absolutely placed: sort by left and expand to columns of 9 px
  const out = [];
  for (const sp of rowEl.children) {
    if (sp.className === 'tp-rtl-cursor') continue;
    out[Math.round(parseFloat(sp.style.left) / 9)] = sp.textContent || ' ';
  }
  return Array.from(out, (c) => c || ' ').join('');
};

test('rtlview: overlay rows only for RTL rows, cursor, selection, BDSM (CSI 8 l), off mode, dispose', async () => {
  const cols = 20, rows = 4;
  const raw = new Headless({ cols, rows, allowProposedApi: true });
  const doc = fakeDom();
  const savedRaf = globalThis.requestAnimationFrame;
  globalThis.requestAnimationFrame = undefined; // passes run synchronously
  const savedLs = globalThis.localStorage;
  globalThis.localStorage = fakeStorage();
  try {
    const d = dressed(raw, doc, { cols, rows });
    let mode = 'implicit';
    const rtl = attachRtl(d.term, { getMode: () => mode, screenEl: d.screen });
    await write(raw, 'plain ascii\r\n\x1b[1;32mمرحبا\x1b[0m ok\r\n$ سلام');
    d.cursorAt(2);
    d.render();
    assert.deepEqual(rtl.rows, [1, 2], 'only the rows with Arabic get an overlay');
    assert.equal(rtl.mode, 'implicit');
    const layer = d.screen.querySelector('.tp-rtl-layer');
    assert.ok(layer, 'the layer lives in .xterm-screen');
    const row1 = layer.children.find((c) => c.style.top === '18px');
    assert.equal(base(overlayText(row1)).trimEnd(), rev('مرحبا') + ' ok');
    // colours at cell granularity: bold green on the Arabic cells
    const firstSpan = row1.children[0];
    assert.equal(firstSpan.style.fontWeight, 'bold');
    assert.ok(firstSpan.style.color, 'a colour from the theme palette');
    assert.equal(row1.children.find((s) => s.textContent === 'o').style.color, undefined, 'default fg is inherited');
    // the xterm row under the overlay is hidden, the plain row is not
    assert.equal(d.rowsBox.children[1].style.visibility, 'hidden');
    assert.equal(d.rowsBox.children[0].style.visibility, undefined);
    // the cursor after "$ سلام" (logical col 6) is drawn at the run's left edge (col 2)
    const row2 = layer.children.find((c) => c.style.top === '36px');
    const cur = row2.children.find((c) => c.className === 'tp-rtl-cursor');
    assert.ok(cur, 'cursor drawn');
    assert.equal(cur.style.left, '18px');
    assert.ok(cur.style.background, 'block cursor when focused');
    d.cursorAt(2, 'xterm-cursor-outline');
    d.render(2, 2);
    const cur2 = layer.children.find((c) => c.style.top === '36px').children.find((c) => c.className === 'tp-rtl-cursor');
    assert.match(cur2.style.border, /solid/, 'outline cursor when blurred');

    // a selection over row 1 shows that row in logical order (no overlay); clearing brings it back
    d.select({ start: { x: 0, y: 1 }, end: { x: 3, y: 1 } });
    assert.deepEqual(rtl.rows, [2]);
    assert.equal(d.rowsBox.children[1].style.visibility, '', 'xterm row visible again');
    d.select(null);
    assert.deepEqual(rtl.rows, [1, 2]);

    // CSI 8 l: the program sends visual order → no reordering
    await write(raw, '\x1b[8l');
    assert.equal(rtl.bdsmExplicit, true);
    rtl.refresh();
    assert.equal(rtl.mode, 'visual');
    const row1v = layer.children.find((c) => c.style.top === '18px');
    assert.equal(base(overlayText(row1v)).trimEnd(), 'مرحبا ok', 'logical order kept, only shaped');
    await write(raw, '\x1b[8h');
    assert.equal(rtl.bdsmExplicit, false);
    rtl.refresh();
    assert.equal(rtl.mode, 'implicit');

    // the row loses its RTL text → the overlay goes
    await write(raw, '\x1b[2;1H\x1b[2Kjust latin');
    d.render(1, 1);
    assert.deepEqual(rtl.rows, [2]);

    // off: everything removed; setting off refreshes attached views
    mode = 'off';
    rtl.refresh();
    assert.deepEqual(rtl.rows, []);
    assert.equal(rtl.mode, 'off');
    mode = 'implicit';
    rtl.refresh();
    assert.deepEqual(rtl.rows, [2]);

    // the global toggle: a view using the default getMode follows it
    const d2 = dressed(raw, doc, { cols, rows });
    const rtl2 = attachRtl(d2.term, { screenEl: d2.screen });
    d2.render();
    assert.deepEqual(rtl2.rows, [2]);
    setRtlSetting('off');
    assert.deepEqual(rtl2.rows, []);
    setRtlSetting('auto');
    assert.deepEqual(rtl2.rows, [2]);
    rtl2.dispose();

    rtl.dispose();
    assert.equal(d.screen.querySelector('.tp-rtl-layer'), null, 'layer removed');
    assert.equal(d.rowsBox.children[2].style.visibility, '', 'xterm rows restored');
    d.render(); // no listeners left: nothing happens
    rtl.dispose(); // twice is fine
  } finally {
    globalThis.requestAnimationFrame = savedRaf;
    globalThis.localStorage = savedLs;
    raw.dispose();
  }
});

test('rtlview: Claude Code on a Windows host → visual, from its title or its footer, even when the host missed Claude', async () => {
  const cols = 24, rows = 6;
  const raw = new Headless({ cols, rows, allowProposedApi: true });
  const doc = fakeDom();
  const savedRaf = globalThis.requestAnimationFrame;
  globalThis.requestAnimationFrame = undefined; // passes run synchronously
  const savedLs = globalThis.localStorage;
  globalThis.localStorage = fakeStorage();
  try {
    const d = dressed(raw, doc, { cols, rows });
    let windows = true;
    const seen = [];
    // termview before the hints existed: claude.running false (Claude started from Git Bash)
    const rtl = attachRtl(d.term, {
      getMode: (h) => { seen.push(h); return rtlModeFor({ windowsHost: windows, claudeRunning: false }); },
      windowsHost: () => windows,
      screenEl: d.screen,
    });
    assert.ok(d.term.element.classList.contains('tp-rtl-term'), 'xterm rows draw cells in buffer order');
    await write(raw, `> ${CLAUDE_ROW_1}`);
    d.render();
    assert.equal(rtl.mode, 'implicit', 'nothing says Claude yet');
    assert.ok(seen[0] && 'claudeTitle' in seen[0], 'getMode gets the hints');

    // Claude's title (OSC 0) → visual: the words read right to left, joined, in place
    await write(raw, '\x1b]0;✳ Claude Code\x07');
    d.render();
    assert.equal(rtl.hints.claudeTitle, true);
    assert.equal(rtl.mode, 'visual');
    const layer = d.screen.querySelector('.tp-rtl-layer');
    const row0 = () => layer.children.find((c) => c.style.top === '0px');
    assert.equal(base(rev(overlayText(row0()).trimEnd())), 'السلام عليكم cba  >');
    // a spinner frame while Claude works keeps it; another program's title ends it
    await write(raw, '\x1b]0;⠐ Arabic test\x07');
    d.render();
    assert.equal(rtl.mode, 'visual');
    await write(raw, '\x1b]2;MINGW64:/e/projects\x07');
    d.render();
    assert.equal(rtl.hints.claudeTitle, false);
    assert.equal(rtl.mode, 'implicit');

    // no title (a view attached to a snapshot): Claude's footer under the cursor's row → visual
    await write(raw, '\r\n\u2500\u2500\u2500\u2500\r\n  ? for shortcuts\x1b[1;5H');
    d.cursorAt(0);
    d.render();
    assert.equal(rtl.hints.claudeScreen, true);
    assert.equal(rtl.mode, 'visual');
    assert.equal(base(rev(overlayText(row0()).trimEnd())), 'السلام عليكم cba  >');
    // the cursor stays on Claude's caret (column 4), no reordering of it
    const cur = row0().children.find((c) => c.className === 'tp-rtl-cursor');
    assert.equal(cur.style.left, `${4 * 9}px`);

    // Claude exits: the shell prompt comes under the footer → implicit again
    await write(raw, '\x1b]0;✳ Claude Code\x07\x1b[4;1HPS C:\\Users\\a> ');
    d.cursorAt(3);
    d.render();
    assert.equal(rtl.hints.claudeScreen, false);
    assert.equal(rtl.hints.claudeTitle, false, 'a shell prompt on the cursor row ends the title hint (PowerShell keeps titles)');
    assert.equal(rtl.mode, 'implicit');

    // not a Windows host: Claude sends logical order there → the hints do not count
    windows = false;
    await write(raw, '\x1b]0;✳ Claude Code\x07\x1b[1;5H');
    d.render();
    assert.equal(rtl.hints.claudeTitle, true);
    assert.equal(rtl.mode, 'implicit');

    rtl.dispose();
    assert.equal(d.term.element.classList.contains('tp-rtl-term'), false, 'class removed on dispose');
  } finally {
    globalThis.requestAnimationFrame = savedRaf;
    globalThis.localStorage = savedLs;
    raw.dispose();
  }
});

test('rtlview: the host decides once it has seen Claude; a program title alone does not', async () => {
  // claudeRunningIn: a host record wins over a stale "Claude Code" title (PowerShell keeps it)
  assert.equal(claudeRunningIn({ claude: { running: false }, programTitle: 'Claude Code' }), false);
  assert.equal(claudeRunningIn({ claude: null, programTitle: 'Claude Code' }), true);

  const cols = 24, rows = 6;
  const raw = new Headless({ cols, rows, allowProposedApi: true });
  const doc = fakeDom();
  const savedRaf = globalThis.requestAnimationFrame;
  globalThis.requestAnimationFrame = undefined;
  const savedLs = globalThis.localStorage;
  globalThis.localStorage = fakeStorage();
  try {
    const d = dressed(raw, doc, { cols, rows });
    // A PowerShell session on a Windows host, wired as termview does (PATCHES FOR INTEGRATION).
    const session = { shell: 'C:\\Program Files\\PowerShell\\7\\pwsh.exe', claude: null, programTitle: '' };
    const rtl = attachRtl(d.term, {
      getMode: (hints) => rtlModeFor({ setting: 'auto', ...rtlInputs({ windowsPty: null, session, hints }) }),
      windowsHost: () => rtlInputs({ windowsPty: null, session }).windowsHost,
      screenEl: d.screen,
    });
    await write(raw, `> ${CLAUDE_ROW_1}`);
    await write(raw, '\x1b]0;✳ Arabic test\x07');
    d.render();
    assert.equal(rtl.mode, 'visual', 'title hint, host has no record yet');

    // the host sees Claude, then sees it exit; the title stays and the prompt is a custom one
    session.claude = { running: true, sessionId: null };
    rtl.refresh();
    assert.equal(rtl.mode, 'visual');
    session.claude = { running: false, sessionId: null };
    await write(raw, '\r\n\u276f ');
    d.render();
    assert.equal(rtl.hints.claudeTitle, false, 'the host saw Claude exit: the title hint is dropped');
    assert.equal(rtl.mode, 'implicit');

    // Claude again: its new title counts at once, before the host's next scan
    await write(raw, '\x1b]0;⠐ Arabic test\x07');
    d.render();
    assert.equal(rtl.mode, 'visual');

    // a host without a record: a program title that stops matching does not drop the title hint
    session.claude = null;
    session.programTitle = 'Claude Code';
    rtl.refresh();
    session.programTitle = '✳ Arabic test';
    rtl.refresh();
    assert.equal(rtl.hints.claudeTitle, true);
    assert.equal(rtl.mode, 'visual');
    rtl.dispose();
  } finally {
    globalThis.requestAnimationFrame = savedRaf;
    globalThis.localStorage = savedLs;
    raw.dispose();
  }
});
