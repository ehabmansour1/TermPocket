// The website's computers (always-on step 2, C1): the machines this browser is paired with, whether
// each is online (the relay's GET /healthz?m=<id>), and moving the whole page to another one
// (?m=<id> + reload: one connection, the whole app follows). app.js builds it at boot and sets
// app.machines; the Code tab (code.js) uses it to open a copy on the Mac when the PC is off.
//
// Pure: no DOM at import, every outside thing is injected (the agent's unit tests run it in Node).
//
//   localStorage   termpocket.machines    {v:1, list:{<id>: {id, name, platform, lastSeen, kind?}}}
//                  termpocket.token.<id>  the token (pair.js). A machine is listed only while it has
//                                         one (or the legacy termpocket.token for the current machine)
//                  termpocket.machine     the machine the page is on (pair.js)
//   sessionStorage termpocket.switch      {to, from, path, reason, at}: written by switchTo() just
//                                         before the reload; the Code tab reads it once and deletes it
//
// Health: every listed machine is checked every 60 s while the page is visible (not the one the page
// is connected to: it is online), at once on refresh() / visibilityChanged(); never two requests for
// one machine at a time; nothing while hidden. After the relay closed the socket with 4503 (the PC is
// offline), watchOffline() checks that machine every 30 s and calls back when it is online again (or
// when its state cannot be read: then the socket simply tries again, at most every 30 s). Without a
// relay (the page reached over Tailscale: /healthz answers 404, not JSON, or JSON without `online`)
// health stays null and nothing more is asked.
//
// Nothing here sends or stores a key: tokens are only read (to know a machine is paired) and removed.

const MACHINE_RE = /^[0-9A-Za-z_-]{8,64}$/;

export const REGISTRY_KEY = 'termpocket.machines';
export const SWITCH_KEY = 'termpocket.switch';
const TOKEN_KEY = 'termpocket.token';
const TOKEN_PREFIX = 'termpocket.token.';
const MACHINE_KEY = 'termpocket.machine';

/** Health of every machine while the page is visible. */
export const POLL_MS = 60 * 1000;
/** The offline machine the page is on, after a 4503. */
export const WATCH_MS = 30 * 1000;
/** refresh() asks again only when the last answer is older than this (focus events come in bursts). */
export const REFRESH_GAP_MS = 5 * 1000;
/** One /healthz request gives up after this. */
export const HEALTH_TIMEOUT_MS = 5 * 1000;
/** fetchHealth's answer when the origin has no relay health (Tailscale, the PC's own door). */
export const NO_HEALTH = 'none';

const REASONS = new Set(['user', 'offline', 'back']);
const MAX_MACHINES = 32;
const DAYS = ['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat'];
const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];

export const validMachine = (m) => (typeof m === 'string' && MACHINE_RE.test(m) ? m : null);
const str = (v, max) => (typeof v === 'string' ? v.trim().slice(0, max) : '');
const time = (v) => { const n = Number(v); return Number.isFinite(n) && n > 0 ? n : null; };
const pad2 = (n) => String(n).padStart(2, '0');

/* ------------------------------------------------------------------ texts */

