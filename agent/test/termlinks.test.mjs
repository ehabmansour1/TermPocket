// Links in the terminals (web/js/termlinks.js): which cells are a link (also broken over rows), and
// Ctrl+click opens it while the running program does not get the click. In Node: @xterm/headless for the
// buffer, tiny stubs for the page. e2e/termlinks.e2e.mjs does the same with the real xterm in Chrome.
import test from 'node:test';
import assert from 'node:assert/strict';
import xtermHeadless from '@xterm/headless';

class El {
  constructor() { this.classList = { add() {}, remove() {}, toggle() {} }; this.style = {}; this.childNodes = []; this.children = []; this.dataset = {}; }
  append() {} appendChild() {} remove() {} setAttribute() {} addEventListener() {} querySelector() { return null; }
}
const opened = [];
globalThis.Node = El;
globalThis.Element = El;
globalThis.window = { isSecureContext: true, addEventListener() {}, removeEventListener() {}, matchMedia: () => ({ matches: false, addEventListener() {} }), open: (...a) => { opened.push(a); return null; } };
globalThis.document = {
  body: new El(), documentElement: new El(), addEventListener() {}, removeEventListener() {},
  createElement: () => new El(), createElementNS: () => new El(), createTextNode: () => new El(), querySelector: () => null, getElementById: () => null,
};
globalThis.requestAnimationFrame = (fn) => setTimeout(fn, 0);

const { linksAt, linkAt, oscLinkAt, webUrl, installLinks } = await import('../../web/js/termlinks.js');
const { openExternal, setUrlOpener } = await import('../../web/js/ui.js');
const { Terminal } = xtermHeadless;

async function render(text, { cols = 40, rows = 12, ...o } = {}) {
  const t = new Terminal({ cols, rows, scrollback: 100, allowProposedApi: true, ...o });
  await new Promise((r) => { t.write(text, r); });
  return t;
}
const urls = (t, y) => linksAt(t, y).map((l) => l.text);

test('a link in a row: its cells, and what belongs to the sentence stays out', async () => {
  const t = await render('see https://a.b/c?x=1&y=2#z. ok');
  assert.deepEqual(linksAt(t, 0), [{ url: 'https://a.b/c?x=1&y=2#z', text: 'https://a.b/c?x=1&y=2#z', start: { x: 4, y: 0 }, end: { x: 26, y: 0 } }]);
  assert.equal(linkAt(t, 3, 0), null);
  assert.ok(linkAt(t, 4, 0) && linkAt(t, 26, 0));
  assert.equal(linkAt(t, 27, 0), null, 'the full stop');
  for (const [text, want] of [
    ['(http://a.b/c)', ['http://a.b/c']],
    ['http://a.b/c_(d)', ['http://a.b/c_(d)']],
    ['[t](https://a.b/c),', ['https://a.b/c']],
    ['**https://a.b/c**', ['https://a.b/c']],
    ['"https://a.b/c" <http://d.e>', ['https://a.b/c', 'http://d.e']],
    ['| https://a.b/c│', ['https://a.b/c']],
    ['http://localhost:5173/', ['http://localhost:5173/']],
    ['HTTPS://A.B/c!', ['HTTPS://A.B/c']],
    ['\u0627\u0641\u062a\u062d https://a.b/c\u060c', ['https://a.b/c']],
    ['[https://a.b/c](https://a.b/c)', ['https://a.b/c', 'https://a.b/c']],
    ['[![D](https://a.b/i)](https://c.d/e)', ['https://a.b/i', 'https://c.d/e']],
    ['http://[::1]:3000/x', ['http://[::1]:3000/x']],
    ['\u00abhttps://a.b\u00bb \u201chttps://a.b/c\u201d', ['https://a.b', 'https://a.b/c']],
    ['https://a.b/c\u200f https://a.b/d\u2069', ['https://a.b/c', 'https://a.b/d']],
    ['https:// http://) ftp://a.b file:///c:/x', []],
    ['no link here', []],
  ]) assert.deepEqual(urls(await render(text), 0), want, text);
});

test('wide characters before a link shift its cells', async () => {
  const t = await render('\u65e5\u672c https://a.b/c');
  assert.deepEqual(linksAt(t, 0)[0].start, { x: 5, y: 0 });
});

