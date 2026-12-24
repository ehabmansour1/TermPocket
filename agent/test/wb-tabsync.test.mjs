// Live editor tabs of a shared folder (web/js/wb/tabsync.js, Mirror): the 3-way merge of this
// device's tabs with another device's `editors` state value, the document written from the tabs, and
// that two devices converge (no write goes back and forth). Pure functions: no DOM, no agent.
import test from 'node:test';
import assert from 'node:assert/strict';

import {
  STATE_TABS_MAX, tabKey, pathKeyOf, isLocalRef, parseTabsDoc, tabsSig, localOnlyKeys, sharedDoc, reconcileTabs,
} from '../../web/js/wb/tabsync.js';

const ROOT = 'C:\\proj\\';
const P = (n) => `${ROOT}${n}`;
/** A local tab object as the editor keeps it. */
const tab = (n, { ref = null, preview = false, held = false } = {}) => {
  const t = { key: tabKey(P(n), ref), kind: ref ? 'diff' : 'file', path: P(n), ref, preview };
  if (held) t.held = true;
  return t;
};
/** An `editors` value. */
const doc = (names, active, previews = []) => ({
  v: 1,
  tabs: names.map((n) => (typeof n === 'string' ? { path: P(n), preview: previews.includes(n) || undefined } : { path: P(n.n), ref: n.ref })),
  active: active ? tabKey(P(active), null) : null,
});
const names = (res) => res.tabs.map((t) => (t.ref ? `${t.path.slice(ROOT.length)}@${t.ref}` : t.path.slice(ROOT.length)));
const K = (n, ref = null) => tabKey(P(n), ref);

test('tabsync: keys match on every device (case and trailing separators do not matter)', () => {
  assert.equal(tabKey('C:\\Proj\\A.js', null), 'file:c:\\proj\\a.js');
  assert.equal(tabKey('c:\\proj\\a.js\\', 'HEAD'), 'diff:HEAD:c:\\proj\\a.js');
  assert.equal(pathKeyOf('/home/me/X/'), '/home/me/x');
  assert.equal(isLocalRef('disk'), true);
  assert.equal(isLocalRef('sync:s1'), true);
  assert.equal(isLocalRef('sync:s1:merged'), true);
  assert.equal(isLocalRef('HEAD'), false);
  assert.equal(isLocalRef('range:a..b'), false);
  assert.equal(isLocalRef(null), false);
});

test('tabsync: parseTabsDoc keeps 40 valid, unique, shareable tabs and a known active', () => {
  const many = { tabs: Array.from({ length: 50 }, (_, i) => ({ path: P(`f${i}.js`) })), active: K('f45.js') };
  const p = parseTabsDoc(many);
  assert.equal(p.tabs.length, STATE_TABS_MAX);
  assert.equal(p.active, null, 'the active tab is not among the first 40');
  const q = parseTabsDoc({
    tabs: [null, { path: '' }, { path: 5 }, { path: P('a.js') }, { path: P('A.JS') }, { path: P('a.js'), ref: 'disk' },
      { path: P('a.js'), ref: 'sync:s1' }, { path: P('a.js'), ref: 'HEAD', preview: 1 }],
    active: K('a.js', 'HEAD'),
  });
  assert.deepEqual(q.tabs.map((t) => t.key), [K('a.js'), K('a.js', 'HEAD')]);
  assert.equal(q.tabs[1].preview, true);
  assert.equal(q.active, K('a.js', 'HEAD'));
  for (const bad of [null, undefined, 7, 'x', { tabs: 'no' }, []]) assert.deepEqual(parseTabsDoc(bad), { tabs: [], active: null });
  assert.deepEqual(parseTabsDoc(q), q, 'its own output parses to itself');
});

