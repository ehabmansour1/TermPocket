// TermPocket desktop app — the list of places an editor window opens: the place chip in the title bar
// ("WINDOWS-PC › my-repo", left of ← →) and File › Open Recent... (Ctrl+R, ⌘R on a Mac). Both open
// one quick pick, the PC this window shows first:
//
//   New Window        another window (workbench.action.newWindow)
//   This Mac — NAME   this computer's folders (workspace.recent through app.thisComputer, from any
//                     window), the current one marked, a missing one greyed, "Open Folder on This
//                     Mac…"
//   <PC> · <status>   one section per saved PC: its folders (cached at once, then probed: pcs.js
//                     probePc, at most 2 at a time, not a PC whose pairing was rejected, not again
//                     within 10 s), "Open <PC>" when it lists no folder; an offline PC's rows are greyed ("offline
//                     since 12:40") and choosing one says how to wake it — unless this computer
//                     keeps a copy of that folder (always-on: its sync.links, peer = that PC and
//                     folder; 2.4 with the feature `handoff`: else sync.handoff.map of the row's
//                     path, a subfolder or a worktree of a copied repository): then the row says
//                     "Open the copy on This Mac" and opens it
//   actions           Add a PC…, Clone Repository…, New Repository…
//
// Every folder row of this computer and of a PC that answers has an X (quickPick row button, like VS
// Code's "Remove from Recently Opened"): it removes the folder from that PC's list and ends its
// terminals (folders.js endFolder: it asks first only when one of them still runs something). The
// current folder removed → this window shows its PC without a folder. There is no separate
// "recently opened" section (workbench.js still keeps termpocket.places.v1 for its boot texts).
//
// Choosing a place calls app.openPlace (workbench.js): it opens in this window while that has no folder,
// else in a window of its own, or brings the window that shows it ("open") to the front. With a folder
// here, each row also has a button "Open in This Window" (app.switchTo). Remote strings
// are rendered as text only (base.js quickPick builds rows with h()).

import { kbLabel } from './js/wb/base.js';
import { folderName, endFolder } from './js/wb/folders.js';
import { cacheGet, cachePut, offlineText, routeLabel, trimRecent } from './js/routes.js';
import { probePc, placeLabel } from './js/wb/pcs.js';
import { copyOf, openCopyText, mapOk, hasHandoff } from './js/wb/alwayson.js';

const PROBE_PARALLEL = 2;
const PROBE_GAP_MS = 10000;  // a PC is not probed again within this time
const PC_ROWS_MAX = 10;      // folders listed per PC
const LOCAL_ID = 'local';

const errText = (err) => (err && err.message) || String(err || 'Unknown error');
const isLocalEntry = (m) => !!m && (m.local === true || m.id === LOCAL_ID);
const pathOf = (e) => (e && Array.isArray(e.roots) && typeof e.roots[0] === 'string' ? e.roots[0] : '');
/** "offline since 12:40" (offlineText without the PC's name). */
const offlineSince = (name, seen) => {
  const t = offlineText(name, seen);
  const m = / is (offline.*)$/.exec(t);
  return m ? m[1] : 'offline';
};

/** When each saved PC was last probed from the switcher (shared by every pick of this page). */
const probedAt = new Map();

/**
 * installSwitcher({wb, app, bridge, invoke}): the title bar's place chip and the command
 * workbench.action.openRecent. bridge (workbench.js): machine, place(), machineState(),
 * onMachineState(fn), routeKind, deviceName, deviceId, recent?(), machinesList(), machineConnect(),
 * openFolder(), openLocalFolder(), addPc(), clone(), newRepo(), canOpenFolder,
 * windows?() → [{machineId, ws, current}] (the open windows), pcCall?(id, fn) → fn(call) against that PC (call(m, p, {timeout}) → Promise; the folder X).
 */
