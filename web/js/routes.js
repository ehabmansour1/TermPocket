// Routes to another PC for the TermPocket desktop app (M3 spec §8.1, D9, D20, D22). Desktop-only,
// no DOM: the windows (apps/desktop/ui/workbench.js) and the Welcome page's PCs card (wb/pcs.js)
// use it; agent/test/routes.test.mjs runs it in Node.
//
//   tryRoute      one short WebSocket to a route: auth {token, client:'desktop', device, probe},
//                 the identity check (machineId) and optionally one or two calls, then close 1000
//   pickRoute     "happy eyeballs" over a PC's routes: Tailscale first, the relay and a typed
//                 address one second later; the first route that authenticates as the expected PC
//   filterRoutes  routes learned over the wire, filtered before they are saved (D22)
//   relayHealth   GET <relay>/healthz?m= (CORS on relay 1.1) for "offline since" and the version
//   cache*        the per-PC cache in localStorage ('termpocket.pcs.<id>'): last seen, last route,
//                 "rejected", and the PC's Recent folders for "Continue" while it is offline (D12)
//   mergeContinue "Continue where you left off" across PCs
//   offlineText   "DESKTOP-PC is offline since 12:40"
//
// Tokens never leave this module except inside the auth frame; nothing here stores or logs them.

export const MACHINE_RE = /^[0-9A-Za-z_-]{8,64}$/;
const CACHE_PREFIX = 'termpocket.pcs.';
const CACHE_RECENT_MAX = 20;
const OPEN_ON_MAX = 16;
const DAYS = ['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat'];
const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];

/** Start delay and timeout per route kind (ms): Tailscale at once, the others one second later. */
export const ROUTE_DELAYS = Object.freeze({ tailscale: 0, local: 0, relay: 1000, manual: 1000 });
export const ROUTE_TIMEOUTS = Object.freeze({ tailscale: 2500, local: 5000, relay: 8000, manual: 5000 });

const errText = (err) => (err && err.message) || String(err || 'Unknown error');

/* ------------------------------------------------------------------ URLs */

/**
 * The http(s) origin of a URL in any of the forms the app meets ("wss://h/ws?m=…", "https://h",
 * "http://100.64.0.1:8765/"), or null. ws → http, wss → https.
 */
export function httpOrigin(url) {
  if (typeof url !== 'string' || !url) return null;
  let u;
  try { u = new URL(url.trim()); } catch { return null; }
  const proto = u.protocol === 'wss:' ? 'https:' : u.protocol === 'ws:' ? 'http:' : u.protocol;
  if ((proto !== 'https:' && proto !== 'http:') || !u.hostname || u.username || u.password) return null;
  return `${proto}//${u.host}`.toLowerCase();
}

/** The /ws URL of a PC reached at `origin` (`?m=` when the machine id is known). */
export function routeWsUrl(origin, machineId = null) {
  const o = httpOrigin(origin);
  if (!o) return null;
  const base = `${o.startsWith('https:') ? 'wss:' : 'ws:'}${o.slice(o.indexOf('//'))}/ws`;
  return typeof machineId === 'string' && MACHINE_RE.test(machineId) ? `${base}?m=${encodeURIComponent(machineId)}` : base;
}

/**
 * A route whose answer can be trusted to come from the PC it names: Tailscale, or the relay with
 * `?m=` (the relay never hands an `m` client to another PC). A typed address (an IP the DHCP
 * server may have given to another TermPocket PC) is not.
 */
export function isVerifiedRoute(route) {
  if (!route || typeof route.wsUrl !== 'string') return false;
  if (route.kind === 'tailscale') return true;
  if (route.kind !== 'relay') return false;
  try { return !!new URL(route.wsUrl).searchParams.get('m'); } catch { return false; }
}

/* ------------------------------------------------------------------ one route */