test('tabsync: sharedDoc leaves out held tabs, local compares and the tabs past 40', () => {
  const tabs = [tab('a.js'), tab('a.js', { ref: 'disk' }), tab('b.js', { held: true }), tab('c.js', { ref: 'sync:s1' }), tab('d.js', { preview: true })];
  for (let i = 0; i < 45; i++) tabs.push(tab(`f${i}.js`));
  const d = sharedDoc(tabs, K('d.js'));
  assert.equal(d.v, 1);
  assert.equal(d.tabs.length, STATE_TABS_MAX);
  assert.deepEqual(d.tabs.slice(0, 3), [{ path: P('a.js'), ref: undefined, preview: undefined }, { path: P('d.js'), ref: undefined, preview: true }, { path: P('f0.js'), ref: undefined, preview: undefined }]);
  assert.equal(d.active, K('d.js'));
  assert.equal(sharedDoc(tabs, K('b.js')).active, null, 'a held tab is never the shared active one');
  assert.equal(sharedDoc(tabs, K('f44.js')).active, null, 'nor one past the first 40');
  const lo = localOnlyKeys(tabs);
  assert.ok(lo.has(K('a.js', 'disk')) && lo.has(K('b.js')) && lo.has(K('c.js', 'sync:s1')) && lo.has(K('f44.js')));
  assert.ok(!lo.has(K('a.js')) && !lo.has(K('f37.js')));
  assert.ok(lo.has(K('f38.js')), 'a, d and f0…f37 are the 40 written tabs');
});

test('tabsync: tabsSig ignores the path case and the document version, not preview or active', () => {
  const a = { v: 1, tabs: [{ path: 'C:\\Proj\\a.js' }], active: 'file:c:\\proj\\a.js' };
  const b = { tabs: [{ path: 'c:\\proj\\A.js' }], active: 'file:c:\\proj\\a.js' };
  assert.equal(tabsSig(a), tabsSig(b));
  assert.notEqual(tabsSig(a), tabsSig({ ...b, active: null }));
  assert.notEqual(tabsSig(a), tabsSig({ tabs: [{ path: 'c:\\proj\\a.js', preview: true }], active: 'file:c:\\proj\\a.js' }));
  assert.equal(tabsSig(null), tabsSig({ v: 1, tabs: [], active: null }));
});

test('tabsync: the other device opened and closed tabs, reordered them and chose the active one', () => {
  const base = doc(['a.js', 'b.js', 'c.js'], 'a.js');
  const local = [tab('a.js'), tab('b.js'), tab('c.js')];
  const remote = doc(['c.js', 'a.js', 'd.js'], 'd.js');
  const res = reconcileTabs({ base, local, remote });
  assert.deepEqual(names(res), ['c.js', 'a.js', 'd.js']);
  assert.equal(res.active, K('d.js'));
  assert.deepEqual(res.held, []);
  // A kept tab keeps this device's path (spelling); a new one gets the other device's.
  const r2 = reconcileTabs({ base, local: [{ ...tab('a.js'), path: 'C:\\PROJ\\a.js' }], remote: doc(['a.js', 'e.js'], null) });
  assert.deepEqual(r2.tabs.map((t) => t.path), ['C:\\PROJ\\a.js', P('e.js')]);
  assert.equal(r2.active, null);
});

test('tabsync: tabs opened here since base stay, after their neighbour here', () => {
  const base = doc(['a.js', 'b.js'], 'a.js');
  const local = [tab('x.js'), tab('a.js'), tab('t1.js'), tab('t2.js'), tab('b.js')];
  const remote = doc(['a.js', 'b.js', 'u.js'], 'u.js');
  const res = reconcileTabs({ base, local, remote });
  assert.deepEqual(names(res), ['x.js', 'a.js', 't1.js', 't2.js', 'b.js', 'u.js']);
});

test('tabsync: tabs closed here since base stay closed, even if the other side still has them', () => {
  const base = doc(['a.js', 'b.js', 'c.js'], 'a.js');
  const local = [tab('a.js'), tab('c.js')];
  const remote = doc(['a.js', 'b.js', 'c.js', 'd.js'], 'a.js');
  assert.deepEqual(names(reconcileTabs({ base, local, remote })), ['a.js', 'c.js', 'd.js']);
});

