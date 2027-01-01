// Phone-side file editor for VS Code windows: fs.read / fs.write / editor.open (§5.2).
// A monospace textarea with a synced line-number gutter, EOL preservation,
// unsaved-change protection, a coding-symbols key row and "Open on PC".
//
// Folders opened in TermPocket (pseudo window 'ws:<ws>', conn.js) answer fs.read with a `hash`:
// saving then sends fs.write {baseHash}, and the PC refuses with E_CONFLICT when the file changed
// since it was read (PROTOCOL §10.8) — no read-compare round trip. VS Code windows send no hash and
// keep the read-compare path. A folder has no VS Code behind it: no "Open on PC" there.
// A picture of such a folder is shown as a picture (images.js, imageview.js); VS Code windows cannot send one.

import {
  h, iconBtn, btn, toast, toastError, openView, actionSheet, sheet, confirmDialog, promptDialog, setChildren,
  banner, spinner, emptyState, copyText, fmtBytes, basename, dirname, store, clamp, noFocusSteal, haptic, edgeFade, shortPath,
} from './ui.js';
import { icon } from './icons.js';
import { isWsWindow } from './conn.js';
import { imageTypeOf, createPicture } from './images.js';
import { createImageView, pictureInfo } from './imageview.js';

const FONT_KEY = 'editorFontSize';
const WRAP_KEY = 'editorWrap';
/** Every editor that is open (desktop keeps several alive as tabs) — for the unload guard. */
const liveEditors = new Set();

/** Other editors (the desktop workbench's Monaco models) report unsaved edits through these. */
const dirtySources = new Set();
/** register(() => boolean) → unregister. Used by js/wb/editor-monaco.js. */
export function registerDirtySource(fn) {
  dirtySources.add(fn);
  return () => dirtySources.delete(fn);
}

/** True while any open editor has unsaved edits (beforeunload / "Reload" for an app update). */
export function anyEditorDirty() {
  for (const ed of liveEditors) {
    if (ed.closed) { liveEditors.delete(ed); continue; }
    if (ed.dirty) return true;
  }
  for (const fn of dirtySources) {
    try { if (fn()) return true; } catch { /* ignore */ }
  }
  return false;
}

const samePath = (a, b) => String(a || '').replace(/\\/g, '/').toLowerCase() === String(b || '').replace(/\\/g, '/').toLowerCase();
const norm = (t) => String(t ?? '').replace(/\r\n?/g, '\n');

const SYMBOLS = ['Tab', '{', '}', '(', ')', '[', ']', ';', ':', '=', '"', "'", '`', '<', '>', '/', '\\', '|', '&', '$', '#', '_', '-', '+', '*', '!', '?'];

/**
 * @param {object} ctx  { conn, vs }
 * @param {{ windowId: string, path: string, line?: number, column?: number,
 *           embed?: {host: HTMLElement, onClosed?: Function}, onDirty?: (dirty: boolean) => void,
 *           onTitle?: (name: string, path: string) => void }} opts
 *   embed → desktop split view: the editor lives in a tab pane (no back button, no symbol row).
 */
