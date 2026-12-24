// Folders of a PC for the clients that open them without VS Code (PROTOCOL §10.7 / §10.8): the
// remote folder picker (fs.roots + fs.list {dirsOnly}), Recent, Clone, removing a folder with its
// terminals (endFolder: the switchers' X), and the side views the PWA's workbench shows while no
// folder is open. Used by backend.js, welcome.js and switcher.js (desktop) and code.js (PWA).
//
// No DOM access at import time (the agent's unit tests import backend.js, and with it this file, in
// Node). Remote strings (folder names, paths) are only ever set as textContent.

import { sessionLabel } from '../termseq.js';

const errText = (err) => (err && err.message) || (typeof err === 'string' ? err : String(err || 'Unknown error'));

/* ------------------------------------------------------------------ paths */

const sepOf = (p) => (/\\/.test(p) || /^[A-Za-z]:/.test(p) ? '\\' : '/');

/** `dir` + `name` with the separator `dir` uses. */
export function joinFolder(dir, name) {
  const d = String(dir || '');
  const sep = sepOf(d);
  return d.endsWith('\\') || d.endsWith('/') ? `${d}${name}` : `${d}${sep}${name}`;
}

/** The parent folder of `path`, or null at the top (a drive, `/`, or a UNC share). */
export function parentFolder(path) {
  const p = String(path || '');
  if (/^\\\\[^\\]+\\[^\\]+\\?$/.test(p)) return null; // \\server\share
  const trimmed = p.replace(/[\\/]+$/, '');
  if (!trimmed || /^[A-Za-z]:$/.test(trimmed)) return null;
  const i = Math.max(trimmed.lastIndexOf('/'), trimmed.lastIndexOf('\\'));
  if (i < 0) return null;
  const d = trimmed.slice(0, i);
  if (/^[A-Za-z]:$/.test(d)) return `${d}\\`;
  if (!d) return '/';
  if (/^\\\\[^\\]+$/.test(d)) return null; // \\server
  return d;
}

/** The last segment of a path ("C:" for a drive root). */
export function folderName(path) {
  const t = String(path || '').replace(/[\\/]+$/, '');
  const i = Math.max(t.lastIndexOf('/'), t.lastIndexOf('\\'));
  return (i >= 0 ? t.slice(i + 1) : t) || t || String(path || '');
}

/* ------------------------------------------------------------------ workspace calls */

/** workspace.open {path} → WorkspaceInfo (opens the folder on the PC, joins its room). */
export function openWorkspace(conn, path) {
  return conn.request('workspace.open', { path: String(path) }, { timeout: 30000 });
}

/** workspace.recent → RecentEntry[] (newest first; [] when the answer is not a list). */
export async function loadRecent(conn, max = 20) {
  const list = await conn.request('workspace.recent', { max: Math.min(50, Math.max(1, max | 0 || 20)) }, { timeout: 15000 });
  return Array.isArray(list) ? list.filter((e) => e && typeof e.ws === 'string') : [];
}

/** workspace.forget {ws}: removes a folder from Recent (its tabs and backups stay). */
export function forgetWorkspace(conn, ws) {
  return conn.request('workspace.forget', { ws: String(ws) }, { timeout: 15000 });
}

/** A pty.kill error of a session that is already gone (it ended, or another device removed it). */
function goneError(err) {
  const code = err && typeof err.code === 'string' ? err.code : '';
  if (code === 'E_NOSESSION' || code === 'E_NOTFOUND' || code === 'E_NOENT') return true;
  return /no such session|not found|unknown session|already exited/i.test(errText(err));
}

/** `"a", "b" and "c"` (at most 3 names, then "and N more"). */
function nameList(names) {
  const q = names.slice(0, 3).map((n) => `"${n}"`);
  if (names.length > 3) q.push(`${names.length - 3} more`);
  return q.length > 1 ? `${q.slice(0, -1).join(', ')} and ${q[q.length - 1]}` : q[0] || '';
}

/**
 * Remove a folder from its PC's list and end its terminals; asks first only when one is busy
 * (spec P3: the X of a folder row in the switchers of the PWA and the desktop app).
 *   call(m, p, opts?) → Promise   RPC to the PC that owns ws (conn.request-like)
 *   ws                            the folder's id
 *   name                          its name (the question)
 *   dialog({message, detail, buttons}) → Promise<index>   base.js dialog (the last button is Cancel)
 * Steps: pty.list {ws} (the folder's sessions that have not exited); one of them busy → the
 * question ['End Terminals and Remove', 'Cancel']; pty.kill {id} for each (a session that is gone
 * already is ignored; another error stops here and is thrown); workspace.forget {ws}.
 * → true when removed, false when the user cancelled. Throws when an RPC fails (workspace.forget,
 * pty.list, a kill). The caller shows "no folder" when it was the window's current folder.
 */
