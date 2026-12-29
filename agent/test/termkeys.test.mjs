// Terminal mouse and editing keys (web/js/termkeys.js): right-click copies the selection or pastes,
// Shift+Enter starts a new line in Claude Code, the word and line keys. In Node, on tiny stubs.
import test from 'node:test';
import assert from 'node:assert/strict';

const clip = { text: 'hello', reads: 0, written: [], deny: false, denyOnce: false };
let focused = true;
class El {
  constructor() { this.classList = { add() {}, remove() {}, toggle() {}, contains: () => false }; this.style = {}; this.childNodes = []; this.children = []; this.dataset = {}; }
  append() {} appendChild() {} remove() {} setAttribute() {} addEventListener() {} querySelector() { return null; }
}
globalThis.Node = El;
globalThis.Element = El;
globalThis.window = { isSecureContext: true, addEventListener() {}, removeEventListener() {}, matchMedia: () => ({ matches: false, addEventListener() {} }) };
globalThis.document = {
  hasFocus: () => focused, body: new El(), documentElement: new El(), addEventListener() {}, removeEventListener() {},
  createElement: () => new El(), createElementNS: () => new El(), createTextNode: () => new El(), querySelector: () => null, getElementById: () => null,
};
globalThis.requestAnimationFrame = (fn) => setTimeout(fn, 0);
Object.defineProperty(globalThis, 'navigator', {
  configurable: true,
  value: {
    userAgent: 'Windows', platform: 'Win32',
    clipboard: {
      async readText() { clip.reads++; if (clip.deny) throw new Error('NotAllowedError'); if (clip.denyOnce) { clip.denyOnce = false; throw new Error('not focused'); } return clip.text; },
      async writeText(t) { clip.written.push(t); },
    },
  },
});

const { editKeys, installRightClick } = await import('../../web/js/termkeys.js');
const { setClipboardReader } = await import('../../web/js/ui.js');

const settle = (ms = 5) => new Promise((resolve) => { setTimeout(resolve, ms); });

/** A terminal pane with installRightClick; press() is one right-click (or `o`), → what stayed the browser's. */
function pane({ selection = '' } = {}) {
  Object.assign(clip, { text: 'hello', reads: 0, written: [], deny: false, denyOnce: false });
  focused = true;
  setClipboardReader(null);
  const on = {};
  const term = {
    pasted: [], sel: selection, focus() {}, hasSelection: () => !!term.sel, getSelection: () => term.sel,
    clearSelection() { term.sel = ''; }, paste(t) { term.pasted.push(t); },
  };
  const p = { term, current: term };
  installRightClick({ addEventListener(type, fn, capture) { assert.equal(capture, true); on[type] = fn; } }, { getTerm: () => p.current });
  p.fire = (type, o = {}) => {
    const e = { button: 2, prevented: false, stopped: false, preventDefault() { e.prevented = true; }, stopPropagation() { e.stopped = true; }, ...o };
    on[type](e);
    return e;
  };
  p.press = (o) => ({ down: p.fire('mousedown', o), menu: p.fire('contextmenu', o) });
  return p;
}

test('right-click pastes the clipboard; the program and the browser menu do not get the click', async () => {
  const p = pane();
  const { down, menu } = p.press();
  await settle();
  assert.deepEqual(p.term.pasted, ['hello']);
  assert.ok(down.prevented && down.stopped && menu.prevented && menu.stopped);
});

test('right-click on a selection copies it, clears it and does not paste', async () => {
  const p = pane({ selection: 'npm test' });
  p.press();
  await settle();
  assert.deepEqual(clip.written, ['npm test']);
  assert.deepEqual(p.term.pasted, []);
  assert.equal(p.term.sel, '');
  assert.equal(clip.reads, 0);
});

test('modifiers, other buttons and the keyboard menu key stay the browser\'s', async () => {
  const p = pane();
  for (const o of [{ shiftKey: true }, { ctrlKey: true }, { altKey: true }, { metaKey: true }, { button: 0 }]) {
    const { down, menu } = p.press(o);
    assert.ok(!down.prevented && !down.stopped && !menu.prevented, JSON.stringify(o));
  }
  assert.ok(!p.fire('contextmenu', { button: 0 }).prevented, 'a menu without our right-click');
  await settle();
  assert.deepEqual(p.term.pasted, []);
});

test('a refused clipboard: the browser menu from then on, copying still works', async () => {
  const p = pane();
  clip.deny = true;
  p.press();
  await settle();
  const { down, menu } = p.press();
  assert.ok(!down.prevented && !menu.prevented);
  assert.equal(clip.reads, 1);
  p.term.sel = 'abc';
  assert.ok(p.press().down.prevented);
  await settle();
  assert.deepEqual(clip.written, ['abc']);
});

