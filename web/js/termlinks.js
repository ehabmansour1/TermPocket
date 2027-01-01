// Links in the terminals: Ctrl+click (⌘+click on a Mac) opens an http(s) link in the browser, as in
// VS Code. Used by both terminal views (termview.js, vsterm.js).
//
// - Hover: xterm underlines the link (registerLinkProvider for plain text, linkHandler for OSC 8
//   hyperlinks) and a tooltip shows where it goes.
// - Click: installLinks() takes the Ctrl+click itself, before xterm, so the running program (one that
//   uses the mouse) does not get it too. It looks the link up at that moment, in the buffer.
// - A tap on a touch screen has no Ctrl: it shows the address with an Open button.
// - Links broken over several rows are read as one: rows xterm wrapped, and rows a program broke itself
//   (Claude Code breaks a long link at its right margin and indents the rest), see joinSkip().
// - Rows with Arabic / Hebrew are drawn in another order (rtlview.js): a click is mapped back.

import { OS, openExternal, toast } from './ui.js';

// What a link may contain: not white space, quotes (also « » and curly ones), brackets that enclose links,
// table and box lines, or the invisible marks of right-to-left text.
const URL_CHARS = '[^\\s\\u0000-\\u001f"\'`<>{}|\\\\^\\u00ab\\u00bb\\u061c\\u200b-\\u200f\\u2018-\\u201f'
  + '\\u2026\\u202a-\\u202e\\u2039\\u203a\\u2066-\\u2069\\u2500-\\u259f]';
const URL_RE = new RegExp(`https?://${URL_CHARS}+`, 'gi');
const TAIL_RE = new RegExp(`${URL_CHARS}+$`);
const HEAD_RE = new RegExp(`^( *)(${URL_CHARS}+)(.*)$`);
const TRAILING_RE = /[.,;:!?*\u060c\u061b\u061f\u3001\u3002\uff0c]$/;
const LINKISH_RE = /[/?=&%#_~.\d-]|.{18}/;                  // a word with one of these, or this long, may be a link's rest
const NO_REST_RE = /^(?:https?:\/\/|[-*+\u2022]$|\d+[.)]$|[0-9a-f]{7,}\.\.)/i; // a link, a list mark, git's a1b2c3d..e4f5a6b
const MARKER_RE = /^\s*(?:\d+[.)]|[^\p{L}\p{N}\s]{1,2})?\s*$/u; // before a paragraph's first word: "● ", "  ⎿  ", "1. "
const OLD_CONPTY = 21376; // Windows builds before it: xterm guesses which rows were wrapped
const MAX_ROWS = 40;   // rows looked at above and below the pointer
const MAX_INDENT = 12; // of a continued row
const MAX_MARGIN = 8;  // columns a program may leave free at the right of a row it broke

/** The address to open for a link's text, or null: only http and https. */
export function webUrl(text) {
  try {
    const u = new URL(String(text));
    return (u.protocol === 'http:' || u.protocol === 'https:') && u.hostname ? u.href : null;
  } catch { return null; }
}

/** Cut what belongs to the sentence, not to the link: "(see https://a.b/c)." → https://a.b/c */
function trimUrl(s) {
  // A closing bracket the link did not open ends it: [https://a.b](https://a.b), ![x](https://a.b/i.png)](…
  const open = [];
  for (let i = 0; i < s.length; i++) {
    if (s[i] === '(' || s[i] === '[') open.push(s[i]);
    else if ((s[i] === ')' || s[i] === ']') && open.pop() !== (s[i] === ')' ? '(' : '[')) { s = s.slice(0, i); break; }
  }
  while (TRAILING_RE.test(s)) s = s.slice(0, -1);
  return s;
}

/** One buffer row: its text, and for each UTF-16 unit its cell (xs, 0-based) and that cell's width. */
function readRow(buf, y, cols) {
  const line = y >= 0 ? buf.getLine(y) : undefined;
  if (!line) return null;
  const row = { s: '', xs: [], ws: [], wrapped: line.isWrapped };
  for (let x = 0; x < cols; x++) {
    const c = line.getCell(x);
    if (!c) break;
    const w = c.getWidth();
    if (!w) continue; // the second half of a wide character
    const ch = c.getChars() || ' ';
    for (let i = 0; i < ch.length; i++) { row.xs.push(x); row.ws.push(w); }
    row.s += ch;
  }
  row.text = row.s.trimEnd();
  return row;
}

/** The column after the last character of a row. */
const edgeOf = (row) => (row.text ? row.xs[row.text.length - 1] + row.ws[row.text.length - 1] : 0);

/**
 * Whether the text around row `y` (the same indent, up to MAX_ROWS away) says that the program breaks its
 * rows at column `edge`: false when a row goes past it, true when another row ends exactly there or
 * several end close to it, null when there is too little text to tell.
 */