/**
 * tryRoute(wsUrl, {token, device, machineId, timeoutMs, after, probe = true, signal}) →
 *   {ok: true, url, info, value, error?}        info = the auth result; value = await after(call, info)
 * | {ok: false, reason, detail}                 reason: offline | unknown-pc | rejected | revoked |
 *                                               wrong-pc | old-relay | unreachable
 * Opens a WebSocket, sends auth {token, client:'desktop', device, probe}; info.machineId differing
 * from `machineId` (both known) → 'wrong-pc'. `after(call, info)` may make one or two calls with
 * call(m, p, ms) → Promise (a failure there keeps ok:true and sets `error`). The socket is always
 * closed with 1000. `timeoutMs` covers connecting and auth; each call has its own timeout.
 * Never rejects.
 */
export function tryRoute(wsUrl, {
  token, device = '', machineId = null, timeoutMs = 8000, after = null, probe = true, signal = null,
  WebSocketImpl = globalThis.WebSocket,
} = {}) {
  return new Promise((resolve) => {
    let ws = null;
    let done = false;
    let opened = false;
    let authed = false;
    let closed = false; // closed after auth: calls fail at once (send() on a closed socket is silent)
    let nextId = 2;
    const calls = new Map(); // id → {resolve, reject, timer}
    const onAbort = () => finish({ ok: false, reason: 'unreachable', detail: 'cancelled' });
    const timer = setTimeout(() => finish({ ok: false, reason: 'unreachable', detail: opened ? 'the PC did not answer in time' : 'timed out' }), Math.max(1, Number(timeoutMs) || 8000));

    function failCalls(why) {
      for (const [, c] of calls) { clearTimeout(c.timer); c.reject(new Error(why)); }
      calls.clear();
    }
    function finish(result) {
      if (done) return;
      done = true;
      clearTimeout(timer);
      if (signal) signal.removeEventListener('abort', onAbort);
      failCalls('closed');
      if (ws) {
        ws.onopen = ws.onmessage = ws.onerror = ws.onclose = null;
        try { ws.close(1000); } catch { /* already closed */ }
      }
      resolve(result);
    }
    function send(obj) {
      try { ws.send(JSON.stringify(obj)); return true; } catch { return false; }
    }
    /** One request on the authenticated socket. */
    function call(m, p, ms = 8000) {
      return new Promise((res, rej) => {
        if (done || !authed || closed) { rej(new Error('not connected')); return; }
        const id = nextId++;
        const t = setTimeout(() => {
          if (calls.delete(id)) rej(new Error(`Timed out waiting for the PC (${m})`));
        }, Math.max(1, Number(ms) || 8000));
        calls.set(id, { resolve: res, reject: rej, timer: t });
        if (!send({ t: 'req', id, m, p: p ?? {} })) {
          clearTimeout(t);
          calls.delete(id);
          rej(new Error('send failed'));
        }
      });
    }
    function onAuth(msg) {
      if (!msg.ok) {
        const e = typeof msg.e === 'string' ? msg.e : 'bad token';
        if (/^first message must be/.test(e)) finish({ ok: false, reason: 'unreachable', detail: `not a TermPocket PC that this app can use (${e})` });
        else finish({ ok: false, reason: e === 'revoked' ? 'revoked' : 'rejected', detail: e });
        return;
      }
      const info = msg.r && typeof msg.r === 'object' ? msg.r : {};
      if (machineId && typeof info.machineId === 'string' && info.machineId && info.machineId !== machineId) {
        const who = typeof info.hostname === 'string' && info.hostname ? info.hostname : 'another PC';
        finish({ ok: false, reason: 'wrong-pc', detail: `this address answered as ${who}` });
        return;
      }
      authed = true;
      clearTimeout(timer);
      if (typeof after !== 'function') { finish({ ok: true, url: wsUrl, info }); return; }
      Promise.resolve()
        .then(() => after(call, info))
        .then((value) => finish({ ok: true, url: wsUrl, info, value }),
          (err) => finish({ ok: true, url: wsUrl, info, value: undefined, error: err instanceof Error ? err : new Error(errText(err)) }));
    }

    if (signal) {
      if (signal.aborted) { onAbort(); return; }
      signal.addEventListener('abort', onAbort);
    }
    if (typeof WebSocketImpl !== 'function' || typeof wsUrl !== 'string' || !/^wss?:\/\//i.test(wsUrl)) {
      finish({ ok: false, reason: 'unreachable', detail: 'no usable address' });
      return;
    }
    try {
      ws = new WebSocketImpl(wsUrl);
    } catch (err) {
      ws = null;
      finish({ ok: false, reason: 'unreachable', detail: errText(err) });
      return;
    }
    ws.onopen = () => {
      opened = true;
      const p = { token: typeof token === 'string' ? token : '', client: 'desktop' };
      const dev = typeof device === 'string' ? device.trim().slice(0, 64) : '';
      if (dev) p.device = dev;
      if (probe === true) p.probe = true;
      if (!send({ t: 'req', id: 1, m: 'auth', p })) finish({ ok: false, reason: 'unreachable', detail: 'send failed' });
    };
    ws.onmessage = (e) => {
      if (done || typeof e.data !== 'string') return;
      let msg;
      try { msg = JSON.parse(e.data); } catch { return; }
      if (!msg || typeof msg !== 'object' || msg.t !== 'res') return;
      if (msg.id === 1 && !authed) { onAuth(msg); return; }
      const c = calls.get(msg.id);
      if (!c) return;
      calls.delete(msg.id);
      clearTimeout(c.timer);
      if (msg.ok) c.resolve(msg.r);
      else c.reject(Object.assign(new Error(typeof msg.e === 'string' ? msg.e : 'request failed'), typeof msg.code === 'string' ? { code: msg.code } : {}));
    };
    ws.onerror = () => { /* a close event follows */ };
    ws.onclose = (e) => {
      if (done) return;
      const code = Number(e && e.code) || 1006;
      const reason = e && typeof e.reason === 'string' ? e.reason : '';
      if (authed) { closed = true; failCalls(reason || 'connection closed'); return; } // `after` settles the result
      if (code === 4503) finish({ ok: false, reason: /unknown pc/i.test(reason) ? 'unknown-pc' : 'offline', detail: reason || 'PC offline' });
      else if (code === 4401) finish({ ok: false, reason: reason === 'revoked' ? 'revoked' : 'rejected', detail: reason || 'bad token' });
      else if (code === 4429) finish({ ok: false, reason: 'unreachable', detail: 'too many failed attempts: waiting' });
      else finish({ ok: false, reason: 'unreachable', detail: reason || (opened ? `connection closed (${code})` : 'cannot connect') });
    };
  });
}

