// Welcome page of the TermPocket desktop app's editor windows (blueprint §3), shown in the editor
// area while no editor is open (Help › Welcome brings it back):
//
//   Start      New Terminal · Open Folder… · Clone Repository… · Open through a VS Code Window… /
//              Back to This PC's Terminals · New Window
//   Continue where you left off / Recent
//              folders of this PC (workspace.recent): open on other devices, terminals running,
//              Remove (workspace.forget)
//   This PC    engine state, phone access (relay / Tailscale), Pair a device…, Start at sign-in,
//              and the card that moves the previous TermPocket install into the app (Move / Not now /
//              Revert)
//   PCs        other PCs this app can open a window for (add / open / remove)
//
// Everything OS-level goes through `bridge` (apps/desktop/ui/workbench.js, Tauri invoke), so this
// module has no Tauri code. Also here: the side views shown while the workbench has no folder
// (noFolderViews) and the status bar item "<PC> · phone access" (installMachineStatus).
// Remote strings (host names, URLs, details) are rendered with textContent only (h() children).

import { h, setChildren } from '../ui.js';
import { ci, linkCss } from './base.js';
import { cloneRepository, folderName } from './folders.js';

// Shown only when the PC has no file services (the previous TermPocket install serves it, or an
// older version): folders open through the services (PROTOCOL §10.7).
const FOLDER_SOON = 'Update TermPocket to open folders.';
const FOLDER_SOON_DETAIL = 'Opening folders needs the file services of the TermPocket app on that PC. If your previous TermPocket install still serves this PC, move it into the app (Welcome page).';

/* ------------------------------------------------------------------ host status helpers */

/** ms since the epoch from a timestamp in s or ms (null for nothing). */
export function toMs(ts) {
  const n = Number(ts);
  if (!Number.isFinite(n) || n <= 0) return null;
  return n < 1e12 ? n * 1000 : n;
}

/**
 * Phone access summary of a host_status payload → {text, tone: 'ok'|'warn'|'err'|'off', detail}.
 * `text` is short (status bar), `detail` one line per route (tooltips, the This PC card).
 */
export function phoneAccess(st) {
  if (!st || typeof st !== 'object') return { text: '', tone: 'off', detail: '' };
  if (st.engine === 'legacy') return { text: 'previous install', tone: 'warn', detail: 'Phones use your previous TermPocket install.' };
  if (st.engine === 'stopped' || st.engine === 'crashed') return { text: 'off', tone: 'err', detail: 'TermPocket is not running: phones cannot connect.' };
  if (st.engine === 'starting') return { text: 'starting…', tone: 'warn', detail: 'TermPocket is starting.' };
  const relay = (st.relay && st.relay.state) || 'off';
  const ts = (st.tailscale && st.tailscale.state) || 'off';
  const parts = [];
  const lines = [];
  if (relay === 'connected') { parts.push('relay ✓'); lines.push('Relay: connected'); }
  else if (relay === 'connecting') { parts.push('relay …'); lines.push('Relay: connecting…'); }
  else if (relay === 'error') { parts.push('relay ✗'); lines.push(`Relay: error${st.relay.detail ? ` (${st.relay.detail})` : ''}`); }
  else lines.push('Relay: off');
  if (ts === 'on') { parts.push('Tailscale ✓'); lines.push(`Tailscale: on${st.tailscale.url ? ` (${st.tailscale.url})` : ''}`); }
  else lines.push('Tailscale: off');
  const ok = relay === 'connected' || ts === 'on';
  return {
    text: parts.length ? parts.join(' · ') : 'off',
    tone: ok ? (relay === 'error' ? 'warn' : 'ok') : relay === 'connecting' ? 'warn' : relay === 'error' ? 'err' : 'off',
    detail: lines.join('\n'),
  };
}

const ENGINE_TEXT = {
  running: ['check', 'ok', 'TermPocket is running on this PC.'],
  starting: ['sync', 'warn', 'TermPocket is starting…'],
  stopped: ['debug-disconnect', 'err', 'TermPocket is stopped.'],
  crashed: ['error', 'err', 'TermPocket stopped unexpectedly and is being restarted.'],
  legacy: ['info', 'warn', 'Your previous TermPocket install is serving this PC.'],
};

