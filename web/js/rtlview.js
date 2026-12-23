// Arabic / RTL display over an xterm.js 6 terminal: a row-layout overlay, public API only.
//
// API (package P2 hooks it up in termview.js and vsterm.js):
//
//   import { attachRtl, rtlModeFor, getRtlSetting, setRtlSetting, toggleRtlSetting,
//            RTL_MENU_LABEL, RTL_TOOLTIP } from './rtlview.js';
//
//   const rtl = attachRtl(term, { getMode, screenEl });   // right after term.open(host)
//     getMode()  → 'implicit' | 'visual' | 'off', read on every pass. Optional; the default follows
//                  the setting only ('off', else 'implicit'). termview passes:
//                    () => rtlModeFor({ windowsHost: !!ctx.windowsPty, claudeRunning: !!session.claude?.running })
//     screenEl   → the terminal's `.xterm-screen` element. Optional; found under term.element.
//   rtl.refresh()   after a font, theme or fit change, and when getMode() may answer differently
//                   (for example claude.running changed). Cheap: unchanged rows are kept.
//   rtl.dispose()   on close (before or after term.dispose()).
//   rtl.mode        the mode of the last pass ('off' | 'implicit' | 'visual').
//   rtl.bdsmExplicit true after CSI 8 l (the program sends visual order), false after CSI 8 h / RIS.
//
//   getRtlSetting() → 'auto' | 'off'    the shared setting (localStorage `termpocket.termRtl`, the
//                                       key ui.js `store` uses for 'termRtl'; default 'auto').
//   setRtlSetting('auto' | 'off')       saves it and refreshes every attached terminal in the page
//                                       (other tabs follow through the storage event).
//   toggleRtlSetting() → new value      for the ⋯ menu item RTL_MENU_LABEL (tooltip RTL_TOOLTIP).
//   onRtlSettingChange(fn) → off()      notified with the new value.
//   rtlModeFor({ setting?, windowsHost, claudeRunning }) → mode, the rule of spec B.4.
//
// How it works. On each `term.onRender({start,end})` every rendered row is read through the
// public buffer API and tested with hasRtl(); a row without RTL text has no overlay and costs one
// regex test. A row with RTL text is laid out by bidi.js and drawn as `div.tp-rtl-row` inside
// `.xterm-screen` with one fixed-width span per cell (fg/bg/bold/italic/dim/underline/inverse/
// strikethrough/overline/invisible at cell granularity, theme ANSI 0–15, the 256-colour cube,
// extendedAnsi and RGB). The row is opaque, the xterm row under it is hidden (DOM renderer), and
// `pointer-events: none` leaves the mouse to xterm. The buffer stays in logical order, so copy,
// search, snapshots and input are untouched.
// - Cursor: drawn at cursorVisual() in the style xterm uses for it (block / bar / underline when
//   focused, cursorInactiveStyle — outline by default — when not); it does not blink.
// - Selection: a row that intersects the selection drops its overlay and shows logical order, so
//   the highlight matches what is selected.
// - Resize, scroll, font and theme changes: rows are re-laid out (onRender covers scrolling).
// - BDSM: CSI 8 l (explicit, visual order) forces mode 'visual'; CSI 8 h and RIS go back. The
//   handlers only record the state and return false, so xterm still sees the sequences.
// - Mode 'off': every overlay is removed and the view is a no-op.
// Limits: rows are laid out one by one and left-aligned (a wrapped line is separate paragraphs);
// explicit BiDi embeddings are ignored; clicks in full-screen programs and selections use logical
// columns; TUIs that pad or truncate Arabic text may misplace the cursor on that row.

import { hasRtl, layoutRow, cursorVisual } from './bidi.js';