/* ------------------------------------------------------------------ the race */

/**
 * pickRoute(routes, {token, device, machineId, probe, after, delays?, timeouts?}) →
 *   {route, info, value, error?, failed}  the first route that authenticated as the expected PC
 *                                         (failed: the routes that had already failed), or
 *   {failed: [{kind, reason, detail, manualRejected?}], final?: 'rejected'|'revoked'}
 * routes: [{kind: 'tailscale'|'relay'|'manual'|'local', wsUrl}] (machine_connect). Tailscale at
 * t = 0 (2.5 s), relay and manual at t = 1 s (8 s / 5 s); when every started attempt has failed the
 * waiting ones start at once. 'rejected'/'revoked' from a verified route (Tailscale, relay with
 * ?m=) ends the race with `final`; from a typed address it counts as 'unreachable'
 * (`manualRejected: true`). A 'wrong-pc' answer through a relay that is not 1.1 (no multi) is
 * reported as 'old-relay'. Never rejects.
 */
export function pickRoute(routes, options = {}) {
  const opts = options && typeof options === 'object' ? options : {};
  const list = (Array.isArray(routes) ? routes : [])
    .filter((r) => r && typeof r.wsUrl === 'string' && r.wsUrl)
    .map((r) => ({ kind: typeof r.kind === 'string' ? r.kind : 'manual', wsUrl: r.wsUrl }));
  if (!list.length) return Promise.resolve({ failed: [] });
  const delays = { ...ROUTE_DELAYS, ...(opts.delays || {}) };
  const timeouts = { ...ROUTE_TIMEOUTS, ...(opts.timeouts || {}) };
  const base = { ...opts };
  delete base.delays;
  delete base.timeouts;

  return new Promise((resolve) => {
    const failed = [];
    const ctrls = [];
    const timers = [];
    const state = list.map(() => ({ started: false, ended: false }));
    let settled = false;

    const settle = (result) => {
      if (settled) return;
      settled = true;
      timers.forEach(clearTimeout);
      ctrls.forEach((c) => { try { c.abort(); } catch { /* ignore */ } });
      resolve(result);
    };
    const checkEnd = () => {
      if (settled) return;
      if (state.every((s) => s.ended)) { settle({ failed }); return; }
      // Every started attempt failed already: start the waiting ones now.
      if (state.every((s) => !s.started || s.ended)) list.forEach((_, i) => { if (!state[i].started) launch(i); });
    };
    const launch = (i) => {
      if (settled || state[i].started) return;
      state[i].started = true;
      const route = list[i];
      const ctrl = typeof AbortController === 'function' ? new AbortController() : null;
      if (ctrl) ctrls.push(ctrl);
      tryRoute(route.wsUrl, { ...base, timeoutMs: timeouts[route.kind] ?? 8000, signal: ctrl ? ctrl.signal : null })
        .then(async (res) => {
          if (settled) return;
          if (res.ok) {
            const won = { route: { kind: route.kind, wsUrl: route.wsUrl }, info: res.info, value: res.value, failed: failed.slice() };
            if (res.error) won.error = res.error;
            settle(won);
            return;
          }
          let { reason, detail } = res;
          const verified = isVerifiedRoute(route);
          if ((reason === 'rejected' || reason === 'revoked') && verified) {
            failed.push({ kind: route.kind, reason, detail });
            state[i].ended = true;
            settle({ failed, final: reason });
            return;
          }
          const entry = { kind: route.kind, reason, detail };
          if (reason === 'rejected' || reason === 'revoked') {
            entry.reason = 'unreachable';
            entry.detail = `the PC at this address rejected the pairing (${detail || reason})`;
            entry.manualRejected = true;
          } else if (reason === 'wrong-pc' && route.kind === 'relay') {
            const health = await relayHealth(httpOrigin(route.wsUrl), null, { timeoutMs: 3000 });
            if (!health || health.multi !== true) {
              entry.reason = 'old-relay';
              entry.detail = 'the relay is older than 1.1 and serves another PC';
            }
          }
          if (settled) return;
          failed.push(entry);
          state[i].ended = true;
          checkEnd();
        });
    };

    list.forEach((route, i) => {
      const wait = Math.max(0, Number(delays[route.kind] ?? 1000) || 0);
      if (!wait) launch(i);
      else timers.push(setTimeout(() => launch(i), wait));
    });
  });
}

