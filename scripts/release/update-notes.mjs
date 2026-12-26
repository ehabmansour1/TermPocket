#!/usr/bin/env node
// Prints the "notes" of the desktop update feed (latest.json) for one version, as plain text: the update
// window of the desktop app shows them under "What's new" (as text, never as HTML), and a self-hosted
// relay copies them into its mirror. Used by .github/workflows/desktop-release.yml.
//
//   node scripts/release/update-notes.mjs 2.4.0 [--repo owner/name] [--tag desktop-v2.4.0]
//   node scripts/release/update-notes.mjs --self-test
//
// From the "## <version>" section of CHANGELOG.md it keeps the intro paragraphs (before the first "### ")
// and the "### Highlights" list (the whole section when it has no Highlights), as plain text: headings on
// their own line without "### ", **bold**, *italic* and `code` without their marks, [text](url) as text,
// "- " bullets as "• ", the lines of one paragraph or bullet joined, at most one blank line in a row. It
// is cut at a line break to at most 3000 characters ("…" when cut), then a blank line and
// "Full notes: https://github.com/<repo>/releases/tag/<tag>". Without a section: "TermPocket <version>:
// <that url>".
//
// Node built-ins only; importing it has no side effects (release-notes.mjs prints on import, so its
// extractSection is copied here, not imported).
import fs from 'node:fs';
import path from 'node:path';
import assert from 'node:assert/strict';
import { fileURLToPath } from 'node:url';

/** Longest notes body before the "Full notes" line, in characters. */
export const MAX_NOTES = 3000;

/** The body of "## <version>" (also "## v1.0.0", "## [1.0.0] - date") up to the next "## " heading. */
export function extractSection(text, ver) {
  const lines = text.split(/\r?\n/);
  const esc = ver.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const head = new RegExp(`^##\\s+\\[?v?${esc}\\]?(\\s|$)`);
  const start = lines.findIndex((l) => head.test(l));
  if (start < 0) return null;
  let end = lines.findIndex((l, i) => i > start && /^##\s/.test(l));
  if (end < 0) end = lines.length;
  return lines.slice(start + 1, end).join('\n').trim();
}

/** The part of a section the update window shows: the intro and "### Highlights", else all of it. */
export function pickParts(section) {
  const lines = section.split('\n');
  const heads = [];
  lines.forEach((l, i) => {
    if (/^###\s/.test(l)) heads.push(i);
  });
  const hi = heads.find((i) => /^###\s+highlights\s*$/i.test(lines[i]));
  if (hi === undefined) return section;
  const intro = heads.length ? lines.slice(0, heads[0]) : lines;
  const next = heads.find((i) => i > hi);
  const highlights = lines.slice(hi, next === undefined ? lines.length : next);
  return [...intro, '', ...highlights].join('\n');
}

/** Inline markdown of one line as plain text: links, code spans, bold and italic without their marks. */
export function plainInline(line) {
  const linked = line.replace(/!?\[([^\]\n]+)\]\(([^)\s]+)\)/g, '$1');
  // Code spans keep their content as it is (a "*" inside one is not italic).
  return linked
    .split(/(`[^`\n]+`)/)
    .map((part, i) => {
      if (i % 2 === 1) return part.slice(1, -1);
      return part
        .replace(/\*\*([^*\n]+?)\*\*/g, '$1')
        .replace(/(^|[^\w*])\*(?!\s)([^*\n]+?)\*(?![\w*])/g, '$1$2');
    })
    .join('');
}

/** Markdown (the subset CHANGELOG.md uses) as plain text, one line per paragraph or bullet. */
export function toPlain(md) {
  // Each output line: a prefix ("• " with its indent, "1. ") and its markdown text, which a wrapped line
  // continues; the inline rules run once the lines are joined (a **bold** may span a line break).
  const out = [];
  let open = false; // the last entry of `out` is a paragraph or bullet that a wrapped line continues
  let fence = false;
  const push = (lead, text, verbatim = false) => out.push({ lead, text, verbatim });
  for (const raw of md.split('\n')) {
    const line = raw.replace(/\s+$/, '');
    if (/^\s*```/.test(line)) {
      fence = !fence;
      open = false;
      continue;
    }
    if (fence) {
      push('', line, true);
      continue;
    }
    if (line === '') {
      push('', '');
      open = false;
      continue;
    }
    const heading = /^#{1,6}\s+(.*)$/.exec(line);
    if (heading) {
      push('', heading[1].trim());
      open = false;
      continue;
    }
    const bullet = /^(\s*)[-*+]\s+(.*)$/.exec(line);
    if (bullet) {
      push(`${bullet[1]}• `, bullet[2]);
      open = true;
      continue;
    }
    const numbered = /^(\s*)(\d+[.)])\s+(.*)$/.exec(line);
    if (numbered) {
      push(`${numbered[1]}${numbered[2]} `, numbered[3]);
      open = true;
      continue;
    }
    if (/^\s*[|>]/.test(line)) {
      push('', line.replace(/^\s*>\s?/, ''));
      open = false;
      continue;
    }
    if (open) out[out.length - 1].text += ` ${line.trim()}`;
    else push('', line.trim());
    open = true;
  }
  return out
    .map((l) => (l.verbatim ? l.text : l.lead + plainInline(l.text)))
    .join('\n')
    .replace(/\n{3,}/g, '\n\n')
    .trim();
}

