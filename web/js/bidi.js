// Arabic / RTL display for terminal rows: a small BiDi reorder and Arabic shaping, one row at a time.
// Pure ES module: no DOM, no xterm. Used by rtlview.js and tested by agent/test/bidi.test.mjs.
//
// A terminal row is a list of cells, `[{ ch, w }]`: `ch` is the grapheme cluster xterm keeps in the
// cell (a base character plus its combining marks, harakat included; '' for an empty cell) and `w`
// its width (1; 2 for a wide CJK cell; 0 for the cell right after a wide cell).
//
//   hasRtl(str)                    fast regex test (Hebrew, Arabic, Syriac, Thaana, NKo, …).
//   layoutRow(cells, { mode })     null when the row would look the same, else
//                                  { visual: [{ logical, ch, mirrored, w, rtl }], v2l, l2v, levels,
//                                    blank, mode }, every array indexed by cell column:
//                                  visual[v] is what to draw in column v, v2l[v] its logical column,
//                                  l2v[x] the visual column of logical column x.
//   shape(letters)                 logical Arabic text → presentation forms (string or cluster array).
//   cursorVisual(layout, x)        visual column for the logical cursor column x (also accepts the
//                                  spec's (l2v, layout, x) argument order).
//
// mode 'implicit' (default): a simplified Unicode Bidirectional Algorithm (UAX #9) for one paragraph
//   of level 0 (left to right): classes L, R/AL, EN, AN, ES/ET/CS, NSM, WS/S/B/BN/ON (box drawing is
//   ON, as in Unicode); rules W1–W7, N0 (bracket pairs: ()[]{} and the common Unicode pairs),
//   N1–N2, I1–I2, L1 (trailing whitespace), L2 (reversal) and L4 (mirroring of brackets, <>«»‹› at
//   odd levels). Not implemented, by design: explicit embeddings, overrides and isolates
//   (U+202A–202E, U+2066–2069 are neutrals) and anything across rows (a wrapped line is laid out as
//   separate paragraphs).
// Shaping also honours a ZWNJ / ZWJ that xterm keeps in the cell before it (Persian "می‌خواهم").
// mode 'visual': the program already sent visual order (Claude Code on a Windows host, or a program
//   that set BDSM explicit with CSI 8 l). Nothing moves; each run of Arabic letters is only joined,
//   reading right to left. Brackets stay as sent (the program has drawn its own line; mirroring
//   again would flip a bracket it already mirrored), as in a cell renderer such as VS Code's.
//   Claude Code 2.x through ConPTY draws "السلام عليكم abc" as " abc مكيلع مالسلا" and
//   "echo مرحبا بالعالم 123" as "echo 123 ملاعلاب ابحرم"; laid out 'implicit' they would be reversed
//   a second time.
// mode 'off': layoutRow returns null.
//
// Shaping uses the Arabic presentation forms (U+FB50–FDFF, U+FE70–FEFF), one glyph per cell, so the
// grid and the cursor stay exact and no font shaping is involved. Lam-alef gets no ligature: lam
// (initial or medial) and alef (final) stay two cells, so one logical character keeps one cell.
// Harakat stay in their base letter's cell and do not break a join.

/* ------------------------------------------------------------------ classes */

export const L = 0, R = 1, AL = 2, EN = 3, ES = 4, ET = 5, AN = 6, CS = 7, NSM = 8, BN = 9, B = 10, S = 11,
  WS = 12, ON = 13;
export const CLASS_NAMES = ['L', 'R', 'AL', 'EN', 'ES', 'ET', 'AN', 'CS', 'NSM', 'BN', 'B', 'S', 'WS', 'ON'];

const RTL_RE = /[\u0590-\u08FF\uFB1D-\uFDFF\uFE70-\uFEFF\uD802\uD803\uD83A\uD83B]/;

/** Fast path: does the text contain a right-to-left character (or a lead surrogate of one)? */
export function hasRtl(str) {
  return !!str && RTL_RE.test(str);
}

// ASCII: one class per code point.
const ASCII = new Uint8Array(128);
(() => {
  ASCII.fill(BN, 0, 0x20);
  ASCII[0x09] = S; ASCII[0x0A] = B; ASCII[0x0B] = S; ASCII[0x0C] = WS; ASCII[0x0D] = B;
  ASCII[0x1C] = B; ASCII[0x1D] = B; ASCII[0x1E] = B; ASCII[0x1F] = S;
  const set = (chars, c) => { for (const ch of chars) ASCII[ch.charCodeAt(0)] = c; };
  ASCII[0x20] = WS;
  set('!"&\'()*;<=>?@[\\]^_`{|}~', ON);
  set('#$%', ET);
  set('+-', ES);
  set(',./:', CS);
  set('0123456789', EN);
  for (let c = 0x41; c <= 0x5A; c++) ASCII[c] = L;
  for (let c = 0x61; c <= 0x7A; c++) ASCII[c] = L;
  ASCII[0x7F] = BN;
})();

