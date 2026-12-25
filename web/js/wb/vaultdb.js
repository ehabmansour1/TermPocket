// The browser's store of the server copy (always-on step 3, C10): one IndexedDB database
// `termpocket-vault` (v1). Plaintext at rest in v1, except the key (two non-extractable CryptoKeys) and the
// cached refs and objects (kept sealed, as fetched). Opened only when localStorage `termpocket.vault` is
// "1" or the Server copy panel opens (vaultkey.js decides; this module opens when asked).
//
//   openVaultDb({indexedDB}) → Promise<db>      memoryVaultDb() → db (the same API, for the tests)
//   db.get(store, key) → value | null           db.put(store, value)      db.del(store, key)
//   db.all(store, {prefix}) → values in key order; `prefix`: a string prefix of the key, or for the
//       stores with [a, b] keys the first part (exact)
//   db.tx(stores, fn) → fn({get, put, del}) in one readwrite transaction; fn may only call these (no
//       other awaits: IndexedDB ends a transaction at the first await of something else)
//   db.clear(stores)  db.drop() (deletes the database; the next call opens a new, empty one)
//
// Stores (keyPath):
//   key (slot)        {slot:'current', v:1, kid, k, index, added, checked:{how:'proof'|'vault', at}}
//   cred (origin)     {origin, v:1, id, secret, machineId, name, by:{machineId, name}, at, epoch}
//   meta (k)          {k, v}: k = 'machineId' (the web_ id), 'epoch', 'etag', 'gen', 'seq\n<tag>', …
//   seen (tag)        {tag, n, at, by}
//   refs (tag)        {tag, ver, at, dev, body, objs, pins} (sealed as fetched)
//   objs (id)         {id, bytes, size, used} (sealed as fetched); least recently `used` go past 64 MiB
//   edits ([tree, path])   {tree, path, op, orig?, bytes, oid, size, mode, base, at, sentSeq, state, …}
//   buffers ([wk, path])   {wk, path, baseHash, content, savedAt, origin, size}
//
// No DOM, no network. IndexedDB is touched only by openVaultDb's database.

export const DB_NAME = 'termpocket-vault';
export const DB_VERSION = 1;
/** store → keyPath */
export const STORES = Object.freeze({
  key: 'slot',
  cred: 'origin',
  meta: 'k',
  seen: 'tag',
  refs: 'tag',
  objs: 'id',
  edits: ['tree', 'path'],
  buffers: ['wk', 'path'],
});
/** Cached sealed objects are trimmed to below this (least recently used first). */
export const OBJ_CACHE_MAX = 64 * 1024 * 1024;
/** A trim leaves at most this much. */
const OBJ_TRIM_TO = Math.floor(OBJ_CACHE_MAX * 0.875);

class VaultDbError extends Error {
  constructor(code, message) {
    super(message);
    this.name = 'VaultDbError';
    this.code = code;
  }
}

const badStore = (store) => new VaultDbError('E_BADPARAM', `vault store: ${String(store)}`);

function checkStore(store) {
  if (typeof store !== 'string' || !Object.prototype.hasOwnProperty.call(STORES, store)) throw badStore(store);
  return STORES[store];
}

function checkStores(stores) {
  const list = Array.isArray(stores) ? stores : [stores];
  if (!list.length) throw badStore('');
  for (const s of list) checkStore(s);
  return [...new Set(list)];
}

const validKeyPart = (v) => (typeof v === 'string') || (typeof v === 'number' && Number.isFinite(v));

/** The key of `value` in `store`, or a DataError when it has none. */
function keyOf(store, value) {
  const kp = checkStore(store);
  if (!value || typeof value !== 'object') throw new VaultDbError('E_BADPARAM', `vault ${store}: not an object`);
  const key = Array.isArray(kp) ? kp.map((p) => value[p]) : value[kp];
  const ok = Array.isArray(key) ? key.every(validKeyPart) : validKeyPart(key);
  if (!ok) throw new VaultDbError('E_BADPARAM', `vault ${store}: no valid key`);
  return key;
}