test('tabsync: without a base nothing is lost (both sides\' tabs)', () => {
  const res = reconcileTabs({ base: null, local: [tab('a.js'), tab('x.js')], remote: doc(['b.js', 'a.js'], 'b.js') });
  assert.deepEqual(names(res), ['b.js', 'a.js', 'x.js']);
  assert.equal(res.active, K('b.js'));
});

test('tabsync: a tab closed there with unsaved changes here is held, once per file and only as its last tab', () => {
  const base = doc(['a.js', 'b.js', { n: 'b.js', ref: 'HEAD' }, 'c.js'], 'a.js');
  const local = [tab('a.js'), tab('b.js'), tab('b.js', { ref: 'HEAD' }), tab('c.js')];
  const dirtyFiles = new Set([pathKeyOf(P('b.js')), pathKeyOf(P('c.js'))]);
  const dirty = (t) => dirtyFiles.has(pathKeyOf(t.path));
  // b.js (both of its tabs) closed there; c.js closed there but its diff tab stays → c.js is not the last tab.
  const remote = doc(['a.js', { n: 'c.js', ref: 'HEAD' }], 'a.js');
  const res = reconcileTabs({ base, local, remote, dirty });
  assert.deepEqual(names(res), ['a.js', 'b.js', 'c.js@HEAD']);
  assert.deepEqual(res.held, [K('b.js')], 'the file tab is the one held');
  assert.equal(res.tabs[1].held, true);
  // Held tabs are not written, so the other device does not get b.js back.
  assert.equal(tabsSig(sharedDoc(res.tabs, K('a.js'))), tabsSig(remote));
  // A clean file is simply closed.
  const clean = reconcileTabs({ base, local, remote, dirty: () => false });
  assert.deepEqual(names(clean), ['a.js', 'c.js@HEAD']);
});

test('tabsync: a held tab stays held until the other side opens it again', () => {
  const base = doc(['a.js'], 'a.js');
  const local = [tab('a.js'), tab('b.js', { held: true })];
  const still = reconcileTabs({ base, local, remote: doc(['a.js', 'c.js'], 'c.js') });
  assert.deepEqual(names(still), ['a.js', 'b.js', 'c.js']);
  assert.deepEqual(still.held, [K('b.js')]);
  const back = reconcileTabs({ base, local, remote: doc(['b.js', 'a.js'], 'b.js') });
  assert.deepEqual(names(back), ['b.js', 'a.js']);
  assert.deepEqual(back.held, []);
  assert.equal(back.tabs[0].held, false);
});

test('tabsync: local-only tabs are kept as they are and never written', () => {
  const base = doc(['a.js', 'b.js'], 'a.js');
  const local = [tab('a.js'), tab('a.js', { ref: 'disk' }), tab('b.js'), tab('b.js', { ref: 'sync:s1:merged' })];
  for (let i = 0; i < 40; i++) local.push(tab(`f${i}.js`));
  // The last two of f0…f39 are past the first 40 shareable tabs here (a, b, f0…f37).
  const remote = doc(['b.js', { n: 'a.js', ref: 'disk' }], 'b.js'); // an older device wrote its own 'disk' compare
  const res = reconcileTabs({ base, local, remote });
  const got = names(res);
  assert.ok(got.includes('a.js@disk') && got.includes('b.js@sync:s1:merged') && got.includes('f38.js') && got.includes('f39.js'));
  assert.ok(!got.includes('a.js'), 'a.js was closed there');
  assert.equal(got.filter((n) => n === 'a.js@disk').length, 1, 'the other device\'s compare is not taken');
  assert.deepEqual(got.slice(0, 3), ['a.js@disk', 'b.js', 'b.js@sync:s1:merged']);
  // An explicit list of local-only keys is used as given.
  const r2 = reconcileTabs({ base: doc(['a.js', 'z.js'], 'a.js'), local: [tab('a.js'), tab('z.js')], remote: doc(['a.js'], 'a.js'), localOnly: [K('z.js')] });
  assert.deepEqual(names(r2), ['a.js', 'z.js']);
});