/** The verdict of a pickRoute result: 'ok' | 'rejected' | 'revoked' | 'offline'. */
export function routeVerdict(result) {
  if (!result) return 'offline';
  if (result.route) return 'ok';
  if (result.final === 'rejected' || result.final === 'revoked') return result.final;
  return 'offline';
}

/* ------------------------------------------------------------------ routes from the wire (D22) */

const tsOrigin = (url) => {
  const o = httpOrigin(url);
  if (!o || !o.startsWith('https://')) return null;
  let host = '';
  try { host = new URL(o).hostname; } catch { return null; }
  return /^[^.].*\.ts\.net$/.test(host) ? o : null;
};

/**
 * filterRoutes(wire, {usedOrigin, saved}) → Routes {tailscale?, relay?, manual?} (origins).
 * wire: [{kind, url}] from a pairing result or an auth result. Tailscale only on a *.ts.net host;
 * relay only when equal to the origin this device used or the relay already saved; manual never
 * from the wire (kept from `saved`). A saved route the wire does not replace is kept.
 */
export function filterRoutes(wire, { usedOrigin = null, saved = null } = {}) {
  const s = saved && typeof saved === 'object' ? saved : {};
  const used = httpOrigin(usedOrigin);
  const savedRelay = httpOrigin(s.relay);
  let ts = null;
  let relay = null;
  for (const r of Array.isArray(wire) ? wire : []) {
    if (!r || typeof r !== 'object' || typeof r.url !== 'string') continue;
    if (r.kind === 'tailscale' && !ts) ts = tsOrigin(r.url);
    else if (r.kind === 'relay' && !relay) {
      const o = httpOrigin(r.url);
      if (o && (o === used || o === savedRelay)) relay = o;
    }
  }
  const out = {};
  const t = ts || tsOrigin(s.tailscale);
  const rl = relay || savedRelay;
  const m = httpOrigin(s.manual);
  if (t) out.tailscale = t;
  if (rl) out.relay = rl;
  if (m) out.manual = m;
  return out;
}

