// The DOM's own el.append(...) turns null into the text "null" (it showed under the Welcome page's
// Pair buttons). Parts that may be missing (`cond ? h(...) : null`, `a && h(...)`, helpers that
// return null) go through h(...) or appendChildren(el, [...]) from web/js/ui.js, which skip them.
// Tree rows (renderRow's `row`) are null-safe as well (c-common.js createTree). This reads the
// source only: no DOM, nothing runs.
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
const DIRS = ['web/js', 'apps/desktop/ui'];
// Helpers known to return null when there is nothing to show.
const MAY_BE_NULL = ['computerCodeBox', 'updatesBox'];

function files(dir) {
  const out = [];
  for (const e of fs.readdirSync(dir, { withFileTypes: true })) {
    const p = path.join(dir, e.name);
    if (e.isDirectory()) { if (!/^(node_modules|vendor|dist)$/.test(e.name)) out.push(...files(p)); } else if (/\.m?js$/.test(e.name) && !/\.min\./.test(e.name)) out.push(p);
  }
  return out;
}

/** The top-level text of each `.append(` call's arguments (nested calls and literals dropped). */
function appendCalls(src) {
  const calls = [];
  const re = /([\w$.]+)\.append\(/g;
  let m;
  while ((m = re.exec(src))) {
    let i = m.index + m[0].length;
    let depth = 1;
    const start = i;
    while (i < src.length && depth) {
      const c = src[i];
      if (c === '(') depth++; else if (c === ')') depth--;
      i++;
    }
    const args = src.slice(start, i - 1);
    let top = '';
    let d = 0;
    for (const c of args) {
      if ('([{'.includes(c)) d++;
      if (d === 0) top += c;
      if (')]}'.includes(c)) d--;
    }
    calls.push({ target: m[1], line: src.slice(0, m.index).split('\n').length, top });
  }
  return calls;
}

test('no DOM .append(...) gets a part that may be null (it would show the text "null")', () => {
  const bad = [];
  for (const dir of DIRS) {
    for (const f of files(path.join(ROOT, dir))) {
      for (const c of appendCalls(fs.readFileSync(f, 'utf8'))) {
        if (c.target === 'row' || c.target.endsWith('.row')) continue; // createTree rows filter null
        const nullable = /:\s*null\b|\bnull\s*:|&&/.test(c.top)
          || MAY_BE_NULL.some((fn) => new RegExp(`(^|[^\\w$.])${fn}\\b`).test(c.top));
        if (nullable) bad.push(`${path.relative(ROOT, f)}:${c.line} ${c.target}.append(${c.top.replace(/\s+/g, ' ').trim().slice(0, 90)})`);
      }
    }
  }
  assert.deepEqual(bad, [], 'use appendChildren(el, [...]) from web/js/ui.js for parts that may be null');
});