test('a link the terminal wrapped is one link from each of its rows', async () => {
  const url = `https://a.b/${'x'.repeat(80)}/end`;
  const t = await render(`go ${url} now`);
  for (const y of [0, 1, 2]) assert.deepEqual(urls(t, y), [url], `row ${y}`);
  assert.deepEqual(urls(t, 3), []);
  assert.deepEqual(linksAt(t, 1)[0].start, { x: 3, y: 0 });
});

/** What Claude Code draws: Ink's wrap (wrap-ansi, hard: true) in columns 2 … cols - margin - 1. */
function claude(text, cols, margin, mark = '\u25cf ') {
  const width = cols - margin - 2;
  const rows = [''];
  for (const [i, word] of text.split(' ').entries()) {
    if (i) { if (rows.at(-1).length >= width) rows.push(''); rows[rows.length - 1] += ' '; }
    let len = rows.at(-1).length;
    if (word.length > width) {
      const left = width - len;
      if (Math.floor((word.length - 1) / width) < 1 + Math.floor((word.length - left - 1) / width)) rows.push('');
      for (const ch of word) { if (rows.at(-1).length === width) rows.push(''); rows[rows.length - 1] += ch; }
      continue;
    }
    if (len + word.length > width && len && word.length) { rows.push(''); len = 0; }
    rows[rows.length - 1] += word;
  }
  return rows.map((r, i) => (i ? '  ' : mark) + r.trimEnd()).join('\r\n');
}

test('a long link a program broke itself (Claude Code: a right margin, the rest indented)', async () => {
  const url = 'https://github.com/o/r/pull/123/files/abcdefghijklmnopqrstuvwxyz0123456789#diff';
  const t = await render(claude(`Look at ${url} and more text`, 40, 4));
  for (const y of [0, 1, 2]) assert.deepEqual(urls(t, y), [url], `row ${y}`);
  assert.deepEqual(urls(t, 3), []);
  // Nothing else on the screen, and the rest is letters only.
  const letters = `https://a.b/${'abcdefghij'.repeat(4)}`;
  const alone = await render(`  ${letters.slice(0, 34)}\r\n  ${letters.slice(34)}`);
  for (const y of [0, 1]) assert.deepEqual(urls(alone, y), [letters], `alone, row ${y}`);
});

test('Claude Code text at many widths: every link is whole, from each of its rows', async () => {
  const prose = 'This paragraph has enough ordinary words to fill several rows of the pane, so that its right edge is known and can be compared with the rows of the link. ';
  let n = 0;
  for (const url of ['https://github.com/ehabmansour1/TermPocket/releases', 'https://docs.anthropic.com/en/docs/claude-code/troubleshooting', 'https://a.b/c/d?x=1', 'https://github.com/o/r/blob/main/src/components/settings/account.tsx#L120']) {
    for (const margin of [0, 2, 4]) {
      for (let cols = 30; cols <= 90; cols += 4) {
        const t = await render(claude(`${prose}${prose}Open ${url} and check the page. ${prose}`, cols, margin), { cols, rows: 40 });
        const found = new Set();
        for (let y = 0; y < 40; y++) for (const u of urls(t, y)) found.add(u);
        n++;
        assert.deepEqual([...found], [url], `${cols} columns, margin ${margin}`);
      }
    }
  }
  assert.equal(n, 4 * 3 * 16);
});

test('a complete link near the edge: git push, a prompt, Claude Code text', async () => {
  const repo = 'https://github.com/ehabmansour1/TermPocket';
  for (let cols = 46; cols <= 80; cols++) {
    for (const [name, text, want] of [
      ['git push', `To ${repo}.git\r\n   3bd5ca4..4f099db  main -> main`, `${repo}.git`],
      ['in Claude Code', `  \u23bf  To ${repo}.git\r\n        3bd5ca4..4f099db  main -> main`, `${repo}.git`],
      ['alone, a word', `  ${repo}\r\n  Done`, repo],
    ]) {
      const t = await render(text, { cols });
      if (cols < text.indexOf('\r')) continue; // wrapped
      if (name === 'alone, a word' && cols === text.indexOf('\r')) continue; // full row, one word: read as broken
      assert.deepEqual(urls(t, 0), [want], `${name}, ${cols} columns`);
    }
    const pr = `${repo}/pull/12`;
    if (cols > pr.length) assert.deepEqual(urls(await render(`${pr}\r\nehab@Ehabs-MacBook-Pro ~ % `, { cols }), 0), [pr], `prompt, ${cols} columns`);
  }
});