export const RTL_SETTING_KEY = 'termRtl';
const LS_KEY = 'termpocket.' + RTL_SETTING_KEY;
export const RTL_MENU_LABEL = 'Arabic/RTL display';
export const RTL_TOOLTIP = 'Arabic, Persian and Hebrew are reordered and joined for display. Each terminal row is laid out '
  + 'on its own and is left-aligned. Letters use one cell each, so words may show small gaps, and lam-alef is drawn as '
  + 'two letters. Selecting text, and clicks in full-screen programs, use the original (logical) order. Copied text is '
  + 'exactly what the program printed. Claude Code on Windows reorders its own text, and TermPocket detects this.';
const ARABIC_FALLBACK_FONTS = "'Cascadia Mono','Segoe UI','Noto Sans Arabic','Noto Naskh Arabic',sans-serif";

/* ------------------------------------------------------------------ setting */

const views = new Set();
const listeners = new Set();
let storageHooked = false;

function readSetting() {
  try {
    const ls = globalThis.localStorage;
    if (!ls) return 'auto';
    let v = ls.getItem(LS_KEY);
    if (v != null) { try { v = JSON.parse(v); } catch { /* raw string */ } }
    else v = ls.getItem(RTL_SETTING_KEY); // bare key, as the spec names it
    return v === 'off' || v === false ? 'off' : 'auto';
  } catch { return 'auto'; }
}

/** The shared "Arabic/RTL display" setting: 'auto' (default) or 'off'. */
export function getRtlSetting() {
  return readSetting();
}

function notifyAll(v) {
  for (const view of views) { try { view.refresh(); } catch { /* ignore */ } }
  for (const fn of listeners) { try { fn(v); } catch { /* ignore */ } }
}

/** Save the setting ('auto' | 'off') and refresh every attached terminal in this page. */
export function setRtlSetting(value) {
  const v = value === 'off' || value === false ? 'off' : 'auto';
  try { globalThis.localStorage && globalThis.localStorage.setItem(LS_KEY, JSON.stringify(v)); } catch { /* ignore */ }
  notifyAll(v);
  return v;
}

/** Flip the setting; returns the new value. */
export function toggleRtlSetting() {
  return setRtlSetting(readSetting() === 'off' ? 'auto' : 'off');
}

/** Called with the new value when the setting changes (here or in another tab). Returns off(). */
export function onRtlSettingChange(fn) {
  listeners.add(fn);
  return () => listeners.delete(fn);
}

function hookStorage() {
  if (storageHooked || typeof window === 'undefined' || !window.addEventListener) return;
  storageHooked = true;
  window.addEventListener('storage', (e) => {
    if (e.key === LS_KEY || e.key === RTL_SETTING_KEY || e.key == null) notifyAll(readSetting());
  });
}

/**
 * The display mode for one terminal (spec B.4): 'off' when the setting is off; 'visual' when the
 * host is Windows and Claude Code runs in the session (it reorders its own output); else 'implicit'.
 */
export function rtlModeFor({ setting, windowsHost, claudeRunning } = {}) {
  const s = setting === undefined ? readSetting() : setting;
  if (s === 'off' || s === false) return 'off';
  if (windowsHost && claudeRunning) return 'visual';
  return 'implicit';
}

/* ------------------------------------------------------------------ colours */

// xterm.js defaults (ThemeService) for a theme that leaves them out.
const DEFAULT_ANSI = [
  '#2e3436', '#cc0000', '#4e9a06', '#c4a000', '#3465a4', '#75507b', '#06989a', '#d3d7cf',
  '#555753', '#ef2929', '#8ae234', '#fce94f', '#729fcf', '#ad7fa8', '#34e2e2', '#eeeeec',
];
const ANSI_NAMES = ['black', 'red', 'green', 'yellow', 'blue', 'magenta', 'cyan', 'white',
  'brightBlack', 'brightRed', 'brightGreen', 'brightYellow', 'brightBlue', 'brightMagenta', 'brightCyan', 'brightWhite'];

const hex2 = (n) => n.toString(16).padStart(2, '0');

