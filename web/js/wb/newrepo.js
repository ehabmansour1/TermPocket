// New Repository (local + GitHub): the UI flow of "New Repository…", "Publish to GitHub…" and the
// GitHub token commands, on the services' git.createRepo / git.setIdentity / git.github.* methods
// (PROTOCOL §10.9). Shared by the desktop workbench (apps/desktop/ui/workbench.js), the PWA's
// workbench and the phone's classic Code view (code.js).
//
// The flow is UI-agnostic: each host injects `ui`
//   pick(items, {title, placeholder}) → Promise<item|null>   items: {label, description?, detail?, value}
//                                                              (value null: an info row)
//   text({title, placeholder, value, validate, secret, acceptLabel?, emptyLabel?}) → Promise<string|null>
//   confirm({message, detail, confirmLabel, type}) → Promise<boolean>
//   notify(message, {severity, actions?, timeout?}) → {close()}
//
// No DOM access at import time (the agent's unit tests import this file in Node). Remote strings
// (paths, logins, server messages) are only handed to the hosts' text-only renderers.

import { joinFolder, folderName, pickRemoteFolder } from './folders.js';

/** Every call of this module; the engine gives git.* calls 70 s. */
export const CALL_TIMEOUT_MS = 80000;
export const UPDATE_TEXT = 'Update TermPocket on this PC to create repositories.';
export const GH_LOGIN_CMD = 'gh auth login --hostname github.com --git-protocol https --web';
export const PARENT_TITLE = 'New Repository: Choose Where to Create It';
export const PARENT_CHOOSE_LABEL = '✓ Create the repository in this folder';
export const DESCRIPTION_MAX = 300;

const TOKEN_DETAIL = 'Create a token on github.com › Settings › Developer settings: a fine-grained token with Administration and Contents set to Read and write, or a classic token with the repo scope. TermPocket keeps it in this PC\'s keychain and uses it only to create repositories and push them.';
const LATER_TEXT = 'You can publish it later: Source Control › Publish to GitHub…';

const errText = (err) => (err && err.message) || (typeof err === 'string' ? err : String(err || 'Unknown error'));
const codeOf = (err) => (err && typeof err.code === 'string' ? err.code : '');
const isNoMethod = (err) => codeOf(err) === 'E_NOMETHOD';
const req = (conn, m, p) => conn.request(m, p, { timeout: CALL_TIMEOUT_MS });
const str = (v) => (typeof v === 'string' ? v : v == null ? '' : String(v));
const looksWindows = (p) => /^[A-Za-z]:|^\\\\/.test(str(p));

/** "a sentence" → "A sentence." (server texts start lower-case and have no final stop). */
function sentence(s) {
  const t = str(s).trim();
  if (!t) return '';
  const c = t[0].toUpperCase() + t.slice(1);
  return /[.!?…]$/.test(c) ? c : `${c}.`;
}

/* ------------------------------------------------------------------ support per PC */

// conn → the conn.info of the session that answered E_NOMETHOD (a new session asks again).
const unsupported = new WeakMap();
function noteNoMethod(conn) {
  if (conn && typeof conn === 'object') unsupported.set(conn, conn.info);
}
/**
 * False once the PC answered E_NOMETHOD to one of these methods in this session (an older
 * TermPocket there): the entry points hide themselves. Unknown counts as supported.
 */
export function repoSupported(conn) {
  if (!conn || typeof conn !== 'object') return false;
  return !(unsupported.has(conn) && unsupported.get(conn) === conn.info);
}

/* ------------------------------------------------------------------ rules and texts */

const NAME_RE = /^[A-Za-z0-9._-]{1,100}$/;
const RESERVED_RE = /^(?:con|prn|aux|nul|com[1-9]|lpt[1-9])$/i;

