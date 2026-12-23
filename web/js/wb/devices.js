// Devices of this PC (PROTOCOL §10.13) for the desktop app's Welcome page (welcome.js, This PC):
//
//   renderDevicesCard({wb, conn, onPair}) → {node, refresh(), dispose()}
//       the Devices card: paired devices (kind, name, online via … / last seen …, "this device",
//       "has your relay key") with Rename (this PC only), Kick (online), Revoke; the legacy pairing
//       switch; pairing requests waiting for an answer (Allow / Deny, countdown); "Pair a device…".
//   installDeviceNotices({wb, conn}) → dispose
//       toasts in windows of this PC: "<name> wants to connect …" (Allow / Deny, closed when the
//       request ends) and "<name> connected (relay)".
//
// Everything goes through the window's own connection (devices.*, pair.approve); the PC decides what
// a caller may do (most of it is "this PC only": conn.info.deviceId === 'local'). Remote strings
// (device names, IP addresses) are rendered with textContent only (h() children). No Tauri code.

import { h, setChildren } from '../ui.js';
import { ci, inlineInput } from './base.js';

const VIA_LABEL = { relay: 'relay', tailscale: 'Tailscale', direct: 'local network', local: 'this PC' };
const VIA_TEXT = { relay: 'through your relay', tailscale: 'over Tailscale', direct: 'on the local network', local: 'from this PC' };
const KIND_ICON = { computer: 'vm', phone: 'remote', browser: 'window' };
const KINDS = new Set(['computer', 'phone', 'browser']);
const REFRESH_DEBOUNCE_MS = 150;
const LEGACY_OFF_DETAIL = 'Those phones stop working until they are paired again with a code; a VS Code window on another computer stops connecting too. TermPocket on this PC is not affected.';

/** "relay" | "Tailscale" | "local network" | "this PC" for a socket's via. */
export function viaLabel(via) {
  return VIA_LABEL[via] || 'local network';
}

/** "through your relay" | "over Tailscale" | "on the local network" | "from this PC". */
export function viaText(via) {
  return VIA_TEXT[via] || VIA_TEXT.direct;
}

/** "just now" · "5 min ago" · "3 h ago" · "2 days ago" · a date; null/0 → "never". */
export function agoText(ms, now = Date.now()) {
  const t = Number(ms);
  if (!Number.isFinite(t) || t <= 0) return 'never';
  const s = Math.max(0, Math.round((now - t) / 1000));
  if (s < 60) return 'just now';
  const min = Math.round(s / 60);
  if (min < 60) return `${min} min ago`;
  const hours = Math.round(min / 60);
  if (hours < 24) return `${hours} h ago`;
  const days = Math.round(hours / 24);
  if (days < 14) return `${days} day${days === 1 ? '' : 's'} ago`;
  try { return new Date(t).toLocaleDateString(undefined, { year: 'numeric', month: 'short', day: 'numeric' }); } catch { return `${days} days ago`; }
}

const errText = (err) => (err && err.message) || String(err || 'Unknown error');
const isLocal = (conn) => !!(conn && conn.info && conn.info.deviceId === 'local');
const hasDevices = (conn) => !!(conn && conn.info && Array.isArray(conn.info.features) && conn.info.features.includes('devices'));
const str = (v, max = 64) => (typeof v === 'string' ? v.slice(0, max) : '');
const kindOf = (k) => (KINDS.has(k) ? k : 'browser');

/** devices.list result → a defensive copy with the documented fields only. */
function normalizeList(r) {
  const o = r && typeof r === 'object' ? r : {};
  const devices = (Array.isArray(o.devices) ? o.devices : [])
    .filter((d) => d && typeof d.id === 'string')
    .map((d) => ({
      id: d.id,
      name: str(d.name) || d.id,
      kind: kindOf(d.kind),
      createdAt: Number(d.createdAt) || null,
      lastSeen: Number(d.lastSeen) || null,
      via: typeof d.via === 'string' ? d.via : null,
      online: d.online === true,
      current: d.current === true,
      relayKeyShared: d.relayKeyShared === true,
    }));
  const lg = o.legacy && typeof o.legacy === 'object' ? o.legacy : {};
  const legacy = { enabled: lg.enabled !== false, lastSeen: Number(lg.lastSeen) || null, online: Number(lg.online) || 0 };
  const pending = (Array.isArray(o.pending) ? o.pending : [])
    .filter((p) => p && typeof p.req === 'string')
    .map((p) => ({ req: p.req, name: str(p.name) || 'A device', kind: kindOf(p.kind), via: str(p.via, 16), ip: str(p.ip), expires: Number(p.expires) || 0 }));
  return { devices, legacy, pending, you: str(o.you, 40), warning: typeof o.warning === 'string' ? o.warning : '' };
}

