// Welcome page of the TermPocket desktop app's window (blueprint §3), shown in the editor area while
// no editor is open (Help › Welcome brings it back). The app has one window: opening a folder or a
// PC from here switches this window in place (bridge.openWindow / openWorkspace → app.switchTo).
//
//   Start      New Terminal · Open Folder… · Clone Repository… · New Repository… ·
//              Open through a VS Code Window… /
//              Back to This PC's Terminals
//   Continue where you left off
//              folders of every PC (this window's PC live, the others probed or cached, pcs.js):
//              open on other devices, terminals running, needing attention; an offline PC greyed,
//              or "Open the copy on This Mac" when this computer keeps a copy of that folder
//   Recent     folders of this window's PC (workspace.recent), Remove (workspace.forget)
//   This PC    engine state, phone access (relay: version, "Old phone links open another PC",
//              Stop using the relay / Use the same relay as <PC>; Tailscale), Pair a device…,
//              Start at sign-in, Check for updates, Mirror folder changes from other devices (per
//              device), and the card that moves the previous TermPocket install into the app
//              (Move / Not now / Revert)
//   Devices    paired devices, legacy pairing, pending requests (devices.js; this PC's windows)
//   Upload/Get the sync key (show / enter / rotate / forget the sync code), the server, Test upload
//              size, the sync devices (M4 §12.7; this PC's windows, when its TermPocket has `sync`;
//              browser devices of the server copy show as "browser · key bdf3 01ef");
//              This PC › Pair a computer… shows the 38-character computer code (pairing + sync key)
//   Server copy for the website (always-on step 3, webcopy.js; this PC's windows, when its
//              TermPocket has `syncWeb`): the switch on this computer and the saved ones, the status,
//              the website's waiting changes, the browsers with Remove; "<name> can now open the
//              server copy. [Remove]" after a browser was set up; the Rotate sync key dialog warns
//              about the website's changes that no computer has applied yet
//   PCs        other PCs: status, route, Add a PC by pairing code, Remove, Pair again (pcs.js); in
//              this computer's windows, per PC: Keep a copy of every project (its folder and each
//              project's state) and Move to this computer when <PC> goes offline (always-on)
//   Handoff    Keep working when a computer is off (2.4, handoff-ui.js / handoff.js): the banner at
//              the top (and above the editors while this page is hidden), While you were away, the
//              card (state, safe line, speed limits, server usage, the Claude command question) and
//              Sync problems; the PC's setup (consent, key, code) and the Mac's (showMacSetup); a
//              window of another PC opens the setup in a window of this computer (handoff.setup
//              flag + window_open)
//
// Everything OS-level goes through `bridge` (apps/desktop/ui/workbench.js, Tauri invoke), so this
// module has no Tauri code. Also here: the side views shown while the workbench has no folder
// (noFolderViews) and the status bar item "<PC> · phone access" / "<PC> · relay"
// (installMachineStatus). Remote strings (host names, URLs, details) are rendered with
// textContent only (h() children).

import { h, setChildren, copyText, appendChildren, store } from '../ui.js';
import { ci, linkCss, hasCodicon } from './base.js';
import { cloneRepository, folderName } from './folders.js';
import { desktopRepoUi, repoSupported } from './newrepo.js';
import { createPcs } from './pcs.js';
import { renderDevicesCard, installDeviceNotices } from './devices.js';
import { offlineText, othersOpenOn, routeLabel } from '../routes.js';
import { splitCode, normalizeAnyCode, formatSyncCode, formatComputerCode, kidText, agoText, stillWorking } from './sync.js';
import {
  WEB_FEATURE, REMOVED_TEXT, createWebCopy, webPending, rotatePendingText, enrolledText, removeWebBrowser, isBrowserDevice,
} from './webcopy.js';
import {
  TEXTS as HANDOFF_TEXTS, HANDOFF_FEATURE, ASKED_KEY, createSetup, bannerState, isSnoozed, snooze, takeSetupFlag, safeText,
  offSinceText, offlineStatusText, offlineFolderText, openCopyLabel, findCopy, inSentence, catchUpState, removeHereDialog,
  leaseIsMine,
} from './handoff.js';
import {
  createStrip, bannerNode, handoffCard, problemsCard, awayCard, showMacSetup, runPcSetup, handoffAsk,
} from './handoff-ui.js';
import { noteTexts, notesOf } from './alwayson.js';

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
 * onUseVscode: switch this window to "through a VS Code window"; onClone: Clone Repository;
 * onNewRepo: New Repository.
 */
