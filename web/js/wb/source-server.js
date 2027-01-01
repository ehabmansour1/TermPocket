// The workbench source of the server copy (always-on step 3): a project of the copy that the
// computers keep encrypted on the server, opened while every computer is off (srvcopy.js). Files
// are read and saved here; Git is read only (status and HEAD); no terminals, no Claude.
//
//   createServerSource({copy, group, onPick?, onLeave?, now?}) → source factory (source.js)
//     copy     openSrvCopy(…) (srvcopy.js)
//     group    what copy.open(groupId) answered: {group: {id, name, members}, tag, entry, tree}
//     onPick   "Open Another Project from the Server Copy…" (the title bar switcher, the remote menu)
//     onLeave  "Leave the Server Copy"
//
// Paths are absolute under the tree's repo.top (the computer's folder), with its separators. The
// file `hash` is the sha256 of the file's bytes, as the file services compute it, so the editor's
// safe save (fs.write {baseHash}, E_CONFLICT {hash, mtime, exists}) works the same.

import { RpcError } from '../conn.js';
import { CAPS, unsupported } from './source.js';
import { searchPaths, validPath } from './srvcopy.js';
import { srvStatusText, srvKeptBothText, srvFlagText, SRV_TOOBIG_TEXT, SRV_HOST_TEXT } from './alwayson.js';

const MAX_TEXT = 1048576;
const BLOB_LENGTH = 262144; // fs.blob / git.blob: one part, when no length is asked for
const BLOB_MAX = 1048576;
const BOM = new Uint8Array([0xef, 0xbb, 0xbf]);
const utf8 = new TextEncoder();
const str = (v) => (typeof v === 'string' ? v : '');
const NO_GIT = 'Git runs on your computers. Commit and push on a computer.';

/** Text of a file's bytes as the file services decode it: {binary} | {content, encoding}. */
export function decodeText(bytes) {
  const head = bytes.subarray(0, 8000);
  if (head.includes(0)) return { binary: true, content: '' };
  const bom = bytes.length >= 3 && bytes[0] === 0xef && bytes[1] === 0xbb && bytes[2] === 0xbf;
  try {
    const content = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true }).decode(bom ? bytes.subarray(3) : bytes);
    return { binary: false, content, encoding: bom ? 'utf8bom' : 'utf8' };
  } catch {
    let content;
    try { content = new TextDecoder('windows-1252').decode(bytes); } catch { content = String.fromCharCode(...bytes.subarray(0, 65536)); }
    return { binary: false, content, encoding: 'windows-1252' };
  }
}

/** Bytes → base64 (padded), as fs.blob sends them. */
function toBase64(bytes) {
  let s = '';
  for (let i = 0; i < bytes.length; i += 32768) s += String.fromCharCode(...bytes.subarray(i, i + 32768));
  return btoa(s);
}

function rpc(m, code, message, data) {
  return new RpcError(message, m, code, data);
}