export function installSwitcher({ wb, app, bridge }) {
  const tip = `Open Folder or PC (${kbLabel('ctrl+r')})`;
  const conn = app.conn;
  let picking = false;

  /* ---------------------------------------------------------------- the chip */
  function renderChip() {
    const place = { ...bridge.place() };
    if (!place.pcName) place.pcName = bridge.machine.local ? app.thisComputerName() : (bridge.machine.name || 'PC');
    let tone = null;
    let detail = '';
    if (!bridge.machine.local) {
      const ms = typeof bridge.machineState === 'function' ? bridge.machineState() : null;
      if (ms && ms.state === 'rejected') { tone = 'err'; detail = 'pairing rejected'; }
      else if (ms && ms.state === 'offline') { tone = 'err'; detail = offlineSince(place.pcName, ms.since); }
      else if (ms && ms.state === 'connecting') { tone = 'busy'; detail = 'connecting…'; }
      else if (bridge.routeKind === 'relay') { tone = 'warn'; detail = routeLabel('relay'); }
      else if (bridge.routeKind === 'tailscale') detail = routeLabel('tailscale');
    }
    wb.titlebar.setPlace({
      icon: bridge.machine.local ? 'device-desktop' : 'remote',
      label: placeLabel(place),
      detail,
      title: tip,
      tone,
      onClick: () => { openPicker().catch((err) => wb.notify(errText(err), { severity: 'error' })); },
    });
  }
  if (wb.titlebar && typeof wb.titlebar.setPlace === 'function') {
    renderChip();
    if (typeof bridge.onMachineState === 'function') bridge.onMachineState(() => renderChip());
    conn.on('ready', () => renderChip());
    conn.on('status', () => renderChip());
  }

  wb.commands.register('workbench.action.openRecent', 'Open Recent...', () => {
    openPicker().catch((err) => wb.notify(errText(err), { severity: 'error' }));
  }, { category: 'File', keybinding: 'ctrl+r' });

  /* ---------------------------------------------------------------- the pick */
  async function openPicker() {
    if (picking) return;
    picking = true;
    try {
      await runPicker();
    } finally {
      picking = false;
    }
  }

  async function runPicker() {
    const current = { ...bridge.place() };
    const ownId = bridge.machine.id;
    const thisName = app.thisComputerName();
    if (!current.pcName) current.pcName = bridge.machine.local ? thisName : (bridge.machine.name || 'PC');
    let saved = null;            // machines_list without this computer
    let localRecent = null;      // this computer's workspace.recent
    let localError = '';
    let ownRecent = null;        // the window's PC (another PC): workspace.recent over this window's socket
    let windows = [];            // the open windows (bridge.windows)
    let localLinks = null;       // this computer's sync.links: the copies here of other PCs' folders
    const states = new Map();    // id → probePc result
    const checking = new Set();
    let ctl = null;
    // Item values are stable strings (the quick pick keeps the focused row across updates when the
    // value and label are the same); what they stand for is in `picks`, rebuilt with the items.
    const picks = new Map();
    const valueOf = (key, data) => { picks.set(key, data); return key; };

    const statusOf = (id) => {
      if (id === LOCAL_ID) return { state: 'online', since: null };
      if (id === ownId && !bridge.machine.local) {
        const ms = bridge.machineState();
        return { state: ms.state === 'online' ? 'online' : ms.state, since: ms.since || null, route: bridge.routeKind };
      }
      const cached = cacheGet(id) || {};
      const st = states.get(id);
      if (st) return { state: st.status, since: st.lastSeen || cached.lastSeen || null, route: st.routeKind || cached.route || null };
      if (cached.rejected) return { state: 'rejected', since: null };
      if (checking.has(id)) return { state: 'checking', since: cached.lastSeen || null, route: cached.route || null };
      return { state: 'unknown', since: cached.lastSeen || null, route: cached.route || null };
    };
    const savedName = (id) => {
      if (id === LOCAL_ID) return thisName;
      const m = (saved || []).find((x) => x.id === id);
      return (m && String(m.name || '').slice(0, 64)) || (id === ownId ? bridge.machine.name : '') || '';
    };
    const recentOf = (id) => {
      if (id === LOCAL_ID) return localRecent;
      if (id === ownId && !bridge.machine.local && ownRecent) return ownRecent;
      const st = states.get(id);
      if (st && Array.isArray(st.recent)) return st.recent;
      const cached = cacheGet(id);
      return cached && Array.isArray(cached.recent) ? trimRecent(cached.recent) : null;
    };
    const blocked = (id) => {
      const s = statusOf(id);
      return s.state === 'offline' || s.state === 'rejected';
    };
    /** The saved PC's engine machineId (the window's own PC: from its auth when known). */
    const engineOf = (id) => {
      if (id === ownId && !bridge.machine.local && typeof app.pcEngineId === 'function' && app.pcEngineId()) return app.pcEngineId();
      const m = (saved || []).find((x) => x.id === id);
      return m && typeof m.machineId === 'string' ? m.machineId : null;
    };
    /**
     * The copy here of an offline PC's folder (always-on), or null. 2.4: when no link names that folder,
     * this computer maps its path (sync.handoff.map, asked once per row while the pick is open).
     */
    const copyFor = (id, ws, path) => {
      if (!ws || id === LOCAL_ID || statusOf(id).state !== 'offline') return null;
      const c = copyOf(localLinks, engineOf(id), ws);
      if (c) return c;
      const k = `${id}\n${ws}`;
      if (handoffOn && typeof path === 'string' && path && !mapped.has(k)) askMap(id, ws, path, k);
      return mapped.get(k) || null;
    };
    let handoffOn = false;     // this computer's engine lists `handoff` (sync.handoff.map)
    const mapped = new Map();  // `${id}\n${ws}` → the copy sync.handoff.map found (null: asked, or none)
    function askMap(id, ws, path, k) {
      const engineId = engineOf(id);
      if (!engineId) return;
      mapped.set(k, null);
      app.thisComputer.call('sync.handoff.map', { machineId: engineId, path }, { timeout: 15000 }).then((ans) => {
        if (!mapOk(ans)) return;
        mapped.set(k, { ws: ans.ws, root: ans.path, peer: { machineId: engineId, ws } });
        update();
      }).catch(() => {});
    }
    if (typeof app.thisComputer.features === 'function') {
      Promise.resolve().then(() => app.thisComputer.features()).then((f) => { handoffOn = hasHandoff(f); if (handoffOn) update(); }).catch(() => {});
    }
    const blockedText = (id) => {
      const s = statusOf(id);
      return s.state === 'rejected' ? 'pairing rejected' : offlineSince(savedName(id) || 'PC', s.since);
    };

    /** A folder of `id` can be removed from here (the X): this computer's, or of a PC that answers now. */
    const removable = (id) => typeof bridge.pcCall === 'function'
      && (id === LOCAL_ID ? !localError && Array.isArray(localRecent) : statusOf(id).state === 'online');

    /** Another window shows this folder. */
    const inOtherWindow = (id, ws) => !!ws && windows.some((w) => !w.current && w.machineId === id && w.ws === ws);

    function placeItem(p, { sec = 'p' } = {}) {
      const pcName = savedName(p.machineId) || p.pcName || 'PC';
      const off = blocked(p.machineId);
      const isCurrent = p.machineId === current.machineId && (p.ws || null) === (current.ws || null);
      const copy = off ? copyFor(p.machineId, p.ws, p.path) : null;
      const notes = Array.isArray(p.notes) ? p.notes : [];
      const label = p.ws ? (p.name || folderName(p.path) || 'Folder') : `Open ${pcName}`;
      const desc = [p.ws ? pcName : '', isCurrent ? 'current' : '', inOtherWindow(p.machineId, p.ws) ? 'open in another window' : '', off ? blockedText(p.machineId) : '', copy ? openCopyText(app.thisComputerLabel()) : '', p.missing ? '(missing)' : ''].filter(Boolean).join(' · ');
      const data = { kind: 'place', machineId: p.machineId, ws: p.ws || null, name: p.name || '', path: p.path || '', pcName, current: isCurrent, off, missing: !!p.missing, copy };
      const item = {
        label,
        description: desc,
        detail: [copy ? copy.root : p.path, ...notes].filter(Boolean).join(' · ') || undefined,
        icon: p.ws ? 'folder' : (p.machineId === LOCAL_ID ? 'device-desktop' : 'remote'),
        disabled: (off && !copy) || !!p.missing,
        value: valueOf(`${sec}:${p.machineId}/${p.ws || '-'}`, data),
      };
      const buttons = [];
      if (current.ws && !isCurrent && !off && !p.missing && !inOtherWindow(p.machineId, p.ws)) {
        buttons.push({ icon: 'window', tooltip: 'Open in This Window', run: () => openHere(data) });
      }
      if (p.ws && removable(p.machineId)) {
        buttons.push({ icon: 'close', tooltip: 'Remove and end its terminals', run: () => removeFolder(data) });
      }
      if (buttons.length) item.buttons = buttons;
      return item;
    }

    /** This computer's folders and Open Folder on This Mac / This PC… (without a folder: File › Close Folder). */
    function localSection(items) {
      items.push({ type: 'separator', label: `${app.thisComputerLabel()} — ${thisName}` });
      if (localError) items.push({ label: localError, icon: 'warning', disabled: true, value: valueOf('none', { kind: 'none' }) });
      for (const e of (localRecent || []).slice(0, PC_ROWS_MAX)) {
        items.push(placeItem({ machineId: LOCAL_ID, ws: e.ws, name: e.name, path: pathOf(e), pcName: thisName, missing: !!e.missing }, { sec: 'l' }));
      }
      items.push({ label: `Open Folder on ${app.thisComputerLabel()}…`, icon: 'folder-opened', value: valueOf('localFolder', { kind: 'localFolder' }) });
    }
    /** A saved PC: its state, its folders (none: "Open <PC>", the only way to it), Open Folder on it… (the window's own PC). */
    function pcSection(items, m) {
      const name = savedName(m.id) || 'PC';
      const s = statusOf(m.id);
      let state;
      if (s.state === 'online') state = routeLabel(s.route) || 'online';
      else if (s.state === 'offline') state = offlineSince(name, s.since);
      else if (s.state === 'rejected') state = 'pairing rejected';
      else if (s.state === 'checking' || s.state === 'connecting') state = 'checking…';
      else state = '';
      items.push({ type: 'separator', label: state ? `${name} · ${state}` : name });
      const folders = (recentOf(m.id) || []).slice(0, PC_ROWS_MAX);
      for (const e of folders) {
        items.push(placeItem({ machineId: m.id, ws: e.ws, name: e.name, path: pathOf(e), pcName: name, missing: !!e.missing }));
      }
      if (!folders.some((e) => !e.missing) && !(current.machineId === m.id && !current.ws)) items.push(placeItem({ machineId: m.id, ws: null, pcName: name }));
      if (m.id === ownId && !bridge.machine.local) items.push({ label: `Open Folder on ${name}…`, icon: 'folder-opened', value: valueOf('pcFolder', { kind: 'pcFolder' }) });
    }

    function build() {
      picks.clear();
      const items = [];
      items.push({ label: 'New Window', icon: 'empty-window', kb: 'ctrl+shift+n', value: valueOf('newWindow', { kind: 'newWindow' }) });
      // 1. the PC this window shows (this computer, or a saved PC), 2. the others
      const pcs = (saved || []).slice().sort((a, b) => (b.id === ownId ? 1 : 0) - (a.id === ownId ? 1 : 0));
      const own = bridge.machine.local ? null : pcs.find((m) => m.id === ownId) || null;
      if (own) pcSection(items, own);
      localSection(items);
      for (const m of pcs) if (m !== own) pcSection(items, m);
      // 3. actions
      items.push({ type: 'separator', label: '' });
      items.push({ label: 'Add a PC…', icon: 'add', value: valueOf('addPc', { kind: 'addPc' }) });
      items.push({ label: 'Clone Repository…', icon: 'source-control', value: valueOf('clone', { kind: 'clone' }) });
      items.push({ label: 'New Repository…', icon: 'repo', value: valueOf('newRepo', { kind: 'newRepo' }) });
      return items;
    }
    const update = () => { if (ctl && !ctl.closed) ctl.setItems(build()); };

    /** "Open in This Window": the folder (or PC) takes the place of this window's. */
    async function openHere(d) {
      if (ctl) ctl.close();
      await app.switchTo(d.machineId, d.ws, { name: d.name, pcName: d.pcName });
      return false;
    }
    /**
     * The X of a folder row: remove it from its PC's list and end its terminals (endFolder asks
     * first only when one of them still runs something) → true: removed (the row goes), false:
     * cancelled. Throws when the PC refused (quickPick shows the error). This window's own folder
     * removed → the window shows its PC without a folder.
     */
    async function removeFolder(d) {
      const name = d.name || folderName(d.path) || 'this folder';
      if (await openElsewhere(d)) throw new Error(`${name} is open in another window. Close that window first.`);
      const removed = await bridge.pcCall(d.machineId, (call) => endFolder({ call, ws: d.ws, name, dialog: (o) => wb.dialog(o) }));
      if (!removed) return false;
      dropFolder(d.machineId, d.ws); // the next builds leave it out; quickPick removes the row now
      if (d.machineId === current.machineId && d.ws === current.ws) {
        if (ctl) ctl.close();
        await app.switchTo(d.machineId, null, { pcName: d.pcName });
      }
      return true;
    }
    async function openElsewhere(d) {
      if (typeof bridge.windows === 'function') windows = await bridge.windows();
      return inOtherWindow(d.machineId, d.ws);
    }
    /** A removed folder leaves this pick's lists (and the PC's cached list, for the next picks). */
    function dropFolder(id, ws) {
      const keep = (list) => (Array.isArray(list) ? list.filter((e) => e && e.ws !== ws) : list);
      if (id === LOCAL_ID) localRecent = keep(localRecent);
      if (id === ownId && ownRecent) ownRecent = keep(ownRecent);
      const st = states.get(id);
      if (st && Array.isArray(st.recent)) states.set(id, { ...st, recent: keep(st.recent) });
      const cached = id === LOCAL_ID ? null : cacheGet(id);
      if (cached && Array.isArray(cached.recent)) cachePut(id, { recent: keep(cached.recent) });
    }

    const picked = wb.quickPick(build(), {
      placeholder: current.ws ? 'Open a folder or PC in its own window (type to filter)' : 'Open a folder or PC (type to filter)',
      matchOnDescription: true,
      onOpen: (c) => { ctl = c; },
    });

    // Fresh data, while the pick is open.
    if (typeof bridge.windows === 'function') {
      Promise.resolve().then(() => bridge.windows()).then((list) => { windows = Array.isArray(list) ? list : []; if (windows.length > 1) update(); }, () => {});
    }
    Promise.resolve().then(() => bridge.machinesList()).then((list) => {
      saved = (Array.isArray(list) ? list : []).filter((m) => m && typeof m.id === 'string' && !isLocalEntry(m));
      update();
      probeAll();
    }, (err) => { saved = []; console.warn('[termpocket] switcher: machines_list', errText(err)); update(); });
    const localCall = bridge.machine.local && typeof bridge.recent === 'function'
      ? Promise.resolve().then(() => bridge.recent())
      : app.thisComputer.call('workspace.recent', { max: 20 }, { timeout: 15000 });
    localCall.then((list) => {
      localRecent = (Array.isArray(list) ? list : []).filter((e) => e && typeof e.ws === 'string');
      update();
    }, (err) => { localError = errText(err); update(); });
    // Always-on: the copies here, for the folders of offline PCs (never fatal: the rows stay greyed).
    app.thisComputer.call('sync.links', {}, { timeout: 15000 }).then((r) => {
      localLinks = r && Array.isArray(r.links) ? r.links : [];
      update();
    }, () => {});
    if (!bridge.machine.local && conn.online && typeof bridge.recent === 'function') {
      Promise.resolve().then(() => bridge.recent()).then((list) => { ownRecent = trimRecent(list); update(); }, () => {});
    }

    function probeAll() {
      const queue = (saved || []).filter((m) => {
        if (m.id === ownId && !bridge.machine.local) return false; // this window's own socket answers
        if ((cacheGet(m.id) || {}).rejected) return false;
        const at = probedAt.get(m.id) || 0;
        return Date.now() - at >= PROBE_GAP_MS;
      });
      let running = 0;
      const pump = () => {
        while (running < PROBE_PARALLEL && queue.length && !(ctl && ctl.closed)) {
          const m = queue.shift();
          running++;
          probedAt.set(m.id, Date.now());
          checking.add(m.id);
          probePc({ bridge, id: m.id, machine: m, deviceName: bridge.deviceName })
            .then((r) => { if (r) states.set(m.id, r); }, (err) => console.warn('[termpocket] switcher probe', errText(err)))
            .finally(() => { checking.delete(m.id); running--; update(); pump(); });
        }
        if (running) update();
      };
      pump();
    }

    const it = await picked;
    const v = it && typeof it.value === 'string' ? picks.get(it.value) : null;
    if (!v) return;
    switch (v.kind) {
      case 'place': {
        if (v.off && v.copy) {
          // This window's own folder: the same move as after 30 s offline (unsaved editors carried over).
          if (v.current && app.alwaysOn && typeof app.alwaysOn.openCopy === 'function') { await app.alwaysOn.openCopy(); return; }
          await app.switchTo(LOCAL_ID, v.copy.ws, {
            name: v.name || folderName(v.copy.root), pcName: thisName,
            copyOf: { id: v.machineId, name: v.pcName, engineId: v.copy.peer.machineId, ws: v.ws },
          });
          return;
        }
        if (v.current) return;
        if (v.off) {
          const s = statusOf(v.machineId);
          wb.notify(s.state === 'rejected'
            ? `${v.pcName} rejected the pairing of this computer. Pair it again on the Welcome page (PCs).`
            : `${v.pcName} is offline. Wake it (or start TermPocket on it) to open its folders.`, { severity: 'info' });
          return;
        }
        if (v.missing) {
          wb.notify(`${v.path || v.name || 'That folder'} no longer exists on ${v.pcName}.`, { severity: 'warning' });
          return;
        }
        await app.openPlace(v.machineId, v.ws, { name: v.name, pcName: v.pcName });
        return;
      }
      case 'newWindow': await wb.commands.run('workbench.action.newWindow'); return;
      case 'localFolder': await bridge.openLocalFolder(); return;
      case 'pcFolder': await bridge.openFolder(); return;
      case 'addPc': bridge.addPc(); return;
      case 'clone': await bridge.clone(); return;
      case 'newRepo': await bridge.newRepo(); return;
      default:
    }
  }

  return { render: renderChip, open: () => openPicker() };
}
