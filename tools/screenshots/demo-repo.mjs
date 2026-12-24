// The sample projects of the README screenshots (tools/screenshots/take-screenshots.mjs). Made up for
// the screenshots; nothing in them is real.
//
// buildDemoRepos({parent, gitEnv}) creates, under `parent` (e.g. C:\dev or /opt/dev):
//   my-app/         the TypeScript todo API of e2e/screenshots/demo-workspace.mjs, with a history the
//                   Source Control Graph can show:
//                     main: Initial commit → request logging → API docs → merge of feature/validation
//                     feature/validation: two commits (merged with --no-ff, the branch label stays)
//                     origin/main (pushed to .tp-demo/my-app.git): + two commits from a teammate
//                       → "Incoming Changes" after the fetch
//                     main: + two local commits not pushed (one adds docs/README.ar.md, Arabic text)
//                       → "Outgoing Changes"
//                   and uncommitted work: src/api/routes.ts staged (M), src/server.ts modified (M),
//                   src/rateLimit.ts + test/rateLimit.test.ts untracked (U);
//   docs-site/      a second small repository (one commit), so the switcher lists two folders;
//   .tp-demo/       the upstream bare repository, the shell helpers (bin/npm, bin/claude) and a copy of
//                   the scripted terminal sessions, plus the marker that says "made by this script".
// Commit dates are relative to now (5 days ago … 2 hours ago), so the Graph reads naturally.

import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import { writeDemoWorkspace } from '../../e2e/screenshots/demo-workspace.mjs';

export const MARKER_NAME = 'created-by-take-screenshots';

const HOUR = 3600 * 1000;
const DAY = 24 * HOUR;

const AUTHORS = {
  you: ['You', 'you@example.com'],
  maya: ['Maya Chen', 'maya@example.com'],
  omar: ['Omar Haddad', 'omar@example.com'],
  sam: ['Sam Lee', 'sam@example.com'],
};

const ARABIC_README = `# تطبيق المهام

واجهة برمجية صغيرة لإدارة المهام، مكتوبة بلغة TypeScript.

## التشغيل

  npm install
  npm run dev

يعمل الخادم على المنفذ PORT=3000.
`;

const FILES = {
  'src/middleware/requestLog.ts': `import type { Request, Response, NextFunction } from 'express';
import { logger } from '../logger';

/** One log line per request: method, path, status and duration. */
export function requestLog(req: Request, res: Response, next: NextFunction) {
  const started = Date.now();
  res.on('finish', () => {
    logger.info(\`\${req.method} \${req.originalUrl} \${res.statusCode} \${Date.now() - started}ms\`);
  });
  next();
}
`,
  'docs/api.md': `# API

| Method | Path | Body | Result |
|---|---|---|---|
| GET | /api/todos | | all todos |
| POST | /api/todos | \`{ title }\` | the new todo |
| PATCH | /api/todos/:id | \`{ title?, done? }\` | the updated todo |
| DELETE | /api/todos/:id | | 204 |
`,
  'src/api/validate.ts': `/** A todo title: 1 to 200 characters, not only spaces. */
export function validTitle(v: unknown): v is string {
  return typeof v === 'string' && v.trim().length > 0 && v.length <= 200;
}

/** A numeric id from a route parameter, or null. */
export function parseId(v: string): number | null {
  const n = Number(v);
  return Number.isInteger(n) && n > 0 ? n : null;
}
`,
  'test/validate.test.ts': `import { describe, expect, it } from 'vitest';
import { parseId, validTitle } from '../src/api/validate';

describe('validate', () => {
  it('accepts a normal title', () => expect(validTitle('Buy milk')).toBe(true));
  it('rejects blank titles', () => expect(validTitle('   ')).toBe(false));
  it('parses ids', () => expect(parseId('42')).toBe(42));
});
`,
  'CONTRIBUTING.md': `# Contributing

1. Fork and clone the repository.
2. \`npm install\`, then \`npm test\` must pass.
3. Open a pull request with a short description of the change.
`,
  'CHANGELOG.md': `# Changelog

## 1.5.0 (unreleased)

- Rate limiting for /api (120 requests a minute per client).
- GET /api/todos/:id.
- An Arabic README (docs/README.ar.md).
`,
  'docs/README.ar.md': ARABIC_README,
};

const DOCS_SITE = {
  'README.md': '# docs-site\n\nThe documentation website of my-app (static pages).\n',
  'index.md': '# my-app\n\nA small todo API. See [the API](api.md).\n',
  'api.md': '# API\n\nGET /api/todos, POST /api/todos, PATCH /api/todos/:id, DELETE /api/todos/:id\n',
};

function write(root, rel, text) {
  const file = path.join(root, ...rel.split('/'));
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, text);
}

