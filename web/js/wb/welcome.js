// Welcome page of the TermPocket desktop app's editor windows (blueprint §3), shown in the editor
// area while no editor is open (Help › Welcome brings it back):
//
//   Start      New Terminal · Open Folder… · Clone Repository… · Open through a VS Code Window… /
//              Back to This PC's Terminals · New Window
//   Continue where you left off
//              folders of every PC (this window's PC live, the others probed or cached, pcs.js):
//              open on other devices, terminals running, needing attention; an offline PC greyed
//   Recent     folders of this window's PC (workspace.recent), Remove (workspace.forget)
//   This PC    engine state, phone access (relay: version, "Old phone links open another PC",
//              Stop using the relay / Use the same relay as <PC>; Tailscale), Pair a device…,
//              Start at sign-in, and the card that moves the previous TermPocket install into the
//              app (Move / Not now / Revert)
//   Devices    paired devices, legacy pairing, pending requests (devices.js; this PC's windows)
//   PCs        other PCs: status, route, Add a PC by pairing code, Remove, Pair again (pcs.js)
//
// Everything OS-level goes through `bridge` (apps/desktop/ui/workbench.js, Tauri invoke), so this
// module has no Tauri code. Also here: the side views shown while the workbench has no folder
// (noFolderViews) and the status bar item "<PC> · phone access" / "<PC> · relay"
// (installMachineStatus). Remote strings (host names, URLs, details) are rendered with
// textContent only (h() children).

import { h, setChildren } from '../ui.js';
import { ci, linkCss } from './base.js';
import { cloneRepository, folderName } from './folders.js';
import { createPcs } from './pcs.js';
import { renderDevicesCard, installDeviceNotices } from './devices.js';
import { offlineText, othersOpenOn, routeLabel } from '../routes.js';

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

/**
 * Status bar item: "<PC> · phone: relay ✓" (this PC); another PC: "<PC> · relay" / "· Tailscale",
 * "<PC> offline since 12:40", "<PC>: pair again" (bridge.machineState(), workbench.js).
 */
