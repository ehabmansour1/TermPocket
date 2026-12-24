// Engine side of the terminals (PROTOCOL.md §4.1, §5.3, §10.17). Since M5 the terminals live in the desktop
// app's terminal host (termpocket-ptyd; since M6b there is no Node ptyhost fallback), and the app's services
// (crates/tp-services) own everything the phones see: sessions, attachments, visibility, the size owner,
// workspace links and attention. This module is what is left in the engine:
//
//   * `pty.*` from phones are forwarded over the services pipe (svcClient.js), with the keystroke-like calls
//     exempt from the in-flight cap (D22);
//   * `pty.list` is answered from a cache fed by the `pty.changed` / `pty.exit` broadcasts, so the probe of old
//     PWAs stays fast even while the services are down (D22);
//   * the VS Code mirror plumbing (§5.3): every window is a pseudo client `vs:<windowId>` of the services; the
//     output the services route to it arrives through `onPseudo` and goes to the window as `mirror.data`;
//   * `/status` (`terminals`, `ptyHost`) and the hub API (vscodeHub.js) keep their shapes.
//
// The engine never loads node-pty. Without the services (the standalone agent, D23) there are no terminals:
// `pty.list` is `[]` and every other `pty.*` fails with E_NOSVC "terminals need the TermPocket app".

import { SVC_EXEMPT } from './svcClient.js';

/** E_NOSVC text while the app's services (and so the terminal host) are not connected. */
export const PTY_RECONNECTING = 'terminal host is reconnecting; try again in a moment';
/** E_NOSVC text of an engine that runs without the desktop app (D23). */
export const PTY_NEEDS_APP = 'terminals need the TermPocket app';

/** `pty.*` methods forwarded to the services (`pty.list` is answered here). */
export const PTY_FORWARDED = Object.freeze([
  'pty.create',
  'pty.attach',
  'pty.detach',
  'pty.input',
  'pty.resize',
  'pty.claimSize',
  'pty.setVisible',
  'pty.restore',
  'pty.kill',
  'pty.rename',
  'pty.assign',
  'pty.procs',
  'pty.policy',
]);

/** `waitForPid`: the services already wait up to 3 s for the pid of a new terminal. */
const PID_WAIT_MS = 3000;
/** A mirrored terminal that left the list: wait this long for its `pty.exit` before telling the window. */
const MIRROR_EXIT_FALLBACK_MS = 3000;
/**
 * `pty.list` right after the services (re)connected: wait at most this long for their list, so a phone that
 * connects with the engine does not get an empty list (the probe while the services are DOWN never waits).
 */
const LIST_LOAD_WAIT_MS = 2000;
/**
 * `mirror.rebind` from a window that reconnected to a NEW engine: wait at most this long for the services
 * to connect and list their terminals (the extension waits 20 s for the whole rebind).
 */
const REBIND_LOAD_WAIT_MS = 10_000;
const PSEUDO_PREFIX = 'vs:';

const quiet = { info() {}, warn() {}, error() {}, debug() {} };

function codedError(message, code) {
  const err = new Error(message);
  err.code = code;
  return err;
}

const isSession = (s) => !!s && typeof s === 'object' && !Array.isArray(s) && typeof s.id === 'string' && s.id !== '';

/**
 * @param {object} opts
 * @param {object|null} [opts.svc]     the services forwarder (createSvcForwarder), or null: no terminals (D23).
 *                                     Uses call(m, p, client, {exempt}), send(obj), connected, features(),
 *                                     ptyInfo?(), onClientClose(client) and setPtyTap?(tap).
 * @param {object} [opts.registry]     phone registry (emitChanged broadcasts the cached list)
 * @param {object} [opts.log]
 * @param {(windowId: string) => string} [opts.windowName]  the VS Code window's name (the `device` of its
 *                                     pseudo client, shown as "Size set by …")
 */