// Sorted, non-overlapping ranges [from, to, class] for everything outside ASCII that is not L
// (L is the default). Simplified from UnicodeData.txt: exact for Hebrew and Arabic, close enough
// elsewhere for a terminal row.
const RANGES = [
  [0x0080, 0x0084, BN], [0x0085, 0x0085, B], [0x0086, 0x009F, BN], [0x00A0, 0x00A0, CS], [0x00A1, 0x00A1, ON],
  [0x00A2, 0x00A5, ET], [0x00A6, 0x00A9, ON], [0x00AB, 0x00AC, ON], [0x00AD, 0x00AD, BN], [0x00AE, 0x00AF, ON],
  [0x00B0, 0x00B1, ET], [0x00B2, 0x00B3, EN], [0x00B4, 0x00B4, ON], [0x00B6, 0x00B8, ON], [0x00B9, 0x00B9, EN],
  [0x00BB, 0x00BF, ON], [0x00D7, 0x00D7, ON], [0x00F7, 0x00F7, ON],
  [0x02B9, 0x02BA, ON], [0x02C2, 0x02CF, ON], [0x02D2, 0x02DF, ON], [0x02E5, 0x02ED, ON], [0x02EF, 0x02FF, ON],
  [0x0300, 0x036F, NSM], [0x0374, 0x0375, ON], [0x037E, 0x037E, ON], [0x0384, 0x0385, ON], [0x0387, 0x0387, ON],
  [0x03F6, 0x03F6, ON], [0x0483, 0x0489, NSM], [0x058A, 0x058A, ON], [0x058D, 0x058E, ON], [0x058F, 0x058F, ET],
  // Hebrew
  [0x0590, 0x0590, R], [0x0591, 0x05BD, NSM], [0x05BE, 0x05BE, R], [0x05BF, 0x05BF, NSM], [0x05C0, 0x05C0, R],
  [0x05C1, 0x05C2, NSM], [0x05C3, 0x05C3, R], [0x05C4, 0x05C5, NSM], [0x05C6, 0x05C6, R], [0x05C7, 0x05C7, NSM],
  [0x05C8, 0x05FF, R],
  // Arabic
  [0x0600, 0x0605, AN], [0x0606, 0x0607, ON], [0x0608, 0x0608, AL], [0x0609, 0x060A, ET], [0x060B, 0x060B, AL],
  [0x060C, 0x060C, CS], [0x060D, 0x060D, AL], [0x060E, 0x060F, ON], [0x0610, 0x061A, NSM], [0x061B, 0x064A, AL],
  [0x064B, 0x065F, NSM], [0x0660, 0x0669, AN], [0x066A, 0x066A, ET], [0x066B, 0x066C, AN], [0x066D, 0x066F, AL],
  [0x0670, 0x0670, NSM], [0x0671, 0x06D5, AL], [0x06D6, 0x06DC, NSM], [0x06DD, 0x06DD, AN], [0x06DE, 0x06DE, ON],
  [0x06DF, 0x06E4, NSM], [0x06E5, 0x06E6, AL], [0x06E7, 0x06E8, NSM], [0x06E9, 0x06E9, ON], [0x06EA, 0x06ED, NSM],
  [0x06EE, 0x06EF, AL], [0x06F0, 0x06F9, EN], [0x06FA, 0x070F, AL], [0x0710, 0x0710, AL], [0x0711, 0x0711, NSM],
  [0x0712, 0x072F, AL], [0x0730, 0x074A, NSM], [0x074B, 0x07A5, AL], [0x07A6, 0x07B0, NSM], [0x07B1, 0x07BF, AL],
  [0x07C0, 0x07EA, R], [0x07EB, 0x07F3, NSM], [0x07F4, 0x07FF, R], [0x0800, 0x0815, R], [0x0816, 0x0819, NSM],
  [0x081A, 0x081A, R], [0x081B, 0x0823, NSM], [0x0824, 0x0824, R], [0x0825, 0x0827, NSM], [0x0828, 0x0828, R],
  [0x0829, 0x082D, NSM], [0x082E, 0x0858, R], [0x0859, 0x085B, NSM], [0x085C, 0x085F, R], [0x0860, 0x088F, AL],
  [0x0890, 0x0891, AN], [0x0892, 0x0897, AL], [0x0898, 0x089F, NSM], [0x08A0, 0x08C9, AL], [0x08CA, 0x08E1, NSM],
  [0x08E2, 0x08E2, AN], [0x08E3, 0x08FF, NSM],
  // Indic marks a terminal may show next to Arabic (approximate)
  [0x0900, 0x0902, NSM], [0x093A, 0x093A, NSM], [0x093C, 0x093C, NSM], [0x0941, 0x0948, NSM], [0x094D, 0x094D, NSM],
  [0x0E31, 0x0E31, NSM], [0x0E34, 0x0E3A, NSM], [0x0E3F, 0x0E3F, ET], [0x0E47, 0x0E4E, NSM],
  [0x1680, 0x1680, WS], [0x169B, 0x169C, ON], [0x17DB, 0x17DB, ET], [0x180E, 0x180E, BN],
  [0x1AB0, 0x1AFF, NSM], [0x1DC0, 0x1DFF, NSM], [0x1FBD, 0x1FBD, ON], [0x1FBF, 0x1FC1, ON], [0x1FCD, 0x1FCF, ON],
  [0x1FDD, 0x1FDF, ON], [0x1FED, 0x1FEF, ON], [0x1FFD, 0x1FFE, ON],
  // General punctuation
  [0x2000, 0x200A, WS], [0x200B, 0x200D, BN], [0x200E, 0x200E, L], [0x200F, 0x200F, R], [0x2010, 0x2027, ON],
  [0x2028, 0x2028, WS], [0x2029, 0x2029, B], [0x202A, 0x202E, ON], [0x202F, 0x202F, CS], [0x2030, 0x2034, ET],
  [0x2035, 0x2043, ON], [0x2044, 0x2044, CS], [0x2045, 0x205E, ON], [0x205F, 0x205F, WS], [0x2060, 0x2065, BN],
  [0x2066, 0x2069, ON], [0x206A, 0x206F, BN], [0x2070, 0x2070, EN], [0x2074, 0x2079, EN], [0x207A, 0x207B, ES],
  [0x207C, 0x207E, ON], [0x2080, 0x2089, EN], [0x208A, 0x208B, ES], [0x208C, 0x208E, ON], [0x20A0, 0x20CF, ET],
  [0x20D0, 0x20FF, NSM],
  // Symbols: arrows, maths, technical, box drawing, blocks, geometric shapes, dingbats (ON);
  // Braille (U+2800–28FF, spinners) is L.
  [0x2100, 0x2101, ON], [0x2103, 0x2106, ON], [0x2108, 0x2109, ON], [0x2114, 0x2114, ON], [0x2116, 0x2118, ON],
  [0x211E, 0x2123, ON], [0x2125, 0x2125, ON], [0x2127, 0x2127, ON], [0x2129, 0x2129, ON], [0x212E, 0x212E, ET],
  [0x213A, 0x213B, ON], [0x2140, 0x2144, ON], [0x214A, 0x214D, ON], [0x2150, 0x215F, ON], [0x2189, 0x218B, ON],
  [0x2190, 0x2211, ON], [0x2212, 0x2212, ES], [0x2213, 0x2213, ET], [0x2214, 0x2335, ON], [0x237B, 0x2394, ON],
  [0x2396, 0x2426, ON], [0x2440, 0x244A, ON], [0x2460, 0x2487, ON], [0x2488, 0x249B, EN], [0x24EA, 0x26AB, ON],
  [0x26AD, 0x27FF, ON], [0x2900, 0x2B73, ON], [0x2B76, 0x2BFF, ON], [0x2CE5, 0x2CEA, ON], [0x2CEF, 0x2CF1, NSM],
  [0x2CF9, 0x2CFF, ON], [0x2D7F, 0x2D7F, NSM], [0x2DE0, 0x2DFF, NSM], [0x2E00, 0x2E7F, ON], [0x2E80, 0x2FFF, ON],
  // CJK punctuation (the ideographs themselves are L)
  [0x3000, 0x3000, WS], [0x3001, 0x3004, ON], [0x3008, 0x3020, ON], [0x302A, 0x302D, NSM], [0x3030, 0x3030, ON],
  [0x3036, 0x3037, ON], [0x303D, 0x303F, ON], [0x3099, 0x309A, NSM], [0x309B, 0x309C, ON], [0x30A0, 0x30A0, ON],
  [0x30FB, 0x30FB, ON], [0x31C0, 0x31E3, ON], [0x321D, 0x321E, ON], [0x3250, 0x325F, ON], [0x327C, 0x327E, ON],
  [0x32B1, 0x32BF, ON], [0x32CC, 0x32CF, ON], [0x3377, 0x337A, ON], [0x33DE, 0x33DF, ON], [0x33FF, 0x33FF, ON],
  [0x4DC0, 0x4DFF, ON], [0xA490, 0xA4C6, ON], [0xA60D, 0xA60F, ON], [0xA66F, 0xA67F, NSM], [0xA69E, 0xA69F, NSM],
  [0xA6F0, 0xA6F1, NSM], [0xA700, 0xA721, ON], [0xA788, 0xA788, ON],
  // Hebrew and Arabic presentation forms
  [0xFB1D, 0xFB1D, R], [0xFB1E, 0xFB1E, NSM], [0xFB1F, 0xFB28, R], [0xFB29, 0xFB29, ES], [0xFB2A, 0xFB4F, R],
  [0xFB50, 0xFD3D, AL], [0xFD3E, 0xFD4F, ON], [0xFD50, 0xFDCE, AL], [0xFDCF, 0xFDCF, ON], [0xFDD0, 0xFDEF, BN],
  [0xFDF0, 0xFDFC, AL], [0xFDFD, 0xFDFF, ON], [0xFE00, 0xFE0F, NSM], [0xFE10, 0xFE19, ON], [0xFE20, 0xFE2F, NSM],
  [0xFE30, 0xFE4F, ON], [0xFE50, 0xFE50, CS], [0xFE51, 0xFE51, ON], [0xFE52, 0xFE52, CS], [0xFE54, 0xFE54, ON],
  [0xFE55, 0xFE55, CS], [0xFE56, 0xFE5E, ON], [0xFE5F, 0xFE5F, ET], [0xFE60, 0xFE61, ON], [0xFE62, 0xFE63, ES],
  [0xFE64, 0xFE66, ON], [0xFE68, 0xFE68, ON], [0xFE69, 0xFE6A, ET], [0xFE6B, 0xFE6B, ON], [0xFE70, 0xFEFE, AL],
  [0xFEFF, 0xFEFF, BN],
  // Fullwidth forms
  [0xFF01, 0xFF02, ON], [0xFF03, 0xFF05, ET], [0xFF06, 0xFF0A, ON], [0xFF0B, 0xFF0B, ES], [0xFF0C, 0xFF0C, CS],
  [0xFF0D, 0xFF0D, ES], [0xFF0E, 0xFF0F, CS], [0xFF10, 0xFF19, EN], [0xFF1A, 0xFF1A, CS], [0xFF1B, 0xFF20, ON],
  [0xFF3B, 0xFF40, ON], [0xFF5B, 0xFF65, ON], [0xFFE0, 0xFFE1, ET], [0xFFE2, 0xFFE4, ON], [0xFFE5, 0xFFE6, ET],
  [0xFFE8, 0xFFEE, ON], [0xFFF9, 0xFFFD, ON],
  // Supplementary RTL scripts (approximate), emoji and symbols
  [0x10800, 0x10CFF, R], [0x10D00, 0x10D3F, AL], [0x10D40, 0x10EBF, R], [0x10EC0, 0x10EFF, AL],
  [0x10F00, 0x10F2F, R], [0x10F30, 0x10F6F, AL], [0x10F70, 0x10FFF, R],
  [0x1D167, 0x1D169, NSM], [0x1D17B, 0x1D182, NSM], [0x1D185, 0x1D18B, NSM], [0x1D1AA, 0x1D1AD, NSM],
  [0x1D200, 0x1D245, ON], [0x1D300, 0x1D356, ON], [0x1D7CE, 0x1D7FF, EN],
  [0x1E800, 0x1EC6F, R], [0x1EC70, 0x1ECBF, AL], [0x1ECC0, 0x1ECFF, R], [0x1ED00, 0x1ED4F, AL],
  [0x1ED50, 0x1EDFF, R], [0x1EE00, 0x1EEFF, AL], [0x1EF00, 0x1EFFF, R],
  [0x1F000, 0x1F0FF, ON], [0x1F100, 0x1F10A, EN], [0x1F10B, 0x1F10F, ON], [0x1F12F, 0x1F12F, ON],
  [0x1F16A, 0x1F16F, ON], [0x1F1AD, 0x1F1AD, ON], [0x1F260, 0x1F265, ON], [0x1F300, 0x1FAFF, ON],
  [0x1FB00, 0x1FBEF, ON], [0x1FBF0, 0x1FBF9, EN],
  [0xE0001, 0xE007F, BN], [0xE0100, 0xE01EF, NSM],
];
const R_FROM = Int32Array.from(RANGES, (r) => r[0]);
const R_TO = Int32Array.from(RANGES, (r) => r[1]);
const R_CLS = Uint8Array.from(RANGES, (r) => r[2]);