export async function endFolder({ call, ws, name, dialog } = {}) {
  if (typeof call !== 'function') throw new Error('endFolder: call is required');
  const id = typeof ws === 'string' ? ws.trim() : '';
  if (!id) throw new Error('endFolder: ws is required');
  const label = String(name || '').trim() || 'this folder';
  const list = await call('pty.list', { ws: id }, { timeout: 15000 });
  const sessions = (Array.isArray(list) ? list : [])
    .filter((s) => s && typeof s === 'object' && s.ws === id && !s.exited && s.id != null);
  const busy = sessions.filter((s) => s.busy === true);
  if (busy.length) {
    const n = sessions.length;
    const names = busy.map((s) => sessionLabel(s));
    const detail = busy.length === 1
      ? `A program is still running in ${nameList(names)}. It will be stopped.`
      : `Programs are still running in ${nameList(names)}. They will be stopped.`;
    if (typeof dialog !== 'function') return false; // cannot ask: nothing is ended
    const choice = await dialog({
      message: `End ${n} terminal${n === 1 ? '' : 's'} of "${label}"?`,
      detail,
      buttons: ['End Terminals and Remove', 'Cancel'],
    });
    if (choice !== 0) return false;
  }
  for (const s of sessions) {
    try {
      await call('pty.kill', { id: String(s.id) }, { timeout: 15000 });
    } catch (err) {
      if (!goneError(err)) throw err;
    }
  }
  await call('workspace.forget', { ws: id }, { timeout: 15000 });
  return true;
}

/* ------------------------------------------------------------------ remote folder picker */

/**
 * pickRemoteFolder({conn, quickPick, notify, title?, chooseLabel?}) → Promise<string|null>: a folder
 * of the PC the connection goes to, browsed step by step: fs.roots first, then fs.list {path,
 * dirsOnly:true} with "⬆ ..", "✓ Open this folder" (chooseLabel; the phone's picker keys on its ✓)
 * and the subfolders. null when cancelled.
 * quickPick(items, {placeholder, title}) → the chosen item or null (items: {label, description?,
 * icon?, value}); notify(message, {severity}) reports errors.
 */
export async function pickRemoteFolder({ conn, quickPick, notify, title = 'Open Folder', chooseLabel = '✓ Open this folder' } = {}) {
  const say = (msg) => { try { if (notify) notify(msg, { severity: 'error' }); } catch { /* ignore */ } };
  let path = null; // null: the list of roots
  for (let step = 0; step < 1000; step++) {
    if (path === null) {
      let roots;
      try {
        roots = await conn.request('fs.roots', {}, { timeout: 15000 });
      } catch (err) {
        say(`Could not list the folders of the PC: ${errText(err)}`);
        return null;
      }
      const items = (Array.isArray(roots) ? roots : [])
        .filter((r) => r && typeof r.path === 'string' && r.path)
        .map((r) => ({
          label: String(r.name || r.path), description: r.path,
          icon: r.kind === 'home' ? 'home' : 'folder', value: { go: r.path },
        }));
      if (!items.length) { say('No folders of the PC can be opened from here.'); return null; }
      const it = await quickPick(items, { placeholder: 'Select a folder of the PC', title });
      if (!it) return null;
      if (!it.value) continue;
      path = it.value.go;
      continue;
    }
    let listing;
    try {
      listing = await conn.request('fs.list', { path, dirsOnly: true }, { timeout: 25000 });
    } catch (err) {
      say(`Could not open ${path}: ${errText(err)}`);
      path = parentFolder(path);
      continue;
    }
    const here = (listing && typeof listing.path === 'string' && listing.path) || path;
    const up = parentFolder(here);
    const dirs = (listing && Array.isArray(listing.entries) ? listing.entries : [])
      .filter((e) => e && typeof e.name === 'string' && e.type === 'dir');
    const items = [
      { label: '⬆ ..', description: up || 'All folders of the PC', value: { go: up } },
      { label: chooseLabel, description: here, value: { open: here } },
      ...dirs.map((e) => ({ label: e.name, icon: 'folder', value: { go: joinFolder(here, e.name) } })),
    ];
    if (listing && listing.truncated) {
      items.push({ label: `Only the first ${dirs.length} folders are shown`, description: 'Open a subfolder to see more', value: null });
    }
    const it = await quickPick(items, { placeholder: here, title });
    if (!it) return null;
    if (!it.value) continue;
    if (Object.prototype.hasOwnProperty.call(it.value, 'open')) return it.value.open;
    path = it.value.go;
  }
  return null;
}