/** Two Routes objects name the same origins. */
export function sameRoutes(a, b) {
  const x = a && typeof a === 'object' ? a : {};
  const y = b && typeof b === 'object' ? b : {};
  return ['tailscale', 'relay', 'manual'].every((k) => (httpOrigin(x[k]) || null) === (httpOrigin(y[k]) || null));
}

/* ------------------------------------------------------------------ relay health (D10) */

/**
 * relayHealth(relayOrigin, machineId, {timeoutMs}) → {online, lastSeen, relay, multi} | null.
 * GET <origin>/healthz[?m=<id>] (relay 1.1 sends CORS on /healthz; an older relay or a PC that
 * is not a relay answers without it, which the webview reports as a failure → null).
 */
export async function relayHealth(relayOrigin, machineId, { timeoutMs = 4000, fetchImpl = globalThis.fetch } = {}) {
  const o = httpOrigin(relayOrigin);
  if (!o || typeof fetchImpl !== 'function') return null;
  const m = typeof machineId === 'string' && MACHINE_RE.test(machineId) ? machineId : null;
  const url = `${o}/healthz${m ? `?m=${encodeURIComponent(m)}` : ''}`;
  const ctrl = typeof AbortController === 'function' ? new AbortController() : null;
  const t = setTimeout(() => { if (ctrl) ctrl.abort(); }, Math.max(1, Number(timeoutMs) || 4000));
  try {
    const res = await fetchImpl(url, ctrl ? { signal: ctrl.signal } : {});
    if (!res || !res.ok) return null;
    const b = await res.json();
    if (!b || typeof b !== 'object' || b.ok !== true) return null;
    const online = typeof b.online === 'boolean' ? b.online : b.pcOnline === true;
    const seen = Number(b.lastSeen);
    return {
      online,
      lastSeen: Number.isFinite(seen) && seen > 0 ? seen : null,
      relay: typeof b.relay === 'string' ? b.relay : null,
      multi: b.multi === true,
    };
  } catch {
    return null;
  } finally {
    clearTimeout(t);
  }
}

/* ------------------------------------------------------------------ cache (D12) */

function storage() {
  try { return globalThis.localStorage || null; } catch { return null; }
}

const str = (v, max) => (typeof v === 'string' ? v.slice(0, max) : '');
const num = (v) => { const n = Number(v); return Number.isFinite(n) && n >= 0 ? n : 0; };

