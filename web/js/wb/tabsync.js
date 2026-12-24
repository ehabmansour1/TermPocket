// Live editor tabs of a shared folder (Mirror): the merge of this device's tabs with the folder's
// `editors` state key (wb.state, PROTOCOL §10.10) as another device wrote it. Pure: no DOM, no I/O
// (unit tests: agent/test/wb-tabsync.test.mjs).
//
//   editors = {v: 1, tabs: [{path, ref?, preview?}] (at most 40), active: <tab key> | null}
//
// A tab key is 'file:<pathKey>' or 'diff:<ref>:<pathKey>' (pathKey: no trailing separator, lower
// case), the same on every device. reconcileTabs() is a 3-way merge against the document as it was
// last applied or written on this device (`base`), so neither side's changes are lost:
//
// * tabs opened here since base stay (after their neighbour here); tabs closed here stay closed;
// * tabs opened / closed on the other device are opened / closed here; order and preview come from
//   the other device (from this one when only this one changed them since base);
// * a tab closed on the other device whose file has unsaved changes here, and that is the file's
//   last tab, is held: kept here and never written;
// * local-only tabs are kept as they are and never written: 'disk' compares (the file on disk
//   against this device's unsaved text), 'sync:*' compares (Upload/Get), held tabs, and the tabs past
//   the first 40.

export const STATE_TABS_MAX = 40;

/** The case-insensitive key of a path (base.js pathKey). */
export const pathKeyOf = (p) => String(p || '').replace(/[\\/]+$/, '').toLowerCase();

/** The key of a tab: 'file:<pathKey>', or 'diff:<ref>:<pathKey>' for a compare. */
export const tabKey = (path, ref) => (ref ? `diff:${ref}:${pathKeyOf(path)}` : `file:${pathKeyOf(path)}`);

/** A compare that only makes sense on this device: 'disk' and Upload/Get's 'sync:<stream>[:merged]'. */
export function isLocalRef(ref) {
  return ref === 'disk' || (typeof ref === 'string' && ref.startsWith('sync:'));
}

/**
 * An `editors` value → {tabs: [{key, path, ref, preview}], active}: at most 40 tabs, no duplicate
 * keys, no local-only compares; `active` is null unless it is one of the tabs. Anything else → no
 * tabs. Its own output parses to itself.
 */
export function parseTabsDoc(doc) {
  const tabs = [];
  const seen = new Set();
  const list = doc && typeof doc === 'object' && Array.isArray(doc.tabs) ? doc.tabs : [];
  for (const t of list) {
    if (tabs.length >= STATE_TABS_MAX) break;
    if (!t || typeof t !== 'object' || typeof t.path !== 'string' || !t.path) continue;
    const ref = typeof t.ref === 'string' && t.ref ? t.ref : null;
    if (ref && isLocalRef(ref)) continue;
    const key = tabKey(t.path, ref);
    if (seen.has(key)) continue;
    seen.add(key);
    tabs.push({ key, path: t.path, ref, preview: !!t.preview });
  }
  const active = doc && typeof doc === 'object' && typeof doc.active === 'string' && seen.has(doc.active) ? doc.active : null;
  return { tabs, active };
}

/** What makes two `editors` values the same here: tab keys, their preview flags and the active key. */
export function tabsSig(doc) {
  const p = parseTabsDoc(doc);
  return JSON.stringify([p.tabs.map((t) => (t.preview ? `~${t.key}` : t.key)), p.active]);
}

/**
 * The keys of this device's tabs (in order, objects with {key, ref, held?}) that are never written:
 * held tabs, local-only compares, and the tabs past the first 40 of the others.
 */
export function localOnlyKeys(tabs) {
  const out = new Set();
  let n = 0;
  for (const t of Array.isArray(tabs) ? tabs : []) {
    if (!t || typeof t.key !== 'string') continue;
    if (t.held || isLocalRef(t.ref)) out.add(t.key);
    else if (n++ >= STATE_TABS_MAX) out.add(t.key);
  }
  return out;
}

/**
 * The `editors` value of this device's tabs: {v: 1, tabs: [{path, ref?, preview?}], active} without
 * the local-only ones; `active` is null unless it is one of the written tabs.
 */
export function sharedDoc(tabs, active) {
  const skip = localOnlyKeys(tabs);
  const out = [];
  const keys = new Set();
  for (const t of Array.isArray(tabs) ? tabs : []) {
    if (!t || typeof t.key !== 'string' || typeof t.path !== 'string' || skip.has(t.key) || keys.has(t.key)) continue;
    keys.add(t.key);
    out.push({ path: t.path, ref: t.ref || undefined, preview: t.preview || undefined });
  }
  return { v: 1, tabs: out, active: typeof active === 'string' && keys.has(active) ? active : null };
}