function iconButton(icon, title, onClick, { disabled = false } = {}) {
  return h('button', {
    type: 'button', class: 'tpw-icon-btn', title, 'aria-label': title, disabled,
    onClick: (e) => { e.stopPropagation(); if (!disabled) onClick(); },
  }, ci(icon));
}

function textButton(label, { primary = false, disabled = false, title, onClick } = {}) {
  return h('button', {
    type: 'button', class: ['wb-btn', primary ? 'primary' : 'secondary', 'small'], disabled, title: title || null,
    onClick: (e) => { if (!e.currentTarget.disabled && onClick) onClick(); },
  }, label);
}

const secondsLeft = (expires, now = Date.now()) => Math.max(0, Math.ceil((expires - now) / 1000));
const countdownText = (expires) => {
  const s = secondsLeft(expires);
  return s >= 60 ? `${Math.floor(s / 60)}:${String(s % 60).padStart(2, '0')} left` : `${s} s left`;
};

/**
 * The Devices card. opts: {wb, conn, onPair?} — onPair opens "Pair a device…" (bridge.pairDevice).
 * → {node, refresh(), dispose()}
 */
export function renderDevicesCard({ wb, conn, onPair } = {}) {
  const node = h('section', { class: 'tpw-card tpw-devices', 'aria-label': 'Devices' });
  let data = null;           // normalizeList() result, or null before the first load
  let error = '';
  let unsupported = false;   // the PC's engine has no devices feature (older, or the previous install)
  let loading = false;
  let again = false;
  let advice = '';           // relay key rotation advice after revoking a device that had the key
  let renaming = null;       // id of the device whose name is being edited
  const busy = new Set();    // ids / reqs with a request in flight
  const countdowns = new Map(); // req → text node
  let debounce = null;
  let ticker = null;
  let disposed = false;
  const offs = [];

  const notify = (msg, opts) => { try { wb.notify(msg, opts); } catch { /* no notifications */ } };
  const ask = (opts) => (wb && typeof wb.dialog === 'function' ? wb.dialog(opts) : Promise.resolve(0));

  async function refresh() {
    if (disposed) return;
    if (loading) { again = true; return; }
    if (!conn.online) { render(); return; }
    if (!hasDevices(conn)) { unsupported = true; data = null; render(); return; }
    loading = true;
    try {
      data = normalizeList(await conn.request('devices.list', {}, { timeout: 10000 }));
      error = '';
      unsupported = false;
    } catch (err) {
      if (/unknown method/i.test(errText(err))) unsupported = true;
      else error = `Could not read the devices: ${errText(err)}`;
    } finally {
      loading = false;
    }
    if (disposed) return;
    render();
    if (again) { again = false; refresh(); }
  }
  function soon() {
    clearTimeout(debounce);
    debounce = setTimeout(() => { debounce = null; refresh(); }, REFRESH_DEBOUNCE_MS);
  }

  /* -------------------------------------------------------------- actions */
  async function act(key, fn) {
    if (busy.has(key)) return;
    busy.add(key);
    render();
    try { await fn(); } catch (err) { notify(errText(err), { severity: 'error' }); }
    busy.delete(key);
    if (!disposed) refresh();
  }
  const answer = (r, allow) => act(r.req, async () => {
    try {
      await conn.request('pair.approve', { req: r.req, allow }, { timeout: 10000 });
    } catch (err) {
      if (err && err.code === 'E_PAIR') { notify(`The request from ${r.name} has already ended.`, { severity: 'info' }); return; }
      throw err;
    }
  });
  const kick = (d) => act(d.id, async () => {
    const r = await conn.request('devices.kick', { id: d.id }, { timeout: 10000 });
    const n = (r && Number(r.closed)) || 0;
    notify(n ? `${d.name} was disconnected. It reconnects by itself; revoke it to keep it out.` : `${d.name} was not connected.`, { timeout: 5000 });
  });
  async function revoke(d) {
    const i = await ask({
      message: `Revoke ${d.name}?`,
      detail: `${d.name} can no longer connect. Pair it again to bring it back.${d.relayKeyShared ? ' It has your relay key: change RELAY_KEY afterwards (docs/relay.md).' : ''}${d.kind === 'computer' ? ' If it could Upload/Get: remove it under Upload/Get and rotate the sync key.' : ''}`,
      buttons: ['Revoke', 'Cancel'], type: 'warning', cancelId: 1,
    });
    if (i !== 0) return;
    await act(d.id, async () => {
      const r = await conn.request('devices.revoke', { id: d.id }, { timeout: 10000 });
      if (r && r.relayKeyShared) {
        advice = `${d.name} had your relay key: change RELAY_KEY on the relay and in relay.json on your PCs (docs/relay.md).`;
        notify(advice, { severity: 'warning', timeout: 30000 });
      }
    });
  }
  async function rename(d, slot) {
    if (renaming) return;
    renaming = d.id;
    const name = await inlineInput(slot, {
      value: d.name,
      validate: (v) => {
        // eslint-disable-next-line no-control-regex
        const clean = String(v).replace(/[\u0000-\u001f\u007f]/g, '').trim();
        if (!clean) return 'Enter a name.';
        if (clean.length > 64) return 'At most 64 characters.';
        return null;
      },
    });
    renaming = null;
    if (name && name !== d.name) {
      await act(d.id, () => conn.request('devices.rename', { id: d.id, name }, { timeout: 10000 }));
    } else {
      render();
    }
  }
  async function setLegacy(enabled) {
    if (!enabled) {
      const i = await ask({
        message: 'Turn off legacy pairing?', detail: LEGACY_OFF_DETAIL,
        buttons: ['Turn off', 'Cancel'], type: 'warning', cancelId: 1,
      });
      if (i !== 0) { render(); return; }
    }
    await act('legacy', async () => {
      const r = await conn.request('devices.legacy', { enabled }, { timeout: 10000 });
      const n = (r && Number(r.closed)) || 0;
      if (!enabled && n) notify(`Legacy pairing is off: ${n} connection${n === 1 ? ' was' : 's were'} closed.`, { timeout: 6000 });
    });
  }
  const kickLegacy = () => act('legacy', async () => {
    const r = await conn.request('devices.kick', { id: 'legacy' }, { timeout: 10000 });
    const n = (r && Number(r.closed)) || 0;
    notify(`${n} legacy connection${n === 1 ? ' was' : 's were'} closed. They reconnect by themselves unless legacy pairing is off.`, { timeout: 6000 });
  });

  /* -------------------------------------------------------------- rendering */
  function deviceRow(d, local) {
    const nameSlot = h('span', { class: 'tpw-entry-label' }, d.name);
    const notes = [];
    if (d.online) notes.push(`online via ${viaLabel(d.via)}`);
    else notes.push(d.lastSeen ? `last seen ${agoText(d.lastSeen)}` : 'not connected yet');
    notes.push(d.kind);
    if (d.relayKeyShared) notes.push('has your relay key');
    const working = busy.has(d.id);
    return h('li', { class: ['tpw-device', d.online && 'online'] },
      h('div', {
        class: ['tpw-row', 'tpw-device-main', d.online && 'tone-ok'], style: { flex: '1', minWidth: '0' },
        title: d.online ? `${d.name} is connected via ${viaLabel(d.via)}` : d.name,
      },
        ci(KIND_ICON[d.kind] || 'window'),
        h('span', { class: 'tpw-entry-text' },
          h('span', { class: 'tpw-device-name' }, nameSlot,
            d.current ? h('span', { class: 'tpw-badge', style: { marginLeft: '6px', fontSize: '11px', opacity: '0.8' } }, '(this device)') : null),
          h('span', { class: ['tpw-entry-sub', d.relayKeyShared && 'tone-warn'] }, notes.join(' · ')))),
      local ? iconButton('edit', `Rename ${d.name}`, () => rename(d, nameSlot), { disabled: working || !!renaming }) : null,
      local && d.online ? iconButton('debug-disconnect', `Disconnect ${d.name} (it reconnects)`, () => kick(d), { disabled: working }) : null,
      local || d.current ? iconButton('trash', `Revoke ${d.name}`, () => revoke(d), { disabled: working }) : null);
  }

  function pendingRow(r) {
    const left = h('span', null, countdownText(r.expires));
    countdowns.set(r.req, left);
    const working = busy.has(r.req);
    return h('li', { class: 'tpw-pending', style: { flexDirection: 'column', alignItems: 'flex-start', marginBottom: '8px' } },
      h('div', { class: 'tpw-row tone-warn' }, ci('bell'),
        h('span', { class: 'tpw-entry-text' },
          h('span', { class: 'tpw-entry-label' }, `${r.name} (${r.kind}) wants to connect ${viaText(r.via)}`),
          h('span', { class: 'tpw-entry-sub' }, r.ip ? `from ${r.ip} · ` : '', left))),
      h('div', { class: 'tpw-actions', style: { marginTop: '4px' } },
        textButton('Deny', { disabled: working, onClick: () => answer(r, false) }),
        textButton('Allow', { primary: true, disabled: working, onClick: () => answer(r, true) })));
  }

  function legacySection(lg, local) {
    const parts = [];
    if (lg.online) parts.push(`${lg.online} online`);
    parts.push(lg.lastSeen ? `last seen ${agoText(lg.lastSeen)}` : 'not seen yet');
    const box = h('input', {
      type: 'checkbox', checked: lg.enabled, disabled: !local || busy.has('legacy'),
      onChange: (e) => setLegacy(!!e.currentTarget.checked),
    });
    return [
      h('div', { class: 'tpw-sub-h' }, 'Legacy pairing'),
      h('label', { class: 'tpw-check', title: local ? null : 'Only TermPocket on this PC can change this' }, box,
        h('span', null, 'Accept the old pairing link (phones paired with the old QR link) — ', parts.join(', '))),
      local && lg.online ? h('div', { class: 'tpw-actions' }, textButton('Disconnect them', { disabled: busy.has('legacy'), onClick: kickLegacy })) : null,
      !lg.enabled ? h('p', { class: 'tpw-note' }, 'Off: only devices paired with a code (and TermPocket on this PC) can connect.') : null,
    ];
  }

  function render() {
    if (disposed) return;
    if (renaming) return; // keep the inline name editor
    countdowns.clear();
    const local = isLocal(conn);
    const nodes = [h('h2', null, 'Devices')];
    if (!conn.online) {
      nodes.push(h('p', { class: 'tpw-note' }, 'Not connected to TermPocket on this PC.'));
    } else if (unsupported) {
      nodes.push(h('p', { class: 'tpw-note' }, 'Update TermPocket on this PC to manage devices.'));
    } else if (!data) {
      nodes.push(h('p', { class: 'tpw-note' }, error || 'Loading…'));
    } else {
      if (error) nodes.push(h('p', { class: ['tpw-result', 'tone-err'] }, error));
      if (data.warning) nodes.push(h('div', { class: 'tpw-row tone-warn' }, ci('warning'), h('span', null, data.warning)));
      if (advice) {
        nodes.push(h('div', { class: 'tpw-row tone-warn' }, ci('warning'), h('span', null, advice)),
          h('div', { class: 'tpw-actions' }, textButton('Dismiss', { onClick: () => { advice = ''; render(); } })));
      }
      const pending = local ? data.pending.filter((r) => !r.expires || r.expires > Date.now()) : [];
      if (pending.length) {
        nodes.push(h('div', { class: 'tpw-sub-h' }, 'Waiting for your answer'),
          h('ul', { class: 'tpw-pcs' }, pending.map(pendingRow)));
      }
      nodes.push(h('div', { class: 'tpw-sub-h' }, 'Paired devices'));
      if (data.devices.length) nodes.push(h('ul', { class: 'tpw-pcs' }, data.devices.map((d) => deviceRow(d, local))));
      else nodes.push(h('p', { class: 'tpw-note' }, 'No device is paired with a code yet.'));
      nodes.push(legacySection(data.legacy, local));
    }
    if (typeof onPair === 'function' && local) {
      nodes.push(h('div', { class: 'tpw-actions' },
        textButton('Pair a device…', { primary: true, title: 'Show a pairing code for a phone or another computer', onClick: () => { Promise.resolve().then(onPair).catch((err) => notify(errText(err), { severity: 'error' })); } })));
    }
    setChildren(node, nodes);
    syncTicker();
  }

  function syncTicker() {
    if (countdowns.size && !ticker) {
      ticker = setInterval(() => {
        if (disposed) return;
        let ended = false;
        for (const r of (data && data.pending) || []) {
          const el = countdowns.get(r.req);
          if (!el) continue;
          if (r.expires && r.expires <= Date.now()) ended = true;
          else el.textContent = countdownText(r.expires);
        }
        if (ended) refresh();
      }, 1000);
    } else if (!countdowns.size && ticker) {
      clearInterval(ticker);
      ticker = null;
    }
  }

  for (const ev of ['devices.changed', 'pair.pending', 'pair.done']) offs.push(conn.on(ev, soon));
  offs.push(conn.on('ready', () => { unsupported = false; refresh(); }));
  offs.push(conn.on('features.changed', soon));
  offs.push(conn.on('status', () => { if (!conn.online) render(); }));
  render();
  refresh();

  return {
    node,
    refresh,
    dispose() {
      disposed = true;
      clearTimeout(debounce);
      if (ticker) clearInterval(ticker);
      ticker = null;
      for (const off of offs.splice(0)) { try { off(); } catch { /* ignore */ } }
    },
  };
}