/** RecentEntry[] trimmed for the cache: ws, name, roots[0], lastOpened, openOn, terminals, missing. */
export function trimRecent(list) {
  return (Array.isArray(list) ? list : [])
    .filter((e) => e && typeof e === 'object' && typeof e.ws === 'string' && e.ws)
    .slice(0, CACHE_RECENT_MAX)
    .map((e) => {
      const out = {
        ws: str(e.ws, 64),
        name: str(e.name, 256),
        roots: Array.isArray(e.roots) && typeof e.roots[0] === 'string' ? [e.roots[0].slice(0, 1024)] : [],
        lastOpened: num(e.lastOpened) || null,
        openOn: (Array.isArray(e.openOn) ? e.openOn : []).slice(0, OPEN_ON_MAX)
          .filter((o) => o && typeof o === 'object')
          .map((o) => ({ device: str(o.device, 64), deviceId: str(o.deviceId, 64), via: str(o.via, 16), since: num(o.since) || null })),
        terminals: { live: num(e.terminals && e.terminals.live), attention: num(e.terminals && e.terminals.attention) },
      };
      if (e.missing) out.missing = true;
      return out;
    });
}

/** The cached state of a saved PC, or null: {at, lastSeen, route, rejected?, recent}. */
export function cacheGet(id) {
  const st = storage();
  if (!st || typeof id !== 'string' || !id) return null;
  try {
    const v = JSON.parse(st.getItem(CACHE_PREFIX + id) || 'null');
    return v && typeof v === 'object' && !Array.isArray(v) ? v : null;
  } catch {
    return null;
  }
}

/**
 * Merge `patch` into the cache of a PC (a key with the value undefined is removed: `rejected:
 * undefined` clears the flag). `recent` is trimmed. Returns the new value (or null without storage).
 */
export function cachePut(id, patch) {
  const st = storage();
  if (!st || typeof id !== 'string' || !id) return null;
  const next = { ...(cacheGet(id) || {}) };
  for (const [k, v] of Object.entries(patch && typeof patch === 'object' ? patch : {})) {
    if (k === 'token') continue; // never
    if (v === undefined) delete next[k];
    else next[k] = k === 'recent' ? trimRecent(v) : v;
  }
  next.at = Date.now();
  try { st.setItem(CACHE_PREFIX + id, JSON.stringify(next)); } catch { /* quota or storage off */ }
  return next;
}

export function cacheDrop(id) {
  const st = storage();
  if (!st || typeof id !== 'string' || !id) return;
  try { st.removeItem(CACHE_PREFIX + id); } catch { /* ignore */ }
}

/* ------------------------------------------------------------------ Continue */

/**
 * The other devices of an `openOn` list (one entry per device): this device is left out by its
 * device id on that PC (a "d_…" id alone identifies a device; "local"/"legacy" need the name too),
 * and by its name when the PC sent no device id.
 */
export function othersOpenOn(openOn, { myDeviceId = null, myDevice = '' } = {}) {
  const myId = typeof myDeviceId === 'string' && myDeviceId ? myDeviceId : null;
  const me = String(myDevice || '').trim().toLowerCase();
  const out = [];
  for (const o of Array.isArray(openOn) ? openOn : []) {
    if (!o || typeof o !== 'object') continue;
    const name = String(o.device || '').trim();
    const id = typeof o.deviceId === 'string' && o.deviceId ? o.deviceId : null;
    let mine;
    if (myId && id) mine = id === myId && (myId.startsWith('d_') || !me || !name || name.toLowerCase() === me);
    else mine = !!me && name.toLowerCase() === me;
    if (!mine && name && !out.includes(name)) out.push(name);
  }
  return out;
}

/**
 * mergeContinue(sources, {myDeviceId, myDevice, max = 6}) → rows, live rows first (needing
 * attention first, then the most recently opened), then the rows of offline PCs grouped per PC.
 * sources: [{pc: {id, name, local}, recent: RecentEntry[], offline: boolean, myDeviceId?}]
 *   (a source's own myDeviceId wins: this device has another id on every PC).
 * A folder of a reachable PC qualifies when it is open on another device or has terminals
 * running (or needing attention, or waiting to be restarted after a reboot: `dormant`); an offline
 * PC also shows its most recent cached folders (up to 3 per PC).
 * Row: {pc, ws, name, path, others, live, attention, dormant, offline, lastOpened}.
 */