/** Insert `extras` (key → entry) into `result`, each after the nearest key before it in `order` that is there. */
function weave(result, order, extras) {
  let prev = null;
  for (const k of order) {
    const e = extras.get(k);
    if (e) {
      const i = prev == null ? 0 : result.findIndex((x) => x.key === prev) + 1;
      result.splice(i, 0, e);
      prev = k;
    } else if (result.some((x) => x.key === k)) prev = k;
  }
}

/**
 * Merge another device's `editors` into this device's tabs.
 *
 * @param {object} o
 * @param {object|null} o.base  the `editors` value last applied or written here (null: none known,
 *   the merge keeps every tab of both sides)
 * @param {Array<{key, path, ref, preview, held?}>} o.local  this device's tabs, in order
 * @param {object|null} o.remote  the `editors` value now
 * @param {(tab) => boolean} [o.dirty]  the tab's file has unsaved changes here
 * @param {Set<string>|string[]} [o.localOnly]  keys never written (default: localOnlyKeys(local))
 * @returns {{tabs: Array<{key, path, ref, preview, held}>, active: string|null, held: string[]}}
 *   tabs: the merged list (a local tab keeps its own path); active: the other device's active tab
 *   when it is one of them, else null; held: the keys of the tabs kept here only for their unsaved
 *   changes (excluded from writes).
 */
export function reconcileTabs({ base = null, local = [], remote = null, dirty = () => false, localOnly } = {}) {
  const R = parseTabsDoc(remote);
  const B = base ? parseTabsDoc(base) : null;
  const L = [];
  const lKeys = new Set();
  for (const t of Array.isArray(local) ? local : []) {
    if (!t || typeof t.key !== 'string' || typeof t.path !== 'string' || lKeys.has(t.key)) continue;
    lKeys.add(t.key);
    L.push(t);
  }
  const lo = localOnly instanceof Set ? localOnly : Array.isArray(localOnly) ? new Set(localOnly) : localOnlyKeys(L);
  const rBy = new Map(R.tabs.map((t) => [t.key, t]));
  const bBy = new Map((B ? B.tabs : []).map((t) => [t.key, t]));
  const entry = (t, over) => ({ key: t.key, path: t.path, ref: t.ref || null, preview: !!t.preview, held: false, ...over });
  const isDirty = (t) => { try { return !!dirty(t); } catch { return false; } };

  // This device's tabs: shared ones stay; local-only ones and those opened here since base stay as
  // they are; the others were closed on the other device.
  const keep = new Map();
  const gone = [];
  for (const t of L) {
    const r = rBy.get(t.key);
    if (r) {
      const b = bBy.get(t.key);
      keep.set(t.key, entry(t, { preview: b && b.preview === r.preview ? !!t.preview : r.preview }));
    } else if (lo.has(t.key) || !bBy.has(t.key)) keep.set(t.key, entry(t, { held: !!t.held }));
    else gone.push(t);
  }
  // The other device's new tabs (a tab closed here since base stays closed).
  const added = new Map(R.tabs.filter((r) => !lKeys.has(r.key) && !bBy.has(r.key)).map((r) => [r.key, entry(r)]));

  // Closed there with unsaved changes here and no other tab of the file left: held (the file tab
  // when there is one).
  const files = new Set([...keep.values(), ...added.values()].map((e) => pathKeyOf(e.path)));
  const byFile = new Map();
  for (const t of gone) {
    const k = pathKeyOf(t.path);
    if (!files.has(k)) byFile.set(k, [...(byFile.get(k) || []), t]);
  }
  for (const list of byFile.values()) {
    const t = list.find((x) => !x.ref && isDirty(x)) || list.find((x) => isDirty(x));
    if (t) keep.set(t.key, entry(t, { held: true }));
  }

  // Order: the other device's, unless only this device reordered the tabs both sides have.
  const common = (list) => list.filter((t) => keep.has(t.key) && rBy.has(t.key) && bBy.has(t.key)).map((t) => t.key).join('\n');
  const localOrder = !!B && common(R.tabs) === common(B.tabs) && common(L) !== common(B.tabs);
  let tabs;
  if (localOrder) {
    tabs = L.filter((t) => keep.has(t.key)).map((t) => keep.get(t.key));
    weave(tabs, R.tabs.map((r) => r.key), added);
  } else {
    tabs = R.tabs.filter((r) => keep.has(r.key) || added.has(r.key)).map((r) => keep.get(r.key) || added.get(r.key));
    weave(tabs, L.map((t) => t.key), new Map([...keep].filter(([k]) => !rBy.has(k))));
  }
  const active = R.active && tabs.some((t) => t.key === R.active) ? R.active : null;
  return { tabs, active, held: tabs.filter((t) => t.held).map((t) => t.key) };
}
