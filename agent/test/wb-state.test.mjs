// The workbench's per-folder state document (web/js/wb/shell.js createStateStore, PROTOCOL §10.10),
// run in Node with a fake source: state.get / state.patch are answered by the test (a patch stays in
// flight until the test acknowledges it), state.changed events are fed in by hand. Covers the values
// carried by state.changed (no state.get), older events, keys in flight (a stale read never
// overwrites them; another device's later change wins after the acknowledgement) and resending.
import test from 'node:test';
import assert from 'node:assert/strict';

globalThis.window = globalThis.window || { addEventListener() {}, removeEventListener() {} };

const { createStateStore } = await import('../../web/js/wb/shell.js');

const WS = '3f9a0c1d2e4b5a69';
const BY = { client: 'c9', device: 'MAC' };
const tick = () => new Promise((resolve) => { setImmediate(resolve); });
const settle = async () => { for (let i = 0; i < 4; i++) await tick(); };

/** A store on a fake folder source; server = what state.get answers. */
function makeStore({ doc = {}, rev = 1, failLoads = 0 } = {}) {
  const server = { doc: JSON.parse(JSON.stringify(doc)), rev };
  const loads = [];
  const patches = [];
  let onChanged = null;
  const handlers = new Map();
  const conn = {
    online: true,
    info: { clientId: 'c1' },
    on(ev, fn) {
      if (!handlers.has(ev)) handlers.set(ev, new Set());
      handlers.get(ev).add(fn);
      return () => handlers.get(ev).delete(fn);
    },
    emit(ev, p) { for (const fn of [...(handlers.get(ev) || [])]) fn(p); },
  };
  const api = {
    load() {
      loads.push(server.rev);
      if (failLoads > 0) { failLoads--; return Promise.reject(Object.assign(new Error('offline'), { code: 'E_OFFLINE' })); }
      return Promise.resolve({ doc: JSON.parse(JSON.stringify(server.doc)), rev: server.rev });
    },
    patch(set, del) {
      return new Promise((resolve, reject) => { patches.push({ set: JSON.parse(JSON.stringify(set)), del: [...del], resolve, reject }); });
    },
    onChanged(fn) { onChanged = fn; return () => { onChanged = null; }; },
  };
  const source = { state: api, can: () => true, windowKey: `ws:${WS}` };
  const st = createStateStore(source, conn);
  const events = [];
  st.onChange((keys, by) => events.push({ keys: [...keys], device: by.device, self: by.self }));
  const changed = (p) => onChanged({ ws: WS, ...p });
  return { st, server, loads, patches, events, changed, conn };
}

test('wb-state: the document is read once; get returns copies', async () => {
  const { st, loads } = makeStore({ doc: { editors: { v: 1, tabs: [{ path: 'a' }], active: null } }, rev: 7 });
  assert.equal(st.shared, true);
  await st.ready;
  assert.deepEqual(loads, [7]);
  const v = st.get('editors');
  assert.deepEqual(v, { v: 1, tabs: [{ path: 'a' }], active: null });
  v.tabs.push({ path: 'b' });
  assert.equal(st.get('editors').tabs.length, 1);
  assert.equal(st.rev, 7);
  assert.equal(st.loaded, true);
  assert.throws(() => st.get('bad key'), /invalid key/);
  st.dispose();
});

test('wb-state: another device\'s values are applied directly (no state.get), older ones are ignored', async () => {
  const { st, loads, events, changed } = makeStore({ doc: { editors: { v: 1, tabs: [] }, viewState: { a: 1 } }, rev: 3 });
  await st.ready;
  changed({ rev: 4, keys: ['editors'], by: BY, values: { editors: { v: 1, tabs: [{ path: 'x' }] } } });
  await settle();
  assert.deepEqual(st.get('editors'), { v: 1, tabs: [{ path: 'x' }] });
  assert.deepEqual(events, [{ keys: ['editors'], device: 'MAC', self: false }]);
  assert.equal(loads.length, 1, 'no state.get for a change that carries its values');
  assert.equal(st.rev, 4);
  // Deleted keys come in `deleted`.
  changed({ rev: 5, keys: ['viewState'], by: BY, deleted: ['viewState'] });
  await settle();
  assert.equal(st.get('viewState'), undefined);
  assert.deepEqual(events[1], { keys: ['viewState'], device: 'MAC', self: false });
  // The same or an older rev changes nothing (and notifies nothing).
  changed({ rev: 4, keys: ['editors'], by: BY, values: { editors: { v: 1, tabs: [{ path: 'old' }] } } });
  changed({ rev: 5, keys: ['viewState'], by: BY, values: { viewState: { stale: true } } });
  await settle();
  assert.deepEqual(st.get('editors'), { v: 1, tabs: [{ path: 'x' }] });
  assert.equal(st.get('viewState'), undefined);
  assert.equal(events.length, 2);
  assert.equal(loads.length, 1);
  st.dispose();
});