/* ------------------------------------------------------------------ clone */

export const CLONE_URL_MAX = 2048;
// The URL is typed into a shell (cmd, PowerShell, zsh): only plain URLs, nothing a shell expands.
const CLONE_URL_RE = /^(https?|ssh|git):\/\/[^\s"'`$;&|<>()%^!,\\]+$/;
const CLONE_SCP_RE = /^[A-Za-z0-9._-]+@[A-Za-z0-9.-]+:[A-Za-z0-9._~/-]+$/;

/** Why `url` cannot be cloned from a terminal (a message), or null when it is fine. */
export function cloneUrlProblem(url) {
  const s = typeof url === 'string' ? url : '';
  if (!s) return 'Enter the URL of a Git repository.';
  if (s.length > CLONE_URL_MAX) return `That URL is too long (at most ${CLONE_URL_MAX} characters).`;
  if (s.startsWith('-')) return 'A repository URL cannot start with "-".';
  // Printable ASCII only: PowerShell treats Unicode quotes and dashes like ' " and -, and splits a
  // word at { } (a script block), so those are refused as well.
  if (!/^[\x21-\x7e]+$/.test(s) || /[{}]/.test(s)) {
    return 'Only plain ASCII URLs can be cloned from here: no spaces, braces or other special characters.';
  }
  // A host (or user) starting with "-" would reach ssh as an option.
  if (/^[a-z+]+:\/\/(?:[^/@]*@)?-/i.test(s) || /^-|@-/.test(s)) return 'The host of a repository URL cannot start with "-".';
  if (CLONE_URL_RE.test(s) || CLONE_SCP_RE.test(s)) return null;
  return 'Use an https://, ssh:// or git:// URL, or user@host:path. Spaces, quotes and $ ; & | < > ( ) % ^ ! , ` \\ are not allowed, because the URL is typed into a terminal.';
}

/** The repository's name from its URL ("repo" for https://host/me/repo.git). */
export function repoName(url) {
  const tail = String(url || '').replace(/[/\\]+$/, '').split(/[/:\\]/).pop() || '';
  return tail.replace(/\.git$/i, '') || 'repository';
}

/** Ask for a repository URL until it is valid or the user cancels (null). */
async function askCloneUrl(quickPick) {
  let typed = '';
  for (;;) {
    const it = await quickPick(async (q) => {
      const v = String(q || '').trim();
      if (!v) return [{ label: 'Type the URL of a Git repository: https://…, ssh://… or user@host:path', value: null }];
      const problem = cloneUrlProblem(v);
      return [problem ? { label: problem, value: null } : { label: `Clone from ${v}`, value: v }];
    }, { placeholder: 'Repository URL', title: 'Clone Repository', value: typed, onType: (v) => { typed = String(v || ''); } });
    if (!it) return null;
    if (typeof it.value === 'string' && !cloneUrlProblem(it.value)) return it.value;
  }
}

/**
 * cloneRepository({conn, quickPick, notify, pickFolder, ws?, onTerminal?}): asks for the URL, then
 * the parent folder (pickFolder() → path|null), then starts `git clone -- <url>` in a new terminal
 * of the PC (pty.create {cwd: parent, ws?} + pty.input). Resolves with the Session, or null when
 * cancelled. onTerminal(session) shows the terminal.
 */
export async function cloneRepository({ conn, quickPick, notify, pickFolder, ws = null, onTerminal } = {}) {
  const url = await askCloneUrl(quickPick);
  if (!url) return null;
  const parent = await pickFolder();
  if (!parent) return null;
  const params = { cwd: String(parent), title: `git clone ${repoName(url)}` };
  if (typeof ws === 'string' && ws) params.ws = ws;
  const s = await conn.request('pty.create', params, { timeout: 30000 });
  if (!s || !s.id) throw new Error('The terminal for the clone could not be started.');
  // Validated above: no character of the URL is special to cmd, PowerShell or zsh.
  await conn.request('pty.input', { id: s.id, d: `git clone -- ${url}\r` });
  try { if (onTerminal) onTerminal(s); } catch (err) { console.warn('[termpocket] clone terminal', err); }
  if (notify) notify('Cloning in a terminal. When the clone finishes, use Open Folder to open it.', { severity: 'info' });
  return s;
}

/* ------------------------------------------------------------------ side views without a folder (PWA) */

/** Tiny DOM builder (text children only). */
function el(tag, props, ...children) {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(props || {})) {
    if (v == null || v === false) continue;
    if (k === 'class') node.className = Array.isArray(v) ? v.filter(Boolean).join(' ') : v;
    else if (k === 'onClick') node.addEventListener('click', v);
    else if (k === 'hidden' || k === 'disabled') node[k] = !!v;
    else node.setAttribute(k, String(v));
  }
  for (const c of children.flat(Infinity)) {
    if (c == null || c === false) continue;
    node.append(c instanceof Node ? c : document.createTextNode(String(c)));
  }
  return node;
}

