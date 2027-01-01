// Status bar items (builder C), laid out like VS Code's (the shell sorts each side by `order`,
// ascending left → right):
//   left:  [remote "TermPocket"] [branch*] [sync ↓↑] [Upload/Get ↑↓] [errors / warnings]
//   right: [Ln, Col (n selected)] [Spaces: n] [UTF-8] [CRLF] [language mode] [bell]
//          a picture: [1200 × 800] [1.2 MB] [PNG] [bell]
// Texts use VS Code's "$(icon) text" syntax (rendered by the shell). Data: the shared problems and
// git models, wb.editors.active() (+ onActiveChange / onCursorChange) and the connection state.
// Remote strings (branch and folder names) are escaped so they never go through the icon syntax.
// Upload/Get (M4 §12.5, desktop app only): "$(cloud) ↑2 ↓3" from the sync model (sync.js, loaded
// through loadSyncLib so the PWA never imports it); hidden without the feature or the sync key.
// A source with its own `remote` item (the server copy, source-server.js: {text, tooltip, menu()})
// fills the remote item and its menu; its event 'remote.changed' says when to read them again.

import { ensureCss, useShell, languageName, registerCommand, once, appOn, loadSyncLib } from './c-common.js';
import { gitModel } from './scm.js';
import { fmtBytes } from '../ui.js';

