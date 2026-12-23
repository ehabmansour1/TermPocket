// Workbench source "this machine's own backend" (blueprint §3, backend adapter). The workbench
// modules keep calling the method names they already use (wb.call / wb.onVsc); this adapter maps
// them onto the agent's native namespaces.
//
// M1 subset (no folder yet): the terminal shim on the existing pty.* RPC (PROTOCOL §4.1):
//   terminals.list            → pty.list            (every terminal of the machine)
//   terminals.create {cwd?}   → pty.create {cwd, cols, rows}
//   terminals.dispose {tid}   → pty.kill {id}
//   terminals.rename {tid,…}  → pty.rename {id, title}
//   terminals.show            → no-op
//   diagnostics.list          → [] (answered locally)
//   everything else           → E_UNSUPPORTED
// Events: pty.changed → terminals.changed {terminals}.
// From M2 the same adapter adds fs.* / git.* / workspace.* / state.* with a `ws` parameter.

import { CAPS, unsupported } from './source.js';

/** pty.list session → the terminal shape of terminals.list (tid = the pty id). */
export function terminalOfSession(s) {
  return {
    tid: s.id,
    ptyId: s.id,
    pty: true,              // a durable terminal of the machine (shown with the agent PTY view)
    isMirror: false,
    name: s.title || s.id,
    pid: s.pid || null,
    cwd: s.cwd || '',
    shell: s.shell || '',
    exited: !!s.exited,
    exitCode: s.exitCode ?? null,
    createdAt: s.createdAt || null,
    inVscode: !!s.mirror,   // also mirrored in a VS Code window
  };
}

/**
 * createWorkspaceSource({ name?: () => string, views?: object[] }) → source factory (source.js).
 * `name` is the machine's display name (command center), `views` side views shown while there is
 * no folder (welcome.js noFolderViews).
 */
export function createWorkspaceSource({ name, views } = {}) {
  return (host) => {
    const { conn } = host;
    const machineName = () => {
      const n = typeof name === 'function' ? name() : name;
      return n || (conn.info && conn.info.hostname) || 'This PC';
    };

    const methods = {
      'terminals.list': async () => {
        const list = await conn.request('pty.list');
        return (Array.isArray(list) ? list : []).map(terminalOfSession);
      },
      'terminals.create': async (p) => {
        const params = {};
        if (p && p.cwd) params.cwd = String(p.cwd);
        if (p && p.name) params.title = String(p.name);
        if (p && p.cols && p.rows) { params.cols = p.cols | 0; params.rows = p.rows | 0; }
        const s = await conn.request('pty.create', params, { timeout: 25000 });
        return { tid: s && s.id, ptyId: s && s.id, session: s };
      },
      'terminals.dispose': async (p) => {
        await conn.request('pty.kill', { id: String(p && p.tid) });
        return true;
      },
      'terminals.rename': async (p) => {
        await conn.request('pty.rename', { id: String(p && p.tid), title: String((p && p.name) || '') });
        return true;
      },
      'terminals.show': async () => null,
      'diagnostics.list': async () => [],
    };

    return {
      kind: 'workspace',
      caps: [CAPS.PTY, CAPS.TERMINALS],
      // No folder in M1: no window / workspace id, so the folder-based modules stay idle.
      get windowId() { return null; },
      get window() { return null; },
      get windowKey() { return ''; },
      get workspace() { return { name: '', folders: [] }; },
      modules: ['palette', 'statusbar', 'wbterminal'],
      views: Array.isArray(views) ? views : [],
      call(m, p) {
        const fn = methods[m];
        if (!fn) return Promise.reject(unsupported(m));
        try { return Promise.resolve(fn(p || {})); } catch (err) { return Promise.reject(err); }
      },
      onEvent(ev, fn) {
        if (ev !== 'terminals.changed') return () => {};
        return conn.on('pty.changed', (p) => {
          const sessions = p && Array.isArray(p.sessions) ? p.sessions : null;
          try { fn(sessions ? { terminals: sessions.map(terminalOfSession) } : {}, null); } catch (err) { console.error('[wb] terminals.changed handler failed', err); }
        });
      },
      title() {
        return { windows: false, center: conn.online ? machineName() : `${machineName()} (offline)` };
      },
      start() { host.renderTitle(); },
      onShow() { host.renderTitle(); },
    };
  };
}