/** The (simplified) Bidi_Class of a code point, as one of the class constants. */
export function bidiClass(cp) {
  if (cp < 0x80) return ASCII[cp];
  let lo = 0, hi = R_FROM.length - 1;
  while (lo <= hi) {
    const mid = (lo + hi) >> 1;
    if (cp < R_FROM[mid]) hi = mid - 1;
    else if (cp > R_TO[mid]) lo = mid + 1;
    else return R_CLS[mid];
  }
  return L;
}

/* ------------------------------------------------------------------ mirroring */

const MIRROR = new Map([
  ['(', ')'], [')', '('], ['[', ']'], [']', '['], ['{', '}'], ['}', '{'], ['<', '>'], ['>', '<'],
  ['\u00AB', '\u00BB'], ['\u00BB', '\u00AB'], ['\u2039', '\u203A'], ['\u203A', '\u2039'],
]);

// Paired brackets (BidiBrackets.txt, the common ones) for rule N0: opening → closing.
const BRACKET_OPEN = new Map([
  [0x0028, 0x0029], [0x005B, 0x005D], [0x007B, 0x007D], [0x2045, 0x2046], [0x207D, 0x207E], [0x208D, 0x208E],
  [0x2308, 0x2309], [0x230A, 0x230B], [0x2329, 0x232A], [0x2768, 0x2769], [0x276A, 0x276B], [0x276C, 0x276D],
  [0x276E, 0x276F], [0x2770, 0x2771], [0x2772, 0x2773], [0x2774, 0x2775], [0x27E6, 0x27E7], [0x27E8, 0x27E9],
  [0x27EA, 0x27EB], [0x2983, 0x2984], [0x2985, 0x2986], [0x2987, 0x2988], [0x2989, 0x298A], [0x298B, 0x298C],
  [0x3008, 0x3009], [0x300A, 0x300B], [0x300C, 0x300D], [0x300E, 0x300F], [0x3010, 0x3011], [0x3014, 0x3015],
  [0x3016, 0x3017], [0x3018, 0x3019], [0x301A, 0x301B], [0xFE59, 0xFE5A], [0xFE5B, 0xFE5C], [0xFE5D, 0xFE5E],
  [0xFF08, 0xFF09], [0xFF3B, 0xFF3D], [0xFF5B, 0xFF5D], [0xFF5F, 0xFF60], [0xFF62, 0xFF63],
]);
const BRACKET_CLOSE = new Map([...BRACKET_OPEN].map(([o, c]) => [c, o]));
// U+2329/232A are canonically equivalent to U+3008/3009 (BD16).
const bracketId = (cp) => (cp === 0x2329 ? 0x3008 : cp === 0x232A ? 0x3009 : cp);