test('a read that failed without the focus is not taken as a refusal', async () => {
  const p = pane();
  focused = false;
  clip.deny = true;
  p.press();
  await settle(220);
  focused = true;
  clip.deny = false;
  p.press();
  await settle();
  assert.deepEqual(p.term.pasted, ['hello']);
});

test('a click that also focuses the window tries again', async () => {
  const p = pane();
  focused = false;
  clip.denyOnce = true;
  p.press();
  await settle(220);
  assert.deepEqual(p.term.pasted, ['hello']);
});

test('without a readable clipboard (plain HTTP) the browser menu opens', () => {
  const p = pane();
  window.isSecureContext = false;
  try { assert.ok(!p.press().down.prevented); } finally { window.isSecureContext = true; }
});

test('nothing is pasted into another terminal, or when the clipboard has no text', async () => {
  const p = pane();
  p.press();
  p.current = null; // closed before the clipboard answered
  await settle();
  assert.deepEqual(p.term.pasted, []);
  const q = pane();
  clip.text = '';
  q.press();
  await settle();
  assert.deepEqual(q.term.pasted, []);
});

test('the Mac app\'s own clipboard read comes first, the browser\'s when it fails', async () => {
  const p = pane();
  setClipboardReader(async () => 'native');
  p.press();
  await settle();
  assert.deepEqual([p.term.pasted, clip.reads], [['native'], 0]);
  setClipboardReader(async () => { throw new Error('no'); });
  p.press();
  await settle();
  assert.deepEqual(p.term.pasted, ['native', 'hello']);
  setClipboardReader(null);
});

const key = (k, mods = '') => ({ key: k, ctrlKey: mods.includes('c'), altKey: mods.includes('a'), shiftKey: mods.includes('s'), metaKey: mods.includes('m') });

test('Shift+Enter: a new line in Claude Code, Enter elsewhere', () => {
  assert.equal(editKeys(key('Enter', 's'), { claude: true }), '\x1b\r');
  assert.equal(editKeys(key('Enter', 's'), { claude: true, mac: true }), '\x1b\r');
  assert.equal(editKeys(key('Enter', 's'), {}), null);
  for (const m of ['', 'c', 'a', 'cs', 'm']) assert.equal(editKeys(key('Enter', m), { claude: true }), null, m);
  assert.equal(editKeys({ ...key('Enter', 's'), isComposing: true }, { claude: true }), null, 'an input method is composing');
});

test('word and line keys', () => {
  const win = { windows: true };
  // PowerShell and cmd.exe would type ^W: xterm's own bytes become the real keys in ConPTY.
  for (const shell of ['', 'C:\\Windows\\System32\\cmd.exe', 'C:\\Program Files\\PowerShell\\7\\pwsh.exe', 'powershell']) {
    assert.deepEqual(['Backspace', 'Delete'].map((k) => editKeys(key(k, 'c'), { ...win, shell })), [null, null], shell);
    assert.deepEqual(['Backspace', 'Delete'].map((k) => editKeys(key(k, 'c'), { ...win, shell, claude: true })), ['\x17', '\x1bd'], shell);
    assert.equal(editKeys(key('Backspace', 'm'), { ...win, shell, mac: true }), '\x1b[1;5H');
    assert.equal(editKeys(key('Delete', 'a'), { ...win, shell, mac: true }), '\x1b[3;5~');
  }
  for (const o of [{ ...win, shell: 'C:\\Program Files\\Git\\bin\\bash.exe' }, { ...win, shell: 'bash' }, { shell: '/bin/zsh' }, { ...win, shell: '"C:\\Git\\bin\\bash.exe"' }]) {
    assert.deepEqual(['Backspace', 'Delete'].map((k) => editKeys(key(k, 'c'), o)), ['\x17', '\x1bd'], o.shell);
    assert.equal(editKeys(key('Backspace', 'm'), { ...o, mac: true }), '\x15');
  }
  assert.equal(editKeys(key('Backspace'), win), null);
  assert.equal(editKeys(key('ArrowLeft', 'c'), win), null);
  const mac = { mac: true };
  assert.deepEqual(['ArrowLeft', 'ArrowRight', 'Backspace'].map((k) => editKeys(key(k, 'm'), mac)), ['\x01', '\x05', '\x15']);
  assert.deepEqual(['ArrowLeft', 'ArrowRight', 'Delete', 'Backspace'].map((k) => editKeys(key(k, 'a'), mac)), ['\x1bb', '\x1bf', '\x1bd', null]);
  assert.deepEqual(['ArrowLeft', 'ArrowRight'].map((k) => editKeys(key(k, 'm'), { mac: true, windows: true })), ['\x1b[H', '\x1b[F']);
  assert.deepEqual(['ArrowLeft', 'ArrowRight'].map((k) => editKeys(key(k, 'a'), { mac: true, windows: true })), ['\x1b[1;5D', '\x1b[1;5C']);
  assert.equal(editKeys(key('Backspace', 'c'), mac), null);
});
