// The PCs card and "Continue where you left off" of the desktop app's Welcome page (M3 spec §8.1).
// "Open" shows that PC or folder in this window while it has no folder, else in a window of its own
// (bridge.openWindow / openWorkspace → app.openPlace).
//
//   PCs       every saved PC except the window's own (This PC is listed in windows of another PC):
//             status dot (online · checking · offline · rejected · not checked), route badge
//             (Tailscale / relay / address), "offline since 12:40"; Open, Remove (also removes this
//             computer from that PC's devices when it can be reached), Pair again
//   Add a PC  by pairing code: the relay's address (or the PC's Tailscale name, or a pasted pairing
//             link) and the code → pair.exchange → the PC asks its user → token in the keychain;
//             Advanced: the M2 form (address + token) for PCs without pairing codes. A 38-character
//             computer code (M4 §12.7) also carries the sync key: only its first 10 characters go to
//             pair.exchange; after the pairing the last 28 set this computer's sync key (asking before
//             replacing another one) and the PC enrols this computer on its server (syncnet.enroll).
//             After the pairing the window switches to the new PC only when it shows no folder;
//             otherwise "WINDOWS-PC was added." offers Open
//   Continue  folders of all PCs that are open on another device or have terminals running;
//             an offline PC's cached folders greyed under "DESKTOP-PC is offline since 12:40" — or,
//             when this computer keeps a copy of that folder (always-on, this computer's sync.links),
//             "Open the copy on This Mac"; with copies here (2.4) every copied project instead:
//             "<name> · copy on this Mac · from 14:02" (routes.js continueRows)
//   Copies    (always-on, in this computer's windows, per saved PC) "Keep a copy of every project":
//             the folder and each project's state (sync.mirror.get here), set on both computers
//             (sync.mirror.set here and on the PC); "Move to this computer when <PC> goes offline"
//             (disabled while the copies are off: "Turn on copies first.");
//             while on, how to use this computer from the website (pair the browser with it: the
//             link opens Pair a device…; then Computers › Add a computer… on the website)
//
// PCs are checked with short probe sockets (routes.js, D20): when the card is shown, on window
// focus and every 60 s while it is visible, at most two at a time, never a PC whose pairing was
// rejected (until it is paired again). probePc() is that check alone (the title bar switcher,
// apps/desktop/ui/switcher.js, uses it too); placeLabel / addPlace / mergePlaces are the switcher's
// pure helpers (tested in agent/test/onewindow.test.mjs). Everything OS-level goes through `bridge`
// (workbench.js). Remote strings are rendered as text only (h() children); tokens never leave memory.

import { h, setChildren, store } from '../ui.js';
import { ci } from './base.js';
import { folderName } from './folders.js';
import {
  MACHINE_RE, pickRoute, tryRoute, routeVerdict, filterRoutes, relayHealth, httpOrigin, routeWsUrl,
  cacheGet, cachePut, cacheDrop, trimRecent, mergeContinue, offlineText, othersOpenOn, continueRows as copyRows,
} from '../routes.js';
import { normalizeCode, formatCode, parsePairLink, pairSocketUrl, exchangeCode } from '../pairing-client.js';
import { splitCode, codeProblem, pairWithCode, syncCodeKid, kidText } from './sync.js';
import { moveKey, copyOf, openCopyText, mirrorStateText, mirrorSummary, mirrorPeer, webPairHint, PAIR_LINK_TEXT } from './alwayson.js';
import { TEXTS as HANDOFF_TEXTS, HANDOFF_FEATURE, createSetup, setupStepText } from './handoff.js';
import { handoffAsk } from './handoff-ui.js';

const REFRESH_MS = 60000;
const MIN_REFRESH_GAP_MS = 10000;
const MAX_PARALLEL = 2;
// A typed address that refused the saved pairing (another PC may have that address now, or an M2
// entry points at a relay that serves another PC): each probe there is a failed auth on that PC's
// limiter (10 per 10 minutes locks this network out), so such a PC is checked at most this often.
const MANUAL_REJECTED_PAUSE_MS = 15 * 60 * 1000;
const CONTINUE_MAX = 6;
const LOCAL_ID = 'local';

const errText = (err) => (err && err.message) || String(err || 'Unknown error');
const capital = (s) => (s ? s.charAt(0).toUpperCase() + s.slice(1) : s);
const hostOf = (url) => { try { return new URL(url).host; } catch { return String(url || ''); } };
const cleanName = (s) => String(s || '').replace(/[\u0000-\u001f\u007f]/g, '').trim().slice(0, 64);
const isLocalEntry = (m) => !!m && (m.local === true || m.id === LOCAL_ID);
const featuresOf = (info) => (info && Array.isArray(info.features) ? info.features : []);

function button(label, { primary = false, disabled = false, title, icon, onClick, type = 'button' } = {}) {
  return h('button', {
    type, class: ['wb-btn', primary ? 'primary' : 'secondary', 'small'], disabled, title: title || null,
    onClick: (e) => { if (!e.currentTarget.disabled && onClick) onClick(e); },
  }, icon ? ci(icon) : null, icon ? ' ' : null, label);
}

/** Routes of a machine_connect answer (`routes`, else the M2 `wsUrl`). */
function routesOf(r) {
  if (r && Array.isArray(r.routes) && r.routes.length) return r.routes;
  return r && typeof r.wsUrl === 'string' && r.wsUrl ? [{ kind: 'manual', wsUrl: r.wsUrl }] : [];
}

/** A saved PC with a route besides its typed address (Tailscale, the relay; This PC itself). */
function hasNonManualRoute(m) {
  if (isLocalEntry(m)) return true;
  const r = m.routes && typeof m.routes === 'object' ? m.routes : {};
  return !!(r.tailscale || r.relay);
}

/**
 * Check one saved PC with a short probe socket (routes.js, D20) and update its cache (lastSeen,
 * route, recent, rejected). → {status: 'online'|'offline'|'rejected', detail, routeKind?, lastSeen?,
 * recent?} (a key that is missing keeps its previous value), or null when `cancelled()` became true
 * or the PC is not saved. machine: its machines_list entry (else it is looked up); onChecking(): the
 * probe starts its sockets (the card shows "checking…").
 */
export async function probePc({ bridge, id, deviceName, machine = null, onChecking = null, cancelled = () => false }) {
  let m = machine;
  if (!m) {
    const list = await bridge.machinesList();
    m = (Array.isArray(list) ? list : []).find((x) => x && x.id === id) || null;
  }
  if (!m || cancelled()) return null;
  const cached = cacheGet(id) || {};
  if (cached.rejected && !isLocalEntry(m)) return { status: 'rejected' };
  const pausedAt = Number(cached.manualRejectedAt) || 0;
  const manualPaused = pausedAt > 0 && Date.now() - pausedAt >= 0 && Date.now() - pausedAt < MANUAL_REJECTED_PAUSE_MS;
  // Only a typed address, and it refused the pairing: "Pairing rejected — Pair again" (not cached
  // as rejected: the address is not verified, D20; checked again after the pause).
  const refusedAtAddress = () => ({ status: 'rejected', detail: 'address', lastSeen: cached.lastSeen || null });
  if (manualPaused && !hasNonManualRoute(m)) return refusedAtAddress();
  if (typeof onChecking === 'function') onChecking();
  let r;
  try {
    r = await bridge.machineConnect(id, { probe: true });
  } catch (err) {
    return { status: 'offline', detail: errText(err), lastSeen: cached.lastSeen || null };
  }
  const savedMid = typeof m.machineId === 'string' && MACHINE_RE.test(m.machineId) ? m.machineId : null;
  const mid = r && typeof r.machineId === 'string' && MACHINE_RE.test(r.machineId) ? r.machineId : savedMid;
  const raced = routesOf(r).filter((x) => !(manualPaused && x.kind === 'manual'));
  if (!raced.length) return refusedAtAddress();
  const res = await pickRoute(raced, {
    token: r && r.token, device: cleanName(deviceName) || 'Computer', machineId: mid, probe: true,
    after: (call, info) => (featuresOf(info).includes('workspace') ? call('workspace.recent', { max: 20 }, 8000) : undefined),
  });
  if (cancelled()) return null;
  const verdict = routeVerdict(res);
  // A typed address that refused the pairing is left out of the next probes for a while (the
  // race can also be won by another route meanwhile: pickRoute reports the failures it saw).
  const manualRefused = (res.failed || []).some((f) => f && f.manualRejected);
  if (manualRefused) cachePut(id, { manualRejectedAt: Date.now() });
  if (verdict === 'offline' && manualRefused && !hasNonManualRoute(m)) return refusedAtAddress();
  if (verdict === 'ok') {
    const now = Date.now();
    const out = { status: 'online', routeKind: res.route.kind, lastSeen: now, detail: '' };
    const patch = { lastSeen: now, route: res.route.kind, rejected: undefined };
    if (res.route.kind === 'manual') patch.manualRejectedAt = undefined;
    if (Array.isArray(res.value)) {
      out.recent = trimRecent(res.value);
      patch.recent = res.value;
    }
    cachePut(id, patch);
    return out;
  }
  if (verdict === 'rejected' || verdict === 'revoked') {
    if (!isLocalEntry(m)) cachePut(id, { rejected: true });
    return { status: 'rejected', detail: verdict };
  }
  let seen = cached.lastSeen || null;
  const relayRoute = routesOf(r).find((x) => x.kind === 'relay');
  const relayOrigin = httpOrigin(m.routes && m.routes.relay) || (relayRoute ? httpOrigin(relayRoute.wsUrl) : null);
  if (relayOrigin && mid) {
    const health = await relayHealth(relayOrigin, mid);
    if (health && health.lastSeen && (!seen || health.lastSeen > seen)) seen = health.lastSeen;
  }
  return { status: 'offline', detail: failureText(res.failed), lastSeen: seen };
}