/** The mirrored bracket for rule L4, or null. */
export function mirrorOf(ch) {
  const m = MIRROR.get(ch);
  if (m) return m;
  if (!ch || ch.length > 2) return null;
  const cp = ch.codePointAt(0);
  const o = BRACKET_OPEN.get(cp);
  if (o) return String.fromCodePoint(o);
  const c = BRACKET_CLOSE.get(cp);
  return c ? String.fromCodePoint(c) : null;
}

/**
 * BD16: the bracket pairs of a row, as [open, close] unit indices sorted by the opening one. Only
 * units whose current type is ON count (`t` after the W rules).
 */
function bracketPairs(chars, t) {
  const pairs = [];
  const stack = [];
  for (let i = 0; i < chars.length; i++) {
    if (t[i] !== ON) continue;
    const ch = chars[i];
    if (!ch) continue;
    const cp = ch.codePointAt(0);
    const close = BRACKET_OPEN.get(cp);
    if (close !== undefined) {
      if (stack.length >= 63) break;
      stack.push({ close: bracketId(close), i });
      continue;
    }
    if (!BRACKET_CLOSE.has(cp)) continue;
    const id = bracketId(cp);
    for (let s = stack.length - 1; s >= 0; s--) {
      if (stack[s].close !== id) continue;
      pairs.push([stack[s].i, i]);
      stack.length = s;
      break;
    }
  }
  return pairs.sort((a, b) => a[0] - b[0]);
}