export function installMachineStatus(wb, bridge) {
  const conn = wb.app.conn;
  let rejected = false;
  const item = wb.status.add({
    id: 'status.host', side: 'left', order: 0, kind: 'remote', text: '$(remote) TermPocket',
    onClick: () => {
      Promise.resolve(wb.commands.run('workbench.action.openWelcome')).catch(() => {});
      if (rejected && typeof bridge.repair === 'function') bridge.repair(bridge.machine.id);
    },
  });
  const render = () => {
    const name = bridge.machine.name || (conn.info && conn.info.hostname) || 'This PC';
    const ms = !bridge.machine.local && typeof bridge.machineState === 'function' ? bridge.machineState() : null;
    rejected = !!ms && ms.state === 'rejected';
    if (rejected) {
      item.set({ text: `$(error) ${name}: pair again`, tooltip: `${name} rejected the pairing of this computer. Click to pair again.` });
      return;
    }
    if (ms && ms.state === 'offline') {
      const text = offlineText(name, ms.since);
      item.set({
        text: `$(debug-disconnect) ${text.replace(' is offline', ' offline')}`,
        tooltip: `${text}.${ms.detail ? ` ${ms.detail}` : ''} TermPocket keeps trying to reach it. Click for the Welcome page.`,
      });
      return;
    }
    if (!conn.online) {
      item.set({ text: `$(debug-disconnect) ${name}`, tooltip: `${name}: not connected${conn.detail ? ` (${conn.detail})` : ''}. Click for the Welcome page.` });
      return;
    }
    if (!bridge.machine.local) {
      const via = routeLabel(bridge.routeKind);
      const how = via === 'relay' ? ' through your relay' : via ? ' over Tailscale' : '';
      item.set({ text: `$(remote) ${name}${via ? ` · ${via}` : ''}`, tooltip: `Connected to ${name}${how}` });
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
  if (typeof bridge.onMachineState === 'function') bridge.onMachineState(render);
  render();
  return { render };
}

/* ------------------------------------------------------------------ welcome page */

/**
 * installWelcome(wb, bridge) → {show(), hide(), render(), repair(id)}.
 * bridge: {
 *   machine: {id, name, local}, source: 'workspace'|'vscode', canOpenFolder?: boolean,
 *   status() → host_status|null, onStatus(fn) → off,
 *   pairDevice(), migrationRun() → {ok, detail}, migrationDecline(), migrationRevert() → {ok, detail},
 *   autostartGet() → boolean, autostartSet(on),
 *   machinesList() → Machine[] (machines.json v2), machineSave(input), machineDelete(id),
 *   machineConnect(id, {probe}), openWindow(machineId, ws?), openFolder?(), openThroughVscode?(),
 *   backToTerminals?(),
 *   deviceName?: string, deviceId?: string,    this device's name / id on the window's PC ("open on")
 *   routeKind?: string, machineState?(), onMachineState?(fn), repair?(id), repaired?(id),
 *   relayShare(id), relaySet(p), relayMakeDefault(), forgetRemote(id),
 *   recent?() → RecentEntry[], forget?(ws),    folders of the PC (workspace.recent / .forget)
 *   openWorkspace?(ws), clone?()
 * }  (every call may reject; errors are shown on the page). canOpenFolder may be a getter: the page
 * re-renders on features.changed.
 */
export function installWelcome(wb, bridge) {
  linkCss('./welcome.css');
  const conn = wb.app.conn;
  const page = h('div', { class: 'tpw', role: 'region', 'aria-label': 'Welcome', hidden: true });
  const closeBtn = h('button', { type: 'button', class: 'tpw-close', title: 'Close Welcome', 'aria-label': 'Close Welcome', onClick: () => hide() }, ci('close'));
  const startSlot = h('div', { class: 'tpw-slot' });
  const continueSlot = h('div', { class: 'tpw-slot' });
  const recentSlot = h('div', { class: 'tpw-slot' });
  const startCol = h('div', { class: 'tpw-col' }, startSlot, continueSlot, recentSlot);
  const migSlot = h('div', { class: 'tpw-slot' });
  const pcSlot = h('div', { class: 'tpw-slot' });
  const devicesSlot = h('div', { class: 'tpw-slot' });
  const machinesSlot = h('div', { class: 'tpw-slot' });
  const sideCol = h('div', { class: 'tpw-col' }, migSlot, pcSlot, devicesSlot, machinesSlot);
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
  let recent = null;        // RecentEntry[] | null (not loaded)
  let recentError = '';
  let recentSeq = 0;
  let relayBusy = false;    // a relay action of the This PC card is running
  let devCard = null;       // the Devices card (devices.js), while the engine supports it

  // PCs card + Continue (pcs.js). Its card updates in place (a half-filled Add form survives
  // re-renders); Continue, Recent and This PC (relay offers) follow its changes.
  const pcs = createPcs({
    wb, bridge,
    onChange: () => { renderContinue(); renderRecent(); renderThisPcSlot(); },
  });
  machinesSlot.append(pcs.card());

  const hasEditors = () => { try { return wb.editors.tabs().length > 0; } catch { return false; } };
  function sync() {
    const on = forced || !hasEditors();
    const wasHidden = page.hidden;
    page.hidden = !on;
    closeBtn.hidden = !hasEditors();
    if (wasHidden && on) pcs.refresh();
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
    if (typeof bridge.recent !== 'function' || !canOpen()) {
      recent = null;
      recentError = '';
      pcs.setOwnRecent(null);
      renderRecent();
      return;
    }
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
    pcs.setOwnRecent(recent); // re-renders Continue and Recent
    renderRecent();
  }
  /** Other devices that have this folder open now (one entry per device, PROTOCOL §10.7). */
  const otherDevices = (e) => othersOpenOn(e.openOn, {
    myDeviceId: typeof bridge.deviceId === 'string' && bridge.deviceId ? bridge.deviceId : null,
    myDevice: bridge.deviceName || '',
  });
  const liveTerminals = (e) => (e.terminals && Number(e.terminals.live)) || 0;
  const attention = (e) => (e.terminals && Number(e.terminals.attention)) || 0;
  function recentRow(e) {
    const path = (Array.isArray(e.roots) && e.roots[0]) || '';
    const others = otherDevices(e);
    const live = liveTerminals(e);
    const notes = [];
    if (e.missing) notes.push('folder not found');
    if (others.length) notes.push(`open on ${others.join(', ')}`);
    if (live) notes.push(`${live} terminal${live === 1 ? '' : 's'} running`);
    if (attention(e)) notes.push('needs attention');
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
  /** Continue where you left off: folders of every PC (pcs.js mergeContinue), at most 6. */
  function renderContinue() {
    const rows = pcs.continueRows();
    if (!rows.length) { setChildren(continueSlot); return; }
    setChildren(continueSlot,
      h('h2', { class: 'tpw-h-gap' }, 'Continue where you left off'),
      h('ul', { class: 'tpw-pcs tpw-recent tpw-continue' }, rows));
  }
  /** Recent: this window's PC; the folders already under Continue are left out. */
  function renderRecent() {
    if (typeof bridge.recent !== 'function' || !canOpen() || !bridge.openWorkspace) { setChildren(recentSlot); return; }
    const nodes = [];
    const list = recent || [];
    const inContinue = new Set(pcs.continueData().filter((r) => r.pc.id === bridge.machine.id).map((r) => r.ws));
    const rest = list.filter((e) => !inContinue.has(e.ws));
    nodes.push(h('h2', { class: 'tpw-h-gap' }, 'Recent'));
    if (recent === null && !recentError) nodes.push(h('p', { class: 'tpw-note' }, 'Loading…'));
    else if (!rest.length && !inContinue.size) nodes.push(h('p', { class: 'tpw-note' }, 'Folders you open appear here.'));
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
      const r = st.relay && typeof st.relay === 'object' ? st.relay : {};
      const relay = r.state || 'off';
      const version = typeof r.version === 'string' && r.version ? r.version : '';
      card.append(h('div', { class: 'tpw-sub-h' }, 'Phone access'));
      card.append(statusRow(relay === 'connected' ? 'check' : relay === 'error' ? 'error' : relay === 'connecting' ? 'sync' : 'circle-large-outline',
        relay === 'connected' ? 'ok' : relay === 'error' ? 'err' : relay === 'connecting' ? 'warn' : 'off',
        relay === 'connected' ? `Relay: connected${version ? ` (${version})` : ''}`
          : relay === 'connecting' ? 'Relay: connecting…'
            : relay === 'error' ? `Relay: error${r.detail ? ` — ${r.detail}` : ''}` : 'Relay: off'));
      card.append(...relayRows(r));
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
        title: st.engine === 'running' || st.engine === 'legacy' ? 'Show a pairing code (and its QR code) for a phone or another computer' : 'TermPocket is not running',
        onClick: () => run(bridge.pairDevice()) })),
    h('label', { class: 'tpw-check' }, autostartBox, h('span', null, 'Start TermPocket when I sign in (keeps phone access and terminals available)')));
    return card;
  }
  function renderThisPcSlot() {
    if (!bridge.machine.local) { setChildren(pcSlot); return; }
    setChildren(pcSlot, renderThisPc(bridge.status()));
  }

  /** The engine of this window serves devices/pairing/relay.* (M3; not the previous install). */
  const engineHasDevices = () => {
    const st = bridge.status();
    if (st && st.engine === 'legacy') return false;
    return !!(conn.info && Array.isArray(conn.info.features) && conn.info.features.includes('devices'));
  };

  /**
   * The relay rows under "Relay: connected (1.1.0)": an old relay, "Old phone links open another
   * PC — Make it this PC", "Stop using the relay" (a relay.json written by the app), "Use the same
   * relay as <PC>" (no relay yet, a saved PC has one; D13).
   */
  function relayRows(r) {
    const rows = [];
    const state = r.state || 'off';
    const can = engineHasDevices() && conn.online;
    if (state !== 'off' && r.multi === false) {
      rows.push(statusRow('warning', 'warn', `Your relay is version ${r.version || 'older than 1.1'}. Update it to 1.1 or later before another PC uses it (docs/relay.md).`));
    }
    if (state === 'connected' && r.multi === true && r.isDefault === false) {
      rows.push(h('div', { class: ['tpw-row', 'tone-warn', 'tpw-row-act'] }, ci('info'),
        h('span', null, 'Old phone links open another PC'),
        button('Make it this PC', {
          disabled: !can || relayBusy,
          title: 'Phones paired with the old QR link (and links without a PC id) then open this PC',
          onClick: () => relayAction(() => bridge.relayMakeDefault(), 'Old phone links now open this PC.'),
        })));
    }
    const acts = [];
    if (state !== 'off' && r.app === true) {
      acts.push(button('Stop using the relay', {
        disabled: !can || relayBusy,
        onClick: async () => {
          const i = await wb.dialog({
            message: 'Stop using the relay on this PC?',
            detail: 'TermPocket set this relay up for this PC; its settings are kept aside (relay.json.removed). Devices that reach this PC only through the relay cannot connect until it is set up again.',
            buttons: ['Stop Using the Relay', 'Cancel'], type: 'warning', cancelId: 1,
          });
          if (i !== 0) return;
          relayAction(() => bridge.relaySet({ url: null }), 'This PC no longer uses the relay.');
        },
      }));
    }
    if (state === 'off' && can) {
      for (const pc of pcs.relayCandidates().slice(0, 2)) {
        acts.push(button(`Use the same relay as ${pc.name}`, {
          disabled: relayBusy,
          title: `Gets the relay's address and key from ${pc.name}, so your other devices reach this PC through the relay too`,
          onClick: () => pcs.useSameRelay(pc.id),
        }));
      }
    }
    if (acts.length) rows.push(h('div', { class: 'tpw-actions' }, acts));
    return rows;
  }
  async function relayAction(fn, done) {
    if (relayBusy) return;
    relayBusy = true;
    renderThisPcSlot();
    try {
      await fn();
      wb.notify(done, { severity: 'info', timeout: 6000 });
    } catch (err) {
      wb.notify(errText(err), { severity: 'error' });
    } finally {
      relayBusy = false;
      renderThisPcSlot();
    }
  }

  /* -------------------------------------------------------------- Devices (this PC's windows) */
  function renderDevices() {
    if (!bridge.machine.local) { setChildren(devicesSlot); return; }
    const st = bridge.status();
    const known = !!(conn.info && Array.isArray(conn.info.features));
    if (engineHasDevices()) {
      if (!devCard) {
        try {
          devCard = renderDevicesCard({ wb, conn, onPair: () => run(bridge.pairDevice()) });
        } catch (err) {
          console.warn('[termpocket] Devices card', err);
          devCard = null;
        }
        setChildren(devicesSlot, devCard && devCard.node ? devCard.node : null);
      }
      return;
    }
    if (devCard) {
      try { devCard.dispose(); } catch { /* ignore */ }
      devCard = null;
    }
    if (known || (st && st.engine === 'legacy')) {
      setChildren(devicesSlot, h('section', { class: 'tpw-card' }, h('h2', null, 'Devices'),
        h('p', { class: 'tpw-note' }, 'Update TermPocket on this PC to manage devices.')));
    } else {
      setChildren(devicesSlot);
    }
  }
  function showDevices() {
    show();
    requestAnimationFrame(() => { if (devicesSlot.isConnected) devicesSlot.scrollIntoView({ block: 'start' }); });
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

  /* -------------------------------------------------------------- render */
  function run(p) {
    Promise.resolve(p).catch((err) => wb.notify(errText(err), { severity: 'error' }));
  }
  function render() {
    renderStart();
    renderContinue();
    renderRecent();
    const st = bridge.machine.local ? bridge.status() : null;
    setChildren(migSlot, bridge.machine.local ? renderMigration(st) : null);
    renderThisPcSlot();
    renderDevices();
    // The PCs card (pcs.card()) updates itself: a half-filled Add form survives status changes.
  }

  bridge.onStatus(() => { if (!page.hidden) render(); else renderDevices(); });
  try {
    conn.on('ready', () => { render(); loadRecentList(); });
    // The file services connect after the engine: Open Folder / Recent appear then.
    conn.on('features.changed', () => { render(); loadRecentList(); });
    conn.on('workspace.changed', (p) => { if (p && !p.ws && p.reason === 'recent') loadRecentList(); });
  } catch { /* ignore */ }
  wb.commands.register('workbench.action.openWelcome', 'Welcome', () => show(), { category: 'Help' });
  if (bridge.machine.local) {
    wb.commands.register('termpocket.devices', 'Devices...', () => showDevices(), { category: 'TermPocket' });
    // Pairing requests and "<device> connected" toasts (devices.js; only on this PC's own socket).
    try { installDeviceNotices({ wb, conn }); } catch (err) { console.warn('[termpocket] device notices', err); }
  }
  Promise.resolve().then(() => bridge.autostartGet()).then((v) => { autostart = !!v; render(); }, () => { autostart = null; render(); });
  loadRecentList();
  render();
  sync();
  return {
    show,
    hide,
    render,
    /** Pair a saved PC again: the Welcome page, PCs card, Add prefilled (workbench.js "Pair again…"). */
    repair(id) {
      show();
      pcs.repair(id);
    },
  };
}
