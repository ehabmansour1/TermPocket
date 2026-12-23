// New Repository / Publish to GitHub (web/js/wb/newrepo.js), run in Node with a fake connection
// that records every call and a scripted `ui` (pick / text / confirm answered in order). No agent,
// no DOM, nothing on the network: GitHub is never reached (the services are faked here).
import test from 'node:test';
import assert from 'node:assert/strict';

import {
  repoNameProblem, filesItems, githubItems, planSummary, errorAdvice, newRepository, publishRepository,
  addGitHubToken, removeGitHubToken, repoSupported, desktopRepoUi, cleanDescription, tokenProblem, emailProblem,
  identityNameProblem, isGitHubUrl, startTerminal, CALL_TIMEOUT_MS, UPDATE_TEXT, GH_LOGIN_CMD,
} from '../../web/js/wb/newrepo.js';
import { pickRemoteFolder } from '../../web/js/wb/folders.js';

const WS = '3f9a0c1d2e4b5a69';
const PARENT = 'C:\\work';
const TOKEN = 'ghp_abcdefghijklmnopqrstuvwxyz0123456789';
const READY = { state: 'ready', via: 'gh', login: 'octo', gh: { installed: true, signedIn: true }, token: { stored: false, canStore: true }, message: '' };

function rpcErr(code, message, data) {
  const e = new Error(message);
  e.name = 'RpcError';
  e.code = code;
  if (data !== undefined) e.data = data;
  return e;
}

/** A fake Conn: answers from `answers[m]` (a value, or a function of the params and the call number). */
function fakeConn(answers = {}) {
  const calls = [];
  const count = {};
  return {
    online: true,
    info: { hostname: 'DESKTOP-PC', features: ['pty', 'fs', 'git', 'workspace', 'state'] },
    calls,
    methods: () => calls.map((c) => c.m),
    request(m, p, opts) {
      calls.push({ m, p, opts });
      count[m] = (count[m] || 0) + 1;
      const a = answers[m];
      try {
        const v = typeof a === 'function' ? a(p, count[m]) : a;
        return v instanceof Error ? Promise.reject(v) : Promise.resolve(v);
      } catch (err) {
        return Promise.reject(err);
      }
    },
  };
}

/**
 * A scripted ui: steps = [[kind, answer], …] where answer is a value or a function of the call's
 * argument ({items, title, …} for pick). Every ui call must match the next step.
 */
function scriptUi(steps) {
  const seen = [];
  const notes = [];
  const next = (kind, arg) => {
    seen.push({ kind, arg });
    const s = steps.shift();
    assert.ok(s, `unexpected ui.${kind} (${arg && (arg.title || arg.message)})`);
    assert.equal(s[0], kind, `expected ui.${s[0]}, got ui.${kind} (${arg && (arg.title || arg.message)})`);
    return Promise.resolve(typeof s[1] === 'function' ? s[1](arg) : s[1]);
  };
  const ui = {
    pick: (items, o = {}) => next('pick', { items, ...o }),
    text: (o) => next('text', o),
    confirm: (o) => next('confirm', o),
    notify: (message, o = {}) => { notes.push({ message, ...o }); return { close() {} }; },
  };
  return { ui, seen, notes, left: steps };
}
const choose = (re) => (a) => {
  const it = a.items.find((i) => re.test(i.label));
  assert.ok(it, `no item matching ${re} in ${a.items.map((i) => i.label).join(' | ')}`);
  return it;
};
const later = (v) => () => new Promise((resolve) => { setTimeout(() => resolve(v), 5); });

/** The services of the happy path, with overrides. */
function services(over = {}) {
  return {
    'git.github.status': READY,
    'fs.list': { path: PARENT, entries: [{ name: 'Existing', type: 'dir' }, { name: 'notes.txt', type: 'file' }] },
    'git.createRepo': (p) => ({ path: `${p.parent}\\${p.name}`, ws: WS, info: { ws: WS, isGit: true }, branch: 'main', commit: 'abc123' }),
    'git.github.publish': (p) => ({ fullName: `octo/${p.name}`, url: `https://github.com/octo/${p.name}`, remote: 'origin', branch: 'main', created: true, pushed: true }),
    ...over,
  };
}

/** The full script of a GitHub (private) run; `edit(steps)` changes it. */
function happySteps() {
  return [
    ['text', 'demo'],
    ['pick', choose(/Node\.js/)],
    ['pick', choose(/private/)],
    ['text', 'A demo'],
    ['confirm', true],
  ];
}

/* ------------------------------------------------------------------ rules and texts */