function breaksAt(buf, y, cols, indent, edge) {
  let near = 0;
  let exact = false;
  for (let i = y - MAX_ROWS; i <= y + MAX_ROWS; i++) {
    const row = i === y ? null : readRow(buf, i, cols);
    if (!row || !row.text[indent] || row.text[indent] === ' ' || !MARKER_RE.test(row.text.slice(0, indent))) continue;
    const e = edgeOf(row);
    if (e > edge) return false;
    if (e === edge) exact = true;
    if (e > edge - 12) near++;
  }
  return exact || near >= 3 ? true : null;
}

/**
 * Whether `next` (row y + 1) continues a link at the end of `prev` (row y): the number of characters to
 * skip at its start, or -1. A wrapped row continues as it is. For a row the program broke itself, `prev`
 * ends in link characters near the right edge and `next` starts with some. Programs that wrap at words
 * break only a word longer than a row, so with a margin left free at the right, or words after the token:
 *  - `next` is indented like the paragraph of `prev` (Claude Code), and both parts exceed a row;
 *  - no row around goes past the end of `prev`, which would mean there was room left;
 *  - a short rest of letters only ("eleases and more") needs the rows around to confirm that edge.
 */
function joinSkip(term, y, prev, next) {
  const { cols } = term;
  const buf = term.buffer.active;
  if (next.wrapped) {
    // Older Windows consoles do not tell: xterm takes every row under a full one as wrapped.
    const { buildNumber } = term.options.windowsPty || {};
    const guessed = buildNumber > 0 && buildNumber < OLD_CONPTY;
    if (!guessed || !/^(?: {2}|https?:\/\/)/i.test(next.s)) return 0;
  }
  const tail = TAIL_RE.exec(prev.text);
  const head = HEAD_RE.exec(next.text);
  if (!tail || !head) return -1;
  const indent = head[1].length;
  const token = head[2];
  const edge = edgeOf(prev);
  const margin = cols - edge;
  if (margin > MAX_MARGIN || indent > MAX_INDENT || NO_REST_RE.test(token) || !/^[\x21-\x7e]/.test(token)) return -1;
  const linkish = LINKISH_RE.test(trimUrl(token));
  if (margin === 0 && (linkish || !head[3].trim())) return indent;
  if (indent < 2 || !MARKER_RE.test(prev.text.slice(0, indent)) || tail[0].length + token.length <= edge - indent) return -1;
  const broke = breaksAt(buf, y, cols, indent, edge);
  return broke || (broke === null && linkish) ? indent : -1;
}

/**
 * The links that touch buffer row `y` (0-based).
 * @returns {{ url: string, text: string, start: {x: number, y: number}, end: {x: number, y: number} }[]}
 *   start / end: the first and the last cell, 0-based
 */
export function linksAt(term, y) {
  const buf = term.buffer.active;
  const { cols } = term;
  const here = readRow(buf, y, cols);
  if (!here) return [];
  const rows = [{ y, row: here, skip: 0 }];
  for (let n = 0; n < MAX_ROWS; n++) {
    const first = rows[0];
    const prev = readRow(buf, first.y - 1, cols);
    const skip = prev ? joinSkip(term, first.y - 1, prev, first.row) : -1;
    if (skip < 0) break;
    first.skip = skip;
    rows.unshift({ y: first.y - 1, row: prev, skip: 0 });
  }
  for (let n = 0; n < MAX_ROWS; n++) {
    const last = rows[rows.length - 1];
    const next = readRow(buf, last.y + 1, cols);
    const skip = next ? joinSkip(term, last.y, last.row, next) : -1;
    if (skip < 0) break;
    rows.push({ y: last.y + 1, row: next, skip });
  }
  let text = '';
  const at = []; // per UTF-16 unit of text: its cell
  rows.forEach(({ y: ry, row, skip }, i) => {
    const next = rows[i + 1];
    // Before a row the program broke, the free cells at the right are not part of the text.
    const to = next && (next.skip || !next.row.wrapped) ? row.text.length : row.s.length;
    for (let k = skip; k < to; k++) at.push({ x: row.xs[k], y: ry, w: row.ws[k] });
    text += row.s.slice(skip, to);
  });
  const out = [];
  URL_RE.lastIndex = 0;
  for (let m = URL_RE.exec(text); m; m = URL_RE.exec(text)) {
    const s = trimUrl(m[0]);
    URL_RE.lastIndex = m.index + Math.max(s.length, 1); // the cut part may hold the next link
    const url = webUrl(s);
    if (!url) continue;
    const a = at[m.index];
    const b = at[m.index + s.length - 1];
    if (a.y > y || b.y < y) continue;
    out.push({ url, text: s, start: { x: a.x, y: a.y }, end: { x: b.x + b.w - 1, y: b.y } });
  }
  return out;
}