export function mergeContinue(sources, { myDeviceId = null, myDevice = '', max = 6 } = {}) {
  const live = [];
  const offline = [];
  const seen = new Set();
  for (const src of Array.isArray(sources) ? sources : []) {
    if (!src || !src.pc || typeof src.pc.id !== 'string') continue;
    const pc = { id: src.pc.id, name: String(src.pc.name || ''), local: !!src.pc.local };
    const me = { myDeviceId: src.myDeviceId !== undefined ? src.myDeviceId : myDeviceId, myDevice };
    const rows = [];
    for (const e of Array.isArray(src.recent) ? src.recent : []) {
      if (!e || typeof e.ws !== 'string' || !e.ws || e.missing) continue;
      const key = `${pc.id}\n${e.ws}`;
      if (seen.has(key)) continue;
      seen.add(key);
      const path = (Array.isArray(e.roots) && typeof e.roots[0] === 'string' && e.roots[0]) || '';
      const t = e.terminals && typeof e.terminals === 'object' ? e.terminals : {};
      rows.push({
        pc,
        ws: e.ws,
        name: String(e.name || ''),
        path,
        others: othersOpenOn(e.openOn, me),
        live: num(t.live),
        attention: num(t.attention),
        dormant: num(t.dormant),
        offline: !!src.offline,
        lastOpened: num(e.lastOpened),
      });
    }
    const active = (r) => r.others.length > 0 || r.live > 0 || r.attention > 0 || r.dormant > 0;
    if (!src.offline) {
      live.push(...rows.filter(active));
    } else {
      const byRecent = [...rows].sort((a, b) => b.lastOpened - a.lastOpened);
      const pick = [...byRecent.filter(active), ...byRecent.filter((r) => !active(r))].slice(0, 3);
      offline.push(...pick.sort((a, b) => b.lastOpened - a.lastOpened));
    }
  }
  live.sort((a, b) => ((b.attention > 0) - (a.attention > 0)) || (b.lastOpened - a.lastOpened));
  const limit = Math.max(0, Number(max) || 0);
  return [...live, ...offline].slice(0, limit);
}

/* ------------------------------------------------------------------ texts */

const pad2 = (n) => String(n).padStart(2, '0');