test('newrepo: repoNameProblem mirrors the services\' name rules', () => {
  for (const ok of ['demo', 'my-repo', 'my_repo.v2', 'A', 'x'.repeat(100), '.env', 'con-tools', 'CONSOLE']) {
    assert.equal(repoNameProblem(ok), null, ok);
  }
  assert.equal(repoNameProblem(''), 'Enter a name for the repository.');
  const chars = 'use only letters, digits, \'.\', \'-\' and \'_\' (at most 100 characters)';
  for (const bad of ['a b', 'a/b', 'a\\b', 'ä', 'x'.repeat(101), 'a:b']) assert.equal(repoNameProblem(bad), chars, bad);
  assert.equal(repoNameProblem('CON'), '"CON" is reserved on Windows: choose another name');
  assert.equal(repoNameProblem('nul.txt'), '"nul" is reserved on Windows: choose another name');
  assert.equal(repoNameProblem('lpt9'), '"lpt9" is reserved on Windows: choose another name');
  const end = 'a repository name cannot end with .git or .';
  // The services' order: '.' and '..' end with '.', and the ending is checked before the reserved base.
  for (const bad of ['repo.git', 'repo.GIT', '.git', 'repo.', '.', '..', 'con.git']) assert.equal(repoNameProblem(bad), end, bad);
});

test('newrepo: description, token, identity rules', () => {
  assert.equal(cleanDescription('  a\tb\nc  '), 'a b c');
  assert.equal(tokenProblem(''), 'Paste a GitHub token.');
  assert.equal(tokenProblem(` ${TOKEN} `), null);
  assert.ok(tokenProblem('ghp_short'));
  assert.ok(tokenProblem(`${TOKEN}"\nX-Evil: 1`));
  assert.equal(emailProblem('me@example.com'), null);
  for (const bad of ['me', 'a@b@c', 'me @example.com', '<me@example.com>', '']) assert.ok(emailProblem(bad), bad);
  assert.equal(identityNameProblem('Some Body'), null);
  assert.ok(identityNameProblem('   '));
  assert.ok(identityNameProblem('x'.repeat(101)));
  assert.equal(isGitHubUrl('https://github.com/octo/demo'), true);
  for (const bad of ['http://github.com/octo/demo', 'https://github.com.evil.example/x', 'javascript:alert(1)', null]) assert.equal(isGitHubUrl(bad), false);
});

test('newrepo: filesItems — README first, the gitignore templates, no files', () => {
  const items = filesItems();
  assert.equal(items[0].label, 'README.md');
  assert.equal(items[0].description, 'recommended');
  assert.deepEqual(items[0].value, { readme: true, gitignore: 'none' });
  assert.deepEqual(items.map((i) => i.value.gitignore), ['none', 'node', 'python', 'rust', 'go', 'java', 'dotnet', 'none']);
  assert.equal(items[6].label, 'README.md and .gitignore for .NET');
  assert.equal(items.at(-1).label, 'No files (an empty first commit)');
  assert.deepEqual(items.at(-1).value, { readme: false, gitignore: 'none' });
});

test('newrepo: githubItems for every status', () => {
  const labels = (st, o) => githubItems(st, o).map((i) => i.label);
  assert.deepEqual(labels(READY), ['Also create a private repository on GitHub', 'Also create a public repository on GitHub', 'Only on this PC']);
  assert.equal(githubItems(READY)[0].description, 'as octo via GitHub CLI');
  assert.equal(githubItems({ ...READY, via: 'token' })[0].description, 'as octo with a token');
  assert.equal(githubItems(READY)[1].description, 'anyone can see it');
  assert.deepEqual(githubItems(READY).map((i) => i.value.github), ['private', 'public', null]);

  assert.deepEqual(labels({ state: 'signin' }), ['Only on this PC', 'Sign in with GitHub CLI…', 'Add a GitHub token…', 'Check again']);
  assert.deepEqual(labels({ state: 'signin' }, { terminal: false }), ['Only on this PC', 'Add a GitHub token…', 'Check again']);
  assert.deepEqual(labels({ state: 'none' }), ['Only on this PC', 'Add a GitHub token…', 'Check again']);
  assert.equal(githubItems({ state: 'none' })[1].description, 'or install GitHub CLI and run gh auth login');

  const off = githubItems({ state: 'offline', message: 'GitHub cannot be reached from this PC: check its internet connection' });
  assert.deepEqual(off.map((i) => i.label), ['Only on this PC', 'Check again', 'GitHub cannot be reached from this PC: check its internet connection.']);
  assert.equal(off[2].value, null, 'the message is an info row');
  const err = githubItems({ state: 'error', message: 'GitHub refused the saved token' });
  assert.deepEqual(err.map((i) => i.label), ['Only on this PC', 'Check again', 'Add a GitHub token…', 'GitHub refused the saved token.']);
});