/** Why `name` cannot name a repository (the services' rules and texts, PROTOCOL §10.9), or null. */
export function repoNameProblem(name) {
  const s = str(name);
  if (!s) return 'Enter a name for the repository.';
  if (!NAME_RE.test(s)) return 'use only letters, digits, \'.\', \'-\' and \'_\' (at most 100 characters)';
  // The services' order: the characters, then the ending ('.' and '..' end with '.'), then the base.
  if (s.endsWith('.') || /\.git$/i.test(s)) return 'a repository name cannot end with .git or .';
  const base = s.split('.')[0];
  if (RESERVED_RE.test(base)) return `"${base}" is reserved on Windows: choose another name`;
  return null;
}

/** The description as the services keep it: trimmed, control characters → spaces. */
export function cleanDescription(text) {
  return str(text).replace(/[\u0000-\u001f\u007f-\u009f]/g, ' ').trim();
}
function descriptionProblem(text) {
  return cleanDescription(text).length > DESCRIPTION_MAX ? `The description is too long (at most ${DESCRIPTION_MAX} characters).` : null;
}

/** git.setIdentity's rules (name: 1–100 characters; email: one @, no spaces or < >). */
export function identityNameProblem(name) {
  const s = str(name).trim();
  if (!s) return 'Enter your name.';
  if (s.length > 100) return 'At most 100 characters.';
  if (/[\u0000-\u001f\u007f]/.test(s)) return 'The name cannot contain control characters.';
  return null;
}
export function emailProblem(email) {
  const s = str(email).trim();
  if (!s) return 'Enter your email address.';
  if (s.length < 3 || s.length > 254 || (s.match(/@/g) || []).length !== 1 || /[\s<>\u0000-\u001f\u007f]/.test(s)) {
    return 'Enter an email address such as name@example.com.';
  }
  return null;
}
/** A GitHub token (the services accept [A-Za-z0-9_]{20,255}). */
export function tokenProblem(token) {
  const s = str(token).trim();
  if (!s) return 'Paste a GitHub token.';
  if (!/^[A-Za-z0-9_]{20,255}$/.test(s)) return 'A GitHub token has only letters, digits and _ (20 to 255 characters).';
  return null;
}

const GITIGNORES = [['node', 'Node.js'], ['python', 'Python'], ['rust', 'Rust'], ['go', 'Go'], ['java', 'Java'], ['dotnet', '.NET']];
const gitignoreName = (id) => (GITIGNORES.find(([k]) => k === id) || [null, id])[1];

/** Step 2 (start files): value = {readme, gitignore}. */
export function filesItems() {
  return [
    { label: 'README.md', description: 'recommended', value: { readme: true, gitignore: 'none' } },
    ...GITIGNORES.map(([id, name]) => ({ label: `README.md and .gitignore for ${name}`, value: { readme: true, gitignore: id } })),
    { label: 'No files (an empty first commit)', value: { readme: false, gitignore: 'none' } },
  ];
}

/**
 * Step 3 (GitHub) for a git.github.status answer. value: {github: 'private'|'public'|null} (null:
 * only on this PC), {action: 'signin'|'token'|'check'}, or null (an info row). `terminal`: the host
 * can open a terminal of the PC (no "Sign in with GitHub CLI…" without one).
 */
export function githubItems(status, { terminal = true } = {}) {
  const st = status && typeof status === 'object' ? status : { state: 'none' };
  const only = { label: 'Only on this PC', value: { github: null } };
  const check = { label: 'Check again', value: { action: 'check' } };
  const token = (description) => ({ label: 'Add a GitHub token…', description, value: { action: 'token' } });
  const info = st.message ? [{ label: sentence(st.message), value: null }] : [];
  switch (st.state) {
    case 'ready': {
      const login = str(st.login) || 'your account';
      return [
        { label: 'Also create a private repository on GitHub', description: st.via === 'token' ? `as ${login} with a token` : `as ${login} via GitHub CLI`, value: { github: 'private' } },
        { label: 'Also create a public repository on GitHub', description: 'anyone can see it', value: { github: 'public' } },
        only,
      ];
    }
    case 'signin':
      return [
        only,
        terminal ? { label: 'Sign in with GitHub CLI…', description: 'runs gh auth login in a terminal of the PC', value: { action: 'signin' } } : null,
        token(terminal ? undefined : 'or run gh auth login in a terminal of the PC'),
        check,
      ].filter(Boolean);
    case 'offline':
      return [only, check, ...info];
    case 'error':
      return [only, check, token(), ...info];
    default: // 'none'
      return [only, token('or install GitHub CLI and run gh auth login'), check];
  }
}

