// MANIFEST.sha256 of a bundled runtime folder: since M7 only the terminal host (apps/desktop/resources/ptyd/:
// stage-ptyd.mjs writes it, smoke-ptyd.mjs checks it). Until M7 also the Node engine (resources/engine/,
// gone; smoke-engine.mjs, kept until the deletion PR, still reads that layout). stage-resources.mjs uses
// listFiles for its size log. The file keeps its name until the M7.1 tidy-up (m67-spec §9.2, §14).
//
// Format: one line per file, "<sha256 hex>  <relative path>\n", paths with forward slashes, sorted
// by plain code-unit order, every file except MANIFEST.sha256 itself. The host compares the file
// byte for byte with the one in its runtime copy to decide whether the copy is current.

import { createHash } from 'node:crypto';
import { readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';

export const MANIFEST_NAME = 'MANIFEST.sha256';

/** Relative paths (forward slashes) of every regular file under `root`; throws on symlinks. */
export function listFiles(root) {
  const out = [];
  const walk = (dir, prefix) => {
    for (const d of readdirSync(dir, { withFileTypes: true })) {
      const rel = prefix ? `${prefix}/${d.name}` : d.name;
      if (d.isSymbolicLink()) throw new Error(`symlink in the engine tree: ${rel}`);
      if (d.isDirectory()) walk(join(dir, d.name), rel);
      else if (d.isFile()) out.push(rel);
    }
  };
  walk(root, '');
  return out.sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
}

export function sha256File(file) {
  return createHash('sha256').update(readFileSync(file)).digest('hex');
}

/** The manifest text for `root` (MANIFEST.sha256 itself excluded). */
export function buildManifest(root) {
  return listFiles(root)
    .filter((rel) => rel !== MANIFEST_NAME)
    .map((rel) => `${sha256File(join(root, ...rel.split('/')))}  ${rel}\n`)
    .join('');
}

/** Problems between `root` and its MANIFEST.sha256 (empty array = intact). */
export function verifyManifest(root) {
  let text;
  try {
    text = readFileSync(join(root, MANIFEST_NAME), 'utf8');
  } catch (err) {
    return [`${MANIFEST_NAME} unreadable: ${err.message}`];
  }
  const actual = buildManifest(root);
  if (text === actual) return [];
  const parse = (t) => new Map(t.split('\n').filter(Boolean).map((l) => [l.slice(66), l.slice(0, 64)]));
  const want = parse(text);
  const have = parse(actual);
  const problems = [];
  for (const [rel, hash] of want) {
    if (!have.has(rel)) problems.push(`missing: ${rel}`);
    else if (have.get(rel) !== hash) problems.push(`changed: ${rel}`);
  }
  for (const rel of have.keys()) if (!want.has(rel)) problems.push(`not in the manifest: ${rel}`);
  if (!problems.length) problems.push('manifest text differs (order or format)');
  return problems;
}