test('newrepo: planSummary texts (private, public, only on this PC)', () => {
  const base = { name: 'demo', path: 'C:\\work\\demo', login: 'octo' };
  const priv = planSummary({ ...base, files: { readme: true, gitignore: 'node' }, github: 'private' });
  assert.equal(priv.message, 'Create the repository "demo"?');
  assert.equal(priv.detail, 'Folder: C:\\work\\demo\nFiles: README.md, .gitignore (Node.js)\nGitHub: octo/demo, private');
  assert.equal(priv.confirmLabel, 'Create Private Repository');
  assert.equal(priv.type, 'info');
  const pub = planSummary({ ...base, files: { readme: true, gitignore: 'none' }, github: 'public' });
  assert.equal(pub.detail, 'Folder: C:\\work\\demo\nFiles: README.md\nGitHub: octo/demo, public: anyone on the internet can see it and its files');
  assert.equal(pub.confirmLabel, 'Create Public Repository');
  assert.equal(pub.type, 'warning');
  const local = planSummary({ ...base, files: { readme: false, gitignore: 'none' }, github: null });
  assert.equal(local.detail, 'Folder: C:\\work\\demo\nFiles: none (empty first commit)\nGitHub: not created');
  assert.equal(local.confirmLabel, 'Create Repository');
});

test('newrepo: errorAdvice', () => {
  assert.deepEqual(errorAdvice(rpcErr('E_NOMETHOD', 'unknown method')), { message: UPDATE_TEXT, retry: null });
  assert.equal(errorAdvice(rpcErr('E_EXISTS', 'C:\\work\\demo already exists')).retry, 'name');
  assert.equal(errorAdvice(rpcErr('E_BADPARAM', 'use only letters')).retry, 'name');
  assert.equal(errorAdvice(rpcErr('E_INREPO', 'x')).retry, 'nested');
  assert.equal(errorAdvice(rpcErr('E_GIT_IDENTITY', 'x')).retry, 'identity');
  assert.deepEqual(errorAdvice(rpcErr('E_GH_OFFLINE', 'GitHub cannot be reached from this PC: check its internet connection')), {
    message: 'GitHub cannot be reached from this PC: check its internet connection. Check the PC\'s internet connection, then Retry.', retry: 'github',
  });
  assert.match(errorAdvice(rpcErr('E_GH_AUTH', 'x'), { via: 'gh' }).message, /Run gh auth login in a terminal of the PC, or add a token\.$/);
  assert.match(errorAdvice(rpcErr('E_GH_AUTH', 'x'), { via: 'token' }).message, /Add a new token\.$/);
  assert.match(errorAdvice(rpcErr('E_GH_EXISTS', 'a repository named demo already exists on the GitHub account octo')).message,
    /^A repository named demo already exists on the GitHub account octo\. Choose another name for GitHub \(the folder keeps its name\)\.$/);
  assert.match(errorAdvice(rpcErr('E_GH_NONE', 'x')).message, /Install GitHub CLI and run gh auth login, or add a GitHub token\.$/);
  assert.equal(errorAdvice(rpcErr('E_GIT', 'push failed', { created: true })).retry, 'github');
  assert.deepEqual(errorAdvice(new Error('boom')), { message: 'boom', retry: null });
});

/* ------------------------------------------------------------------ newRepository */

test('newrepo: the happy path creates locally, publishes, then opens (in that order)', async () => {
  const conn = fakeConn(services());
  const opened = [];
  let nameStep = null;
  let confirmStep = null;
  const steps = happySteps();
  steps[0] = ['text', (o) => { nameStep = o; return 'demo'; }];
  steps[4] = ['confirm', (o) => { confirmStep = o; return true; }];
  const s = scriptUi(steps);
  const r = await newRepository({ conn, ui: s.ui, pickParent: later(PARENT), open: (x) => { opened.push(x); } });

  assert.deepEqual(conn.methods(), ['git.github.status', 'fs.list', 'git.createRepo', 'git.github.publish']);
  assert.ok(conn.calls.every((c) => c.opts && c.opts.timeout === CALL_TIMEOUT_MS), 'every call allows 80 s');
  assert.deepEqual(conn.calls[1].p, { path: PARENT, dirsOnly: true });
  assert.deepEqual(conn.calls[2].p, { parent: PARENT, name: 'demo', readme: true, gitignore: 'node', description: 'A demo' });
  assert.deepEqual(conn.calls[3].p, { ws: WS, name: 'demo', private: true, description: 'A demo' });
  assert.deepEqual(opened, [{ ws: WS, path: 'C:\\work\\demo' }]);
  assert.deepEqual(r, { ws: WS, path: 'C:\\work\\demo', github: { fullName: 'octo/demo', url: 'https://github.com/octo/demo' } });
  assert.equal(s.left.length, 0);

  // The name step: titles, the existing folder (case-insensitive on a Windows path), the accept row.
  assert.equal(nameStep.title, 'New Repository (1/3)');
  assert.equal(nameStep.placeholder, 'Repository name (letters, digits, . - _)');
  assert.equal(nameStep.validate('existing'), 'A folder named existing already exists here.');
  assert.equal(nameStep.validate('notes.txt'), null, 'only folders count');
  assert.equal(nameStep.validate(''), 'Enter a name for the repository.');
  assert.equal(nameStep.validate('a b'), 'Use only letters, digits, \'.\', \'-\' and \'_\' (at most 100 characters).');
  assert.equal(nameStep.validate('demo'), null);
  assert.equal(nameStep.acceptLabel('demo'), 'Create C:\\work\\demo');
  assert.equal(s.seen[1].arg.title, 'New Repository (2/3): Start Files');
  assert.equal(s.seen[2].arg.title, 'New Repository (3/3): GitHub');
  assert.equal(s.seen[3].arg.title, 'GitHub Description (optional)');
  assert.equal(confirmStep.confirmLabel, 'Create Private Repository');
  assert.match(confirmStep.detail, /GitHub: octo\/demo, private$/);
  assert.ok(s.notes.some((n) => n.message === 'Creating "demo"…'));
  assert.ok(s.notes.some((n) => n.message === 'Creating octo/demo on GitHub and pushing…'));
  assert.ok(s.notes.some((n) => n.message === 'Published octo/demo to GitHub.'));
});

