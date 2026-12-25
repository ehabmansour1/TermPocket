// The workbench's source: where its windows/folders, files, git and terminals come from. The shell
// (shell.js) talks to exactly one source for its whole life:
//
//   * source-vscode.js  — a VS Code window on the PC, relayed through vsc.call (the PWA's Code tab,
//                         and the desktop app's "Open through a VS Code window");
//   * backend.js        — createWorkspaceSource: the PC's own backend (the durable pty.* terminals of
//                         the machine; with a folder also fs/git/workspace/state/buffer, PROTOCOL §10);
//   * source-server.js  — createServerSource: the server copy of a project (always-on step 3: the
//                         encrypted copy on the relay, edited while every computer is off; Git is
//                         read only there: CAPS.GIT_READONLY).
//
// A source is created by a factory `(host) => source`. The host is what the shell hands it:
//   { conn, vs, app, S(key, def), W(key, value), notify, quickPick,
//     emitWindow(id), emitWorkspace(), renderTitle() }
//
// A source has:
//   kind                       'vscode' | 'workspace' | 'server'
//   caps                       capabilities, read through wb.can(cap) (see CAPS)
//   windowId / window / windowKey / workspace
//                              getters; wb.windowId & co. stay aliases of these, so every
//                              `if (!wb.windowId)` check in the workbench modules keeps working
//   call(m, p) → Promise       the wb.call of the workbench modules
//   onEvent(ev, fn) → off      the wb.onVsc of the workbench modules
//   title() → {windows, windowLabel, windowCount, hasWindow, center}
//                              title bar: the window switcher (only when `windows`) and the command center
//   switchWindow?()            the window switcher's quick pick
//   modules?                   names of the optional workbench modules to load (default: all of C_MODULES)
//   views?                     side bar views that replace the built-in ones (same spec as activity.register)
//   info                       the open folder's WorkspaceInfo (PROTOCOL §10.7) or null (wb.workspaceInfo);
//                              defaults to null
//   state?                     the folder's shared state document (wb.state is built on it):
//                                load() → Promise<{rev, doc}>
//                                patch(set, del) → Promise<{rev}>   (set: {key: value}, del: [key])
//                                onChanged(fn(p)) → off             (p = state.changed {ws, rev, keys, by})
//   hostName?() → string       where the files are, for the editor's texts ("changed on <host>")
//   remote?                    the status bar's remote item: {text, tooltip, menu() → [{label, run}]}
//                              (getters; the event 'remote.changed' says when to read them again)
//   start() · onShow() · dispose()

/** Capabilities a source can advertise (wb.can). */
export const CAPS = Object.freeze({
  VSCODE: 'vscode',           // a VS Code window: commands.*, editor follow, "Show in VS Code"
  WINDOWS: 'windows',         // several windows to switch between (title bar switcher)
  FS: 'fs',                   // files of the open folder (Explorer, Quick Open, Search)
  GIT: 'git',                 // Source Control
  DIAGNOSTICS: 'diagnostics', // Problems
  TERMINALS: 'terminals',     // terminals.* (VS Code shape)
  PTY: 'pty',                 // the machine's durable terminals (pty.*), listed in the terminal panel
  STATE: 'state',             // a shared state document per folder (wb.state: tabs, view state, terminals)
  BUFFERS: 'buffers',         // hot exit: unsaved editor contents backed up on the PC (buffer.*)
  GIT_READONLY: 'gitReadOnly', // git.status / git.show only: no commit, stage, discard, publish, init or graph
});

/** The workbench's Git is read only (the server copy): Source Control shows changes, never acts on them. */
export function gitReadOnly(wb) {
  try { return !!wb && typeof wb.can === 'function' && wb.can(CAPS.GIT_READONLY); } catch { return false; }
}

/** Error for a call the current source does not support (wb.call). */
export function unsupported(m) {
  const err = new Error(`${m} is not available here`);
  err.code = 'E_UNSUPPORTED';
  return err;
}

const noop = () => {};

/**
 * Build the source from a factory (or an already-made object) and fill in the defaults, so the
 * shell can call every member without checks.
 */
export function resolveSource(spec, host) {
  const src = typeof spec === 'function' ? spec(host) : spec;
  if (!src || typeof src !== 'object') throw new Error('workbench: invalid source');
  const caps = new Set(Array.isArray(src.caps) ? src.caps : []);
  const out = src;
  if (!out.kind) out.kind = 'custom';
  out.can = (cap) => caps.has(cap);
  if (typeof out.call !== 'function') out.call = (m) => Promise.reject(unsupported(m));
  if (typeof out.onEvent !== 'function') out.onEvent = () => noop;
  if (typeof out.title !== 'function') out.title = () => ({ windows: false, center: '' });
  for (const k of ['start', 'onShow', 'dispose']) if (typeof out[k] !== 'function') out[k] = noop;
  for (const k of ['windowId', 'window', 'windowKey']) {
    if (!(k in out)) Object.defineProperty(out, k, { get: () => (k === 'windowKey' ? '' : null), enumerable: true });
  }
  if (!('workspace' in out)) Object.defineProperty(out, 'workspace', { get: () => ({ name: '', folders: [] }), enumerable: true });
  if (!('info' in out)) Object.defineProperty(out, 'info', { get: () => null, enumerable: true });
  return out;
}