test('Windows 10: a list of links as wide as the terminal', async () => {
  const t = await render('https://a.b/aaaaaaaa\r\nhttps://a.b/bbbbbbbb', { cols: 20, windowsPty: { backend: 'conpty', buildNumber: 19044 } });
  assert.equal(t.buffer.active.getLine(1).isWrapped, true, 'the quirk');
  assert.deepEqual([urls(t, 0), urls(t, 1)], [['https://a.b/aaaaaaaa'], ['https://a.b/bbbbbbbb']]);
});

test('the next row is not taken into a link that is complete', async () => {
  for (const [name, text, want] of [
    ['a word that had no room', 'aaaaaaaaaaaaaa https://a.b/cccccccccc\r\nand then', 'https://a.b/cccccccccc'],
    ['with a margin, a path', 'aaaaaaaaaaaaaa https://a.b/cccccccccc\r\nsrc/x.js', 'https://a.b/cccccccccc'],
    ['up to the edge, a word', 'aaaaaaaaaaaaaaaaaa https://a.b/ccccccccc\r\nand then', 'https://a.b/ccccccccc'],
    ['up to the edge, a list', 'aaaaaaaaaaaaaaaaaa https://a.b/ccccccccc\r\n- next', 'https://a.b/ccccccccc'],
    ['up to the edge, a link', 'aaaaaaaaaaaaaaaaaa https://a.b/ccccccccc\r\nhttps://d.e', 'https://a.b/ccccccccc'],
    ['a short row', 'https://a.b/c\r\nd/e', 'https://a.b/c'],
  ]) assert.deepEqual(urls(await render(text), 0), [want], name);
});

test('links in the scrollback', async () => {
  const t = await render(`https://a.b/first\r\n${'x\r\n'.repeat(30)}https://a.b/last`);
  assert.deepEqual(urls(t, 0), ['https://a.b/first']);
  assert.deepEqual(urls(t, 31), ['https://a.b/last']);
  assert.deepEqual(linksAt(t, 500), []);
});

test('only http and https are opened', () => {
  assert.equal(webUrl('https://a.b'), 'https://a.b/');
  for (const u of ['file:///c:/x', 'javascript:alert(1)', 'vscode://x', 'https://', '', null]) assert.equal(webUrl(u), null, String(u));
});

test('openExternal: a new tab without opener or referrer, the desktop app its own way', async () => {
  opened.length = 0;
  await openExternal('https://a.b/c');
  await openExternal('javascript:alert(1)');
  assert.deepEqual(opened, [['https://a.b/c', '_blank', 'noopener,noreferrer']]);
  const own = [];
  setUrlOpener(async (u) => { own.push(u); });
  await openExternal('https://a.b/d');
  await openExternal('file:///c:/x');
  setUrlOpener(null);
  assert.deepEqual(own, ['https://a.b/d']);
  assert.equal(opened.length, 1);
});

/** installLinks on a rendered terminal, cells of 10 × 20 px. */
async function pane(text, { mac = false, rtl = null } = {}) {
  const t = await render(text);
  const on = {};
  const went = [];
  const term = {
    cols: t.cols, rows: t.rows, buffer: t.buffer, options: {}, _core: t._core, provider: null,
    registerLinkProvider(p) { term.provider = p; },
    element: { title: '', querySelector: () => ({ getBoundingClientRect: () => ({ left: 100, top: 50, width: t.cols * 10, height: t.rows * 20 }) }) },
  };
  installLinks({ addEventListener(type, fn, capture) { assert.equal(capture, true); on[type] = fn; } }, { term, mac, getRtl: () => rtl, open: (u) => went.push(u) });
  const fire = (type, col, row, o = {}) => {
    const e = { button: 0, clientX: 105 + col * 10, clientY: 60 + row * 20, taken: 0, preventDefault() {}, stopPropagation() { e.taken++; }, ...o };
    on[type](e);
    return e.taken === 1;
  };
  const click = (col, row, o) => [fire('mousedown', col, row, o), fire('mouseup', col, row, o)];
  return { term, went, fire, click };
}