test('newrepo: "Open on GitHub" only with a host opener, only for github.com', async () => {
  const urls = [];
  const conn = fakeConn(services());
  const s = scriptUi(happySteps());
  await newRepository({ conn, ui: s.ui, pickParent: later(PARENT), open: () => {}, openUrl: (u) => { urls.push(u); } });
  const done = s.notes.find((n) => n.message === 'Published octo/demo to GitHub.');
  assert.equal(done.actions.length, 1);
  assert.equal(done.actions[0].label, 'Open on GitHub');
  done.actions[0].run();
  await new Promise((resolve) => { setTimeout(resolve, 0); });
  assert.deepEqual(urls, ['https://github.com/octo/demo']);

  const evil = fakeConn(services({ 'git.github.publish': { fullName: 'octo/demo', url: 'https://evil.example/x' } }));
  const s2 = scriptUi(happySteps());
  await newRepository({ conn: evil, ui: s2.ui, pickParent: later(PARENT), open: () => {}, openUrl: () => assert.fail('opened') });
  assert.deepEqual(s2.notes.find((n) => /^Published/.test(n.message)).actions, []);
});

test('newrepo: "Only on this PC" never publishes and asks no description', async () => {
  const conn = fakeConn(services());
  const opened = [];
  const s = scriptUi([
    ['text', 'demo'],
    ['pick', choose(/^README\.md$/)],
    ['pick', choose(/Only on this PC/)],
    ['confirm', (o) => { assert.equal(o.confirmLabel, 'Create Repository'); return true; }],
  ]);
  const r = await newRepository({ conn, ui: s.ui, pickParent: later(PARENT), open: (x) => { opened.push(x); } });
  assert.deepEqual(conn.methods(), ['git.github.status', 'fs.list', 'git.createRepo']);
  assert.deepEqual(conn.calls[2].p, { parent: PARENT, name: 'demo', readme: true, gitignore: 'none' });
  assert.deepEqual(r, { ws: WS, path: 'C:\\work\\demo' });
  assert.equal(opened.length, 1);
});

test('newrepo: E_INREPO asks, then creates with nested: true', async () => {
  const conn = fakeConn(services({
    'git.createRepo': (p, n) => (n === 1 ? rpcErr('E_INREPO', `${PARENT} is inside the Git repository C:\\`, { repo: 'C:\\' })
      : { path: `${p.parent}\\${p.name}`, ws: WS }),
  }));
  const s = scriptUi([
    ['text', 'demo'],
    ['pick', choose(/^README\.md$/)],
    ['pick', choose(/Only on this PC/)],
    ['confirm', true],
    ['confirm', (o) => {
      assert.equal(o.message, 'C:\\work is inside the Git repository C:\\.');
      assert.equal(o.detail, 'A repository inside another one is usually a mistake. Create it anyway?');
      assert.equal(o.confirmLabel, 'Create Anyway');
      return true;
    }],
  ]);
  const r = await newRepository({ conn, ui: s.ui, pickParent: later(PARENT), open: () => {} });
  assert.deepEqual(conn.methods(), ['git.github.status', 'fs.list', 'git.createRepo', 'git.createRepo']);
  assert.equal(conn.calls[2].p.nested, undefined);
  assert.equal(conn.calls[3].p.nested, true);
  assert.equal(r.ws, WS);
});