/** The 256-colour palette for a theme: ANSI 0–15 from the theme, 16–231 cube, 232–255 greys. */
export function buildPalette(theme = {}) {
  const t = theme || {};
  const pal = new Array(256);
  for (let i = 0; i < 16; i++) pal[i] = t[ANSI_NAMES[i]] || DEFAULT_ANSI[i];
  const lv = [0, 0x5f, 0x87, 0xaf, 0xd7, 0xff];
  for (let i = 0; i < 216; i++) {
    pal[16 + i] = '#' + hex2(lv[Math.floor(i / 36)]) + hex2(lv[Math.floor(i / 6) % 6]) + hex2(lv[i % 6]);
  }
  for (let i = 0; i < 24; i++) { const g = 8 + i * 10; pal[232 + i] = '#' + hex2(g) + hex2(g) + hex2(g); }
  const ext = Array.isArray(t.extendedAnsi) ? t.extendedAnsi : [];
  for (let i = 0; i < ext.length && 16 + i < 256; i++) if (ext[i]) pal[16 + i] = ext[i];
  return {
    pal,
    fg: t.foreground || '#ffffff',
    bg: t.background || '#000000',
    // xterm's defaults: a white cursor with black text, whatever the theme's fg/bg.
    cursor: t.cursor || '#ffffff',
    cursorAccent: t.cursorAccent || '#000000',
  };
}

/** Half-transparent version of a CSS colour (dim text). */
function dimColor(c) {
  const m = /^#([0-9a-f]{6})$/i.exec(c);
  if (m) return '#' + m[1] + '80';
  const s = /^#([0-9a-f]{3})$/i.exec(c);
  if (s) return '#' + s[1].split('').map((d) => d + d).join('') + '80';
  return `color-mix(in srgb, ${c} 50%, transparent)`;
}

/**
 * Resolve one cell's colours and attributes. `a` holds the raw attributes read from an
 * IBufferCell (see readAttrs). Returns { fg, bg (null = default background), bold, italic, dim,
 * underline, strike, overline, invisible }.
 */
export function resolveCellStyle(a, palette, opts = {}) {
  const brightBold = (opts && opts.drawBoldTextInBrightColors) !== false;
  // As xterm's DOM renderer: inverse swaps the raw colours first, then bold brightens the
  // (new) foreground when it is one of the 8 base colours.
  let fgMode = a.fgMode, fgv = a.fg, bgMode = a.bgMode, bgv = a.bg;
  if (a.inverse) { fgMode = a.bgMode; fgv = a.bg; bgMode = a.fgMode; bgv = a.fg; }
  const rgb = (v) => '#' + (v >>> 0).toString(16).padStart(6, '0').slice(-6);
  let fg;
  if (fgMode === 'rgb') fg = rgb(fgv);
  else if (fgMode === 'pal') fg = palette.pal[(a.bold && brightBold && fgv < 8) ? fgv + 8 : fgv] || null;
  else fg = a.inverse ? palette.bg : null;
  let bg;
  if (bgMode === 'rgb') bg = rgb(bgv);
  else if (bgMode === 'pal') bg = palette.pal[bgv] || null;
  else bg = a.inverse ? palette.fg : null;
  if (!fg) fg = palette.fg;
  if (a.dim) fg = dimColor(fg);
  if (a.invisible) fg = 'transparent';
  return {
    fg, bg, bold: !!a.bold, italic: !!a.italic, underline: !!a.underline, strike: !!a.strike,
    overline: !!a.overline, invisible: !!a.invisible, dim: !!a.dim,
  };
}

/** Raw attributes of an IBufferCell (xterm 6 public API). */
export function readAttrs(c) {
  return {
    fgMode: c.isFgRGB() ? 'rgb' : c.isFgPalette() ? 'pal' : 'def',
    fg: c.getFgColor(),
    bgMode: c.isBgRGB() ? 'rgb' : c.isBgPalette() ? 'pal' : 'def',
    bg: c.getBgColor(),
    bold: c.isBold() ? 1 : 0,
    italic: c.isItalic() ? 1 : 0,
    dim: c.isDim() ? 1 : 0,
    underline: c.isUnderline() ? 1 : 0,
    inverse: c.isInverse() ? 1 : 0,
    invisible: c.isInvisible() ? 1 : 0,
    strike: c.isStrikethrough() ? 1 : 0,
    overline: typeof c.isOverline === 'function' && c.isOverline() ? 1 : 0,
  };
}