/**
 * The confirmation of step 4: plan = {name, path, files: {readme, gitignore}, github:
 * 'private'|'public'|null, login} → {message, detail, confirmLabel, type}.
 */
export function planSummary(plan) {
  const p = plan || {};
  const f = p.files || {};
  const files = [];
  if (f.readme) files.push('README.md');
  if (f.gitignore && f.gitignore !== 'none') files.push(`.gitignore (${gitignoreName(f.gitignore)})`);
  const full = `${str(p.login) || 'you'}/${str(p.name)}`;
  const gh = p.github === 'private' ? `GitHub: ${full}, private`
    : p.github === 'public' ? `GitHub: ${full}, public: anyone on the internet can see it and its files`
      : 'GitHub: not created';
  return {
    message: `Create the repository "${str(p.name)}"?`,
    detail: [`Folder: ${str(p.path)}`, `Files: ${files.length ? files.join(', ') : 'none (empty first commit)'}`, gh].join('\n'),
    confirmLabel: p.github === 'private' ? 'Create Private Repository' : p.github === 'public' ? 'Create Public Repository' : 'Create Repository',
    type: p.github === 'public' ? 'warning' : 'info',
  };
}

const GH_HINTS = {
  E_GH_OFFLINE: 'Check the PC\'s internet connection, then Retry.',
  E_GH_EXISTS: 'Choose another name for GitHub (the folder keeps its name).',
  E_GH_NONE: 'Install GitHub CLI and run gh auth login, or add a GitHub token.',
};

/**
 * What the UI does with an error of these methods → {message, retry}: retry 'name' (ask the name
 * again), 'nested' (confirm, then nested: true), 'identity' (set the name and email), 'github'
 * (a GitHub step failed) or null. opts.via: 'gh'|'token' (the E_GH_AUTH hint).
 */
export function errorAdvice(err, { via = null } = {}) {
  const code = codeOf(err);
  const msg = errText(err);
  if (code === 'E_NOMETHOD') return { message: UPDATE_TEXT, retry: null };
  if (code === 'E_EXISTS' || code === 'E_BADPARAM') return { message: sentence(msg), retry: 'name' };
  if (code === 'E_INREPO') return { message: sentence(msg), retry: 'nested' };
  if (code === 'E_GIT_IDENTITY') return { message: sentence(msg), retry: 'identity' };
  if (code === 'E_GH_AUTH') {
    return { message: `${sentence(msg)} ${via === 'token' ? 'Add a new token.' : 'Run gh auth login in a terminal of the PC, or add a token.'}`, retry: 'github' };
  }
  if (GH_HINTS[code]) return { message: `${sentence(msg)} ${GH_HINTS[code]}`, retry: 'github' };
  if (/^E_GH/.test(code) || (err && err.data && err.data.created)) return { message: sentence(msg), retry: 'github' };
  return { message: msg, retry: null };
}

/* ------------------------------------------------------------------ helpers for the hosts */

/** pickParent for a PC browsed through its services (fs.roots / fs.list). */
export function remoteParentPicker({ conn, quickPick, notify }) {
  return () => pickRemoteFolder({ conn, quickPick, notify, title: PARENT_TITLE, chooseLabel: PARENT_CHOOSE_LABEL });
}