test('newrepo: E_INREPO declined creates nothing more', async () => {
  const conn = fakeConn(services({ 'git.createRepo': rpcErr('E_INREPO', 'inside', { repo: 'C:\\' }) }));
  const opened = [];
  const s = scriptUi([['text', 'demo'], ['pick', choose(/^README/)], ['pick', choose(/Only/)], ['confirm', true], ['confirm', false]]);
  assert.equal(await newRepository({ conn, ui: s.ui, pickParent: later(PARENT), open: (x) => opened.push(x) }), null);
  assert.deepEqual(conn.methods(), ['git.github.status', 'fs.list', 'git.createRepo']);
  assert.equal(opened.length, 0);
});

test('newrepo: E_GIT_IDENTITY sets the name and email, then retries', async () => {
  const conn = fakeConn(services({
    'git.createRepo': (p, n) => (n === 1 ? rpcErr('E_GIT_IDENTITY', 'Git does not know who you are yet', { name: 'Some Body', email: null })
      : { path: `${p.parent}\\${p.name}`, ws: WS }),
    'git.setIdentity': (p) => p,
  }));
  const s = scriptUi([
    ['text', 'demo'],
    ['pick', choose(/^README/)],
    ['pick', choose(/Only/)],
    ['confirm', true],
    ['confirm', (o) => { assert.equal(o.message, 'Git does not know your name and email yet.'); assert.equal(o.confirmLabel, 'Set Name and Email'); return true; }],
    ['text', (o) => { assert.equal(o.title, 'Your name'); assert.equal(o.value, 'Some Body'); return 'Some Body '; }],
    ['text', (o) => { assert.equal(o.title, 'Your email'); assert.equal(o.value, ''); assert.ok(o.validate('nope')); return 'me@example.com'; }],
  ]);
  const r = await newRepository({ conn, ui: s.ui, pickParent: later(PARENT), open: () => {} });
  assert.deepEqual(conn.methods(), ['git.github.status', 'fs.list', 'git.createRepo', 'git.setIdentity', 'git.createRepo']);
  assert.deepEqual(conn.calls[3].p, { name: 'Some Body', email: 'me@example.com' });
  assert.equal(r.ws, WS);
});

test('newrepo: E_EXISTS goes back to the name with the services\' message', async () => {
  const conn = fakeConn(services({
    'git.createRepo': (p, n) => (n === 1 ? rpcErr('E_EXISTS', 'C:\\work\\demo already exists') : { path: `${p.parent}\\${p.name}`, ws: WS }),
  }));
  const s = scriptUi([
    ['text', 'demo'],
    ['pick', choose(/^README/)],
    ['pick', choose(/Only/)],
    ['confirm', true],
    ['text', (o) => { assert.equal(o.value, 'demo'); assert.equal(o.validate('demo'), 'C:\\work\\demo already exists.'); assert.equal(o.validate('demo2'), null); return 'demo2'; }],
    ['confirm', (o) => { assert.match(o.detail, /^Folder: C:\\work\\demo2$/m); return true; }],
  ]);
  const r = await newRepository({ conn, ui: s.ui, pickParent: later(PARENT), open: () => {} });
  assert.deepEqual(conn.methods(), ['git.github.status', 'fs.list', 'git.createRepo', 'git.createRepo']);
  assert.equal(conn.calls[3].p.name, 'demo2');
  assert.equal(r.path, 'C:\\work\\demo2');
});

test('newrepo: E_NOGIT shows the services\' message; another error "Could not create"', async () => {
  const conn = fakeConn(services({ 'git.createRepo': rpcErr('E_NOGIT', 'Git is not available: install Git') }));
  const s = scriptUi([['text', 'demo'], ['pick', choose(/^README/)], ['pick', choose(/Only/)], ['confirm', true]]);
  assert.equal(await newRepository({ conn, ui: s.ui, pickParent: later(PARENT), open: () => assert.fail('opened') }), null);
  assert.ok(s.notes.some((n) => n.message === 'Git is not available: install Git' && n.severity === 'error'));

  const conn2 = fakeConn(services({ 'git.createRepo': rpcErr('E_IO', 'disk full') }));
  const s2 = scriptUi([['text', 'demo'], ['pick', choose(/^README/)], ['pick', choose(/Only/)], ['confirm', true]]);
  assert.equal(await newRepository({ conn: conn2, ui: s2.ui, pickParent: later(PARENT), open: () => assert.fail('opened') }), null);
  assert.ok(s2.notes.some((n) => n.message === 'Could not create "demo": disk full'));
});