/* ------------------------------------------------------------------ places (title bar switcher) */

/** localStorage termpocket.places.v1: this device's recently opened places, newest first. */
export const PLACES_KEY = 'places.v1';
export const PLACES_MAX = 30;
/** Recent places the switcher lists. */
export const PLACES_SHOWN = 8;

const placeId = (p) => `${p.machineId}\n${p.ws || ''}`;

/** "WINDOWS-PC › my-repo", or "WINDOWS-PC" for a PC without a folder (its Welcome). */
export function placeLabel(place) {
  if (!place || typeof place !== 'object') return '';
  const pc = cleanName(place.pcName) || 'PC';
  if (!place.ws) return pc;
  const name = String(place.name || '').trim() || folderName(String(place.path || '')) || 'folder';
  return `${pc} › ${name}`;
}

/** A clean place {machineId, ws, name, path, pcName, at}, or null when it has no machineId. */
function cleanPlace(p) {
  if (!p || typeof p !== 'object' || typeof p.machineId !== 'string' || !p.machineId) return null;
  const ws = typeof p.ws === 'string' && /^[0-9a-f]{16}$/.test(p.ws) ? p.ws : null;
  return {
    machineId: p.machineId.slice(0, 64),
    ws,
    name: ws ? String(p.name || '').slice(0, 256) : '',
    path: ws ? String(p.path || '').slice(0, 1024) : '',
    pcName: cleanName(p.pcName),
    at: Number(p.at) > 0 ? Number(p.at) : 0,
  };
}

/** The MRU list with `place` first (one entry per PC and folder), at most max. Pure. */
export function addPlace(list, place, { max = PLACES_MAX, now = Date.now() } = {}) {
  const p = cleanPlace({ ...place, at: now });
  const rest = (Array.isArray(list) ? list : []).map(cleanPlace).filter(Boolean);
  if (!p) return rest.slice(0, max);
  return [p, ...rest.filter((x) => placeId(x) !== placeId(p))].slice(0, max);
}

/**
 * The switcher's Recent rows: the current place first ("current"), then the MRU, at most `max`.
 * recentByPc (Map or object: machineId → RecentEntry[], fresh workspace.recent data) adds the notes
 * ("2 terminals running", "open on PHONE", "needs attention"), newer names and paths, and `missing`.
 * Row: {machineId, ws, name, path, pcName, current, missing, notes: string[]}.
 */
export function mergePlaces(mru, recentByPc, current, { max = PLACES_SHOWN, myDeviceId = null, myDevice = '' } = {}) {
  const fresh = (id) => {
    if (!recentByPc) return null;
    const v = recentByPc instanceof Map ? recentByPc.get(id) : recentByPc[id];
    return Array.isArray(v) ? v : null;
  };
  const rows = [];
  const seen = new Set();
  const cur = cleanPlace(current);
  const all = [cur, ...(Array.isArray(mru) ? mru : []).map(cleanPlace)].filter(Boolean);
  for (const p of all) {
    if (rows.length >= max) break;
    const key = placeId(p);
    if (seen.has(key)) continue;
    seen.add(key);
    const row = { ...p, current: !!cur && key === placeId(cur), missing: false, notes: [] };
    const list = p.ws ? fresh(p.machineId) : null;
    const e = list ? list.find((x) => x && x.ws === p.ws) : null;
    if (e) {
      if (typeof e.name === 'string' && e.name) row.name = e.name;
      const path = Array.isArray(e.roots) && typeof e.roots[0] === 'string' ? e.roots[0] : '';
      if (path) row.path = path;
      row.missing = !!e.missing;
      const t = e.terminals && typeof e.terminals === 'object' ? e.terminals : {};
      const live = Number(t.live) || 0;
      if (live > 0) row.notes.push(`${live} terminal${live === 1 ? '' : 's'} running`);
      const others = othersOpenOn(e.openOn, { myDeviceId, myDevice });
      if (others.length) row.notes.push(`open on ${others.join(', ')}`);
      if (Number(t.attention) > 0) row.notes.push('needs attention');
    }
    rows.push(row);
  }
  return rows;
}

/** A short text for the failures of a probe. */
function failureText(failed) {
  const f = (Array.isArray(failed) ? failed : []).find((x) => x && x.reason === 'old-relay')
    || (Array.isArray(failed) ? failed : []).find((x) => x && x.reason === 'wrong-pc')
    || (Array.isArray(failed) ? failed : [])[0];
  if (!f) return '';
  if (f.reason === 'old-relay') return 'Your relay is older than 1.1 and serves another PC: update the relay (docs/relay.md).';
  if (f.reason === 'wrong-pc') return `Another PC answered at that address (${f.detail || 'wrong PC'}).`;
  if (f.reason === 'unknown-pc') return 'The relay has not seen this PC yet.';
  return f.detail ? capital(String(f.detail)) : '';
}

/** The text for a failed pairing (PairError codes of pairing-client.js). */
function pairErrorText(err, origin) {
  const msg = String((err && err.message) || '');
  switch (err && err.code) {
    case 'E_PAIR':
      return /already used/i.test(msg) ? `${capital(msg)}.`.replace(/\.\.$/, '.') : 'That code is wrong or has expired. Make a new one on the PC (tray › Pair a device…).';
    case 'E_DENIED':
      return /nobody answered/i.test(msg)
        ? 'Nobody answered on the PC within 2 minutes. Try again, and press Allow on that PC.'
        : 'The PC did not allow this computer.';
    case 'E_UNKNOWNCODE':
      return 'No PC on that relay is showing this code. Check the code, or make a new one on the PC (tray › Pair a device…).';
    case 'E_OLDPC':
      return 'That PC runs an older TermPocket without pairing codes. Update it, or use Advanced.';
    case 'E_NOROUTE':
      return `Could not reach ${hostOf(origin)}. Check the address, and that your relay (or the PC) is online.`;
    case 'E_OFFLINE':
      return 'That PC is offline. Start TermPocket on it (or wake it), then try again.';
    case 'E_BUSY':
      return msg ? `${capital(msg)}.`.replace(/\.\.$/, '.') : 'Too many pairing requests are waiting on the PC: answer them there first.';
    case 'E_BADPARAM':
      return `The PC refused the request (${msg || 'invalid parameter'}).`;
    case 'E_TIMEOUT':
      return 'The PC did not answer in time. Try again.';
    default:
      return errText(err);
  }
}

/**
 * createPcs({wb, bridge, onChange?}) → {card(), continueRows(), continueData(), refresh(), startAdd(prefill?),
 *   repair(id), setOwnRecent(list), relayCandidates(), useSameRelay(id), savedPcs(), mirror(),
 *   setupDeps(id), copyOnly(id), dispose()}  (the last four: 2.4 "Keep working when a computer is off")
 * bridge (workbench.js): machine {id, name, local}, deviceName, deviceId, status(), machinesList(),
 *   machineSave(input), machineDelete(id), machineConnect(id, {probe}), openWindow(id, ws?) (switches
 *   this window), hasFolder?() (this window shows a folder),
 *   forgetRemote(id), relayShare(id), relaySet(p), repaired?(id).
 * onChange() is called when the list, the probes or Continue changed (the Welcome page re-renders
 * its Continue section and This PC card; card() itself updates in place). showSync(): show the
 * page's Upload/Get card (the copies need the same sync key on both computers).
 * Always-on also uses bridge.pcCall(id, fn), syncEnroll(id), status() and wb.app (conn, syncKey,
 * thisComputer, thisEngineId, thisComputerName, thisComputerLabel).
 */