export function createPtyFacade({ svc = null, registry = null, log = null, windowName = null } = {}) {
  const logger = log ?? quiet;
  /** id → Session as the services last described it (pty.changed, pty.exit, replies). */
  const cache = new Map();
  /** id → {windowId, open, exitSent, tid?}: terminals mirrored into a VS Code window by this engine. */
  const mirrors = new Map();
  /** id → windowId: the window a terminal was last mirrored into (kept when the window goes away). */
  const hints = new Map();
  /** id → Set<client>: phones attached through this engine (for /status only; the services route). */
  const attachments = new Map();
  /** windowId → the pseudo client object (its in-flight counters live on it). */
  const vsClients = new Map();
  /** id → timer: a mirrored terminal left the list, its mirror.exit is due unless pty.exit comes first. */
  const removalTimers = new Map();
  let mirrorSink = null;
  let disposed = false;
  let changedTimer = null;
  /** Counts pty.changed broadcasts: a pty.list answer older than one of them is not applied. */
  let changedSeen = 0;
  /** Bumped on every services (re)connect. */
  let connGen = 0;
  /** The services answered pty.list or sent pty.changed on this connection (a terminal host is reachable). */
  let hostReachable = false;
  /** The first pty.list of this connection was answered (or failed): the cache is as good as it gets. */
  let listSettled = false;
  /** Callers waiting for listSettled (see whenListed). */
  const listWaiters = new Set();
  let everConnected = false;

  const managed = !!svc;
  const svcConnected = () => !!svc && svc.connected === true;
  const hostFeatures = () => {
    try {
      return svcConnected() && typeof svc.features === 'function' ? svc.features() : [];
    } catch {
      return [];
    }
  };
  const hasPty2 = () => hostFeatures().includes('pty2');

  function unavailable() {
    return codedError(managed ? PTY_RECONNECTING : PTY_NEEDS_APP, 'E_NOSVC');
  }

  // ---- sessions --------------------------------------------------------------------------------

  /** The Session a client sees, with this engine's mirror state (`mirror`) when it has one. */
  function toJson(s) {
    if (!isSession(s)) return s;
    const m = mirrors.get(s.id);
    const mirror = m ? { windowId: m.windowId } : s.mirror && typeof s.mirror === 'object' && typeof s.mirror.windowId === 'string' ? { windowId: s.mirror.windowId } : null;
    return { ...s, mirror };
  }

  const list = () => [...cache.values()].map(toJson);

  function get(id) {
    const s = cache.get(String(id));
    return s ? toJson(s) : null;
  }

  function upsert(s) {
    if (!isSession(s)) return;
    cache.set(s.id, { ...s });
  }

  /** A terminal left the list (killed, pruned, gone with its host). */
  function onRemoved(id) {
    cache.delete(id);
    attachments.delete(id);
    const m = mirrors.get(id);
    if (!m) {
      hints.delete(id);
      return;
    }
    if (m.exitSent) {
      dropMirror(id, m);
      return;
    }
    if (removalTimers.has(id)) return;
    // The window learns about the exit from pty.exit; if that never comes (pruned, the host went away), say so.
    const t = setTimeout(() => {
      removalTimers.delete(id);
      const cur = mirrors.get(id);
      if (!cur) return;
      mirrorExit(id, null);
      dropMirror(id, cur);
    }, MIRROR_EXIT_FALLBACK_MS);
    t.unref?.();
    removalTimers.set(id, t);
  }

  function dropMirror(id, m) {
    if (mirrors.get(id) === m) mirrors.delete(id);
    hints.delete(id);
    const t = removalTimers.get(id);
    if (t) {
      clearTimeout(t);
      removalTimers.delete(id);
    }
  }

  /** The services' complete list (pty.changed, or the pty.list answer after a connect). */
  function replaceAll(sessions) {
    const seen = new Set();
    for (const s of sessions) {
      if (!isSession(s)) continue;
      seen.add(s.id);
      upsert(s);
      const t = removalTimers.get(s.id);
      if (t) {
        clearTimeout(t);
        removalTimers.delete(s.id);
      }
    }
    for (const id of [...cache.keys()]) if (!seen.has(id)) onRemoved(id);
  }

  /** Remember a session a reply carried (a Session, or `{session, …}`). */
  function learn(r) {
    if (isSession(r) && Number.isFinite(r.createdAt)) upsert(r);
    else if (r && typeof r === 'object' && isSession(r.session)) upsert(r.session);
  }

  /** Broadcast pty.changed with the cached list (coalesced within the same tick). */
  function emitChanged() {
    if (changedTimer || disposed || !registry) return;
    changedTimer = setImmediate(() => {
      changedTimer = null;
      registry.broadcast('pty.changed', { sessions: list() });
    });
  }

  // ---- the services ------------------------------------------------------------------------------

  /** The cache holds the services' list of this connection (or their pty.list failed): wake the waiters. */
  function settleList() {
    listSettled = true;
    for (const wake of [...listWaiters]) wake();
  }

  /**
   * Resolves once the cache holds the services' list of the current connection, or after `timeoutMs`.
   * `whileDown`: also wait while the services are not connected yet (else that resolves at once).
   */
  function whenListed(timeoutMs, { whileDown = false } = {}) {
    const ready = () => disposed || listSettled || !managed || (!whileDown && !svcConnected());
    if (ready()) return Promise.resolve();
    return new Promise((resolve) => {
      const wake = () => {
        if (!ready()) return;
        clearTimeout(timer);
        listWaiters.delete(wake);
        resolve();
      };
      const timer = setTimeout(() => {
        listWaiters.delete(wake);
        resolve();
      }, timeoutMs);
      timer.unref?.();
      listWaiters.add(wake);
    });
  }

  /** Forward `m` to the services as `client`; an E_NOSVC (pipe down or closing) reads as the pty text. */
  async function forward(m, p, client) {
    if (disposed) throw new Error('agent is shutting down');
    if (!svcConnected()) throw unavailable();
    try {
      return await svc.call(m, p && typeof p === 'object' && !Array.isArray(p) ? p : {}, client ?? null, { exempt: SVC_EXEMPT.has(m) });
    } catch (err) {
      if (err && err.code === 'E_NOSVC') throw unavailable();
      throw err;
    }
  }

  /** A notification to the services (dropped while disconnected). */
  function send(obj) {
    if (!svcConnected() || typeof svc.send !== 'function') return false;
    return svc.send(obj);
  }

  function sendMirror(id, windowId) {
    send({ op: 'pty.mirror', id, windowId });
  }

  /** The services' copy says `windowId` shows it: clear that locally until their next pty.changed. */
  function forgetShown(id, windowId) {
    const s = cache.get(id);
    if (s && s.mirror && typeof s.mirror === 'object' && s.mirror.windowId === windowId) cache.set(id, { ...s, mirror: null });
  }

  /** The pseudo client of a VS Code window (PROTOCOL.md §10.12). */
  function vsClient(windowId) {
    let c = vsClients.get(windowId);
    if (!c) {
      c = { id: `${PSEUDO_PREFIX}${windowId}`, via: 'direct', clientName: 'VS Code', device: '', local: true, deviceId: '' };
      vsClients.set(windowId, c);
    }
    if (typeof windowName === 'function') {
      try {
        const n = windowName(windowId);
        if (typeof n === 'string' && n) c.device = n.slice(0, 64);
      } catch {
        /* the name is cosmetic */
      }
    }
    return c;
  }

  /** The services connected (or reconnected): load the list, put the mirrors and attachments back. */
  function onSvcConnected() {
    connGen += 1;
    const gen = connGen;
    hostReachable = false;
    listSettled = false;
    const changedBefore = changedSeen;
    const again = everConnected;
    everConnected = true;
    svc.call('pty.list', {}, null).then(
      (sessions) => {
        if (gen !== connGen || disposed) return;
        hostReachable = true;
        // A pty.changed that arrived meanwhile is at least as new as this answer (and the phones got it).
        if (changedSeen === changedBefore && Array.isArray(sessions)) {
          replaceAll(sessions);
          // A phone that listed while the cache was still empty (it connected with this engine) learns the
          // terminals now.
          emitChanged();
        }
        settleList();
      },
      (err) => {
        logger.debug(`terminal list after connecting: ${err.message}`);
        if (gen === connGen) settleList();
      },
    );
    if (!again) return;
    // The services may have lost every attachment (they restarted): mirrors attach again (their windows keep
    // their terminals; output in between is lost), and phones are told to attach again (with `since`).
    for (const [id, m] of mirrors) {
      if (!m.open) continue;
      forward('pty.attach', { id }, vsClient(m.windowId)).then(
        () => {
          if (mirrors.get(id) === m) sendMirror(id, m.windowId);
        },
        (err) => logger.debug(`pty ${id}: mirror re-attach failed: ${err.message}`),
      );
    }
    for (const [id, clients] of attachments) {
      const text = JSON.stringify({ t: 'evt', ev: 'pty.resync', p: { id } });
      for (const c of clients) {
        if (typeof c.isOpen === 'function' && !c.isOpen()) {
          clients.delete(c);
          continue;
        }
        if (typeof c.sendText === 'function') c.sendText(text);
        else if (typeof c.sendJson === 'function') c.sendJson(JSON.parse(text));
      }
    }
  }

  function onSvcDisconnected() {
    connGen += 1;
    hostReachable = false;
    listSettled = false;
    // Waiters that do not wait for a reconnect (pty.list) answer from the cache now.
    for (const wake of [...listWaiters]) wake();
  }

  /** A broadcast from the services (every phone gets it too). */
  function onSvcEvent(ev, p) {
    if (disposed || !p || typeof p !== 'object') return;
    if (ev === 'pty.changed' && Array.isArray(p.sessions)) {
      changedSeen += 1;
      hostReachable = true;
      replaceAll(p.sessions);
      settleList();
      return;
    }
    if (ev === 'pty.exit' && typeof p.id === 'string') {
      const s = cache.get(p.id);
      const exitCode = Number.isInteger(p.exitCode) ? p.exitCode : null;
      if (s) cache.set(p.id, { ...s, exited: true, exitCode });
      mirrorExit(p.id, exitCode);
    }
  }

  /** An event the services addressed to a pseudo client `vs:<windowId>`. */
  function onPseudo(clientId, ev, p) {
    if (disposed || typeof clientId !== 'string' || !clientId.startsWith(PSEUDO_PREFIX)) return;
    const windowId = clientId.slice(PSEUDO_PREFIX.length);
    const q = p && typeof p === 'object' ? p : {};
    const id = typeof q.id === 'string' ? q.id : null;
    if (!id) return;
    const m = mirrors.get(id);
    if (!m || m.windowId !== windowId) return;
    if (ev === 'pty.data') {
      // Only after mirror.open went out: earlier output is in the buffer mirror.open carries.
      if (!m.open || typeof q.d !== 'string' || !mirrorSink) return;
      try {
        mirrorSink.data(windowId, id, q.d);
      } catch (err) {
        logger.debug(`pty ${id}: mirror data failed: ${err.message}`);
      }
    } else if (ev === 'pty.exit') {
      mirrorExit(id, Number.isInteger(q.exitCode) ? q.exitCode : null);
    } else if (ev === 'pty.resync') {
      // A VS Code terminal cannot be reset: the output the host could not replay is missing there.
      logger.debug(`pty ${id}: the terminal host reconnected; the VS Code window may miss some output`);
    }
  }

  function mirrorExit(id, exitCode) {
    const m = mirrors.get(id);
    if (!m || m.exitSent) return;
    m.exitSent = true;
    if (!mirrorSink) return;
    try {
      mirrorSink.exit(m.windowId, id, exitCode);
    } catch (err) {
      logger.debug(`pty ${id}: mirror exit failed: ${err.message}`);
    }
  }

  if (svc && typeof svc.setPtyTap === 'function') {
    svc.setPtyTap({ event: onSvcEvent, pseudo: onPseudo, connected: onSvcConnected, disconnected: onSvcDisconnected });
  }

  // ---- operations ------------------------------------------------------------------------------

  /**
   * Create a terminal (`pty.create`). With `vscodeWindowId` it is mirrored into that window: the caller (the
   * method handler or the hub) then calls openMirror(). Resolves with the Session.
   */
  async function create(params = {}, client = null) {
    if (disposed) throw new Error('agent is shutting down');
    const p = params && typeof params === 'object' && !Array.isArray(params) ? { ...params } : {};
    const windowId = typeof p.vscodeWindowId === 'string' && p.vscodeWindowId ? p.vscodeWindowId : null;
    if (windowId && !(mirrorSink && mirrorSink.hasWindow(windowId))) throw new Error('vscode window not connected');
    const s = await forward('pty.create', p, client ?? (windowId ? vsClient(windowId) : null));
    if (!isSession(s)) throw new Error('the terminal host returned no session');
    upsert(s);
    if (windowId) {
      mirrors.set(s.id, { windowId, open: false, exitSent: false });
      hints.set(s.id, windowId);
    }
    logger.info(`pty ${s.id} started${windowId ? ` (mirrored to ${windowId})` : ''}`);
    return toJson(cache.get(s.id) ?? s);
  }

  /** Resolve with the session once it has a pid (or exited, or left the list, or `timeoutMs` passed). */
  function waitForPid(s, timeoutMs = PID_WAIT_MS) {
    const id = isSession(s) ? s.id : String(s);
    const current = () => cache.get(id);
    const done = (x) => x && (Number.isInteger(x.pid) && x.pid > 0 ? true : x.exited === true);
    if (!current() || done(current())) return Promise.resolve(get(id) ?? s);
    return new Promise((resolve) => {
      const t0 = Date.now();
      const tick = () => {
        const x = current();
        if (!x || done(x) || Date.now() - t0 >= timeoutMs) resolve(get(id) ?? s);
        else setTimeout(tick, 25);
      };
      setTimeout(tick, 25);
    });
  }

  /**
   * Open the VS Code terminal for a mirrored session (fire-and-forget): attach as the window's pseudo client
   * (no viewer: the raw ring), then, right in the reply's continuation (before any later output is routed,
   * svcClient.js), `pty.mirror` to the services and `mirror.open` to the window. Accepts a Session or an id,
   * and an optional window id (default: the session's mirror).
   */
  function openMirror(sessionOrId, windowIdArg = null) {
    const id = isSession(sessionOrId) ? sessionOrId.id : typeof sessionOrId === 'string' ? sessionOrId : null;
    if (!id || !mirrorSink || !svc) return;
    let m = mirrors.get(id);
    const windowId = typeof windowIdArg === 'string' && windowIdArg ? windowIdArg : m ? m.windowId : null;
    if (!windowId) return;
    if (!m || m.windowId !== windowId) {
      m = { windowId, open: false, exitSent: false };
      mirrors.set(id, m);
      hints.set(id, windowId);
    }
    const mine = m;
    forward('pty.attach', { id }, vsClient(windowId))
      .then((r) => {
        if (mirrors.get(id) !== mine) return null;
        learn(r);
        mine.open = true;
        sendMirror(id, windowId);
        const session = toJson(isSession(r && r.session) ? r.session : cache.get(id) ?? { id });
        return mirrorSink.open(windowId, session, r && typeof r.buffer === 'string' ? r.buffer : '');
      })
      .then((r) => {
        if (mirrors.get(id) === mine && r && typeof r === 'object' && r.tid != null) mine.tid = String(r.tid);
      })
      .catch((err) => {
        logger.warn(`pty ${id}: mirror.open in ${windowId} failed: ${err.message}`);
        if (mirrors.get(id) === mine) {
          dropMirror(id, mine);
          sendMirror(id, null);
        }
      });
  }

  /**
   * A VS Code window re-binds one of its mirror terminals after (re)connecting (§5.3 mirror.rebind). Resolves
   * {ptyId, ok:true, session, buffer} or {ptyId, ok:false, gone, e}; rejects when the services are down.
   */
  async function rebindMirror(windowId, ptyId) {
    const id = String(ptyId);
    // A window that reconnected to a new engine may ask before the services connected and listed their
    // terminals: an empty cache would read as "gone" and end the window's terminal for good.
    await whenListed(REBIND_LOAD_WAIT_MS, { whileDown: true });
    const s = cache.get(id);
    if (!s) return { ptyId: id, ok: false, gone: true, e: 'no such session' };
    // Only the window the session was mirrored into may re-bind it: a window must never take over a phone's
    // own terminal or another window's mirror (mirror.closed on it would kill it).
    const local = mirrors.get(id);
    const shown = s.mirror && typeof s.mirror === 'object' && typeof s.mirror.windowId === 'string' ? s.mirror.windowId : null;
    const hint = typeof s.mirrorWindowId === 'string' && s.mirrorWindowId ? s.mirrorWindowId : null;
    const owner = (local ? local.windowId : null) ?? shown ?? hint ?? hints.get(id) ?? null;
    if (owner !== windowId) {
      return { ptyId: id, ok: false, gone: false, e: owner ? 'shown in another VS Code window' : 'not a mirrored terminal of this window' };
    }
    const m = { windowId, open: false, exitSent: false };
    mirrors.set(id, m);
    hints.set(id, windowId);
    let r;
    try {
      r = await forward('pty.attach', { id }, vsClient(windowId));
    } catch (err) {
      if (mirrors.get(id) === m) mirrors.delete(id);
      if (/no such session/.test(err.message || '')) return { ptyId: id, ok: false, gone: true, e: 'no such session' };
      throw err;
    }
    // The reply's continuation: output after the buffer is mirror.data from here on.
    if (mirrors.get(id) !== m) return { ptyId: id, ok: false, gone: false, e: 'shown in another VS Code window' };
    learn(r);
    m.open = true;
    sendMirror(id, windowId);
    const session = toJson(isSession(r && r.session) ? r.session : cache.get(id) ?? s);
    return { ptyId: id, ok: true, session, buffer: r && typeof r.buffer === 'string' ? r.buffer : '' };
  }

  /** The caller of a mirror call: the window's pseudo client, else the engine itself. */
  const mirrorCaller = (id) => {
    const m = mirrors.get(id);
    return m ? vsClient(m.windowId) : null;
  };

  /** mirror.input (hub): `pty.input` as the window. Validation errors throw; host errors are only logged. */
  function input(id, d) {
    const sid = String(id);
    if (typeof d !== 'string') throw new Error('d must be a string');
    if (!svcConnected()) throw unavailable();
    forward('pty.input', { id: sid, d }, mirrorCaller(sid)).catch((err) => logger.debug(`pty ${sid}: input failed: ${err.message}`));
    return true;
  }

  /** mirror.resize (hub): a size claim by the window (`pty.resize` on a basic terminal host, D18). */
  function resize(id, cols, rows) {
    const sid = String(id);
    if (!svcConnected()) throw unavailable();
    const m = hasPty2() ? 'pty.claimSize' : 'pty.resize';
    forward(m, { id: sid, cols, rows }, mirrorCaller(sid)).then(learn, (err) => logger.debug(`pty ${sid}: ${m} failed: ${err.message}`));
    return true;
  }

  /** mirror.closed (hub, after clearMirror): end the terminal and remove it. */
  function kill(id) {
    const sid = String(id);
    if (!svcConnected()) throw unavailable();
    forward('pty.kill', { id: sid }, mirrorCaller(sid)).then(
      () => onRemoved(sid),
      (err) => logger.debug(`pty ${sid}: kill failed: ${err.message}`),
    );
    return true;
  }

  /** Stop mirroring one session (before killing it on mirror.closed): no mirror.exit follows. */
  function clearMirror(id) {
    const sid = String(id);
    const m = mirrors.get(sid);
    if (!m) return;
    dropMirror(sid, m);
    forgetShown(sid, m.windowId);
    sendMirror(sid, null);
  }

  /** A VS Code window went away: its mirrors keep running unmirrored (the window may re-bind them). */
  function clearMirrorsForWindow(windowId) {
    if (svc && typeof svc.onClientClose === 'function') svc.onClientClose({ id: `${PSEUDO_PREFIX}${windowId}` });
    for (const [id, m] of [...mirrors]) {
      if (m.windowId !== windowId) continue;
      mirrors.delete(id);
      const t = removalTimers.get(id);
      if (t) {
        clearTimeout(t);
        removalTimers.delete(id);
      }
      // The hint stays: the same window re-binds after reconnecting.
      sendMirror(id, null);
    }
    for (const id of cache.keys()) forgetShown(id, windowId);
    vsClients.delete(windowId);
  }

  function attach(id, client) {
    if (!client || typeof id !== 'string') return;
    let set = attachments.get(id);
    if (!set) {
      set = new Set();
      attachments.set(id, set);
    }
    set.add(client);
  }

  function detach(id, client) {
    const set = attachments.get(id);
    if (!set || !client) return;
    set.delete(client);
    if (!set.size) attachments.delete(id);
  }

  // ---- /ws methods -------------------------------------------------------------------------------

  const methods = {
    'pty.list': async (p = {}) => {
      // Connected but the services' list is not in yet (the engine just started or reconnected): wait for it
      // briefly. While the services are down this answers from the cache at once.
      await whenListed(LIST_LOAD_WAIT_MS);
      const all = list();
      return typeof p?.ws === 'string' && p.ws ? all.filter((s) => s.ws === p.ws) : all;
    },
    'pty.create': async (p = {}, client) => {
      const s = await create(p, client);
      if (mirrors.has(s.id)) openMirror(s.id);
      return toJson(cache.get(s.id) ?? s);
    },
    'pty.attach': async (p = {}, client) => {
      const r = await forward('pty.attach', p, client);
      learn(r);
      if (r && typeof r === 'object' && isSession(r.session)) attach(r.session.id, client);
      return r;
    },
    'pty.setVisible': async (p = {}, client) => {
      const r = await forward('pty.setVisible', p, client);
      learn(r);
      if (r && typeof r === 'object' && isSession(r.session)) attach(r.session.id, client);
      return r;
    },
    'pty.detach': async (p = {}, client) => {
      const r = await forward('pty.detach', p, client);
      detach(String(p?.id), client);
      return r;
    },
    'pty.kill': async (p = {}, client) => {
      const r = await forward('pty.kill', p, client);
      if (p && typeof p.id === 'string') onRemoved(p.id);
      return r;
    },
  };
  for (const m of PTY_FORWARDED) {
    if (methods[m]) continue;
    methods[m] = async (p = {}, client) => {
      const r = await forward(m, p, client);
      learn(r);
      return r;
    };
  }

  // ---- monitor -----------------------------------------------------------------------------------

  /** Where the terminals live (/status `ptyHost`, PROTOCOL.md §2.1). */
  function hostStatus() {
    const connected = svcConnected();
    let info = null;
    try {
      info = connected && typeof svc.ptyInfo === 'function' ? svc.ptyInfo() : null;
    } catch {
      info = null;
    }
    let mode = 'none';
    if (connected) {
      if (info && (info.mode === 'ptyd' || info.mode === 'node' || info.mode === 'none')) mode = info.mode;
      else if (hasPty2()) mode = 'ptyd';
      else if (hostReachable) mode = 'node';
    }
    const all = [...cache.values()];
    return {
      mode,
      running: mode !== 'none',
      pid: Number.isInteger(info?.pid) && info.pid > 0 ? info.pid : null,
      sessions: all.length,
      live: all.filter((s) => !s.exited).length,
      dormant: all.filter((s) => !!s.dormant).length,
      startedAt: Number.isFinite(info?.startedAt) ? info.startedAt : null,
      version: typeof info?.version === 'string' && info.version ? info.version : null,
      lastError: !managed ? PTY_NEEDS_APP : connected ? null : 'the app services are not connected',
    };
  }

  return {
    methods,
    /** Nothing to wait for (kept for callers of the old manager). */
    ready: Promise.resolve(),
    list,
    get,
    toJson,
    emitChanged,
    setMirrorSink(sink) {
      mirrorSink = sink;
    },
    create,
    waitForPid,
    openMirror,
    rebindMirror,
    input,
    resize,
    kill,
    clearMirror,
    clearMirrorsForWindow,
    onClientClose(client) {
      for (const id of [...attachments.keys()]) detach(id, client);
    },
    /** Local monitor: the terminals a given phone attached to through this engine. */
    describeClient(client) {
      const attached = [];
      for (const [id, set] of attachments) if (set.has(client)) attached.push(id);
      return { attached };
    },
    /** Local monitor (/status): the cached terminals with their attached-phone counts, and the terminal host. */
    monitorStatus() {
      return {
        terminals: [...cache.values()].map((s) => ({
          id: s.id,
          title: s.title,
          pid: Number.isInteger(s.pid) ? s.pid : null,
          exited: s.exited === true,
          dormant: !!s.dormant,
          mirror: mirrors.has(s.id) || !!(s.mirror && typeof s.mirror === 'object'),
          attachedClients: attachments.get(s.id)?.size ?? 0,
        })),
        ptyHost: hostStatus(),
      };
    },
    hostStatus,
    /** The services' taps (also installed through svc.setPtyTap when the forwarder has it). */
    onSvcEvent,
    onPseudo,
    onSvcConnected,
    onSvcDisconnected,
    /** Engine shutdown: the terminals keep running in their host; only local state goes. */
    async dispose() {
      disposed = true;
      for (const wake of [...listWaiters]) wake();
      if (changedTimer) {
        clearImmediate(changedTimer);
        changedTimer = null;
      }
      for (const t of removalTimers.values()) clearTimeout(t);
      removalTimers.clear();
      mirrors.clear();
      hints.clear();
      attachments.clear();
      vsClients.clear();
      cache.clear();
    },
  };
}