test('newrepo: publish E_GH_EXISTS → another GitHub name → published with it', async () => {
  const conn = fakeConn(services({
    'git.github.publish': (p, n) => (n === 1 ? rpcErr('E_GH_EXISTS', 'a repository named demo already exists on the GitHub account octo', { login: 'octo', name: 'demo' })
      : { fullName: `octo/${p.name}`, url: `https://github.com/octo/${p.name}` }),
  }));
  const opened = [];
  const steps = happySteps();
  steps.push(['pick', (a) => {
    assert.equal(a.title, '"demo" was created on this PC, but GitHub failed');
    assert.deepEqual(a.items.map((i) => i.label).slice(0, 3), ['Retry GitHub', 'Choose another GitHub name…', 'Open the folder without GitHub']);
    assert.ok(a.items.some((i) => i.value === null && /Choose another name for GitHub/.test(i.label)), 'the advice is an info row');
    assert.ok(a.items.some((i) => i.value === null && /Publish to GitHub/.test(i.label)), 'the later path is named');
    return choose(/another GitHub name/)(a);
  }]);
  steps.push(['text', (o) => { assert.equal(o.value, 'demo'); assert.ok(o.validate('bad name')); return 'demo-2'; }]);
  const s = scriptUi(steps);
  const r = await newRepository({ conn, ui: s.ui, pickParent: later(PARENT), open: (x) => opened.push(x) });
  assert.deepEqual(conn.methods(), ['git.github.status', 'fs.list', 'git.createRepo', 'git.github.publish', 'git.github.publish']);
  assert.equal(conn.calls[4].p.name, 'demo-2');
  assert.equal(conn.calls[4].p.ws, WS);
  assert.deepEqual(r.github, { fullName: 'octo/demo-2', url: 'https://github.com/octo/demo-2' });
  assert.equal(opened.length, 1);
});

test('newrepo: a publish failure, then "Open the folder without GitHub", still opens the folder', async () => {
  const conn = fakeConn(services({ 'git.github.publish': rpcErr('E_GH_OFFLINE', 'GitHub cannot be reached from this PC: check its internet connection') }));
  const opened = [];
  const steps = happySteps();
  steps.push(['pick', (a) => {
    assert.deepEqual(a.items.filter((i) => i.value).map((i) => i.label), ['Retry GitHub', 'Open the folder without GitHub']);
    return choose(/without GitHub/)(a);
  }]);
  const s = scriptUi(steps);
  const r = await newRepository({ conn, ui: s.ui, pickParent: later(PARENT), open: (x) => opened.push(x) });
  assert.deepEqual(opened, [{ ws: WS, path: 'C:\\work\\demo' }]);
  assert.deepEqual(r, { ws: WS, path: 'C:\\work\\demo' });
});

test('newrepo: Retry GitHub after a failed push publishes again; a dismissed pick opens the folder', async () => {
  const conn = fakeConn(services({
    'git.github.publish': (p, n) => (n === 1 ? rpcErr('E_GIT', 'Created octo/demo on GitHub, but the push failed: timeout', { created: true, url: 'https://github.com/octo/demo', fullName: 'octo/demo' })
      : { fullName: 'octo/demo', url: 'https://github.com/octo/demo', created: false }),
  }));
  const steps = happySteps();
  steps.push(['pick', choose(/^Retry GitHub$/)]);
  const s = scriptUi(steps);
  const r = await newRepository({ conn, ui: s.ui, pickParent: later(PARENT), open: () => {} });
  assert.equal(conn.methods().filter((m) => m === 'git.github.publish').length, 2);
  assert.equal(r.github.fullName, 'octo/demo');

  const conn2 = fakeConn(services({ 'git.github.publish': rpcErr('E_GH_AUTH', 'GitHub CLI\'s sign-in is no longer valid') }));
  const steps2 = happySteps();
  steps2.push(['pick', (a) => { assert.ok(a.items.some((i) => i.label === 'Add a GitHub token…')); return null; }]);
  const opened = [];
  const s2 = scriptUi(steps2);
  await newRepository({ conn: conn2, ui: s2.ui, pickParent: later(PARENT), open: (x) => opened.push(x) });
  assert.equal(opened.length, 1);
});

test('newrepo: E_NOMETHOD from status stops with the update text and hides the entry points', async () => {
  const conn = fakeConn(services({ 'git.github.status': rpcErr('E_NOMETHOD', 'unknown method git.github.status') }));
  assert.equal(repoSupported(conn), true, 'unknown counts as supported');
  const s = scriptUi([]);
  const r = await newRepository({ conn, ui: s.ui, pickParent: later(PARENT), open: () => assert.fail('opened') });
  assert.equal(r, null);
  assert.ok(s.notes.some((n) => n.message === UPDATE_TEXT && n.severity === 'error'));
  assert.ok(!conn.methods().includes('git.createRepo'));
  assert.equal(repoSupported(conn), false);
  conn.info = { ...conn.info }; // a new session (reconnect, maybe an updated PC) asks again
  assert.equal(repoSupported(conn), true);
});