/* ------------------------------------------------------------------ joining / shaping */

// Joining types: D dual, R right (joins only to the letter before it), U non-joining, C join-causing
// (tatweel), T transparent (marks). Presentation forms: [isolated, final, initial, medial]; 0 = none.
const JOIN = new Map();
function dual(cp, base) { JOIN.set(cp, { t: 'D', f: [base, base + 1, base + 2, base + 3] }); }
function right(cp, base) { JOIN.set(cp, { t: 'R', f: [base, base + 1, 0, 0] }); }
(() => {
  JOIN.set(0x0621, { t: 'U', f: [0xFE80, 0, 0, 0] });
  right(0x0622, 0xFE81); right(0x0623, 0xFE83); right(0x0624, 0xFE85); right(0x0625, 0xFE87);
  dual(0x0626, 0xFE89); right(0x0627, 0xFE8D); dual(0x0628, 0xFE8F); right(0x0629, 0xFE93);
  dual(0x062A, 0xFE95); dual(0x062B, 0xFE99); dual(0x062C, 0xFE9D); dual(0x062D, 0xFEA1);
  dual(0x062E, 0xFEA5); right(0x062F, 0xFEA9); right(0x0630, 0xFEAB); right(0x0631, 0xFEAD);
  right(0x0632, 0xFEAF); dual(0x0633, 0xFEB1); dual(0x0634, 0xFEB5); dual(0x0635, 0xFEB9);
  dual(0x0636, 0xFEBD); dual(0x0637, 0xFEC1); dual(0x0638, 0xFEC5); dual(0x0639, 0xFEC9);
  dual(0x063A, 0xFECD);
  for (let cp = 0x063B; cp <= 0x063F; cp++) JOIN.set(cp, { t: 'D', f: [0, 0, 0, 0] });
  JOIN.set(0x0640, { t: 'C', f: [0, 0, 0, 0] }); // tatweel
  dual(0x0641, 0xFED1); dual(0x0642, 0xFED5); dual(0x0643, 0xFED9); dual(0x0644, 0xFEDD);
  dual(0x0645, 0xFEE1); dual(0x0646, 0xFEE5); dual(0x0647, 0xFEE9); right(0x0648, 0xFEED);
  JOIN.set(0x0649, { t: 'D', f: [0xFEEF, 0xFEF0, 0xFBE8, 0xFBE9] }); // alef maksura
  dual(0x064A, 0xFEF1);
  // Persian / Urdu and other common letters (Arabic Presentation Forms-A)
  right(0x0671, 0xFB50); dual(0x067B, 0xFB52); dual(0x067E, 0xFB56); dual(0x0680, 0xFB5A);
  dual(0x067A, 0xFB5E); dual(0x067F, 0xFB62); dual(0x0679, 0xFB66); dual(0x06A4, 0xFB6A);
  dual(0x06A6, 0xFB6E); dual(0x0684, 0xFB72); dual(0x0683, 0xFB76); dual(0x0686, 0xFB7A);
  dual(0x0687, 0xFB7E); right(0x068D, 0xFB82); right(0x068C, 0xFB84); right(0x068E, 0xFB86);
  right(0x0688, 0xFB88); right(0x0698, 0xFB8A); right(0x0691, 0xFB8C); dual(0x06A9, 0xFB8E);
  dual(0x06AF, 0xFB92); dual(0x06B3, 0xFB96); dual(0x06B1, 0xFB9A);
  JOIN.set(0x06BA, { t: 'D', f: [0xFB9E, 0xFB9F, 0, 0] }); // noon ghunna: no initial/medial forms
  dual(0x06BB, 0xFBA0); right(0x06C0, 0xFBA4); dual(0x06C1, 0xFBA6); dual(0x06BE, 0xFBAA);
  right(0x06D2, 0xFBAE); right(0x06D3, 0xFBB0); dual(0x06AD, 0xFBD3); right(0x06C7, 0xFBD7);
  right(0x06C6, 0xFBD9); right(0x06C8, 0xFBDB); right(0x06CB, 0xFBDE); right(0x06C5, 0xFBE0);
  right(0x06C9, 0xFBE2); dual(0x06D0, 0xFBE4); dual(0x06CC, 0xFBFC);
})();