export function createPcs({ wb, bridge, onChange = () => {}, showSync = null } = {}) {
  let all = null;            // every saved machine (machines_list), null = not loaded
  let shown = null;          // the ones this card lists
  let listError = '';
  const states = new Map();  // id → {status, routeKind, lastSeen, detail, recent}
  let ownRecent = null;
  let add = null;            // the open Add form: {prefill, phase, el, ...}
  let syncNote = null;       // {tone, text}: Upload/Get after the last pairing (shown under Add a PC)
  let offer = null;          // {id, name}: "Use the same relay on this PC"
  let relayBusy = false;
  let disposed = false;
  let lastRefresh = 0;
  const queue = [];
  const probing = new Set();

  const listSlot = h('div', { class: 'tpw-pcs-list' });
  const addSlot = h('div', { class: 'tpw-add' });
  const cardNode = h('section', { class: ['tpw-card', 'tpw-pcs-card'] }, h('h2', null, 'PCs'), listSlot, addSlot);

  const deviceName = () => cleanName(bridge.deviceName) || 'Computer';
  const ownMachineId = () => {
    const st = typeof bridge.status === 'function' ? bridge.status() : null;
    return st && typeof st.machineId === 'string' && st.machineId ? st.machineId : null;
  };
  const relayOff = () => {
    const st = typeof bridge.status === 'function' ? bridge.status() : null;
    if (!st || st.engine !== 'running') return false;
    const s = st.relay && st.relay.state;
    return !s || s === 'off';
  };
  const findSaved = (id) => (all || []).find((m) => m && m.id === id) || null;
  const nameOf = (m) => (m && (m.name || hostOf(m.url))) || 'PC';
  const stateOf = (id) => {
    if (!states.has(id)) states.set(id, { status: 'unchecked', routeKind: null, lastSeen: null, detail: '', recent: null });
    return states.get(id);
  };
  const isShown = () => cardNode.isConnected && cardNode.getClientRects().length > 0;
  function run(p) {
    Promise.resolve(p).catch((err) => wb.notify(errText(err), { severity: 'error' }));
  }
  function changed() {
    if (disposed) return;
    renderList();
    try { onChange(); } catch (err) { console.warn('[termpocket] pcs onChange', err); }
  }

  /* -------------------------------------------------------------- the list */
  async function loadList() {
    try {
      const list = await bridge.machinesList();
      all = (Array.isArray(list) ? list : []).filter((m) => m && typeof m.id === 'string');
      const own = bridge.machine.id;
      shown = all.filter((m) => m.id !== own && !(bridge.machine.local && isLocalEntry(m)));
      shown.sort((a, b) => (isLocalEntry(b) ? 1 : 0) - (isLocalEntry(a) ? 1 : 0));
      listError = '';
      for (const id of [...states.keys()]) if (!shown.some((m) => m.id === id)) states.delete(id);
    } catch (err) {
      all = all || [];
      shown = shown || [];
      listError = errText(err);
    }
    changed();
  }

  function routeBadge(m, kind) {
    if (isLocalEntry(m)) return 'this PC';
    if (kind === 'tailscale') return 'Tailscale';
    if (kind === 'relay') return 'relay';
    if (kind === 'manual') return 'address';
    const r = m.routes && typeof m.routes === 'object' ? m.routes : {};
    if (r.tailscale) return 'Tailscale';
    if (r.relay) return 'relay';
    return r.manual || m.url ? 'address' : '';
  }

  function pcRow(m) {
    const st = stateOf(m.id);
    const cached = cacheGet(m.id) || {};
    const local = isLocalEntry(m);
    const name = nameOf(m);
    const status = cached.rejected && !local ? 'rejected' : st.status;
    const kind = st.routeKind || cached.route || null;
    const badge = routeBadge(m, kind);
    let sub;
    if (status === 'rejected') sub = st.detail === 'revoked' ? `${name} removed this computer — Pair again` : 'Pairing rejected — Pair again';
    else if (status === 'offline') sub = offlineText(name, st.lastSeen || cached.lastSeen || null);
    else if (status === 'online') {
      if (local) sub = 'this computer';
      else if (kind === 'relay') sub = 'via relay';
      else if (kind === 'tailscale') sub = 'over Tailscale';
      else sub = hostOf(m.routes && m.routes.manual ? m.routes.manual : m.url);
    } else if (status === 'connecting') sub = 'checking…';
    else sub = 'not checked yet';
    const dotTitle = { online: 'online', connecting: 'checking', offline: 'offline', rejected: 'pairing rejected', unchecked: 'not checked' }[status] || status;
    return h('li', { class: 'tpw-pcrow' },
      h('button', {
        type: 'button', class: 'tpw-pc', title: `Switch this window to ${name}${st.detail && status === 'offline' ? `\n${st.detail}` : ''}`,
        onClick: () => run(bridge.openWindow(m.id)),
      },
      h('span', { class: ['tpw-dot', `st-${status}`], title: dotTitle, 'aria-label': dotTitle }),
      ci(local ? 'vm' : 'remote'),
      h('span', { class: 'tpw-entry-text' },
        h('span', { class: 'tpw-entry-label' }, name, badge ? h('span', { class: ['tpw-route', kind ? `rt-${kind}` : null] }, badge) : null),
        h('span', { class: ['tpw-entry-sub', status === 'rejected' && 'tpw-sub-err'] }, sub))),
      status === 'rejected' && !local
        ? h('button', { type: 'button', class: ['wb-btn', 'secondary', 'small', 'tpw-row-btn'], onClick: () => run(repair(m.id)) }, 'Pair again')
        : null,
      local ? null : h('button', {
        type: 'button', class: 'tpw-icon-btn', title: `Remove ${name}`, 'aria-label': `Remove ${name}`,
        onClick: () => run(removePc(m)),
      }, ci('trash')));
  }

  function renderList() {
    const nodes = [];
    if (shown === null) nodes.push(h('p', { class: 'tpw-note' }, 'Loading…'));
    else if (!shown.length && !add) nodes.push(h('p', { class: 'tpw-note' }, 'Other PCs with TermPocket can be opened in this window. Add one with a pairing code from that PC (tray › Pair a device…).'));
    if (listError) nodes.push(h('p', { class: ['tpw-result', 'tone-err'] }, listError));
    if (shown && shown.length) nodes.push(h('ul', { class: 'tpw-pcs' }, shown.map((m) => [pcRow(m), mirrorRow(m)])));
    const o = offer;
    if (o && relayOff() && bridge.machine.local) {
      nodes.push(h('div', { class: 'tpw-offer' },
        h('p', null, `Use the same relay as ${o.name} on this PC? Then your other devices can reach this PC through the relay too.`),
        h('div', { class: 'tpw-actions' },
          button('Use the same relay on this PC', { primary: true, disabled: relayBusy, onClick: () => run(useSameRelay(o.id)) }),
          button('Not now', { disabled: relayBusy, onClick: () => { offer = null; changed(); } }))));
    }
    setChildren(listSlot, nodes);
  }

  async function removePc(m) {
    const name = nameOf(m);
    const windows = typeof bridge.windows === 'function' ? await bridge.windows() : [];
    if (windows.some((w) => !w.current && w.machineId === m.id)) {
      wb.notify(`${name} is open in another window. Close that window first.`, { severity: 'warning' });
      return;
    }
    const i = await wb.dialog({
      message: `Remove “${name}”?`,
      detail: `This computer is also removed from the devices of ${name} when it can be reached now, and the saved pairing is deleted from the keychain. Pair again to add it back.`,
      buttons: ['Remove', 'Cancel'], type: 'warning', cancelId: 1,
    });
    if (i !== 0) return;
    try { await bridge.forgetRemote(m.id); } catch { /* best effort */ }
    try {
      await bridge.machineDelete(m.id);
      cacheDrop(m.id);
      states.delete(m.id);
      if (offer && offer.id === m.id) offer = null;
    } catch (err) {
      listError = errText(err);
    }
    await loadList();
  }

  /* -------------------------------------------------------------- probes (D20) */
  function schedule(id) {
    if (probing.has(id) || queue.includes(id)) return;
    queue.push(id);
    pump();
  }
  function pump() {
    while (!disposed && probing.size < MAX_PARALLEL && queue.length) {
      const id = queue.shift();
      probing.add(id);
      probeOne(id)
        .catch((err) => console.warn('[termpocket] probe failed', errText(err)))
        .finally(() => { probing.delete(id); pump(); });
    }
  }

  /** One probe (probePc), its result written into the card's state. */
  async function probeOne(id) {
    const m = (shown || []).find((x) => x.id === id);
    if (!m || disposed) return;
    const st = stateOf(id);
    const r = await probePc({
      bridge, id, machine: m, deviceName: deviceName(),
      onChecking: () => { if (st.status !== 'online') { st.status = 'connecting'; changed(); } },
      cancelled: () => disposed,
    });
    if (!r || disposed) return;
    for (const k of ['status', 'detail', 'routeKind', 'lastSeen', 'recent']) if (r[k] !== undefined) st[k] = r[k];
    changed();
    if (r.status === 'online') retryPeerMirror(m).catch((err) => console.warn('[termpocket] copies on that PC', errText(err)));
  }

  /** Check every listed PC again (at most every 10 s unless forced). */
  async function refresh({ force = false } = {}) {
    if (disposed) return;
    if (!force && Date.now() - lastRefresh < MIN_REFRESH_GAP_MS) return;
    lastRefresh = Date.now();
    await loadList();
    for (const m of shown || []) schedule(m.id);
    loadMirror();
    loadCopies();
  }

  const timer = setInterval(() => {
    if (document.visibilityState === 'visible' && isShown()) refresh({ force: true });
  }, REFRESH_MS);
  const onFocus = () => { if (isShown()) refresh(); };
  window.addEventListener('focus', onFocus);
  // Always-on: the copies changed on this computer (a window of this computer: its own engine).
  const appConn = wb.app && wb.app.conn;
  const offMirror = bridge.machine.local && appConn && typeof appConn.on === 'function'
    ? [
      appConn.on('sync.mirror.changed', () => { loadMirror(); loadCopies(); }),
      appConn.on('features.changed', () => loadMirror()),
      appConn.on('ready', () => { if (isShown()) { loadMirror(); loadCopies(); } }),
    ]
    : [];

  /* -------------------------------------------------------------- Continue */
  function continueData() {
    const own = bridge.machine;
    const sources = [{
      pc: { id: own.id, name: own.name || 'This PC', local: !!own.local },
      recent: ownRecent || [],
      offline: false,
      myDeviceId: typeof bridge.deviceId === 'string' && bridge.deviceId ? bridge.deviceId : null,
    }];
    for (const m of shown || []) {
      const st = stateOf(m.id);
      const cached = cacheGet(m.id) || {};
      if (st.status === 'rejected' || (cached.rejected && !isLocalEntry(m))) continue;
      const recent = st.recent || (Array.isArray(cached.recent) ? cached.recent : []);
      if (!recent.length) continue;
      sources.push({
        pc: { id: m.id, name: nameOf(m), local: isLocalEntry(m) },
        recent,
        offline: st.status === 'offline',
        myDeviceId: isLocalEntry(m) ? 'local' : (typeof m.deviceId === 'string' && m.deviceId ? m.deviceId : null),
      });
    }
    return mergeContinue(sources, { myDevice: deviceName(), max: CONTINUE_MAX });
  }

  function lastSeenOf(id) {
    const st = states.get(id);
    return (st && st.lastSeen) || (cacheGet(id) || {}).lastSeen || null;
  }

  function continueRow(r, showPc) {
    const label = r.name || folderName(r.path) || r.ws;
    const pcName = r.pc.name || 'the PC';
    const notes = [];
    if (showPc) notes.push(r.pc.local && !bridge.machine.local ? `on ${pcName} (this PC)` : `on ${pcName}`);
    if (r.others.length) notes.push(`open on ${r.others.join(', ')}`);
    if (r.live) notes.push(`${r.live} terminal${r.live === 1 ? '' : 's'} running`);
    if (r.dormant) notes.push(`${r.dormant} terminal${r.dormant === 1 ? '' : 's'} to restart`);
    if (r.attention) notes.push('needs attention');
    // Always-on: an offline PC's folder with a copy on this computer opens that copy.
    const copy = r.offline ? copyFor(r) : null;
    const gone = r.offline && !copy;
    if (copy) notes.push(openCopyText(thisLabel()));
    return h('li', null, h('button', {
      type: 'button',
      class: ['tpw-pc', 'tpw-folder', gone && 'missing', gone && 'offline', copy && 'copy', r.attention && 'attention'],
      title: copy ? `${pcName} is offline. ${openCopyText(thisLabel())}: ${copy.root}` : r.offline ? `${pcName} is offline` : (r.path || label),
      onClick: () => {
        if (copy) {
          run(bridge.openWindow(LOCAL_ID, copy.ws, {
            name: label, pcName: thisName(), copyOf: { id: r.pc.id, name: pcName, engineId: copy.peer.machineId, ws: r.ws },
          }));
        } else if (r.offline) wb.notify(`${pcName} is offline. Wake it (or start TermPocket on it) to continue.`, { severity: 'info' });
        else run(bridge.openWindow(r.pc.id, r.ws));
      },
    },
    ci(r.attention ? 'bell-dot' : 'folder'),
    h('span', { class: 'tpw-entry-text' },
      h('span', { class: 'tpw-entry-label' }, label),
      r.path ? h('span', { class: 'tpw-entry-sub' }, r.path) : null,
      notes.length ? h('span', { class: 'tpw-entry-sub tpw-folder-note' }, notes.join(' · ')) : null)));
  }

  /**
   * 2.4 (D11): every project of an offline PC that has a copy on this computer (routes.js
   * continueRows: this computer's sync.links and sync.mirror.get), instead of its cached folders.
   */
  function offlineCopyRows() {
    if (!copies || !copies.length) return [];
    const machines = (shown || []).filter((m) => !isLocalEntry(m) && engineOf(m) && stateOf(m.id).status === 'offline')
      .map((m) => ({ id: m.id, name: nameOf(m), machineId: engineOf(m), offline: true }));
    return machines.length ? copyRows(machines, mirror, copies, { here: thisLabel() }) : [];
  }

  /** A copy row: "<name> · copy on this Mac · from 14:02" → opens the copy here. */
  function copyRow(r) {
    return h('li', null, h('button', {
      type: 'button',
      class: ['tpw-pc', 'tpw-folder', 'copy'],
      title: `${r.pc.name} is offline. ${openCopyText(thisLabel())}${r.root ? `: ${r.root}` : ''}`,
      onClick: () => run(bridge.openWindow(LOCAL_ID, r.ws, {
        name: r.name, pcName: thisName(), copyOf: { id: r.pc.id, name: r.pc.name, engineId: r.pc.engineId, ws: r.peerWs },
      })),
    },
    ci('folder'),
    h('span', { class: 'tpw-entry-text' },
      h('span', { class: 'tpw-entry-label' }, r.text),
      r.root ? h('span', { class: 'tpw-entry-sub' }, r.root) : null)));
  }

  /** The Continue rows (li nodes), offline PCs' rows under their "offline since" banner. */
  function continueRows() {
    const copied = offlineCopyRows();
    const withCopies = new Set(copied.map((r) => r.pc.id));
    const rows = continueData().filter((r) => !(r.offline && withCopies.has(r.pc.id)));
    const pcsInvolved = new Set(rows.map((r) => r.pc.id));
    const showPc = pcsInvolved.size > 1 || rows.some((r) => r.pc.id !== bridge.machine.id);
    const nodes = [];
    let bannerFor = null;
    const banner = (pc) => {
      if (pc.id === bannerFor) return;
      bannerFor = pc.id;
      nodes.push(h('li', { class: 'tpw-offline-banner' }, ci('debug-disconnect'), h('span', null, offlineText(pc.name, lastSeenOf(pc.id)))));
    };
    for (const r of rows) {
      if (r.offline) banner(r.pc);
      nodes.push(continueRow(r, showPc));
    }
    for (const r of copied) {
      banner(r.pc);
      nodes.push(copyRow(r));
    }
    return nodes;
  }

  /* -------------------------------------------------------------- always-on: copies of the projects */
  // Under each saved PC (in a window of this computer, with an engine that keeps copies: feature
  // syncMirror): "Keep a copy of every project" — the folder and each project's state from this
  // computer's sync.mirror.get — and "Move to this computer when <PC> goes offline" (store
  // alwayson.move.<id>, default on; workbench.js moves a window on that PC's folder to its copy here).
  // Turning the copies on checks that both computers have the same sync key (else Upload/Get on this
  // page), puts this computer on the PC's relay when it is not (relay.share there → relay.set here,
  // default:false), makes sure Upload/Get has a server here, then sync.mirror.set {on:true} here AND on
  // the PC (this computer as its peer), so both directions run. Off: both sides off; the folders stay.
  // A PC that could not be reached is set when it is next seen online (store alwayson.peerPending.<id>).
  const mirrorConn = () => (wb.app && wb.app.conn) || null;
  const mirrorAvailable = () => {
    const c = mirrorConn();
    return !!bridge.machine.local && !!c && typeof c.has === 'function' && c.has('syncMirror');
  };
  const engineOf = (m) => (m && typeof m.machineId === 'string' && MACHINE_RE.test(m.machineId) ? m.machineId : null);
  const pendingKey = (id) => `alwayson.peerPending.${id}`;
  const thisLabel = () => (wb.app && typeof wb.app.thisComputerLabel === 'function' ? wb.app.thisComputerLabel() : 'This Computer');
  const thisName = () => (wb.app && typeof wb.app.thisComputerName === 'function' ? wb.app.thisComputerName() : deviceName());
  let mirror = null;          // this computer's sync.mirror.get
  let mirrorSeq = 0;
  const mirrorBusy = new Set();
  const mirrorNotes = new Map(); // id → {tone, text}
  let copies = null;          // this computer's sync.links (the copies of other PCs' folders)

  async function loadMirror() {
    if (disposed) return;
    if (!mirrorAvailable()) { if (mirror) { mirror = null; renderList(); } return; }
    const my = ++mirrorSeq;
    let next = null;
    try { next = await mirrorConn().request('sync.mirror.get', {}, { timeout: 15000 }); } catch { next = null; }
    if (my !== mirrorSeq || disposed) return;
    mirror = next && typeof next === 'object' ? next : null;
    changed(); // also Continue (the copies' names) and Welcome's banner (which PCs are kept here)
  }

  /** This computer's links: which offline PC folders have a copy here ("Open the copy on This Mac"). */
  async function loadCopies() {
    const tc = wb.app && wb.app.thisComputer;
    if (!tc || typeof tc.call !== 'function' || disposed) return;
    try {
      const r = await tc.call('sync.links', {}, { timeout: 15000 });
      copies = r && Array.isArray(r.links) ? r.links : [];
    } catch { copies = copies || []; }
    if (disposed) return;
    try { onChange(); } catch (err) { console.warn('[termpocket] pcs onChange', err); }
  }
  /** The copy here of a Continue row's folder (an offline PC's), or null. */
  function copyFor(r) {
    if (!r || !r.ws || !r.pc || r.pc.local) return null;
    return copyOf(copies, engineOf(findSaved(r.pc.id)), r.ws);
  }

  function mirrorRow(m) {
    if (!mirrorAvailable() || isLocalEntry(m)) return null;
    const engine = engineOf(m);
    if (!engine) return null;
    const name = nameOf(m);
    const p = mirrorPeer(mirror, engine);
    const on = !!(p && p.on);
    const busy = mirrorBusy.has(m.id);
    const box = h('input', { type: 'checkbox', checked: on, disabled: busy || !mirror });
    box.addEventListener('change', () => run(setMirror(m, box.checked)));
    // D11: moving needs the copies; while they are off the box is disabled ("Turn on copies first.").
    const moveBox = h('input', { type: 'checkbox', checked: store.get(moveKey(m.id), true) !== false, disabled: !on, title: on ? null : HANDOFF_TEXTS.moveHint });
    moveBox.addEventListener('change', () => store.set(moveKey(m.id), !!moveBox.checked));
    const repos = p && Array.isArray(p.repos) ? p.repos.filter((x) => x && typeof x === 'object') : [];
    const note = mirrorNotes.get(m.id);
    return h('li', { class: 'tpw-mirror' },
      h('label', { class: 'tpw-check' }, box,
        h('span', null, 'Keep a copy of every project', h('span', { class: 'tpw-note' }, busy ? ' — setting up…' : ` of ${name} on this computer`))),
      on && p && typeof p.parent === 'string' && p.parent
        ? h('div', { class: 'tpw-mirror-folder' }, ci('folder'), h('span', null, p.parent),
          button('Change…', { disabled: busy, onClick: () => run(changeMirrorFolder(m)) }))
        : null,
      on ? h('p', { class: 'tpw-mirror-sum tpw-note' }, mirrorSummary(p)) : null,
      on && repos.length
        ? h('ul', { class: 'tpw-mirror-repos' }, repos.map((r) => h('li', { class: r.state === 'error' || r.state === 'needs-token' ? 'tone-warn' : null },
          h('span', { class: 'tpw-mirror-name' }, String(r.name || r.remote || 'project')), ` — ${mirrorStateText(r)}`)))
        : null,
      h('label', { class: 'tpw-check' }, moveBox, h('span', null, `Move to this computer when ${name} goes offline`,
        on ? null : h('span', { class: 'tpw-note' }, ` — ${HANDOFF_TEXTS.moveHint}`))),
      on ? webHint() : null,
      note ? h('p', { class: ['tpw-result', `tone-${note.tone}`] }, note.text) : null,
      note && note.sync && typeof showSync === 'function'
        ? h('div', { class: 'tpw-actions' }, button('Show Upload/Get', { onClick: () => showSync() }))
        : null);
  }

  /**
   * While the copies are on: "To use this Mac from the website, pair your browser with it: Devices ›
   * Pair a device…, then on the website Computers › Add a computer…" (always-on step 2: the website
   * opens the copy here when the PC is off). The link opens the existing Pair a device page.
   */
  function webHint() {
    const text = webPairHint(thisLabel());
    const i = text.indexOf(PAIR_LINK_TEXT);
    const link = bridge && typeof bridge.pairDevice === 'function'
      ? h('a', { href: '#', class: 'wb-link', onClick: (e) => { e.preventDefault(); run(bridge.pairDevice()); } }, PAIR_LINK_TEXT)
      : PAIR_LINK_TEXT;
    return h('p', { class: 'tpw-mirror-sum tpw-note' }, i < 0 ? text : [text.slice(0, i), link, text.slice(i + PAIR_LINK_TEXT.length)]);
  }

  /**
   * Before the copies are turned on: the same sync key on both computers, this computer on the PC's
   * relay, Upload/Get with a server here. → null (go on), or what is missing: a sentence, or {text,
   * sync: true} when it is set up in the Upload/Get card.
   */
  async function mirrorPrecheck(m, name, engine) {
    const app = wb.app;
    const c = mirrorConn();
    let key = null;
    try { key = await app.syncKey.status(); } catch { key = null; }
    const kid = key && key.state === 'set' && typeof key.kid === 'string' ? key.kid.toLowerCase() : null;
    if (key && key.state === 'locked') return 'The sync key is locked: allow TermPocket in the keychain, then turn this on.';
    if (!kid) return { sync: true, text: `Keeping a copy needs the same sync key on this computer and on ${name}: under Upload/Get on this page, Enter sync code… with ${name}'s code (Show sync code there), then turn this on.` };
    // The same relay (the copies go through it).
    const st = typeof bridge.status === 'function' ? bridge.status() : null;
    const mine = st && st.relay && st.relay.state && st.relay.state !== 'off' ? httpOrigin(st.relay.url) : null;
    const theirs = m.routes && typeof m.routes === 'object' ? httpOrigin(m.routes.relay) : null;
    if (!theirs) return `${name} does not use a relay. Copies are kept through a relay both computers use: set one up on ${name} first.`;
    if (mine !== theirs) {
      if (mine) {
        const i = await wb.dialog({
          message: `Use ${name}'s relay on this computer?`,
          detail: `Copies are kept through a relay both computers use. This computer uses another relay now: it would use ${name}'s instead (its current relay settings are kept aside).`,
          buttons: ['Use the Relay', 'Cancel'], type: 'warning', cancelId: 1,
        });
        if (i !== 0) return 'Not turned on: this computer keeps its own relay.';
      }
      const share = await bridge.relayShare(m.id);
      if (!share || typeof share.url !== 'string' || typeof share.key !== 'string') throw new Error(`${name} did not send its relay settings.`);
      await bridge.relaySet({ url: share.url, key: share.key, default: false });
    }
    // Upload/Get needs a server here: the relay's, else one through the PC (as after a pairing).
    let server = null;
    try { server = await c.request('syncnet.status', {}, { timeout: 15000 }); } catch { server = null; }
    if (server && (server.state === 'none' || server.state === 'revoked')) {
      try { server = await c.request('syncnet.ensure', {}, { timeout: 30000 }); } catch { server = null; }
      if (!server || server.state !== 'ok') {
        if (typeof bridge.syncEnroll !== 'function') return { sync: true, text: 'Upload/Get has no server on this computer yet: set it up under Upload/Get on this page.' };
        const cred = await bridge.syncEnroll(m.id);
        await c.request('syncnet.set', { url: cred.url, id: cred.id, secret: cred.secret }, { timeout: 20000 });
      }
    }
    // The PC's key, as its sync device on that server last used it.
    try {
      const r = await c.request('syncnet.devices', {}, { timeout: 15000 });
      const dev = (r && Array.isArray(r.devices) ? r.devices : []).find((d) => d && d.machineId === engine);
      if (dev && typeof dev.kid === 'string' && dev.kid && dev.kid.toLowerCase() !== kid) {
        return { sync: true, text: `${name} uses another sync key (${kidText(dev.kid.toLowerCase())}; this computer: ${kidText(kid)}). Under Upload/Get on this page, Enter sync code… with ${name}'s code, then turn this on.` };
      }
    } catch { /* the server cannot list its devices now: the copies' states say it if the keys differ */ }
    return null;
  }

  /**
   * sync.mirror.set on the PC, with this computer as its peer → {ok, why?, old?}. old: it will not
   * work by trying again (an older TermPocket, or the PC answered with an error such as a refusal);
   * otherwise (not reached, timed out) it is tried again when the PC is next seen online.
   */
  async function setPeerMirror(m, on) {
    const me = { machineId: wb.app && typeof wb.app.thisEngineId === 'function' ? wb.app.thisEngineId() : null, name: thisName() };
    if (!me.machineId) return { ok: false, why: 'TermPocket on this computer is still starting' };
    if (typeof bridge.pcCall !== 'function') return { ok: false, why: 'not supported here', old: true };
    try {
      await bridge.pcCall(m.id, (call) => call('sync.mirror.set', { peer: me, on }, { timeout: 20000 }));
      return { ok: true };
    } catch (err) {
      const msg = errText(err);
      const code = err && typeof err.code === 'string' ? err.code : '';
      if (code === 'E_NOMETHOD' || /unknown method/i.test(msg)) return { ok: false, why: `${nameOf(m)} runs an older TermPocket: update it`, old: true };
      // The PC answered with an error code (refused, bad parameter, pairing refused): asking again
      // every minute would only add sockets through the relay.
      if (code && code !== 'E_NOROUTE') return { ok: false, why: msg, old: true };
      return { ok: false, why: msg };
    }
  }

  /**
   * The copies on (or off) on both computers → {ok, why?, pending?} (pending: the PC is set when it is
   * next online). skipCheck: the setup (handoff.js createSetup) ran mirrorPrecheck already.
   */
  async function setMirror(m, on, { skipCheck = false } = {}) {
    if (mirrorBusy.has(m.id)) return { ok: false, why: 'The copies are being set up already.' };
    const name = nameOf(m);
    const engine = engineOf(m);
    const say = (tone, text, sync = false) => { mirrorNotes.set(m.id, { tone, text, sync }); return text; };
    mirrorBusy.add(m.id);
    mirrorNotes.delete(m.id);
    renderList();
    try {
      if (on && !skipCheck) {
        const problem = await mirrorPrecheck(m, name, engine);
        if (problem) return { ok: false, why: say('warn', typeof problem === 'string' ? problem : problem.text, typeof problem === 'object' && problem.sync === true) };
      }
      const r = await mirrorConn().request('sync.mirror.set', { peer: { machineId: engine, name }, on }, { timeout: 20000 });
      if (r && typeof r === 'object') mirror = r;
      const peer = await setPeerMirror(m, on);
      if (peer.ok) {
        store.del(pendingKey(m.id));
        say('ok', on ? `${name} and this computer now keep a copy of each other's projects.` : `The copies are no longer kept up to date. Their folders stay on both computers.`);
        return { ok: true };
      }
      if (peer.old) {
        store.del(pendingKey(m.id));
        return { ok: false, why: say('warn', `Done on this computer, but not on ${name}: ${peer.why}. Then turn this off and on again.`) };
      }
      store.set(pendingKey(m.id), { on: !!on });
      return {
        ok: true,
        pending: true,
        why: say('warn', on
          ? `${name} could not be reached (${peer.why}), so it does not keep a copy of this computer's projects yet: that is done when ${name} is online again.`
          : `${name} could not be reached, so it keeps its copies of this computer's projects up to date until it is online again.`),
      };
    } catch (err) {
      return { ok: false, why: say('err', errText(err)) };
    } finally {
      mirrorBusy.delete(m.id);
      renderList();
      loadMirror();
    }
  }

  /** A PC answered a probe: finish what could not be set on it before. */
  async function retryPeerMirror(m) {
    const pending = store.get(pendingKey(m.id), null);
    if (!pending || typeof pending !== 'object' || mirrorBusy.has(m.id) || !mirrorAvailable()) return;
    const peer = await setPeerMirror(m, pending.on === true);
    if (!peer.ok && !peer.old) return;
    store.del(pendingKey(m.id));
    const name = nameOf(m);
    if (peer.ok) mirrorNotes.set(m.id, { tone: 'ok', text: pending.on === true ? `${name} now keeps a copy of this computer's projects too.` : `${name} no longer keeps its copies of this computer's projects up to date.` });
    else mirrorNotes.set(m.id, { tone: 'warn', text: `Not done on ${name}: ${peer.why}. Then turn this off and on again.` });
    renderList();
  }

  /** Another folder for the copies of a PC's projects (this computer's folder dialog). */
  async function changeMirrorFolder(m) {
    const tc = wb.app && wb.app.thisComputer;
    if (!tc || typeof tc.pickFolder !== 'function') return;
    const parent = await tc.pickFolder();
    if (!parent) return;
    const r = await mirrorConn().request('sync.mirror.set', { peer: { machineId: engineOf(m), name: nameOf(m) }, on: true, parent }, { timeout: 20000 });
    if (r && typeof r === 'object') mirror = r;
    mirrorNotes.set(m.id, { tone: 'ok', text: `New copies of ${nameOf(m)}'s projects go to ${parent}.` });
    renderList();
  }

  /* -------------------------------------------------------------- the same relay (D13) */
  function relayCandidates() {
    return (all || []).filter((m) => !isLocalEntry(m) && m.routes && m.routes.relay && !(cacheGet(m.id) || {}).rejected)
      .map((m) => ({ id: m.id, name: nameOf(m) }));
  }

  async function useSameRelay(id) {
    if (relayBusy) return;
    const m = findSaved(id);
    const name = m ? nameOf(m) : 'that PC';
    const i = await wb.dialog({
      message: `Use the same relay as ${name}?`,
      detail: `This PC gets the relay's address and key from ${name} and connects to the relay as a second PC, so your other devices can reach it through the relay too. Phones paired before keep opening ${name}.`,
      buttons: ['Use the Relay', 'Cancel'], type: 'info', cancelId: 1,
    });
    if (i !== 0) return;
    relayBusy = true;
    changed();
    try {
      const share = await bridge.relayShare(id);
      if (!share || typeof share.url !== 'string' || typeof share.key !== 'string') throw new Error(`${name} did not send its relay settings.`);
      const r = await bridge.relaySet({ url: share.url, key: share.key, default: false });
      offer = null;
      wb.notify(`This PC now uses the relay${r && r.version ? ` (version ${r.version})` : ''}.`, { severity: 'info', timeout: 8000 });
    } catch (err) {
      wb.notify(errText(err), { severity: 'error' }); // E_RELAY_OLD and E_RELAY are shown verbatim
    } finally {
      relayBusy = false;
      changed();
    }
  }

  /* -------------------------------------------------------------- Add a PC */
  /** Revoke a device this computer just got but cannot keep (best effort, 3 s). */
  function selfRevoke(origin, machineId, r) {
    const url = routeWsUrl(origin, machineId);
    if (!url || !r || typeof r.token !== 'string' || typeof r.deviceId !== 'string') return Promise.resolve();
    return tryRoute(url, {
      token: r.token, device: deviceName(), machineId, probe: true, timeoutMs: 3000,
      after: (call) => call('devices.revoke', { id: r.deviceId }, 3000),
    }).catch(() => {});
  }

  /** Is `origin` a relay (its /healthz names a relay version)? */
  async function isRelay(origin, machineId) {
    const health = await relayHealth(origin, machineId, { timeoutMs: 4000 });
    return !!(health && health.relay);
  }

  function startAdd(prefill = {}) {
    const p = prefill && typeof prefill === 'object' ? prefill : {};
    if (add && add.phase === 'waiting') { add.el.scrollIntoView({ block: 'nearest' }); return; }
    add = {
      phase: 'form',
      prefill: {
        origin: typeof p.origin === 'string' ? p.origin : '',
        machineId: typeof p.machineId === 'string' && MACHINE_RE.test(p.machineId) ? p.machineId : null,
        repairId: typeof p.repairId === 'string' ? p.repairId : null,
        name: typeof p.name === 'string' ? p.name : '',
        code: typeof p.code === 'string' ? p.code : '',
      },
    };
    renderAdd();
    changed();
    requestAnimationFrame(() => {
      if (!add || !add.el || !add.el.isConnected) return;
      add.el.scrollIntoView({ block: 'nearest' });
      (add.prefill.origin ? add.codeInput : add.addrInput).focus();
    });
  }

  function closeAdd() {
    if (add) {
      add.cancelled = true;
      // Closing the exchange socket ends a waiting request: the PC mints nothing (PROTOCOL §10.13).
      if (add.abort) add.abort.abort();
    }
    add = null;
    renderAdd();
    changed();
  }

  function renderAdd() {
    if (!add) {
      setChildren(addSlot,
        h('div', { class: 'tpw-actions' }, button('Add a PC…', { icon: 'add', onClick: () => { syncNote = null; startAdd(); } })),
        syncNote ? h('p', { class: ['tpw-result', `tone-${syncNote.tone}`] }, syncNote.text) : null);
      return;
    }
    const session = add;
    const repairing = !!session.prefill.repairId;
    const addr = h('input', {
      type: 'text', class: 'tpw-input', autocomplete: 'off', spellcheck: false, 'aria-label': 'Address',
      placeholder: 'Address of your relay or the PC\'s Tailscale name — or paste the pairing link',
    });
    addr.value = session.prefill.origin || '';
    addr.spellcheck = false; // h() skips `false` props
    const code = h('input', {
      type: 'text', class: ['tpw-input', 'tpw-code'], autocomplete: 'off', spellcheck: false, autocapitalize: 'characters',
      maxlength: '300', placeholder: 'Pairing code (XXXXX-XXXXX, or the 38-character computer code)', 'aria-label': 'Pairing code',
    });
    code.spellcheck = false;
    code.value = session.prefill.code ? (formatCode(normalizeCode(session.prefill.code) || '') || '') : '';
    let linkMachine = session.prefill.machineId;
    /** A pasted pairing link fills both fields. */
    const takeLink = (input) => {
      const text = input.value.trim();
      if (!/#pair=|[?&]m=/i.test(text)) return;
      const link = parsePairLink(text);
      if (!link || !link.origin) return;
      addr.value = link.origin;
      if (link.code) {
        const c = normalizeCode(link.code);
        if (c) code.value = formatCode(c);
      }
      if (link.machineId) linkMachine = link.machineId;
    };
    addr.addEventListener('input', () => takeLink(addr));
    code.addEventListener('input', () => takeLink(code));
    const status = h('p', { class: ['tpw-result', 'tone-err'], hidden: true });
    const waiting = h('div', { class: 'tpw-waiting', hidden: true }, ci('loading', { cls: 'tpw-spin' }), h('span', null, ''));
    const submit = h('button', { type: 'submit', class: ['wb-btn', 'primary', 'small'] }, repairing ? 'Pair Again' : 'Pair');
    const cancel = button('Cancel', { onClick: () => closeAdd() });
    const showError = (text, focus) => {
      status.textContent = text;
      status.hidden = !text;
      if (focus) focus.focus();
    };
    const setPhase = (phase, text = '') => {
      session.phase = phase;
      const busy = phase !== 'form';
      addr.disabled = busy;
      code.disabled = busy;
      submit.disabled = busy;
      waiting.hidden = !busy;
      waiting.lastChild.textContent = text;
    };

    async function pair() {
      if (session.phase !== 'form') return;
      showError('');
      const link = parsePairLink(addr.value.trim());
      if (!link || !link.origin) { showError('Enter the address of your relay or the PC\'s Tailscale name.', addr); return; }
      // 10 characters (pairing only) or 38 (pairing + sync key, M4): only the first 10 ever leave here.
      const typed = code.value.trim() ? code.value : (link.code || '');
      const problem = codeProblem(typed);
      if (problem) { showError(problem, code); return; }
      const { pair: c, sync: typedSync } = splitCode(typed);
      if (typedSync) {
        // The sync part's 2 check characters catch a typo before the one-time pairing code is used.
        setPhase('waiting', 'Checking the code…');
        let parsed;
        try { parsed = await syncCodeKid(typedSync); } catch { parsed = undefined; /* no WebCrypto: checked again after pairing */ }
        if (add !== session) return;
        setPhase('form');
        if (parsed === null || (parsed && !parsed.ok)) {
          showError('That code has a typo in its last 28 characters (the sync key): check it against the code on the PC.', code);
          return;
        }
      }
      const origin = link.origin;
      const hint = (link.machineId && MACHINE_RE.test(link.machineId) ? link.machineId : null) || linkMachine || null;
      const own = ownMachineId();
      if (hint && own && hint === own) { showError('That is this PC: make the code on the other PC.'); return; }
      setPhase('waiting', `Connecting to ${hostOf(origin)}…`);
      let r;
      let syncPart = null;
      try {
        const url = await pairSocketUrl(origin, { machineId: hint, code: c });
        session.abort = typeof AbortController === 'function' ? new AbortController() : null;
        const done = await pairWithCode(typed, (pairCode) => exchangeCode({
          url, code: pairCode, name: deviceName(), kind: 'computer', client: 'desktop',
          signal: session.abort ? session.abort.signal : undefined,
          onWaiting: (w) => {
            if (add !== session) return;
            const pc = w && typeof w.pc === 'string' && w.pc ? cleanName(w.pc) : 'the PC';
            waiting.lastChild.textContent = `Waiting for approval on ${pc}… Press Allow on that PC.`;
          },
        }));
        r = done.result;
        syncPart = done.sync;
      } catch (err) {
        if (add !== session) return;
        setPhase('form');
        showError(pairErrorText(err, origin));
        return;
      }
      const mid = r && typeof r.machineId === 'string' && MACHINE_RE.test(r.machineId) ? r.machineId : null;
      if (add !== session || session.cancelled) { selfRevoke(origin, mid, r); return; }
      waiting.lastChild.textContent = 'Saving the pairing…';
      let paired;
      try {
        paired = await finishPair(session, origin, r, mid);
      } catch (err) {
        if (add !== session) return;
        setPhase('form');
        showError(errText(err));
        return;
      }
      // Upload/Get from the computer code: never undoes the pairing; problems show under Add a PC.
      if (syncPart && paired) run(setUpSync(syncPart, paired.id, paired.name));
    }

    const form = h('form', { class: 'tpw-form', onSubmit: (e) => { e.preventDefault(); run(pair()); } },
      h('div', { class: 'tpw-sub-h' }, repairing ? `Pair again with ${session.prefill.name || 'the PC'}` : 'Add a PC'),
      addr, code, status, waiting,
      h('div', { class: 'tpw-actions' }, submit, cancel),
      h('p', { class: 'tpw-note' }, 'On the other PC: TermPocket tray › Pair a device… shows the code. That PC asks before this computer is added; the pairing is kept in this computer\'s keychain.'));
    session.el = form;
    session.addrInput = addr;
    session.codeInput = code;
    // Advanced sits outside the pairing form: Enter in its fields must not start a pairing.
    setChildren(addSlot, form, repairing ? null : advancedForm());
  }

  async function finishPair(session, origin, r, mid) {
    const own = ownMachineId();
    const fail = async (text) => { await selfRevoke(origin, mid, r); throw new Error(text); };
    if (!r || typeof r.token !== 'string' || typeof r.deviceId !== 'string') throw new Error('The PC sent an incomplete pairing.');
    if (mid && own && mid === own) await fail('That is this PC: make the code on the other PC.');
    const repairId = session.prefill.repairId;
    const saved = repairId ? findSaved(repairId) : null;
    const pcName = cleanName(r.name) || hostOf(origin);
    if (repairId && session.prefill.machineId && mid && mid !== session.prefill.machineId) {
      await fail(`That code is from ${pcName}, not from ${session.prefill.name || 'the PC you are pairing again'}. Make the code on that PC.`);
    }
    const routes = filterRoutes(r.routes, { usedOrigin: origin, saved: saved && saved.routes ? saved.routes : null });
    const o = httpOrigin(origin);
    if (o && routes.relay !== o && routes.tailscale !== o) {
      if (await isRelay(o, mid)) routes.relay = o;
      else routes.manual = o;
    }
    const input = { name: pcName, routes, deviceId: r.deviceId, token: r.token };
    if (mid) input.machineId = mid;
    if (repairId) input.id = repairId;
    let savedNow;
    try {
      savedNow = await bridge.machineSave(input);
    } catch (err) {
      const text = errText(err);
      await fail(/keychain/i.test(text)
        ? `This computer could not store the pairing (keychain): ${text}`
        : `This computer could not save ${pcName}: ${text}`);
    }
    const id = savedNow && typeof savedNow.id === 'string' ? savedNow.id : repairId;
    if (add === session) add = null;
    renderAdd();
    if (id) {
      // pairedAt: windows of that PC waiting on a rejected pairing reconnect (workbench.js, storage event)
      cachePut(id, { lastSeen: Date.now(), rejected: undefined, manualRejectedAt: undefined, pairedAt: Date.now() });
      states.delete(id);
    }
    if (repairId && typeof bridge.repaired === 'function') {
      try { bridge.repaired(repairId); } catch (err) { console.warn('[termpocket] repaired hook', err); }
    }
    // This window shows the new PC only when it has no folder; else offer Open.
    const hasFolder = typeof bridge.hasFolder === 'function' ? !!bridge.hasFolder() : !!wb.workspaceInfo;
    const switchNow = !!id && !hasFolder;
    if (repairId) wb.notify(`${pcName} is paired again.`, { severity: 'info', timeout: 5000 });
    else if (switchNow) wb.notify(`${pcName} was added. Opening it now.`, { severity: 'info', timeout: 5000 });
    else {
      wb.notify(`${pcName} was added.`, {
        severity: 'info', timeout: 10000,
        actions: id ? [{ label: 'Open', run: () => run(bridge.openWindow(id)) }] : [],
      });
    }
    if (bridge.machine.local && relayOff() && routes.relay && id) offer = { id, name: pcName };
    await refresh({ force: true });
    if (switchNow) run(bridge.openWindow(id));
    return { id, name: pcName };
  }

  /**
   * The sync part of a computer code (M4 §12.7), after a successful pairing with the PC `savedId`:
   * set this computer's sync key (asking before replacing a different one), then, when this
   * computer has no server credentials yet, enrol it through that PC (syncnet.enroll → syncnet.set).
   */
  async function setUpSync(sync, savedId, pcName) {
    const keyApi = wb.app && wb.app.syncKey;
    const conn = wb.app && wb.app.conn;
    const say = (tone, text) => { syncNote = { tone, text }; if (!add) renderAdd(); };
    if (!bridge.machine.local || !keyApi) {
      say('warn', `${pcName} is paired. For Upload/Get, enter the sync code (the last 28 characters of the code) in Welcome › Upload/Get in a window of this computer.`);
      return;
    }
    try {
      const parsed = await syncCodeKid(sync);
      if (!parsed || !parsed.ok) throw new Error('the sync part of the code has a typo (the check does not match): enter it in Welcome › Upload/Get');
      const st = await keyApi.status();
      if (st && st.state === 'locked') throw new Error('the sync key is locked: allow TermPocket in the keychain, then enter the sync code in Welcome › Upload/Get');
      const same = st && st.state === 'set' && typeof st.kid === 'string' && st.kid.toLowerCase() === parsed.kid;
      let keyText = same ? `same sync key as before (${kidText(parsed.kid)})` : '';
      if (!same) {
        if (st && (st.state === 'set' || st.state === 'error')) {
          const i = await wb.dialog({
            message: 'Replace this computer\'s sync key?',
            detail: `The code from ${pcName} carries another sync key. Uploads made with the old key can no longer be read here.`,
            buttons: ['Replace Key', 'Keep Mine'], type: 'warning', cancelId: 1,
          });
          if (i !== 0) {
            say('warn', `${pcName} is paired. This computer kept its own sync key, so it cannot read ${pcName}'s uploads.`);
            return;
          }
        }
        const r = await keyApi.set(sync);
        keyText = `sync key ${kidText((r && r.kid) || parsed.kid)}`;
      }
      const features = conn && conn.info && Array.isArray(conn.info.features) ? conn.info.features : [];
      if (conn && features.includes('sync')) {
        const s = await conn.request('syncnet.status', {}, { timeout: 15000 });
        if (s && s.state === 'none' && savedId && typeof bridge.syncEnroll === 'function') {
          const cred = await bridge.syncEnroll(savedId);
          await conn.request('syncnet.set', { url: cred.url, id: cred.id, secret: cred.secret }, { timeout: 20000 });
          keyText += `; uses ${pcName}'s server`;
        }
      }
      say('ok', `Upload/Get is ready on this computer (${keyText}).`);
    } catch (err) {
      say('err', `${pcName} is paired, but Upload/Get could not be set up: ${errText(err)}`);
      return;
    }
    // 2.4 (C1): the computer code is a full setup of "Keep working when a computer is off": the
    // consent line, the decision, the server, the download plan, the copies and handoff on both.
    if (conn && typeof conn.has === 'function' && conn.has(HANDOFF_FEATURE)) {
      try { await continueHandoff(savedId, pcName, say); } catch (err) { say('err', errText(err)); }
    }
  }

  /** setUpSync's steps 3 (consent), 4, 7, 8, 9 and 10 (handoff.js createSetup().pairFinish). */
  async function continueHandoff(savedId, pcName, say) {
    if (!all) await loadList();
    const m = findSaved(savedId);
    if (!m || !engineOf(m)) return;
    const pc = { id: m.id, name: nameOf(m) || pcName, machineId: engineOf(m) };
    const setup = createSetup({
      ...setupDeps(m),
      ask: handoffAsk(wb),
      step: (s, data) => say('ok', setupStepText(s, { pc: pc.name, here: thisLabel(), ...data })),
    });
    const r = await setup.pairFinish(pc);
    if (r.cancelled) return;
    if (!r.ok) { say('warn', r.text); return; }
    let p = null;
    try { p = await setup.progress(pc); } catch { p = null; }
    const done = p ? p.text : setupStepText('done', { pc: pc.name, here: thisLabel() });
    say(r.note ? 'warn' : 'ok', r.note ? `${done} ${r.note}` : done);
  }

  /** Is the saved PC `id` online now (probed when not known)? */
  async function checkOnline(id) {
    if (stateOf(id).status === 'online') return true;
    if (!(shown || []).some((x) => x.id === id)) await loadList();
    try { await probeOne(id); } catch { /* offline */ }
    return stateOf(id).status === 'online';
  }

  /** handoff.js createSetup's dependencies for the saved PC `m` (this computer's windows). */
  function setupDeps(m) {
    const engine = engineOf(m);
    const name = nameOf(m);
    const tc = wb.app && wb.app.thisComputer;
    const ms = (o) => (o && Number(o.timeout)) || 15000;
    return {
      call: (method, params, o) => (bridge.machine.local && mirrorConn()
        ? mirrorConn().request(method, params || {}, { timeout: ms(o) })
        : tc.call(method, params || {}, { timeout: ms(o) })),
      pcCall: (id, method, params, o) => bridge.pcCall(id, (call) => call(method, params || {}, { timeout: ms(o) })),
      syncKey: wb.app && wb.app.syncKey,
      store,
      here: () => thisLabel(),
      online: () => checkOnline(m.id),
      hasRelay: () => !relayOff(),
      precheck: () => mirrorPrecheck(m, name, engine),
      mirrorBoth: (pc, on) => setMirror(m, on, { skipCheck: true }),
    };
  }

  /** The saved PCs a window of this computer may set up (not this computer): [{id, name, machineId}]. */
  function savedPcs() {
    return (all || []).filter((m) => m && !isLocalEntry(m) && engineOf(m)).map((m) => ({ id: m.id, name: nameOf(m), machineId: engineOf(m) }));
  }

  /** Advanced: the M2 form (address + the PC's pairing token) for PCs without pairing codes. */
  function advancedForm() {
    const name = h('input', { type: 'text', class: 'tpw-input', placeholder: 'Name (e.g. Office PC)', autocomplete: 'off', spellcheck: false });
    const url = h('input', { type: 'text', class: 'tpw-input', placeholder: 'Address, e.g. https://pc.example.com', autocomplete: 'off', spellcheck: false });
    const token = h('input', { type: 'password', class: 'tpw-input', placeholder: 'Pairing token', autocomplete: 'off' });
    const err = h('p', { class: ['tpw-result', 'tone-err'], hidden: true });
    const say = (text, focus) => { err.textContent = text; err.hidden = !text; if (focus) focus.focus(); };
    const save = async () => {
      const link = parsePairLink(url.value.trim());
      const base = link && link.origin ? link.origin : null;
      if (!base) { say('Enter the PC’s address (http:// or https://).', url); return; }
      if (!token.value.trim()) { say('Enter the pairing token of that PC.', token); return; }
      try {
        const saved = await bridge.machineSave({ name: cleanName(name.value) || hostOf(base), url: base, token: token.value.trim() });
        token.value = '';
        if (saved && typeof saved.id === 'string') {
          cachePut(saved.id, { rejected: undefined, manualRejectedAt: undefined, pairedAt: Date.now() });
          states.delete(saved.id);
        }
        add = null;
        renderAdd();
        await refresh({ force: true });
      } catch (e) {
        say(errText(e));
      }
    };
    const box = h('div', { class: 'tpw-form' },
      h('p', { class: 'tpw-note' }, 'For a PC with an older TermPocket (no pairing codes): its address and the token from its pairing page.'),
      name, url, token, err,
      h('div', { class: 'tpw-actions' }, button('Save', { onClick: () => run(save()) })),
      h('p', { class: 'tpw-note' }, 'The token is kept in the system keychain, never in a plain file.'));
    for (const input of [name, url, token]) {
      input.addEventListener('keydown', (e) => { if (e.key === 'Enter') { e.preventDefault(); run(save()); } });
    }
    return h('details', { class: 'tpw-adv' }, h('summary', null, 'Advanced: address and token'), box);
  }

  /** Pair a saved PC again (its pairing was rejected or revoked): Add, prefilled, keeping its entry. */
  async function repair(id) {
    if (!all) await loadList();
    const m = findSaved(id);
    if (!m) { wb.notify('That PC is not saved any more: add it again.', { severity: 'warning' }); startAdd(); return; }
    const r = m.routes && typeof m.routes === 'object' ? m.routes : {};
    startAdd({
      origin: httpOrigin(r.relay) || httpOrigin(r.tailscale) || httpOrigin(r.manual) || httpOrigin(m.url) || '',
      machineId: m.machineId || null,
      repairId: m.id,
      name: nameOf(m),
    });
  }

  /* -------------------------------------------------------------- API */
  renderList();
  renderAdd();
  // Only the list here (relay offers, cached Continue rows): the probes start when the Welcome page
  // is shown (refresh() from welcome.js), so a folder window with editors opens no extra sockets.
  loadList();

  return {
    card: () => cardNode,
    continueRows,
    continueData,
    refresh,
    startAdd,
    repair: (id) => run(repair(id)),
    setOwnRecent(list) {
      ownRecent = Array.isArray(list) ? list : null;
      try { onChange(); } catch (err) { console.warn('[termpocket] pcs onChange', err); }
    },
    relayCandidates,
    useSameRelay: (id) => run(useSameRelay(id)),
    // 2.4 "Keep working when a computer is off" (welcome.js, handoff-ui.js):
    savedPcs,
    /** This computer's sync.mirror.get (null: not read, or not a window of this computer). */
    mirror: () => mirror,
    /** createSetup's dependencies for the saved PC `id` (null when it is not saved). */
    setupDeps: (id) => { const m = findSaved(id); return m ? setupDeps(m) : null; },
    /** "Copy its projects only": today's copies (a PC on 2.3). */
    copyOnly: (id) => { const m = findSaved(id); if (m) run(setMirror(m, true)); },
    dispose() {
      disposed = true;
      clearInterval(timer);
      window.removeEventListener('focus', onFocus);
      for (const off of offMirror) { try { off(); } catch { /* ignore */ } }
      queue.length = 0;
    },
  };
}