test('newrepo: a cancel at any step makes no service call after it', async () => {
  const full = [...happySteps()];
  const cancelOf = { text: null, pick: null, confirm: false };
  // -1: the folder picker is cancelled.
  for (let k = -1; k < full.length; k++) {
    const steps = happySteps().slice(0, Math.max(0, k + 1));
    if (k >= 0) steps[k] = [steps[k][0], cancelOf[steps[k][0]]];
    const conn = fakeConn(services());
    const s = scriptUi(steps);
    const r = await newRepository({ conn, ui: s.ui, pickParent: later(k === -1 ? null : PARENT), open: () => assert.fail('opened') });
    assert.equal(r, null, `cancel at ${k}`);
    assert.equal(s.left.length, 0, `cancel at ${k}: every step ran`);
    const after = conn.methods().filter((m) => m !== 'git.github.status' && m !== 'fs.list');
    assert.deepEqual(after, [], `cancel at ${k}: no call after it`);
    if (k === -1) assert.deepEqual(conn.methods(), ['git.github.status'], 'no fs.list without a folder');
  }
});

test('newrepo: GitHub step — Check again refreshes, Add a token stores it, Sign in opens a terminal', async () => {
  let n = 0;
  const conn = fakeConn(services({
    'git.github.status': (p) => {
      n++;
      if (n === 1) return { state: 'signin', via: null, login: null, message: 'GitHub CLI is not signed in' };
      if (n === 2) { assert.deepEqual(p, { refresh: true }); return { state: 'none', via: null, login: null, message: 'GitHub is not set up' }; }
      return { ...READY, via: 'token' };
    },
    'git.github.setToken': { login: 'octo' },
  }));
  const terminals = [];
  const s = scriptUi([
    ['text', 'demo'],
    ['pick', choose(/^README/)],
    ['pick', choose(/Sign in with GitHub CLI/)],
    ['pick', choose(/Check again/)],
    ['pick', choose(/Add a GitHub token/)],
    ['confirm', (o) => { assert.equal(o.message, 'Add a GitHub token'); assert.equal(o.confirmLabel, 'Continue'); return true; }],
    ['text', (o) => { assert.equal(o.secret, true); assert.equal(o.title, 'GitHub Token'); return ` ${TOKEN} `; }],
    ['pick', (a) => { assert.equal(a.items[0].description, 'as octo with a token'); return choose(/public/)(a); }],
    ['text', ''],
    ['confirm', (o) => { assert.equal(o.confirmLabel, 'Create Public Repository'); assert.equal(o.type, 'warning'); return true; }],
  ]);
  const r = await newRepository({
    conn, ui: s.ui, pickParent: later(PARENT), open: () => {},
    openTerminal: (cmd, o) => { terminals.push({ cmd, o }); },
  });
  assert.deepEqual(terminals, [{ cmd: GH_LOGIN_CMD, o: { cwd: PARENT } }]);
  assert.ok(s.notes.some((x) => x.message === 'Finish signing in in the terminal, then choose Check again.'));
  assert.ok(s.notes.some((x) => x.message === 'GitHub token saved for octo.'));
  const setTok = conn.calls.find((c) => c.m === 'git.github.setToken');
  assert.deepEqual(setTok.p, { token: TOKEN });
  const pub = conn.calls.find((c) => c.m === 'git.github.publish');
  assert.deepEqual(pub.p, { ws: WS, name: 'demo', private: false });
  assert.ok(!('description' in conn.calls.find((c) => c.m === 'git.createRepo').p), 'a skipped description is not sent');
  assert.equal(r.github.fullName, 'octo/demo');
  // The token never reaches a notification.
  assert.ok(s.notes.every((x) => !String(x.message).includes(TOKEN)));
});

/* ------------------------------------------------------------------ publish / token commands */

test('newrepo: publishRepository publishes a repository of the open folder', async () => {
  const conn = fakeConn(services());
  const s = scriptUi([
    ['pick', (a) => { assert.deepEqual(a.items.map((i) => i.label), ['Publish as a private repository', 'Publish as a public repository']); return a.items[0]; }],
    ['text', (o) => { assert.equal(o.value, 'proj'); return 'proj'; }],
    ['text', ''],
    ['confirm', (o) => { assert.equal(o.confirmLabel, 'Publish Private Repository'); assert.equal(o.detail, 'Folder: C:\\work\\proj\nGitHub: octo/proj, private'); return true; }],
  ]);
  const r = await publishRepository({ conn, ui: s.ui, ws: WS, root: 'C:\\work\\proj' });
  assert.deepEqual(conn.methods(), ['git.github.status', 'git.github.publish']);
  assert.deepEqual(conn.calls[1].p, { ws: WS, name: 'proj', private: true, root: 'C:\\work\\proj' });
  assert.deepEqual(r, { fullName: 'octo/proj', url: 'https://github.com/octo/proj' });

  const old = fakeConn(services({ 'git.github.status': rpcErr('E_NOMETHOD', 'unknown method') }));
  const s2 = scriptUi([]);
  assert.equal(await publishRepository({ conn: old, ui: s2.ui, ws: WS, root: 'C:\\work\\proj' }), null);
  assert.ok(s2.notes.some((n) => n.message === UPDATE_TEXT));
});

