// Workbench source "this machine's own backend" (blueprint §3, backend adapter). The workbench
// modules keep calling the method names they already use (wb.call / wb.onVsc); this adapter maps
// them onto the agent's native namespaces (PROTOCOL §4.1, §10).
//
// Without a folder (info null): the terminal shim on the existing pty.* RPC:
//   terminals.list            → pty.list            (every terminal of the machine)
//   terminals.create {cwd?, cols?, rows?, profile?, shell?} → pty.create {cwd, cols, rows, profile:"claude", shell}
//   terminals.dispose {tid}   → pty.kill {id}        (a dormant terminal is removed)
//   terminals.rename {tid,…}  → pty.rename {id, title}; {tid, reset:true} → pty.rename {id, reset:true}
//                               ("Reset name", hosts with the feature `ptyTitle`)
//   terminals.restore {tid}   → pty.restore {id}     (pty2: restart a terminal ended by a reboot)
//   terminals.procs {tid}     → pty.procs {id}       (pty2: {busy, programs, claude})
//   terminals.policy {restoreAfterRestart?} → pty.policy (pty2: read or set "all" | "ask")
//   terminals.show            → no-op
//   diagnostics.list          → [] (answered locally)
//   everything else           → E_UNSUPPORTED
//
// With a folder (info = its WorkspaceInfo, PROTOCOL §10.7), every call carries its `ws`:
//   fs.* · git.* · buffer.* · sync.* · workspace.info → the same method with {...p, ws}
//   terminals.list            → pty.list {ws}                (this folder's terminals)
//   terminals.create          → pty.create {ws, cwd?, title?, cols?, rows?, profile?, shell?} (p.ws: another
//                               folder of the PC, a worktree of this repository)
//   terminals.restore / procs / policy, dispose, rename → as without a folder
//   terminals.others          → pty.list {} minus this folder's, + {ws, wsName}
//   terminals.assign {tid}    → pty.assign {id, ws}          ("Move to this Folder")
//   diagnostics.list / commands.list → []; editor.active → null; editor.open / commands.run → E_UNSUPPORTED
// Events: pty.changed → terminals.changed {terminals, others}; fs.changed, git.changed,
// state.changed, buffer.changed, sync.changed, sync.auto and workspace.changed are passed through for this folder only
// (workspace.changed {reason:"recent"} without ws — the PC's Recent list and presence — is not).
// Each (re)connect, and each features.changed that lists `workspace` (the file services came back
// while /ws stayed up), calls workspace.info again: that rejoins the folder's room on the PC.
//
// With the option `switcher` (the Code tab's Mirror, spec C): the title bar shows the switcher
// (CAPS.WINDOWS) with the folder's name (or 'No Folder'), and switchWindow() opens switcher.pick()
// (the PC's folders, Open Folder… and the VS Code windows). A rejected pick is shown as an error.
//
// No DOM access (the agent's unit tests import this file in Node).

import { CAPS, unsupported } from './source.js';
import { loadRecent, folderName } from './folders.js';
import { sessionLabel, sessionTooltip } from '../termseq.js';

/**
 * pty.list session → the terminal shape of terminals.list (tid = the pty id). The pty2 fields
 * (PROTOCOL §10.17) are null / false on an older PC.
 * name = sessionLabel(s): the user's name, else the running program's title (OSC 0/2), else the
 * title or shell. userTitle is the user's own name ('' when none). A host without the title fields
 * gives name = title, as before.
 */
