// The server copy (always-on step 3): the copy of the projects that the computers keep encrypted on
// the relay, read and edited by this browser while every computer is off. No DOM at load (the tests
// import it in Node); the network, the database, the crypto and the key come in (vaultnet.js,
// vaultdb.js, syncfmt-web.js, vaultkey.js: package W).
//
//   openSrvCopy({keys, net?, db, fmt, machines?, now?, setTimer?, visible?, channel?}) → copy
//
// * GET /vault (ETag; a 304 makes no other request) lists the refs and the machines with their device
//   ids. A computer's ref is used only when ref.dev is that machine's dev and the body's machine id is
//   that machine. Every body has a counter `n`: the highest per tag is kept (`seen`).
// * Each computer writes one `webidx` ref (its projects and the acks of the web edits) and one `tree`
//   ref per checkout (C3, C4). The browser computes only the webidx tags (and, for the read-only
//   terminals, the step 1 `shelfidx` tags); tree tags come from the webidx.
// * The working view of a tree = its manifest (HEAD) + its overlay (the files as saved on disk) +
//   this browser's edits (IndexedDB `edits`, plaintext, kept until an ack covers them).
// * Edits go up as one `webedits` ref per tree (C5): 2 s after the last save, at least 10 s between
//   PUTs, `expect` = the last ver, content objects first (`have`, then the missing ones).
// * Polling: every 30 s while watched (the server copy is open) and the page is visible, every 60 s
//   while sent edits wait, none while the page is hidden.

import { RpcError } from '../conn.js';
import { srvFlagText, SRV_TOOBIG_TEXT, SRV_TOOMANY_TEXT, SRV_CASE_TEXT } from './alwayson.js';

export const SRV_LIMITS = Object.freeze({
  POLL_MS: 30000,
  WAIT_POLL_MS: 60000,
  DEBOUNCE_MS: 2000,
  SPACING_MS: 10000,
  FALLBACK_MS: 120000,
  SENT_OLD_MS: 24 * 3600000,
  NET_RETRY_MS: 30000,
  RATE_RETRY_MS: 60000,
  FULL_RETRY_MS: 5 * 60000,
  MAX_FILES: 128,
  MAX_IDS: 256,
  MAX_BODY: 65536,
  MAX_TEXT: 1048576,
  MAX_SIZE: 8 * 1048576,
  HAVE_MAX: 1024,
  OBJ_TOUCH_MS: 10 * 60000,
  DONE_KEEP_MS: 3600000,
  CHUNK_MIN: 64512,
  CHUNK_MAX: 1047552,
});

const L = SRV_LIMITS;
const FINAL_HOW = new Set(['saved', 'merged', 'same', 'copy', 'kept']);
const MODES = new Set(['100644', '100755']);
const OID_RE = /^(?:[0-9a-f]{40}|[0-9a-f]{64})$/;
const TAG_RE = /^[0-9a-f]{32}$/;
const utf8 = new TextEncoder();
const utf8d = new TextDecoder();
const str = (v) => (typeof v === 'string' ? v : '');
const int = (v, d = 0) => (typeof v === 'number' && Number.isFinite(v) ? v : d);
const safe = (fn, d) => { try { return fn(); } catch { return d; } };

/** An error the workbench shows (conn.js RpcError: message, code, data). */
export function srvError(code, message, data) {
  return new RpcError(message, 'srvcopy', code, data);
}

/* ------------------------------------------------------------------ pure helpers */

/** Code points HFS+ ignores in names (syncfmt::hfs_ignorable). */
const HFS_IGNORABLE = /[\u200c-\u200f\u202a-\u202e\u206a-\u206f\ufeff]/g;

/**
 * syncfmt::is_git_name: a name that is (or that Windows or macOS treat as) `.git`, or its NTFS 8.3
 * form `git~N`: without the HFS+ ignorable code points, in lower case, trailing '.' and ' ' cut.
 */
export function isGitName(seg) {
  const t = String(seg).replace(HFS_IGNORABLE, '').toLowerCase().replace(/[. ]+$/, '');
  return t === '.git' || /^git~[0-9]+$/.test(t);
}

/**
 * syncfmt::valid_path (the computers' receiver check, so one edit never makes a whole webedits body
 * unreadable): a relative '/' path of at most 4096 UTF-8 bytes; no leading '/', no '\', no control
 * characters, no empty, '.' or '..' segment, and no segment that is a git name (isGitName).
 */
export function validPath(rel) {
  if (typeof rel !== 'string' || !rel || rel.length > 4096) return false;
  if (utf8.encode(rel).length > 4096) return false;
  if (rel.startsWith('/') || rel.includes('\\')) return false;
  // eslint-disable-next-line no-control-regex
  if (/[\u0000-\u001f\u007f]/.test(rel)) return false;
  for (const seg of rel.split('/')) {
    if (!seg || seg === '.' || seg === '..' || isGitName(seg)) return false;
  }
  return true;
}

/** Number of objects of a blob: max(1, ceil(size / chunk)). */
export const chunksOf = (size, chunk) => Math.max(1, Math.ceil(int(size) / chunk));

/** The file services' search glob (search.rs glob_match): `*` and `?` never cross '/'; [..] sets. */
export function globMatch(pattern, text) {
  const pat = [...pattern];
  const txt = [...text];
  const classAt = (open, c) => {
    let i = open + 1;
    const neg = pat[i] === '!' || pat[i] === '^';
    if (neg) i += 1;
    const first = i;
    if (pat[i] === ']') i += 1;
    while (i < pat.length && pat[i] !== ']') i += 1;
    if (i >= pat.length) return null;
    const set = pat.slice(first, i);
    let hit = false;
    for (let k = 0; k < set.length;) {
      if (set[k + 1] === '-' && k + 2 < set.length) { hit = hit || (c >= set[k] && c <= set[k + 2]); k += 3; } else { hit = hit || set[k] === c; k += 1; }
    }
    return { hit: c !== '/' && hit !== neg, next: i + 1 };
  };
  const token = (p, c) => {
    if (p >= pat.length) return -1;
    const t = pat[p];
    if (t === '?') return c !== '/' ? p + 1 : -1;
    if (t === '[') { const m = classAt(p, c); if (m) return m.hit ? m.next : -1; }
    return t === c ? p + 1 : -1;
  };
  let p = 0;
  let t = 0;
  let star = null;
  while (t < txt.length) {
    if (pat[p] === '*') { star = [p + 1, t]; p += 1; continue; }
    const next = token(p, txt[t]);
    if (next >= 0) { p = next; t += 1; continue; }
    if (star && txt[star[1]] !== '/') { star = [star[0], star[1] + 1]; p = star[0]; t = star[1]; continue; }
    return false;
  }
  for (; p < pat.length; p++) if (pat[p] !== '*') return false;
  return true;
}

/** fs.search on a list of relative paths: the basename (or, with '/', trailing whole segments) matches `*query*`. */
export function searchPaths(paths, query, max = 50) {
  const pattern = `*${String(query)}*`;
  const whole = String(query).includes('/');
  const out = [];
  for (const rel of paths) {
    if (out.length >= max) break;
    const segs = rel.split('/');
    if (segs.slice(0, -1).some((s) => s === 'node_modules' || s === '.git')) continue;
    if (!whole) { if (globMatch(pattern, segs[segs.length - 1])) out.push(rel); continue; }
    for (let i = 0; i < segs.length; i++) {
      if (globMatch(pattern, segs.slice(i).join('/'))) { out.push(rel); break; }
    }
  }
  return out;
}

/**
 * The projects of the computers' webidx entries as groups: never two entries of one machine in a
 * group; across machines by `links` ({machine, ws}), else the same tags[0] and name. Newest
 * `changed` first, in each group and between groups. → [{id, name, changed, members:[entry]}]
 */
export function groupProjects(entries) {
  const list = (Array.isArray(entries) ? entries : []).filter((e) => e && TAG_RE.test(str(e.tag)) && e.machine && str(e.machine.id));
  const parent = list.map((_, i) => i);
  const machinesOf = list.map((e) => new Set([e.machine.id]));
  const find = (i) => { while (parent[i] !== i) { parent[i] = parent[parent[i]]; i = parent[i]; } return i; };
  const unite = (a, b) => {
    const ra = find(a);
    const rb = find(b);
    if (ra === rb) return;
    for (const m of machinesOf[rb]) if (machinesOf[ra].has(m)) return; // one entry per machine
    parent[rb] = ra;
    for (const m of machinesOf[rb]) machinesOf[ra].add(m);
  };
  const byPlace = new Map(list.map((e, i) => [`${e.machine.id}\n${str(e.ws)}`, i]));
  list.forEach((e, i) => {
    for (const l of Array.isArray(e.links) ? e.links : []) {
      if (!l || typeof l !== 'object') continue;
      const j = byPlace.get(`${str(l.machine)}\n${str(l.ws)}`);
      if (j !== undefined && j !== i) unite(i, j);
    }
  });
  const byName = new Map();
  list.forEach((e, i) => {
    const t0 = Array.isArray(e.tags) && typeof e.tags[0] === 'string' ? e.tags[0] : '';
    if (!t0 || !str(e.name)) return;
    const k = `${t0}\n${e.name}`;
    if (byName.has(k)) unite(byName.get(k), i); else byName.set(k, i);
  });
  const groups = new Map();
  list.forEach((e, i) => {
    const r = find(i);
    if (!groups.has(r)) groups.set(r, []);
    groups.get(r).push(e);
  });
  const out = [];
  for (const members of groups.values()) {
    members.sort((a, b) => int(b.changed) - int(a.changed) || (a.tag < b.tag ? -1 : 1));
    const id = `g:${members.map((m) => m.tag).sort()[0]}`;
    out.push({ id, name: str(members[0].name) || 'Project', changed: int(members[0].changed), members });
  }
  out.sort((a, b) => b.changed - a.changed || (a.id < b.id ? -1 : 1));
  return out;
}

/* ------------------------------------------------------------------ the model */