test('wb-state: without all the values (none, or too large) the changed keys are read again', async () => {
  const { st, server, loads, events, changed } = makeStore({ doc: { a: 1, b: 2 }, rev: 1 });
  await st.ready;
  server.doc = { a: 10, b: 20, c: 30 };
  server.rev = 2;
  changed({ rev: 2, keys: ['a', 'b'], by: BY, values: { a: 10 } }); // b's value is missing
  await settle();
  assert.equal(loads.length, 2);
  assert.deepEqual([st.get('a'), st.get('b'), st.get('c')], [10, 20, undefined], 'only the changed keys are taken');
  assert.deepEqual(events, [{ keys: ['a', 'b'], device: 'MAC', self: false }]);
  server.doc = { a: 10, b: 21, c: 30 };
  server.rev = 3;
  changed({ rev: 3, keys: ['b'], by: BY }); // an older PC: never any values
  await settle();
  assert.equal(st.get('b'), 21);
  assert.equal(loads.length, 3);
  st.dispose();
});

test('wb-state: this client\'s own events notify self without reading anything', async () => {
  const { st, loads, events, changed } = makeStore({ doc: { a: 1 } });
  await st.ready;
  changed({ rev: 9, keys: ['a'], by: { client: 'c1', device: 'PC' }, values: { a: 99 } });
  await settle();
  assert.equal(st.get('a'), 1, 'its own value is already here');
  assert.deepEqual(events, [{ keys: ['a'], device: 'PC', self: true }]);
  assert.equal(loads.length, 1);
  st.dispose();
});

test('wb-state: a value set here and not sent yet wins over another device\'s change', async () => {
  const { st, patches, events, changed } = makeStore({ doc: { editors: 'base' } });
  await st.ready;
  st.set('editors', 'mine');
  changed({ rev: 5, keys: ['editors'], by: BY, values: { editors: 'theirs' } });
  await settle();
  assert.equal(st.get('editors'), 'mine');
  assert.deepEqual(events, []);
  st.flush();
  await settle();
  assert.deepEqual(patches.map((p) => p.set), [{ editors: 'mine' }]);
  patches[0].resolve({ rev: 6 });
  await settle();
  assert.equal(st.get('editors'), 'mine', 'the PC took this value after theirs');
  assert.deepEqual(events, []);
  st.dispose();
});

test('wb-state: a key in flight is protected; another device\'s change that landed after it wins once acknowledged', async () => {
  const { st, server, patches, events, changed, conn } = makeStore({ doc: { editors: 'base', viewState: 'v0' }, rev: 3 });
  await st.ready;
  st.set('editors', 'mine');
  st.flush();
  await settle();
  assert.equal(patches.length, 1);
  // The other device's change arrives while the patch is in flight: not applied yet.
  changed({ rev: 5, keys: ['editors'], by: BY, values: { editors: 'theirs' } });
  await settle();
  assert.equal(st.get('editors'), 'mine');
  // A full read meanwhile (reconnect) never overwrites the key in flight with the older text.
  server.doc = { editors: 'stale', viewState: 'v1' };
  server.rev = 4;
  conn.emit('ready');
  await settle();
  assert.equal(st.get('editors'), 'mine');
  assert.equal(st.get('viewState'), 'v1');
  assert.deepEqual(events, [{ keys: ['viewState'], device: '', self: false }]);
  // The PC applied this patch (rev 4) before theirs (rev 5): theirs is the PC's value now.
  patches[0].resolve({ rev: 4 });
  await settle();
  assert.equal(st.get('editors'), 'theirs');
  assert.deepEqual(events[1], { keys: ['editors'], device: 'MAC', self: false });
  st.dispose();
});