export function terminalOfSession(s) {
  const obj = (v) => (v && typeof v === 'object' ? v : null);
  return {
    tid: s.id,
    ptyId: s.id,
    pty: true,              // a durable terminal of the machine (shown with the agent PTY view)
    isMirror: false,
    name: sessionLabel(s),
    userTitle: s.titleSet === true && typeof s.title === 'string' ? s.title : '',
    titleSet: s.titleSet === true,
    programTitle: typeof s.programTitle === 'string' && s.programTitle ? s.programTitle : null,
    tooltip: sessionTooltip(s),
    pid: s.pid || null,
    cwd: s.cwd || '',
    shell: s.shell || '',
    exited: !!s.exited,
    exitCode: s.exitCode ?? null,
    createdAt: s.createdAt || null,
    inVscode: !!s.mirror,   // also mirrored in a VS Code window
    ws: typeof s.ws === 'string' && s.ws ? s.ws : null, // the folder it belongs to (PROTOCOL §10.11)
    uid: typeof s.uid === 'string' && s.uid ? s.uid : null,      // the shell's identity (never changes)
    startedAt: Number.isFinite(s.startedAt) ? s.startedAt : null, // the current process (set again by Restart)
    dormant: obj(s.dormant),   // ended by a reboot: {endedAt, reason, restorable, lastCwd, claude}
    restored: obj(s.restored), // brought back by Restart: {endedAt, at, reason}
    size: obj(s.size),         // {cols, rows, owner}
    profile: s.profile === 'claude' ? 'claude' : 'shell',
    busy: !!s.busy,
  };
}

/**
 * Timeouts of the forwarded calls (ms). The engine's own svc timeout is 30 s, 70 s for git.*; for
 * sync.* 150 s (upload, apply, undo, import, auto), 60 s (status, preview), else 30 s. The
 * workbench waits 10 s longer than the engine (M4 §4.1).
 */
export function callTimeout(m) {
  if (m === 'sync.upload' || m === 'sync.apply' || m === 'sync.undo' || m === 'sync.import') return 160000;
  if (m === 'sync.auto') return 160000;
  if (m === 'sync.status' || m === 'sync.preview') return 70000;
  if (typeof m === 'string' && m.startsWith('sync.')) return 40000;
  if (m === 'fs.search') return 25000;
  if (m === 'fs.blob' || m === 'git.blob') return 60000; // a part of a picture on a slow connection
  if (m === 'git.commit') return 45000;
  if (m === 'git.stage' || m === 'git.unstage' || m === 'git.discard') return 65000;
  // The network calls of the Graph toolbar take up to 60 s on the PC (engine: 70 s).
  if (m === 'git.fetch' || m === 'git.pull' || m === 'git.push' || m === 'git.sync') return 75000;
  if (m === 'git.log' || m === 'git.commitChanges') return 40000;
  return 30000;
}

const FORWARD_NS = /^(?:fs|git|buffer|sync)\.[A-Za-z]+$/;
const ROOM_EVENTS = new Set(['fs.changed', 'git.changed', 'state.changed', 'buffer.changed', 'sync.changed', 'sync.auto', 'workspace.changed']);
const RECENT_TTL_MS = 10000;

/** WorkspaceInfo → the {name, folders} shape the workbench modules read (wb.workspace). */
function workspaceOf(info) {
  const roots = info && Array.isArray(info.roots) ? info.roots.filter((r) => typeof r === 'string') : [];
  const folders = info && Array.isArray(info.folders) && info.folders.length
    ? info.folders.filter((f) => f && typeof f.path === 'string').map((f) => ({ name: String(f.name || folderName(f.path)), path: f.path }))
    : roots.map((path) => ({ name: folderName(path), path }));
  return { name: (info && info.name) || (folders[0] && folders[0].name) || '', folders, activeFile: null };
}

/**
 * createWorkspaceSource({name?, views?, info?, device?, onOpenFolder?, switcher?}) → source factory (source.js).
 *   name          the machine's display name (string or () => string; command center)
 *   views         side views shown while there is no folder (welcome.js / folders.js noFolderViews)
 *   info          the open folder's WorkspaceInfo, or null for a window without a folder
 *   device        this device's display name (a label; exposed as source.device)
 *   onOpenFolder  what "Open Folder" does (exposed as source.openFolder)
 *   switcher      {pick() → Promise, label?() → string, count?() → number}: the title bar's switcher
 *                 (Switch Folder or Window). label: the button's text (default: the folder's name, or
 *                 'No Folder'); count: the number shown beside it when above 1 (default 0: none).
 *                 Without it there is no switcher (CAPS.WINDOWS is not advertised).
 */