/** `git` in `cwd` with the run's git settings, as `who`, at `when` (ms since the epoch). */
function gitIn(cwd, gitEnv, args, { who = 'you', when = Date.now() } = {}) {
  const [name, email] = AUTHORS[who];
  const date = new Date(when).toISOString();
  return execFileSync('git', args, {
    cwd,
    encoding: 'utf8',
    windowsHide: true,
    stdio: ['ignore', 'pipe', 'pipe'],
    env: {
      ...process.env,
      ...gitEnv,
      GIT_AUTHOR_NAME: name,
      GIT_AUTHOR_EMAIL: email,
      GIT_COMMITTER_NAME: name,
      GIT_COMMITTER_EMAIL: email,
      GIT_AUTHOR_DATE: date,
      GIT_COMMITTER_DATE: date,
    },
  }).trim();
}

/** The folders this script owns under `parent`. */
export function demoPaths(parent) {
  const tp = path.join(parent, '.tp-demo');
  return {
    parent,
    tp,
    marker: path.join(tp, MARKER_NAME),
    workspace: path.join(parent, 'my-app'),
    docsSite: path.join(parent, 'docs-site'),
    upstream: path.join(tp, 'my-app.git'),
    bin: path.join(tp, 'bin'),
    session: path.join(tp, 'demo-session.mjs'),
  };
}

/**
 * Refuse to touch folders this script did not create: my-app, docs-site and .tp-demo may only exist
 * when .tp-demo carries the marker (an earlier run), and are removed then.
 */
export function clearPrevious(p) {
  const ours = fs.existsSync(p.marker);
  for (const dir of [p.workspace, p.docsSite, p.tp]) {
    if (!fs.existsSync(dir)) continue;
    if (!ours) throw new Error(`${dir} exists and was not made by this script: remove it or pass --workspace <a new folder>/my-app`);
  }
  if (!ours) return;
  for (const dir of [p.workspace, p.docsSite, p.tp]) fs.rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
}

/** Remove what buildDemoRepos created (only with the marker); the parent too when we made it and it is empty. */
export function removeDemoRepos(p, madeParent) {
  if (!fs.existsSync(p.marker)) return 'demo folders: marker missing, left alone';
  for (const dir of [p.workspace, p.docsSite, p.tp]) {
    try { fs.rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 }); } catch { /* best effort */ }
  }
  try { if (madeParent && !fs.readdirSync(p.parent).length) fs.rmdirSync(p.parent); } catch { /* best effort */ }
  return `removed the demo folders under ${p.parent}`;
}

/** A path for Git Bash on Windows (C:\x\y → /c/x/y); unchanged elsewhere. */
export function shPath(p) {
  if (process.platform !== 'win32') return p;
  return p.replace(/^([A-Za-z]):[\\/]/, (_, d) => `/${d.toLowerCase()}/`).replace(/\\/g, '/');
}

/** C:\x\y → C:/x/y (a path a native program accepts from a POSIX shell without conversion). */
const fwd = (p) => p.replace(/\\/g, '/');

/**
 * The shell helpers: `npm test`, `npm run dev` and `claude` run the scripted sessions
 * (demo-session.mjs) instead of the real programs. Nothing is installed, built or called.
 */
function writeHelpers(p, sessionSource) {
  fs.mkdirSync(p.bin, { recursive: true });
  fs.copyFileSync(sessionSource, p.session);
  const node = shPath(process.execPath);
  const session = fwd(p.session);
  const npm = `#!/bin/sh
# demo stand-in for npm (README screenshots): canned output, nothing runs
case "$1 $2" in
  "run dev"*) m=dev ;;
  "test "*|"run test") m=test ;;
  *) echo "npm (demo): only 'npm test' and 'npm run dev' are scripted" >&2; exit 1 ;;
esac
exec "${node}" "${session}" "$m"
`;
  const claude = `#!/bin/sh
# demo stand-in for an AI coding agent (README screenshots): canned output, no AI service is called
exec "${node}" "${session}" agent
`;
  for (const [name, text] of [['npm', npm], ['claude', claude]]) {
    const file = path.join(p.bin, name);
    fs.writeFileSync(file, text);
    try { fs.chmodSync(file, 0o755); } catch { /* Windows */ }
  }
}

/**
 * Build everything (see the file header). `parent` must not hold my-app / docs-site / .tp-demo of
 * anyone else (clearPrevious). → the paths of demoPaths() plus {madeParent}.
 */