export function createServerSource({ copy, group, onPick = null, onLeave = null, now = () => Date.now() } = {}) {
  if (!copy || !group || !group.group || !group.tag) throw new Error('createServerSource: copy and an opened group are required');
  return (host) => {
    const g = group.group;
    const tag = group.tag;
    let tinfo = group.tree || {};
    const gid = String(g.id);
    const wid = `srv:${gid}`;
    const name = () => str(tinfo.name) || str(g.name) || 'Project';
    const rawTop = str(tinfo.top) || `/${name()}`;
    const win = /^[A-Za-z]:([\\/]|$)/.test(rawTop) || rawTop.startsWith('\\\\') || (rawTop.includes('\\') && !rawTop.includes('/'));
    const sep = win ? '\\' : '/';
    const top = rawTop.length > 1 ? rawTop.replace(/[\\/]+$/, '') || rawTop : rawTop;
    const normTop = top.replace(/[\\/]+/g, '/').replace(/\/+$/, '');
    const same = win ? (a, b) => a.toLowerCase() === b.toLowerCase() : (a, b) => a === b;
    const listeners = new Map(); // event → Set(fn)
    const offs = [];
    let disposed = false;
    let release = null;
    let ticker = null;

    const emit = (ev, p) => {
      const set = listeners.get(ev);
      if (!set) return;
      for (const fn of [...set]) { try { fn(p, wid); } catch (err) { console.error(`[wb] ${ev} handler failed`, err); } }
    };

    /* ------------------------------------------------------------ paths */
    /** An absolute path of this project → its '/' path in the tree ('' = the project folder). */
    function relOf(m, path) {
      if (typeof path !== 'string' || !path) throw rpc(m, 'E_BADPATH', 'A path is needed');
      const a = path.replace(/[\\/]+/g, '/').replace(/\/+$/, '');
      if (same(a, normTop)) return '';
      if (a.length > normTop.length && same(a.slice(0, normTop.length), normTop) && a[normTop.length] === '/') {
        const rel = a.slice(normTop.length + 1);
        if (!validPath(rel)) throw rpc(m, 'E_BADPATH', `${path} cannot be used in the server copy`);
        return rel;
      }
      throw rpc(m, 'E_BADPATH', `${path} is not in this project`);
    }
    const absOf = (rel) => (rel ? `${top}${top.endsWith(sep) ? '' : sep}${rel.split('/').join(sep)}` : top);

    const wrap = (m, err) => {
      if (err instanceof RpcError) { err.method = err.method || m; return err; }
      const code = err && typeof err.code === 'string' ? err.code : 'E_NET';
      return rpc(m, code, err && err.message ? err.message : String(err), err && err.data);
    };

    /* ------------------------------------------------------------ hashes */
    const hashes = new Map(); // oid → sha256 hex of the bytes
    async function hashOf(r) {
      if (r.oid && hashes.has(r.oid)) return hashes.get(r.oid);
      const hx = await copy.sha256(r.bytes);
      if (r.oid) { hashes.set(r.oid, hx); if (hashes.size > 2000) hashes.delete(hashes.keys().next().value); }
      return hx;
    }
    const mtime = () => Number(tinfo.changed) || 0;

    // The picture that is being read part by part: its parts are decrypted once, not for every call.
    let whole = null; // {oid, bytes}
    /** One part of a file's bytes, with the shape of fs.blob. known: {oid} of the version; read() → its bytes. */
    async function partOf(m, p, known, read) {
      const offset = p.offset ?? 0;
      const length = p.length ?? BLOB_LENGTH;
      if (!Number.isInteger(offset) || offset < 0) throw rpc(m, 'E_BADPARAM', 'missing or invalid parameter: offset');
      if (!Number.isInteger(length) || length < 1 || length > BLOB_MAX) throw rpc(m, 'E_BADPARAM', 'missing or invalid parameter: length');
      let w = whole;
      if (!w || !known || w.oid !== known.oid) w = await read();
      if (!w) return null;
      const part = w.bytes.subarray(offset, offset + length);
      const eof = offset + part.length >= w.bytes.length;
      whole = eof ? null : { oid: w.oid, bytes: w.bytes };
      return { size: w.bytes.length, offset, data: toBase64(part), eof };
    }

    /** The current file, or null when there is none (a folder → E_ISDIR). */
    async function current(m, rel) {
      try {
        return await copy.read(tag, rel);
      } catch (err) {
        if (err && err.code === 'E_NOTFOUND') return null;
        throw wrap(m, err);
      }
    }
    async function conflictData(cur) {
      return cur ? { hash: await hashOf(cur), mtime: mtime(), exists: true } : { hash: null, mtime: 0, exists: false };
    }

    /* ------------------------------------------------------------ methods */
    const methods = {
      'workspace.info': async () => ({ ws: wid, name: name(), roots: [top], folders: [{ name: name(), path: top }], server: true }),

      'fs.list': async (p, m) => {
        const rel = relOf(m, p.path);
        const v = await copy.view(tag);
        if (v.files.has(rel)) throw rpc(m, 'E_NOTDIR', `${p.path} is not a folder`);
        const d = v.dirs.get(rel);
        if (!d) throw rpc(m, 'E_NOTFOUND', `${p.path} was not found`);
        const entries = [...d].map(([n, type]) => {
          const f = type === 'file' ? v.files.get(rel ? `${rel}/${n}` : n) : null;
          return f ? { name: n, type, size: f.size, mtime: mtime() } : { name: n, type, mtime: mtime() };
        });
        entries.sort((a, b) => (a.type === b.type ? (a.name < b.name ? -1 : a.name > b.name ? 1 : 0) : a.type === 'dir' ? -1 : 1));
        return { path: absOf(rel), entries };
      },

      'fs.stat': async (p, m) => {
        const rel = relOf(m, p.path);
        const v = await copy.view(tag);
        const f = v.files.get(rel);
        if (f) return { exists: true, type: 'file', size: f.size, mtime: mtime(), placeholder: f.flag !== 'k' ? f.flag : undefined };
        if (v.dirs.has(rel)) return { exists: true, type: 'dir', mtime: mtime() };
        return { exists: false };
      },

      'fs.read': async (p, m) => {
        const rel = relOf(m, p.path);
        if (rel === '') throw rpc(m, 'E_ISDIR', `${p.path} is a directory`);
        let r;
        try {
          r = await copy.read(tag, rel);
        } catch (err) {
          if (err && err.code === 'E_NOTFOUND') throw rpc(m, 'E_NOTFOUND', `${p.path} was not found`);
          throw wrap(m, err);
        }
        const hash = await hashOf(r);
        const d = decodeText(r.bytes);
        const out = { path: absOf(rel), hash, mtime: mtime(), size: r.bytes.length, isDirty: false, truncated: false, binary: !!d.binary, content: d.content };
        if (!d.binary) out.encoding = d.encoding;
        return out;
      },

      // A picture (images.js). A file whose content is not in the copy says why, as fs.read does.
      'fs.blob': async (p, m) => {
        const rel = relOf(m, p.path);
        if (rel === '') throw rpc(m, 'E_ISDIR', `${p.path} is a directory`);
        const r = await partOf(m, p, (await copy.view(tag)).files.get(rel), () => current(m, rel));
        if (!r) throw rpc(m, 'E_NOTFOUND', `${p.path} was not found`);
        return { path: absOf(rel), mtime: mtime(), ...r };
      },

      'fs.write': async (p, m) => {
        const rel = relOf(m, p.path);
        if (rel === '') throw rpc(m, 'E_ISDIR', `${p.path} is a directory`);
        if (typeof p.content !== 'string') throw rpc(m, 'E_BADPARAM', 'content must be text');
        const has = Object.prototype.hasOwnProperty.call(p, 'baseHash');
        const baseHash = has ? p.baseHash : undefined;
        if (has && baseHash !== null && typeof baseHash !== 'string') throw rpc(m, 'E_BADPARAM', 'baseHash');
        const cur = await current(m, rel);
        if (baseHash === null && cur) throw rpc(m, 'E_CONFLICT', `${p.path} already exists`, await conflictData(cur));
        if (typeof baseHash === 'string' && (!cur || (await hashOf(cur)) !== baseHash)) {
          throw rpc(m, 'E_CONFLICT', `${p.path} was changed since it was read`, await conflictData(cur));
        }
        let bytes = utf8.encode(p.content);
        if (cur) {
          const d = decodeText(cur.bytes);
          if (!d.binary && d.encoding === 'windows-1252') throw rpc(m, 'E_NOTTEXT', `${p.path} is not UTF-8 text: it cannot be saved here.`);
          if (d.encoding === 'utf8bom' && !p.content.startsWith('\uFEFF')) {
            const b = new Uint8Array(BOM.length + bytes.length);
            b.set(BOM, 0);
            b.set(bytes, BOM.length);
            bytes = b;
          }
        }
        if (bytes.length > MAX_TEXT) throw rpc(m, 'E_TOOBIG', SRV_TOOBIG_TEXT);
        try {
          await copy.edits.put(tag, rel, bytes, { expectOid: cur ? cur.oid : null });
        } catch (err) {
          if (err && err.code === 'E_CONFLICT') throw rpc(m, 'E_CONFLICT', `${p.path} was changed since it was read`, await conflictData(await current(m, rel)));
          throw wrap(m, err);
        }
        const hash = await copy.sha256(bytes);
        emit('fs.changed', { ws: wid, changes: [{ path: absOf(rel), type: cur ? 'changed' : 'created' }] });
        emit('git.changed', { ws: wid });
        return { path: absOf(rel), hash, mtime: now(), size: bytes.length };
      },

      'fs.mkdir': async (p, m) => {
        const rel = relOf(m, p.path);
        if (rel === '') return { path: top };
        try { await copy.edits.mkdir(tag, rel); } catch (err) { throw wrap(m, err); }
        emit('fs.changed', { ws: wid, changes: [{ path: absOf(rel), type: 'created' }] });
        return { path: absOf(rel) };
      },

      'fs.rename': async (p, m) => {
        const from = relOf(m, p.from);
        const to = relOf(m, p.to);
        if (from === '' || to === '') throw rpc(m, 'E_BADPATH', 'The project folder cannot be renamed here');
        try { await copy.edits.rename(tag, from, to); } catch (err) { throw wrap(m, err); }
        emit('fs.changed', { ws: wid, changes: [{ path: absOf(from), type: 'deleted' }, { path: absOf(to), type: 'created' }] });
        emit('git.changed', { ws: wid });
        return { from: absOf(from), to: absOf(to) };
      },

      'fs.delete': async (p, m) => {
        const rel = relOf(m, p.path);
        if (rel === '') throw rpc(m, 'E_BADPATH', 'The project folder cannot be deleted here');
        try { await copy.edits.del(tag, rel, { recursive: p.recursive === true }); } catch (err) { throw wrap(m, err); }
        emit('fs.changed', { ws: wid, changes: [{ path: absOf(rel), type: 'deleted' }] });
        emit('git.changed', { ws: wid });
        return { path: absOf(rel) };
      },

      'fs.search': async (p, m) => {
        if (typeof p.query !== 'string') throw rpc(m, 'E_BADPARAM', 'query');
        const max = Math.max(1, Math.min(5000, Number.isFinite(Number(p.max)) ? Math.floor(Number(p.max)) : 50));
        const v = await copy.view(tag);
        return searchPaths([...v.files.keys()], p.query, max).map(absOf);
      },

      'git.status': async () => {
        const v = await copy.view(tag);
        const head = await copy.head(tag);
        const changes = [];
        for (const [rel, f] of v.files) {
          const h = head.get(rel);
          let status = null;
          if (!h) status = 'U';
          else if (h.oid !== f.oid || h.mode !== f.mode) status = 'M';
          if (status) changes.push({ path: absOf(rel), status, staged: false, edited: v.edited.has(rel) });
        }
        for (const rel of head.keys()) {
          if (!v.files.has(rel)) changes.push({ path: absOf(rel), status: 'D', staged: false, edited: v.edited.has(rel) });
        }
        changes.sort((a, b) => (a.path < b.path ? -1 : a.path > b.path ? 1 : 0));
        return {
          available: true,
          repos: [{
            root: top, name: name(), branch: str(tinfo.branch) || null, commit: str(tinfo.head) || null, detached: !str(tinfo.branch),
            upstream: null, ahead: null, behind: null, readOnly: true, changes,
          }],
        };
      },

      'git.show': async (p, m) => {
        const ref = p.ref === undefined ? 'HEAD' : p.ref;
        // No index in the server copy: '~' (the index) is HEAD.
        if (ref !== 'HEAD' && ref !== '~') throw rpc(m, 'E_NOMETHOD', NO_GIT);
        const rel = relOf(m, p.path);
        let r;
        try {
          r = await copy.readHead(tag, rel);
        } catch (err) {
          if (err && err.code === 'E_NOTTEXT') return { path: absOf(rel), ref, exists: true, binary: true, content: '' };
          throw wrap(m, err);
        }
        if (!r) return { path: absOf(rel), ref, exists: false, binary: false, content: '' };
        const d = decodeText(r.bytes);
        return { path: absOf(rel), ref, exists: true, binary: !!d.binary, content: d.content };
      },

      'git.blob': async (p, m) => {
        const ref = p.ref === undefined ? 'HEAD' : p.ref;
        if (ref !== 'HEAD' && ref !== '~') throw rpc(m, 'E_NOMETHOD', NO_GIT); // as git.show
        const rel = relOf(m, p.path);
        const r = await partOf(m, p, (await copy.head(tag)).get(rel), () => copy.readHead(tag, rel));
        return { path: absOf(rel), ref, exists: !!r, ...(r || { size: 0, offset: p.offset ?? 0, data: '', eof: true }) };
      },

      'buffer.put': async (p, m) => {
        const rel = relOf(m, p.path);
        if (typeof p.content !== 'string') throw rpc(m, 'E_BADPARAM', 'content');
        const r = await copy.buffers.put(wid, { path: absOf(rel), baseHash: typeof p.baseHash === 'string' ? p.baseHash : null, content: p.content, origin: str(p.origin), savedAt: now() });
        emit('buffer.changed', { ws: wid, path: absOf(rel), op: 'put', by: { client: 'server-copy' } });
        return r;
      },
      'buffer.list': async () => copy.buffers.list(wid),
      'buffer.get': async (p, m) => {
        const rel = relOf(m, p.path);
        const b = await copy.buffers.get(wid, absOf(rel));
        if (!b) throw rpc(m, 'E_NOTFOUND', `No unsaved changes of ${p.path}`);
        return b;
      },
      'buffer.drop': async (p, m) => {
        const rel = relOf(m, p.path);
        await copy.buffers.drop(wid, absOf(rel));
        emit('buffer.changed', { ws: wid, path: absOf(rel), op: 'drop', by: { client: 'server-copy' } });
        return true;
      },

      'diagnostics.list': async () => [],
    };

    function call(m, p) {
      const params = p && typeof p === 'object' ? p : {};
      const fn = methods[m];
      if (!fn) {
        if (/^git\./.test(m)) return Promise.reject(rpc(m, 'E_NOMETHOD', NO_GIT));
        return Promise.reject(unsupported(m));
      }
      return Promise.resolve().then(() => fn(params, m)).catch((err) => { throw wrap(m, err); });
    }

    function onEvent(ev, fn) {
      if (typeof fn !== 'function') return () => {};
      if (!listeners.has(ev)) listeners.set(ev, new Set());
      listeners.get(ev).add(fn);
      return () => { const s = listeners.get(ev); if (s) s.delete(fn); };
    }

    /* ------------------------------------------------------------ the copy's events */
    const reloadInfo = async () => {
      try { tinfo = await copy.tree(tag); } catch { /* keep the last one */ }
      host.renderTitle();
      emit('remote.changed', {});
    };
    offs.push(copy.on('tree', (p) => {
      if (!p || p.tag !== tag || disposed) return;
      if (p.moved) {
        reloadInfo().then(() => {
          emit('fs.changed', { ws: wid, overflow: true, changes: [] });
          emit('git.changed', { ws: wid });
        });
      }
    }));
    offs.push(copy.on('edits', (p) => {
      if (!p || p.tag !== tag || disposed) return;
      emit('git.changed', { ws: wid });
      emit('remote.changed', {});
      if (p.from === 'tab') emit('fs.changed', { ws: wid, overflow: true, changes: [] });
      for (const d of Array.isArray(p.done) ? p.done : []) {
        if (d && d.how === 'copy') {
          try { host.notify(srvKeptBothText(d.path, d.by, d.copy), { severity: 'info' }); } catch { /* no host UI */ }
        }
      }
    }));
    offs.push(copy.on('vault', () => { if (!disposed) emit('remote.changed', {}); }));

    /* ------------------------------------------------------------ the status bar's remote item */
    const remoteNow = () => {
      let st = null;
      try { st = copy.edits.status(tag); } catch { st = null; }
      return srvStatusText(st, {
        project: name(), at: tinfo.changed, pc: tinfo.machine && tinfo.machine.name, old: !!tinfo.old, error: st && st.error,
      }, now());
    };
    const remote = {
      get text() { return remoteNow().text; },
      get tooltip() { return remoteNow().tooltip; },
      menu() {
        const items = [];
        if (typeof onPick === 'function') items.push({ label: 'Open Another Project from the Server Copy…', run: () => onPick() });
        items.push({ label: 'Send Changes Now', description: 'to the server copy', run: () => { copy.edits.flush(tag, { timeoutMs: 5000 }).catch(() => {}); } });
        if (typeof onLeave === 'function') items.push({ label: 'Leave the Server Copy', run: () => onLeave() });
        return items;
      },
    };

    const source = {
      kind: 'server',
      caps: [CAPS.FS, CAPS.GIT, CAPS.GIT_READONLY, CAPS.BUFFERS, CAPS.WINDOWS],
      // No 'panel' module: it is the PC's TERMINAL panel (wbterminal.js). The server copy's panel
      // view is srvterm.js (the computers' last saved output), registered by code.js.
      modules: ['palette', 'statusbar', 'scm', 'search'],
      get windowId() { return wid; },
      get window() { return null; },
      get windowKey() { return wid; },
      get workspace() { return { name: name(), folders: [{ name: name(), path: top }], activeFile: null }; },
      get info() { return null; },
      /** The open project: {groupId, tag, top, name}. */
      get server() { return { groupId: gid, tag, top, name: name(), machine: tinfo.machine || null }; },
      device: '',
      views: [],
      remote,
      hostName: () => SRV_HOST_TEXT,
      placeholderText: (flag) => srvFlagText(flag),
      call,
      onEvent,
      title() {
        const count = Math.max(1, (() => { try { return copy.projects().length; } catch { return 1; } })());
        return { windows: true, hasWindow: true, windowLabel: name(), windowCount: count, center: `${name()} — Server copy` };
      },
      switchWindow: () => Promise.resolve().then(() => (typeof onPick === 'function' ? onPick() : null)).catch((err) => {
        try { host.notify(`Could not switch: ${err && err.message ? err.message : String(err)}`, { severity: 'error' }); } catch { /* no host UI */ }
      }),
      start() {
        if (!release) release = copy.watch('open');
        host.renderTitle();
        // "updated 5 min ago" ages: the remote item is read again every minute.
        if (!ticker && typeof setInterval === 'function') ticker = setInterval(() => emit('remote.changed', {}), 60000);
      },
      onShow() {
        host.renderTitle();
        copy.refresh().catch(() => {});
      },
      dispose() {
        disposed = true;
        if (release) { release(); release = null; }
        if (ticker) { clearInterval(ticker); ticker = null; }
        for (const off of offs.splice(0)) { try { off(); } catch { /* ignore */ } }
        listeners.clear();
      },
    };
    return source;
  };
}