test('tabsync: preview comes from the other device, unless only this one changed it', () => {
  const base = doc(['a.js', 'b.js'], 'a.js', ['a.js', 'b.js']);
  // Pinned here (b.js) while the other device pinned a.js: both pins stay.
  const local = [tab('a.js', { preview: true }), tab('b.js', { preview: false })];
  const remote = doc(['a.js', 'b.js'], 'a.js', ['b.js']);
  const res = reconcileTabs({ base, local, remote });
  assert.deepEqual(res.tabs.map((t) => t.preview), [false, false]);
  // The other device's preview of a tab new to the base wins.
  const r2 = reconcileTabs({ base: doc(['a.js'], 'a.js'), local: [tab('a.js'), tab('n.js', { preview: false })], remote: doc(['a.js', 'n.js'], 'n.js', ['n.js']) });
  assert.equal(r2.tabs[1].preview, true);
});

test('tabsync: order comes from the other device, unless only this one reordered', () => {
  const base = doc(['a.js', 'b.js', 'c.js'], 'a.js');
  // Dragged here (c before a), the other device only added d.js: the drag stays, d.js after its neighbour there.
  const local = [tab('c.js'), tab('a.js'), tab('b.js')];
  const added = reconcileTabs({ base, local, remote: doc(['a.js', 'b.js', 'c.js', 'd.js'], 'd.js') });
  assert.deepEqual(names(added), ['c.js', 'd.js', 'a.js', 'b.js']);
  // Both reordered: the other device's order wins.
  const both = reconcileTabs({ base, local, remote: doc(['b.js', 'a.js', 'c.js'], 'a.js') });
  assert.deepEqual(names(both), ['b.js', 'a.js', 'c.js']);
});

test('tabsync: the active tab is the other device\'s only when it is one of the merged tabs', () => {
  const base = doc(['a.js', 'b.js'], 'a.js');
  const local = [tab('a.js')]; // b.js closed here
  const res = reconcileTabs({ base, local, remote: doc(['a.js', 'b.js'], 'b.js') });
  assert.deepEqual(names(res), ['a.js']);
  assert.equal(res.active, null);
});

test('tabsync: two devices converge in at most one write each way', () => {
  // X opened t.js (not written yet) while Y opened u.js; both start from the same base.
  const base = doc(['a.js'], 'a.js');
  const xTabs = [tab('a.js'), tab('t.js')];
  const yDoc = doc(['a.js', 'u.js'], 'u.js');
  const x = reconcileTabs({ base, local: xTabs, remote: yDoc });
  assert.deepEqual(names(x), ['a.js', 't.js', 'u.js']);
  // X writes the merge (its own active choice since the base: t.js) …
  const xDoc = sharedDoc(x.tabs, K('t.js'));
  assert.notEqual(tabsSig(xDoc), tabsSig(yDoc));
  // … Y (base: what it wrote) takes it as it is: nothing left to write back.
  const y = reconcileTabs({ base: yDoc, local: [tab('a.js'), tab('u.js')], remote: xDoc });
  assert.deepEqual(names(y), ['a.js', 't.js', 'u.js']);
  assert.equal(tabsSig(sharedDoc(y.tabs, y.active)), tabsSig(xDoc));
  // And X, receiving its own document again, is unchanged.
  const again = reconcileTabs({ base: xDoc, local: x.tabs, remote: xDoc });
  assert.deepEqual(names(again), names(x));
});

test('tabsync: input that is not a tab list is ignored', () => {
  const res = reconcileTabs({ base: 'junk', local: [null, 3, { key: 1 }, tab('a.js'), tab('a.js')], remote: 42 });
  assert.deepEqual(names(res), ['a.js']);
  assert.deepEqual(reconcileTabs(), { tabs: [], active: null, held: [] });
  const throwing = reconcileTabs({ base: doc(['a.js'], null), local: [tab('a.js')], remote: doc([], null), dirty: () => { throw new Error('x'); } });
  assert.deepEqual(names(throwing), [], 'a failing dirty check counts as clean');
});