/** Presentation forms [isolated, final, initial, medial] of a letter (0 = none), or null. */
export function presentationForms(cp) {
  const j = JOIN.get(cp);
  return j ? j.f.slice() : null;
}

// Arabic-script letters without presentation forms here (ArabicShaping.txt): the right-joining and
// non-joining ones; every other letter in these blocks is dual-joining. Non-letters (U+06D4 full
// stop, U+066D star, U+06DD end of ayah, …) never join.
const R_EXTRA = new Set([
  0x0672, 0x0673, 0x0675, 0x0676, 0x0677, 0x0689, 0x068A, 0x068B, 0x068F, 0x0690, 0x0692, 0x0693, 0x0694,
  0x0695, 0x0696, 0x0697, 0x0699, 0x06C3, 0x06C4, 0x06CA, 0x06CD, 0x06CF, 0x06D5, 0x06EE, 0x06EF,
  0x0759, 0x075A, 0x075B, 0x076B, 0x076C, 0x0771, 0x0773, 0x0774, 0x0778, 0x0779,
  0x08AA, 0x08AB, 0x08AC, 0x08AE, 0x08B1, 0x08B2, 0x08B9,
]);
const U_EXTRA = new Set([0x0674, 0x06E5, 0x06E6, 0x08AD]);
const LETTER_RE = /\p{L}/u;
const extraJT = new Map();

/** Joining type of a code point: 'D' | 'R' | 'U' | 'C' | 'T', or 'X' (not Arabic, breaks a join). */
export function joiningType(cp) {
  const j = JOIN.get(cp);
  if (j) return j.t;
  const c = bidiClass(cp);
  if (c === NSM) return 'T';
  if (cp === 0x200D) return 'C'; // ZWJ
  if (c === AL && ((cp >= 0x0620 && cp <= 0x06FF) || (cp >= 0x0750 && cp <= 0x077F) || (cp >= 0x08A0 && cp <= 0x08FF))) {
    let t = extraJT.get(cp);
    if (!t) {
      t = R_EXTRA.has(cp) ? 'R' : U_EXTRA.has(cp) ? 'U' : LETTER_RE.test(String.fromCodePoint(cp)) ? 'D' : 'U';
      extraJT.set(cp, t);
    }
    return t;
  }
  return 'X';
}

const FORM_ISO = 0, FORM_FIN = 1, FORM_INI = 2, FORM_MED = 3;

function firstCp(s) {
  return s ? s.codePointAt(0) : -1;
}

/** Joining type of a cluster (its base character); '' → 'X'. */
function clusterJT(ch) {
  return ch ? joiningType(firstCp(ch)) : 'X';
}

/**
 * A zero-width joiner control that xterm keeps in the cell of the character before it (it has no
 * cell of its own): 1 = ZWNJ (U+200C, cuts the join to the next letter, as in Persian "می‌خواهم"),
 * 2 = ZWJ (U+200D, forces it), 0 = none. The last one in the cluster wins.
 */
function clusterZw(ch) {
  if (!ch || ch.length < 2) return 0;
  const a = ch.lastIndexOf('\u200C'), b = ch.lastIndexOf('\u200D');
  if (a <= 0 && b <= 0) return 0;
  return a > b ? 1 : 2;
}

/**
 * Join a sequence of clusters given in reading order (the order of the letters in the word).
 * Returns the display strings; clusters that do not change are returned as they are.
 */
function shapeClusters(clusters) {
  const n = clusters.length;
  const jt = clusters.map(clusterJT);
  const zw = clusters.map(clusterZw);
  const out = clusters.slice();
  for (let k = 0; k < n; k++) {
    const t = jt[k];
    if (t !== 'D' && t !== 'R' && t !== 'U') continue;
    const cp = firstCp(clusters[k]);
    const forms = JOIN.get(cp);
    if (!forms) continue;
    // The letters before and after, skipping transparent marks. A ZWNJ / ZWJ between the two
    // (kept in the earlier cluster, after its base) decides first.
    let p = k - 1;
    let zp = 0;
    while (p >= 0) { if (!zp) zp = zw[p]; if (jt[p] !== 'T') break; p--; }
    const prevJoins = t !== 'U' && zp !== 1 && (zp === 2 || (p >= 0 && (jt[p] === 'D' || jt[p] === 'C')));
    let q = k + 1;
    let zq = zw[k];
    while (q < n && jt[q] === 'T') { if (!zq) zq = zw[q]; q++; }
    const nextJoins = t === 'D' && zq !== 1 && (zq === 2 || (q < n && (jt[q] === 'D' || jt[q] === 'R' || jt[q] === 'C')));
    let form = FORM_ISO;
    if (prevJoins && nextJoins) form = FORM_MED;
    else if (prevJoins) form = FORM_FIN;
    else if (nextJoins) form = FORM_INI;
    let g = forms.f[form];
    if (!g && form === FORM_MED) g = forms.f[FORM_FIN]; // missing medial: keep the join from the right
    if (!g && form === FORM_INI) g = forms.f[FORM_ISO];
    if (!g) continue;
    const base = String.fromCodePoint(cp);
    out[k] = String.fromCodePoint(g) + clusters[k].slice(base.length);
  }
  return out;
}

/**
 * Map a logical sequence of Arabic letters to presentation forms. `letters` is a string (each
 * letter followed by its harakat) or an array of clusters; the result has the same type.
 * Lam-alef stays two characters (no ligature).
 */