/** Text from the PC with "$(" broken up, so the shell's "$(icon)" label parser shows it as is. */
const plain = (s) => String(s ?? '').replace(/\$\(/g, '$\u200b(');

const ENC_NAMES = { utf8: 'UTF-8', utf8bom: 'UTF-8 with BOM', 'windows-1252': 'Windows 1252', utf16le: 'UTF-16 LE', utf16be: 'UTF-16 BE' };

export function register(wb) {
  return once(wb, 'statusbar', () => registerImpl(wb));
}

function registerImpl(wb) {
  ensureCss();
  useShell(wb);
  const conn = wb.app.conn;
  const git = gitModel(wb);
  const items = {};
  const add = (spec) => {
    try { return wb.status.add(spec); } catch (err) { console.warn('[wb] status.add', spec.id, err); return { set() {}, remove() {} }; }
  };
  const run = (id) => { try { return wb.commands.run(id); } catch { return undefined; } };
  /** A VS Code window (source-vscode.js), not the PC's own file services. */
  const vsc = () => typeof wb.can !== 'function' || wb.can('vscode');
  const machine = () => {
    try { if (wb.source && typeof wb.source.hostName === 'function' && wb.source.hostName()) return String(wb.source.hostName()); } catch { /* ignore */ }
    try { if (wb.app && typeof wb.app.machineName === 'function') return wb.app.machineName() || 'the PC'; } catch { /* ignore */ }
    return (conn.info && conn.info.hostname) || 'the PC';
  };

  /* ---------------------------------------------------------- left */

  items.remote = add({
    id: 'status.host', side: 'left', order: 0, kind: 'remote',
    text: '$(remote) TermPocket', tooltip: 'TermPocket', onClick: () => remoteMenu(),
  });
  items.branch = add({ id: 'status.scm.branch', side: 'left', order: 10, text: '', tooltip: '', onClick: () => run('workbench.view.scm') });
  items.sync = add({ id: 'status.scm.sync', side: 'left', order: 11, text: '', tooltip: '', onClick: () => run('workbench.view.scm') });
  items.tpSync = add({
    id: 'status.tp.sync', side: 'left', order: 12, text: '', tooltip: '',
    onClick: () => {
      run('workbench.view.scm');
      try { if (wb.commands && typeof wb.commands.has === 'function' && wb.commands.has('termpocket.scm.revealStream')) run('termpocket.scm.revealStream'); } catch { /* ignore */ }
    },
  });

  /* ---------------------------------------------------------- right */

  items.disk = add({
    id: 'status.editor.diskChanged', side: 'right', order: 5, text: '', tooltip: '',
    onClick: () => {
      const a = safeActive();
      if (a && a.path && wb.editors && typeof wb.editors.open === 'function') {
        Promise.resolve(wb.editors.open(a.path, { diffWith: 'disk', preview: false })).catch(() => {});
      }
    },
  });
  items.position = add({
    id: 'status.editor.selection', side: 'right', order: 10, text: '', tooltip: 'Go to Line/Column',
    onClick: () => { const a = safeActive(); if (a && a.picture) return; try { wb.quickInput(':'); } catch { /* ignore */ } },
  });
  items.indent = add({ id: 'status.editor.indentation', side: 'right', order: 20, text: '', tooltip: 'Select Indentation' });
  items.encoding = add({ id: 'status.editor.encoding', side: 'right', order: 30, text: '', tooltip: 'Select Encoding' });
  items.eol = add({ id: 'status.editor.eol', side: 'right', order: 40, text: '', tooltip: 'Select End of Line Sequence' });
  items.language = add({ id: 'status.editor.mode', side: 'right', order: 50, text: '', tooltip: 'Select Language Mode' });
  items.bell = add({
    id: 'status.notifications', side: 'right', order: 100, text: '$(bell)', tooltip: 'No Notifications',
    onClick: () => { try { if (typeof wb.notify === 'function') wb.notify('No new notifications', { severity: 'info', timeout: 2500 }); } catch { /* ignore */ } },
  });

  /* ---------------------------------------------------------- updates */

  /** The source's own remote item (the server copy: source-server.js), or null. */
  function sourceRemote() {
    const r = wb.source && wb.source.remote;
    return r && typeof r === 'object' ? r : null;
  }

  function renderRemote() {
    const own = sourceRemote();
    if (own) {
      let text = '';
      let tooltip = '';
      try { text = String(own.text || ''); tooltip = String(own.tooltip || ''); } catch { /* keep empty */ }
      items.remote.set({ text: text || '$(remote) TermPocket', tooltip: tooltip || 'TermPocket' });
      return;
    }
    const online = conn.online;
    const host = (conn.info && conn.info.hostname) || 'the PC';
    let win = '';
    try {
      const w = wb.app.vs && wb.windowId ? wb.app.vs.get(wb.windowId) : null;
      win = w ? wb.app.vs.label(w) : '';
    } catch { /* ignore */ }
    let where = win ? `\nVS Code window: ${win}` : '\nNo VS Code window selected';
    if (!vsc()) {
      const ws = wb.workspace || {};
      const name = ws.name || (Array.isArray(ws.folders) && ws.folders[0] && ws.folders[0].name) || '';
      where = name ? `\nFolder: ${name}` : '';
    }
    items.remote.set({
      text: online ? '$(remote) TermPocket' : '$(sync~spin) TermPocket',
      tooltip: online ? `TermPocket — connected to ${host}${where}` : 'TermPocket — reconnecting to the PC…',
    });
  }

  function safeActive() {
    try { return wb.editors && typeof wb.editors.active === 'function' ? wb.editors.active() : null; } catch { return null; }
  }

  function renderGit() {
    const a = safeActive();
    const r = a && a.path ? git.repoFor(a.path) : git.repos[0];
    if (!r || !(git.status && git.status.available) || (typeof r.error === 'string' && r.error)) {
      items.branch.set({ text: '', tooltip: '' });
      items.sync.set({ text: '', tooltip: '' });
      return;
    }
    const name = plain(r.branch || (r.commit ? r.commit.slice(0, 8) : ''));
    const changes = Array.isArray(r.changes) ? r.changes : [];
    const dirty = changes.some((c) => !c.staged) ? '*' : changes.some((c) => c.staged) ? '+' : '';
    const repoName = splitName(r.root);
    items.branch.set({
      text: `$(${r.detached ? 'git-commit' : 'git-branch'}) ${name}${dirty}`,
      tooltip: `${repoName} (Git) - ${name}${dirty ? ', Uncommitted changes' : ''}`,
    });
    if (r.upstream) {
      const behind = r.behind || 0;
      const ahead = r.ahead || 0;
      items.sync.set({
        text: behind || ahead ? `$(sync) ${Number(behind) || 0}$(arrow-down) ${Number(ahead) || 0}$(arrow-up)` : '$(sync)',
        tooltip: behind || ahead
          ? `${repoName} (Git) - Synchronize Changes: ${behind} incoming, ${ahead} outgoing (${r.upstream})`
          : `${repoName} (Git) - In sync with ${r.upstream}`,
      });
    } else if (vsc()) {
      items.sync.set({ text: name ? '$(cloud-upload)' : '', tooltip: name ? `${repoName} (Git) - Publish Branch (do it in VS Code on the PC)` : '' });
    } else {
      items.sync.set({ text: '', tooltip: '' }); // publishing is not offered without VS Code
    }
  }

  /* Upload/Get: "$(cloud) ↑2 ↓3", busy "$(sync~spin) Uploading 2…", warning when the server is out of reach. */
  let syncLib = null;
  let syncState = null;
  function renderSync() {
    const lib = syncLib;
    const st = syncState && syncState.status;
    if (!lib || !lib.syncOn(wb) || !st || !st.key || st.key.state !== 'set') {
      items.tpSync.set({ text: '', tooltip: '', kind: null });
      return;
    }
    const { up, down } = lib.counts(st);
    const names = [];
    for (const r of Array.isArray(st.repos) ? st.repos : []) {
      for (const s of Array.isArray(r.streams) ? r.streams : []) {
        const name = s && s.machine && typeof s.machine.name === 'string' ? s.machine.name : '';
        if (name && Number(s.down) > 0 && !names.includes(name)) names.push(name);
      }
    }
    const parts = [];
    if (up) parts.push(`${up} changed file${up === 1 ? '' : 's'} not uploaded`);
    if (down) parts.push(`${down} file${down === 1 ? '' : 's'} to Get${names.length ? ` from ${names.join(', ')}` : ''}`);
    const server = st.server || {};
    const warn = server.state === 'unreachable' || server.state === 'full';
    const serverLine = lib.serverText(server);
    const busy = syncState.busy;
    const text = busy
      ? `$(sync~spin) ${plain(busy.label)}`
      : `$(cloud)${up || down ? ` ↑${up} ↓${down}` : ''}`;
    const head = parts.length ? `TermPocket Upload/Get — ${parts.join(' · ')}.` : 'TermPocket Upload/Get — Everything is uploaded.';
    items.tpSync.set({
      text,
      tooltip: plain(`${head}${serverLine ? `\n${serverLine}` : ''}${typeof server.warning === 'string' && server.warning ? `\n${server.warning}` : ''}\nClick for Source Control.`),
      kind: warn ? 'warning' : null,
    });
  }
  loadSyncLib(wb).then((lib) => {
    if (!lib) return;
    syncLib = lib;
    syncState = lib.syncModel(wb);
    syncState.on(renderSync);
    appOn(wb, conn, 'features.changed', renderSync);
    renderSync();
  }).catch((err) => console.warn('[wb] Upload/Get status item', err));

  function renderEditor(a = safeActive()) {
    if (!a || !a.path) {
      for (const k of ['disk', 'position', 'indent', 'encoding', 'eol', 'language']) items[k].set({ text: '' });
      return;
    }
    if (a.picture) {
      const pic = a.picture; // {} while it loads, and for two pictures (the viewer shows their sizes)
      for (const k of ['disk', 'indent', 'eol']) items[k].set({ text: '' });
      items.position.set({ text: pic.width ? `${pic.width} × ${pic.height}` : '', tooltip: 'Size in pixels' });
      items.encoding.set({ text: pic.width ? fmtBytes(pic.size) : '', tooltip: 'File size' });
      items.language.set({ text: pic.type || '', tooltip: 'Picture type' });
      return;
    }
    items.disk.set(a.diskChanged
      ? { text: '$(warning) Changed on disk', tooltip: `This file was changed on ${machine()} since you opened it. Click to compare; saving asks before overwriting.`, kind: 'warning' }
      : { text: '', tooltip: '', kind: null });
    const sel = Number(a.selectionLength || 0);
    const cursors = Number(a.cursorCount || a.selections || 0);
    items.position.set({
      tooltip: 'Go to Line/Column',
      text: cursors > 1 ? `${cursors} selections${sel ? ` (${sel} characters selected)` : ''}` : `Ln ${a.line || 1}, Col ${a.column || 1}${sel ? ` (${sel} selected)` : ''}`,
    });
    items.indent.set({ text: a.tabSize ? (a.insertSpaces === false ? `Tab Size: ${a.tabSize}` : `Spaces: ${a.tabSize}`) : '' });
    const enc = a.encoding ? ENC_NAMES[a.encoding] || String(a.encoding).toUpperCase() : 'UTF-8';
    items.encoding.set({ text: enc, tooltip: 'Select Encoding' });
    const eol = a.eol === 'CRLF' || a.eol === '\r\n' ? 'CRLF' : a.eol === 'LF' || a.eol === '\n' ? 'LF' : '';
    items.eol.set({ text: eol });
    const lang = a.languageName || languageName(a.languageId);
    items.language.set({
      text: lang || '',
      tooltip: lang ? `Select Language Mode${a.languageId ? ` (${a.languageId})` : ''}` : 'Select Language Mode',
    });
  }

  function remoteMenu() {
    const own = sourceRemote();
    if (own && typeof own.menu === 'function') {
      let list = [];
      try { list = own.menu() || []; } catch { list = []; }
      const opts = [...list.filter((x) => x && typeof x.run === 'function'), { label: 'Show All Commands', description: 'Ctrl+Shift+P', run: () => wb.quickInput('>') }];
      Promise.resolve(wb.quickInput({ items: opts, placeholder: 'Server copy' })).then((it) => {
        if (it && typeof it.run === 'function') it.run();
      }).catch(() => {});
      return;
    }
    const host = (conn.info && conn.info.hostname) || 'the PC';
    const opts = [
      { label: conn.online ? `Reconnect to ${host}` : 'Reconnect Now', description: conn.online ? 'TermPocket' : 'the connection is down', run: () => conn.reconnectNow() },
      vsc() && { label: 'Switch VS Code Window...', run: () => run('workbench.action.switchWindow') },
      { label: 'Show All Commands', description: 'Ctrl+Shift+P', run: () => wb.quickInput('>') },
    ].filter(Boolean);
    Promise.resolve(wb.quickInput({ items: opts, placeholder: 'Select an option to open a Remote Window' })).then((it) => {
      if (it && typeof it.run === 'function') it.run();
    }).catch(() => {});
  }

  git.on(renderGit);
  appOn(wb, conn, 'status', renderRemote);
  appOn(wb, conn, 'ready', renderRemote);
  try { if (wb.app.vs) appOn(wb, wb.app.vs, 'windows', renderRemote); } catch { /* ignore */ }
  try { wb.onWindowChange(() => { renderRemote(); renderGit(); renderEditor(); }); } catch { /* ignore */ }
  try { if (typeof wb.onWorkspaceChange === 'function') wb.onWorkspaceChange(() => renderRemote()); } catch { /* ignore */ }
  // A source with its own remote item (the server copy) says when it changed.
  try { if (sourceRemote()) wb.onVsc('remote.changed', () => renderRemote()); } catch { /* ignore */ }
  const ed = wb.editors || {};
  try { if (typeof ed.onActiveChange === 'function') ed.onActiveChange((a) => { renderEditor(a && typeof a === 'object' ? a : undefined); renderGit(); }); } catch { /* ignore */ }
  try { if (typeof ed.onCursorChange === 'function') ed.onCursorChange(() => renderEditor()); } catch { /* ignore */ }

  renderRemote();
  renderGit();
  renderEditor();

  registerCommand(wb, 'workbench.action.focusStatusBar', 'Focus Status Bar', () => {
    const el = document.querySelector('.wb-statusbar .wb-status-item:not([hidden])');
    if (el) el.focus();
  }, { category: 'View' });
  return { items };
}

function splitName(p) {
  const s = String(p || '').replace(/[\\/]+$/, '');
  const i = Math.max(s.lastIndexOf('\\'), s.lastIndexOf('/'));
  return i < 0 ? s : s.slice(i + 1);
}