const attrKey = (a) => (a ? `${a.fgMode}${a.fg},${a.bgMode}${a.bg},${a.bold}${a.italic}${a.dim}${a.underline}${a.inverse}${a.invisible}${a.strike}${a.overline}` : '-');

/**
 * Read `cols` cells of an IBufferLine into bidi.js cells plus their attributes.
 * Works with @xterm/xterm and @xterm/headless lines (used by the tests).
 */
export function readLine(line, cols, cell) {
  const cells = new Array(cols);
  const attrs = new Array(cols);
  for (let x = 0; x < cols; x++) {
    const c = line ? line.getCell(x, cell) : undefined;
    if (!c) { cells[x] = { ch: '', w: 1 }; attrs[x] = null; continue; }
    cells[x] = { ch: c.getChars(), w: c.getWidth() };
    attrs[x] = readAttrs(c);
  }
  return { cells, attrs };
}

/* ------------------------------------------------------------------ CSS */

const CSS = `
.tp-rtl-layer{position:absolute;left:0;top:0;pointer-events:none;z-index:2;overflow:hidden}
.tp-rtl-row{position:absolute;left:0;overflow:hidden;white-space:pre;direction:ltr;unicode-bidi:isolate;pointer-events:none;
  font-kerning:none;font-variant-ligatures:none;letter-spacing:0}
.tp-rtl-row>span{position:absolute;top:0;height:100%;text-align:center;overflow:visible}
.tp-rtl-cursor{position:absolute;top:0;height:100%;box-sizing:border-box;text-align:center;overflow:hidden}
`;

function injectCss(doc) {
  if (!doc || !doc.head || doc.getElementById('tp-rtl-css')) return;
  const st = doc.createElement('style');
  st.id = 'tp-rtl-css';
  st.textContent = CSS;
  doc.head.appendChild(st);
}

/* ------------------------------------------------------------------ attach */

const hasParam = (params, n) => Array.isArray(params) && params.some((p) => p === n || (Array.isArray(p) && p[0] === n));

/**
 * Attach the RTL overlay to an opened xterm.js Terminal.
 * @param {object} term  xterm.js 6 Terminal (after term.open()).
 * @param {{ getMode?: () => 'implicit'|'visual'|'off', screenEl?: HTMLElement }} [opts]
 * @returns {{ refresh(): void, dispose(): void, readonly mode: string, readonly bdsmExplicit: boolean }}
 */