/** A new terminal of the PC in `cwd` with `cmd` typed into it (as Clone does) → the Session. */
export async function startTerminal(conn, cmd, { cwd, ws = null, title = 'GitHub sign-in' } = {}) {
  const params = { title };
  if (str(cwd)) params.cwd = str(cwd);
  if (typeof ws === 'string' && ws) params.ws = ws;
  const s = await conn.request('pty.create', params, { timeout: 30000 });
  if (!s || !s.id) throw new Error('The terminal could not be started.');
  await conn.request('pty.input', { id: s.id, d: `${cmd}\r` });
  return s;
}

/** Only links to github.com are opened. */
export const isGitHubUrl = (url) => typeof url === 'string' && url.startsWith('https://github.com/') && !/[\s"'<>\\]/.test(url);

/* ------------------------------------------------------------------ the flows */

/** git.github.status → the answer; a failure other than E_NOMETHOD becomes {state:'error'}. */
async function loadStatus(conn, refresh) {
  try {
    const s = await req(conn, 'git.github.status', refresh ? { refresh: true } : {});
    if (s && typeof s === 'object' && typeof s.state === 'string') return s;
    return { state: 'error', via: null, login: null, message: 'The PC gave no answer about GitHub.' };
  } catch (err) {
    if (isNoMethod(err)) throw err;
    return { state: 'error', via: null, login: null, message: errText(err) };
  }
}

function stopOld(conn, ui) {
  noteNoMethod(conn);
  try { ui.notify(UPDATE_TEXT, { severity: 'error' }); } catch { /* ignore */ }
  return null;
}

function busy(ui, text) {
  try {
    const n = ui.notify(text, { severity: 'info', timeout: CALL_TIMEOUT_MS + 10000 });
    return () => { try { if (n && typeof n.close === 'function') n.close(); } catch { /* ignore */ } };
  } catch { return () => {}; }
}

/**
 * The GitHub step (status ≠ ready): Sign in / Add a token / Check again until the user picks a
 * choice. Resolves {choice: item.value, status} or null (cancelled / an older PC).
 */
async function chooseGithub({ conn, ui, status, items, title, placeholder, openTerminal, cwd }) {
  let st = status;
  for (;;) {
    const it = await ui.pick(items(st), { title, placeholder });
    if (!it) return null;
    const v = it.value;
    if (!v) continue; // an info row
    if (v.action === 'check') {
      try { st = await loadStatus(conn, true); } catch (err) { if (isNoMethod(err)) return stopOld(conn, ui); throw err; }
      continue;
    }
    if (v.action === 'signin') {
      if (typeof openTerminal === 'function') {
        try {
          await openTerminal(GH_LOGIN_CMD, { cwd });
          ui.notify('Finish signing in in the terminal, then choose Check again.', { severity: 'info' });
        } catch (err) { ui.notify(`Could not open a terminal: ${errText(err)}`, { severity: 'error' }); }
      }
      continue;
    }
    if (v.action === 'token') {
      await addGitHubToken({ conn, ui });
      try { st = await loadStatus(conn, true); } catch (err) { if (isNoMethod(err)) return stopOld(conn, ui); throw err; }
      continue;
    }
    return { choice: v, status: st };
  }
}

/** Ask for the optional GitHub description: '' when skipped, null when cancelled. */
async function askDescription(ui, value = '') {
  const d = await ui.text({
    title: 'GitHub Description (optional)', placeholder: 'Press Enter to skip', value,
    validate: descriptionProblem, emptyLabel: 'Press Enter to skip',
  });
  return d == null ? null : cleanDescription(d);
}

/**
 * git.github.publish with its failure choices (Retry GitHub, another name, Add a token, leave).
 * Resolves the publish result, or null when the user left it.
 */
async function publishLoop({ conn, ui, params, login, via, failTitle, leaveLabel, openUrl }) {
  const p = { ...params };
  for (;;) {
    const done = busy(ui, `Creating ${login ? `${login}/` : ''}${p.name} on GitHub and pushing…`);
    let res = null;
    let err = null;
    try { res = await req(conn, 'git.github.publish', p); } catch (e) { err = e; } finally { done(); }
    if (!err) {
      const url = res && typeof res.url === 'string' ? res.url : '';
      const fullName = (res && res.fullName) || `${login || ''}/${p.name}`;
      const actions = typeof openUrl === 'function' && isGitHubUrl(url)
        ? [{ label: 'Open on GitHub', run: () => { Promise.resolve().then(() => openUrl(url)).catch(() => {}); } }] : [];
      ui.notify(`Published ${fullName} to GitHub.`, { severity: 'info', actions });
      return { ...(res || {}), fullName, url };
    }
    if (isNoMethod(err)) return stopOld(conn, ui);
    const adv = errorAdvice(err, { via });
    const code = codeOf(err);
    const items = [
      { label: 'Retry GitHub', value: 'retry' },
      code === 'E_GH_EXISTS' ? { label: 'Choose another GitHub name…', value: 'rename' } : null,
      code === 'E_GH_AUTH' || code === 'E_GH_NONE' ? { label: 'Add a GitHub token…', value: 'token' } : null,
      { label: leaveLabel, value: 'leave' },
      { label: adv.message, value: null },
      { label: LATER_TEXT, value: null },
    ].filter(Boolean);
    let next = null;
    while (!next) {
      const it = await ui.pick(items, { title: failTitle, placeholder: 'What now?' });
      if (!it || it.value === 'leave') return null;
      if (!it.value) continue;
      if (it.value === 'rename') {
        const n = await ui.text({
          title: 'GitHub Repository Name', placeholder: 'Name on GitHub (letters, digits, . - _)', value: p.name,
          validate: (v) => { const pr = repoNameProblem(str(v).trim()); return pr ? sentence(pr) : null; },
        });
        if (n == null) continue;
        p.name = n.trim();
        next = 'retry';
      } else if (it.value === 'token') {
        await addGitHubToken({ conn, ui });
        next = 'retry';
      } else next = 'retry';
    }
  }
}

/**
 * New Repository…: where (pickParent() → path|null), name, start files, GitHub, confirm; then
 * git.createRepo, git.github.publish when chosen, and open({ws, path}). Resolves {ws, path,
 * github?} or null when cancelled / failed. openTerminal(cmd, {cwd}) (optional) runs gh auth
 * login; openUrl(url) (optional) backs "Open on GitHub".
 */
export async function newRepository({ conn, ui, pickParent, open, openTerminal, openUrl } = {}) {
  let old = false;
  const statusP = loadStatus(conn, false).then((s) => s, (err) => {
    if (isNoMethod(err)) { old = true; stopOld(conn, ui); }
    return { state: 'error', via: null, login: null, message: errText(err) };
  });

  // Step 1: where.
  const parent = await pickParent();
  if (old || !parent) return null;
  const parentPath = str(parent);

  // The folders already there (for "A folder named … already exists here.").
  const fold = looksWindows(parentPath) ? (x) => x.toLowerCase() : (x) => x;
  let existing = null;
  try {
    const l = await req(conn, 'fs.list', { path: parentPath, dirsOnly: true });
    existing = new Set((l && Array.isArray(l.entries) ? l.entries : []).filter((e) => e && typeof e.name === 'string' && (e.type === 'dir' || e.type == null)).map((e) => fold(e.name)));
  } catch { existing = null; }
  if (old) return null;
  const nameProblem = (v) => {
    const pr = repoNameProblem(v);
    if (pr) return sentence(pr);
    if (existing && existing.has(fold(v))) return `A folder named ${v} already exists here.`;
    return null;
  };

  let name = null;
  let typed = '';
  let serverProblem = null; // {name, message}: the services refused that name
  let files = null;
  let github; // undefined: not asked yet; null: only on this PC
  let status = null;
  let description = '';
  let nested = false;
  for (;;) {
    // Step 2: name.
    if (name == null) {
      const v = await ui.text({
        title: 'New Repository (1/3)', placeholder: 'Repository name (letters, digits, . - _)', value: typed,
        validate: (x) => {
          const t = str(x).trim();
          return serverProblem && t === serverProblem.name ? serverProblem.message : nameProblem(t);
        },
        acceptLabel: (x) => `Create ${joinFolder(parentPath, str(x).trim())}`,
      });
      if (v == null || old) return null;
      name = v.trim();
      typed = name;
      if (nameProblem(name) || (serverProblem && name === serverProblem.name)) { name = null; continue; }
    }
    // Step 3: start files.
    if (!files) {
      const it = await ui.pick(filesItems(), { title: 'New Repository (2/3): Start Files', placeholder: 'What the first commit holds' });
      if (!it || !it.value || old) return null;
      files = it.value;
    }
    // Step 4: GitHub.
    if (github === undefined) {
      status = await statusP;
      if (old) return null;
      const r = await chooseGithub({
        conn, ui, status, title: 'New Repository (3/3): GitHub', placeholder: 'Also create it on GitHub?',
        items: (st) => githubItems(st, { terminal: typeof openTerminal === 'function' }), openTerminal, cwd: parentPath,
      });
      if (!r) return null;
      status = r.status;
      github = r.choice.github || null;
      if (github) {
        const d = await askDescription(ui);
        if (d == null) return null;
        description = d;
      }
    }
    // Step 5: confirm.
    const path = joinFolder(parentPath, name);
    const login = status && status.login ? String(status.login) : '';
    const sum = planSummary({ name, path, files, github, login });
    if (!(await ui.confirm(sum))) return null;

    // Step 6: create.
    let created = null;
    for (;;) {
      const done = busy(ui, `Creating "${name}"…`);
      const params = { parent: parentPath, name, readme: !!files.readme, gitignore: files.gitignore || 'none' };
      if (description) params.description = description;
      if (nested) params.nested = true;
      let err = null;
      try { created = await req(conn, 'git.createRepo', params); } catch (e) { err = e; } finally { done(); }
      if (!err) break;
      if (isNoMethod(err)) return stopOld(conn, ui);
      const adv = errorAdvice(err);
      if (adv.retry === 'name') {
        serverProblem = { name, message: adv.message };
        name = null;
        break;
      }
      if (adv.retry === 'nested') {
        const repo = err.data && err.data.repo ? String(err.data.repo) : 'another repository';
        const ok = await ui.confirm({
          message: `${parentPath} is inside the Git repository ${repo}.`,
          detail: 'A repository inside another one is usually a mistake. Create it anyway?',
          confirmLabel: 'Create Anyway', type: 'warning',
        });
        if (!ok) return null;
        nested = true;
        continue;
      }
      if (adv.retry === 'identity') {
        if (!(await setIdentityFlow({ conn, ui, data: err.data }))) return null;
        continue;
      }
      ui.notify(codeOf(err) === 'E_NOGIT' ? errText(err) : `Could not create "${name}": ${adv.message}`, { severity: 'error' });
      return null;
    }
    if (!created) continue; // back to the name
    if (typeof created.ws !== 'string' || !created.ws) {
      ui.notify(`Could not create "${name}": the PC gave no folder back.`, { severity: 'error' });
      return null;
    }
    const out = { ws: created.ws, path: str(created.path) || path };
    if (github) {
      const res = await publishLoop({
        conn, ui, login, via: status && status.via, openUrl,
        params: { ws: created.ws, name, private: github !== 'public', ...(description ? { description } : {}) },
        failTitle: `"${name}" was created on this PC, but GitHub failed`,
        leaveLabel: 'Open the folder without GitHub',
      });
      if (res) out.github = { fullName: res.fullName, url: res.url };
    }
    await open({ ws: out.ws, path: out.path });
    return out;
  }
}

/** Git does not know the user yet: ask for the name and email, then git.setIdentity. */
async function setIdentityFlow({ conn, ui, data }) {
  const d = data && typeof data === 'object' ? data : {};
  const ok = await ui.confirm({
    message: 'Git does not know your name and email yet.',
    detail: 'Git puts them in every commit. Set them once for this PC (git config --global).',
    confirmLabel: 'Set Name and Email', type: 'info',
  });
  if (!ok) return false;
  const nm = await ui.text({ title: 'Your name', placeholder: 'Your name, as commits show it', value: str(d.name), validate: identityNameProblem });
  if (nm == null) return false;
  const em = await ui.text({ title: 'Your email', placeholder: 'The email address commits show', value: str(d.email), validate: emailProblem });
  if (em == null) return false;
  try {
    await req(conn, 'git.setIdentity', { name: nm.trim(), email: em.trim() });
    return true;
  } catch (err) {
    if (isNoMethod(err)) { stopOld(conn, ui); return false; }
    ui.notify(`Could not set your name and email: ${errText(err)}`, { severity: 'error' });
    return false;
  }
}

/**
 * Publish to GitHub… for an open repository ({ws, root?}): GitHub sign-in when needed, the name
 * on GitHub (default: the folder's name), visibility, description, confirm, then
 * git.github.publish. Resolves {fullName, url} or null.
 */
export async function publishRepository({ conn, ui, ws, root = null, name = null, openTerminal, openUrl } = {}) {
  let status;
  try { status = await loadStatus(conn, false); } catch (err) { if (isNoMethod(err)) return stopOld(conn, ui); throw err; }
  const items = (st) => {
    if (st && st.state === 'ready') {
      const login = str(st.login) || 'your account';
      return [
        { label: 'Publish as a private repository', description: st.via === 'token' ? `as ${login} with a token` : `as ${login} via GitHub CLI`, value: { github: 'private' } },
        { label: 'Publish as a public repository', description: 'anyone can see it', value: { github: 'public' } },
      ];
    }
    return githubItems(st, { terminal: typeof openTerminal === 'function' }).filter((it) => !(it.value && it.value.github === null));
  };
  const r = await chooseGithub({
    conn, ui, status, items, title: 'Publish to GitHub', placeholder: 'Private or public?', openTerminal, cwd: root || undefined,
  });
  if (!r) return null;
  status = r.status;
  const github = r.choice.github;
  if (!github) return null;
  const login = status && status.login ? String(status.login) : '';
  const fallback = str(name) || folderName(root || '') || '';
  const nm = await ui.text({
    title: 'Publish to GitHub: Repository Name', placeholder: 'Name on GitHub (letters, digits, . - _)',
    value: repoNameProblem(fallback) ? '' : fallback,
    validate: (v) => { const pr = repoNameProblem(str(v).trim()); return pr ? sentence(pr) : null; },
  });
  if (nm == null) return null;
  const ghName = nm.trim();
  const description = await askDescription(ui);
  if (description == null) return null;
  const full = `${login || 'you'}/${ghName}`;
  const ok = await ui.confirm({
    message: `Publish "${ghName}" to GitHub?`,
    detail: [
      root ? `Folder: ${root}` : null,
      github === 'public' ? `GitHub: ${full}, public: anyone on the internet can see it and its files` : `GitHub: ${full}, private`,
    ].filter(Boolean).join('\n'),
    confirmLabel: github === 'public' ? 'Publish Public Repository' : 'Publish Private Repository',
    type: github === 'public' ? 'warning' : 'info',
  });
  if (!ok) return null;
  const params = { ws: String(ws), name: ghName, private: github !== 'public' };
  if (root) params.root = String(root);
  if (description) params.description = description;
  const res = await publishLoop({
    conn, ui, login, via: status && status.via, openUrl, params,
    failTitle: `Publishing "${ghName}" to GitHub failed`, leaveLabel: 'Close',
  });
  return res ? { fullName: res.fullName, url: res.url } : null;
}

/** Add GitHub Token…: explanation, the token (hidden), then git.github.setToken. → {login}|null */
export async function addGitHubToken({ conn, ui } = {}) {
  const ok = await ui.confirm({ message: 'Add a GitHub token', detail: TOKEN_DETAIL, confirmLabel: 'Continue', type: 'info' });
  if (!ok) return null;
  const t = await ui.text({ title: 'GitHub Token', placeholder: 'ghp_… or github_pat_…', secret: true, validate: tokenProblem });
  if (t == null) return null;
  try {
    const r = await req(conn, 'git.github.setToken', { token: t.trim() });
    const login = r && r.login ? String(r.login) : '';
    ui.notify(login ? `GitHub token saved for ${login}.` : 'GitHub token saved.', { severity: 'info' });
    return { login };
  } catch (err) {
    if (isNoMethod(err)) return stopOld(conn, ui);
    ui.notify(sentence(errText(err)), { severity: 'error' });
    return null;
  }
}

/** Remove GitHub Token: confirm, then git.github.clearToken. → true when one was removed. */
export async function removeGitHubToken({ conn, ui } = {}) {
  const ok = await ui.confirm({
    message: 'Remove the GitHub token saved on this PC?',
    detail: 'TermPocket then uses GitHub CLI, when it is signed in, to create repositories.',
    confirmLabel: 'Remove', type: 'warning',
  });
  if (!ok) return false;
  try {
    const r = await req(conn, 'git.github.clearToken', {});
    const removed = !!(r && r.removed);
    ui.notify(removed ? 'The GitHub token was removed from this PC.' : 'No GitHub token was saved on this PC.', { severity: 'info' });
    return removed;
  } catch (err) {
    if (isNoMethod(err)) { stopOld(conn, ui); return false; }
    ui.notify(sentence(errText(err)), { severity: 'error' });
    return false;
  }
}

/* ------------------------------------------------------------------ the desktop workbench's ui */

/** Detail text with line breaks → one block per line (DOM only when called). */
function detailNodes(detail) {
  const s = str(detail);
  if (!s.includes('\n') || typeof document === 'undefined') return s || undefined;
  return s.split('\n').map((line) => { const d = document.createElement('div'); d.textContent = line; return d; });
}

/**
 * `ui` for a workbench (desktop app and the PWA's desktop layout): quick pick, quick-pick text input,
 * modal dialog and notifications of `wb`.
 */
export function desktopRepoUi(wb) {
  return {
    pick: (items, o = {}) => wb.quickPick(
      (Array.isArray(items) ? items : []).map((it) => (it && it.value == null && !it.icon ? { ...it, icon: 'info' } : it)),
      { title: o.title, placeholder: o.placeholder || '' }),
    async text({ title, placeholder = '', value = '', validate, secret = false, acceptLabel, emptyLabel } = {}) {
      let typed = str(value);
      for (;;) {
        const it = await wb.quickPick(async (q) => {
          const v = str(q).trim();
          const problem = typeof validate === 'function' ? validate(v) : null;
          if (problem) return [{ label: problem, icon: 'info', value: null }];
          const label = !v && emptyLabel ? emptyLabel
            : typeof acceptLabel === 'function' ? acceptLabel(v)
              : secret ? 'Press Enter to use it' : `Press Enter to use '${v}'`;
          return [{ label, value: { text: v } }];
        }, { title, placeholder, value: typed, password: !!secret, onType: (v) => { typed = str(v); } });
        if (!it) return null;
        if (it.value && typeof it.value.text === 'string') return it.value.text;
      }
    },
    async confirm({ message, detail, confirmLabel = 'OK', type = 'info' } = {}) {
      const i = await wb.dialog({ message, detail: detailNodes(detail), buttons: [confirmLabel, 'Cancel'], type, cancelId: 1 });
      return i === 0;
    },
    notify: (message, o = {}) => wb.notify(message, o),
  };
}