export function shape(letters) {
  if (Array.isArray(letters)) return shapeClusters(letters);
  const s = String(letters || '');
  // Split into clusters: a base character plus the transparent marks after it.
  const clusters = [];
  for (const ch of s) {
    const cp = ch.codePointAt(0);
    if (clusters.length && joiningType(cp) === 'T') clusters[clusters.length - 1] += ch;
    else clusters.push(ch);
  }
  return shapeClusters(clusters).join('');
}

/* ------------------------------------------------------------------ levels (UAX #9, simplified) */

const isNeutral = (t) => t === WS || t === ON || t === B || t === S || t === BN;
const strongOf = (t) => (t === L ? L : (t === R || t === EN || t === AN) ? R : -1);

/**
 * Resolve embedding levels for one paragraph of level 0. `types` holds the bidi class of each
 * unit; `chars` (optional) the unit's text, used to find bracket pairs for rule N0. Returns a
 * Uint8Array of levels (0 = LTR, 1 = RTL, 2 = number inside RTL).
 */
export function resolveLevels(types, chars) {
  const n = types.length;
  const t = Array.from(types);
  // W1: NSM takes the type of the previous unit (sos = L).
  for (let i = 0; i < n; i++) if (t[i] === NSM) t[i] = i === 0 ? L : t[i - 1];
  // W2: EN after AL → AN.
  let last = L;
  for (let i = 0; i < n; i++) {
    if (t[i] === L || t[i] === R || t[i] === AL) last = t[i];
    else if (t[i] === EN && last === AL) t[i] = AN;
  }
  // W3: AL → R.
  for (let i = 0; i < n; i++) if (t[i] === AL) t[i] = R;
  // W4: a single ES between ENs → EN; a single CS between numbers of the same type → that type.
  for (let i = 1; i < n - 1; i++) {
    if (t[i] === ES && t[i - 1] === EN && t[i + 1] === EN) t[i] = EN;
    else if (t[i] === CS && t[i - 1] === EN && t[i + 1] === EN) t[i] = EN;
    else if (t[i] === CS && t[i - 1] === AN && t[i + 1] === AN) t[i] = AN;
  }
  // W5: ETs next to EN → EN.
  for (let i = 0; i < n; i++) {
    if (t[i] !== ET) continue;
    let j = i;
    while (j < n && t[j] === ET) j++;
    if ((i > 0 && t[i - 1] === EN) || (j < n && t[j] === EN)) for (let k = i; k < j; k++) t[k] = EN;
    i = j - 1;
  }
  // W6: remaining separators and terminators → ON.
  for (let i = 0; i < n; i++) if (t[i] === ES || t[i] === ET || t[i] === CS) t[i] = ON;
  // W7: EN after L (or sos) → L.
  last = L;
  for (let i = 0; i < n; i++) {
    if (t[i] === L || t[i] === R) last = t[i];
    else if (t[i] === EN && last === L) t[i] = L;
  }
  // N0: a bracket pair takes the paragraph direction (L) when it holds L text; else R when it holds
  // R text (EN/AN count as R) and the strong text before the opening bracket is R too; else L.
  // A pair with no strong text inside is left to N1/N2. Earlier pairs feed later ones.
  if (chars && chars.length === n) {
    for (const [o, c] of bracketPairs(chars, t)) {
      let inside = -1;
      for (let k = o + 1; k < c; k++) {
        const d = strongOf(t[k]);
        if (d === L) { inside = L; break; }
        if (d === R) inside = R;
      }
      if (inside < 0) continue;
      let dir = L;
      if (inside === R) {
        let before = L; // sos
        for (let k = o - 1; k >= 0; k--) { const d = strongOf(t[k]); if (d >= 0) { before = d; break; } }
        dir = before;
      }
      t[o] = dir; t[c] = dir;
    }
  }
  // N1 / N2: neutrals take the direction around them when both sides agree, else the paragraph's (L).
  for (let i = 0; i < n; i++) {
    if (!isNeutral(t[i])) continue;
    let j = i;
    while (j < n && isNeutral(t[j])) j++;
    const before = i === 0 ? L : strongOf(t[i - 1]);
    const after = j === n ? L : strongOf(t[j]);
    const dir = before === after ? before : L;
    for (let k = i; k < j; k++) t[k] = dir;
    i = j - 1;
  }
  // I1 / I2 at paragraph level 0.
  const levels = new Uint8Array(n);
  for (let i = 0; i < n; i++) levels[i] = t[i] === R ? 1 : (t[i] === AN || t[i] === EN) ? 2 : 0;
  // L1: segment separators, and whitespace before them or at the end of the row → paragraph level.
  let trailing = true;
  for (let i = n - 1; i >= 0; i--) {
    const o = types[i];
    if (o === S || o === B) { levels[i] = 0; trailing = true; continue; }
    if (trailing && (o === WS || o === BN)) { levels[i] = 0; continue; }
    trailing = false;
  }
  return levels;
}

/** L2: the visual order (array of unit indices) for the given levels. */
export function reorder(levels) {
  const n = levels.length;
  const order = Array.from({ length: n }, (_, i) => i);
  let max = 0;
  for (let i = 0; i < n; i++) if (levels[i] > max) max = levels[i];
  for (let lev = max; lev >= 1; lev--) {
    for (let i = 0; i < n; i++) {
      if (levels[order[i]] < lev) continue;
      let j = i;
      while (j < n && levels[order[j]] >= lev) j++;
      for (let a = i, b = j - 1; a < b; a++, b--) { const tmp = order[a]; order[a] = order[b]; order[b] = tmp; }
      i = j - 1;
    }
  }
  return order;
}