export function attachRtl(term, opts = {}) {
  const getMode = typeof opts.getMode === 'function' ? opts.getMode : () => rtlModeFor({ windowsHost: false });
  const subs = [];
  /** y → { el, key, hid } */
  const rows = new Map();
  let disposed = false;
  let layer = null;
  let screen = opts.screenEl || null;
  let lastMode = 'off';
  let bdsmExplicit = false;
  let cursorHidden = false;
  let paletteFor = null;
  let themeKey = '\u0000';
  let palette = buildPalette({});
  let geomKey = '';
  let raf = 0;
  const nullCell = (() => { try { return term.buffer.active.getNullCell(); } catch { return undefined; } })();

  const on = (name, fn) => { try { if (typeof term[name] === 'function') subs.push(term[name](fn)); } catch { /* ignore */ } };

  // BDSM (ANSI mode 8) and cursor visibility (DECTCEM): record only, let xterm handle them.
  const parser = term.parser;
  if (parser && typeof parser.registerCsiHandler === 'function') {
    try {
      subs.push(parser.registerCsiHandler({ final: 'h' }, (p) => { if (hasParam(p, 8)) { bdsmExplicit = false; schedule(); } return false; }));
      subs.push(parser.registerCsiHandler({ final: 'l' }, (p) => { if (hasParam(p, 8)) { bdsmExplicit = true; schedule(); } return false; }));
      subs.push(parser.registerCsiHandler({ prefix: '?', final: 'h' }, (p) => { if (hasParam(p, 25)) cursorHidden = false; return false; }));
      subs.push(parser.registerCsiHandler({ prefix: '?', final: 'l' }, (p) => { if (hasParam(p, 25)) cursorHidden = true; return false; }));
      subs.push(parser.registerCsiHandler({ intermediates: '!', final: 'p' }, () => { cursorHidden = false; return false; }));
      if (typeof parser.registerEscHandler === 'function') {
        subs.push(parser.registerEscHandler({ final: 'c' }, () => { bdsmExplicit = false; cursorHidden = false; schedule(); return false; }));
      }
    } catch { /* an older parser: BDSM is not tracked */ }
  }

  on('onRender', (e) => pass(e ? e.start : 0, e ? e.end : term.rows - 1));
  on('onResize', () => schedule());
  on('onScroll', () => schedule());
  on('onSelectionChange', () => pass(0, term.rows - 1));

  function schedule() {
    if (disposed || raf) return;
    const rq = globalThis.requestAnimationFrame;
    if (typeof rq !== 'function') { pass(0, term.rows - 1); return; }
    raf = rq(() => { raf = 0; pass(0, term.rows - 1); });
  }

  function effectiveMode() {
    let m;
    try { m = getMode(); } catch { m = 'implicit'; }
    if (m !== 'off' && m !== 'visual') m = 'implicit';
    if (m !== 'off' && bdsmExplicit) m = 'visual';
    return m;
  }

  function screenEl() {
    if (screen && screen.isConnected !== false) return screen;
    screen = term.element ? term.element.querySelector('.xterm-screen') : null;
    return screen;
  }

  function rowElement(y) {
    const s = screenEl();
    const box = s && s.querySelector('.xterm-rows');
    return box ? box.children[y] || null : null;
  }

  function ensureLayer() {
    const s = screenEl();
    if (!s) return null;
    if (!layer || layer.parentNode !== s) {
      const doc = s.ownerDocument;
      injectCss(doc);
      if (layer) { clearAll(); layer.remove(); }
      layer = doc.createElement('div');
      layer.className = 'tp-rtl-layer';
      layer.setAttribute('aria-hidden', 'true');
      s.appendChild(layer);
      rows.clear();
      geomKey = ''; // a new layer: the next pass sizes it and draws every row
    }
    return layer;
  }

  function removeRow(y) {
    const r = rows.get(y);
    if (!r) return;
    r.el.remove();
    if (r.hid) { r.hid.style.visibility = ''; }
    rows.delete(y);
  }

  function clearAll() {
    for (const y of [...rows.keys()]) removeRow(y);
  }

  function geometry() {
    const s = screenEl();
    if (!s) return null;
    const cols = term.cols, nrows = term.rows;
    const w = parseFloat(s.style.width) || s.offsetWidth;
    const h = parseFloat(s.style.height) || s.offsetHeight;
    if (!cols || !nrows || !w || !h) return null;
    return { cols, rows: nrows, cw: w / cols, ch: h / nrows, w, h };
  }

  function selectedRows() {
    try {
      if (!term.hasSelection || !term.hasSelection()) return null;
      const p = term.getSelectionPosition();
      if (!p) return null;
      // 0-based buffer rows in xterm 6; an end at column 0 does not select that row.
      const a = Math.min(p.start.y, p.end.y);
      let b = Math.max(p.start.y, p.end.y);
      const endPos = p.start.y > p.end.y ? p.start : p.end;
      if (endPos.x === 0 && b > a) b--;
      return [a, b];
    } catch { return null; }
  }

  function cursorInfo(y, rowEl) {
    const buf = term.buffer.active;
    if (buf.cursorY + buf.baseY - buf.viewportY !== y) return null;
    let style = null;
    if (rowEl) {
      // What the DOM renderer drew on that row tells visibility and style exactly.
      const c = rowEl.querySelector('.xterm-cursor');
      if (!c) return null;
      const cl = c.classList;
      style = cl.contains('xterm-cursor-outline') ? 'outline' : cl.contains('xterm-cursor-bar') ? 'bar'
        : cl.contains('xterm-cursor-underline') ? 'underline' : cl.contains('xterm-cursor-block') ? 'block' : null;
      if (!style) return null; // cursorInactiveStyle 'none'
    } else {
      if (cursorHidden) return null;
      const el = term.element;
      const focused = !!(el && (el.classList.contains('focus') || (term.textarea && el.ownerDocument.activeElement === term.textarea)));
      const o = term.options || {};
      style = focused ? (o.cursorStyle || 'block') : (o.cursorInactiveStyle || 'outline');
      if (style === 'none') return null;
    }
    return { x: buf.cursorX, style };
  }

  function fontOf() {
    const o = term.options || {};
    const fam = o.fontFamily ? `${o.fontFamily},${ARABIC_FALLBACK_FONTS}` : ARABIC_FALLBACK_FONTS;
    return { fam, size: o.fontSize || 15, weight: o.fontWeight || 'normal', bold: o.fontWeightBold || 'bold' };
  }

  function pass(start, end, force = false) {
    if (disposed) return;
    const mode = effectiveMode();
    if (mode === 'off') { lastMode = mode; clearAll(); return; }
    if (!ensureLayer()) return;
    const g = geometry();
    if (!g) return;
    const theme = term.options ? term.options.theme : null;
    if (theme !== paletteFor) {
      // A new theme object: rebuild only when its colours differ (options may hand out copies).
      paletteFor = theme;
      let tk = '';
      try { tk = JSON.stringify(theme || {}); } catch { /* ignore */ }
      if (tk !== themeKey) { themeKey = tk; palette = buildPalette(theme || {}); force = true; }
    }
    const f = fontOf();
    const gk = `${g.cols}x${g.rows}:${g.w}x${g.h}:${f.fam}:${f.size}:${f.weight}:${f.bold}`;
    if (gk !== geomKey || mode !== lastMode) { geomKey = gk; force = true; }
    lastMode = mode;
    if (force) { start = 0; end = g.rows - 1; }
    if (force) {
      layer.style.width = `${g.w}px`;
      layer.style.height = `${g.h}px`;
    }
    for (const y of [...rows.keys()]) if (y >= g.rows) removeRow(y);
    const sel = selectedRows();
    const buf = term.buffer.active;
    const lo = Math.max(0, start | 0), hi = Math.min(g.rows - 1, end | 0);
    for (let y = lo; y <= hi; y++) drawRow(y, buf, g, f, mode, sel, force);
  }

  function drawRow(y, buf, g, f, mode, sel, force) {
    const abs = buf.viewportY + y;
    const line = buf.getLine(abs);
    const text = line ? line.translateToString(true) : '';
    if (!text || !hasRtl(text) || (sel && abs >= sel[0] && abs <= sel[1])) { removeRow(y); return; }
    const { cells, attrs } = readLine(line, g.cols, nullCell);
    const layout = layoutRow(cells, { mode });
    if (!layout) { removeRow(y); return; }
    const rowEl = rowElement(y);
    const cur = cursorInfo(y, rowEl);
    const vx = cur ? cursorVisual(layout, cur.x) : -1;
    let key = `${mode}|${cur ? `${vx}:${cur.style}` : '-'}|`;
    for (let x = 0; x < g.cols; x++) key += cells[x].ch + '\u0001' + cells[x].w + attrKey(attrs[x]) + '\u0002';
    const old = rows.get(y);
    if (old && !force && old.key === key) return;

    const doc = layer.ownerDocument;
    const el = old ? old.el : doc.createElement('div');
    el.className = 'tp-rtl-row';
    const st = el.style;
    st.top = `${y * g.ch}px`;
    st.width = `${g.w}px`;
    st.height = `${g.ch}px`;
    st.lineHeight = `${g.ch}px`;
    st.fontFamily = f.fam;
    st.fontSize = `${f.size}px`;
    st.fontWeight = String(f.weight);
    st.background = palette.bg;
    st.color = palette.fg;
    const frag = doc.createDocumentFragment();
    let curSpanText = '';
    let curStyle = null;
    for (let v = 0; v < layout.visual.length; v++) {
      const cell = layout.visual[v];
      if (cell.w === 0) continue;
      const a = attrs[cell.logical];
      const s = a ? resolveCellStyle(a, palette, term.options) : null;
      if (v === vx) { curSpanText = cell.ch; curStyle = s; }
      if (!cell.ch && !(s && s.bg)) continue;
      const sp = doc.createElement('span');
      const ss = sp.style;
      ss.left = `${v * g.cw}px`;
      ss.width = `${cell.w * g.cw}px`;
      if (s) {
        if (s.fg !== palette.fg) ss.color = s.fg;
        if (s.bg) ss.background = s.bg;
        if (s.bold) ss.fontWeight = String(f.bold);
        if (s.italic) ss.fontStyle = 'italic';
        const deco = [s.underline && 'underline', s.overline && 'overline', s.strike && 'line-through'].filter(Boolean);
        if (deco.length) ss.textDecoration = deco.join(' ');
      }
      if (cell.ch) sp.textContent = cell.ch;
      frag.appendChild(sp);
    }
    if (cur && vx >= 0 && vx < g.cols) frag.appendChild(cursorElement(doc, cur.style, vx, layout, g, curSpanText, curStyle));
    el.replaceChildren(frag);
    if (!old) layer.appendChild(el);
    // Hide xterm's own row under the overlay (DOM renderer); the overlay is opaque anyway.
    if (old && old.hid && old.hid !== rowEl) old.hid.style.visibility = '';
    if (rowEl) rowEl.style.visibility = 'hidden';
    rows.set(y, { el, key, hid: rowEl });
  }

  function cursorElement(doc, style, vx, layout, g, text, s) {
    const c = doc.createElement('div');
    c.className = 'tp-rtl-cursor';
    const w = layout.visual[vx] && layout.visual[vx].w === 2 ? 2 : 1;
    const cs = c.style;
    cs.left = `${vx * g.cw}px`;
    cs.width = `${w * g.cw}px`;
    const color = palette.cursor;
    if (style === 'block') {
      cs.background = color;
      cs.color = palette.cursorAccent;
      if (s && s.bold) cs.fontWeight = 'bold';
      if (text) c.textContent = text;
    } else if (style === 'bar') {
      cs.width = `${Math.max(1, (term.options && term.options.cursorWidth) || 1)}px`;
      cs.background = color;
    } else if (style === 'underline') {
      cs.top = 'auto';
      cs.bottom = '0';
      cs.height = '2px';
      cs.background = color;
    } else {
      cs.border = `1px solid ${color}`;
    }
    return c;
  }

  const handle = {
    /** Re-read the mode, theme, font and size and redraw every row. */
    refresh() { if (!disposed) pass(0, term.rows - 1, true); },
    /** Remove the overlay and stop listening. */
    dispose() {
      if (disposed) return;
      disposed = true;
      views.delete(handle);
      if (raf && typeof globalThis.cancelAnimationFrame === 'function') globalThis.cancelAnimationFrame(raf);
      for (const d of subs) { try { d && d.dispose && d.dispose(); } catch { /* ignore */ } }
      subs.length = 0;
      clearAll();
      if (layer) layer.remove();
      layer = null;
    },
    get mode() { return lastMode; },
    get bdsmExplicit() { return bdsmExplicit; },
    /** Rows that currently have an overlay (viewport row indices), for tests and debugging. */
    get rows() { return [...rows.keys()].sort((a, b) => a - b); },
  };
  views.add(handle);
  hookStorage();
  // Rows already on screen (attach after a snapshot was written).
  schedule();
  return handle;
}