export function openSrvCopy({
  keys,
  net: netIn = null,
  db,
  fmt,
  machines = null,
  now = () => Date.now(),
  setTimer = (fn, ms) => { const t = setTimeout(fn, ms); return () => clearTimeout(t); },
  visible = () => typeof document === 'undefined' || document.visibilityState !== 'hidden',
  channel = null,
} = {}) {
  if (!keys || !db || !fmt) throw new Error('srvcopy: keys, db and fmt are required');

  const listeners = { vault: new Set(), tree: new Set(), edits: new Set(), auth: new Set() };
  const emit = (ev, p) => { for (const fn of [...listeners[ev]]) { try { fn(p); } catch (err) { console.error(`[srvcopy] ${ev} listener failed`, err); } } };
  let disposed = false;

  /* ------------------------------------------------------------ key, net, ids */
  let keyP = null;
  async function key() {
    if (!keyP) {
      keyP = Promise.resolve().then(() => keys.key()).then((k) => {
        if (!k) throw srvError('E_AUTH', 'This browser is not set up for the server copy.');
        return k;
      });
      keyP.catch(() => { keyP = null; });
    }
    return keyP;
  }
  function net() {
    const n = netIn || safe(() => (typeof keys.net === 'function' ? keys.net() : null), null);
    if (!n) throw srvError('E_AUTH', 'This browser is not set up for the server copy.');
    return n;
  }
  let credP = null;
  async function cred() {
    if (!credP) {
      credP = Promise.resolve().then(() => (typeof keys.credential === 'function' ? keys.credential() : null)).then((c) => c || null);
      credP.catch(() => { credP = null; });
    }
    return credP;
  }
  async function webId() {
    const st = safe(() => (typeof keys.state === 'function' ? keys.state() : null), null);
    if (st && str(st.machineId)) return st.machineId;
    const c = await cred();
    if (c && str(c.machineId)) return c.machineId;
    const m = await dbGet('meta', 'machineId');
    if (m && str(m.v)) return m.v;
    throw srvError('E_AUTH', 'This browser is not set up for the server copy.');
  }
  const tags = new Map(); // label → tag
  async function tagOf(label) {
    if (!tags.has(label)) {
      const p = key().then((k) => fmt.vaultTag(k, label));
      tags.set(label, p);
      p.catch(() => tags.delete(label));
    }
    return tags.get(label);
  }
  const idxTag = (machineId) => tagOf(`webidx\n${machineId}`);
  const shelfIdxTag = (machineId) => tagOf(`shelfidx\n${machineId}`);
  const editsTag = async (tree) => tagOf(`webedits\n${await webId()}\n${tree}`);

  /* ------------------------------------------------------------ database (errors never break reading) */
  async function dbGet(store, k) { try { return (await db.get(store, k)) || null; } catch { return null; } }
  async function dbPut(store, v) { try { await db.put(store, v); return true; } catch (err) { console.warn('[srvcopy] db.put', store, err && err.message); return false; } }
  async function dbDel(store, k) { try { await db.del(store, k); } catch { /* ignore */ } }
  async function dbAll(store) { try { const r = await db.all(store); return Array.isArray(r) ? r : []; } catch { return []; } }

  /* ------------------------------------------------------------ vault state */
  let epoch = null;
  let etag = null;
  let refIndex = new Map(); // tag → {tag, ver, at, dev, bytes}
  let vaultMachines = new Map(); // machineId → {machineId, online, lastSeen, dev}
  let idx = new Map(); // machineId → {tag, ver, body, old}
  const bodies = new Map(); // tag → {ver, json}
  const trees = new Map(); // tree tag → loaded tree
  const treeLoads = new Map();
  let seen = null; // tag → n
  let lastOk = 0;
  let web = null; // GET /vault said web:1 (relay 1.4); null before the first answer
  let refreshing = null;

  async function loadSeen() {
    if (seen) return seen;
    seen = new Map();
    for (const r of await dbAll('seen')) if (r && str(r.tag)) seen.set(r.tag, int(r.n));
    return seen;
  }
  /** Keep the highest n per tag; true when `n` is lower than one seen before. */
  async function noteN(tag, n, by) {
    const s = await loadSeen();
    const prev = s.get(tag) || 0;
    if (int(n, -1) < 0) return false;
    if (n > prev) { s.set(tag, n); await dbPut('seen', { tag, n, at: now(), by: str(by) }); }
    return n < prev;
  }

  /** A new relay epoch (the vault was reset): nothing cached is used again. */
  function dropAll() {
    refIndex = new Map();
    idx = new Map();
    bodies.clear();
    trees.clear();
    seen = new Map();
    vers.clear();
    memObjs.clear();
    memBytes = 0;
    etag = null;
  }

  /** A relay ref answer ({tag, ver, at, dev, body, objs, pins}) or null. */
  function normRef(tag, raw) {
    if (!raw || typeof raw !== 'object') return null;
    if (typeof raw.body === 'string') return safe(() => fmt.parseRef(tag, raw), null);
    if (raw.body instanceof Uint8Array) return { tag, ver: raw.ver, prev: raw.prev, at: raw.at, dev: raw.dev, body: raw.body, objs: raw.objs, pins: raw.pins };
    return null;
  }

  /** The opened JSON body of a ref at `ver` (cached by ver; the sealed ref is kept in IndexedDB `refs`). */
  async function openRef(tag, ver, dev) {
    const b = bodies.get(tag);
    if (b && b.ver === ver && b.dev === dev) return b.json;
    let ref = await dbGet('refs', tag);
    if (!ref || ref.ver !== ver) {
      const raw = await net().ref(tag, { ver });
      ref = normRef(tag, raw);
      if (!ref) throw srvError('E_CRYPTO', 'The server sent a copy that cannot be read.');
      await dbPut('refs', { tag, ver: ref.ver, at: ref.at, dev: ref.dev, body: ref.body, objs: ref.objs, pins: ref.pins });
    }
    if (dev && ref.dev !== dev) throw srvError('E_GONE', 'This copy was not written by your computer.');
    let json;
    try {
      json = await fmt.openVaultJson(await key(), ref);
    } catch (err) {
      throw cryptoError(err);
    }
    if (!json || typeof json !== 'object') throw srvError('E_CRYPTO', 'The server sent a copy that cannot be read.');
    bodies.set(tag, { ver: ref.ver, dev: ref.dev, json });
    return json;
  }
  function cryptoError(err) {
    if (err instanceof RpcError) return err;
    const code = err && err.code;
    if (code === 'E_NET' || code === 'E_AUTH' || code === 'E_NOREF') return err;
    const kid = err && err.data && typeof err.data.kid === 'string' ? err.data.kid : null;
    return srvError('E_CRYPTO', code === 'E_SYNC_KEY' ? 'The sync key of this browser does not open this copy.' : 'The server sent a copy that cannot be read.', { cause: code || null, kid });
  }

  /**
   * The machines' webidx bodies (only refs whose dev is the machine's dev). → what opening them
   * showed, for keys.observe(body, {webidx}): [{ok:true}] or [{error:{code:'E_SYNC_KEY', data:{kid}}}].
   */
  async function loadIndexes() {
    const next = new Map();
    const outcomes = [];
    for (const m of vaultMachines.values()) {
      const id = m.machineId;
      let tag;
      try { tag = await idxTag(id); } catch { continue; }
      const ref = refIndex.get(tag);
      if (!ref || !str(m.dev) || ref.dev !== m.dev) continue;
      let body;
      try {
        body = await openRef(tag, ref.ver, m.dev);
      } catch (err) {
        if (err && err.code === 'E_CRYPTO' && err.data && err.data.cause === 'E_SYNC_KEY') {
          emit('auth', { state: 'rotated' });
          outcomes.push({ error: { code: 'E_SYNC_KEY', data: { kid: err.data.kid || null } } });
        }
        console.warn('[srvcopy] webidx', id, err && err.message);
        continue;
      }
      if (body.kind !== 'webidx' || body.v !== 1 || !body.machine || body.machine.id !== id) continue;
      outcomes.push({ ok: true });
      const old = await noteN(tag, int(body.n, 0), id);
      next.set(id, { tag, ver: ref.ver, body, old });
    }
    idx = next;
    return outcomes;
  }

  async function refresh({ force = false } = {}) {
    if (disposed) return { changed: false };
    if (refreshing) return refreshing;
    refreshing = (async () => {
      let r;
      try {
        r = await net().vault({ etag: force ? null : etag });
      } catch (err) {
        if (err && err.code === 'E_AUTH') emit('auth', { state: 'revoked' });
        throw err;
      }
      if (!r || r.status === 304) {
        lastOk = now();
        await settleAll({ cachedOnly: true });
        resumeOnce();
        return { changed: false };
      }
      const body = r.body && typeof r.body === 'object' ? r.body : {};
      if (typeof keys.observe === 'function') { try { await keys.observe(body); } catch (err) { console.warn('[srvcopy] keys.observe', err && err.message); } }
      if (epoch !== null && body.epoch !== epoch) {
        // A new vault: its vers start again, so no ref or object kept from the old one is used.
        dropAll();
        if (typeof db.clear === 'function') { try { await db.clear(['refs', 'objs', 'seen']); } catch { /* vaultkey.observe drops them too */ } }
      }
      epoch = body.epoch ?? null;
      etag = r.etag || null;
      web = body.web === 1;
      const refs = new Map();
      for (const x of Array.isArray(body.refs) ? body.refs : []) if (x && TAG_RE.test(str(x.tag))) refs.set(x.tag, x);
      refIndex = refs;
      const ms = new Map();
      for (const m of Array.isArray(body.machines) ? body.machines : []) if (m && str(m.machineId)) ms.set(m.machineId, m);
      vaultMachines = ms;
      const outcomes = await loadIndexes();
      // What the webidx refs showed of the key (vaultkey.js: 'rotated' on E_SYNC_KEY, checked on one that opens).
      if (outcomes.length && typeof keys.observe === 'function') {
        try { await keys.observe(body, { webidx: outcomes }); } catch (err) { console.warn('[srvcopy] keys.observe', err && err.message); }
      }
      lastOk = now();
      try { await retarget(); } catch (err) { console.warn('[srvcopy] edits of a rotated key', err && err.message); }
      // A tree whose ref moved is read again when it is next used.
      const moved = [];
      for (const [tag, t] of trees) { const ref = refIndex.get(tag); if (!ref || ref.ver !== t.ver) { trees.delete(tag); moved.push(tag); } }
      emit('vault', { gen: body.gen });
      for (const tag of moved) emit('tree', { tag, moved: true, gone: !refIndex.has(tag) });
      await settleAll({ cachedOnly: false });
      resumeOnce();
      return { changed: true };
    })();
    try { return await refreshing; } finally { refreshing = null; arm(); }
  }

  /* ------------------------------------------------------------ machines and projects */
  const machineName = (id) => {
    const i = idx.get(id);
    const n = i && i.body.machine && str(i.body.machine.name);
    if (n) return n;
    const fromApp = machines && typeof machines.name === 'function' ? safe(() => machines.name(id), '') : '';
    return str(fromApp) || 'your computer';
  };

  function listMachines() {
    const out = [];
    for (const m of vaultMachines.values()) {
      const i = idx.get(m.machineId);
      out.push({
        id: m.machineId,
        name: machineName(m.machineId),
        os: i && i.body.machine ? str(i.body.machine.os) : '',
        online: m.online === true,
        dev: str(m.dev),
        on: !!(i && i.body.on !== false),
      });
    }
    return out;
  }

  /** Every project of every computer with Server copy on (one entry per tree). */
  function entries() {
    const out = [];
    for (const [id, i] of idx) {
      if (i.body.on === false) continue;
      const projects = Array.isArray(i.body.projects) ? i.body.projects : [];
      for (const p of projects) {
        if (!p || !TAG_RE.test(str(p.tag))) continue;
        // 'error' is the last put that failed (or was put off, at quit): the tree put before it is
        // still there and readable (C3: `why` is only the reason). Hidden only with no tree at all.
        if (p.state === 'too-big' || (p.state === 'error' && !(int(p.ver) > 0 && refIndex.has(p.tag)))) continue;
        out.push({
          key: str(p.key), tag: p.tag, name: str(p.name), remote: str(p.remote), tags: Array.isArray(p.tags) ? p.tags.filter((x) => typeof x === 'string') : [],
          ws: str(p.ws), top: str(p.top), branch: str(p.branch), head: str(p.head), changed: int(p.changed), at: int(p.at), n: int(p.n),
          files: int(p.files), kept: int(p.kept), bytes: int(p.bytes), state: str(p.state) || 'ok', why: str(p.why),
          links: Array.isArray(p.links) ? p.links.filter((l) => l && typeof l === 'object').map((l) => ({ machine: str(l.machine), ws: str(l.ws) })) : [],
          machine: { id, name: machineName(id), os: i.body.machine ? str(i.body.machine.os) : '' },
          online: !!(vaultMachines.get(id) && vaultMachines.get(id).online === true),
          old: !!i.old,
        });
      }
    }
    return out;
  }
  const entryOf = (tag) => entries().find((e) => e.tag === tag) || null;

  function projects() {
    return groupProjects(entries()).map((g) => ({ ...g, pending: g.members.reduce((n, m) => n + pendingCount(m.tag), 0) }));
  }
  function findGroup(id) {
    return projects().find((g) => g.id === id || g.members.some((m) => m.tag === id)) || null;
  }

  /** The group's tree to open: the asked tag, else the one with pending edits, else the newest. */
  async function open(groupId, { tag = null } = {}) {
    if (!idx.size) await refresh();
    const g = findGroup(groupId);
    if (!g) throw srvError('E_GONE', 'This project is no longer in the server copy.');
    await loadEdits();
    let m = tag ? g.members.find((x) => x.tag === tag) : null;
    if (!m) m = g.members.find((x) => pendingCount(x.tag) > 0) || g.members[0];
    const t = await tree(m.tag);
    return { group: g, tag: m.tag, entry: m, tree: treeInfo(t) };
  }

  /* ------------------------------------------------------------ trees */
  function checkChunk(c) { return Number.isInteger(c) && c >= L.CHUNK_MIN && c <= L.CHUNK_MAX; }

  const plans = new Map(); // `${o}\n${size}\n${chunk}` → plan
  async function planOf(o, size, chunk) {
    const k = `${o}\n${size}\n${chunk}`;
    if (!plans.has(k)) {
      const p = key().then((kk) => fmt.planBlob(kk, o, size, chunk));
      plans.set(k, p);
      p.catch(() => plans.delete(k));
      if (plans.size > 4096) plans.delete(plans.keys().next().value);
    }
    return plans.get(k);
  }

  /* ---- objects: memory, IndexedDB `objs` (vaultdb.js keeps it below 64 MiB, least recently used first), then the relay */
  const memObjs = new Map(); // id → bytes (small)
  let memBytes = 0;
  async function objBytes(id) {
    if (memObjs.has(id)) { const b = memObjs.get(id); memObjs.delete(id); memObjs.set(id, b); return b; }
    const rec = await dbGet('objs', id);
    let bytes = rec && rec.bytes instanceof Uint8Array ? rec.bytes : null;
    if (bytes) {
      // Marked as used again at most every 10 min: each put rewrites the object, and vaultdb.js counts it again.
      if (now() - int(rec.used) > L.OBJ_TOUCH_MS) dbPut('objs', { id, bytes, size: bytes.length, used: now() });
    } else {
      const got = await net().obj(id);
      bytes = got instanceof Uint8Array ? got : got && got.bytes instanceof Uint8Array ? got.bytes : null;
      if (!bytes) throw srvError('E_NET', 'The server did not send a part of this file.');
      await dbPut('objs', { id, bytes, size: bytes.length, used: now() });
    }
    memObjs.set(id, bytes);
    memBytes += bytes.length;
    while (memBytes > 8 * 1048576 && memObjs.size > 1) {
      const [k, v] = memObjs.entries().next().value;
      memObjs.delete(k);
      memBytes -= v.length;
    }
    return bytes;
  }
  const getter = (plan) => (a) => objBytes(typeof a === 'string' ? a : plan.ids[a]);

  async function openJsonBlob(o, size, chunk, prefix) {
    const plan = await planOf(o, size, chunk);
    let bytes;
    try {
      bytes = await fmt.openBlob(await key(), plan, getter(plan), { sha256: o.slice(prefix.length) });
    } catch (err) { throw cryptoError(err); }
    try { return JSON.parse(utf8d.decode(bytes)); } catch { throw srvError('E_CRYPTO', 'The server sent a copy that cannot be read.'); }
  }

  /** A tree ref, read and checked → {tag, ver, root, head: Map, base: Map, chunk, hash, old, owner}. */
  async function tree(tag) {
    const t0 = trees.get(tag);
    const ref = refIndex.get(tag);
    if (t0 && ref && ref.ver === t0.ver) return t0;
    if (treeLoads.has(tag)) return treeLoads.get(tag);
    const p = loadTree(tag).finally(() => treeLoads.delete(tag));
    treeLoads.set(tag, p);
    return p;
  }
  async function loadTree(tag) {
    const e = entryOf(tag);
    const ref = refIndex.get(tag);
    if (!e || !ref) throw srvError('E_GONE', 'This project is no longer in the server copy.');
    const owner = vaultMachines.get(e.machine.id);
    if (!owner || !str(owner.dev) || ref.dev !== owner.dev) throw srvError('E_GONE', 'This copy was not written by your computer.');
    const root = await openRef(tag, ref.ver, owner.dev);
    if (root.kind !== 'tree' || root.v !== 1 || !root.machine || root.machine.id !== e.machine.id) throw srvError('E_CRYPTO', 'The server sent a copy that cannot be read.');
    const chunk = root.chunk;
    const hash = root.repo && root.repo.hash === 'sha256' ? 'sha256' : 'sha1';
    if (!checkChunk(chunk) || !root.base || !str(root.base.o).startsWith('manifest:')) throw srvError('E_CRYPTO', 'The server sent a copy that cannot be read.');
    const lower = await noteN(tag, int(root.n, 0), e.machine.id);
    const old = lower || int(root.n, 0) < e.n || !!e.old;
    const manifest = await openJsonBlob(root.base.o, int(root.base.size), chunk, 'manifest:');
    const head = new Map();
    for (const f of Array.isArray(manifest.files) ? manifest.files : []) {
      if (!Array.isArray(f) || !lightPath(f[0])) continue;
      head.set(f[0], { mode: str(f[1]), oid: str(f[2]), size: int(f[3]), flag: str(f[4]) });
    }
    let overlay = [];
    if (root.overlay && Array.isArray(root.overlay.files)) overlay = root.overlay.files;
    else if (root.overlay && str(root.overlay.o).startsWith('overlay:')) {
      const o = await openJsonBlob(root.overlay.o, int(root.overlay.size), chunk, 'overlay:');
      overlay = Array.isArray(o.files) ? o.files : [];
    }
    const base = new Map(head);
    for (const f of overlay) {
      if (!Array.isArray(f) || !lightPath(f[0])) continue;
      if (f[1] === 'delete') base.delete(f[0]);
      else if (f[1] === 'put') base.set(f[0], { mode: str(f[2]), oid: str(f[3]), size: int(f[4]), flag: str(f[5]) });
    }
    const t = { tag, ver: ref.ver, root, head, base, chunk, hash, old, owner: e.machine.id, entry: e, hashes: new Map(), view: null, eff: null };
    trees.set(tag, t);
    emit('tree', { tag });
    return t;
  }
  /** Paths the tree view can hold (the flag `name` ones may still fail valid_path). */
  function lightPath(p) {
    return typeof p === 'string' && !!p && !p.startsWith('/') && !p.includes('\0') && p.split('/').every((s) => s && s !== '.' && s !== '..');
  }

  function treeInfo(t) {
    const r = t.root;
    // "Older than expected" also when the webidx moved on (or went back) after the tree was read.
    const e = entryOf(t.tag);
    const old = !!t.old || (!!e && (int(r.n, 0) < e.n || e.old));
    return {
      tag: t.tag, top: str(r.repo && r.repo.top) || str(t.entry.top), name: str(r.repo && r.repo.name) || t.entry.name,
      branch: str(r.branch), head: str(r.head), changed: int(r.changed), at: int(r.at), machine: { id: t.owner, name: machineName(t.owner) },
      state: str(r.state) || 'ok', old, hash: t.hash, files: t.base.size,
    };
  }

  /* ------------------------------------------------------------ edits (IndexedDB `edits`) */
  let editsLoaded = null;
  const editsBy = new Map(); // tree tag → Map(path → record)
  async function loadEdits() {
    if (!editsLoaded) {
      editsLoaded = (async () => {
        for (const r of await dbAll('edits')) {
          if (!r || !TAG_RE.test(str(r.tree)) || typeof r.path !== 'string') continue;
          recsOf(r.tree).set(r.path, r);
        }
      })();
    }
    return editsLoaded;
  }
  function recsOf(tag) {
    if (!editsBy.has(tag)) editsBy.set(tag, new Map());
    return editsBy.get(tag);
  }
  const isPending = (r) => r && r.op !== 'dir' && (r.state === 'local' || r.state === 'sent');
  function pendingCount(tag) {
    const m = editsBy.get(tag);
    if (!m) return 0;
    let n = 0;
    for (const r of m.values()) if (isPending(r)) n++;
    return n;
  }
  // The user's own changes (save, delete, rename, new folder): kept in IndexedDB first, or the save
  // fails (an edit that lives only in memory would be lost with the tab).
  const storeError = () => srvError('E_STORE', 'This browser could not keep the change: its storage is full or blocked.');
  /**
   * A record also names its tree by machine and repo key (`owner`, `repoKey`): a key rotation puts
   * every tree under a new tag (C2), and retarget() moves the record there.
   */
  function stamp(r) {
    if (str(r.owner) && typeof r.repoKey === 'string') return r;
    const t = trees.get(r.tree);
    const e = t ? t.entry : entryOf(r.tree);
    return e ? { ...r, owner: e.machine.id, repoKey: str(e.key) } : r;
  }
  async function saveRec(rec) {
    const r = stamp(rec);
    try { await db.put('edits', r); } catch (err) { console.warn('[srvcopy] db.put edits', err && err.message); throw storeError(); }
    recsOf(r.tree).set(r.path, r);
  }
  async function dropRec(tag, path) {
    try { await db.del('edits', [tag, path]); } catch (err) { console.warn('[srvcopy] db.del edits', err && err.message); throw storeError(); }
    recsOf(tag).delete(path);
  }
  // Their progress (sent, done, the reason it waits): best effort, a lost write is found again.
  async function saveState(rec) {
    const r = stamp(rec);
    recsOf(r.tree).set(r.path, r);
    await dbPut('edits', r);
  }
  async function dropState(tag, path) {
    recsOf(tag).delete(path);
    await dbDel('edits', [tag, path]);
  }
  /** What was sent of a record, carried to the record that replaces it. */
  const sentOf = (prev) => (prev
    ? { sentSeq: int(prev.sentSeq), sentOid: prev.sentOid ?? null, sentSize: prev.sentSize ?? null, sentOp: prev.sentOp ?? null, sentFrom: int(prev.sentFrom) }
    : { sentSeq: 0, sentOid: null, sentSize: null, sentOp: null, sentFrom: 0 });
  /** The text of an applied edit with blob `oid` that this browser still holds, or null. */
  function doneBytes(tag, oid) {
    for (const x of recsOf(tag).values()) if (x.state === 'done' && x.oid === oid && x.bytes instanceof Uint8Array) return x.bytes;
    return null;
  }
  /** A record that still counts as an edit here (a done one is the computers' now). */
  function liveRec(tag, rel) {
    const r = recsOf(tag).get(rel);
    return r && r.state !== 'done' ? r : null;
  }
  function changed(tag, extra) {
    const t = trees.get(tag);
    if (t) { t.view = null; t.eff = null; }
    if (channel) safe(() => channel.postMessage({ t: 'edits', tree: tag }));
    emit('edits', { tag, ...(extra || {}) });
  }
  let onMsg = null;
  if (channel) {
    onMsg = async (ev) => {
      const d = ev && ev.data;
      if (disposed || !d || d.t !== 'edits' || !TAG_RE.test(str(d.tree))) return;
      const m = recsOf(d.tree);
      m.clear();
      for (const r of await dbAll('edits')) if (r && r.tree === d.tree) m.set(r.path, r);
      const t = trees.get(d.tree);
      if (t) { t.view = null; t.eff = null; }
      emit('edits', { tag: d.tree, from: 'tab' });
    };
    if (typeof channel.addEventListener === 'function') channel.addEventListener('message', onMsg);
    else channel.onmessage = onMsg;
  }

  /**
   * The files as the computers have them: the tree (manifest + overlay), plus this browser's edits
   * that a computer applied after that tree was written (its ack is newer than the tree's `at`; the
   * computer puts the tree again within seconds). Without it a saved file would show its old text
   * until then. "copy": theirs stays, ours is in the copy file; "kept": the file stays.
   */
  function baseOf(t) {
    if (t.eff) return t.eff;
    const m = new Map(t.base);
    const at = int(t.root && t.root.at);
    const done = [...recsOf(t.tag).values()].filter((r) => r.state === 'done' && int(r.ackAt) > at && r.op !== 'dir');
    for (const r of done) {
      if (r.how === 'kept') continue;
      if (r.how === 'copy') {
        if (r.op !== 'delete' && lightPath(r.copy) && !m.has(r.copy)) m.set(r.copy, { mode: r.mode, oid: r.oid, size: r.size, flag: 'k', layer: 'done' });
        continue;
      }
      if (r.op === 'rename' && r.orig) m.delete(r.orig);
      if (r.op === 'delete') m.delete(r.path);
      else m.set(r.path, { mode: r.mode, oid: r.oid, size: r.size, flag: 'k', layer: 'done' });
    }
    t.eff = m;
    return m;
  }

  /** The working view: base (manifest + overlay, baseOf) + this browser's pending edits. */
  function view(t) {
    if (t.view) return t.view;
    const files = new Map(baseOf(t));
    const recs = [...recsOf(t.tag).values()].filter((r) => r.state !== 'done');
    const edited = new Set();
    for (const r of recs) if (r.op === 'rename') { files.delete(r.orig); edited.add(r.orig); }
    for (const r of recs) if (r.op === 'delete') { files.delete(r.path); edited.add(r.path); }
    for (const r of recs) {
      if (r.op !== 'put' && r.op !== 'rename') continue;
      files.set(r.path, { mode: r.mode, oid: r.oid, size: r.size, flag: 'k', layer: 'edit' });
      edited.add(r.path);
    }
    const dirs = new Map([['', new Map()]]);
    const lower = new Map();
    const addDir = (d) => {
      if (dirs.has(d)) return;
      const i = d.lastIndexOf('/');
      const parent = i < 0 ? '' : d.slice(0, i);
      addDir(parent);
      dirs.get(parent).set(d.slice(i + 1), 'dir');
      dirs.set(d, new Map());
      lower.set(d.toLowerCase(), d);
    };
    for (const p of files.keys()) {
      const i = p.lastIndexOf('/');
      const parent = i < 0 ? '' : p.slice(0, i);
      if (files.has(parent)) continue; // a file where a folder should be: not shown
      addDir(parent);
      dirs.get(parent).set(p.slice(i + 1), 'file');
      lower.set(p.toLowerCase(), p);
    }
    for (const r of recs) if (r.op === 'dir' && !files.has(r.path)) addDir(r.path);
    t.view = { files, dirs, edited, lower };
    return t.view;
  }

  async function ready(tag) {
    await loadEdits();
    return tree(tag);
  }

  /** Content of a blob of tree `t` (checked with blobOid). */
  async function blobOf(t, oid, size) {
    const plan = await planOf(oid, size, t.chunk);
    try {
      return await fmt.openBlob(await key(), plan, getter(plan), { oid, hash: t.hash });
    } catch (err) { throw cryptoError(err); }
  }

  /** Content of a blob of tree `t` when this browser holds every part of it (memory or IndexedDB), else null: nothing is fetched. */
  async function heldBlob(t, oid, size) {
    const plan = await planOf(oid, size, t.chunk);
    const get = async (a) => {
      const id = typeof a === 'string' ? a : plan.ids[a];
      if (memObjs.has(id)) return memObjs.get(id);
      const rec = await dbGet('objs', id);
      if (rec && rec.bytes instanceof Uint8Array) return rec.bytes;
      throw srvError('E_NET', 'This part of the file is not in this browser.');
    };
    try { return await fmt.openBlob(await key(), plan, get, { oid, hash: t.hash }); } catch { return null; }
  }

  const notFound = (rel) => srvError('E_NOTFOUND', `${rel || 'The folder'} was not found in the server copy`);

  async function read(tag, rel) {
    const t = await ready(tag);
    const v = view(t);
    const f = v.files.get(rel);
    if (!f) {
      if (v.dirs.has(rel)) throw srvError('E_ISDIR', `${rel} is a directory`);
      throw notFound(rel);
    }
    if (f.flag !== 'k') throw srvError('E_NOTTEXT', srvFlagText(f.flag), { flag: f.flag });
    const r = recsOf(tag).get(rel);
    if (f.layer === 'edit' && r && r.bytes instanceof Uint8Array) return { bytes: r.bytes, oid: f.oid, size: f.size, mode: f.mode, layer: 'edit' };
    if (f.layer === 'done') {
      // An applied edit the tree does not show yet: this browser still has its text.
      const d = doneBytes(tag, f.oid);
      if (d) return { bytes: d, oid: f.oid, size: f.size, mode: f.mode, layer: 'tree' };
    }
    const bytes = await blobOf(t, f.oid, f.size);
    return { bytes, oid: f.oid, size: f.size, mode: f.mode, layer: f.layer === 'edit' ? 'edit' : 'tree' };
  }

  /** The HEAD version (manifest) of a path, or null when HEAD has no such file. */
  async function readHead(tag, rel) {
    const t = await ready(tag);
    const f = t.head.get(rel);
    if (!f) return null;
    if (f.flag !== 'k') throw srvError('E_NOTTEXT', srvFlagText(f.flag), { flag: f.flag });
    const bytes = await blobOf(t, f.oid, f.size);
    return { bytes, oid: f.oid, size: f.size, mode: f.mode, layer: 'tree' };
  }

  function checkRoom(tag, path) {
    const r = recsOf(tag).get(path);
    if (r && isPending(r)) return;
    if (pendingCount(tag) >= L.MAX_FILES) throw srvError('E_TOOMANY', SRV_TOOMANY_TEXT);
  }
  function checkNewName(v, rel) {
    if (!validPath(rel)) throw srvError('E_BADPATH', `${rel} cannot be used in the server copy`);
    const low = v.lower.get(rel.toLowerCase());
    if (low !== undefined && low !== rel) throw srvError('E_EXISTS', SRV_CASE_TEXT);
    const segs = rel.split('/');
    for (let i = 1; i < segs.length; i++) {
      const d = segs.slice(0, i).join('/');
      if (v.files.has(d)) throw srvError('E_NOTDIR', `${d} is not a folder`);
      // A new folder on the way that differs only in case from one that is there ('Src/x' next to 'src/').
      const ld = v.lower.get(d.toLowerCase());
      if (ld !== undefined && ld !== d) throw srvError('E_EXISTS', SRV_CASE_TEXT);
    }
  }
  const placeholder = (f) => srvError('E_NOTTEXT', srvFlagText(f.flag), { flag: f.flag });

  /** Save `bytes` at `rel`. `expectOid`: the oid it must have now (null: must not exist). */
  async function editPut(tag, rel, bytes, { expectOid } = {}) {
    if (!(bytes instanceof Uint8Array)) throw srvError('E_BADPARAM', 'content');
    if (bytes.length > L.MAX_TEXT) throw srvError('E_TOOBIG', SRV_TOOBIG_TEXT);
    const t = await ready(tag);
    const v = view(t);
    const cur = v.files.get(rel) || null;
    if (expectOid !== undefined && (cur ? cur.oid : null) !== (expectOid || null)) {
      throw srvError('E_CONFLICT', `${rel} was changed since it was read`, { oid: cur ? cur.oid : null, exists: !!cur });
    }
    if (cur && cur.flag !== 'k') throw placeholder(cur);
    if (!cur) {
      if (v.dirs.has(rel)) throw srvError('E_ISDIR', `${rel} is a directory`);
      checkNewName(v, rel);
    }
    const oid = await fmt.blobOid(bytes, t.hash);
    const prev = liveRec(tag, rel);
    const baseF = baseOf(t).get(rel) || null;
    // The same text again: nothing changes (a sent one stays sent; its ack still counts).
    if (prev && prev.op !== 'delete' && prev.op !== 'dir' && prev.oid === oid) return { oid, size: bytes.length };
    if (prev && prev.op === 'rename') {
      checkRoom(tag, rel);
      await saveRec({ ...prev, oid, size: bytes.length, bytes, at: now(), state: 'local' });
    } else {
      const base = prev && prev.base !== undefined ? prev.base : baseF ? { oid: baseF.oid, size: baseF.size } : null;
      if (base && base.oid === oid && prev && !prev.sentSeq) {
        await dropRec(tag, rel); // back to the tree's text, never sent: nothing to send
      } else if (base && base.oid === oid && !prev) {
        return { oid, size: bytes.length }; // unchanged
      } else {
        checkRoom(tag, rel);
        const mode = (cur && MODES.has(cur.mode) && cur.mode) || (baseF && MODES.has(baseF.mode) && baseF.mode) || '100644';
        await saveRec({
          tree: tag, path: rel, op: 'put', bytes, oid, size: bytes.length, mode, base,
          at: now(), state: 'local', ...sentOf(prev),
        });
      }
    }
    changed(tag);
    schedule(tag);
    return { oid, size: bytes.length };
  }

  /** Delete a file (or, with `recursive`, a folder and every file in it). */
  async function editDel(tag, rel, { recursive = false } = {}) {
    const t = await ready(tag);
    const v = view(t);
    const f = v.files.get(rel);
    if (!f) {
      if (!v.dirs.has(rel) || rel === '') throw notFound(rel);
      const under = [...v.files.keys()].filter((p) => p.startsWith(`${rel}/`));
      const localDirs = [...recsOf(tag).values()].filter((r) => r.op === 'dir' && (r.path === rel || r.path.startsWith(`${rel}/`)));
      if (under.length && !recursive) throw srvError('E_NOTEMPTY', `${rel} is not empty`);
      for (const p of under) { const pf = v.files.get(p); if (pf.flag !== 'k') throw placeholder(pf); }
      const newRecs = under.filter((p) => !isPending(liveRec(tag, p))).length;
      if (pendingCount(tag) + newRecs > L.MAX_FILES) throw srvError('E_TOOMANY', SRV_TOOMANY_TEXT);
      for (const p of under) await delOne(t, p);
      for (const r of localDirs) await dropRec(tag, r.path);
      changed(tag);
      schedule(tag);
      return;
    }
    if (f.flag !== 'k') throw placeholder(f);
    checkRoom(tag, rel);
    await delOne(t, rel);
    changed(tag);
    schedule(tag);
  }
  async function delOne(t, rel) {
    const tag = t.tag;
    const prev = liveRec(tag, rel);
    const baseF = baseOf(t).get(rel) || null;
    if (prev && prev.op === 'rename') {
      // A renamed file deleted: the old name goes (and the new one too, if the rename was sent).
      // A file made again at the old name since then stays as it is.
      const o = baseOf(t).get(prev.orig);
      if (o && !liveRec(tag, prev.orig)) await saveRec({ tree: tag, path: prev.orig, op: 'delete', base: { oid: o.oid, size: o.size }, at: now(), state: 'local', sentSeq: 0 });
      if (prev.sentSeq && prev.sentOid) await saveRec({ tree: tag, path: rel, op: 'delete', base: { oid: prev.sentOid, size: prev.sentSize }, at: now(), state: 'local', sentSeq: 0 });
      else await dropRec(tag, rel);
      return;
    }
    if (!baseF) {
      // A file made here: never sent → forget it; sent → delete what the computer may have now.
      if (prev && prev.sentSeq && prev.sentOid) {
        await saveRec({ tree: tag, path: rel, op: 'delete', base: { oid: prev.sentOid, size: prev.sentSize }, at: now(), state: 'local', sentSeq: 0 });
      } else if (prev && prev.base) {
        await saveRec({ tree: tag, path: rel, op: 'delete', base: prev.base, at: now(), state: 'local', sentSeq: 0 });
      } else await dropRec(tag, rel);
      return;
    }
    const base = prev && prev.base ? prev.base : { oid: baseF.oid, size: baseF.size };
    await saveRec({ tree: tag, path: rel, op: 'delete', base, at: now(), state: 'local', ...sentOf(prev) });
  }

  /** Rename a file or a folder (every file in it). */
  async function editRename(tag, from, to) {
    const t = await ready(tag);
    const v = view(t);
    if (from === to) return;
    if (!validPath(to)) throw srvError('E_BADPATH', `${to} cannot be used in the server copy`);
    if (from.toLowerCase() === to.toLowerCase()) throw srvError('E_EXISTS', SRV_CASE_TEXT);
    if (v.files.has(to) || v.dirs.has(to)) throw srvError('E_EXISTS', `${to} already exists`);
    checkNewName(v, to);
    if (to.startsWith(`${from}/`)) throw srvError('E_BADPATH', 'A folder cannot be moved into itself');
    const f = v.files.get(from);
    let pairs;
    if (f) pairs = [[from, to]];
    else if (v.dirs.has(from) && from !== '') {
      pairs = [...v.files.keys()].filter((p) => p.startsWith(`${from}/`)).map((p) => [p, `${to}${p.slice(from.length)}`]);
    } else throw notFound(from);
    for (const [p] of pairs) { const pf = v.files.get(p); if (pf.flag !== 'k') throw placeholder(pf); }
    for (const [, q] of pairs) if (!validPath(q)) throw srvError('E_BADPATH', `${q} cannot be used in the server copy`);
    const fresh = pairs.filter(([p]) => !isPending(liveRec(tag, p))).length;
    if (pendingCount(tag) + fresh > L.MAX_FILES) throw srvError('E_TOOMANY', SRV_TOOMANY_TEXT);
    // One file: its text is fetched if needed (at most 1 MiB). A folder: only the texts this browser holds.
    const fetchText = pairs.length === 1;
    for (const [p, q] of pairs) await renameOne(t, v, p, q, fetchText);
    // Local empty folders move along.
    for (const r of [...recsOf(tag).values()]) {
      if (r.op !== 'dir') continue;
      if (r.path === from || r.path.startsWith(`${from}/`)) { await dropRec(tag, r.path); await saveRec({ ...r, path: `${to}${r.path.slice(from.length)}` }); }
    }
    if (!f && !pairs.length) await saveRec({ tree: tag, path: to, op: 'dir', at: now(), state: 'local' });
    changed(tag);
    schedule(tag);
  }
  async function renameOne(t, v, from, to, fetchText = true) {
    const tag = t.tag;
    const f = v.files.get(from);
    const prev = liveRec(tag, from);
    const eff = baseOf(t);
    const baseF = eff.get(from) || null;
    let bytes = prev && prev.bytes instanceof Uint8Array ? prev.bytes : f.layer === 'done' ? doneBytes(tag, f.oid) : null;
    // The text goes with the rename, as with a put: the relay may drop the tree's objects of the file before
    // the rename is sent (10 newer trees), and then only this browser can send them again. A folder of up to
    // 128 files is not downloaded for that: only the texts held here go with it.
    if (!bytes && f.flag === 'k' && int(f.size) <= L.MAX_TEXT) {
      bytes = fetchText ? await blobOf(t, f.oid, f.size).catch(() => null) : await heldBlob(t, f.oid, f.size);
    }
    // The new name is kept first, then the old one goes: a failed write never loses the text.
    if (prev && prev.op === 'rename' && !prev.sentSeq) {
      // Renamed again before it was sent: one rename from the first name (or none, back to it).
      const o = eff.get(prev.orig);
      if (to === prev.orig && o && o.oid === prev.oid) { await dropRec(tag, from); return; }
      if (to === prev.orig) {
        await saveRec({ tree: tag, path: to, op: 'put', bytes, oid: prev.oid, size: prev.size, mode: prev.mode, base: prev.base, at: now(), state: 'local', sentSeq: 0 });
      } else await saveRec({ ...prev, path: to, at: now() });
      await dropRec(tag, from);
      return;
    }
    if (baseF && !(prev && prev.op === 'rename')) {
      // A file of the tree (maybe changed here): one rename entry.
      const base = prev && prev.base ? prev.base : { oid: baseF.oid, size: baseF.size };
      await saveRec({
        tree: tag, path: to, op: 'rename', orig: from, bytes, oid: f.oid, size: f.size, mode: MODES.has(f.mode) ? f.mode : '100644',
        base, at: now(), state: 'local', sentSeq: 0,
      });
      await dropRec(tag, from);
      return;
    }
    // A file made here (or a rename that was sent): delete what was sent, put the new name.
    let content = bytes;
    if (!content) content = await blobOf(t, f.oid, f.size);
    await saveRec({ tree: tag, path: to, op: 'put', bytes: content, oid: f.oid, size: f.size, mode: MODES.has(f.mode) ? f.mode : '100644', base: null, at: now(), state: 'local', sentSeq: 0 });
    if (prev && prev.sentSeq && prev.sentOid) await saveRec({ tree: tag, path: from, op: 'delete', base: { oid: prev.sentOid, size: prev.sentSize }, at: now(), state: 'local', sentSeq: 0 });
    else await dropRec(tag, from);
    if (prev && prev.op === 'rename') {
      // A file made again at the first name since then stays as it is.
      const o = eff.get(prev.orig);
      if (o && !liveRec(tag, prev.orig)) await saveRec({ tree: tag, path: prev.orig, op: 'delete', base: { oid: o.oid, size: o.size }, at: now(), state: 'local', sentSeq: 0 });
    }
  }

  /** An empty folder: kept in this browser only (never sent). */
  async function editMkdir(tag, rel) {
    const t = await ready(tag);
    const v = view(t);
    if (v.files.has(rel)) throw srvError('E_EXISTS', `${rel} already exists`);
    if (v.dirs.has(rel)) return;
    checkNewName(v, rel);
    await saveRec({ tree: tag, path: rel, op: 'dir', at: now(), state: 'local' });
    changed(tag);
  }

  async function editList(tag) {
    await loadEdits();
    return [...recsOf(tag).values()].map((r) => ({
      path: r.path, op: r.op, orig: r.orig, oid: r.oid ?? null, size: r.size ?? null, state: r.state, how: r.how, copy: r.copy, why: r.why, by: r.by, at: r.at,
    }));
  }

  /* ------------------------------------------------------------ upload */
  const ups = new Map(); // tree tag → {cancel, due, soon, flushing, inflight, again, lastPut, state, error, goneAt}
  const upOf = (tag) => { if (!ups.has(tag)) ups.set(tag, { cancel: null, due: 0, soon: false, flushing: 0, inflight: null, again: false, lastPut: 0, state: null, error: '', goneAt: 0 }); return ups.get(tag); };
  const vers = new Map(); // webedits tag → last ver

  function schedule(tag, ms = L.DEBOUNCE_MS) {
    if (disposed) return;
    const u = upOf(tag);
    if (u.cancel) u.cancel();
    const wait = Math.max(ms, u.lastPut + L.SPACING_MS - now());
    u.due = now() + wait;
    // soon: the send of a save (2 s, at least 10 s after the last PUT), not a retry after a failure.
    u.soon = ms <= L.SPACING_MS;
    u.cancel = setTimer(() => { u.cancel = null; u.due = 0; upload(tag).catch(() => {}); }, wait);
  }

  /** A save waits for its send, or is on its way: closing the page now would leave it in this browser only. */
  function unsent() {
    for (const [tag, u] of ups) {
      if (!(u.inflight || u.flushing > 0 || (u.cancel && u.soon))) continue;
      // Records stay 'local' until their PUT succeeds. A send with nothing to send (a save back to the
      // tree's text, a new file deleted before it went) is not a reason to ask.
      const m = editsBy.get(tag);
      if (m && [...m.values()].some((r) => isPending(r) && r.state === 'local')) return true;
    }
    return false;
  }

  /** The page is hidden (another tab, closed, the screen locked): a save that waits goes now, 10 s after the last PUT at the earliest. */
  function hurry() {
    for (const [tag, u] of [...ups]) if (u.cancel && u.soon && !u.inflight) schedule(tag, 0);
  }

  function upload(tag) {
    const u = upOf(tag);
    if (u.inflight) { u.again = true; return u.inflight; }
    u.inflight = (async () => {
      // Anything that throws on the way (a plan, the key, the store) ends in a state and a retry.
      try { await doUpload(tag, u); } catch (err) { failed(tag, u, err); } finally { u.inflight = null; }
      if (u.again) { u.again = false; schedule(tag); }
      arm();
    })();
    return u.inflight;
  }

  const verOf = (wtag) => (vers.has(wtag) ? vers.get(wtag) : refIndex.has(wtag) ? int(refIndex.get(wtag).ver) : 0);

  /**
   * One FileEntry of a webedits body (C5). `noBase`: object ids the relay said it no longer has; a
   * base made of one of them goes without `objs` (syncfmt BaseRef objs: None, "not uploaded"), and the
   * owner reads it from its own git (or makes a copy).
   */
  async function entryFor(t, r, noBase = null, noContent = null) {
    const chunk = t.chunk;
    const ids = [];
    let content = null;
    let basePart;
    if (r.base) {
      const bp = await planOf(r.base.oid, r.base.size, chunk);
      if (noBase && bp.ids.some((id) => noBase.has(id))) basePart = { oid: r.base.oid, size: r.base.size };
      else {
        basePart = { oid: r.base.oid, size: r.base.size, objs: bp.ids };
        ids.push(...bp.ids);
      }
    }
    if (r.op === 'delete') {
      if (!basePart) return null;
      return { e: { path: r.path, op: 'delete', chunk, base: basePart }, ids, content };
    }
    if (!OID_RE.test(str(r.oid)) || int(r.size, -1) < 0 || r.size > L.MAX_SIZE) return null;
    const plan = await planOf(r.oid, r.size, chunk);
    // Content the relay no longer has and this browser has no text of: that edit waits here, the others go.
    if (!(r.bytes instanceof Uint8Array) && noContent && plan.ids.some((id) => noContent.has(id))) return null;
    ids.push(...plan.ids);
    if (r.bytes instanceof Uint8Array) content = { plan, bytes: r.bytes };
    const e = { path: r.path, op: r.op === 'rename' ? 'rename' : 'put' };
    if (r.op === 'rename') e.orig = r.orig;
    Object.assign(e, { mode: MODES.has(r.mode) ? r.mode : '100644', oid: r.oid, size: r.size, chunk, objs: plan.ids });
    if (basePart) e.base = basePart;
    if (r.op === 'rename' && !basePart) return null;
    return { e, ids, content };
  }

  /** The sealed body, or null when it is over the relay's 64 KiB (syncfmt-web's sealVault refuses it with E_TOOBIG). */
  async function sealBody(k, wtag, body) {
    try {
      const out = await fmt.sealVault(k, wtag, utf8.encode(JSON.stringify(body)));
      return out && out.length <= L.MAX_BODY ? out : null;
    } catch (err) {
      if (err && err.code === 'E_TOOBIG') return null;
      throw err;
    }
  }

  async function putMissing(contents, missing) {
    const want = new Set(missing);
    for (const c of contents) {
      const { plan, bytes } = c;
      for (let i = 0; i < plan.ids.length; i++) {
        const id = plan.ids[i];
        if (!want.has(id)) continue;
        const raw = bytes.subarray(i * plan.chunk, Math.min(bytes.length, (i + 1) * plan.chunk));
        const sealed = await fmt.sealChunk(await key(), plan, i, raw);
        await net().putObj(id, sealed);
        want.delete(id);
      }
    }
    return [...want];
  }

  async function haveMissing(ids) {
    const out = [];
    for (let i = 0; i < ids.length; i += L.HAVE_MAX) {
      const r = await net().have(ids.slice(i, i + L.HAVE_MAX));
      const miss = Array.isArray(r) ? r : r && Array.isArray(r.missing) ? r.missing : [];
      out.push(...miss);
    }
    return out;
  }

  async function doUpload(tag, u) {
    await loadEdits();
    const all = [...recsOf(tag).values()].filter(isPending).sort((a, b) => int(a.at) - int(b.at));
    if (!all.some((r) => r.state === 'local')) { if (!all.length) u.state = null; return; }
    const wait = u.lastPut + L.SPACING_MS - now();
    if (wait > 0) { schedule(tag, wait); return; }
    u.state = 'uploading';
    u.error = '';
    emit('edits', { tag });
    let t;
    let k;
    let wtag;
    try {
      t = await tree(tag);
      k = await key();
      wtag = await editsTag(tag);
    } catch (err) {
      return failed(tag, u, err);
    }
    const c = await cred();
    const me = await webId();
    let retriedMissing = false;
    let retriedStale = false;
    const noBase = new Set();
    const noContent = new Set();
    for (let attempt = 0; attempt < 4; attempt++) {
      const recs = [...recsOf(tag).values()].filter(isPending).sort((a, b) => int(a.at) - int(b.at));
      if (!recs.length) { u.state = null; emit('edits', { tag }); return; }
      const files = [];
      const used = [];
      const idSet = new Set();
      const contents = [];
      for (const r of recs) {
        if (files.length >= L.MAX_FILES) break;
        const x = await entryFor(t, r, noBase, noContent);
        if (!x) continue;
        const more = x.ids.filter((id) => !idSet.has(id));
        if (idSet.size + more.length > L.MAX_IDS) continue;
        for (const id of more) idSet.add(id);
        files.push(x.e);
        used.push(r);
        if (x.content) contents.push(x.content);
      }
      if (!files.length) { u.state = 'error'; u.error = 'These changes cannot be sent.'; emit('edits', { tag }); return; }
      const lastSeq = await dbGet('meta', `seq\n${wtag}`);
      const seq = Math.max(int(lastSeq && lastSeq.v) + 1, now());
      const root = t.root;
      const e = t.entry;
      const body = {
        v: 1, kind: 'webedits', seq, at: now(),
        stream: { machine: me, name: str(c && c.name) || 'Browser', wt: tag.slice(0, 16), branch: str(root.branch), head: str(root.head) },
        repo: { hash: t.hash },
        target: { tree: tag, machine: t.owner, ws: e.ws, tags: e.tags, key: e.key, n: int(root.n) },
        files,
      };
      let sealed = await sealBody(k, wtag, body);
      while (!sealed && files.length > 1) {
        const drop = Math.max(1, Math.floor(files.length / 4));
        files.splice(files.length - drop, drop);
        used.splice(used.length - drop, drop);
        sealed = await sealBody(k, wtag, body);
      }
      if (!sealed) { u.state = 'error'; u.error = 'These changes are too large to send.'; emit('edits', { tag }); return; }
      const sentIds = new Set();
      for (const f of files) { for (const id of f.objs || []) sentIds.add(id); for (const id of (f.base && f.base.objs) || []) sentIds.add(id); }
      const usedContents = contents.filter((x) => used.some((r) => r.bytes === x.bytes));
      const contentIds = [...new Set(usedContents.flatMap((x) => x.plan.ids))];
      try {
        if (contentIds.length) {
          const missing = await haveMissing(contentIds);
          if (missing.length) await putMissing(usedContents, missing);
        }
        const res = await net().putRef(wtag, { expect: verOf(wtag), body: fmt.b64urlEncode(sealed), objs: [...sentIds] });
        vers.set(wtag, int(res && res.ver, verOf(wtag) + 1));
      } catch (err) {
        const code = err && err.code;
        if (code === 'E_STALE' && !retriedStale) {
          retriedStale = true;
          const v = int(err.data && err.data.ver, 0);
          vers.set(wtag, v);
          if (v === 0) {
            // The computer deleted the ref (it applied what it took): read the acks first.
            try { await refresh({ force: true }); } catch { /* the acks may still be cached */ }
            await settle(tag, { cachedOnly: true });
            vers.set(wtag, 0);
          }
          continue;
        }
        if (code === 'E_MISSING' && !retriedMissing) {
          retriedMissing = true;
          const miss = Array.isArray(err.data && err.data.missing) ? err.data.missing : [];
          const ours = new Set(contentIds);
          // An edit sent without its text (a rename kept from before, or one back to its first name) has
          // the tree's objects as content: when the relay lost them, the text comes from this browser's
          // cache and goes up with the next body; without it that edit waits here (noContent).
          const gone = new Set(miss);
          const back = new Set();
          for (const r of used) {
            if (r.op === 'delete' || r.bytes instanceof Uint8Array) continue;
            const plan = await planOf(r.oid, r.size, t.chunk);
            if (!plan.ids.some((id) => gone.has(id))) continue;
            const bytes = await blobOf(t, r.oid, r.size).catch(() => null);
            if (bytes) await saveState({ ...r, bytes });
            const into = bytes ? back : noContent;
            for (const id of plan.ids) into.add(id);
          }
          // Only content can be uploaded from here. A base the relay no longer has (the owner's
          // sweep or a newer tree removed it) goes without its objects in the next body.
          for (const id of miss) if (!ours.has(id) && !back.has(id)) noBase.add(id);
          try { await putMissing(usedContents, miss.filter((id) => ours.has(id))); } catch (e2) { return failed(tag, u, e2); }
          continue;
        }
        return failed(tag, u, err);
      }
      await dbPut('meta', { k: `seq\n${wtag}`, v: seq });
      u.lastPut = now();
      u.state = null;
      u.error = '';
      u.goneAt = 0;
      for (const r of used) {
        const cur = recsOf(tag).get(r.path);
        if (cur !== r) continue; // changed while sending: sent again later
        const sentOid = r.op === 'delete' ? null : r.oid;
        // sentFrom: the first body with this text (an ack of an older body is of an older change).
        const same = r.state === 'sent' || (r.sentOp === r.op && r.sentOid === sentOid);
        await saveState({
          ...r, state: 'sent', sentSeq: seq, sentOp: r.op, sentOid, sentSize: r.op === 'delete' ? null : r.size,
          sentFrom: same && int(r.sentFrom) ? r.sentFrom : seq, sentEpoch: epoch,
        });
      }
      emit('edits', { tag });
      // A path changed while it was sent goes again. What did not fit (128 files, 256 ids, 64 KiB)
      // waits until an ack makes room (settle) or the next save: never the same body every 10 s.
      const usedPaths = new Set(used.map((r) => r.path));
      if ([...recsOf(tag).values()].some((r) => isPending(r) && r.state === 'local' && usedPaths.has(r.path))) schedule(tag);
      return;
    }
    u.state = 'local';
    emit('edits', { tag });
  }

  function failed(tag, u, err) {
    const code = err && err.code;
    // vaultnet.js: Retry-After (ms) of a 429 / 503 is in data.retryAfter.
    const after = int(err && err.data && err.data.retryAfter, 0);
    if (code === 'E_FULL') { u.state = 'full'; schedule(tag, Math.max(after, L.FULL_RETRY_MS)); }
    // 64 refs of this browser on the relay (relay 1.4): kept here until the computers take some.
    else if (code === 'E_TOOMANY' && err.data && err.data.web === true) { u.state = 'local'; schedule(tag, Math.max(after, L.FULL_RETRY_MS)); }
    // 403 {web}: this browser was set up again, and the edit ref of this tree is still the one its
    // earlier device made (a browser changes only refs it made). It goes once a computer applies and
    // frees it: kept here until then, tried again in 5 min, or at once when settle() sees it gone.
    else if (code === 'E_FORBIDDEN' && err.data && err.data.web === true) { u.state = 'held'; schedule(tag, Math.max(after, L.FULL_RETRY_MS)); }
    else if (code === 'E_RATE' || code === 'E_BUSY') { u.state = 'local'; schedule(tag, Math.max(after, L.RATE_RETRY_MS)); }
    else if (code === 'E_NET') { u.state = 'local'; schedule(tag, Math.max(after, L.NET_RETRY_MS)); }
    else if (code === 'E_AUTH') { u.state = 'error'; u.error = err.message; emit('auth', { state: 'revoked' }); }
    else { u.state = 'error'; u.error = err && err.message ? err.message : String(err); }
    emit('edits', { tag });
  }

  async function flush(tag, { timeoutMs = 5000 } = {}) {
    await loadEdits();
    const u = upOf(tag);
    // While it waits out the 10 s gap no send timer is set: unsent() still counts these changes.
    u.flushing += 1;
    try {
      const deadline = now() + timeoutMs;
      if (u.cancel) { u.cancel(); u.cancel = null; u.due = 0; }
      const wait = u.lastPut + L.SPACING_MS - now();
      const hasLocal = () => [...recsOf(tag).values()].some((r) => isPending(r) && r.state === 'local');
      if (hasLocal() && wait <= timeoutMs) {
        if (wait > 0) await new Promise((res) => { setTimer(res, wait); });
        const run = upload(tag);
        const left = Math.max(0, deadline - now());
        await Promise.race([run.catch(() => {}), new Promise((res) => { setTimer(res, left); })]);
      } else if (hasLocal()) schedule(tag, wait);
      return status(tag);
    } finally {
      u.flushing -= 1;
    }
  }

  /* ------------------------------------------------------------ acks */
  /**
   * webidx acks of this browser's webedits tag → Map(path → [{how, oid, copy, why, machine, seq, at}])
   * (every computer's, every seq: the one that fits a record is chosen in settle()).
   */
  function acksFor(wtag) {
    const out = new Map();
    for (const [id, i] of idx) {
      for (const a of Array.isArray(i.body.acks) ? i.body.acks : []) {
        if (!a || a.tag !== wtag) continue;
        for (const f of Array.isArray(a.files) ? a.files : []) {
          if (!f || typeof f.path !== 'string') continue;
          if (!out.has(f.path)) out.set(f.path, []);
          out.get(f.path).push({
            how: str(f.how), oid: typeof f.oid === 'string' && f.oid ? f.oid : null, copy: str(f.copy), why: str(f.why), machine: id, seq: int(a.seq), at: int(a.at),
          });
        }
      }
    }
    return out;
  }
  const newestFirst = (x, y) => y.seq - x.seq;

  async function settleAll({ cachedOnly }) {
    await loadEdits();
    for (const tag of [...editsBy.keys()]) {
      try { await settle(tag, { cachedOnly }); } catch (err) { console.warn('[srvcopy] settle', err && err.message); }
    }
  }

  async function settle(tag, { cachedOnly = false } = {}) {
    const recs = recsOf(tag);
    const sent = [...recs.values()].filter((r) => isPending(r) && int(r.sentSeq) > 0);
    const done = [];
    let wtag = null;
    if (sent.length) {
      try { wtag = await editsTag(tag); } catch { return; }
      const acks = acksFor(wtag);
      for (const r of sent) {
        const list = acks.get(r.path);
        if (!list) continue;
        // An ack counts for what was sent last (its op and oid; a delete has none), from a body that
        // had it: seq ≥ sentFrom. An older body may have had the same text for an earlier change, or
        // a delete before the file was made again: those acks are not of this record.
        const from = int(r.sentFrom);
        const op = r.sentOp || (r.sentOid ? 'put' : 'delete');
        const fits = (a) => a.seq >= from && (op === 'delete' ? !a.oid : !!r.sentOid && a.oid === r.sentOid);
        const a = list.filter((x) => FINAL_HOW.has(x.how) && fits(x)).sort(newestFirst)[0];
        if (!a) {
          const w = list.filter((x) => x.how === 'waiting' && x.seq >= from).sort(newestFirst)[0];
          if (w && r.why !== w.why) await saveState({ ...r, why: w.why });
          continue;
        }
        if (r.state === 'local') {
          // An ack of what was sent before the newest change here: the computer has that now, so it
          // is the base of what is sent next (nothing, after a delete it applied).
          const has = a.how === 'saved' || a.how === 'same' || a.how === 'merged';
          const base = !has ? r.base : op === 'delete' ? null : { oid: r.sentOid, size: r.sentSize };
          await saveState({ ...r, base, sentSeq: 0, sentOid: null, sentSize: null, sentOp: null, sentFrom: 0 });
          schedule(tag);
          continue;
        }
        const by = machineName(a.machine);
        // The text stays here until the tree is newer than the ack (baseOf).
        await saveState({ ...r, state: 'done', how: a.how, copy: a.copy || undefined, by, doneAt: now(), ackAt: a.at });
        done.push({ path: r.path, how: a.how, copy: a.copy, by });
      }
      // The ref is gone with no ack: after 2 min, done when the tree has the same oid there, else sent again.
      const left = [...recs.values()].filter((r) => isPending(r) && r.state === 'sent');
      const u = upOf(tag);
      if (left.length && !refIndex.has(wtag)) {
        if (!u.goneAt) u.goneAt = now();
        if (now() - u.goneAt >= L.FALLBACK_MS) {
          let t = trees.get(tag) || null;
          // (Read even after a 304: once, 2 min after the ref went away.)
          if (!t) { try { t = await tree(tag); } catch { t = null; } }
          if (t) {
            let again = false;
            // The seq of the newest body this browser put under that tag.
            const lastPut = await dbGet('meta', `seq\n${wtag}`);
            const lastSeq = int(lastPut && lastPut.v);
            for (const r of left) {
              const f = t.base.get(r.path);
              const same = r.op === 'delete' ? !f : !!f && f.oid === r.sentOid;
              // A computer deletes a ref only after its webidx acked it, and keeps acks 30 days (the 32
              // newest): a body sent more than a day ago to this same vault was applied, and its ack is
              // gone. Sent again, it would be applied a second time (the computer forgets it a day after
              // applying it). A new epoch (the vault was reset) dropped the ref unread: that one goes again.
              // So does a record left out of the newest body (128 files, 256 ids, 64 KiB): that body
              // replaced the one that had it, so the deleted ref may never have carried it.
              const newest = lastSeq > 0 && int(r.sentSeq) === lastSeq;
              const old = newest && now() - int(r.sentSeq) > L.SENT_OLD_MS && epoch !== null && r.sentEpoch === epoch;
              if (same || old) {
                await saveState({ ...r, state: 'done', how: 'saved', by: machineName(t.owner), doneAt: now(), bytes: null });
                done.push({ path: r.path, how: 'saved', by: machineName(t.owner) });
              } else { await saveState({ ...r, state: 'local', sentSeq: 0 }); again = true; }
            }
            u.goneAt = 0;
            if (again) { vers.set(wtag, 0); schedule(tag); }
          }
        }
      } else if (refIndex.has(wtag)) u.goneAt = 0;
    }
    // Done records are forgotten after about an hour; their text once the tree shows it.
    const tnow = trees.get(tag) || null;
    for (const r of [...recs.values()]) {
      if (r.state !== 'done') continue;
      if (now() - int(r.doneAt) > L.DONE_KEEP_MS) await dropState(tag, r.path);
      else if (r.bytes && tnow && int(tnow.root && tnow.root.at) >= int(r.ackAt)) await saveState({ ...r, bytes: null });
    }
    if (done.length) {
      changed(tag, { done });
      // Room in the next body for what did not fit in the last one.
      if ([...recs.values()].some((r) => isPending(r) && r.state === 'local')) schedule(tag);
    }
    // Held by the ref of this browser's earlier device (403 {web}): sent as soon as that ref is gone.
    const uh = ups.get(tag);
    if (uh && uh.state === 'held' && !uh.inflight) {
      let gone = false;
      try { gone = !refIndex.has(wtag || (await editsTag(tag))); } catch { gone = false; }
      if (gone) schedule(tag);
    }
  }

  /**
   * After a key rotation the computers put every tree under a new tag (C2: tags are keyed), and the
   * acks of the old webidx are gone. This browser's edits kept under a tag that no webidx lists move
   * to the tree of the same machine and repo key, and go up again: C6.9, what the rotation left is
   * sent again after the new code. Base oids are content hashes, so they still hold.
   */
  async function retarget() {
    if (!idx.size) return;
    await loadEdits();
    const listed = new Set();
    for (const i of idx.values()) {
      for (const p of Array.isArray(i.body.projects) ? i.body.projects : []) if (p && TAG_RE.test(str(p.tag))) listed.add(p.tag);
    }
    let live = null;
    for (const [oldTag, m] of [...editsBy]) {
      if (listed.has(oldTag) || !m.size) continue;
      const recs = [...m.values()];
      const named = recs.find((r) => str(r.owner) && str(r.repoKey));
      if (!named) continue;
      if (!live) live = entries();
      const e = live.find((x) => x.machine.id === named.owner && x.key === named.repoKey && x.tag !== oldTag);
      if (!e) continue;
      const u = ups.get(oldTag);
      if (u && u.cancel) { u.cancel(); u.cancel = null; u.due = 0; }
      const dest = recsOf(e.tag);
      let moved = 0;
      for (const r of recs) {
        if (r.state !== 'done') {
          const cur = dest.get(r.path);
          if (!(cur && cur.state !== 'done' && int(cur.at) >= int(r.at))) {
            // What was sent goes again: its ack (if any) was in the old webidx.
            const next = {
              ...r, tree: e.tag, owner: e.machine.id, repoKey: e.key, state: 'local', why: undefined,
              sentSeq: 0, sentOp: null, sentOid: null, sentSize: null, sentFrom: 0,
            };
            if (r.op === 'dir') next.state = r.state;
            try { await saveRec(next); } catch { continue; } // stays under the old tag: tried on the next read
            moved++;
          }
        }
        await dropState(oldTag, r.path);
      }
      if (!recsOf(oldTag).size) editsBy.delete(oldTag);
      changed(oldTag);
      if (moved) { changed(e.tag); schedule(e.tag); }
    }
  }

  /* ------------------------------------------------------------ status */
  function waitInfo(tag) {
    const e = entryOf(tag);
    const t = trees.get(tag);
    const owner = e ? e.machine.id : t ? t.owner : null;
    const names = [];
    const needs = [];
    if (owner) {
      const oi = idx.get(owner);
      if (oi && oi.body.on !== false) names.push(machineName(owner));
    }
    for (const l of e && Array.isArray(e.links) ? e.links : []) {
      if (!l.machine || l.machine === owner) continue;
      const i = idx.get(l.machine);
      if (i && i.body.on !== false) names.push(machineName(l.machine));
      else if (!i) needs.push(machineName(l.machine));
    }
    return { names: [...new Set(names)], needs: [...new Set(needs)] };
  }

  function status(tag) {
    const recs = [...(editsBy.get(tag) || new Map()).values()].filter((r) => r.op !== 'dir');
    const local = recs.filter((r) => r.state === 'local').length;
    const sent = recs.filter((r) => r.state === 'sent').length;
    const doneRecs = recs.filter((r) => r.state === 'done');
    const waiting = recs.filter((r) => r.state === 'sent' && r.why).length;
    // The ack `why` words of what waits (C3: missing, odd, sparse, orphan, unreadable), once each.
    const reasons = [...new Set(recs.filter((r) => r.state === 'sent' && r.why).map((r) => r.why))];
    const u = ups.get(tag) || {};
    const w = waitInfo(tag);
    let state = 'idle';
    if (local) {
      // A retry after a failure (no room, too many calls, no network) keeps them here: not "saving".
      if (u.state === 'full') state = 'full';
      else if (u.state === 'error') state = 'error';
      else if (u.state === 'local' || u.state === 'held') state = 'local';
      else state = u.inflight || u.cancel ? 'uploading' : 'local';
    } else if (sent) state = 'waiting';
    else if (u.state === 'error') state = 'error';
    else if (doneRecs.length) state = 'applied';
    const last = doneRecs.sort((a, b) => int(b.doneAt) - int(a.doneAt))[0];
    return {
      state, local, sent, waiting, done: doneRecs.length, waitFor: w.names, needs: w.needs,
      // held: kept here until a computer takes what this browser sent before it was set up again.
      held: state === 'local' && u.state === 'held', reasons,
      by: last ? last.by : undefined, error: u.error || undefined,
    };
  }

  function hasWaiting() {
    for (const m of editsBy.values()) for (const r of m.values()) if (isPending(r)) return true;
    return false;
  }

  /**
   * After the first vault read of this page: changes that an earlier page kept but did not send
   * (it was closed or reloaded first, or it went to a computer within the 10 s) go up now.
   */
  let resumed = false;
  function resumeOnce() {
    if (resumed || disposed) return;
    resumed = true;
    for (const [tag, m] of editsBy) {
      const u = ups.get(tag);
      if (u && (u.cancel || u.inflight)) continue;
      if ([...m.values()].some((r) => isPending(r) && r.state === 'local')) schedule(tag);
    }
  }
  /** This browser has changes that no computer applied yet: read the vault (acks), send what is unsent, poll while they wait. → true when it has. */
  async function resume() {
    await loadEdits();
    if (!hasWaiting() || disposed) return false;
    await refresh();
    return true;
  }

  /* ------------------------------------------------------------ buffers (IndexedDB `buffers`) */
  const buffers = {
    async put(wk, { path, baseHash = null, content, origin = '', savedAt } = {}) {
      if (typeof path !== 'string' || typeof content !== 'string') throw srvError('E_BADPARAM', 'path and content');
      const rec = { wk, path, baseHash: typeof baseHash === 'string' ? baseHash : null, content, savedAt: int(savedAt, now()), origin: str(origin), size: utf8.encode(content).length };
      await dbPut('buffers', rec);
      return { path, savedAt: rec.savedAt };
    },
    async list(wk) {
      return (await dbAll('buffers')).filter((b) => b && b.wk === wk).map((b) => ({ path: b.path, baseHash: b.baseHash, savedAt: b.savedAt, origin: b.origin, device: 'this browser', size: b.size }));
    },
    async get(wk, path) {
      const b = await dbGet('buffers', [wk, path]);
      if (!b) return null;
      return { path: b.path, content: b.content, baseHash: b.baseHash, savedAt: b.savedAt, origin: b.origin };
    },
    async drop(wk, path) { await dbDel('buffers', [wk, path]); return true; },
  };

  /* ------------------------------------------------------------ shelf terminals (step 1) */
  async function shelves() {
    const out = [];
    for (const m of vaultMachines.values()) {
      let tag;
      try { tag = await shelfIdxTag(m.machineId); } catch { continue; }
      const ref = refIndex.get(tag);
      if (!ref || !str(m.dev) || ref.dev !== m.dev) continue;
      let body;
      try { body = await openRef(tag, ref.ver, m.dev); } catch { continue; }
      if (!body || body.v !== 1 || str(body.machine) !== m.machineId) continue;
      const terms = (Array.isArray(body.terms) ? body.terms : []).filter((x) => x && TAG_RE.test(str(x.tag)) && refIndex.has(x.tag));
      out.push({ machine: { id: m.machineId, name: machineName(m.machineId), online: m.online === true }, at: int(body.at), terms });
    }
    return out;
  }
  async function shelfGet(machineId, tag) {
    const m = vaultMachines.get(machineId);
    const ref = refIndex.get(tag);
    if (!m || !ref || !str(m.dev) || ref.dev !== m.dev) throw srvError('E_GONE', 'This terminal is no longer saved on the server.');
    const body = await openRef(tag, ref.ver, m.dev);
    if (!body || body.v !== 1) throw srvError('E_CRYPTO', 'The server sent a copy that cannot be read.');
    return body;
  }

  /* ------------------------------------------------------------ polling */
  const watchers = new Set();
  let pollCancel = null;
  let pollEvery = 0;
  const isVisible = () => safe(() => visible() !== false, true);
  function period() {
    if (watchers.size) return L.POLL_MS;
    if (hasWaiting()) return L.WAIT_POLL_MS;
    return 0;
  }
  function arm() {
    if (disposed) return;
    const p = period();
    if (pollCancel && p === pollEvery) return;
    if (pollCancel) { pollCancel(); pollCancel = null; }
    pollEvery = p;
    if (!p) return;
    pollCancel = setTimer(async () => {
      pollCancel = null;
      if (isVisible() && !disposed) { try { await refresh(); } catch (err) { console.warn('[srvcopy] poll', err && err.message); } }
      arm();
    }, p);
  }
  function watch(reason = 'open') {
    const token = { reason };
    watchers.add(token);
    arm();
    return () => { watchers.delete(token); arm(); };
  }

  function on(ev, fn) {
    if (!listeners[ev] || typeof fn !== 'function') return () => {};
    listeners[ev].add(fn);
    return () => listeners[ev].delete(fn);
  }

  function dispose() {
    disposed = true;
    if (pollCancel) { pollCancel(); pollCancel = null; }
    for (const u of ups.values()) if (u.cancel) { u.cancel(); u.cancel = null; }
    for (const s of Object.values(listeners)) s.clear();
    if (typeof offKeys === 'function') { safe(() => offKeys()); offKeys = null; }
    if (channel && onMsg) {
      if (typeof channel.removeEventListener === 'function') safe(() => channel.removeEventListener('message', onMsg));
      else if (channel.onmessage === onMsg) channel.onmessage = null;
      onMsg = null;
    }
  }

  // A new key or credential (rekey, forget, another tab): the cached tags, bodies and plans go. A new
  // key, or the browser set up again, reads the vault again at once: the webidx tags of a new key are
  // new, and the 304s of an unchanged vault would keep the old key's (empty) project list until a
  // computer writes. Changes a revocation stopped go up again (resumeOnce).
  const stateOf = () => safe(() => { const s = keys.state(); return s && typeof s === 'object' ? s : null; }, null);
  let lastKid = (stateOf() || {}).kid || null;
  let lastState = (stateOf() || {}).state || null;
  let offKeys = null;
  if (typeof keys.onChange === 'function') {
    offKeys = safe(() => keys.onChange((st) => {
      if (disposed) return;
      keyP = null;
      credP = null;
      tags.clear();
      bodies.clear();
      trees.clear();
      const s = st && typeof st === 'object' ? st.state : null;
      const kid = st && typeof st === 'object' && st.kid ? st.kid : null;
      const newKey = kid !== lastKid;
      const back = s === 'ready' && lastState !== 'ready';
      lastKid = kid;
      lastState = s;
      if (newKey) {
        plans.clear(); // object ids are keyed
        memObjs.clear();
        memBytes = 0;
        etag = null;
      }
      if (s === 'ready' && (newKey || back)) {
        resumed = false;
        const again = () => { if (!disposed) refresh({ force: true }).catch((err) => console.warn('[srvcopy] refresh after a new key', err && err.message)); };
        if (refreshing) refreshing.then(again, again);
        else again();
      }
      if (s === 'revoked' || s === 'rotated' || s === 'none') emit('auth', { state: s });
    }), null);
  }

  return {
    refresh,
    machines: listMachines,
    projects,
    findGroup,
    open,
    tree: async (tag) => treeInfo(await ready(tag)),
    /** The working view of a tree: {files: Map(rel → {mode, oid, size, flag, layer}), dirs: Map(rel → Map(name → 'file'|'dir')), edited: Set}. */
    view: async (tag) => view(await ready(tag)),
    head: async (tag) => (await ready(tag)).head,
    read,
    readHead,
    sha256: async (bytes) => fmt.sha256hex(bytes),
    edits: {
      put: editPut,
      del: editDel,
      rename: editRename,
      mkdir: editMkdir,
      list: editList,
      status,
      flush,
      pending: (tag) => pendingCount(tag),
      unsent,
      hurry,
    },
    buffers,
    shelves,
    shelfGet,
    watch,
    resume,
    on,
    get lastOk() { return lastOk; },
    /** The relay serves browsers (GET /vault web:1); null before the first answer. */
    get web() { return web; },
    get ready() { return idx.size > 0; },
    dispose,
  };
}