export function openEditor(ctx, { windowId, path, line, column, embed, onDirty, onTitle }) {
  const embedded = !!(embed && embed.host);
  let lastDirty = false;
  const { conn, vs } = ctx;
  const folder = isWsWindow(windowId); // a folder opened in TermPocket: no VS Code window behind it
  let doc = null;           // last fs.read result
  let original = '';        // textarea-normalised (LF) text as loaded/saved
  let eol = '\n';
  let indentUnit = '  ';
  let readOnly = false;
  let saving = false;
  let wrap = !!store.get(WRAP_KEY, false);
  let fontSize = clamp(Number(store.get(FONT_KEY, 13)) || 13, 9, 24);
  let lineCount = 0;
  let picture = null;       // the file as a picture (images.js) instead of text
  let imageView = null;
  let asText = false;       // an SVG opened as text
  let oldPc = false;        // the PC cannot send pictures

  /* ---------------------------------------------------------------- DOM */

  const nameEl = h('div', { class: 'view-title' }, basename(path));
  const dirtyDot = h('span', { class: 'dirty-dot', hidden: true, title: 'Unsaved changes' });
  const subEl = h('div', { class: 'view-sub mono', title: dirname(path) }, shortPath(dirname(path), 36));
  const saveBtn = iconBtn('save', 'Save (fs.write)', () => save(), { keepFocus: true, cls: 'save-btn' });
  const bannerSlot = h('div', { class: 'banner-slot' });
  const gutter = h('pre', { class: 'gutter mono', 'aria-hidden': 'true' });
  const ta = h('textarea', {
    class: 'code-area mono', spellcheck: false, autocomplete: 'off', autocapitalize: 'off',
    autocorrect: 'off', wrap: 'off', 'aria-label': `Contents of ${basename(path)}`,
  });
  const editorEl = h('div', { class: 'editor' }, gutter, ta);
  const body = h('div', { class: 'editor-body' }, spinner('Opening file…'));
  const status = h('div', { class: 'statusbar mono' });
  const symRow = h('div', { class: 'xkeys sym-keys', role: 'toolbar', 'aria-label': 'Code symbols' },
    SYMBOLS.map((s) => {
      const b = h('button', { type: 'button', class: 'xkey' }, s);
      noFocusSteal(b);
      b.addEventListener('click', () => { haptic(4); insertText(s === 'Tab' ? indentUnit : s); });
      return b;
    }));
  edgeFade(symRow);

  const root = h('section', { class: 'editor-view', 'aria-label': 'File editor' },
    h('header', { class: 'view-head' },
      embedded ? null : iconBtn('back', 'Back', () => view.back(), { cls: 'back' }),
      h('div', { class: 'view-titles' }, h('div', { class: 'title-row' }, nameEl, dirtyDot), subEl),
      h('div', { class: 'view-actions' },
        saveBtn,
        folder ? null : iconBtn('external', 'Open on PC', () => openOnPc(), { keepFocus: true }),
        iconBtn('more', 'More', () => showMenu()))),
    bannerSlot, body, symRow, status);

  const view = openView(root, {
    onBack: async () => {
      if (!isDirty()) return true;
      const discard = await confirmDialog({
        title: 'Discard unsaved changes?',
        message: `Your edits to ${basename(path)} haven’t been saved to the PC.`,
        confirmText: 'Discard', cancelText: 'Keep editing', danger: true, iconName: 'alert',
      });
      return discard ? true : false;
    },
    onClose: () => { offChanged(); dropPicture(); },
    embed,
  });
  // Sent when this device watches the folder (the workbench is open too); else Reload, or coming back to the tab.
  const offChanged = conn.on('fs.changed', (p) => {
    if (!picture || !p || windowId !== `ws:${p.ws}`) return;
    if (!Array.isArray(p.changes) || p.changes.some((c) => c && samePath(c.path, path))) picture.changed();
  });

  applyPrefs();
  symRow.hidden = true;
  if (embedded) symRow.remove(); // a physical keyboard has every symbol

  /* ------------------------------------------------------------- events */

  ta.addEventListener('input', onEdit);
  ta.addEventListener('scroll', () => { gutter.scrollTop = ta.scrollTop; }, { passive: true });
  for (const ev of ['keyup', 'click', 'select', 'focus']) ta.addEventListener(ev, scheduleStatus);
  ta.addEventListener('focus', () => { if (!readOnly) symRow.hidden = false; });
  ta.addEventListener('blur', () => { setTimeout(() => { if (document.activeElement !== ta) symRow.hidden = true; }, 150); });
  ta.addEventListener('keydown', (e) => {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 's') { e.preventDefault(); save(); return; }
    if (e.key === 'Tab' && !e.ctrlKey && !e.altKey && !e.metaKey && !readOnly) { e.preventDefault(); insertText(indentUnit); }
  });

  /* -------------------------------------------------------------- data */

  const isSvg = () => { const t = imageTypeOf(path); return !!t && t.kind === 'svg'; };
  const canBePicture = () => folder && !oldPc && !!imageTypeOf(path);

  let loadSeq = 0; // an answer that comes after another load (or the picture) started is dropped

  /** Show the file as a picture. */
  function showPicture() {
    dropPicture();
    doc = { binary: true, size: 0 }; // no text: nothing to save, no line, no copy
    readOnly = true;
    saveBtn.disabled = true;
    setChildren(bannerSlot);
    onEdit();
    imageView = createImageView();
    picture = createPicture({
      call: (m, p) => conn.vsc(windowId, m, p, { timeout: 60000 }), path,
      onChange: (pic) => {
        if (view.closed) return;
        if (pic.state === 'old') { oldPc = true; load(); return; }
        doc.size = pic.size;
        imageView.update();
        renderStatus();
      },
    });
    setChildren(body, imageView.el);
    imageView.show([{ picture }], { actions: isSvg() ? [{ label: 'Open as Text', run: openAsText }] : [] });
    picture.load();
  }
  function dropPicture() {
    if (picture) picture.release();
    if (imageView) imageView.dispose();
    picture = null;
    imageView = null;
  }
  function openAsText() {
    asText = true;
    return load();
  }
  function openAsPicture() {
    if (isDirty()) { toast('Save first: the picture is drawn from the saved file.', { type: 'warn' }); return; }
    asText = false;
    line = undefined;
    load();
  }

  async function load() {
    const my = ++loadSeq;
    if (canBePicture() && !(isSvg() && (asText || line))) { showPicture(); return; }
    dropPicture();
    setChildren(body, spinner('Opening file…'));
    setChildren(bannerSlot);
    try {
      const r = await conn.vsc(windowId, 'fs.read', { path });
      if (view.closed || my !== loadSeq) return;
      doc = r || {};
      if (doc.path && doc.path !== path) {
        path = doc.path; nameEl.textContent = basename(path); subEl.textContent = shortPath(dirname(path), 36); subEl.title = dirname(path);
        if (onTitle) onTitle(basename(path), path);
      }
      if (doc.binary) {
        setChildren(body, emptyState({
          iconName: 'file', title: 'Binary file',
          text: folder ? `${fmtBytes(doc.size)} — it can’t be shown as text.${oldPc && imageTypeOf(path) ? ' Update TermPocket on the PC to see pictures here.' : ''}` : `${fmtBytes(doc.size)} — it can’t be shown as text. Open it on the PC instead.`,
          action: folder ? null : btn('Open on PC', { small: true, iconName: 'external', onClick: () => openOnPc() }),
        }));
        readOnly = true;
        saveBtn.disabled = true;
        renderStatus();
        return;
      }
      const raw = String(doc.content ?? '');
      eol = /\r\n/.test(raw) ? '\r\n' : '\n';
      original = raw.replace(/\r\n?/g, '\n');
      indentUnit = /^\t/m.test(original) && !/^ {2,}\S/m.test(original) ? '\t' : (/^ {4}\S/m.test(original) && !/^ {2}\S/m.test(original) ? '    ' : '  ');
      // A legacy code page (not UTF-8) is shown, but saving would re-encode it: VS Code on the PC edits it.
      // Above 64 MiB the PC sends no hash (hash: null): such a file is a read-only placeholder.
      readOnly = !!doc.truncated || doc.encoding === 'windows-1252' || doc.hash === null;
      ta.value = original;
      ta.readOnly = readOnly;
      saveBtn.disabled = readOnly;
      setChildren(body, editorEl);
      updateGutter(true);
      renderBanners();
      onEdit();
      renderStatus(); // at once (not on the next frame): EOL / language are known now
      if (line) requestAnimationFrame(() => goToLine(line, column));
    } catch (err) {
      if (view.closed || my !== loadSeq) return;
      setChildren(body, emptyState({
        iconName: 'alert', title: 'Couldn’t open file', text: err.message, tone: 'err',
        action: btn('Retry', { small: true, onClick: load }),
      }));
    }
  }

  function renderBanners() {
    const nodes = [];
    if (doc && doc.truncated) {
      nodes.push(banner(doc.content
        ? `File is larger than 2 MB — showing the first part read-only (${fmtBytes(doc.size)}).`
        : `File is too large to preview here (${fmtBytes(doc.size)}). Open it on the PC instead.`, { tone: 'warn' }));
    }
    if (doc && doc.encoding === 'windows-1252') {
      nodes.push(banner(folder
        ? 'This file uses a legacy encoding (Windows-1252) and is read-only here.'
        : 'This file is not UTF-8 (legacy Windows code page) — shown read-only so its characters are not damaged. Edit it on the PC.', { tone: 'warn' }));
    }
    if (doc && doc.isDirty) nodes.push(banner('This file has unsaved changes in VS Code — you’re seeing the editor’s current text. Saving here saves it on the PC.', { tone: 'info' }));
    setChildren(bannerSlot, nodes);
  }

  async function save() {
    if (readOnly || saving || !doc) return;
    if (!conn.online) { toast('Not connected to the PC', { type: 'warn' }); return; }
    saving = true;
    saveBtn.classList.add('busy');
    const value = ta.value;
    const content = eol === '\r\n' ? value.replace(/\n/g, '\r\n') : value;
    try {
      if (typeof doc.hash === 'string') {
        await saveWithHash(value, content);
        return;
      }
      // fs.write replaces the whole file: make sure nobody changed it on the PC (VS Code, another tool)
      // since we loaded it — a long-lived desktop tab would otherwise silently overwrite those changes.
      const fresh = await conn.vsc(windowId, 'fs.read', { path });
      if (fresh && !fresh.binary && !fresh.truncated && norm(fresh.content) !== original) {
        const overwrite = await confirmDialog({
          title: 'File changed on the PC',
          message: `${basename(path)} was changed on the PC since you opened it here. Overwrite those changes with yours?`,
          confirmText: 'Overwrite', cancelText: 'Cancel', danger: true, iconName: 'alert',
        });
        if (!overwrite) return;
      }
      if (view.closed) return;
      await conn.vsc(windowId, 'fs.write', { path, content });
      original = value;
      if (doc.isDirty) { doc.isDirty = false; renderBanners(); }
      onEdit();
      toast(`Saved ${basename(path)}`, { type: 'ok', timeout: 1500 });
    } catch (err) {
      toastError(err, 'Save failed');
    } finally {
      saving = false;
      saveBtn.classList.remove('busy');
    }
  }

  /**
   * Safe save (the PC checks baseHash): E_CONFLICT → the "changed on the PC" prompt with Overwrite
   * (sent again against the file's current hash) or Reload (drop these edits).
   */
  async function saveWithHash(value, content) {
    let baseHash = doc.hash;
    for (let attempt = 0; attempt < 3; attempt++) {
      const params = { path, content };
      if (baseHash !== undefined) params.baseHash = baseHash;
      let r;
      try {
        r = await conn.vsc(windowId, 'fs.write', params);
      } catch (err) {
        if (!err || err.code !== 'E_CONFLICT' || view.closed) throw err;
        const data = err.data && typeof err.data === 'object' ? err.data : {};
        const gone = !data.exists; // deleted (or moved away) on the PC
        const choice = await choose({
          title: 'File changed on the PC',
          message: gone
            ? `${basename(path)} was deleted on the PC since you opened it here.`
            : `${basename(path)} was changed on the PC since you opened it here.`,
          actions: [
            { value: 'overwrite', label: gone ? 'Save my version again' : 'Overwrite with my version', iconName: 'save', danger: !gone },
            { value: 'reload', label: 'Reload from PC', sub: 'Your edits here are discarded', iconName: 'refresh' },
          ],
        });
        if (choice === 'reload') { load(); return; }
        if (choice !== 'overwrite' || view.closed) return;
        // Overwrite exactly the version that is there now (null: create it again); a file whose hash
        // the PC does not compute (very large) is overwritten without a check.
        if (gone) baseHash = null;
        else if (typeof data.hash === 'string') baseHash = data.hash;
        else baseHash = undefined;
        continue;
      }
      if (view.closed) return;
      if (r && typeof r === 'object') {
        if (typeof r.hash === 'string') doc.hash = r.hash;
        if (r.mtime != null) doc.mtime = r.mtime;
        if (r.size != null) doc.size = r.size;
      }
      original = value;
      onEdit();
      toast(`Saved ${basename(path)}`, { type: 'ok', timeout: 1500 });
      return;
    }
    throw new Error(`${basename(path)} keeps changing on the PC: try again in a moment.`);
  }

  /** A bottom sheet with choices → the chosen value, or null when dismissed. */
  function choose({ title, message, actions }) {
    return new Promise((resolve) => {
      let picking = false;
      let settled = false;
      const finish = (v) => { if (!settled) { settled = true; resolve(v); } };
      sheet({
        title, subtitle: message, cls: 'action-sheet',
        onClose: () => { if (!picking) finish(null); },
        content: (api) => h('div', { class: 'action-list' },
          actions.map((a) => h('button', {
            type: 'button', class: ['action-item', a.danger && 'danger'],
            onClick: () => { picking = true; api.close().then(() => finish(a.value)); },
          },
          a.iconName ? icon(a.iconName, { size: 20 }) : h('span', { class: 'ico-spacer' }),
          h('span', { class: 'action-labels' }, h('span', { class: 'action-label' }, a.label),
            a.sub ? h('span', { class: 'action-sub' }, a.sub) : null))),
          h('button', {
            type: 'button', class: 'action-item',
            onClick: () => { picking = true; api.close().then(() => finish(null)); },
          }, icon('x', { size: 20 }), h('span', { class: 'action-labels' }, h('span', { class: 'action-label' }, 'Cancel')))),
      });
    });
  }

  /** Re-read the file when this editor has no unsaved edits (a desktop tab coming back to the front). */
  let refreshing = false;
  async function refreshIfClean() {
    if (!doc || doc.binary || saving || refreshing || isDirty() || view.closed || !conn.online) return;
    refreshing = true;
    try {
      const r = await conn.vsc(windowId, 'fs.read', { path });
      if (!r || view.closed || isDirty() || saving || r.binary || r.truncated !== doc.truncated) return;
      // Same text: keep the editor as it is, but remember the file's current hash (a rewrite with
      // identical text, or a BOM change, must not cause a false conflict on the next save).
      if (r.hash !== undefined) { doc.hash = r.hash; doc.mtime = r.mtime; }
      // Line endings changed on the PC (the text compares equal below): save with the new ones.
      if (typeof r.content === 'string') eol = /\r\n/.test(r.content) ? '\r\n' : '\n';
      if (norm(r.content) === original && !!r.isDirty === !!doc.isDirty) return;
      const { selectionStart, selectionEnd, scrollTop } = ta;
      doc = r;
      original = norm(r.content);
      ta.value = original;
      ta.setSelectionRange(Math.min(selectionStart, original.length), Math.min(selectionEnd, original.length));
      ta.scrollTop = scrollTop;
      updateGutter(true);
      renderBanners();
      onEdit();
    } catch { /* keep what we have */ } finally {
      refreshing = false;
    }
  }

  async function reload() {
    if (isDirty()) {
      const ok = await confirmDialog({ title: 'Reload from PC?', message: 'Your unsaved edits on this phone will be lost.', confirmText: 'Reload', danger: true });
      if (!ok) return;
    }
    load();
  }

  async function openOnPc() {
    const pos = cursorPos();
    try {
      await conn.vsc(windowId, 'editor.open', { path, line: pos.line, column: pos.col, preview: false });
      toast(`Opened in ${vs.label(windowId)}`, { type: 'ok', timeout: 1600 });
    } catch (err) { toastError(err, 'Open on PC failed'); }
  }

  /* ------------------------------------------------------------ editing */

  function isDirty() {
    return !!doc && !doc.binary && !readOnly && ta.value !== original;
  }

  function onEdit() {
    const dirty = isDirty();
    if (dirty !== lastDirty) { lastDirty = dirty; if (onDirty) onDirty(dirty); }
    dirtyDot.hidden = !dirty;
    saveBtn.classList.toggle('attention', dirty);
    updateGutter(false);
    scheduleStatus();
  }

  function updateGutter(force) {
    if (wrap) return;
    let n = 1;
    const v = ta.value;
    for (let i = v.indexOf('\n'); i !== -1; i = v.indexOf('\n', i + 1)) n++;
    if (!force && n === lineCount) return;
    lineCount = n;
    const parts = new Array(n);
    for (let i = 0; i < n; i++) parts[i] = i + 1;
    gutter.textContent = parts.join('\n') + '\n';
    gutter.style.minWidth = `${String(n).length + 1.5}ch`;
    gutter.scrollTop = ta.scrollTop;
  }

  function insertText(s) {
    if (readOnly) return;
    ta.focus();
    // execCommand keeps the native undo stack; fall back to setRangeText.
    let ok = false;
    try { ok = document.execCommand('insertText', false, s); } catch { ok = false; }
    if (!ok) {
      ta.setRangeText(s, ta.selectionStart, ta.selectionEnd, 'end');
      onEdit();
    }
  }

  function cursorPos() {
    const pos = ta.selectionStart || 0;
    const before = ta.value.slice(0, pos);
    const lineNo = before.split('\n').length;
    const col = pos - before.lastIndexOf('\n');
    return { line: lineNo, col };
  }

  function goToLine(ln, col = 1) {
    const v = ta.value;
    let offset = 0;
    for (let i = 1; i < ln; i++) {
      const nx = v.indexOf('\n', offset);
      if (nx === -1) break;
      offset = nx + 1;
    }
    const lineEnd = v.indexOf('\n', offset);
    const target = Math.min(offset + Math.max(0, (col || 1) - 1), lineEnd === -1 ? v.length : lineEnd);
    try { ta.setSelectionRange(target, target); } catch { /* ignore */ }
    const lh = parseFloat(getComputedStyle(ta).lineHeight) || fontSize * 1.5;
    ta.scrollTop = Math.max(0, (ln - 1) * lh - ta.clientHeight / 3);
    gutter.scrollTop = ta.scrollTop;
    flashLine(ln, lh);
    scheduleStatus();
  }

  function flashLine(ln, lh) {
    const mark = h('div', { class: 'line-flash' });
    mark.style.top = `${(ln - 1) * lh - ta.scrollTop + parseFloat(getComputedStyle(ta).paddingTop || '0')}px`;
    mark.style.height = `${lh}px`;
    editorEl.append(mark);
    setTimeout(() => mark.remove(), 1400);
  }

  let statusRaf = 0;
  function scheduleStatus() {
    if (statusRaf) return;
    statusRaf = requestAnimationFrame(() => { statusRaf = 0; renderStatus(); });
  }

  function renderStatus() {
    if (!doc) { status.textContent = ''; return; }
    if (picture) { status.textContent = picture.pic ? pictureInfo(picture.pic) : ''; return; }
    const parts = [];
    if (!doc.binary) {
      const p = cursorPos();
      parts.push(`Ln ${p.line}, Col ${p.col}`);
    }
    if (doc.languageId) parts.push(doc.languageId);
    parts.push(fmtBytes(doc.size));
    if (!doc.binary) parts.push(eol === '\r\n' ? 'CRLF' : 'LF');
    if (readOnly) parts.push('read-only');
    setChildren(status, h('span', null, parts.join('  ·  ')), isDirty() ? h('span', { class: 'status-dirty' }, '● modified') : null);
  }

  function applyPrefs() {
    ta.style.fontSize = `${fontSize}px`;
    gutter.style.fontSize = `${fontSize}px`;
    ta.wrap = wrap ? 'soft' : 'off';
    editorEl.classList.toggle('wrapped', wrap);
    gutter.hidden = wrap;
    if (!wrap) updateGutter(true);
  }

  function showMenu() {
    actionSheet({
      title: basename(path),
      subtitle: path,
      actions: [
        picture ? null : { label: 'Save', iconName: 'save', disabled: readOnly, onSelect: save },
        picture && isSvg() ? { label: 'Open as Text', iconName: 'file', onSelect: openAsText } : null,
        !picture && canBePicture() ? { label: 'Open as Picture', iconName: 'eye', onSelect: openAsPicture } : null,
        folder ? null : { label: 'Open on PC at cursor', iconName: 'external', onSelect: openOnPc },
        picture ? null : { label: 'Go to line…', iconName: 'hash', disabled: !doc || doc.binary, onSelect: async () => {
          const v = await promptDialog({ title: 'Go to line', inputMode: 'numeric', placeholder: `1 – ${lineCount || 1}`, confirmText: 'Go',
            validate: (s) => (/^\d+$/.test(s.trim()) ? null : 'Enter a line number') });
          if (v != null) goToLine(parseInt(v, 10));
        } },
        picture ? null : { label: wrap ? 'Disable word wrap' : 'Enable word wrap', iconName: 'wrap', onSelect: () => { wrap = !wrap; store.set(WRAP_KEY, wrap); applyPrefs(); } },
        picture ? null : { label: 'Larger text', iconName: 'plus', onSelect: () => { fontSize = clamp(fontSize + 1, 9, 24); store.set(FONT_KEY, fontSize); applyPrefs(); } },
        picture ? null : { label: 'Smaller text', iconName: 'minus', onSelect: () => { fontSize = clamp(fontSize - 1, 9, 24); store.set(FONT_KEY, fontSize); applyPrefs(); } },
        { label: 'Reload from PC', iconName: 'refresh', onSelect: reload },
        { label: 'Copy path', iconName: 'copy', onSelect: async () => { toast((await copyText(path)) ? 'Path copied' : 'Copy failed'); } },
        picture ? null : { label: 'Copy contents', iconName: 'clipboard', disabled: !doc || doc.binary, onSelect: async () => { toast((await copyText(ta.value)) ? 'Contents copied' : 'Copy failed'); } },
        folder ? null : { label: 'Close in VS Code', iconName: 'x', onSelect: async () => {
          try { await conn.vsc(windowId, 'editor.close', { path }); toast('Closed in VS Code'); } catch (err) { toastError(err); }
        } },
      ],
    });
  }

  const api = {
    /** Deck tab brought to the front: pick up changes made on the PC meanwhile (if no local edits). */
    onActivate: () => { if (picture) picture.changed(); else refreshIfClean(); },
    close: () => view.close(),
    back: () => (view.embedded ? view.back() : (view.back(), true)),
    focus: () => { if (imageView) imageView.focus(); else if (!view.closed && doc && !doc.binary && document.activeElement !== ta) ta.focus({ preventScroll: true }); },
    /** Jump to a position (opening a problem / tab of a file that is already open). */
    goTo: (ln, col) => {
      if (picture && ln && isSvg()) { line = ln; column = col; openAsText(); return; }
      if (doc && !doc.binary && ln) goToLine(ln, col);
    },
    get dirty() { return isDirty(); },
    get closed() { return view.closed; },
  };
  liveEditors.add(api);
  load(); // last: a picture is shown at once, with everything declared above
  return api;
}