test('wb-state: a change seen while in flight is dropped when this device\'s patch landed later', async () => {
  const { st, patches, events, changed } = makeStore({ doc: { editors: 'base' }, rev: 3 });
  await st.ready;
  st.set('editors', 'mine');
  st.flush();
  await settle();
  changed({ rev: 4, keys: ['editors'], by: BY, values: { editors: 'theirs' } });
  await settle();
  patches[0].resolve({ rev: 5 });
  await settle();
  assert.equal(st.get('editors'), 'mine');
  assert.deepEqual(events, []);
  // Later changes of the other device apply as usual, older ones do not.
  changed({ rev: 5, keys: ['editors'], by: BY, values: { editors: 'old' } });
  changed({ rev: 6, keys: ['editors'], by: BY, values: { editors: 'newer' } });
  await settle();
  assert.equal(st.get('editors'), 'newer');
  assert.deepEqual(events, [{ keys: ['editors'], device: 'MAC', self: false }]);
  st.dispose();
});

test('wb-state: a change without values seen while in flight is read again after the acknowledgement', async () => {
  const { st, server, loads, patches, events, changed } = makeStore({ doc: { editors: 'base' }, rev: 3 });
  await st.ready;
  st.set('editors', 'mine');
  st.flush();
  await settle();
  changed({ rev: 5, keys: ['editors'], by: BY }); // too large to carry its values
  await settle();
  assert.equal(loads.length, 1, 'nothing to read while the key is in flight');
  server.doc = { editors: 'theirs' };
  server.rev = 5;
  patches[0].resolve({ rev: 4 });
  await settle();
  assert.equal(loads.length, 2);
  assert.equal(st.get('editors'), 'theirs');
  assert.deepEqual(events, [{ keys: ['editors'], device: 'MAC', self: false }]);
  st.dispose();
});

test('wb-state: a failed patch is sent again, but never over a newer value of the same key', async () => {
  const { st, patches, conn } = makeStore({ doc: {} });
  await st.ready;
  st.set('editors', 'one');
  st.set('other', 'x');
  st.flush();
  await settle();
  st.set('editors', 'two');
  st.flush();
  await settle();
  assert.equal(patches.length, 1, 'the second patch waits for the first');
  patches[0].reject(Object.assign(new Error('offline'), { code: 'E_OFFLINE' }));
  await settle();
  assert.equal(patches.length, 2);
  assert.deepEqual(patches[1].set, { editors: 'two' });
  patches[1].resolve({ rev: 2 });
  await settle();
  // 'other' is sent again on reconnect; 'one' is not (a newer value of the key was sent after it).
  conn.emit('ready');
  await settle();
  assert.equal(patches.length, 3);
  assert.deepEqual(patches[2].set, { other: 'x' });
  patches[2].resolve({ rev: 3 });
  await settle();
  assert.equal(st.get('editors'), 'two');
  st.dispose();
});

test('wb-state: a refused (too large) patch is not sent again; a change seen meanwhile is taken', async () => {
  const { st, patches, events, changed } = makeStore({ doc: { editors: 'base' }, rev: 3 });
  await st.ready;
  st.set('editors', 'huge');
  st.flush();
  await settle();
  changed({ rev: 4, keys: ['editors'], by: BY, values: { editors: 'theirs' } });
  await settle();
  patches[0].reject(Object.assign(new Error('too big'), { code: 'E_TOOBIG' }));
  await settle();
  assert.equal(st.get('editors'), 'theirs');
  assert.deepEqual(events, [{ keys: ['editors'], device: 'MAC', self: false }]);
  st.flush();
  await settle();
  assert.equal(patches.length, 1);
  st.dispose();
});

test('wb-state: a document whose first read failed is not loaded until a read succeeds', async () => {
  const { st, conn } = makeStore({ doc: { editors: 'pc' }, rev: 2, failLoads: 1 });
  await st.ready;
  assert.equal(st.loaded, false, 'the editor never writes its tabs over the folder\'s meanwhile');
  assert.equal(st.get('editors'), undefined);
  conn.emit('ready');
  await settle();
  assert.equal(st.loaded, true);
  assert.equal(st.get('editors'), 'pc');
  st.dispose();
});