/** "DESKTOP-PC is offline since 12:40" · "… since Mon 12:40" · "… since Dec 3" · "… (not seen yet)". */
export function offlineText(name, lastSeen, now = Date.now()) {
  const who = String(name || '').trim() || 'The PC';
  const ms = Number(lastSeen);
  if (!Number.isFinite(ms) || ms <= 0) return `${who} is offline (not seen yet)`;
  const d = new Date(ms);
  const n = new Date(now);
  const hm = `${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
  const sameDay = d.getFullYear() === n.getFullYear() && d.getMonth() === n.getMonth() && d.getDate() === n.getDate();
  if (sameDay || ms > now) return `${who} is offline since ${hm}`;
  const startOfToday = new Date(n.getFullYear(), n.getMonth(), n.getDate()).getTime();
  if (ms >= startOfToday - 6 * 86400000) return `${who} is offline since ${DAYS[d.getDay()]} ${hm}`;
  return `${who} is offline since ${MONTHS[d.getMonth()]} ${d.getDate()}`;
}

/* ------------------------------------------------------------------ Continue: the copies of an offline PC (2.4) */

/** A time in a row: "14:02" today, "Mon 14:02" this week, else "Dec 3". */
function shortWhen(ms, now) {
  const d = new Date(ms);
  const n = new Date(now);
  const hm = `${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
  const sameDay = d.getFullYear() === n.getFullYear() && d.getMonth() === n.getMonth() && d.getDate() === n.getDate();
  if (sameDay || ms > now) return hm;
  const startOfToday = new Date(n.getFullYear(), n.getMonth(), n.getDate()).getTime();
  if (ms >= startOfToday - 6 * 86400000) return `${DAYS[d.getDay()]} ${hm}`;
  return `${MONTHS[d.getMonth()]} ${d.getDate()}`;
}

/**
 * The Continue rows of an offline PC's projects that have a copy on this computer (2.4, D11): every
 * mirrored project, not the 3 cached folders of mergeContinue.
 *   machines  the saved PCs [{id, name, machineId (its engine), offline}]; only offline ones are listed
 *   mirror    this computer's sync.mirror.get ({peers: [{machineId, repos: [{name, ws?}]}]}) or null
 *   links     this computer's sync.links (an array or {links}): the copies, peer = that PC
 *   here      this computer's label ("This Mac")
 * → [{pc: {id, name, engineId}, name, ws, root, peerWs, at, text}], per PC newest first; text =
 *   "<name> · copy on this Mac · from 14:02".
 */
export function continueRows(machines, mirror, links, { here = 'This Mac', now = Date.now() } = {}) {
  const list = Array.isArray(links) ? links : (links && Array.isArray(links.links) ? links.links : []);
  const peers = mirror && typeof mirror === 'object' && Array.isArray(mirror.peers) ? mirror.peers : [];
  const label = String(here || '').trim() || 'this computer';
  const where = /^This /.test(label) ? `t${label.slice(1)}` : label;
  const base = (p) => String(p || '').replace(/[\\/]+$/, '').split(/[\\/]/).pop() || '';
  const out = [];
  for (const m of Array.isArray(machines) ? machines : []) {
    if (!m || typeof m !== 'object' || !m.offline || typeof m.machineId !== 'string' || !MACHINE_RE.test(m.machineId)) continue;
    const peer = peers.find((p) => p && p.machineId === m.machineId) || null;
    const repos = peer && Array.isArray(peer.repos) ? peer.repos.filter((r) => r && typeof r === 'object') : [];
    const pc = { id: String(m.id || ''), name: String(m.name || '').trim().slice(0, 64) || 'The PC', engineId: m.machineId };
    const rows = new Map(); // ws here → row
    for (const l of list) {
      if (!l || typeof l !== 'object' || typeof l.ws !== 'string' || !l.ws || !l.peer || l.peer.machineId !== m.machineId) continue;
      if (rows.has(l.ws)) continue;
      const repo = repos.find((r) => r.ws === l.ws);
      const at = Math.max(num(l.lastGet), num(l.lastUp)) || null;
      rows.set(l.ws, {
        pc, ws: l.ws, root: typeof l.root === 'string' ? l.root : '', peerWs: typeof l.peer.ws === 'string' ? l.peer.ws : null, at,
        name: str(repo && repo.name, 128) || base(l.root) || l.ws,
      });
    }
    // Copies the mirror lists that have no link yet (just cloned): listed, without a time.
    for (const r of repos) {
      if (typeof r.ws !== 'string' || !r.ws || rows.has(r.ws) || r.state !== 'copied') continue;
      rows.set(r.ws, { pc, ws: r.ws, root: typeof r.top === 'string' ? r.top : '', peerWs: null, at: null, name: str(r.name, 128) || base(r.top) || r.ws });
    }
    const sorted = [...rows.values()].sort((a, b) => (num(b.at) - num(a.at)) || a.name.localeCompare(b.name));
    for (const r of sorted) out.push({ ...r, text: `${r.name} · copy on ${where}${r.at ? ` · from ${shortWhen(r.at, now)}` : ''}` });
  }
  return out;
}

/** "relay" | "Tailscale" | "" — how a route is named in titles and status texts. */
export function routeLabel(kind) {
  if (kind === 'relay') return 'relay';
  if (kind === 'tailscale') return 'Tailscale';
  return '';
}