/** `text` cut at a line break to at most `max` characters, with "…" on its own line when cut. */
export function cutNotes(text, max = MAX_NOTES) {
  if (text.length <= max) return text;
  const at = text.lastIndexOf('\n', max - 2);
  if (at <= 0) return `${text.slice(0, max - 1)}…`;
  return `${text.slice(0, at).replace(/\s+$/, '')}\n…`;
}

/**
 * The feed's notes for `version` from the text of CHANGELOG.md.
 * @param {string} changelogText
 * @param {string} version e.g. "2.4.0"
 * @param {string} repo "owner/name"
 * @param {string} tag e.g. "desktop-v2.4.0"
 */
export function updateNotes(changelogText, version, repo, tag) {
  const url = `https://github.com/${repo}/releases/tag/${tag}`;
  const section = extractSection(String(changelogText ?? ''), version);
  const body = section ? cutNotes(toPlain(pickParts(section))) : '';
  if (!body) return `TermPocket ${version}: ${url}`;
  return `${body}\n\nFull notes: ${url}`;
}

/** Built-in checks (`--self-test`): throws on the first failure. */
export function selfTest() {
  const repo = 'example/TermPocket';
  const sample = [
    '# Changelog',
    '',
    '## 9.9.9 — 2026-12-27',
    '',
    '"Sample": one **bold** line that wraps',
    'onto a second line, with `code *stars*` and a [link](https://example.com/x).',
    '',
    'A second *intro* paragraph.',
    '',
    '### Highlights',
    '',
    '- **First.** A bullet that wraps (**Turn on** or **Files',
    '  only**) onto its next line.',
    '- Second, see [docs/relay.md › Updates](docs/relay.md#updates).',
    '',
    '### Added',
    '',
    '- Not in the notes.',
    '',
    '## 9.9.8 — 2026-12-26',
    '',
    '### Changed',
    '',
    '- Only a **Changed** list.',
    '  - A nested bullet.',
    '',
    '## 9.9.7',
    '',
    ...Array.from({ length: 80 }, (_, i) => `- Bullet number ${i} with some words to make it long enough.`),
  ].join('\r\n');

  const n = updateNotes(sample, '9.9.9', repo, 'desktop-v9.9.9');
  assert.equal(
    n,
    [
      '"Sample": one bold line that wraps onto a second line, with code *stars* and a link.',
      '',
      'A second intro paragraph.',
      '',
      'Highlights',
      '',
      '• First. A bullet that wraps (Turn on or Files only) onto its next line.',
      '• Second, see docs/relay.md › Updates.',
      '',
      'Full notes: https://github.com/example/TermPocket/releases/tag/desktop-v9.9.9',
    ].join('\n'),
  );

  // No Highlights: the whole section; headings keep their text on their own line.
  assert.equal(
    updateNotes(sample, '9.9.8', repo, 'desktop-v9.9.8'),
    'Changed\n\n• Only a Changed list.\n  • A nested bullet.\n\n' +
      'Full notes: https://github.com/example/TermPocket/releases/tag/desktop-v9.9.8',
  );

  // Cut at a line break, "…" when cut, never more than MAX_NOTES before the Full notes line.
  const long = updateNotes(sample, '9.9.7', repo, 'desktop-v9.9.7');
  const [body, tail] = long.split('\n\nFull notes: ');
  assert.ok(body.length <= MAX_NOTES, `body ${body.length} > ${MAX_NOTES}`);
  assert.ok(body.endsWith('\n…'), 'a cut body ends with …');
  assert.ok(body.split('\n').slice(0, -1).every((l) => /^• Bullet number \d+ with some words/.test(l)));
  assert.equal(tail, 'https://github.com/example/TermPocket/releases/tag/desktop-v9.9.7');
  assert.equal(cutNotes('x'.repeat(5000)).length, MAX_NOTES);

  // No section: today's one-line notes.
  assert.equal(
    updateNotes(sample, '1.2.3', repo, 'desktop-v1.2.3'),
    'TermPocket 1.2.3: https://github.com/example/TermPocket/releases/tag/desktop-v1.2.3',
  );
  assert.equal(updateNotes('', '1.2.3', repo, 'desktop-v1.2.3').startsWith('TermPocket 1.2.3: '), true);

  // "## 9.9.9" does not match "## 9.9.90", and inline marks inside words stay.
  assert.equal(extractSection('## 9.9.90\n\nx\n', '9.9.9'), null);
  assert.equal(plainInline('a*b*c and 2 * 3 * 4'), 'a*b*c and 2 * 3 * 4');
  assert.equal(plainInline('**x** *y* `z` [t](u)'), 'x y z t');
}