/** IndexedDB key order for the keys used here (numbers < strings < arrays; strings by code unit). */
function cmpKey(a, b) {
  const rank = (v) => (Array.isArray(v) ? 2 : typeof v === 'string' ? 1 : 0);
  const ra = rank(a);
  const rb = rank(b);
  if (ra !== rb) return ra - rb;
  if (ra === 2) {
    for (let i = 0; i < Math.min(a.length, b.length); i++) {
      const c = cmpKey(a[i], b[i]);
      if (c) return c;
    }
    return a.length - b.length;
  }
  return a < b ? -1 : a > b ? 1 : 0;
}

/** Does `key` start with `prefix` (a string prefix, or the first part(s) of an array key)? */
function hasPrefix(key, prefix) {
  if (prefix === undefined || prefix === null) return true;
  if (Array.isArray(key)) {
    const parts = Array.isArray(prefix) ? prefix : [prefix];
    return parts.every((p, i) => key[i] === p);
  }
  return typeof key === 'string' && typeof prefix === 'string' && key.startsWith(prefix);
}

/**
 * A copy as IndexedDB would store it (structured clone), keeping CryptoKeys and other host objects
 * as they are. Bytes are copied.
 */
function clone(v) {
  if (v === null || typeof v !== 'object') return v;
  if (v instanceof Uint8Array) return new Uint8Array(v);
  if (v instanceof ArrayBuffer) return v.slice(0);
  if (ArrayBuffer.isView(v)) return new Uint8Array(v.buffer.slice(v.byteOffset, v.byteOffset + v.byteLength));
  if (Array.isArray(v)) return v.map(clone);
  const proto = Object.getPrototypeOf(v);
  if (proto !== Object.prototype && proto !== null) return v; // CryptoKey, Date, …
  const out = {};
  for (const [k, x] of Object.entries(v)) out[k] = clone(x);
  return out;
}

/** objs: `size` from the bytes and `used` = now when the caller left them out. */
function prepare(store, value) {
  if (store !== 'objs' || !value || typeof value !== 'object') return value;
  const out = { ...value };
  if (!Number.isFinite(out.size)) out.size = out.bytes && Number.isFinite(out.bytes.byteLength) ? out.bytes.byteLength : 0;
  if (!Number.isFinite(out.used)) out.used = Date.now();
  return out;
}

/* ------------------------------------------------------------------ in memory (tests) */

/** The same API over Maps (tests and browsers that refuse IndexedDB in a private window). */
export function memoryVaultDb() {
  let data = new Map(Object.keys(STORES).map((s) => [s, new Map()]));
  const enc = (key) => (Array.isArray(key) ? JSON.stringify(key) : `${typeof key}:${key}`);
  const map = (store) => {
    checkStore(store);
    return data.get(store);
  };

  function trimObjs() {
    const m = data.get('objs');
    let total = 0;
    for (const r of m.values()) total += Number(r.size) || 0;
    if (total <= OBJ_CACHE_MAX) return;
    const byUse = [...m.entries()].sort((a, b) => (a[1].used - b[1].used) || cmpKey(a[1].id, b[1].id));
    for (const [k, r] of byUse) {
      if (total <= OBJ_TRIM_TO) break;
      m.delete(k);
      total -= Number(r.size) || 0;
    }
  }

  const ops = (log) => ({
    get: async (store, key) => {
      const v = map(store).get(enc(key));
      return v === undefined ? null : clone(v.value);
    },
    put: async (store, value) => {
      const v = prepare(store, clone(value));
      const key = keyOf(store, v);
      const m = map(store);
      const k = enc(key);
      if (log) log.push([store, k, m.has(k) ? m.get(k) : undefined]);
      m.set(k, { key, value: v });
      return key;
    },
    del: async (store, key) => {
      const m = map(store);
      const k = enc(key);
      if (log) log.push([store, k, m.has(k) ? m.get(k) : undefined]);
      m.delete(k);
    },
  });

  const plain = ops(null);
  const db = {
    kind: 'memory',
    get: plain.get,
    async put(store, value) {
      const key = await plain.put(store, value);
      if (store === 'objs') trimObjs();
      return key;
    },
    del: plain.del,
    async all(store, { prefix } = {}) {
      const rows = [...map(store).values()].filter((r) => hasPrefix(r.key, prefix));
      rows.sort((a, b) => cmpKey(a.key, b.key));
      return rows.map((r) => clone(r.value));
    },
    async tx(stores, fn) {
      const allowed = new Set(checkStores(stores));
      const log = [];
      const inner = ops(log);
      const guard = (f) => (store, ...rest) => {
        if (!allowed.has(store)) return Promise.reject(badStore(store));
        return f(store, ...rest);
      };
      try {
        const out = await fn({ get: guard(inner.get), put: guard(inner.put), del: guard(inner.del) });
        if (allowed.has('objs')) trimObjs();
        return out;
      } catch (err) {
        for (const [store, k, old] of log.reverse()) {
          const m = data.get(store);
          if (old === undefined) m.delete(k);
          else m.set(k, old);
        }
        throw err;
      }
    },
    async clear(stores) {
      for (const s of checkStores(stores)) data.get(s).clear();
    },
    async drop() {
      data = new Map(Object.keys(STORES).map((s) => [s, new Map()]));
    },
  };
  return db;
}