function linkWelcomeCss() {
  const href = new URL('./welcome.css', import.meta.url).href;
  if ([...document.querySelectorAll('link[rel="stylesheet"]')].some((l) => l.href === href)) return;
  document.head.append(el('link', { rel: 'stylesheet', href }));
}

/** "2 min ago" style age of a timestamp in ms. */
function ago(ts) {
  const n = Number(ts);
  if (!Number.isFinite(n) || n <= 0) return '';
  const s = Math.max(0, Math.round((Date.now() - n) / 1000));
  if (s < 60) return 'just now';
  if (s < 3600) return `${Math.round(s / 60)} min ago`;
  if (s < 86400) return `${Math.round(s / 3600)} h ago`;
  return `${Math.round(s / 86400)} d ago`;
}

/**
 * noFolderViews({openFolder, recent, openRecent, clone?, newRepo?, useVscode?}) → the Explorer and
 * Source Control views of the PWA's workbench while no folder is open: an Open Folder button and
 * the PC's Recent folders. recent() → Promise<RecentEntry[]>, openRecent(ws), openFolder(); clone(),
 * newRepo() and useVscode() add their buttons when given.
 */
export function noFolderViews({ openFolder, recent, openRecent, clone, newRepo, useVscode } = {}) {
  const run = (fn) => { Promise.resolve().then(fn).catch((err) => console.warn('[termpocket] folder action failed', err)); };
  const view = (id, title, icon, order, kb, lines) => ({
    id, title, icon, order, kb,
    mount(container) {
      linkWelcomeCss();
      const list = el('ul', { class: 'tpw-recent-list' });
      const recentBox = el('div', { class: 'tpw-recent', hidden: true }, el('h3', { class: 'tpw-recent-h' }, 'Recent'), list);
      let loading = false;
      async function load() {
        if (loading || typeof recent !== 'function') return;
        loading = true;
        try {
          const items = await recent();
          list.replaceChildren(...(Array.isArray(items) ? items : []).slice(0, 10).map((e) => el('li', null,
            el('button', {
              type: 'button', class: 'tpw-recent-item', title: (e.roots && e.roots[0]) || e.name,
              onClick: () => run(() => openRecent && openRecent(e.ws)),
            },
            el('span', { class: 'tpw-recent-name' }, e.name || folderName(e.roots && e.roots[0])),
            el('span', { class: 'tpw-recent-path' }, (e.roots && e.roots[0]) || ''),
            el('span', { class: 'tpw-recent-meta' }, [e.missing ? 'folder not found' : '', ago(e.lastOpened)].filter(Boolean).join(' · '))))));
          recentBox.hidden = !list.childElementCount;
        } catch (err) {
          recentBox.hidden = true;
          console.warn('[termpocket] workspace.recent failed', err && err.message);
        } finally {
          loading = false;
        }
      }
      container.append(el('div', { class: 'wb-view-message tpw-view' },
        lines.map((t) => el('p', null, t)),
        el('div', { class: 'tpw-view-actions' },
          el('button', { type: 'button', class: 'wb-btn primary', onClick: () => run(() => openFolder && openFolder()) }, 'Open Folder'),
          typeof clone === 'function' ? el('button', { type: 'button', class: 'wb-btn secondary', onClick: () => run(() => clone()) }, 'Clone Repository') : null,
          typeof newRepo === 'function' ? el('button', { type: 'button', class: 'wb-btn secondary', onClick: () => run(() => newRepo()) }, 'New Repository') : null,
          typeof useVscode === 'function' ? el('button', { type: 'button', class: 'wb-btn secondary', onClick: () => run(() => useVscode()) }, 'Use a VS Code Window Instead') : null),
        recentBox));
      load();
      return { show: () => { load(); } };
    },
  });
  return [
    view('explorer', 'Explorer', 'files', 0, 'ctrl+shift+e', [
      'You have not yet opened a folder.',
      'Open a folder of the PC to browse and edit its files.',
    ]),
    view('scm', 'Source Control', 'source-control', 30, 'ctrl+shift+g', [
      'Open a folder to use Source Control.',
    ]),
  ];
}