test('newrepo: addGitHubToken / removeGitHubToken', async () => {
  const conn = fakeConn({ 'git.github.setToken': rpcErr('E_GH_NOSTORE', 'this PC cannot save a GitHub token (no keychain): use GitHub CLI (gh auth login) instead') });
  const s = scriptUi([['confirm', true], ['text', TOKEN]]);
  assert.equal(await addGitHubToken({ conn, ui: s.ui }), null);
  assert.ok(s.notes.some((n) => /^This PC cannot save a GitHub token/.test(n.message) && n.severity === 'error'));

  const conn2 = fakeConn({ 'git.github.clearToken': { removed: true } });
  const s2 = scriptUi([['confirm', (o) => { assert.equal(o.message, 'Remove the GitHub token saved on this PC?'); assert.equal(o.confirmLabel, 'Remove'); return true; }]]);
  assert.equal(await removeGitHubToken({ conn: conn2, ui: s2.ui }), true);
  assert.deepEqual(conn2.methods(), ['git.github.clearToken']);

  const conn3 = fakeConn({});
  const s3 = scriptUi([['confirm', false]]);
  assert.equal(await addGitHubToken({ conn: conn3, ui: s3.ui }), null);
  assert.deepEqual(conn3.methods(), [], 'cancelled: nothing sent');
});

test('newrepo: startTerminal types the command into a new terminal of the PC', async () => {
  const conn = fakeConn({ 'pty.create': { id: 't1' }, 'pty.input': true });
  await startTerminal(conn, GH_LOGIN_CMD, { cwd: PARENT, ws: WS });
  assert.deepEqual(conn.calls[0].p, { title: 'GitHub sign-in', cwd: PARENT, ws: WS });
  assert.deepEqual(conn.calls[1].p, { id: 't1', d: `${GH_LOGIN_CMD}\r` });
});

test('newrepo: desktopRepoUi text — validation rows, accept row, a secret is never echoed', async () => {
  const seen = [];
  const wb = {
    async quickPick(items, opts) {
      seen.push(opts);
      const rows = await items(opts.value);
      return rows[0];
    },
    dialog: async (o) => { seen.push(o); return 0; },
    notify: () => ({ close() {} }),
  };
  const ui = desktopRepoUi(wb);
  assert.equal(await ui.text({ title: 'T', value: 'demo', validate: () => null, acceptLabel: (v) => `Create C:\\work\\${v}` }), 'demo');
  assert.equal(seen[0].password, false);
  const secret = await ui.text({ title: 'GitHub Token', value: TOKEN, secret: true, validate: tokenProblem });
  assert.equal(secret, TOKEN);
  assert.equal(seen[1].password, true);
  const rows = await (async () => {
    let captured = null;
    await desktopRepoUi({ quickPick: async (items, o) => { captured = await items(o.value); return null; } }).text({ value: TOKEN, secret: true, validate: () => null });
    return captured;
  })();
  assert.ok(rows.every((r) => !r.label.includes(TOKEN)), 'the token is not shown');
  let problemRows = null;
  await desktopRepoUi({ quickPick: async (items) => { problemRows = await items('a b'); return null; } }).text({ validate: (v) => repoNameProblem(v) });
  assert.equal(problemRows[0].value, null);
  assert.equal(await ui.confirm({ message: 'm', detail: 'one', confirmLabel: 'Go' }), true);
  assert.deepEqual(seen[2].buttons, ['Go', 'Cancel']);
  assert.equal(seen[2].cancelId, 1);
});

test('folders: pickRemoteFolder chooseLabel names the choose row', async () => {
  const conn = fakeConn({
    'fs.roots': [{ name: 'C:', path: 'C:\\', kind: 'drive' }],
    'fs.list': { path: 'C:\\', entries: [{ name: 'work', type: 'dir' }] },
  });
  const titles = [];
  const quickPick = async (items, o) => {
    titles.push(o.title);
    if (items[0].value && items[0].value.go === 'C:\\') return items[0];
    const row = items.find((i) => i.value && 'open' in i.value);
    assert.equal(row.label, '✓ Create the repository in this folder');
    return row;
  };
  const p = await pickRemoteFolder({ conn, quickPick, notify: () => {}, title: 'New Repository: Choose Where to Create It', chooseLabel: '✓ Create the repository in this folder' });
  assert.equal(p, 'C:\\');
  assert.deepEqual(titles, ['New Repository: Choose Where to Create It', 'New Repository: Choose Where to Create It']);
  // Default label unchanged.
  const q2 = async (items) => (items[0].value && items[0].value.go === 'C:\\' && items.length === 1 ? items[0] : items.find((i) => i.label === '✓ Open this folder'));
  assert.equal(await pickRemoteFolder({ conn, quickPick: q2, notify: () => {} }), 'C:\\');
});