/* ------------------------------------------------------------------ IndexedDB */

const request = (r) => new Promise((resolve, reject) => {
  r.onsuccess = () => resolve(r.result);
  r.onerror = () => reject(r.error || new VaultDbError('E_IO', 'IndexedDB request failed'));
});

const finished = (t) => new Promise((resolve, reject) => {
  t.oncomplete = () => resolve();
  t.onabort = () => reject(t.error || new VaultDbError('E_IO', 'IndexedDB transaction was aborted'));
  t.onerror = () => { /* onabort follows */ };
});

/**
 * Opens (creating when needed) the `termpocket-vault` database → the db API. The same object stays
 * usable after drop(): its next call opens a new, empty database.
 */
export async function openVaultDb({ indexedDB = globalThis.indexedDB, name = DB_NAME } = {}) {
  if (!indexedDB || typeof indexedDB.open !== 'function') throw new VaultDbError('E_UNSUPPORTED', 'This browser cannot keep data for this website.');
  let conn = null;
  let objEstimate = null;

  function open() {
    if (conn) return conn;
    conn = new Promise((resolve, reject) => {
      const r = indexedDB.open(name, DB_VERSION);
      r.onupgradeneeded = () => {
        const d = r.result;
        for (const [store, keyPath] of Object.entries(STORES)) {
          if (d.objectStoreNames.contains(store)) continue;
          const os = d.createObjectStore(store, { keyPath });
          if (store === 'objs') {
            os.createIndex('used', 'used');
            os.createIndex('size', 'size');
          }
        }
      };
      r.onsuccess = () => {
        const d = r.result;
        // Another tab drops or upgrades the database: let it.
        d.onversionchange = () => {
          d.close();
          conn = null;
        };
        resolve(d);
      };
      r.onerror = () => reject(r.error || new VaultDbError('E_IO', 'This browser could not open its server copy store.'));
      r.onblocked = () => { /* another tab still has the old version open: wait for it */ };
    });
    conn.catch(() => { conn = null; });
    return conn;
  }

  async function sumObjSizes(d) {
    const t = d.transaction('objs', 'readonly');
    const idx = t.objectStore('objs').index('size');
    let total = 0;
    await new Promise((resolve, reject) => {
      const c = idx.openKeyCursor();
      c.onsuccess = () => {
        const cur = c.result;
        if (!cur) { resolve(); return; }
        total += Number(cur.key) || 0;
        cur.continue();
      };
      c.onerror = () => reject(c.error);
    });
    return total;
  }

  /** Deletes the least recently used objects until the cache is below OBJ_TRIM_TO. */
  async function trimObjs() {
    const d = await open();
    let total = await sumObjSizes(d);
    objEstimate = total;
    if (total <= OBJ_CACHE_MAX) return;
    const t = d.transaction('objs', 'readwrite');
    const os = t.objectStore('objs');
    const done = finished(t);
    await new Promise((resolve, reject) => {
      const c = os.index('used').openCursor();
      c.onsuccess = () => {
        const cur = c.result;
        if (!cur || total <= OBJ_TRIM_TO) { resolve(); return; }
        total -= Number(cur.value && cur.value.size) || 0;
        cur.delete();
        cur.continue();
      };
      c.onerror = () => reject(c.error);
    });
    await done;
    objEstimate = total;
  }

  async function noteObjs(bytes) {
    if (objEstimate === null) {
      try { objEstimate = await sumObjSizes(await open()); } catch { objEstimate = 0; }
    } else {
      objEstimate += bytes;
    }
    if (objEstimate > OBJ_CACHE_MAX) await trimObjs().catch(() => {});
  }

  async function readAll(store, prefix) {
    const d = await open();
    const t = d.transaction(store, 'readonly');
    const os = t.objectStore(store);
    if (prefix === undefined || prefix === null) return request(os.getAll());
    const compound = Array.isArray(STORES[store]);
    let lower;
    if (compound) lower = Array.isArray(prefix) ? prefix : [prefix];
    else if (typeof prefix === 'string') lower = prefix;
    else return [];
    const out = [];
    await new Promise((resolve, reject) => {
      const c = os.openCursor(globalThis.IDBKeyRange ? globalThis.IDBKeyRange.lowerBound(lower) : undefined);
      c.onsuccess = () => {
        const cur = c.result;
        if (!cur || !hasPrefix(cur.key, prefix)) { resolve(); return; }
        out.push(cur.value);
        cur.continue();
      };
      c.onerror = () => reject(c.error);
    });
    return out;
  }

  const db = {
    kind: 'indexeddb',
    async get(store, key) {
      checkStore(store);
      const d = await open();
      const v = await request(d.transaction(store, 'readonly').objectStore(store).get(key));
      return v === undefined ? null : v;
    },
    async put(store, value) {
      const v = prepare(store, value);
      const key = keyOf(store, v);
      const d = await open();
      const t = d.transaction(store, 'readwrite');
      const done = finished(t);
      t.objectStore(store).put(v);
      await done;
      if (store === 'objs') await noteObjs(Number(v.size) || 0);
      return key;
    },
    async del(store, key) {
      checkStore(store);
      const d = await open();
      const t = d.transaction(store, 'readwrite');
      const done = finished(t);
      t.objectStore(store).delete(key);
      await done;
    },
    async all(store, { prefix } = {}) {
      checkStore(store);
      return readAll(store, prefix);
    },
    async tx(stores, fn) {
      const list = checkStores(stores);
      const allowed = new Set(list);
      const d = await open();
      const t = d.transaction(list, 'readwrite');
      const done = finished(t);
      let objBytes = 0;
      const api = {
        get: (store, key) => {
          if (!allowed.has(store)) return Promise.reject(badStore(store));
          return request(t.objectStore(store).get(key)).then((v) => (v === undefined ? null : v));
        },
        put: (store, value) => {
          if (!allowed.has(store)) return Promise.reject(badStore(store));
          let v;
          try {
            v = prepare(store, value);
            keyOf(store, v);
          } catch (err) {
            return Promise.reject(err);
          }
          if (store === 'objs') objBytes += Number(v.size) || 0;
          return request(t.objectStore(store).put(v));
        },
        del: (store, key) => {
          if (!allowed.has(store)) return Promise.reject(badStore(store));
          return request(t.objectStore(store).delete(key));
        },
      };
      let out;
      try {
        out = await fn(api);
      } catch (err) {
        try { t.abort(); } catch { /* already finished */ }
        await done.catch(() => {});
        throw err;
      }
      await done;
      if (objBytes) await noteObjs(objBytes);
      return out;
    },
    async clear(stores) {
      const list = checkStores(stores);
      const d = await open();
      const t = d.transaction(list, 'readwrite');
      const done = finished(t);
      for (const s of list) t.objectStore(s).clear();
      await done;
      if (list.includes('objs')) objEstimate = 0;
    },
    async drop() {
      if (conn) {
        try { (await conn).close(); } catch { /* not open */ }
      }
      conn = null;
      objEstimate = null;
      await new Promise((resolve, reject) => {
        const r = indexedDB.deleteDatabase(name);
        r.onsuccess = () => resolve();
        r.onerror = () => reject(r.error || new VaultDbError('E_IO', 'This browser could not delete its server copy store.'));
        r.onblocked = () => { /* other tabs close it on versionchange; onsuccess follows */ };
      });
    },
  };
  await open();
  return db;
}