export function noFolderViews({ onOpenFolder, onUseVscode, onClone, onNewRepo, canOpenFolder = false } = {}) {
  const can = () => { try { return !!(typeof canOpenFolder === 'function' ? canOpenFolder() : canOpenFolder); } catch { return false; } };
  const content = (lines, app) => {
    const ok = can();
    // 2.4 (D11): this window's folder is on a PC that is off: not "Update TermPocket to open folders".
    const ao = app && app.alwaysOn;
    let off = null;
    try { off = ao && typeof ao.offlinePc === 'function' ? ao.offlinePc() : null; } catch { off = null; }
    if (off && !ok) {
      const here = typeof app.thisComputerLabel === 'function' ? app.thisComputerLabel() : 'This computer';
      return h('div', { class: 'wb-view-message tpw-view' },
        h('p', null, offlineFolderText(off.name, true, here)),
        h('div', { class: 'tpw-view-actions' },
          button(openCopyLabel(here), { primary: true, small: false, onClick: () => { Promise.resolve(ao.openCopy && ao.openCopy()).catch(() => {}); } })));
    }
    return h('div', { class: 'wb-view-message tpw-view' },
      lines(ok).map((t) => h('p', null, t)),
      h('div', { class: 'tpw-view-actions' },
        button('Open Folder', { primary: true, small: false, disabled: !ok, title: ok ? null : `${FOLDER_SOON} ${FOLDER_SOON_DETAIL}`, onClick: () => onOpenFolder && onOpenFolder() }),
        ok && onClone ? button('Clone Repository', { small: false, onClick: () => onClone() }) : null,
        ok && onNewRepo ? button('New Repository', { small: false, onClick: () => onNewRepo() }) : null,
        onUseVscode ? button('Open through a VS Code Window', { small: false, onClick: () => onUseVscode() }) : null));
  };
  const view = (id, title, icon, order, kb, lines) => ({
    id, title, icon, order, kb,
    mount(container, ctx) {
      linkCss('./welcome.css');
      const app = ctx && ctx.wb && ctx.wb.app;
      const render = () => setChildren(container, content(lines, app));
      render();
      let off = null;
      try {
        const conn = app && app.conn;
        if (conn) off = [conn.on('features.changed', render), conn.on('ready', render)];
        if (off && app.alwaysOn && typeof app.alwaysOn.onChange === 'function') off.push(app.alwaysOn.onChange(render));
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

/* ------------------------------------------------------------------ new repository */

/** The `ui` of newrepo.js for this workbench (quick pick, dialog, notifications). */
export { desktopRepoUi };

/* ------------------------------------------------------------------ status bar */

/**
 * Status bar item: "<PC> · phone: relay ✓" (this PC); another PC: "<PC> · relay" / "· Tailscale",
 * "<PC> offline since 12:40", "<PC>: pair again" (bridge.machineState(), workbench.js).
 */
export function installMachineStatus(wb, bridge) {
  const conn = wb.app.conn;
  let rejected = false;
  // 2.4: while this window's PC is off, what this computer knows of it (its engine, app.thisComputer):
  // {forSince, pc: {lastChange, catchingUp, allIn}, link (the copy of this folder here) | null}.
  let off = null;
  let offLoading = false;
  let offAt = 0;
  const hereLabel = () => (wb.app && typeof wb.app.thisComputerLabel === 'function' ? wb.app.thisComputerLabel() : 'This computer');
  async function loadOff(ms) {
    if (offLoading || (off && off.forSince === ms.since && Date.now() - offAt < 60000)) return;
    const tc = wb.app && wb.app.thisComputer;
    if (!tc || typeof tc.call !== 'function') return;
    offLoading = true;
    try {
      let engineId = typeof wb.app.pcEngineId === 'function' ? wb.app.pcEngineId() : null;
      if (!engineId && typeof bridge.machinesList === 'function') {
        try {
          const list = await bridge.machinesList();
          const m = (Array.isArray(list) ? list : []).find((x) => x && x.id === bridge.machine.id);
          engineId = m && typeof m.machineId === 'string' ? m.machineId : null;
        } catch { engineId = null; }
      }
      if (!engineId) return;
      const place = typeof bridge.place === 'function' ? bridge.place() : null;
      const ws = place && place.ws ? place.ws : (wb.workspace && wb.workspace.ws) || null;
      let links = [];
      try { const r = await tc.call('sync.links', {}, { timeout: 15000 }); links = r && Array.isArray(r.links) ? r.links : []; } catch { links = []; }
      const mine = links.filter((l) => l && typeof l === 'object' && l.peer && l.peer.machineId === engineId);
      const link = (ws ? mine.find((l) => l.peer.ws === ws) : null) || (ws ? null : mine[0]) || null;
      let pc = {};
      try {
        const g = await tc.call('sync.handoff.get', {}, { timeout: 15000 });
        const peer = g && Array.isArray(g.peers) ? g.peers.find((p) => p && p.machineId === engineId) : null;
        // "All changes received." once this computer's catch-up is complete (catchUp done ≥ total > 0).
        pc = {
          lastChange: peer && Number(peer.lastChange) > 0 ? Number(peer.lastChange) : null,
          ...catchUpState(g),
        };
      } catch { pc = {}; } // an engine before 2.4: the link's times only
      off = { forSince: ms.since, pc, link };
      offAt = Date.now();
    } finally {
      offLoading = false;
    }
    render();
  }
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
      // 2.4 (D11): "WINDOWS-PC was last seen at 14:05. Last change received at 14:02." (or "… is off.
      // Its work was not copied to this Mac."), once this computer's copy of the folder is known.
      if (off && off.forSince === ms.since) {
        const line = offlineStatusText({ name, lastSeen: ms.since, ...off.pc }, off.link, { here: hereLabel() });
        item.set({ text: `$(debug-disconnect) ${line}`, tooltip: `${line}${ms.detail ? ` ${ms.detail}` : ''} TermPocket keeps trying to reach it. Click for the Welcome page.` });
      } else {
        item.set({
          text: `$(debug-disconnect) ${text.replace(' is offline', ' offline')}`,
          tooltip: `${text}.${ms.detail ? ` ${ms.detail}` : ''} TermPocket keeps trying to reach it. Click for the Welcome page.`,
        });
      }
      loadOff(ms);
      return;
    }
    off = null;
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
  setInterval(() => { if (off) render(); }, 60000); // "Last change received at …" while the PC is off
  render();
  return { render };
}

/**
 * 2.4 (D11): a window whose folder could not open because its PC is off (workbench.js): "WINDOWS-PC is
 * off, so this folder cannot open. [Open the copy on this Mac]" (the copy from sync.handoff.map, else
 * this computer's sync.links; app.alwaysOn.openCopy() moves there), or "WINDOWS-PC is off. Its work was
 * not copied to this Mac. [Set up for next time]" (the setup opens in a window of this computer).
 */
export async function notifyOfflineFolder({ wb, app, bridge, engineId = null, ws, path = null }) {
  const pcName = bridge.machine.name || 'The PC';
  const here = typeof app.thisComputerLabel === 'function' ? app.thisComputerLabel() : 'This computer';
  let engine = engineId;
  if (!engine && typeof bridge.machinesList === 'function') {
    try {
      const m = (await bridge.machinesList() || []).find((x) => x && x.id === bridge.machine.id);
      engine = m && typeof m.machineId === 'string' ? m.machineId : null;
    } catch { engine = null; }
  }
  const call = (m, p, o) => app.thisComputer.call(m, p || {}, o);
  const copy = engine && app.thisComputer ? await findCopy(call, { engineId: engine, ws, path }) : null;
  const fail = (err) => wb.notify(err && err.message ? err.message : String(err), { severity: 'error' });
  if (copy) {
    wb.notify(offlineFolderText(pcName, true, here), {
      severity: 'warning', timeout: 60000,
      // the copy sync.handoff.map found (it may be another folder of the PC than the cached one)
      actions: [{
        label: openCopyLabel(here),
        run: () => {
          const open = copy.ws && typeof bridge.windowOpen === 'function'
            ? bridge.windowOpen('local', copy.ws)
            : app.alwaysOn && app.alwaysOn.openCopy && app.alwaysOn.openCopy();
          Promise.resolve(open).catch(fail);
        },
      }],
    });
    return;
  }
  const setup = createSetup({
    store,
    invoke: (cmd, args) => (typeof bridge.windowOpen === 'function' ? bridge.windowOpen(args.machineId, args.ws) : Promise.reject(new Error('Open a window of this computer to set this up.'))),
  });
  wb.notify(offlineFolderText(pcName, false, here), {
    severity: 'warning', timeout: 60000,
    actions: [{ label: HANDOFF_TEXTS.setUpNextTime, run: () => { setup.askLocal({ id: bridge.machine.id, name: pcName }).catch(fail); } }],
  });
}

/* ------------------------------------------------------------------ welcome page */

/**
 * installWelcome(wb, bridge) → {show(), hide(), render(), repair(id), addPc()}.
 * bridge: {
 *   machine: {id, name, local}, source: 'workspace'|'vscode', canOpenFolder?: boolean,
 *   status() → host_status|null, onStatus(fn) → off,
 *   pairDevice(), migrationRun() → {ok, detail}, migrationDecline(), migrationRevert() → {ok, detail},
 *   autostartGet() → boolean, autostartSet(on),
 *   updatesAutoGet?() → boolean, updatesAutoSet?(on),   "Check for updates automatically" (desktop app)
 *   mirrorFollowGet?() → boolean, mirrorFollowSet?(on), "Mirror folder changes from other devices"
 *                                                       (desktop app, per device)
 *   machinesList() → Machine[] (machines.json v2), machineSave(input), machineDelete(id),
 *   machineConnect(id, {probe}), openWindow(machineId, ws?, hint?) (switches this window; hint as
 *   workbench.js switchTo takes it, e.g. {copyOf} for a copy of an offline PC's folder), hasFolder?(),
 *   openFolder?(), openThroughVscode?(),
 *   backToTerminals?(),
 *   deviceName?: string, deviceId?: string,    this device's name / id on the window's PC ("open on")
 *   routeKind?: string, machineState?(), onMachineState?(fn), repair?(id), repaired?(id),
 *   relayShare(id), relaySet(p), relayMakeDefault(), forgetRemote(id), syncEnroll?(id),
 *   pcCall?(id, fn) → fn(call) against that PC (the copies: sync.mirror.set on the other computer;
 *                     the server copy: sync.web.set there),
 *   recent?() → RecentEntry[], forget?(ws),    folders of the PC (workspace.recent / .forget)
 *   openWorkspace?(ws), clone?(), newRepo?()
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
  const syncSlot = h('div', { class: 'tpw-slot' });
  const webSlot = h('div', { class: 'tpw-slot' }); // Server copy for the website (webcopy.js)
  const machinesSlot = h('div', { class: 'tpw-slot' });
  const sideCol = h('div', { class: 'tpw-col' }, migSlot, pcSlot, devicesSlot, syncSlot, webSlot, machinesSlot);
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
  let updatesAuto = null;   // "Check for updates automatically"; null = unknown
  let mirrorFollow = null;  // "Mirror folder changes from other devices"; null = unknown
  let recent = null;        // RecentEntry[] | null (not loaded)
  let recentError = '';
  let recentSeq = 0;
  let relayBusy = false;    // a relay action of the This PC card is running
  let devCard = null;       // the Devices card (devices.js), while the engine supports it
  let webCard = null;       // the Server copy card (webcopy.js), while the engine lists syncWeb
  let webRefreshAt = 0;     // its last refresh (refreshWeb)

  // PCs card + Continue (pcs.js). Its card updates in place (a half-filled Add form survives
  // re-renders); Continue, Recent and This PC (relay offers) follow its changes.
  const pcs = createPcs({
    wb, bridge,
    onChange: () => { renderContinue(); renderRecent(); renderThisPcSlot(); renderHandoff(); },
    // "Keep a copy of every project" needs the same sync key on both computers: the Upload/Get card.
    showSync: () => { if (syncSlot.firstChild) syncSlot.scrollIntoView({ block: 'nearest', behavior: 'smooth' }); },
  });
  machinesSlot.append(pcs.card());

  /* -------------------------------------------------------------- Keep working when a computer is off (2.4) */
  // Handoff spec C1 and C14 (U1): the banner at the top of this page (and above the editors while
  // the page is hidden), "While you were away", the card and "Sync problems" in windows of this
  // computer while its engine lists `handoff`; in a window of another PC only the banner line about
  // that PC (this computer's state through app.thisComputer). Texts and steps: handoff.js.
  const bannerSlot = h('div', { class: 'tpw-slot' });
  const awaySlot = h('div', { class: 'tpw-slot' });
  const hoSlot = h('div', { class: 'tpw-slot' });
  const problemsSlot = h('div', { class: 'tpw-slot' });
  startCol.prepend(bannerSlot, awaySlot);
  pcSlot.after(hoSlot, problemsSlot);
  const strip = createStrip(wb);
  const ho = { get: null, error: '', away: null, computers: 0, busy: false, here: null };
  let hoSeq = 0;
  const hoFeature = () => !!bridge.machine.local && typeof conn.has === 'function' && conn.has(HANDOFF_FEATURE);
  const hoCall = (m, p, o) => conn.request(m, p || {}, { timeout: (o && o.timeout) || 15000 });
  const hereLabel = () => (wb.app && typeof wb.app.thisComputerLabel === 'function' ? wb.app.thisComputerLabel() : 'This computer');
  const hereName = () => (wb.app && typeof wb.app.thisComputerName === 'function' ? wb.app.thisComputerName() : (bridge.machine.name || 'This computer'));
  const relayInUse = () => {
    const st = typeof bridge.status === 'function' ? bridge.status() : null;
    return !st || !st.relay || !st.relay.state || st.relay.state !== 'off';
  };

  async function loadHandoff() {
    const my = ++hoSeq;
    if (bridge.machine.local) {
      if (!hoFeature()) {
        Object.assign(ho, { get: null, error: '', away: null, computers: 0 });
        renderHandoff();
        return;
      }
      let get = null;
      let error = '';
      let away = null;
      let computers = 0;
      try { get = await hoCall('sync.handoff.get'); } catch (err) { error = errText(err); }
      try { away = await hoCall('sync.handoff.away', {}); } catch { away = null; }
      if (get && get.on !== true) {
        try {
          const r = await hoCall('devices.list', {}, { timeout: 10000 });
          computers = (r && Array.isArray(r.devices) ? r.devices : []).filter((d) => d && d.kind === 'computer').length;
        } catch { computers = 0; }
      }
      if (my !== hoSeq) return;
      Object.assign(ho, { get, error, away, computers });
    } else {
      const tc = wb.app && wb.app.thisComputer;
      let get = null;
      let mirror = null;
      if (tc && typeof tc.call === 'function') {
        try { get = await tc.call('sync.handoff.get', {}, { timeout: 15000 }); } catch { get = null; }
        if (get) { try { mirror = await tc.call('sync.mirror.get', {}, { timeout: 15000 }); } catch { mirror = null; } }
      }
      if (my !== hoSeq) return;
      ho.here = get ? { get, mirror } : null;
    }
    renderHandoff();
  }

  /** Which banner (handoff.js bannerState); null while something it needs is not known yet. */
  function bannerNow() {
    if (bridge.machine.local) {
      if (!hoFeature() || !ho.get) return null;
      if (ho.get.on === true && !pcs.mirror()) return null;
      return bannerState({
        features: [HANDOFF_FEATURE], handoff: ho.get, saved: pcs.savedPcs(), mirror: pcs.mirror(),
        computers: ho.computers, snoozed: isSnoozed(store, Date.now()), here: hereLabel(),
      });
    }
    const pc = pcs.savedPcs().find((m) => m.id === bridge.machine.id);
    if (!ho.here || !pc || (ho.here.get.on === true && !ho.here.mirror)) return null;
    return bannerState({ features: [HANDOFF_FEATURE], handoff: ho.here.get, mirror: ho.here.mirror, pc, here: hereLabel() });
  }

  function renderHandoff() {
    const b = bannerNow();
    const opts = { onSetup: (pc) => onBannerSetup(pc), onSnooze: () => { snooze(store, Date.now()); renderHandoff(); } };
    setChildren(bannerSlot, bannerNode(b, opts));
    strip.set(page.hidden ? bannerNode(b, opts) : null);
    if (!hoFeature()) { setChildren(awaySlot); setChildren(hoSlot); setChildren(problemsSlot); return; }
    const g = ho.get;
    setChildren(awaySlot, awayCard({
      away: ho.away, here: hereName(), busy: ho.busy,
      onTakeBack: (sid) => run(takeBack([sid])),
      onTakeAll: (sids) => run(takeBack(sids)),
      onOpen: () => { if (problemsSlot.firstChild) problemsSlot.scrollIntoView({ block: 'nearest', behavior: 'smooth' }); },
      onDismiss: () => run(hoCall('sync.handoff.away', { clear: true }).then(() => loadHandoff())),
    }));
    setChildren(hoSlot, handoffCard({
      get: g, error: ho.error, busy: ho.busy, asked: store.get(ASKED_KEY, []),
      onSetup: () => run(cardSetup()),
      onTurnOff: () => run(hoSet({ on: false })),
      onSpeed: (key, v) => run(hoSet({ [key]: v })),
      onLaunch: (cfg, cmd) => run(hoSet({ claudeLaunch: { ...(g && g.claudeLaunch && typeof g.claudeLaunch === 'object' ? g.claudeLaunch : {}), [cfg]: cmd } }).then(() => asked(cfg))),
      onAsked: (cfg) => asked(cfg),
    }));
    const peers = hoPeers();
    setChildren(problemsSlot, g ? problemsCard({
      problems: g.problems, pcName: peers.length === 1 ? String(peers[0].name || '') : '', peers, busy: ho.busy,
      onAction: (p, a) => run(problemAction(p, a)),
      onCopyAll: () => run(hoSet({ copyAll: true })),
    }) : null);
  }

  function asked(cfg) {
    const list = store.get(ASKED_KEY, []);
    store.set(ASKED_KEY, [...(Array.isArray(list) ? list : []).filter((x) => x !== cfg), cfg].slice(-64));
    renderHandoff();
  }

  async function hoSet(params) {
    ho.busy = true;
    renderHandoff();
    try {
      const r = await hoCall('sync.handoff.set', params, { timeout: 20000 });
      if (r && typeof r === 'object' && 'on' in r) ho.get = r;
    } finally {
      ho.busy = false;
      loadHandoff();
    }
  }

  /**
   * Take back (C11.3): sync.handoff.takeBack works on this computer's terminal of that conversation
   * (pty.list's claude.sessionId = the away card's sid, compared lowercased). A conversation without a
   * terminal here is continued from the TERMINAL panel (its "Terminals on MACBOOK" rows). Each one on its
   * own: a refusal (the services' C14 sentence, "MACBOOK is still running this conversation." …) is told
   * and the next one goes on.
   */
  async function takeBack(sids) {
    ho.busy = true;
    renderHandoff();
    try {
      let list = [];
      try { list = await hoCall('pty.list', {}); } catch { list = []; }
      const terms = Array.isArray(list) ? list.filter((t) => t && t.id != null && t.claude && typeof t.claude === 'object') : [];
      const sidOf = (t) => (typeof t.claude.sessionId === 'string' ? t.claude.sessionId.toLowerCase() : '');
      let missing = 0;
      for (const sid of sids) {
        const want = String(sid || '').toLowerCase();
        const t = want ? terms.find((x) => sidOf(x) === want) : null;
        if (!t) { missing++; continue; }
        try {
          try {
            await hoCall('sync.handoff.takeBack', { id: t.id }, { timeout: 150000 });
          } catch (err) {
            // Out of time: the services go on. The same call again waits for the first one and gets
            // its answer or its error (retry), so nothing is downloaded twice.
            if (!stillWorking(err)) throw err;
            await hoCall('sync.handoff.takeBack', { id: t.id, retry: true }, { timeout: 150000 });
          }
        } catch (err) {
          // Out of time again: it may be back here already (its lease is this computer's).
          if (!(stillWorking(err) && await leaseMineNow(t.id))) wb.notify(errText(err), { severity: 'warning' });
          // data.notes: what the install did before the resume failed (a copy that was saved).
          const d = err && err.data && typeof err.data === 'object' ? err.data : {};
          for (const n of noteTexts(notesOf(d))) wb.notify(n, { severity: 'info' });
        }
      }
      if (missing) wb.notify(HANDOFF_TEXTS.noTerminalHere, { severity: 'info' });
    } finally {
      ho.busy = false;
      loadHandoff();
    }
  }

  /** sync.handoff.leases again: true when terminal `id`'s conversation is this computer's now. */
  async function leaseMineNow(id) {
    try { return leaseIsMine(await hoCall('sync.handoff.leases', {}, { timeout: 15000 }), id); } catch { return false; }
  }

  /** sync.handoff.get peers (this computer's view of the others), objects only. */
  function hoPeers() {
    const g = ho.get;
    return g && Array.isArray(g.peers) ? g.peers.filter((p) => p && typeof p === 'object') : [];
  }

  /**
   * A Sync problems button (contract §7): Open, Sign in and Details here; Follow <PC> = sync.auto
   * {follow:true} on the project's link; Copy, Make it again (copy on a worktree row), Try again (retry)
   * and Remove here (after the question) = sync.handoff.fix {action, machineId, entry} (rows without
   * them: nothing). The list follows on sync.handoff.changed / sync.mirror.changed.
   */
  async function problemAction(p, action) {
    const proj = p && p.project && typeof p.project === 'object' ? p.project : null;
    if (action === 'open') { if (proj && proj.ws && typeof bridge.openWorkspace === 'function') await bridge.openWorkspace(proj.ws); return; }
    if (action === 'signin') { await wb.commands.run('termpocket.github.addToken'); return; }
    if (action === 'details') { await wb.dialog({ message: HANDOFF_TEXTS.problemsTitle, detail: String((p && p.text) || ''), buttons: ['OK'], type: 'info' }); return; }
    let call = null;
    if (action === 'follow') {
      if (!proj || typeof proj.ws !== 'string' || !proj.ws) return;
      call = () => conn.request('sync.auto', { ws: proj.ws, root: (typeof proj.top === 'string' && proj.top) || undefined, follow: true }, { timeout: 150000 });
    } else if (action === 'copy' || action === 'retry' || action === 'remove') {
      const machineId = p && typeof p.machineId === 'string' ? p.machineId : '';
      const entry = p && typeof p.entry === 'string' ? p.entry : '';
      if (!machineId || !entry) return;
      if (action === 'remove' && await wb.dialog(removeHereDialog(p, { peers: hoPeers() })) !== 0) return;
      call = () => hoCall('sync.handoff.fix', { action, machineId, entry }, { timeout: 30000 });
    } else return;
    ho.busy = true;
    renderHandoff();
    try {
      await call();
    } finally {
      ho.busy = false;
      loadHandoff();
    }
  }

  /** The PC's setup (C1 steps 1-5) in this window; the code dialog shows the safe line. */
  async function startPcSetup() {
    if (!bridge.machine.local || !wb.app.syncKey || ho.busy) return;
    ho.busy = true;
    renderHandoff();
    try {
      const r = await runPcSetup({
        wb,
        deps: { call: hoCall, syncKey: wb.app.syncKey, hasRelay: relayInUse, here: hereLabel(), store },
        getSafe: async () => { const g = await hoCall('sync.handoff.get'); return g ? safeText(g.publish, g.speed) : ''; },
      });
      if (r && r.ok) loadSync();
    } finally {
      ho.busy = false;
      loadHandoff();
    }
  }

  /** The Mac's setup for the saved PC `id` (C1 showMacSetup), in this window of this computer. */
  async function openMacSetup(id) {
    if (!pcs.savedPcs().some((m) => m.id === id)) await pcs.refresh({ force: true });
    const pc = pcs.savedPcs().find((m) => m.id === id);
    const deps = pc ? pcs.setupDeps(id) : null;
    if (!pc || !deps) { wb.notify('That PC is not saved on this computer.', { severity: 'warning' }); return; }
    show();
    showMacSetup({
      wb, deps, pc, here: hereLabel(),
      onCopyOnly: () => pcs.copyOnly(id),
      onDone: () => { loadHandoff(); pcs.refresh({ force: true }); loadSync(); },
    });
  }

  function onBannerSetup(pc) {
    if (!pc) { run(startPcSetup()); return; }
    if (bridge.machine.local) { run(openMacSetup(pc.id)); return; }
    // A window of another PC never takes the code: a window of this computer opens the setup.
    const setup = createSetup({
      store,
      invoke: (cmd, args) => (typeof bridge.windowOpen === 'function' ? bridge.windowOpen(args.machineId, args.ws) : Promise.reject(new Error('Open a window of this computer to set this up.'))),
    });
    run(setup.askLocal(pc));
  }

  /** The card's [Set up]: a saved PC on this computer (the Mac's dialog), or this computer's code. */
  async function cardSetup() {
    const list = pcs.savedPcs();
    if (!list.length) return startPcSetup();
    const items = [
      ...list.map((m) => ({ label: `Set up ${m.name} on ${inSentence(hereLabel())}`, value: m })),
      { label: 'Show the sync code of this computer', value: null },
    ];
    const it = await wb.quickPick(items, { placeholder: HANDOFF_TEXTS.cardTitle });
    if (!it) return undefined;
    return it.value ? openMacSetup(it.value.id) : startPcSetup();
  }

  /** The setup flag of a window of another PC (≤ 2 min old): open the Mac's dialog here. */
  function takeFlag() {
    if (!bridge.machine.local) return;
    const id = takeSetupFlag(store, Date.now());
    if (id) run(openMacSetup(id));
  }
  if (bridge.machine.local) {
    window.addEventListener('focus', takeFlag);
    setTimeout(takeFlag, 0);
  }

  const hasEditors = () => { try { return wb.editors.tabs().length > 0; } catch { return false; } };
  function sync() {
    const on = forced || !hasEditors();
    const wasHidden = page.hidden;
    page.hidden = !on;
    closeBtn.hidden = !hasEditors();
    if (wasHidden && on) { pcs.refresh(); loadSync(); refreshWeb(); loadHandoff(); }
    if (wasHidden !== page.hidden) renderHandoff(); // the banner moves between this page and the strip
  }
  function show() { forced = true; render(); sync(); loadSync(); refreshWeb(); }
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
    // 2.4 (D11): a window of a PC that is off says so, not "Update TermPocket to open folders".
    const ms = !bridge.machine.local && typeof bridge.machineState === 'function' ? bridge.machineState() : null;
    const soon = ms && ms.state === 'offline' ? offSinceText(bridge.machine.name || 'The PC', ms.since) : FOLDER_SOON;
    setChildren(startSlot,
      h('h2', null, 'Start'),
      h('ul', { class: 'tpw-list' },
        entry('terminal', 'New Terminal', 'A shell on the PC that keeps running when this window closes', () => wb.commands.run('workbench.action.terminal.new')),
        entry('folder-opened', 'Open Folder…', can ? null : soon, () => run(bridge.openFolder && bridge.openFolder()),
          { disabled: !can || !bridge.openFolder, title: can ? null : (soon === FOLDER_SOON ? `${FOLDER_SOON} ${FOLDER_SOON_DETAIL}` : soon) }),
        can && bridge.clone ? entry('source-control', 'Clone Repository…', 'git clone in a terminal of the PC', () => run(bridge.clone())) : null,
        can && bridge.newRepo && repoSupported(conn)
          ? entry(hasCodicon('repo') ? 'repo' : 'source-control', 'New Repository…', 'A new folder with Git, also on GitHub if you like', () => run(bridge.newRepo()))
          : null,
        vscodeSource
          ? (bridge.backToTerminals ? entry('vm', 'Back to This PC\'s Terminals', 'Leave the VS Code window and show all terminals of the PC', () => bridge.backToTerminals()) : null)
          : (bridge.openThroughVscode ? entry('window', 'Open through a VS Code Window…', 'Folders, files and Source Control of a VS Code window on the PC (needs the TermPocket extension)', () => bridge.openThroughVscode()) : null)),
      bridge.machine.local ? null : machineLine());
  }
  /** A window of another PC: "This window is connected to WINDOWS-PC.", or (2.4, D11) "WINDOWS-PC is off since 12:40." */
  function machineLine() {
    const ms = typeof bridge.machineState === 'function' ? bridge.machineState() : null;
    if (ms && ms.state === 'offline') return h('p', { class: 'tpw-note' }, offSinceText(bridge.machine.name || 'The PC', ms.since));
    return h('p', { class: 'tpw-note' }, 'This window is connected to ', h('b', null, bridge.machine.name || 'another PC'), '.');
  }
  if (typeof bridge.onMachineState === 'function') bridge.onMachineState(() => { if (!page.hidden) renderStart(); });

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
  /** Terminals of the folder that ended with a restart of the PC (pty2: workspace.recent terminals.dormant). */
  const dormantTerminals = (e) => (e.terminals && Number(e.terminals.dormant)) || 0;
  function recentRow(e) {
    const path = (Array.isArray(e.roots) && e.roots[0]) || '';
    const others = otherDevices(e);
    const live = liveTerminals(e);
    const dormant = dormantTerminals(e);
    const notes = [];
    if (e.missing) notes.push('folder not found');
    if (others.length) notes.push(`open on ${others.join(', ')}`);
    if (live) notes.push(`${live} terminal${live === 1 ? '' : 's'} running`);
    if (dormant) notes.push(`${dormant} terminal${dormant === 1 ? '' : 's'} to restart`);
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
    // appendChildren, not card.append: computerCodeBox() / updatesBox() may be null (append would show "null").
    appendChildren(card, [h('div', { class: 'tpw-actions' },
      button('Pair a device…', { primary: true, disabled: st.engine !== 'running' && st.engine !== 'legacy',
        title: st.engine === 'running' || st.engine === 'legacy' ? 'Show a pairing code (and its QR code) for a phone or another computer' : 'TermPocket is not running',
        onClick: () => run(bridge.pairDevice()) }),
      syncAvailable() && engineHasDevices()
        ? button('Pair a computer…', { disabled: st.engine !== 'running' || pairingComputer,
          title: 'A 38-character code for another computer with the TermPocket app: the pairing and your sync key (Upload/Get) in one',
          onClick: () => run(pairComputer()) })
        : null),
    computerCodeBox(),
    h('label', { class: 'tpw-check' }, autostartBox, h('span', null, 'Start TermPocket when I sign in (keeps phone access and terminals available)')),
    updatesBox(),
    mirrorBox()]);
    return card;
  }

  /** "Mirror folder changes from other devices" (desktop app only: bridge.mirrorFollowSet; per device). */
  function mirrorBox() {
    if (typeof bridge.mirrorFollowSet !== 'function') return null;
    const box = h('input', {
      type: 'checkbox', checked: mirrorFollow !== false, disabled: mirrorFollow === null,
      onChange: async (e) => {
        const want = !!e.currentTarget.checked;
        try { await bridge.mirrorFollowSet(want); mirrorFollow = want; } catch (err) { mirrorFollow = !want; wb.notify(`Could not change “Mirror folder changes”: ${errText(err)}`, { severity: 'error' }); }
        render();
      },
    });
    return h('label', { class: 'tpw-check' }, box, h('span', null, 'Mirror folder changes from other devices (open the folder your phone, Mac or PC switches to)'));
  }

  /** "Check for updates automatically" (desktop app only: bridge.updatesAutoSet). */
  function updatesBox() {
    if (typeof bridge.updatesAutoSet !== 'function') return null;
    const box = h('input', {
      type: 'checkbox', checked: updatesAuto !== false, disabled: updatesAuto === null,
      onChange: async (e) => {
        const want = !!e.currentTarget.checked;
        try { await bridge.updatesAutoSet(want); updatesAuto = want; } catch (err) { updatesAuto = !want; wb.notify(`Could not change “Check for updates automatically”: ${errText(err)}`, { severity: 'error' }); }
        render();
      },
    });
    return h('label', { class: 'tpw-check' }, box, h('span', null, 'Check for updates automatically (TermPocket asks before it restarts to update)'));
  }

  /* -------------------------------------------------------------- Pair a computer… (M4 §12.7) */
  let computerCode = null;   // {code, expiresAt, withSync} while shown
  let computerTimer = 0;
  let pairingComputer = false;
  /** pair.begin + the sync code → the 38-character computer code (10 without a sync key). */
  async function pairComputer() {
    if (pairingComputer) return;
    pairingComputer = true;
    renderThisPcSlot();
    try {
      let sync = null;
      let key = null;
      let viaHandoff = false;
      // 2.4 (C1): with "Keep working when a computer is off" not on yet, the same consent line comes
      // first and the code makes a full setup (the decision, the key, on).
      if (hoFeature() && !(ho.get && ho.get.on === true)) {
        const r = await createSetup({ call: hoCall, syncKey: wb.app.syncKey, hasRelay: relayInUse, ask: handoffAsk(wb), store }).pcSetup();
        if (r.cancelled) return;
        if (!r.ok) throw new Error(r.text);
        sync = r.code || null;
        viaHandoff = true;
        loadSync();
        loadHandoff();
      } else {
        try { key = await wb.app.syncKey.status(); } catch (err) { key = { state: 'error', detail: errText(err) }; }
      }
      if (viaHandoff) {
        // the key is set up above
      } else if (key && key.state === 'set') {
        sync = (await wb.app.syncKey.code()).code;
      } else if (key && key.state === 'locked') {
        throw new Error('The sync key is locked: allow TermPocket in the keychain, then try again.');
      } else {
        const damaged = key && key.state === 'error';
        const i = await wb.dialog({
          message: damaged ? 'The sync key on this computer cannot be read.' : 'Create a sync key for Upload/Get?',
          detail: damaged
            ? 'The other computer gets the pairing only. Fix the key in Welcome › Upload/Get (enter the sync code again) to give it Upload/Get.'
            : 'The computer code carries your sync key, so the other computer can Upload and Get with this PC. Without a key it gets the pairing only.',
          buttons: damaged ? ['Pair without Upload/Get', 'Cancel'] : ['Create Sync Key', 'Pair without Upload/Get', 'Cancel'],
          type: 'info', cancelId: damaged ? 1 : 2,
        });
        if (damaged ? i !== 0 : i !== 0 && i !== 1) return;
        if (!damaged && i === 0) {
          sync = (await wb.app.syncKey.create()).code;
          loadSync();
        }
      }
      const b = await conn.request('pair.begin', {}, { timeout: 10000 });
      const pair = splitCode(b && b.code).pair;
      if (!pair) throw new Error('TermPocket did not make a pairing code: try again.');
      const syncPart = sync ? normalizeAnyCode(sync) : null;
      const expiresAt = Number(b.expiresAt) > Date.now() ? Number(b.expiresAt) : Date.now() + 10 * 60 * 1000;
      computerCode = { code: syncPart ? pair + syncPart : pair, expiresAt, withSync: !!syncPart };
      clearTimeout(computerTimer);
      // On expiry the code (and the sync key in it) is dropped from this page, not only hidden.
      computerTimer = setTimeout(() => {
        if (computerCode) computerCode = { ...computerCode, code: '' };
        renderThisPcSlot();
      }, Math.max(0, Math.min(expiresAt - Date.now() + 200, 11 * 60 * 1000)));
    } finally {
      pairingComputer = false;
      renderThisPcSlot();
    }
  }
  function computerCodeBox() {
    const c = computerCode;
    if (!c) return null;
    const expired = !c.code || Date.now() >= c.expiresAt;
    const until = new Date(c.expiresAt);
    const hhmm = `${String(until.getHours()).padStart(2, '0')}:${String(until.getMinutes()).padStart(2, '0')}`;
    const shown = c.withSync ? formatComputerCode(c.code) : `${c.code.slice(0, 5)}-${c.code.slice(5)}`;
    return h('div', { class: ['tpw-offer', 'tpw-computer-code'] },
      h('div', { class: 'tpw-sub-h' }, 'Pair a computer'),
      expired
        ? h('p', { class: 'tpw-result tone-warn' }, 'This code has expired: make a new one.')
        : h('div', { class: 'tpw-code-big', 'aria-label': 'Computer pairing code' }, shown),
      expired ? null : h('p', null, c.withSync
        ? 'On the other computer: Welcome › PCs › Add a PC, type your relay\'s address and this code. The last 28 characters are your sync key: they never leave that computer.'
        : 'On the other computer: Welcome › PCs › Add a PC, type your relay\'s address and this code.'),
      expired ? null : h('p', { class: 'tpw-note' }, `Valid until ${hhmm}, once. This PC asks before the computer is added.`),
      h('div', { class: 'tpw-actions' },
        button('New code', { onClick: () => run(pairComputer()) }),
        expired ? null : button('Copy', { onClick: () => run(copyText(shown).then((ok) => { if (!ok) wb.notify('Copy failed', { severity: 'error' }); })) }),
        button('Hide', { onClick: () => { computerCode = null; clearTimeout(computerTimer); renderThisPcSlot(); } })));
  }

  /* -------------------------------------------------------------- Upload/Get (M4 §12.7) */
  // The sync key lives in this computer's keychain (wb.app.syncKey, Tauri); the server credentials in
  // the engine (syncnet.*, this PC's own socket). Only in windows of this computer.
  const syncUi = {
    key: null, server: null, devices: null, devicesError: '', error: '', loading: false, busy: false, pcs: [],
    reveal: null, entering: false, enterError: '', note: null, seq: 0,
  };
  let syncCodeInput = null; // the Enter sync code field while that form is open
  const syncAvailable = () => bridge.machine.local && !!(wb.app && wb.app.syncKey)
    && !!(conn.info && Array.isArray(conn.info.features) && conn.info.features.includes('sync'));
  const syncnet = (m, p = {}, timeout = 15000) => conn.request(m, p, { timeout });
  const mbOf = (n) => Math.max(0, Math.round((Number(n) || 0) / 1048576));

  /** Reads the key and the server while the page is shown (a keychain read can prompt on macOS). */
  async function loadSync() {
    if (!syncAvailable() || page.hidden) { renderSync(); return; }
    const my = ++syncUi.seq;
    syncUi.loading = true;
    renderSync();
    let key = null;
    let server = null;
    let devices = null;
    let devicesError = '';
    let error = '';
    try { key = await wb.app.syncKey.status(); } catch (err) { key = { state: 'error', detail: errText(err) }; }
    try { server = await syncnet('syncnet.status'); } catch (err) { error = errText(err); }
    if (server && server.state === 'ok') {
      try {
        const r = await syncnet('syncnet.devices');
        devices = r && Array.isArray(r.devices) ? r.devices : [];
      } catch (err) { devicesError = errText(err); }
    }
    let pcsList = [];
    if (server && (server.state === 'none' || server.state === 'revoked')) pcsList = await savedPcs().catch(() => []);
    if (my !== syncUi.seq) return;
    Object.assign(syncUi, { key, server, devices, devicesError, error, loading: false, pcs: pcsList });
    renderSync();
    renderThisPcSlot();
  }

  /** Run a card action: busy while it runs, errors under the card, then reload. */
  async function syncAct(fn, { reload = true } = {}) {
    if (syncUi.busy) return;
    syncUi.busy = true;
    syncUi.note = null;
    renderSync();
    try {
      await fn();
    } catch (err) {
      syncUi.note = { tone: 'err', text: errText(err) };
    } finally {
      syncUi.busy = false;
      renderSync();
      if (reload) loadSync();
    }
  }

  function revealCode(code) {
    syncUi.reveal = { code: String(code || '') };
    renderSync();
  }

  async function turnOnSync() {
    if (syncUi.server && syncUi.server.state === 'ok') {
      let list = syncUi.devices;
      try { const r = await syncnet('syncnet.devices'); list = r && Array.isArray(r.devices) ? r.devices : list; } catch { /* use what we have */ }
      if ((Array.isArray(list) ? list : []).some((d) => d && !d.you && !isBrowserDevice(d) && typeof d.kid === 'string' && d.kid)) {
        const i = await wb.dialog({
          message: 'Your other PCs already use a sync key.',
          detail: 'Enter its sync code (shown on that PC in Welcome › Upload/Get › Show sync code).',
          buttons: ['Enter Sync Code…', 'Cancel'], type: 'info', cancelId: 1,
        });
        if (i === 0) { syncUi.entering = true; syncUi.enterError = ''; }
        return;
      }
    }
    const r = await wb.app.syncKey.create();
    revealCode(r && r.code);
  }

  async function setSyncCode(text) {
    const { sync } = splitCode(text);
    if (!sync) {
      const n = (normalizeAnyCode(text) || '').length;
      syncUi.enterError = n && n !== 28 ? `That sync code is not complete (28 characters; this one has ${n}).` : 'Enter the 28-character sync code of your other PC.';
      renderSync();
      return;
    }
    const k = syncUi.key;
    if (k && (k.state === 'set' || k.state === 'error')) {
      const i = await wb.dialog({
        message: 'Replace this computer\'s sync key?',
        detail: 'Uploads made with the old key can no longer be read here.',
        buttons: ['Replace Key', 'Cancel'], type: 'warning', cancelId: 1,
      });
      if (i !== 0) return;
    }
    await syncAct(async () => {
      try {
        const r = await wb.app.syncKey.set(sync);
        syncUi.entering = false;
        syncUi.enterError = '';
        syncUi.note = { tone: 'ok', text: `Sync key set: ${kidText(r && r.kid)}.` };
      } catch (err) {
        syncUi.enterError = errText(err); // the host's text ("… has a typo …") verbatim
      }
    });
  }

  async function rotateSyncKey() {
    // The server copy: the website's changes that no computer has applied yet become copies here first.
    const waiting = rotatePendingText(await webPending(conn));
    const i = await wb.dialog({
      message: 'Rotate the sync key?',
      detail: `A new key makes every upload on your server unreadable and clears it. Each of your other computers then needs the new sync code.${waiting ? ` ${waiting}` : ''}`,
      buttons: ['Rotate Key', 'Cancel'], type: 'warning', cancelId: 1,
    });
    if (i !== 0) return;
    await syncAct(async () => {
      const r = await wb.app.syncKey.rotate();
      syncUi.reveal = { code: r && r.code };
    });
  }

  async function forgetSyncKey() {
    const i = await wb.dialog({
      message: 'Forget the sync key on this computer?',
      detail: 'Upload and Get stop here until you enter the sync code again. Your other computers keep their key.',
      buttons: ['Forget', 'Cancel'], type: 'warning', cancelId: 1,
    });
    if (i !== 0) return;
    await syncAct(async () => {
      await wb.app.syncKey.forget();
      syncUi.reveal = null;
    });
  }

  /** The other PCs saved on this computer (the candidates for "Use DESKTOP-PC's server"). */
  async function savedPcs() {
    const list = await bridge.machinesList();
    return (Array.isArray(list) ? list : []).filter((m) => m && typeof m.id === 'string' && m.id !== 'local' && m.local !== true);
  }
  /** "Use DESKTOP-PC's server": enrol this computer through a saved PC, then syncnet.set. */
  async function useOtherServer() {
    const pcsList = await savedPcs();
    if (!pcsList.length) { syncUi.note = { tone: 'warn', text: 'Add your other PC first (PCs › Add a PC), then use its server.' }; return; }
    let pick = pcsList[0];
    if (pcsList.length > 1) {
      const it = await wb.quickPick(pcsList.map((m) => ({ label: String(m.name || 'A PC'), value: m })), { placeholder: 'Use the server of which PC?' });
      pick = it && it.value;
      if (!pick) return;
    }
    const cred = await bridge.syncEnroll(pick.id);
    await syncnet('syncnet.set', { url: cred.url, id: cred.id, secret: cred.secret }, 20000);
    syncUi.note = { tone: 'ok', text: `This computer now uses ${pick.name || 'that PC'}'s server for Upload/Get.` };
  }

  const relayOnHere = () => {
    const st = bridge.status();
    return !!(st && st.relay && st.relay.state && st.relay.state !== 'off');
  };

  async function setUpServer() {
    if (relayOnHere()) {
      const r = await syncnet('syncnet.ensure', {}, 30000);
      if (r && r.state === 'ok') { syncUi.note = { tone: 'ok', text: 'Upload/Get uses this PC\'s relay.' }; return; }
      const others = await savedPcs().catch(() => []);
      if (!others.length) {
        const why = r && typeof r.state === 'string' && r.state !== 'ok' ? ` (server: ${r.state}${typeof r.detail === 'string' && r.detail ? `, ${r.detail}` : ''})` : '';
        syncUi.note = { tone: 'warn', text: `This PC's relay could not be set up for Upload/Get${why}.` };
        return;
      }
    }
    await useOtherServer();
  }

  async function testUploadSize() {
    const r = await syncnet('syncnet.status', { probeSize: true }, 70000);
    const p = r && r.probe;
    if (p === 'ok') syncUi.note = { tone: 'ok', text: `Test upload: ok (${Math.round((Number(r.limits && r.limits.obj) || 1048576) / 1024)} KB went through).` };
    else if (p === 'too-big') syncUi.note = { tone: 'err', text: 'Your server\'s proxy refuses 1 MB uploads: set SYNC_MAX_OBJ=524288 on the relay (docs/relay.md).' };
    else syncUi.note = { tone: 'err', text: `The test upload failed${r && r.state && r.state !== 'ok' ? ` (server: ${r.state})` : ''}.` };
  }

  async function removeSyncDevice(d) {
    if (isBrowserDevice(d)) { await removeBrowserDevice(d); return; }
    const name = String(d.name || 'That computer');
    const i = await wb.dialog({
      message: `Remove ${name} from Upload/Get?`,
      detail: `${name} can no longer Upload or Get. To be safe, also rotate the sync key.`,
      buttons: ['Remove', 'Cancel'], type: 'warning', cancelId: 1,
    });
    if (i !== 0) return;
    await syncAct(() => syncnet('syncnet.remove', { id: d.id }));
  }

  /** A browser of the server copy: syncnet.webRemove (also drops this computer's record of it), else syncnet.remove. */
  async function removeBrowserDevice(d) {
    const name = String(d.name || 'That browser');
    const i = await wb.dialog({
      message: `Remove ${name} from the server copy?`,
      detail: 'It can no longer open the copy of your projects on your server.',
      buttons: ['Remove', 'Cancel'], type: 'warning', cancelId: 1,
    });
    if (i !== 0) return;
    await syncAct(async () => {
      if (webAvailable()) await removeWebBrowser(conn, d.id);
      else await syncnet('syncnet.remove', { id: d.id });
      syncUi.note = { tone: 'warn', text: `${name} was removed. ${REMOVED_TEXT}` };
      refreshWeb({ force: true });
    });
  }

  function renderSync() {
    if (!syncAvailable()) { setChildren(syncSlot); return; }
    const u = syncUi;
    const busy = u.busy;
    const card = h('section', { class: ['tpw-card', 'tpw-sync'] }, h('h2', null, 'Upload/Get'));
    const k = u.key;
    const kid = k && k.state === 'set' && typeof k.kid === 'string' ? k.kid.toLowerCase() : null;
    // Other keys first: uploads this computer cannot read.
    if (kid && Array.isArray(u.devices)) {
      for (const d of u.devices) {
        // A browser of the server copy with another key: the website asks for the new code itself.
        if (!d || d.you || isBrowserDevice(d) || typeof d.kid !== 'string' || !d.kid || d.kid.toLowerCase() === kid) continue;
        const name = String(d.name || 'another computer');
        card.append(statusRow('warning', 'warn', `Uploads from ${name} use a different sync key. Enter ${name}'s sync code here.`));
      }
    }
    // Key
    if (!k) card.append(statusRow('sync', 'off', 'Sync key: checking…'));
    else if (k.state === 'set') card.append(statusRow('lock', 'ok', `Sync key: ${kidText(kid)} (set)`));
    else if (k.state === 'locked') card.append(statusRow('lock', 'warn', 'Sync key: locked — allow TermPocket in the keychain.'));
    else if (k.state === 'error') card.append(statusRow('error', 'err', `Sync key: cannot be read${k.detail ? ` (${k.detail})` : ''}. Enter the sync code again.`));
    else card.append(statusRow('circle-large-outline', 'off', 'Sync key: none on this computer. Upload and Get send your files encrypted through your server.'));
    const keyActs = [];
    if (k && k.state === 'set') {
      keyActs.push(
        button('Show sync code', { disabled: busy, onClick: () => syncAct(async () => { const r = await wb.app.syncKey.code(); u.reveal = { code: r && r.code }; }, { reload: false }) }),
        button('Enter sync code…', { disabled: busy, onClick: () => { u.entering = true; u.enterError = ''; renderSync(); } }),
        button('Rotate sync key…', { disabled: busy, onClick: () => rotateSyncKey() }),
        button('Forget on this computer', { disabled: busy, onClick: () => forgetSyncKey() }));
    } else if (k && k.state === 'locked') {
      keyActs.push(button('Try again', { disabled: busy, onClick: () => loadSync() }));
    } else if (k) {
      keyActs.push(
        button('Turn on Upload/Get', { primary: true, disabled: busy, onClick: () => syncAct(() => turnOnSync()) }),
        button('Enter sync code…', { disabled: busy, onClick: () => { u.entering = true; u.enterError = ''; renderSync(); } }));
    }
    if (keyActs.length) card.append(h('div', { class: 'tpw-actions' }, ...keyActs));
    if (u.reveal && u.reveal.code) {
      const shown = formatSyncCode(u.reveal.code);
      card.append(h('div', { class: ['tpw-offer', 'tpw-sync-reveal'] },
        h('div', { class: 'tpw-sub-h' }, 'Sync code'),
        h('div', { class: 'tpw-code-big', 'aria-label': 'Sync code' }, shown),
        h('p', null, 'Type it on your other computers: Welcome › Upload/Get › Enter sync code. Anyone with this code and access to your server can read your uploads.'),
        h('div', { class: 'tpw-actions' },
          button('Copy', { onClick: () => run(copyText(shown).then((ok) => { if (!ok) wb.notify('Copy failed', { severity: 'error' }); })) }),
          button('Hide', { onClick: () => { u.reveal = null; renderSync(); } }))));
    }
    if (u.entering) {
      // One input for the whole time the form is open: re-renders (status events) keep what is typed.
      if (!syncCodeInput) {
        syncCodeInput = h('input', {
          type: 'text', class: ['tpw-input', 'tpw-code'], autocomplete: 'off', spellcheck: false, autocapitalize: 'characters',
          maxlength: '80', placeholder: 'Sync code (XXXX-XXXX-XXXX-XXXX-XXXX-XXXX-XXXX)', 'aria-label': 'Sync code',
        });
        syncCodeInput.spellcheck = false;
        const fresh = syncCodeInput;
        requestAnimationFrame(() => { if (fresh.isConnected) fresh.focus(); });
      }
      const input = syncCodeInput;
      const form = h('form', { class: 'tpw-form', onSubmit: (e) => { e.preventDefault(); run(setSyncCode(input.value)); } },
        h('div', { class: 'tpw-sub-h' }, 'Enter sync code'),
        input,
        u.enterError ? h('p', { class: ['tpw-result', 'tone-err'] }, u.enterError) : null,
        h('div', { class: 'tpw-actions' },
          h('button', { type: 'submit', class: ['wb-btn', 'primary', 'small'], disabled: busy }, 'Set Key'),
          button('Cancel', { onClick: () => { u.entering = false; u.enterError = ''; renderSync(); } })),
        h('p', { class: 'tpw-note' }, 'Shown on your other PC in Welcome › Upload/Get › Show sync code. It stays on this computer (in its keychain).'));
      card.append(form);
    } else {
      syncCodeInput = null;
    }
    // Server
    const srv = u.server;
    card.append(h('div', { class: 'tpw-sub-h' }, 'Server'));
    const srvActs = [];
    if (!srv) {
      card.append(u.error ? statusRow('error', 'err', `Server: ${u.error}`) : statusRow('sync', 'off', 'Server: checking…'));
    } else if (srv.state === 'ok') {
      const used = Number(srv.quota) > 0 ? ` (${mbOf(srv.used)} MB of ${mbOf(srv.quota)} MB used${Number(srv.ttlDays) > 0 ? `, uploads kept ${Number(srv.ttlDays)} days` : ''})` : '';
      card.append(statusRow('check', 'ok', `Server: ready${used}`));
      srvActs.push(button('Test upload size', { disabled: busy, onClick: () => syncAct(() => testUploadSize(), { reload: false }) }));
    } else if (srv.state === 'none') {
      card.append(statusRow('circle-large-outline', 'off', 'Server: not set up'));
      if (relayOnHere()) srvActs.push(button('Use this PC\'s relay', { primary: true, disabled: busy, onClick: () => syncAct(() => setUpServer()) }));
      srvActs.push(button(u.pcs.length === 1 ? `Use ${String(u.pcs[0].name || 'that PC')}'s server` : 'Use another PC\'s server…', {
        disabled: busy, title: 'Set this computer up on the server of a PC you added under PCs', onClick: () => syncAct(() => useOtherServer()),
      }));
    } else if (srv.state === 'old') {
      card.append(statusRow('warning', 'warn', 'Server: update the relay to 1.2 (docs/relay.md)'));
    } else if (srv.state === 'off') {
      card.append(statusRow('warning', 'warn', 'Server: Upload/Get is turned off on your relay (docs/relay.md)'));
    } else if (srv.state === 'revoked') {
      card.append(statusRow('error', 'err', 'Server: this computer was removed from Upload/Get'));
      srvActs.push(button('Set up again', { disabled: busy, onClick: () => syncAct(async () => { await syncnet('syncnet.forget', {}, 10000); await setUpServer(); }) }));
    } else if (srv.state === 'unreachable') {
      card.append(statusRow('error', 'err', 'Server: cannot be reached right now'));
      srvActs.push(button('Check again', { disabled: busy, onClick: () => loadSync() }));
    } else {
      card.append(statusRow('info', 'off', `Server: ${srv.state || 'unknown'}`));
    }
    if (srvActs.length) card.append(h('div', { class: 'tpw-actions' }, ...srvActs));
    // Sync devices
    if (Array.isArray(u.devices) && u.devices.length) {
      card.append(h('div', { class: 'tpw-sub-h' }, 'Sync devices'));
      const rows = u.devices.filter(Boolean).map((d) => {
        const browser = isBrowserDevice(d);
        const name = String(d.name || (browser ? 'A browser' : d.machineId) || 'A computer');
        const notes = [];
        if (browser) {
          // "browser · key bdf3 01ef · seen 2 h ago": a browser that opens the server copy (relay 1.4).
          notes.push('browser');
          if (typeof d.kid === 'string' && d.kid) notes.push(kidText(d.kid));
          if (Number(d.lastSeen) > 0) notes.push(`seen ${agoText(Number(d.lastSeen))}`);
        } else {
          if (d.you) notes.push('this computer');
          else if (Number(d.lastSeen) > 0) notes.push(`seen ${agoText(Number(d.lastSeen))}`);
          if (typeof d.kid === 'string' && d.kid) notes.push(!kid ? `uses ${kidText(d.kid)}` : d.kid.toLowerCase() === kid ? 'same key ✓' : 'different key');
          else notes.push('no key yet');
        }
        let tail = null;
        // A computer may remove any browser device on relay 1.4 (syncnet.webRemove).
        if (!d.you && (d.removable || (browser && webAvailable()))) tail = button('Remove', { disabled: busy, onClick: () => removeSyncDevice(d) });
        else if (!d.you) tail = h('span', { class: 'tpw-note tpw-sync-hint' }, 'remove it on the PC that has your relay key');
        return h('li', { class: 'tpw-sync-device' },
          ci(d.you ? 'vm' : browser ? 'window' : 'remote'),
          h('span', { class: 'tpw-entry-text' }, h('span', { class: 'tpw-entry-label' }, name), h('span', { class: 'tpw-entry-sub' }, notes.join(' · '))),
          tail);
      });
      card.append(h('ul', { class: 'tpw-list tpw-sync-devices' }, ...rows));
    } else if (u.devicesError) {
      card.append(h('p', { class: 'tpw-note' }, `Sync devices: ${u.devicesError}`));
    }
    if (u.note) card.append(h('p', { class: ['tpw-result', `tone-${u.note.tone}`] }, u.note.text));
    if (u.loading && !busy) card.append(h('p', { class: 'tpw-note' }, 'Checking…'));
    setChildren(syncSlot, card);
  }
  function renderThisPcSlot() {
    if (!bridge.machine.local) { setChildren(pcSlot); return; }
    setChildren(pcSlot, renderThisPc(bridge.status()));
  }

  /* -------------------------------------------------------------- Server copy for the website (webcopy.js) */
  // Only in windows of this computer, while its TermPocket lists syncWeb (always-on step 3).
  const webAvailable = () => bridge.machine.local
    && !!(conn.info && Array.isArray(conn.info.features) && conn.info.features.includes(WEB_FEATURE));
  /** Read the card's status again while the page is shown (at most once a second unless forced). */
  function refreshWeb({ force = false } = {}) {
    if (!webCard || page.hidden) return;
    if (!force && Date.now() - webRefreshAt < 1000) return;
    webRefreshAt = Date.now();
    webCard.refresh().catch((err) => console.warn('[termpocket] server copy', errText(err)));
  }
  function renderWeb() {
    if (!webAvailable()) {
      if (webCard) {
        try { webCard.dispose(); } catch { /* ignore */ }
        webCard = null;
      }
      setChildren(webSlot);
      return;
    }
    if (webCard) return; // it updates in place
    try {
      webCard = createWebCopy({
        wb, conn, bridge,
        isShown: () => !page.hidden,
        // After a browser was removed: "To lock it out for good, rotate the sync key." (Upload/Get)
        onRotate: syncAvailable()
          ? () => { requestAnimationFrame(() => { if (syncSlot.isConnected) syncSlot.scrollIntoView({ block: 'nearest', behavior: 'smooth' }); }); return rotateSyncKey(); }
          : null,
      });
    } catch (err) {
      console.warn('[termpocket] Server copy card', err);
      webCard = null;
    }
    setChildren(webSlot, webCard ? webCard.node : null);
    refreshWeb({ force: true });
  }
  /** "<name> can now open the server copy. [Remove]" (syncnet.web {kind:'enrolled', name, id}). */
  function onWebEvent(p) {
    if (!p || typeof p !== 'object' || p.kind !== 'enrolled' || !bridge.machine.local) return;
    const name = String(p.name || '').replace(/[\u0000-\u001f\u007f]/g, '').trim().slice(0, 64) || 'A browser';
    const id = typeof p.id === 'string' && p.id ? p.id : null;
    wb.notify(enrolledText(name), {
      severity: 'info', timeout: 20000,
      actions: id ? [{ label: 'Remove', run: () => run(removeEnrolled(id, name)) }] : [],
    });
    if (syncAvailable() && !page.hidden) loadSync();
  }
  async function removeEnrolled(id, name) {
    await removeWebBrowser(conn, id);
    wb.notify(`${name} was removed. ${REMOVED_TEXT}`, { severity: 'warning', timeout: 15000 });
    refreshWeb({ force: true });
    if (syncAvailable() && !page.hidden) loadSync();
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
        h('p', { class: 'tpw-note' }, 'To preview what changes first, run this in PowerShell (it changes nothing): ',
          h('code', null, '& "$env:LOCALAPPDATA\\TermPocket\\TermPocket.exe" migrate --dry-run'),
          ' The report is saved to ', h('code', null, '%LOCALAPPDATA%\\TermPocketData\\logs\\migrate-report.txt'), '.'));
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
      appendChildren(card, [h('h2', null, 'Moved into the app'),
        h('p', null, until && until > Date.now()
          ? `TermPocket now runs inside this app. You can go back to the previous agent until ${fmtDate(until)}.`
          : 'TermPocket now runs inside this app.'),
        m.detail ? h('p', { class: 'tpw-note' }, m.detail) : null,
        until && until > Date.now() ? h('div', { class: 'tpw-actions' }, button('Revert to previous agent…', { disabled: busy, onClick: () => doMigrate('revert') })) : null]);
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
    renderSync();
    renderWeb();
    renderHandoff();
    // The PCs card (pcs.card()) and the Server copy card (webcopy.js) update themselves: a
    // half-filled Add form survives status changes.
  }

  bridge.onStatus(() => { if (!page.hidden) render(); else renderDevices(); });
  try {
    conn.on('ready', () => { render(); loadRecentList(); loadSync(); loadHandoff(); });
    // The file services connect after the engine: Open Folder / Recent appear then.
    conn.on('features.changed', () => { render(); loadRecentList(); loadSync(); loadHandoff(); });
    if (bridge.machine.local) {
      // Keep working when a computer is off (2.4): this computer's state changed; the Mac asks this
      // PC to show its setup (sync.handoff.prompt, local windows only).
      conn.on('sync.handoff.changed', () => loadHandoff());
      // The mirror's passes (a [Copy] / [Try again] / [Remove here] result among them) change the Sync
      // problems too: read them again, at most once a second.
      let mirrorTimer = 0;
      conn.on('sync.mirror.changed', () => {
        clearTimeout(mirrorTimer);
        mirrorTimer = setTimeout(() => { mirrorTimer = 0; loadHandoff(); }, 1000);
      });
      // Every window of this computer gets the event: one shows the setup (the focused one first; the
      // others see the stamp the first one wrote).
      conn.on('sync.handoff.prompt', () => {
        const take = () => {
          const at = Number(store.get('handoff.promptAt', 0)) || 0;
          if (ho.busy || Math.abs(Date.now() - at) < 10000) return;
          store.set('handoff.promptAt', Date.now());
          show();
          if (!(ho.get && ho.get.on === true)) run(startPcSetup());
        };
        let focused = false;
        try { focused = document.hasFocus(); } catch { focused = false; }
        if (focused) take(); else setTimeout(take, 400);
      });
    }
    // Upload/Get: the key or the server changed (this PC's own events).
    conn.on('sync.changed', (p) => { if (p && (p.reason === 'key' || p.reason === 'server') && !page.hidden) loadSync(); });
    conn.on('workspace.changed', (p) => { if (p && !p.ws && p.reason === 'recent') loadRecentList(); });
    // Server copy: a browser was set up through this computer (this PC's own events).
    if (bridge.machine.local) conn.on('syncnet.web', onWebEvent);
  } catch { /* ignore */ }
  wb.commands.register('workbench.action.openWelcome', 'Welcome', () => show(), { category: 'Help' });
  if (bridge.machine.local) {
    wb.commands.register('termpocket.devices', 'Devices...', () => showDevices(), { category: 'TermPocket' });
    // Pairing requests and "<device> connected" toasts (devices.js; only on this PC's own socket).
    try { installDeviceNotices({ wb, conn }); } catch (err) { console.warn('[termpocket] device notices', err); }
  }
  Promise.resolve().then(() => bridge.autostartGet()).then((v) => { autostart = !!v; render(); }, () => { autostart = null; render(); });
  if (typeof bridge.updatesAutoGet === 'function') {
    Promise.resolve().then(() => bridge.updatesAutoGet()).then((v) => { updatesAuto = v !== false; render(); }, () => { updatesAuto = null; render(); });
  }
  if (typeof bridge.mirrorFollowGet === 'function') {
    Promise.resolve().then(() => bridge.mirrorFollowGet()).then((v) => { mirrorFollow = v !== false; render(); }, () => { mirrorFollow = null; render(); });
  }
  loadRecentList();
  render();
  sync();
  loadSync();
  loadHandoff();
  return {
    show,
    hide,
    render,
    /** Pair a saved PC again: the Welcome page, PCs card, Add prefilled (workbench.js "Pair again…"). */
    repair(id) {
      show();
      pcs.repair(id);
    },
    /** Add a PC… (the title bar switcher): the Welcome page with the PCs card's Add form open. */
    addPc() {
      show();
      pcs.startAdd();
    },
  };
}