function main(argv) {
  const args = argv.slice(2);
  if (args.includes('--self-test')) {
    try {
      selfTest();
    } catch (e) {
      console.error(`update-notes self-test failed: ${e?.message ?? e}`);
      return 1;
    }
    console.log('update-notes self-test: ok');
    return 0;
  }
  const opt = (name) => {
    const i = args.indexOf(name);
    return i >= 0 ? args.splice(i, 2)[1] : undefined;
  };
  const repo = opt('--repo') ?? 'ehabmansour1/TermPocket';
  const tagArg = opt('--tag');
  const version = String(args[0] ?? '').replace(/^v/, '');
  const tag = tagArg ?? `desktop-v${version}`;
  if (!/^\d+\.\d+\.\d+/.test(version) || !/^[\w.-]+\/[\w.-]+$/.test(repo) || !/^[\w.-]+$/.test(tag)) {
    console.error('usage: update-notes.mjs <version> [--repo owner/name] [--tag desktop-vX.Y.Z] | --self-test');
    return 2;
  }
  const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
  const file = path.join(root, 'CHANGELOG.md');
  const text = fs.existsSync(file) ? fs.readFileSync(file, 'utf8') : '';
  process.stdout.write(`${updateNotes(text, version, repo, tag)}\n`);
  return 0;
}

/** Whether this file is the script node runs (not imported). */
function isMain() {
  if (!process.argv[1]) return false;
  const norm = (p) => (process.platform === 'win32' ? p.toLowerCase() : p);
  return norm(path.resolve(process.argv[1])) === norm(fileURLToPath(import.meta.url));
}

if (isMain()) process.exitCode = main(process.argv);