/** http(s) base URL of a PC address ("pc.example.com", "http://100.64.0.1:8765/") or null. */
export function normalizePcUrl(text) {
  let s = String(text || '').trim();
  if (!s || /\s/.test(s)) return null;
  if (!/^[a-z][a-z0-9+.-]*:\/\//i.test(s)) {
    const host = s.split(/[/?#]/)[0].toLowerCase();
    const local = /^(?:localhost|\d{1,3}(?:\.\d{1,3}){3}|\[::1\]|[^.:[\]]+)(?::\d+)?$/.test(host);
    s = `${local ? 'http' : 'https'}://${s}`;
  }
  let u;
  try { u = new URL(s); } catch { return null; }
  if ((u.protocol !== 'http:' && u.protocol !== 'https:') || !u.hostname || u.username || u.password) return null;
  return `${u.protocol}//${u.host}`;
}

const errText = (err) => (err && err.message) || String(err || 'Unknown error');

function button(label, { primary = false, small = true, disabled = false, title, icon, onClick } = {}) {
  return h('button', {
    type: 'button', class: ['wb-btn', primary ? 'primary' : 'secondary', small && 'small'], disabled, title: title || null,
    onClick: (e) => { if (!e.currentTarget.disabled && onClick) onClick(e); },
  }, icon ? ci(icon) : null, icon ? ' ' : null, label);
}

/* ------------------------------------------------------------------ side views without a folder */

/**
 * Side views for a workbench without a folder (workspace source): Explorer and Source Control
 * explain how to get one. canOpenFolder: a boolean, or a function read on every render (the file
 * services can connect after the window opened; the views re-render on features.changed).
 * onUseVscode: switch this window to "through a VS Code window"; onClone: Clone Repository.
 */
export function noFolderViews({ onOpenFolder, onUseVscode, onClone, canOpenFolder = false } = {}) {
  const can = () => { try { return !!(typeof canOpenFolder === 'function' ? canOpenFolder() : canOpenFolder); } catch { return false; } };
  const content = (lines) => {
    const ok = can();
    return h('div', { class: 'wb-view-message tpw-view' },
      lines(ok).map((t) => h('p', null, t)),
      h('div', { class: 'tpw-view-actions' },
        button('Open Folder', { primary: true, small: false, disabled: !ok, title: ok ? null : `${FOLDER_SOON} ${FOLDER_SOON_DETAIL}`, onClick: () => onOpenFolder && onOpenFolder() }),
        ok && onClone ? button('Clone Repository', { small: false, onClick: () => onClone() }) : null,
        onUseVscode ? button('Open through a VS Code Window', { small: false, onClick: () => onUseVscode() }) : null));
  };
  const view = (id, title, icon, order, kb, lines) => ({
    id, title, icon, order, kb,
    mount(container, ctx) {
      linkCss('./welcome.css');
      const render = () => setChildren(container, content(lines));
      render();
      let off = null;
      try {
        const conn = ctx && ctx.wb && ctx.wb.app && ctx.wb.app.conn;
        if (conn) off = [conn.on('features.changed', render), conn.on('ready', render)];
      } catch { off = null; }
      return { show: render, dispose: () => { if (off) off.forEach((f) => f()); } };
    },
  });
  return [
    view('explorer', 'Explorer', 'files', 0, 'ctrl+shift+e', (ok) => [
      'You have not yet opened a folder.',
      ok ? 'Open a folder of this PC to browse and edit its files.' : `${FOLDER_SOON} Until then, open through a VS Code window to browse and edit files.`,
    ]),
    view('scm', 'Source Control', 'source-control', 30, 'ctrl+shift+g', (ok) => [
      ok ? 'Open a folder to use Source Control.' : `Open a folder to use Source Control (${FOLDER_SOON.replace(/\.$/, '')}), or open through a VS Code window.`,
    ]),
  ];
}

/* ------------------------------------------------------------------ clone */

/**
 * "Clone Repository…": the URL (validated: it is typed into a shell), the parent folder
 * (pickFolder() → path|null), then `git clone -- <url>` in a new terminal, shown in the panel.
 */
export function cloneInTerminal(wb, { pickFolder, ws = null } = {}) {
  return cloneRepository({
    conn: wb.app.conn,
    quickPick: (items, opts) => wb.quickPick(items, opts),
    notify: (msg, opts) => wb.notify(msg, opts),
    pickFolder,
    ws,
    onTerminal: () => { try { wb.panel.show('terminal', { focus: true }); } catch { /* no terminal panel */ } },
  });
}

/* ------------------------------------------------------------------ status bar */

/** Status bar item "<PC> · phone access" (local) or "<PC>" + connection state (another PC). */
export function installMachineStatus(wb, bridge) {
  const conn = wb.app.conn;
  const item = wb.status.add({
    id: 'status.host', side: 'left', order: 0, kind: 'remote', text: '$(remote) TermPocket',
    onClick: () => wb.commands.run('workbench.action.openWelcome'),
  });
  const render = () => {
    const name = bridge.machine.name || (conn.info && conn.info.hostname) || 'This PC';
    if (!conn.online) {
      item.set({ text: `$(debug-disconnect) ${name}`, tooltip: `${name}: not connected${conn.detail ? ` (${conn.detail})` : ''}. Click for the Welcome page.` });
      return;
    }
    if (!bridge.machine.local) {
      item.set({ text: `$(remote) ${name}`, tooltip: `Connected to ${name}` });
      return;
    }
    const pa = phoneAccess(bridge.status());
    item.set({
      text: pa.text ? `$(remote) ${name} · phone: ${pa.text}` : `$(remote) ${name}`,
      tooltip: `${name} (this PC)${pa.detail ? `\n${pa.detail}` : ''}\nClick for phone access and pairing.`,
    });
  };
  conn.on('status', render);
  conn.on('ready', render);
  bridge.onStatus(render);
  render();
  return { render };
}

/* ------------------------------------------------------------------ welcome page */

/**
 * installWelcome(wb, bridge) → {show(), hide(), render()}.
 * bridge: {
 *   machine: {id, name, local}, source: 'workspace'|'vscode', canOpenFolder?: boolean,
 *   status() → host_status|null, onStatus(fn) → off,
 *   pairDevice(), migrationRun() → {ok, detail}, migrationDecline(), migrationRevert() → {ok, detail},
 *   autostartGet() → boolean, autostartSet(on),
 *   machinesList() → [{id, name, url, lastUsed, local}], machineSave(machine), machineDelete(id),
 *   openWindow(machineId), openFolder?(), openThroughVscode?(), backToTerminals?(),
 *   deviceName?: string,                       this device's name ("open on" other devices)
 *   recent?() → RecentEntry[], forget?(ws),    folders of the PC (workspace.recent / .forget)
 *   openWorkspace?(ws), clone?()
 * }  (every call may reject; errors are shown on the page). canOpenFolder may be a getter: the page
 * re-renders on features.changed.
 */
export function installWelcome(wb, bridge) {
  linkCss('./welcome.css');
  const page = h('div', { class: 'tpw', role: 'region', 'aria-label': 'Welcome', hidden: true });
  const closeBtn = h('button', { type: 'button', class: 'tpw-close', title: 'Close Welcome', 'aria-label': 'Close Welcome', onClick: () => hide() }, ci('close'));
  const startSlot = h('div', { class: 'tpw-slot' });
  const recentSlot = h('div', { class: 'tpw-slot' });
  const startCol = h('div', { class: 'tpw-col' }, startSlot, recentSlot);
  const migSlot = h('div', { class: 'tpw-slot' });
  const pcSlot = h('div', { class: 'tpw-slot' });
  const machinesSlot = h('div', { class: 'tpw-slot' });
  const sideCol = h('div', { class: 'tpw-col' }, migSlot, pcSlot, machinesSlot);
  page.append(closeBtn, h('div', { class: 'tpw-inner' },
    h('header', { class: 'tpw-head' },
      h('span', { class: 'tpw-mark', 'aria-hidden': 'true' }, h('span', null, '>'), h('i', null, '_')),
      h('div', null, h('h1', { class: 'tpw-title' }, 'TermPocket'), h('p', { class: 'tpw-sub' }, 'Your terminals keep running on the PC — close this window or the app at any time.'))),
    h('div', { class: 'tpw-cols' }, startCol, sideCol)));
  wb.editorPart.append(page);

  let forced = false;
  let migrationBusy = false;
  let migrationNote = null; // {tone, text} after the last migration action
  let autostart = null;     // null = unknown
  let machines = null;      // null = not loaded
  let machinesError = '';
  let adding = false;
  let addError = '';
  let recent = null;        // RecentEntry[] | null (not loaded)
  let recentError = '';
  let recentSeq = 0;

  const hasEditors = () => { try { return wb.editors.tabs().length > 0; } catch { return false; } };
  function sync() {
    const on = forced || !hasEditors();
    page.hidden = !on;
    closeBtn.hidden = !hasEditors();
  }
  function show() { forced = true; render(); sync(); }
  function hide() { forced = false; sync(); if (!page.hidden) return; wb.focusEditor(); }
  try { wb.editors.onTabsChange(() => { if (hasEditors()) forced = false; sync(); }); } catch { /* older editor service */ }

  /* -------------------------------------------------------------- Start */
  function entry(icon, label, sub, onClick, { disabled = false, title } = {}) {
    return h('li', null, h('button', {
      type: 'button', class: 'tpw-entry', disabled, title: title || null,
      onClick: () => { if (!disabled) onClick(); },
    }, ci(icon), h('span', { class: 'tpw-entry-text' }, h('span', { class: 'tpw-entry-label' }, label), sub ? h('span', { class: 'tpw-entry-sub' }, sub) : null)));
  }
  const canOpen = () => { try { return !!bridge.canOpenFolder; } catch { return false; } };
  function renderStart() {
    const vscodeSource = bridge.source === 'vscode';
    const can = canOpen();
    setChildren(startSlot,
      h('h2', null, 'Start'),
      h('ul', { class: 'tpw-list' },
        entry('terminal', 'New Terminal', 'A shell on the PC that keeps running when this window closes', () => wb.commands.run('workbench.action.terminal.new')),
        entry('folder-opened', 'Open Folder…', can ? null : FOLDER_SOON, () => run(bridge.openFolder && bridge.openFolder()),
          { disabled: !can || !bridge.openFolder, title: can ? null : `${FOLDER_SOON} ${FOLDER_SOON_DETAIL}` }),
        can && bridge.clone ? entry('source-control', 'Clone Repository…', 'git clone in a terminal of the PC', () => run(bridge.clone())) : null,
        vscodeSource
          ? (bridge.backToTerminals ? entry('vm', 'Back to This PC\'s Terminals', 'Leave the VS Code window and show all terminals of the PC', () => bridge.backToTerminals()) : null)
          : (bridge.openThroughVscode ? entry('window', 'Open through a VS Code Window…', 'Folders, files and Source Control of a VS Code window on the PC (needs the TermPocket extension)', () => bridge.openThroughVscode()) : null),
        entry('add', 'New Window', null, () => run(bridge.openWindow(bridge.machine.id)))),
      bridge.machine.local ? null : h('p', { class: 'tpw-note' }, 'This window is connected to ', h('b', null, bridge.machine.name || 'another PC'), '.'));
  }

  /* -------------------------------------------------------------- Recent folders */
  async function loadRecentList() {
    if (typeof bridge.recent !== 'function' || !canOpen()) { recent = null; recentError = ''; renderRecent(); return; }
    const my = ++recentSeq;
    try {
      const list = await bridge.recent();
      if (my !== recentSeq) return;
      recent = Array.isArray(list) ? list.filter((e) => e && typeof e.ws === 'string') : [];
      recentError = '';
    } catch (err) {
      if (my !== recentSeq) return;
      recentError = errText(err);
    }
    renderRecent();
  }
  const myDevice = () => String(bridge.deviceName || '').toLowerCase();
  /** Other devices that have this folder open now (room members, PROTOCOL §10.7). */
  function otherDevices(e) {
    const me = myDevice();
    const names = (Array.isArray(e.openOn) ? e.openOn : [])
      .map((o) => String((o && o.device) || '').trim())
      .filter((d) => d && d.toLowerCase() !== me);
    return [...new Set(names)];
  }
  const liveTerminals = (e) => (e.terminals && Number(e.terminals.live)) || 0;
  function recentRow(e) {
    const path = (Array.isArray(e.roots) && e.roots[0]) || '';
    const others = otherDevices(e);
    const live = liveTerminals(e);
    const notes = [];
    if (e.missing) notes.push('folder not found');
    if (others.length) notes.push(`open on ${others.join(', ')}`);
    if (live) notes.push(`${live} terminal${live === 1 ? '' : 's'} running`);
    const label = e.name || folderName(path) || e.ws;
    return h('li', null,
      h('button', {
        type: 'button', class: ['tpw-pc', 'tpw-folder', e.missing && 'missing'], title: path || label,
        onClick: () => run(bridge.openWorkspace(e.ws)),
      },
      ci(e.missing ? 'warning' : 'folder'),
      h('span', { class: 'tpw-entry-text' },
        h('span', { class: 'tpw-entry-label' }, label),
        h('span', { class: 'tpw-entry-sub' }, path),
        notes.length ? h('span', { class: 'tpw-entry-sub tpw-folder-note' }, notes.join(' · ')) : null)),
      typeof bridge.forget === 'function' ? h('button', {
        type: 'button', class: 'tpw-icon-btn', title: `Remove ${label} from Recent`, 'aria-label': `Remove ${label} from Recent`,
        onClick: async () => {
          try { await bridge.forget(e.ws); } catch (err) { wb.notify(`Could not remove it: ${errText(err)}`, { severity: 'error' }); }
          loadRecentList();
        },
      }, ci('close')) : null);
  }
  function renderRecent() {
    if (typeof bridge.recent !== 'function' || !canOpen() || !bridge.openWorkspace) { setChildren(recentSlot); return; }
    const nodes = [];
    const list = recent || [];
    const cont = list.filter((e) => !e.missing && (otherDevices(e).length || liveTerminals(e) > 0));
    const rest = list.filter((e) => !cont.includes(e));
    if (cont.length) {
      nodes.push(h('h2', { class: 'tpw-h-gap' }, 'Continue where you left off'),
        h('ul', { class: 'tpw-pcs tpw-recent' }, cont.slice(0, 5).map(recentRow)));
    }
    nodes.push(h('h2', { class: 'tpw-h-gap' }, 'Recent'));
    if (recent === null && !recentError) nodes.push(h('p', { class: 'tpw-note' }, 'Loading…'));
    else if (!rest.length && !cont.length) nodes.push(h('p', { class: 'tpw-note' }, 'Folders you open appear here.'));
    if (recentError) nodes.push(h('p', { class: ['tpw-result', 'tone-err'] }, recentError));
    if (rest.length) nodes.push(h('ul', { class: 'tpw-pcs tpw-recent' }, rest.slice(0, 10).map(recentRow)));
    setChildren(recentSlot, nodes);
  }

  /* -------------------------------------------------------------- This PC */
  function statusRow(icon, tone, text) {
    return h('div', { class: ['tpw-row', `tone-${tone}`] }, ci(icon), h('span', null, text));
  }
  function renderThisPc(st) {
    const card = h('section', { class: 'tpw-card' },
      h('h2', null, 'This PC', bridge.machine.name ? h('span', { class: 'tpw-dim' }, ` · ${bridge.machine.name}`) : null));
    if (!st) {
      card.append(statusRow('sync', 'off', 'Reading the status of TermPocket…'));
      return card;
    }
    const [icon, tone, text] = ENGINE_TEXT[st.engine] || ['info', 'off', `TermPocket: ${st.engine || 'unknown'}`];
    card.append(statusRow(icon, tone, text));
    if (st.engine === 'running') {
      const pa = phoneAccess(st);
      const relay = (st.relay && st.relay.state) || 'off';
      card.append(h('div', { class: 'tpw-sub-h' }, 'Phone access'));
      card.append(statusRow(relay === 'connected' ? 'check' : relay === 'error' ? 'error' : relay === 'connecting' ? 'sync' : 'circle-large-outline',
        relay === 'connected' ? 'ok' : relay === 'error' ? 'err' : relay === 'connecting' ? 'warn' : 'off',
        relay === 'connected' ? 'Relay: connected' : relay === 'connecting' ? 'Relay: connecting…' : relay === 'error' ? `Relay: error${st.relay.detail ? ` — ${st.relay.detail}` : ''}` : 'Relay: off'));
      const tsOn = st.tailscale && st.tailscale.state === 'on';
      card.append(statusRow(tsOn ? 'check' : 'circle-large-outline', tsOn ? 'ok' : 'off', tsOn ? `Tailscale: on${st.tailscale.url ? ` — ${st.tailscale.url}` : ''}` : 'Tailscale: off'));
      if (pa.tone === 'off') card.append(h('p', { class: 'tpw-note' }, 'Phones reach this PC through your relay or Tailscale. Pair a device to get started.'));
    }
    const autostartBox = h('input', {
      type: 'checkbox', checked: autostart === true, disabled: autostart === null,
      onChange: async (e) => {
        const want = !!e.currentTarget.checked;
        try { await bridge.autostartSet(want); autostart = want; } catch (err) { autostart = !want; wb.notify(`Could not change “Start at sign-in”: ${errText(err)}`, { severity: 'error' }); }
        render();
      },
    });
    card.append(h('div', { class: 'tpw-actions' },
      button('Pair a device…', { primary: true, disabled: st.engine !== 'running' && st.engine !== 'legacy',
        title: st.engine === 'running' || st.engine === 'legacy' ? 'Show the pairing QR code for a phone or another laptop' : 'TermPocket is not running',
        onClick: () => run(bridge.pairDevice()) })),
    h('label', { class: 'tpw-check' }, autostartBox, h('span', null, 'Start TermPocket when I sign in (keeps phone access and terminals available)')));
    return card;
  }

  /* -------------------------------------------------------------- migration */
  function fmtDate(ts) {
    const ms = toMs(ts);
    if (!ms) return '';
    try { return new Date(ms).toLocaleDateString(undefined, { year: 'numeric', month: 'short', day: 'numeric' }); } catch { return ''; }
  }
  async function doMigrate(kind) {
    if (migrationBusy) return;
    if (kind === 'revert') {
      const i = await wb.dialog({
        message: 'Go back to the previous TermPocket agent?',
        detail: 'Its tasks are turned back on and this app stops serving phones and the relay. Terminals keep running. You can move again later.',
        buttons: ['Revert', 'Cancel'], type: 'warning', cancelId: 1,
      });
      if (i !== 0) return;
    }
    migrationBusy = true;
    migrationNote = kind === 'decline' ? null : { tone: 'warn', text: kind === 'revert' ? 'Reverting…' : 'Moving TermPocket into the app… this can take up to a minute. Terminals keep running.' };
    render();
    try {
      if (kind === 'decline') {
        await bridge.migrationDecline();
      } else {
        const r = (await (kind === 'revert' ? bridge.migrationRevert() : bridge.migrationRun())) || {};
        migrationNote = { tone: r.ok ? 'ok' : 'err', text: r.detail || (r.ok ? 'Done.' : 'It did not work.') };
      }
    } catch (err) {
      migrationNote = { tone: 'err', text: errText(err) };
    } finally {
      migrationBusy = false;
      render();
    }
  }
  function renderMigration(st) {
    const m = st && st.migration;
    if (!bridge.machine.local || !m || !m.state || m.state === 'none') return null;
    const until = toMs(m.revertUntil);
    if (m.state === 'done' && (!until || until < Date.now()) && !migrationNote) return null;
    const card = h('section', { class: ['tpw-card', 'tpw-migrate', `state-${m.state}`] });
    const busy = migrationBusy;
    if (m.state === 'pending') {
      card.append(h('h2', null, 'Move TermPocket into this app?'),
        h('p', null, 'Your previous TermPocket install still runs this PC. Move it into the app: terminals keep running, and phones reconnect in a few seconds with the same pairing, port and relay. Nothing is deleted, and you can revert for 14 days.'),
        h('div', { class: 'tpw-actions' },
          button('Move', { primary: true, disabled: busy, onClick: () => doMigrate('run') }),
          button('Not now', { disabled: busy, onClick: () => doMigrate('decline') })),
        h('p', { class: 'tpw-note' }, 'To preview what changes first, run “TermPocket migrate --dry-run”; it writes a report and changes nothing.'));
    } else if (m.state === 'declined') {
      card.append(h('h2', null, 'Using your previous TermPocket install'),
        h('p', null, 'This app connects to the previous agent as an editor. That works only once the previous agent accepts the app (update it); until then the terminal list stays empty. Moving it into the app fixes this.'),
        h('div', { class: 'tpw-actions' }, button('Move now', { primary: true, disabled: busy, onClick: () => doMigrate('run') })));
    } else if (m.state === 'failed') {
      card.append(h('h2', null, 'Moving did not finish'),
        h('p', null, m.detail ? `${m.detail} — your previous install was restored.` : 'Your previous install was restored.'),
        h('div', { class: 'tpw-actions' },
          button('Try again', { primary: true, disabled: busy, onClick: () => doMigrate('run') }),
          button('Not now', { disabled: busy, onClick: () => doMigrate('decline') })));
    } else if (m.state === 'done') {
      card.append(h('h2', null, 'Moved into the app'),
        h('p', null, until && until > Date.now()
          ? `TermPocket now runs inside this app. You can go back to the previous agent until ${fmtDate(until)}.`
          : 'TermPocket now runs inside this app.'),
        m.detail ? h('p', { class: 'tpw-note' }, m.detail) : null,
        until && until > Date.now() ? h('div', { class: 'tpw-actions' }, button('Revert to previous agent…', { disabled: busy, onClick: () => doMigrate('revert') })) : null);
    } else {
      card.append(h('h2', null, 'Previous install'), h('p', null, m.detail || m.state));
    }
    if (migrationNote) card.append(h('p', { class: ['tpw-result', `tone-${migrationNote.tone}`] }, migrationNote.text));
    return card;
  }

  /* -------------------------------------------------------------- PCs */
  async function loadMachines() {
    try {
      const list = await bridge.machinesList();
      machines = (Array.isArray(list) ? list : []).filter((m) => m && !m.local && m.id !== 'local');
      machinesError = '';
    } catch (err) {
      machines = machines || [];
      machinesError = errText(err);
    }
    render();
  }
  function renderMachines() {
    const card = h('section', { class: 'tpw-card' }, h('h2', null, 'PCs'));
    if (machines === null) card.append(h('p', { class: 'tpw-note' }, 'Loading…'));
    else if (!machines.length && !adding) card.append(h('p', { class: 'tpw-note' }, 'Other PCs with TermPocket (over Tailscale or your relay) can be opened in their own window.'));
    if (machinesError) card.append(h('p', { class: ['tpw-result', 'tone-err'] }, machinesError));
    if (machines && machines.length) {
      card.append(h('ul', { class: 'tpw-pcs' }, machines.map((m) => h('li', null,
        h('button', { type: 'button', class: 'tpw-pc', title: `Open ${m.name || m.url} in a new window`, onClick: () => run(bridge.openWindow(m.id)) },
          ci('remote'), h('span', { class: 'tpw-entry-text' }, h('span', { class: 'tpw-entry-label' }, m.name || m.url), h('span', { class: 'tpw-entry-sub' }, m.url || ''))),
        h('button', {
          type: 'button', class: 'tpw-icon-btn', title: `Remove ${m.name || m.url}`, 'aria-label': `Remove ${m.name || m.url}`,
          onClick: async () => {
            const i = await wb.dialog({ message: `Remove “${m.name || m.url}”?`, detail: 'Its saved pairing token is deleted from the keychain. Pair again to add it back.', buttons: ['Remove', 'Cancel'], cancelId: 1 });
            if (i !== 0) return;
            try { await bridge.machineDelete(m.id); } catch (err) { machinesError = errText(err); }
            loadMachines();
          },
        }, ci('trash'))))));
    }
    if (adding) card.append(addForm());
    else card.append(h('div', { class: 'tpw-actions' }, button('Add a PC…', { icon: 'add', onClick: () => { adding = true; addError = ''; render(); } })));
    return card;
  }
  function addForm() {
    const name = h('input', { type: 'text', class: 'tpw-input', placeholder: 'Name (e.g. Office PC)', autocomplete: 'off', spellcheck: false });
    const url = h('input', { type: 'text', class: 'tpw-input', placeholder: 'Address, e.g. https://pc.example.com', autocomplete: 'off', spellcheck: false });
    const token = h('input', { type: 'password', class: 'tpw-input', placeholder: 'Pairing token', autocomplete: 'off' });
    const err = h('p', { class: ['tpw-result', 'tone-err'], hidden: !addError }, addError);
    const save = async () => {
      const base = normalizePcUrl(url.value);
      if (!base) { addError = 'Enter the PC’s address (http:// or https://).'; err.hidden = false; err.textContent = addError; url.focus(); return; }
      if (!token.value.trim()) { addError = 'Enter the pairing token of that PC.'; err.hidden = false; err.textContent = addError; token.focus(); return; }
      try {
        await bridge.machineSave({ name: name.value.trim() || new URL(base).hostname, url: base, token: token.value.trim() });
        token.value = '';
        adding = false;
        addError = '';
        await loadMachines();
      } catch (e) {
        addError = errText(e);
        err.hidden = false;
        err.textContent = addError;
      }
    };
    const form = h('form', { class: 'tpw-form', onSubmit: (e) => { e.preventDefault(); save(); } },
      name, url, token, err,
      h('div', { class: 'tpw-actions' },
        h('button', { type: 'submit', class: ['wb-btn', 'primary', 'small'] }, 'Save'),
        button('Cancel', { onClick: () => { adding = false; addError = ''; setChildren(machinesSlot, renderMachines()); } })),
      h('p', { class: 'tpw-note' }, 'The token is kept in the system keychain, never in a plain file.'));
    requestAnimationFrame(() => { if (form.isConnected) name.focus(); });
    return form;
  }

  /* -------------------------------------------------------------- render */
  function run(p) {
    Promise.resolve(p).catch((err) => wb.notify(errText(err), { severity: 'error' }));
  }
  function render() {
    renderStart();
    renderRecent();
    const st = bridge.machine.local ? bridge.status() : null;
    setChildren(migSlot, bridge.machine.local ? renderMigration(st) : null);
    setChildren(pcSlot, bridge.machine.local ? renderThisPc(st) : null);
    // Keep a half-filled "Add a PC" form while the status changes.
    if (!(adding && machinesSlot.querySelector('.tpw-form'))) setChildren(machinesSlot, renderMachines());
  }

  bridge.onStatus(() => { if (!page.hidden) render(); });
  try {
    const conn = wb.app.conn;
    conn.on('ready', () => { render(); loadRecentList(); });
    // The file services connect after the engine: Open Folder / Recent appear then.
    conn.on('features.changed', () => { render(); loadRecentList(); });
    conn.on('workspace.changed', (p) => { if (p && !p.ws && p.reason === 'recent') loadRecentList(); });
  } catch { /* ignore */ }
  wb.commands.register('workbench.action.openWelcome', 'Welcome', () => show(), { category: 'Help' });
  Promise.resolve().then(() => bridge.autostartGet()).then((v) => { autostart = !!v; render(); }, () => { autostart = null; render(); });
  loadMachines();
  loadRecentList();
  render();
  sync();
  return { show, hide, render };
}