export function createWorkspaceSource({ name, views, info = null, device = '', onOpenFolder, switcher } = {}) {
  const sw = switcher && typeof switcher === 'object' && typeof switcher.pick === 'function' ? switcher : null;
  return (host) => {
    const { conn } = host;
    const machineName = () => {
      const n = typeof name === 'function' ? name() : name;
      return n || (conn.info && conn.info.hostname) || 'This PC';
    };
    const hasFolder = !!(info && typeof (info.ws || info.id) === 'string' && (info.ws || info.id));
    const ws = hasFolder ? String(info.ws || info.id) : null;
    let current = hasFolder ? info : null;
    let workspace = hasFolder ? workspaceOf(info) : { name: '', folders: [] };
    const offs = [];
    let disposed = false;

    /* ------------------------------------------------------------ names of other folders */
    const wsNames = new Map(); // ws → folder name (from workspace.recent)
    let recentAt = 0;
    let recentLoading = null;
    function refreshNames(force = false) {
      if (!hasFolder) return Promise.resolve();
      if (recentLoading) return recentLoading;
      if (!force && Date.now() - recentAt < RECENT_TTL_MS) return Promise.resolve();
      recentLoading = loadRecent(conn, 50).then((list) => {
        recentAt = Date.now();
        for (const e of list) wsNames.set(e.ws, String(e.name || folderName(e.roots && e.roots[0]) || e.ws));
      }).catch(() => { recentAt = Date.now(); }).finally(() => { recentLoading = null; });
      return recentLoading;
    }
    const wsNameOf = (id) => (id ? (id === ws ? workspace.name : wsNames.get(id) || null) : null);
    const otherOf = (s) => ({
      ...terminalOfSession(s), ws: s.ws || null, wsName: wsNameOf(s.ws || null),
      cwdNow: typeof s.cwdNow === 'string' && s.cwdNow ? s.cwdNow : null, // which worktree it is in (wbterminal.js)
    });

    /* ------------------------------------------------------------ methods */
    const methods = {
      'terminals.list': async () => {
        const list = await conn.request('pty.list', hasFolder ? { ws } : {});
        const all = Array.isArray(list) ? list : [];
        return (hasFolder ? all.filter((s) => s && s.ws === ws) : all).map(terminalOfSession);
      },
      'terminals.create': async (p) => {
        const params = hasFolder ? { ws: p && typeof p.ws === 'string' && p.ws ? p.ws : ws } : {};
        if (p && p.cwd) params.cwd = String(p.cwd);
        if (p && p.name) params.title = String(p.name);
        if (p && p.cols && p.rows) { params.cols = p.cols | 0; params.rows = p.rows | 0; }
        if (p && p.profile === 'claude') params.profile = 'claude';
        // A shell from the New Terminal menu (pty.shells path); none = the PC's default shell.
        if (p && typeof p.shell === 'string' && p.shell.trim()) params.shell = p.shell.trim();
        const s = await conn.request('pty.create', params, { timeout: 25000 });
        return { tid: s && s.id, ptyId: s && s.id, session: s };
      },
      'terminals.restore': async (p) => {
        const s = await conn.request('pty.restore', { id: String(p && p.tid) }, { timeout: 30000 });
        return s ? terminalOfSession(s) : null;
      },
      'terminals.procs': (p) => conn.request('pty.procs', { id: String(p && p.tid) }),
      'terminals.policy': (p) => conn.request('pty.policy',
        p && (p.restoreAfterRestart === 'all' || p.restoreAfterRestart === 'ask') ? { restoreAfterRestart: p.restoreAfterRestart } : {}),
      'terminals.dispose': async (p) => {
        await conn.request('pty.kill', { id: String(p && p.tid) });
        return true;
      },
      'terminals.rename': async (p) => {
        const id = String(p && p.tid);
        // "Reset name": the host gives the terminal back its shell name (older hosts ignore `reset`).
        if (p && p.reset === true) await conn.request('pty.rename', { id, reset: true });
        else await conn.request('pty.rename', { id, title: String((p && p.name) || '') });
        return true;
      },
      'terminals.show': async () => null,
      'diagnostics.list': async () => [],
    };
    if (hasFolder) {
      Object.assign(methods, {
        'terminals.others': async () => {
          const list = await conn.request('pty.list', {});
          const others = (Array.isArray(list) ? list : []).filter((s) => s && s.ws !== ws);
          if (others.some((s) => s.ws && !wsNames.has(s.ws))) await refreshNames(true);
          return others.map(otherOf);
        },
        'terminals.assign': async (p) => {
          const id = String((p && (p.tid ?? p.id)) || '');
          const s = await conn.request('pty.assign', { id, ws });
          return s ? terminalOfSession(s) : null;
        },
        'commands.list': async () => [],
        'editor.active': async () => null,
      });
    }

    function call(m, p) {
      const params = p && typeof p === 'object' ? p : {};
      if (hasFolder && (FORWARD_NS.test(m) || m === 'workspace.info')) {
        const r = conn.request(m, { ...params, ws }, { timeout: callTimeout(m) });
        return m === 'workspace.info' ? r.then((i) => { setInfo(i); return i; }) : r;
      }
      const fn = methods[m];
      if (!fn) return Promise.reject(unsupported(m));
      try { return Promise.resolve(fn(params)); } catch (err) { return Promise.reject(err); }
    }

    /* ------------------------------------------------------------ the folder's info */
    function setInfo(next) {
      if (!hasFolder || !next || typeof next !== 'object' || (next.ws && next.ws !== ws)) return;
      const before = JSON.stringify(workspace);
      current = next;
      workspace = workspaceOf(next);
      if (JSON.stringify(workspace) !== before) host.emitWorkspace();
      else host.renderTitle();
    }

    async function rejoin() {
      if (!hasFolder || disposed) return;
      try {
        setInfo(await conn.request('workspace.info', { ws }, { timeout: callTimeout('workspace.info') }));
      } catch (err) {
        console.warn('[wb] workspace.info failed', err && err.message);
      }
    }

    if (hasFolder) {
      // Each reconnect: rejoin the folder's room (events) and pick up a renamed / moved folder.
      offs.push(conn.on('ready', () => { rejoin(); }));
      // The file services can reconnect while /ws stays up (they restarted): rejoin the room then too.
      offs.push(conn.on('features.changed', (p) => {
        const features = p && Array.isArray(p.features) ? p.features : [];
        if (features.includes('workspace')) rejoin();
      }));
      offs.push(conn.on('workspace.changed', (p) => {
        if (!p) return;
        if (p.ws === ws && p.reason === 'info' && p.info) setInfo(p.info);
        if (!p.ws && p.reason === 'recent') recentAt = 0; // folder names may have changed
      }));
    }

    /* ------------------------------------------------------------ events */
    function onEvent(ev, fn) {
      const deliver = (p, label) => {
        try { fn(p, ws); } catch (err) { console.error(`[wb] ${label} handler failed`, err); }
      };
      if (ev === 'terminals.changed') {
        let seq = 0; // the newest pty.changed wins over a late re-send with folder names
        return conn.on('pty.changed', (p) => {
          const my = ++seq;
          const sessions = p && Array.isArray(p.sessions) ? p.sessions : null;
          if (!sessions) { deliver({}, ev); return; }
          if (!hasFolder) { deliver({ terminals: sessions.map(terminalOfSession) }, ev); return; }
          const mine = sessions.filter((s) => s && s.ws === ws);
          const others = sessions.filter((s) => s && s.ws !== ws);
          const unknown = others.filter((s) => s.ws && !wsNames.has(s.ws));
          deliver({ terminals: mine.map(terminalOfSession), others: others.map(otherOf) }, ev);
          if (unknown.length) {
            // Names of other folders arrive with workspace.recent: send the list again with them.
            refreshNames().then(() => {
              if (!disposed && my === seq && unknown.some((s) => wsNames.has(s.ws))) {
                deliver({ terminals: mine.map(terminalOfSession), others: others.map(otherOf) }, ev);
              }
            });
          }
        });
      }
      if (hasFolder && ROOM_EVENTS.has(ev)) {
        return conn.on(ev, (p) => {
          const payload = p && typeof p === 'object' ? p : {};
          // workspace.changed {reason:"recent"} without ws is the PC's Recent list (also every
          // presence change: a device joins or leaves, a terminal is linked, a bell rings). It is
          // not about this folder: Source Control would run git status on each of them.
          if (ev === 'workspace.changed' && !payload.ws && payload.reason === 'recent') return;
          if (!payload.ws || payload.ws === ws) deliver(payload, ev);
        });
      }
      return () => {};
    }

    /* ------------------------------------------------------------ shared state document */
    const state = hasFolder ? {
      load: () => conn.request('state.get', { ws }, { timeout: 30000 }),
      patch: (set, del) => {
        const p = { ws };
        if (set && typeof set === 'object' && Object.keys(set).length) p.set = set;
        if (Array.isArray(del) && del.length) p.del = del;
        return conn.request('state.patch', p, { timeout: 30000 });
      },
      onChanged: (fn) => conn.on('state.changed', (p) => {
        if (p && p.ws === ws) { try { fn(p); } catch (err) { console.error('[wb] state.changed handler failed', err); } }
      }),
    } : undefined;

    const caps = hasFolder
      ? [CAPS.PTY, CAPS.TERMINALS, CAPS.FS, CAPS.GIT, CAPS.DIAGNOSTICS, CAPS.STATE, CAPS.BUFFERS]
      : [CAPS.PTY, CAPS.TERMINALS];
    if (sw) caps.push(CAPS.WINDOWS);

    /** The switcher's label and count (its own functions, when given; a failing one falls back). */
    const swLabel = () => {
      let l = '';
      try { l = typeof sw.label === 'function' ? sw.label() : ''; } catch { l = ''; }
      return (typeof l === 'string' && l) || (hasFolder ? workspace.name || ws : 'No Folder');
    };
    const swCount = () => {
      let n = 0;
      try { n = typeof sw.count === 'function' ? Number(sw.count()) : 0; } catch { n = 0; }
      return Number.isFinite(n) && n > 0 ? Math.floor(n) : 0;
    };

    const source = {
      kind: 'workspace',
      caps,
      get windowId() { return ws; },
      get window() { return null; },
      get windowKey() { return ws ? `ws:${ws}` : ''; },
      get workspace() { return workspace; },
      /** The open folder's WorkspaceInfo (live: workspace.changed / rejoin), or null. */
      get info() { return current; },
      device: typeof device === 'string' ? device : '',
      openFolder: typeof onOpenFolder === 'function' ? onOpenFolder : undefined,
      views: hasFolder ? [] : (Array.isArray(views) ? views : []),
      call,
      onEvent,
      title() {
        const machine = machineName();
        const center = hasFolder ? `${workspace.name || ws} — ${machine}` : machine;
        const shown = conn.online ? center : `${center} (offline)`;
        if (!sw) return { windows: false, center: shown };
        return { windows: true, hasWindow: hasFolder, windowLabel: swLabel(), windowCount: swCount(), center: shown };
      },
      start() { host.renderTitle(); if (hasFolder) refreshNames(); },
      onShow() { host.renderTitle(); },
      dispose() {
        disposed = true;
        for (const off of offs.splice(0)) { try { off(); } catch { /* ignore */ } }
      },
    };
    // Without a folder: only the modules that work without one (no folder → no Explorer data,
    // Source Control or Search). With a folder: every module (shell default).
    if (!hasFolder) source.modules = ['palette', 'statusbar', 'wbterminal'];
    if (state) source.state = state;
    if (sw) {
      // The title bar's switcher: its errors are shown, never thrown into the click handler.
      source.switchWindow = () => Promise.resolve().then(() => sw.pick()).catch((err) => {
        try { host.notify(`Could not switch: ${err && err.message ? err.message : String(err)}`, { severity: 'error' }); } catch { /* no host UI */ }
      });
    }
    return source;
  };
}
