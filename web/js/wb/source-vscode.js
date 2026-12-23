// Workbench source "a VS Code window on the PC" (moved out of shell.js; see source.js for the
// interface). Every call is relayed to the chosen window through vsc.call (PROTOCOL §4.2 / §5.2);
// the window list is the shared one of vsstate.js. Used by the PWA's desktop Code tab and by the
// desktop app's "Open through a VS Code window".

import { CAPS } from './source.js';
import { pathKey } from './base.js';

export function createVscodeSource(host) {
  const { conn, vs, S, W, notify, quickPick } = host;

  /* ------------------------------------------------------------------------------ state */
  let windowId = null;
  let workspace = { name: '', folders: [] };

  /* ---------------------------------------------------------------- windows + workspace */
  function windowKeyOf(w) {
    if (!w) return '';
    return String((w.folders && w.folders[0]) || w.name || w.windowId || '').toLowerCase();
  }

  function pickWindow(wins) {
    if (!wins.length) return null;
    const cur = windowId && wins.find((w) => w.windowId === windowId);
    if (cur) return cur;
    const prefKey = S('windowKey', '');
    return wins.find((w) => windowKeyOf(w) === prefKey) || wins.find((w) => w.focused) || wins[0];
  }

  function setWindow(id) {
    if (id === windowId) { host.renderTitle(); return; }
    windowId = id;
    const w = id ? vs.get(id) : null;
    if (w) W('windowKey', windowKeyOf(w));
    workspace = w ? { name: w.name || '', folders: (w.folders || []).map((p) => ({ name: p.split(/[\\/]/).filter(Boolean).pop() || p, path: p })) } : { name: '', folders: [] };
    host.renderTitle();
    host.emitWindow(windowId);
    host.emitWorkspace();
    loadWorkspaceInfo();
  }

  let wsSeq = 0;
  async function loadWorkspaceInfo() {
    if (!windowId || !conn.online) return;
    const my = ++wsSeq;
    const wid = windowId;
    try {
      const info = await conn.vsc(wid, 'workspace.info', {});
      if (my !== wsSeq || wid !== windowId || !info) return;
      const folders = Array.isArray(info.folders) ? info.folders.map((f) => ({ name: f.name || f.path, path: f.path })) : [];
      const changed = JSON.stringify(folders) !== JSON.stringify(workspace.folders) || info.name !== workspace.name;
      workspace = { name: info.name || workspace.name, folders, activeFile: info.activeFile || null };
      if (changed) host.emitWorkspace();
      host.renderTitle();
    } catch (err) {
      console.warn('[wb] workspace.info failed', err && err.message);
    }
  }

  async function switchWindow() {
    const wins = vs.windows;
    if (!wins.length) { notify('No VS Code window is connected. Open VS Code with the TermPocket extension on the PC.', { severity: 'info' }); vs.refresh(); return; }
    const it = await quickPick(wins.map((w) => ({
      label: vs.label(w),
      description: w.windowId === windowId ? 'current window' : (w.focused ? 'focused on the PC' : ''),
      detail: (w.folders || []).join('  ·  ') || `VS Code ${w.vscodeVersion || ''}`,
      icon: w.windowId === windowId ? 'check' : 'window',
      value: w.windowId,
    })), { placeholder: 'Select a VS Code window to switch to' });
    if (it) setWindow(it.value);
  }

  function syncFoldersFromWindow(w) {
    const f = (w.folders || []).map((p) => pathKey(p)).join('|');
    const cur = workspace.folders.map((x) => pathKey(x.path)).join('|');
    if (f !== cur) loadWorkspaceInfo();
  }

  const offs = [];
  offs.push(vs.on('windows', (wins) => {
    const w = pickWindow(wins);
    if ((w && w.windowId) !== windowId) setWindow(w ? w.windowId : null);
    else { host.renderTitle(); if (w) syncFoldersFromWindow(w); }
  }));
  offs.push(conn.on('ready', () => { host.renderTitle(); if (windowId) loadWorkspaceInfo(); }));

  return {
    kind: 'vscode',
    caps: [CAPS.VSCODE, CAPS.WINDOWS, CAPS.FS, CAPS.GIT, CAPS.DIAGNOSTICS, CAPS.TERMINALS],
    get windowId() { return windowId; },
    get window() { return windowId ? vs.get(windowId) : null; },
    get windowKey() { return windowKeyOf(windowId ? vs.get(windowId) : null); },
    get workspace() { return workspace; },
    call(m, p) {
      if (!windowId) return Promise.reject(new Error('No VS Code window is connected'));
      return conn.vsc(windowId, m, p || {});
    },
    onEvent(ev, fn) {
      return conn.on('vsc.event', (msg) => {
        if (!msg || msg.ev !== ev || msg.windowId !== windowId) return;
        try { fn(msg.p || {}, msg.windowId); } catch (err) { console.error('[wb] vsc handler failed', ev, err); }
      });
    },
    title() {
      const w = windowId ? vs.get(windowId) : null;
      const none = conn.online ? 'No VS Code window' : 'Offline';
      return {
        windows: true,
        hasWindow: !!w,
        windowLabel: w ? vs.label(w) : none,
        windowCount: vs.windows.length,
        center: w ? (workspace.name || vs.label(w)) : none,
      };
    },
    switchWindow,
    start() {
      const first = pickWindow(vs.windows);
      setWindow(first ? first.windowId : null);
    },
    onShow() {
      if (!windowId && vs.windows.length) { const w = pickWindow(vs.windows); if (w) setWindow(w.windowId); }
      else if (windowId) loadWorkspaceInfo();
    },
    dispose() { for (const off of offs) { try { off(); } catch { /* ignore */ } } },
  };
}