/* ------------------------------------------------------------------ rows */

/**
 * Lay out one terminal row. `cells` is `[{ ch, w }]` (see the top of the file). Returns null when
 * there is nothing to change (no RTL text, or mode 'off'), else the layout described at the top.
 */
export function layoutRow(cells, opts = {}) {
  const mode = (opts && opts.mode) || 'implicit';
  if (mode === 'off' || !cells || !cells.length) return null;
  const n = cells.length;

  // Units: one per cell, a wide cell and its continuation cell form one unit of width 2.
  const units = [];
  let anyRtl = false;
  let anyJoin = false;
  for (let x = 0; x < n; x++) {
    const c = cells[x] || {};
    const ch = typeof c.ch === 'string' ? c.ch : '';
    const span = c.w === 2 && x + 1 < n && cells[x + 1] && cells[x + 1].w === 0 ? 2 : 1;
    const cp = firstCp(ch);
    const cls = cp < 0 ? WS : bidiClass(cp);
    if (cls === R || cls === AL || cls === AN) anyRtl = true;
    const jt = clusterJT(ch);
    if (jt === 'D' || jt === 'R' || jt === 'U' || jt === 'C') anyJoin = true;
    units.push({ x, span, ch, cls, blank: !ch || ch === ' ' });
    if (span === 2) x++;
  }
  if (!anyRtl && !(mode === 'visual' && anyJoin)) return null;

  const m = units.length;
  // Shaping, in reading order: logical order ('implicit'); right to left ('visual').
  let disp;
  if (mode === 'visual') {
    const rev = units.map((u) => u.ch).reverse();
    disp = shapeClusters(rev).reverse();
  } else {
    disp = shapeClusters(units.map((u) => u.ch));
  }

  let ulev;
  let order;
  if (mode === 'visual') {
    ulev = new Uint8Array(m);
    for (let i = 0; i < m; i++) ulev[i] = units[i].cls === R || units[i].cls === AL ? 1 : 0;
    order = Array.from({ length: m }, (_, i) => i);
  } else {
    ulev = resolveLevels(units.map((u) => u.cls), units.map((u) => u.ch));
    order = reorder(ulev);
  }

  const visual = [];
  const v2l = new Int16Array(n);
  const l2v = new Int16Array(n);
  const levels = new Uint8Array(n);
  const blank = new Uint8Array(n);
  let changed = false;
  for (const ui of order) {
    const u = units[ui];
    const lev = ulev[ui];
    let ch = disp[ui];
    let mirrored = false;
    if (mode !== 'visual' && (lev & 1)) {
      const mch = mirrorOf(ch);
      if (mch) { ch = mch; mirrored = true; }
    }
    if (ch !== u.ch) changed = true;
    const v = visual.length;
    if (v !== u.x) changed = true;
    visual.push({ logical: u.x, ch, mirrored, w: u.span === 2 ? 2 : 1, rtl: !!(lev & 1) });
    v2l[v] = u.x; l2v[u.x] = v; levels[u.x] = lev; blank[u.x] = u.blank ? 1 : 0;
    if (u.span === 2) {
      visual.push({ logical: u.x + 1, ch: '', mirrored: false, w: 0, rtl: !!(lev & 1) });
      v2l[v + 1] = u.x + 1; l2v[u.x + 1] = v + 1; levels[u.x + 1] = lev; blank[u.x + 1] = 0;
    }
  }
  if (!changed) return null;
  return { visual, v2l, l2v, levels, blank, mode };
}

/**
 * Visual column of the logical cursor column x. Inside the row it is l2v[x]. On an empty cell
 * right after an RTL run that ends the text (spaces in between allowed), it is the run's left
 * edge: where the next Arabic letter will appear. Columns past the row are clamped. In mode
 * 'visual' nothing moved, so the column is kept.
 * Call as cursorVisual(layout, x), or with the spec's order cursorVisual(l2v, layout, x).
 */
export function cursorVisual(a, b, c) {
  let layout = a;
  let x = b;
  if (typeof c === 'number') { layout = b || (a ? { l2v: a } : null); x = c; }
  if (!layout || !layout.l2v) return x;
  const l2v = layout.l2v;
  const n = l2v.length;
  if (!n) return x;
  const xi = Math.max(0, Math.min(Math.floor(x), n));
  const { levels, blank } = layout;
  if (levels && blank && layout.mode !== 'visual') {
    // Rest of the row empty?
    let restBlank = true;
    for (let i = xi; i < n; i++) if (!blank[i]) { restBlank = false; break; }
    if (restBlank) {
      let k = xi - 1;
      while (k >= 0 && blank[k] && !(levels[k] & 1)) k--; // spaces typed after the run
      if (k >= 0 && levels[k] >= 1 && !blank[k]) {
        let start = k;
        while (start > 0 && levels[start - 1] >= 1) start--;
        let left = n;
        for (let i = start; i <= k; i++) if (l2v[i] < left) left = l2v[i];
        return left;
      }
    }
  }
  return xi >= n ? n - 1 : l2v[xi];
}