/** The link at a cell of the buffer (0-based), or null. */
export function linkAt(term, x, y) {
  const n = y * term.cols + x;
  return linksAt(term, y).find((l) => l.start.y * term.cols + l.start.x <= n && n <= l.end.y * term.cols + l.end.x) || null;
}

/**
 * The address of the OSC 8 hyperlink at a cell, null when it has none, undefined when this xterm does not
 * tell (its public API has no way to ask; the hovered link is the fallback).
 */
export function oscLinkAt(term, x, y) {
  try {
    const cell = term.buffer.active.getLine(y).getCell(x);
    const id = cell.extended.urlId;
    if (typeof id !== 'number') return undefined;
    return id && cell.hasExtendedAttrs() ? webUrl(term._core._oscLinkService.getLinkData(id).uri) : null;
  } catch { return undefined; }
}

/**
 * Make the links of an opened xterm clickable.
 * @param {HTMLElement} el   an element around the xterm (listens in the capture phase, before xterm)
 * @param {{ term: object, getRtl?: () => object|null, mac?: boolean, open?: (url: string) => void }} opts
 *   getRtl: the terminal's RTL overlay (rtlview.js), if it has one
 */
export function installLinks(el, { term, getRtl = () => null, mac = OS === 'mac', open = openExternal }) {
  let osc = null;     // the OSC 8 link xterm says is under the pointer
  let touch = false;  // the last press was a finger
  let down = null;    // a press that may open a link: { x, y, url (Ctrl+press; null: a tap) }

  const tip = (text) => { if (term.element) term.element.title = text; };
  const hover = (url) => tip(`${url}\n${mac ? '⌘' : 'Ctrl'}+click to open`);
  const activate = () => {}; // clicks are handled below, with a fresh look at the buffer

  term.options.linkHandler = { // xterm passes http(s) links only
    activate,
    hover: (e, uri) => { osc = webUrl(uri); if (osc) hover(osc); },
    leave: () => { osc = null; tip(''); },
  };
  term.registerLinkProvider({
    provideLinks(y, callback) {
      const links = linksAt(term, y - 1).map((l) => ({
        text: l.text,
        range: { start: { x: l.start.x + 1, y: l.start.y + 1 }, end: { x: l.end.x + 1, y: l.end.y + 1 } },
        activate,
        hover: () => hover(l.url),
        leave: () => tip(''),
      }));
      callback(links.length ? links : undefined);
    },
  });

  /** The address under the mouse, or null. */
  function urlUnder(e) {
    const screen = term.element && term.element.querySelector('.xterm-screen');
    const r = screen && screen.getBoundingClientRect();
    if (!r || !r.width || !r.height) return null;
    const col = Math.floor((e.clientX - r.left) / (r.width / term.cols));
    const row = Math.floor((e.clientY - r.top) / (r.height / term.rows));
    if (col < 0 || row < 0 || col >= term.cols || row >= term.rows) return null;
    const rtl = getRtl();
    const x = rtl ? rtl.logicalCol(row, col) : col;
    const y = term.buffer.active.viewportY + row;
    const hyper = oscLinkAt(term, x, y);
    if (hyper || (hyper === undefined && osc && x === col)) return hyper || osc;
    const link = linkAt(term, x, y);
    return link && link.url;
  }

  el.addEventListener('pointerdown', (e) => { touch = e.pointerType === 'touch'; }, true);
  el.addEventListener('mousedown', (e) => {
    down = null;
    if (touch) { if (e.button === 0) down = { x: e.clientX, y: e.clientY, url: null }; return; }
    const ctrl = mac ? e.metaKey && !e.ctrlKey : e.ctrlKey && !e.metaKey;
    if (e.button !== 0 || !ctrl || e.shiftKey || e.altKey) return;
    const url = urlUnder(e);
    if (!url) return;
    down = { url, x: e.clientX, y: e.clientY };
    e.preventDefault();
    e.stopPropagation();
  }, true);
  el.addEventListener('mouseup', (e) => {
    if (!down || e.button !== 0) return;
    const { url, x, y } = down;
    down = null;
    if (!url) { // a tap: xterm gets it too (the keyboard opens as usual)
      const tapped = Math.hypot(e.clientX - x, e.clientY - y) <= 8 ? urlUnder(e) : null;
      if (tapped) toast(tapped, { action: { label: 'Open', onClick: () => open(tapped) } });
      return;
    }
    e.preventDefault();
    e.stopPropagation();
    // By distance, not by link: new output may have scrolled the link away meanwhile.
    if (Math.hypot(e.clientX - x, e.clientY - y) <= 8) open(url);
  }, true);
}