/** A past moment for "offline since …": "12:40" today, "Mon 12:40" this week, else "Dec 3". */
export function sinceText(ms, now = Date.now()) {
  const t = time(ms);
  if (!t) return '';
  const d = new Date(t);
  const n = new Date(now);
  const hm = `${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
  const sameDay = d.getFullYear() === n.getFullYear() && d.getMonth() === n.getMonth() && d.getDate() === n.getDate();
  if (sameDay || t > now) return hm;
  const startOfToday = new Date(n.getFullYear(), n.getMonth(), n.getDate()).getTime();
  if (t >= startOfToday - 6 * 86400000) return `${DAYS[d.getDay()]} ${hm}`;
  return `${MONTHS[d.getMonth()]} ${d.getDate()}`;
}

/** The offline bar: "DESKTOP-PC is offline (since 12:40)." or "DESKTOP-PC is offline." */
export function offlineBarText(name, lastSeen, now = Date.now()) {
  const who = str(name, 80) || 'Your PC';
  const since = sinceText(lastSeen, now);
  return `${who} is offline${since ? ` (since ${since})` : ''}.`;
}

/** The second line of a row in Computers: "In use · Online", "Offline since 12:40", "Status unknown". */
export function machineStatusText(m, now = Date.now()) {
  if (!m || typeof m !== 'object') return '';
  let state;
  if (m.online === true) state = 'Online';
  else if (m.online === false) {
    const since = sinceText(m.lastSeen, now);
    state = since ? `Offline since ${since}` : 'Offline';
  } else state = m.current ? '' : 'Status unknown';
  if (m.current) return state ? `In use · ${state}` : 'In use';
  return state;
}

/* ------------------------------------------------------------------ health over HTTP */

/**
 * A relay's /healthz body → {online, lastSeen} (lastSeen: ms or null), or NO_HEALTH when it is not a
 * relay's answer for one machine (the PC's door answers {ok, version}: no `online`).
 */
export function parseHealth(body) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) return NO_HEALTH;
  if (typeof body.online !== 'boolean') return NO_HEALTH;
  return { online: body.online, lastSeen: time(body.lastSeen) };
}

/**
 * fetchHealth for createMachines: GET <base>/healthz?m=<id> (same origin, never cached).
 * → {online, lastSeen} | NO_HEALTH (404, not JSON, no `online`) | null (network error, timeout,
 * another HTTP error: unknown for now).
 */
export function httpHealth({ fetchImpl = globalThis.fetch, base = '', timeoutMs = HEALTH_TIMEOUT_MS } = {}) {
  return async (id) => {
    const m = validMachine(id);
    if (!m || typeof fetchImpl !== 'function') return null;
    const ctrl = typeof AbortController === 'function' ? new AbortController() : null;
    const timer = setTimeout(() => { if (ctrl) ctrl.abort(); }, Math.max(1, Number(timeoutMs) || HEALTH_TIMEOUT_MS));
    try {
      const opts = { cache: 'no-store', credentials: 'omit' };
      if (ctrl) opts.signal = ctrl.signal;
      const res = await fetchImpl(`${base}/healthz?m=${encodeURIComponent(m)}`, opts);
      if (!res) return null;
      if (res.status === 404) return NO_HEALTH;
      if (!res.ok) return null;
      let body;
      try { body = await res.json(); } catch { return NO_HEALTH; }
      return parseHealth(body);
    } catch {
      return null;
    } finally {
      clearTimeout(timer);
    }
  };
}

/* ------------------------------------------------------------------ the registry */

function safe(fn, fallback = null) {
  try { return fn(); } catch { return fallback; }
}

/** The stored registry, cleaned: {v:1, list:{id: entry}} (a broken value reads as empty). */
export function readRegistry(storage) {
  const raw = safe(() => (storage ? storage.getItem(REGISTRY_KEY) : null));
  const out = { v: 1, list: {} };
  if (typeof raw !== 'string' || !raw) return out;
  let doc;
  try { doc = JSON.parse(raw); } catch { return out; }
  if (!doc || typeof doc !== 'object' || doc.v !== 1 || !doc.list || typeof doc.list !== 'object') return out;
  for (const [key, e] of Object.entries(doc.list)) {
    if (Object.keys(out.list).length >= MAX_MACHINES) break;
    const id = validMachine(key);
    if (!id || !e || typeof e !== 'object' || e.id !== id) continue;
    const entry = { id, name: str(e.name, 80), platform: str(e.platform, 20), lastSeen: time(e.lastSeen) };
    const kind = str(e.kind, 20);
    if (kind) entry.kind = kind;
    out.list[id] = entry;
  }
  return out;
}

function writeRegistry(storage, reg) {
  safe(() => storage.setItem(REGISTRY_KEY, JSON.stringify(reg)));
}

/* ------------------------------------------------------------------ createMachines */

/**
 * @param {object} deps
 * @param {Storage} [deps.storage]       localStorage
 * @param {Storage} [deps.session]       sessionStorage (termpocket.switch)
 * @param {(id: string) => Promise<{online: boolean, lastSeen: number|null}|'none'|null>} [deps.fetchHealth]
 * @param {() => number} [deps.now]
 * @param {(fn: Function, ms: number) => any} [deps.setTimer]
 * @param {(t: any) => void} [deps.clearTimer]
 * @param {() => string|null} [deps.current]   the machine the page is on (pair.js currentMachine)
 * @param {() => boolean} [deps.visible]       the page is visible
 * @param {{pathname: string, search: string, replace(href: string): void}} [deps.location]
 * @param {() => Promise<{machineId: string, name?: string}|null>} [deps.openAdd]
 *        the pairing screen in "add" mode (stores the token, does not re-point the page)
 * @param {(text: string, opts?: {action?: {label: string, onClick: Function}}) => void} [deps.notify]
 * @param {(id: string, hint: object) => any} [deps.switchComputer]
 *        the app's switch (backs up and asks about unsaved edits first); default: switchTo
 */
export function createMachines({
  storage = safe(() => globalThis.localStorage),
  session = safe(() => globalThis.sessionStorage),
  fetchHealth = httpHealth(),
  now = () => Date.now(),
  setTimer = (fn, ms) => setTimeout(fn, ms),
  clearTimer = (t) => clearTimeout(t),
  current = () => null,
  visible = () => true,
  location = safe(() => globalThis.location),
  openAdd = null,
  notify = null,
  switchComputer = null,
} = {}) {
  const listeners = new Set();
  /** id → {online, lastSeen, since}: since = when this page first saw the current `online` value. */
  const health = new Map();
  const inFlight = new Set();
  const lastStart = new Map();
  let timer = null;
  let relayless = false;
  let connectedId = null;
  /** {id, onOnline, last}: the offline machine the page is on (4503), or null. */
  let watched = null;
  let disposed = false;

  const cur = () => validMachine(safe(() => current()));
  const isVisible = () => safe(() => visible() !== false, true);
  const read = (key) => safe(() => (storage ? storage.getItem(key) : null));

  function emit() {
    for (const fn of [...listeners]) {
      try { fn(); } catch (err) { console.error('[termpocket] machines listener failed', err); }
    }
  }

  function hasToken(id) {
    const m = validMachine(id);
    if (!m) return false;
    if (read(TOKEN_PREFIX + m)) return true;
    return m === cur() && !!read(TOKEN_KEY);
  }

  function upsert(id, fields) {
    const reg = readRegistry(storage);
    const prev = reg.list[id] || { id, name: '', platform: '', lastSeen: null };
    const next = { ...prev };
    if (fields.name) next.name = str(fields.name, 80);
    if (fields.platform) next.platform = str(fields.platform, 20);
    if (time(fields.lastSeen)) next.lastSeen = Math.max(time(fields.lastSeen), prev.lastSeen || 0);
    const same = reg.list[id] && prev.name === next.name && prev.platform === next.platform && prev.lastSeen === next.lastSeen;
    if (same) return false;
    if (!reg.list[id] && Object.keys(reg.list).length >= MAX_MACHINES) {
      // Full: the machine seen longest ago makes room.
      const oldest = Object.values(reg.list).filter((e) => e.id !== cur()).sort((a, b) => (a.lastSeen || 0) - (b.lastSeen || 0))[0];
      if (oldest) delete reg.list[oldest.id];
    }
    reg.list[id] = next;
    writeRegistry(storage, reg);
    return true;
  }

  function setHealth(id, online, lastSeen) {
    const prev = health.get(id);
    const seen = time(lastSeen);
    if (prev && prev.online === online && (online || prev.lastSeen === seen)) return false;
    health.set(id, { online, lastSeen: seen, since: prev && prev.online === online ? prev.since : now() });
    if (!online && seen) upsert(id, { lastSeen: seen });
    return true;
  }

  function listedIds() {
    const reg = readRegistry(storage);
    const ids = Object.keys(reg.list).filter(hasToken);
    const c = cur();
    if (c && !ids.includes(c) && hasToken(c)) ids.push(c);
    return ids;
  }

  /* -------------------------------------------------------------- polling */

  const intervalOf = (id) => (watched && watched.id === id ? WATCH_MS : POLL_MS);
  const dueIn = (id, t) => {
    const last = lastStart.get(id);
    return last == null ? 0 : last + intervalOf(id) - t;
  };
  /** The machines asked about: listed, not the connected one, and only with a relay. */
  const pollable = () => (relayless ? [] : listedIds().filter((id) => id !== connectedId));
  /** The watch runs without /healthz (no relay, or the page does not know its machine id). */
  const blindWatch = () => !!watched && (relayless || !watched.id || !pollable().includes(watched.id));

  function stopTimer() {
    if (timer != null) { safe(() => clearTimer(timer)); timer = null; }
  }

  function schedule() {
    stopTimer();
    if (disposed || !isVisible()) return;
    const t = now();
    let wait = Infinity;
    for (const id of pollable()) {
      if (!inFlight.has(id)) wait = Math.min(wait, dueIn(id, t));
    }
    if (blindWatch()) wait = Math.min(wait, watched.last + WATCH_MS - t);
    if (wait === Infinity) return;
    timer = setTimer(tick, Math.max(0, wait));
  }

  function tick() {
    timer = null;
    if (disposed || !isVisible()) return;
    const t = now();
    for (const id of pollable()) {
      if (!inFlight.has(id) && dueIn(id, t) <= 0) check(id);
    }
    if (blindWatch() && watched.last + WATCH_MS <= t) fireWatch();
    schedule();
  }

  function fireWatch() {
    const w = watched;
    if (!w) return;
    w.last = now();
    try { w.onOnline(); } catch (err) { console.error('[termpocket] reconnect after offline failed', err); }
  }

  async function check(id) {
    if (disposed || inFlight.has(id)) return;
    inFlight.add(id);
    lastStart.set(id, now());
    let r = null;
    try { r = await fetchHealth(id); } catch { r = null; }
    inFlight.delete(id);
    if (disposed) return;
    let changed = false;
    if (r === NO_HEALTH) {
      relayless = true;
    } else if (r && typeof r.online === 'boolean' && id !== connectedId) {
      changed = setHealth(id, r.online, r.lastSeen);
    }
    if (changed) emit();
    // The offline machine the page is on: online again, or its state cannot be read → let the
    // socket try (the 30 s spacing comes from lastStart / watched.last).
    if (watched && watched.id === id && !(r && r !== NO_HEALTH && r.online === false)) fireWatch();
    schedule();
  }

  function refreshAll() {
    const t = now();
    for (const id of pollable()) {
      const last = lastStart.get(id);
      if (!inFlight.has(id) && (last == null || t - last >= REFRESH_GAP_MS)) check(id);
    }
    schedule();
  }

  /* -------------------------------------------------------------- the API */

  const api = {
    /** The machine the page is on (?m= else termpocket.machine), or null. */
    current: () => cur(),

    /**
     * [{id, name, platform, online: true|false|null, lastSeen, since, current}]: the current machine
     * first, then the online ones, then by name. online null = not known yet (or no relay).
     */
    list() {
      const reg = readRegistry(storage);
      const c = cur();
      const out = listedIds().map((id) => {
        const e = reg.list[id] || { id, name: '', platform: '', lastSeen: null };
        const hl = health.get(id) || null;
        return {
          id,
          name: e.name || (id === c ? 'Your PC' : 'Other computer'),
          platform: e.platform || '',
          online: hl ? hl.online : null,
          lastSeen: (hl && hl.lastSeen) || e.lastSeen || null,
          since: hl ? hl.since : null,
          current: id === c,
        };
      });
      const rank = (m) => (m.current ? 0 : m.online === true ? 1 : 2);
      out.sort((a, b) => rank(a) - rank(b)
        || a.name.localeCompare(b.name, undefined, { sensitivity: 'base' })
        || (a.id < b.id ? -1 : a.id > b.id ? 1 : 0));
      return out;
    },

    /** {online, lastSeen, since} of a machine, or null while not known. */
    health(id) {
      const hl = health.get(validMachine(id));
      return hl ? { ...hl } : null;
    },

    /** The saved name of a machine, or ''. */
    name(id) {
      const m = validMachine(id);
      return m ? (readRegistry(storage).list[m]?.name || '') : '';
    },

    /** True while the browser holds a token for that machine. */
    has: (id) => hasToken(id),

    /** fn() on any change of the list or of a machine's health. → unsubscribe */
    onChange(fn) {
      if (typeof fn !== 'function') return () => {};
      listeners.add(fn);
      return () => listeners.delete(fn);
    },

    /** Ask every machine now (menu opened, focus, back online). Health stays null without a relay. */
    refresh() { refreshAll(); },

    /** The page became visible (ask now) or hidden (stop asking). */
    visibilityChanged() {
      if (isVisible()) refreshAll(); else stopTimer();
    },

    /**
     * Move the whole page to machine `id`: hint = {path?, from?, reason: 'user'|'offline'|'back'}.
     * Writes sessionStorage termpocket.switch, termpocket.machine, replaces ?m= and reloads.
     * → false (nothing done) for an unknown id, the machine the page is on, or one without a token.
     */
    switchTo(id, hint = {}) {
      const to = validMachine(id);
      const from = cur();
      if (!to || to === from || !hasToken(to) || !location) return false;
      const h = hint && typeof hint === 'object' ? hint : {};
      const note = {
        to,
        from: validMachine(h.from) || from,
        path: typeof h.path === 'string' && h.path && h.path.length <= 4096 ? h.path : null,
        reason: REASONS.has(h.reason) ? h.reason : 'user',
        at: now(),
      };
      safe(() => session.setItem(SWITCH_KEY, JSON.stringify(note)));
      safe(() => storage.setItem(MACHINE_KEY, to));
      let params;
      try { params = new URLSearchParams(location.search || ''); } catch { params = new URLSearchParams(); }
      params.set('m', to);
      const href = `${location.pathname || '/'}?${params.toString()}`;
      stopTimer();
      try { location.replace(href); } catch { return false; }
      return true;
    },

    /**
     * The pairing screen in "add" mode: the new machine's token and name are saved, the page stays
     * where it is, then a toast "Paired with <name>. [Switch to it]". → {machineId, name} or null.
     */
    async addComputer() {
      if (typeof openAdd !== 'function') return null;
      let r = null;
      try { r = await openAdd(); } catch { r = null; }
      const id = r && validMachine(r.machineId);
      if (!id) return null;
      api.notePairing(r);
      const name = api.name(id) || 'the computer';
      if (typeof notify === 'function') {
        if (id === cur()) notify(`Paired with ${name} again.`);
        else {
          const go = () => (typeof switchComputer === 'function' ? switchComputer(id, { reason: 'user' }) : api.switchTo(id, { reason: 'user' }));
          notify(`Paired with ${name}.`, { action: { label: 'Switch to it', onClick: go } });
        }
      }
      if (id !== connectedId && !relayless) check(id);
      return { machineId: id, name };
    },

    /** Remove a machine: its entry and its token (the UI asks first). */
    forget(id) {
      const m = validMachine(id);
      if (!m) return false;
      const reg = readRegistry(storage);
      const had = !!reg.list[m] || hasToken(m);
      if (reg.list[m]) { delete reg.list[m]; writeRegistry(storage, reg); }
      const token = read(TOKEN_PREFIX + m);
      safe(() => storage.removeItem(TOKEN_PREFIX + m));
      const legacy = read(TOKEN_KEY);
      if (legacy && token && legacy === token) safe(() => storage.removeItem(TOKEN_KEY));
      health.delete(m);
      lastStart.delete(m);
      if (had) emit();
      schedule();
      return had;
    },

    /* ------------------------------------------------ fed by app.js */

    /** A successful auth (conn.info): save the name and platform; the page's machine is online. */
    noteAuth(info) {
      const id = info && typeof info === 'object' ? validMachine(info.machineId) : null;
      if (!id || id !== cur()) return false;
      let changed = upsert(id, { name: info.hostname, platform: info.platform, lastSeen: now() });
      connectedId = id;
      if (setHealth(id, true, now())) changed = true;
      if (changed) emit();
      schedule();
      return true;
    },

    /** A pairing result ({machineId, name}): save the name (the token is stored by pair.js). */
    notePairing(r) {
      const id = r && typeof r === 'object' ? validMachine(r.machineId) : null;
      if (!id) return false;
      if (upsert(id, { name: r.name })) emit();
      schedule();
      return true;
    },

    /** The socket to the page's machine dropped (any reason): ask about it again. */
    noteDown() {
      if (connectedId) upsert(connectedId, { lastSeen: now() });
      connectedId = null;
      schedule();
    },

    /**
     * The relay closed the socket with 4503: machine `id` is offline. It is marked offline (as seen
     * by this page now) and checked every 30 s while visible; onOnline() is called when it is
     * online again (or its state cannot be read). → stop() (conn.js calls it when it connects again).
     */
    watchOffline(id, onOnline) {
      const m = validMachine(id);
      connectedId = null;
      watched = { id: m, onOnline: typeof onOnline === 'function' ? onOnline : () => {}, last: now() };
      const w = watched;
      // "Offline since" comes from the relay's answer (asked at once); an online entry's lastSeen
      // is when it was last asked, not when it went away.
      const prev = m ? health.get(m) : null;
      if (m && setHealth(m, false, prev && prev.online === false ? prev.lastSeen : null)) emit();
      schedule();
      return () => {
        if (watched === w) { watched = null; schedule(); }
      };
    },

    /** Stop every timer (tests). */
    dispose() {
      disposed = true;
      stopTimer();
      listeners.clear();
      watched = null;
    },
  };
  return api;
}
