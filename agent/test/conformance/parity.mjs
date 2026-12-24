// conformance-parity (m67-spec §11.3, §12.1): every test id ran in every cell, nothing failed, skips on the new
// target ⊆ node-only.json (or a platform skip, below), every part-owning file asserted its owner on the new
// target's cells, and no test file has a silent `process.platform` early return. Usage: node parity.mjs <dir with
// conf-<target>-<os>.xml and owners-<target>-<os>.txt> [newTarget=rust]
//   M6 matrix [svc, door]: `node parity.mjs conf-results door`
//   M7 matrix [node, rust] (WP7): `node parity.mjs conf-results rust` (the rust front door owns every part:
//   requireOwner writes "door" as the owner, accepted for the new target as well as its own name).
//   Phase C matrix [rust] (m67 WP7, the deletion PR): `node parity.mjs conf-results rust`. With one target there
//   is no other target on the same OS to share a platform skip with, so a skip also counts as a platform skip
//   when the same test passed in a cell of the same target on another OS ("macOS only", "no SIGTERM on Windows").
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const [dir = '.', newTarget = 'rust'] = process.argv.slice(2);
const nodeOnly = JSON.parse(fs.readFileSync(path.join(HERE, 'node-only.json'), 'utf8'));
const OWNING = { '82-relay-client.test.mjs': 'relay', '88-syncnet.test.mjs': 'relay', '95-handover.test.mjs': 'relay', '86-screen-system.test.mjs': 'helper' };
const problems = [];
const unxml = (s) => s.replace(/&quot;/g, '"').replace(/&apos;/g, "'").replace(/&lt;/g, '<').replace(/&gt;/g, '>').replace(/&amp;/g, '&');
const listed = (file, name) => [`${file}::${name}`, `${file}::*`].some((k) => typeof nodeOnly[k] === 'string') || Object.keys(nodeOnly).some((k) => k.endsWith(`::${name}`));

const cells = {};
for (const f of fs.readdirSync(dir).filter((x) => /^conf-.+\.xml$/.test(x))) {
  const [, target, os] = f.match(/^conf-([^-]+)-(.+)\.xml$/) ?? [];
  const xml = fs.readFileSync(path.join(dir, f), 'utf8');
  const tests = new Map();
  let suite = '';
  // Node's junit reporter escapes `"` but not `>` in attribute values (a test name, a `failure="…"` message):
  // an element's attributes are matched quote-aware, never with [^>]*.
  for (const m of xml.matchAll(/<testsuite\b((?:[^>"]|"[^"]*")*)>|<testcase\b((?:[^>"]|"[^"]*")*?)(\/>|>([\s\S]*?)<\/testcase>)/g)) {
    if (m[1] !== undefined) {
      suite = unxml((m[1].match(/\bname="([^"]*)"/) ?? [])[1] ?? '');
      continue;
    }
    const attr = (k) => unxml((m[2].match(new RegExp(`\\b${k}="([^"]*)"`)) ?? [])[1] ?? '');
    // The file when the reporter gives it, else the enclosing describe (names are unique per file here).
    // path.win32.basename: the Windows cells' paths use backslashes and this job runs on Linux.
    const id = `${attr('file') ? path.win32.basename(attr('file')) : suite}::${attr('name')}`;
    const body = m[4] ?? '';
    const r = /<failure\b/.test(body) ? 'fail' : /<skipped\b/.test(body) ? 'skip' : 'pass';
    // The same name twice in one file (71: one describe per terminal host): the worst result counts, so a
    // failure is never hidden behind a later pass.
    const rank = { pass: 0, skip: 1, fail: 2 };
    if (!tests.has(id) || rank[r] > rank[tests.get(id)]) tests.set(id, r);
  }
  cells[f] = { target, os, tests };
}
const names = Object.keys(cells);
if (!names.length) problems.push(`no conf-*.xml in ${dir}`);
const ids = new Set(names.flatMap((n) => [...cells[n].tests.keys()]));
for (const n of names) {
  const { target, os, tests } = cells[n];
  // A skip the other targets on the same OS share (a platform skip such as "macOS only") is not a gap.
  const sameOs = names.filter((x) => x !== n && cells[x].os === os);
  const sharedSkip = (id) => sameOs.length > 0 && sameOs.every((x) => cells[x].tests.get(id) === 'skip');
  // A skip that passed on another OS of the same target (one target since Phase C) is a platform skip, not a gap.
  const otherOs = names.filter((x) => x !== n && cells[x].target === target && cells[x].os !== os);
  const platformSkip = (id) => otherOs.some((x) => cells[x].tests.get(id) === 'pass');
  for (const id of ids) if (!tests.has(id)) problems.push(`${n}: ${id} did not run`);
  for (const [id, r] of tests) {
    if (r === 'fail') problems.push(`${n}: ${id} failed`);
    const [file, name] = [id.split('::')[0], id.split('::').slice(1).join('::')];
    if (r === 'skip' && target === newTarget && !listed(file, name) && !sharedSkip(id) && !platformSkip(id)) problems.push(`${n}: ${id} skipped (not in node-only.json)`);
  }
  if (target === newTarget) {
    const ownersFile = path.join(dir, n.replace(/^conf-/, 'owners-').replace(/\.xml$/, '.txt'));
    const owners = fs.existsSync(ownersFile) ? fs.readFileSync(ownersFile, 'utf8') : '';
    for (const [file, part] of Object.entries(OWNING)) {
      const ran = fs.existsSync(path.join(HERE, file));
      if (ran && !owners.split('\n').some((l) => l === `${file}\t${part}\t${newTarget}` || l === `${file}\t${part}\tdoor`)) problems.push(`${n}: ${file} never asserted that the ${newTarget} owns "${part}" (requireOwner)`);
    }
  }
}
for (const f of fs.readdirSync(HERE).filter((x) => x.endsWith('.test.mjs'))) {
  const src = fs.readFileSync(path.join(HERE, f), 'utf8');
  const bare = /if\s*\([^)]*(process\.platform|IS_WIN|IS_MAC)[^)]*\)\s*(\{\s*)?return\s*;?\s*(\}|\n)/;
  if (bare.test(src)) problems.push(`${f}: a process.platform check followed by a bare return (use t.skip or requireCap)`);
}
for (const p of problems) console.error(`parity: ${p}`);
console.log(`parity: ${names.length} cells, ${ids.size} test ids, ${problems.length} problems`);
process.exit(problems.length ? 1 : 0);