export function buildDemoRepos({ parent, gitEnv, sessionSource, tmpDir = os.tmpdir() }) {
  const p = demoPaths(parent);
  clearPrevious(p);
  const madeParent = !fs.existsSync(parent);
  fs.mkdirSync(p.tp, { recursive: true });
  fs.writeFileSync(p.marker, 'created by tools/screenshots/take-screenshots.mjs; removed at the end of the run\n');
  writeHelpers(p, sessionSource);

  const now = Date.now();
  const at = (msAgo) => now - msAgo;
  const ws = p.workspace;
  const g = (args, who, when) => gitIn(ws, gitEnv, args, { who, when });

  // 1. The sample project: one commit plus work in progress (demo-workspace.mjs). Its first commit
  //    gets a recent date and our author (--amend --only: a plain --amend would also commit the
  //    staged routes.ts); the work in progress waits in a stash meanwhile.
  writeDemoWorkspace(ws);
  g(['config', 'user.name', AUTHORS.you[0]], 'you', at(0));
  g(['config', 'user.email', AUTHORS.you[1]], 'you', at(0));
  const first = new Date(at(6 * DAY)).toISOString();
  g(['commit', '-q', '--amend', '--only', '--no-edit', `--author=${AUTHORS.maya[0]} <${AUTHORS.maya[1]}>`, `--date=${first}`], 'maya', at(6 * DAY));
  g(['stash', 'push', '-q', '--include-untracked', '-m', 'rate limiter (work in progress)'], 'you', at(0));

  const commit = (files, message, who, when) => {
    for (const rel of files) write(ws, rel, FILES[rel]);
    g(['add', '--', ...files], who, when);
    g(['commit', '-q', '-m', message], who, when);
  };

  // 2. main and feature/validation (merged with --no-ff).
  commit(['src/middleware/requestLog.ts'], 'Add request logging middleware', 'maya', at(5 * DAY));
  g(['branch', 'feature/validation'], 'you', at(0));
  commit(['docs/api.md'], 'Document the API endpoints', 'maya', at(4 * DAY + 3 * HOUR));
  g(['checkout', '-q', 'feature/validation'], 'you', at(0));
  commit(['src/api/validate.ts'], 'Add input validation helpers', 'omar', at(4 * DAY));
  commit(['test/validate.test.ts'], 'Test title and id validation', 'omar', at(3 * DAY + 20 * HOUR));
  g(['checkout', '-q', 'main'], 'you', at(0));
  g(['merge', '-q', '--no-ff', '-m', "Merge branch 'feature/validation'", 'feature/validation'], 'maya', at(3 * DAY + 2 * HOUR));

  // 3. The upstream: a bare repository, main pushed and tracked.
  gitIn(p.tp, gitEnv, ['init', '-q', '--bare', p.upstream]);
  gitIn(p.tp, gitEnv, ['--git-dir', p.upstream, 'symbolic-ref', 'HEAD', 'refs/heads/main']);
  g(['remote', 'add', 'origin', p.upstream], 'you', at(0));
  g(['push', '-q', '-u', 'origin', 'main'], 'you', at(0));

  // 4. A teammate pushes two commits (→ Incoming Changes once fetched).
  const mate = fs.mkdtempSync(path.join(tmpDir, 'tp-demo-mate-'));
  try {
    const clone = path.join(mate, 'my-app');
    gitIn(mate, gitEnv, ['clone', '-q', p.upstream, clone]);
    const pkg = path.join(clone, 'package.json');
    fs.writeFileSync(pkg, fs.readFileSync(pkg, 'utf8').replace('"version": "1.4.0"', '"version": "1.4.1"'));
    gitIn(clone, gitEnv, ['commit', '-q', '-am', 'Bump version to 1.4.1'], { who: 'sam', when: at(26 * HOUR) });
    write(clone, 'CONTRIBUTING.md', FILES['CONTRIBUTING.md']);
    gitIn(clone, gitEnv, ['add', 'CONTRIBUTING.md'], { who: 'sam', when: at(20 * HOUR) });
    gitIn(clone, gitEnv, ['commit', '-q', '-m', 'Add a contributing guide'], { who: 'sam', when: at(20 * HOUR) });
    gitIn(clone, gitEnv, ['push', '-q', 'origin', 'main'], { who: 'sam', when: at(20 * HOUR) });
  } finally {
    fs.rmSync(mate, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
  }

  // 5. Two local commits that are not pushed (→ Outgoing Changes), then the fetch.
  commit(['docs/README.ar.md'], 'Add an Arabic README', 'you', at(6 * HOUR));
  commit(['CHANGELOG.md'], 'Changelog for 1.5.0', 'you', at(2 * HOUR));
  g(['fetch', '-q', 'origin'], 'you', at(0));

  // 6. The work in progress comes back (staged routes.ts stays staged).
  g(['stash', 'pop', '-q', '--index'], 'you', at(0));

  // 7. The second folder.
  for (const [rel, text] of Object.entries(DOCS_SITE)) write(p.docsSite, rel, text);
  const d = (args, who, when) => gitIn(p.docsSite, gitEnv, args, { who, when });
  d(['-c', 'core.autocrlf=false', 'init', '-q', '-b', 'main'], 'you', at(0));
  d(['add', '-A'], 'maya', at(9 * DAY));
  d(['commit', '-q', '-m', 'First version of the docs site'], 'maya', at(9 * DAY));

  return { ...p, madeParent };
}