/**
 * Toasts for this PC's own windows: a pairing request (Deny / Allow; closed when the request ends)
 * and "<name> connected (<via>)". Only while the window's connection is This PC itself.
 * → dispose()
 */
export function installDeviceNotices({ wb, conn } = {}) {
  const open = new Map(); // req → {close}
  const timers = new Map();
  const offs = [];
  let disposed = false;

  const forget = (req) => {
    open.delete(req);
    clearTimeout(timers.get(req));
    timers.delete(req);
  };
  function answer(r, allow) {
    forget(r.req);
    conn.request('pair.approve', { req: r.req, allow }, { timeout: 10000 }).catch((err) => {
      if (err && err.code === 'E_PAIR') wb.notify(`The request from ${r.name || 'that device'} has already ended.`, { severity: 'info' });
      else wb.notify(`Could not answer the pairing request: ${errText(err)}`, { severity: 'error' });
    });
  }
  function showRequest(p) {
    if (disposed || !isLocal(conn) || !p || typeof p.req !== 'string' || open.has(p.req)) return;
    const expires = Number(p.expires);
    const left = Number.isFinite(expires) && expires > 0 ? expires - Date.now() : 120000;
    if (left <= 0) return;
    const r = { req: p.req, name: str(p.name) || 'A device', kind: kindOf(p.kind), via: str(p.via, 16), ip: str(p.ip) };
    const timeout = Math.min(120000, left);
    const handle = wb.notify(
      `${r.name} (${r.kind}) wants to connect ${viaText(r.via)}${r.ip ? ` from ${r.ip}` : ''}. Allow it only if you are pairing that device right now.`,
      {
        severity: 'warning', timeout,
        actions: [{ label: 'Deny', run: () => answer(r, false) }, { label: 'Allow', run: () => answer(r, true) }],
      });
    open.set(r.req, handle);
    timers.set(r.req, setTimeout(() => { if (open.get(r.req) === handle) forget(r.req); }, timeout + 1000));
  }
  function onDone(p) {
    const req = p && typeof p.req === 'string' ? p.req : null;
    if (!req) return;
    const handle = open.get(req);
    forget(req);
    if (handle && typeof handle.close === 'function') handle.close();
  }
  function onConnected(p) {
    if (disposed || !isLocal(conn) || !p || typeof p !== 'object') return;
    const name = str(p.name) || 'A device';
    wb.notify(`${name} connected (${viaLabel(p.via)})`, { timeout: 5000 });
  }
  async function catchUp() {
    // Requests that were already waiting when this window connected.
    if (disposed || !isLocal(conn) || !hasDevices(conn)) return;
    try {
      const list = normalizeList(await conn.request('devices.list', {}, { timeout: 10000 }));
      for (const r of list.pending) showRequest(r);
    } catch { /* an older engine: nothing to show */ }
  }

  offs.push(conn.on('pair.pending', showRequest));
  offs.push(conn.on('pair.done', onDone));
  offs.push(conn.on('device.connected', onConnected));
  offs.push(conn.on('ready', () => { catchUp(); }));
  if (conn.online) catchUp();

  return function dispose() {
    disposed = true;
    for (const off of offs.splice(0)) { try { off(); } catch { /* ignore */ } }
    for (const [req, handle] of [...open]) {
      forget(req);
      try { handle.close(); } catch { /* ignore */ }
    }
  };
}