test('Ctrl+click opens the link and the program does not get the click', async () => {
  const p = await pane('see https://a.b/c ok');
  assert.deepEqual(p.click(6, 0, { ctrlKey: true }), [true, true]);
  assert.deepEqual(p.went, ['https://a.b/c']);
  for (const [name, col, row, o] of [
    ['no Ctrl', 6, 0, {}], ['beside the link', 1, 0, { ctrlKey: true }], ['another row', 6, 1, { ctrlKey: true }],
    ['Ctrl+Shift', 6, 0, { ctrlKey: true, shiftKey: true }], ['right button', 6, 0, { ctrlKey: true, button: 2 }],
    ['outside', -2, 0, { ctrlKey: true }], ['⌘ on a PC', 6, 0, { metaKey: true }],
  ]) assert.deepEqual(p.click(col, row, o), [false, false], name);
  assert.equal(p.went.length, 1);
  // Pressed on the link, released elsewhere: nothing opens, and the release is still not the program's.
  assert.equal(p.fire('mousedown', 6, 0, { ctrlKey: true }), true);
  assert.equal(p.fire('mouseup', 12, 0, { ctrlKey: true }), true);
  assert.equal(p.went.length, 1);
});

test('on a Mac it is ⌘+click', async () => {
  const p = await pane('see https://a.b/c ok', { mac: true });
  p.click(6, 0, { ctrlKey: true });
  assert.deepEqual(p.went, []);
  p.click(6, 0, { metaKey: true });
  assert.deepEqual(p.went, ['https://a.b/c']);
});

test('a row drawn right to left: the click is mapped to the buffer column', async () => {
  const p = await pane('see https://a.b/c ok', { rtl: { logicalCol: (y, v) => (y === 0 ? 19 - v : v) } });
  p.click(1, 0, { ctrlKey: true });
  assert.deepEqual(p.went, []);
  p.click(13, 0, { ctrlKey: true });
  assert.deepEqual(p.went, ['https://a.b/c']);
});

test('OSC 8 links: looked up at the click, whatever xterm said at the hover; the tooltip shows the address', async () => {
  const p = await pane('\x1b]8;;https://a.b/docs\x1b\\docs\x1b]8;;\x1b\\ https://a.b/text');
  assert.equal(oscLinkAt(p.term, 1, 0), 'https://a.b/docs');
  assert.equal(oscLinkAt(p.term, 5, 0), null);
  const h = p.term.options.linkHandler;
  h.hover({}, 'https://old.example/');
  assert.equal(p.term.element.title, 'https://old.example/\nCtrl+click to open');
  p.click(1, 0, { ctrlKey: true });
  p.click(6, 0, { ctrlKey: true });
  assert.deepEqual(p.went, ['https://a.b/docs', 'https://a.b/text']);
  h.leave();
  assert.equal(p.term.element.title, '');
});

test('OSC 8 without xterm\'s internals: the hovered link', async () => {
  const p = await pane('docs');
  const { buffer } = p.term;
  p.term.buffer = { active: { viewportY: 0, getLine: (y) => { const l = buffer.active.getLine(y); return l && { isWrapped: false, getCell: (x) => { const c = l.getCell(x); return c && { getWidth: () => c.getWidth(), getChars: () => c.getChars() }; } }; } } };
  assert.equal(oscLinkAt(p.term, 1, 0), undefined);
  p.term.options.linkHandler.hover({}, 'https://a.b/docs');
  p.click(1, 0, { ctrlKey: true });
  assert.deepEqual(p.went, ['https://a.b/docs']);
});

test('OSC 8 in a row drawn right to left', async () => {
  const p = await pane('\x1b]8;;https://a.b/docs\x1b\\docs\x1b]8;;\x1b\\ more', { rtl: { logicalCol: (y, v) => 8 - v } });
  p.click(1, 0, { ctrlKey: true });
  assert.deepEqual(p.went, []);
  p.click(7, 0, { ctrlKey: true });
  assert.deepEqual(p.went, ['https://a.b/docs']);
});

test('a tap is left to xterm and does not open by itself', async () => {
  const p = await pane('see https://a.b/c ok');
  p.fire('pointerdown', 6, 0, { pointerType: 'touch' });
  assert.deepEqual(p.click(6, 0), [false, false]);
  assert.deepEqual(p.went, []);
});

test('xterm gets 1-based ranges for its underline', async () => {
  const p = await pane('see https://a.b/c ok');
  let links;
  p.term.provider.provideLinks(1, (l) => { links = l; });
  assert.deepEqual(links.map((l) => [l.text, l.range]), [['https://a.b/c', { start: { x: 5, y: 1 }, end: { x: 17, y: 1 } }]]);
  p.term.provider.provideLinks(2, (l) => { links = l; });
  assert.equal(links, undefined);
});
