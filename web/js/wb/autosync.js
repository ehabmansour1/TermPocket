// Continue on this Mac + auto-sync (desktop app only). A window showing another PC's folder can move
// the work to this computer: clone the repository here (or reuse a linked or existing copy), copy the
// PC's uncommitted changes through the live export, link both sides and switch the window to the local
// folder. While linked, the services keep both working copies in step (syncauto.rs); this module shows
// it in the status bar item `termpocket.sync.auto` (left, order 14), tells about paused syncs once per
// state, sends the unsaved editor paths (`sync.hold`) and offers Continue on <peer> to go back.
//
//   register(wb) → {continueHere(), continueOnPeer(), menuItems(), link()} | null (the PWA, VS Code
//   windows). scm.js loads this module; its "…" menu shows menuItems().
//
// The texts and checks are pure helpers in sync.js (loaded with loadSyncLib, so the PWA never imports
// sync.js). Package A's hooks are used when present: app.switchTo, app.thisComputer, app.savedPcFor,
// app.pcEngineId / thisEngineId / thisComputerName / thisComputerLabel, wb.editors.dirtyPaths /
// onDirtyChange.

import { copyText } from '../ui.js';
import { notify, reportError, registerCommand, onVsc, appOn, loadSyncLib, once, errText, lifetime } from './c-common.js';

const ITEM_ID = 'termpocket.sync.auto';
const PARENT_KEY = 'termpocket.continue.parent';
/** Notices shown by the next workbench after the switch (this one goes away). */
const NOTES_KEY = 'termpocket.continue.notes';
const HOLD_DEBOUNCE_MS = 500;
const REFRESH_DEBOUNCE_MS = 1000;
const RENDER_EVERY_MS = 30000;
/** The services wait up to 150 s for sync.auto / export / import / apply; the window 10 s longer. */
const LONG_MS = 160000;
/** git.clone may run 30 minutes at the services. */
const CLONE_MS = 31 * 60 * 1000 + 10000;
const ASK_MS = 120000;

export function register(wb) {
  return once(wb, 'autosync', () => registerImpl(wb));
}

function registerImpl(wb) {
  const app = wb && wb.app;
  if (!app || !app.syncKey || !app.conn) return null;
  if (typeof wb.can === 'function' && wb.can('vscode')) return null;
  const conn = app.conn;
  const life = lifetime(wb);
  let lib = null;
  let links = [];
  let item = null;
  let busy = false;
  let loadedGet = false;
  let holdTimer = 0;
  let refreshTimer = 0;
  let sentHolds = null;
  let continueTitle = '';
  const told = new Set();

  /* ---------------------------------------------------------- small helpers */
  const label = () => (typeof app.thisComputerLabel === 'function' ? app.thisComputerLabel() : 'This Computer');
  const lowerLabel = () => label().replace(/^This\b/, 'this');
  const pcName = () => {
    try { if (typeof app.machineName === 'function') return app.machineName() || 'the PC'; } catch { /* ignore */ }
    return (conn.info && conn.info.hostname) || 'the PC';
  };
  const features = () => (conn.info && Array.isArray(conn.info.features) ? conn.info.features : []);
  const has = (f) => features().includes(f);
  const info = () => wb.workspaceInfo || null;
  const hasFolder = () => !!(info() && typeof info().ws === 'string' && info().ws);
  const alive = () => !life.check();
  const showScm = () => { try { wb.activity.show('scm', { focus: true }); } catch { /* ignore */ } };
  const lastPart = (p) => { const a = String(p || '').split(/[\\/]+/).filter(Boolean); return a.length ? a[a.length - 1] : String(p || ''); };
  const joinPath = (dir, name) => {
    const d = String(dir || '').replace(/[\\/]+$/, '');
    return `${d}${d.includes('\\') && !d.includes('/') ? '\\' : '/'}${name}`;
  };

  /** A notification whose actions answer: → Promise<label|null> (null: closed or timed out). */
  function ask(text, severity, labels) {
    return new Promise((resolve) => {
      let done = false;
      const finish = (v) => { if (!done) { done = true; resolve(v); } };
      const actions = labels.map((l) => ({ label: l, run: () => finish(l) }));
      notify(text, severity, { actions, timeout: ASK_MS });
      setTimeout(() => finish(null), ASK_MS + 1000);
    });
  }

  /** The progress notification of a flow: step(text) replaces the previous one; end() closes it. */
  function progress(title) {
    let toast = null;
    const close = () => { try { if (toast && typeof toast.close === 'function') toast.close(); } catch { /* ignore */ } toast = null; };
    return {
      step(text) { close(); toast = notify(`${title}: ${text}`, 'info', { timeout: CLONE_MS }); },
      end: close,
    };
  }

  /* ---------------------------------------------------------- links and the status item */
  function currentLink() {
    if (!links.length) return null;
    let path = '';
    try { const a = wb.editors && wb.editors.active ? wb.editors.active() : null; path = a && a.path ? String(a.path).toLowerCase() : ''; } catch { path = ''; }
    if (path) {
      const hit = links.find((l) => typeof l.root === 'string' && path.startsWith(l.root.toLowerCase()));
      if (hit) return hit;
    }
    return links[0];
  }

  function render() {
    if (!alive()) return;
    const l = currentLink();
    let spec;
    if (l && lib) {
      spec = { text: lib.autoStatusText(l, Date.now()), tooltip: lib.autoStatusTip(l), onClick: () => linkMenu() };
    } else if (canContinueHere()) {
      spec = {
        text: `$(device-desktop) Continue on ${label()}`,
        tooltip: `Work on this folder on ${lowerLabel()}: clone it here, copy ${pcName()}'s uncommitted changes and keep both in sync.`,
        onClick: () => continueHere(),
      };
    } else {
      spec = { text: '', tooltip: '', onClick: null };
    }
    if (!item) {
      if (!spec.text || !wb.status || typeof wb.status.add !== 'function') return;
      try { item = wb.status.add({ id: ITEM_ID, side: 'left', order: 14, ...spec }); } catch (err) { console.warn('[wb] status.add', ITEM_ID, err); }
      return;
    }
    item.set(spec);
  }

  /** A window of another PC with a folder, both computers able to continue (features checked later). */
  function canContinueHere() {
    return !app.local && hasFolder() && has('syncAuto') && typeof app.switchTo === 'function' && !!app.thisComputer;
  }

  async function refreshLinks() {
    if (!alive()) return;
    if (!lib || !hasFolder() || !has('syncAuto')) {
      links = [];
      render();
      return;
    }
    try {
      const r = await wb.call('sync.links', {});
      links = r && Array.isArray(r.links) ? r.links.filter((l) => l && typeof l === 'object') : [];
    } catch (err) {
      console.warn('[wb] sync.links', err);
      links = [];
    }
    registerPeerCommand();
    render();
    sendHolds(true);
    if (links.length && !loadedGet) {
      // Back on a linked folder: the other side's newest work at once.
      loadedGet = true;
      for (const l of links) wb.call('sync.auto', { root: l.root, now: 'get' }).catch((err) => console.warn('[wb] sync.auto get', err));
    }
  }

  function refreshSoon() {
    clearTimeout(refreshTimer);
    refreshTimer = setTimeout(() => { refreshLinks(); }, REFRESH_DEBOUNCE_MS);
  }

  /** A `sync.auto` event of this folder: the link's new state, and a notice once per pause. */
  function onAuto(p) {
    const e = p && typeof p === 'object' ? p : {};
    if (e.state === 'off') { refreshSoon(); return; }
    const l = links.find((x) => x.root === e.root);
    if (!l) { refreshSoon(); return; }
    l.state = e.state;
    for (const k of ['detail', 'conflicts', 'held']) {
      if (e.state === 'uploading' || e.state === 'getting') continue;
      if (e[k] === undefined) delete l[k];
      else l[k] = e[k];
    }
    if (Number(e.files) >= 0 && e.state === 'idle') {
      if (e.from) { l.lastGet = Number(e.at) || Date.now(); l.from = e.from; } else l.lastUp = Number(e.at) || Date.now();
    }
    render();
    tell(l);
  }

  function tell(l) {
    if (!lib || (l.state !== 'conflict' && l.state !== 'held')) return;
    const paths = l.state === 'conflict' ? l.conflicts : l.held;
    const key = `${l.root}\n${l.state}\n${(Array.isArray(paths) ? paths : []).join('\n')}`;
    if (told.has(key)) return;
    told.add(key);
    const peer = lib.peerName(l);
    const names = lib.filesText(paths);
    if (l.state === 'conflict') {
      notify(`Auto-sync paused: ${names} changed on both ${peer} and ${lowerLabel()}. Review it in Source Control.`, 'warning', {
        actions: [{ label: 'Open Source Control', run: showScm }],
      });
      return;
    }
    const first = Array.isArray(paths) && paths.length ? paths[0] : null;
    notify(`${peer} changed ${names}, which has unsaved changes here. Save or revert it to get the change.`, 'info', {
      actions: first ? [{ label: 'Show File', run: () => { try { wb.editors.open(first); } catch (err) { reportError(err); } } }] : [],
    });
  }

  /* ---------------------------------------------------------- unsaved editors (sync.hold) */
  function dirtyPaths() {
    try { return wb.editors && typeof wb.editors.dirtyPaths === 'function' ? wb.editors.dirtyPaths().filter((p) => typeof p === 'string' && p) : []; } catch { return []; }
  }

  function sendHolds(force = false) {
    if (!alive() || !links.length || !hasFolder()) return;
    const paths = dirtyPaths().slice(0, 1000);
    const key = paths.slice().sort().join('\n');
    if (!force && key === sentHolds) return;
    if (sentHolds === null && !paths.length && !force) return;
    sentHolds = key;
    wb.call('sync.hold', { paths }).catch((err) => { sentHolds = null; console.warn('[wb] sync.hold', err); });
  }

  function onDirty() {
    clearTimeout(holdTimer);
    holdTimer = setTimeout(() => sendHolds(false), HOLD_DEBOUNCE_MS);
  }

  /* ---------------------------------------------------------- the linked folder's menu */
  async function linkMenu() {
    const l = currentLink();
    if (!l || !lib) return;
    const peer = lib.peerName(l);
    const it = await wb.quickPick([
      { label: 'Sync Now', icon: 'sync', value: 'now' },
      { label: `Continue on ${peer}`, icon: 'arrow-swap', value: 'peer' },
      { label: 'Show Source Control', icon: 'source-control', value: 'scm' },
      { label: `Stop Syncing with ${peer}`, icon: 'debug-disconnect', value: 'stop' },
    ], { placeholder: lib.autoStatusTip({ ...l, state: 'idle' }) });
    const v = it && it.value;
    if (v === 'now') syncNow(l);
    else if (v === 'peer') continueOnPeer();
    else if (v === 'scm') showScm();
    else if (v === 'stop') stopSyncing(l);
  }

  async function syncNow(l) {
    try {
      await wb.call('sync.auto', { root: l.root, now: 'upload' });
      await wb.call('sync.auto', { root: l.root, now: 'get' });
    } catch (err) {
      reportError(err, 'Sync failed');
    }
    refreshSoon();
  }

  async function stopSyncing(l) {
    const peer = lib ? lib.peerName(l) : 'the other computer';
    try {
      await wb.call('sync.link', { root: l.root, on: false });
    } catch (err) {
      reportError(err, 'Auto-sync could not be stopped');
      return;
    }
    // Best effort on the other side: reachable when it is this computer (a window of the PC).
    const peerIsHere = !app.local && l.peer && l.peer.machineId && typeof app.thisEngineId === 'function' && l.peer.machineId === app.thisEngineId();
    if (peerIsHere && l.peer.ws && app.thisComputer) {
      app.thisComputer.call('sync.link', { ws: l.peer.ws, on: false }, { timeout: 30000 }).catch((err) => console.warn('[wb] sync.link off (peer)', err));
    }
    notify(`Auto-sync with ${peer} is off for this folder.`, 'info');
    refreshSoon();
  }

  /** The Source Control "…" menu's items. */
  function menuItems() {
    const l = currentLink();
    if (l && lib) {
      const peer = lib.peerName(l);
      return [
        { label: `Continue on ${peer}`, onSelect: () => continueOnPeer() },
        { label: `Stop Syncing with ${peer}`, onSelect: () => stopSyncing(l) },
      ];
    }
    if (canContinueHere()) return [{ label: `Continue on ${label()}…`, onSelect: () => continueHere() }];
    return [];
  }

  function registerPeerCommand() {
    const l = currentLink();
    const title = l && lib ? `Continue on ${lib.peerName(l)}` : 'Continue on the Linked Computer';
    if (title === continueTitle) return;
    continueTitle = title;
    registerCommand(wb, 'termpocket.sync.continueOnPeer', title, () => continueOnPeer(), { category: 'TermPocket', override: true });
  }

  /* ---------------------------------------------------------- Continue on <peer> (back) */
  async function continueOnPeer() {
    const l = currentLink();
    if (!l || !lib) { notify('This folder is not synced with another computer.', 'info'); return; }
    if (busy) return;
    busy = true;
    const peer = lib.peerName(l);
    const bar = progress(`Continue on ${peer}`);
    try {
      // Unsaved editors are not on disk, so auto-sync cannot send them.
      if (dirtyPaths().length) {
        const pick = await ask(`Save your files first? Unsaved changes stay on ${lowerLabel()}.`, 'warning', ['Save All', 'Continue Anyway']);
        if (pick === 'Save All') {
          let saved = false;
          try { saved = (await wb.editors.saveAll()) !== false; } catch (err) { reportError(err, 'Save All failed'); }
          if (!saved) return;
        } else if (pick !== 'Continue Anyway') return;
      }
      bar.step('Uploading your changes…');
      let after = null;
      let failed = '';
      try {
        after = await wb.call('sync.auto', { root: l.root, now: 'upload' });
      } catch (err) {
        failed = errText(err);
      }
      // The step pauses instead of failing when the server is away (the Link says so).
      if (!failed && after && ['offline', 'noserver', 'error'].includes(after.state)) {
        failed = after.detail || lib.autoStatusText(after).replace(/^\$\([^)]*\)\s*/, '');
      }
      if (failed) {
        bar.end();
        const go = await ask(`Your changes may not have reached ${peer}: ${failed}`, 'warning', ['Continue Anyway']);
        if (go !== 'Continue Anyway') return;
      }
      const saved = typeof app.savedPcFor === 'function' ? await app.savedPcFor(l.peer && l.peer.machineId) : null;
      if (!saved) { notify(`${peer} is not paired with ${lowerLabel()}.`, 'warning'); return; }
      bar.step('Opening…');
      await app.switchTo(saved.id, l.peer && l.peer.ws ? l.peer.ws : null);
    } catch (err) {
      reportError(err, `Continue on ${peer}`);
    } finally {
      bar.end();
      busy = false;
    }
  }

  /* ---------------------------------------------------------- Continue on This Mac */
  async function continueHere() {
    if (app.local) { notify(`This folder is already on ${lowerLabel()}.`, 'info'); return; }
    if (!hasFolder()) { notify(`Open a folder of ${pcName()} first.`, 'info'); return; }
    if (!lib) { notify('Continue is still loading. Try again in a moment.', 'info'); return; }
    if (busy) return;
    busy = true;
    const bar = progress(`Continue on ${label()}`);
    try {
      await continueFlow(bar);
    } catch (err) {
      reportError(err, `Continue on ${label()}`);
    } finally {
      bar.end();
      busy = false;
    }
  }

  async function continueFlow(bar) {
    const here = label();
    const pc = pcName();
    const tc = app.thisComputer;
    if (!tc || typeof app.switchTo !== 'function') { notify(`Update TermPocket on ${lowerLabel()}.`, 'warning'); return; }
    const openWelcome = () => { try { wb.commands.run('workbench.action.openWelcome'); } catch (err) { console.warn('[wb] open Welcome', err); } };

    // 1. Check.
    let localFeatures = [];
    try { localFeatures = await tc.features(); } catch (err) { reportError(err, `TermPocket on ${lowerLabel()}`); return; }
    const base = { pcFeatures: features(), localFeatures, pcName: pc, here };
    let problem = lib.continueProblem(base);
    if (problem) { notify(problem.text, 'warning'); return; }
    const [pcStatus, localKey] = await Promise.all([
      wb.call('sync.status', {}),
      app.syncKey.status().catch(() => null),
    ]);
    problem = lib.continueProblem({ ...base, pcStatus, localKey });
    if (problem) {
      const actions = problem.code === 'nokey' || problem.code === 'kid' ? [{ label: 'Open Welcome', run: openWelcome }] : [];
      notify(problem.text, 'warning', { actions });
      return;
    }
    const repo = await pickRepo(pcStatus.repos);
    if (!repo) return;
    problem = lib.continueProblem({ ...base, pcStatus, localKey, repo });
    if (problem) { notify(problem.text, 'warning'); return; }
    if (!Array.isArray(repo.tags) || !repo.tags.length) { notify(`${repo.reason || 'Upload needs a first commit or a remote'}.`, 'warning'); return; }
    const notes = [];
    // No Upload/Get on the relay (an unreachable one is only waited for).
    const noSync = (s) => !!(s && s.server && ['none', 'old', 'off', 'revoked'].includes(s.server.state));
    let noServer = noSync(pcStatus);

    // 2. The local copy: a linked one, else a clone or a folder already here.
    const name = lib.cloneTargetName(repo.remote.url) || lastPart(repo.root);
    let local = null;
    try {
      const r = await tc.call('sync.links', {}, { timeout: 30000 });
      const l = lib.pickLinkFor(r && r.links, app.pcEngineId(), repo.tags);
      if (l) local = { ws: l.ws, root: l.root, made: false };
    } catch (err) {
      console.warn('[wb] sync.links (this computer)', err);
    }
    while (!local) {
      const where = await pickWhere(name);
      if (!where) return;
      if (where.use) {
        local = await useFolder(where.path, repo);
        continue;
      }
      // 3. Clone.
      bar.step(`1/3 Cloning ${name} on ${lowerLabel()}…`);
      const target = joinPath(where.parent, name);
      try {
        const p = { parent: where.parent, url: repo.remote.url, name };
        if (repo.branch) p.branch = repo.branch;
        const res = await tc.call('git.clone', p, { timeout: CLONE_MS });
        local = { ws: res.ws, root: res.path, made: true };
        if (res.branchMissing) notes.push({ text: `${pc}'s branch ${repo.branch} is not on the remote yet; ${lowerLabel()} has ${res.branch || 'the default branch'}.`, severity: 'info' });
      } catch (err) {
        bar.end();
        if (err && err.code === 'E_EXISTS') {
          const pick = await ask(`${target} already exists.`, 'warning', ['Choose Another Folder…', 'Use It']);
          if (pick === 'Use It') local = await useFolder(target, repo);
          else if (pick !== 'Choose Another Folder…') return;
          continue;
        }
        if (err && err.code === 'E_GIT_AUTH') {
          const host = hostOf(repo.remote.url);
          const cmd = `git clone ${shellQuote(repo.remote.url, target)} ${shellQuote(target, target)}`;
          notify(`Git on ${lowerLabel()} could not sign in to ${host}. Clone it once in Terminal, then choose Use a Folder Already on ${here}.`, 'warning', {
            actions: [{ label: 'Copy Command', run: () => { copyText(cmd); } }],
            timeout: 60000,
          });
          return;
        }
        reportError(err, `Could not clone ${name}`);
        return;
      }
    }

    // 4. Copy the PC's uncommitted work (the live path, the window's own engine exporting).
    bar.step(`2/3 Getting ${pc}'s changes…`);
    let streamId = null;
    try {
      streamId = await copyWork(repo, pcStatus.key.kid, local.ws);
      if (Array.isArray(repo.skipped) && repo.skipped.length) notes.push({ text: 'Files Git ignores and secret files (like .env) were not copied.', severity: 'info' });
    } catch (err) {
      bar.end();
      const go = await ask(`The copy on ${lowerLabel()} is ready, but ${pc}'s uncommitted changes could not be copied: ${errText(err)}`, 'warning', ['Cancel', 'Open It Anyway']);
      if (go !== 'Open It Anyway') return;
    }

    // 5. Link both sides.
    const pcEngine = app.pcEngineId();
    const thisEngine = typeof app.thisEngineId === 'function' ? app.thisEngineId() : null;
    const pcWs = info() && info().ws;
    try {
      await tc.call('sync.link', { ws: local.ws, root: local.root, peer: { machineId: pcEngine, name: pc, ws: pcWs }, on: true }, { timeout: 30000 });
    } catch (err) {
      notes.push({ text: `Auto-sync could not be turned on: ${errText(err)}`, severity: 'warning' });
    }
    if (thisEngine) {
      try {
        const me = typeof app.thisComputerName === 'function' ? app.thisComputerName() : here;
        await wb.call('sync.link', { root: repo.root, peer: { machineId: thisEngine, name: me, ws: local.ws }, on: true });
      } catch (err) {
        notes.push({ text: `Auto-sync is on for ${lowerLabel()} only: ${pc} could not be told (${errText(err)}).`, severity: 'warning' });
      }
    }
    try {
      const st = await tc.call('sync.status', { ws: local.ws }, { timeout: 70000 });
      if (noSync(st)) noServer = true;
      // Files Get all left alone (only possible in a folder that was already here).
      const streams = (st && Array.isArray(st.repos) ? st.repos : []).flatMap((r) => (Array.isArray(r.streams) ? r.streams : []));
      const mine = streamId ? streams.find((x) => x && x.id === streamId) : null;
      const left = mine && Array.isArray(mine.files) ? mine.files.filter((x) => x && (x.state === 'conflict' || x.state === 'markers')).length : 0;
      if (left) notes.push({ text: `${left === 1 ? '1 file differs' : `${left} files differ`} on ${lowerLabel()} and ${pc}: review them in Source Control.`, severity: 'warning' });
    } catch { /* the notices below need no answer */ }
    if (noServer) notes.push({ text: 'Auto-sync needs your relay\'s Upload/Get (relay 1.2). Until then use Upload and Get by hand.', severity: 'info' });

    // 6. Switch (the notices are shown by the next workbench).
    bar.step('3/3 Opening…');
    if (typeof app.openElsewhere === 'function' && await app.openElsewhere('local', local.ws)) {
      // The copy is open in another window: that one comes to the front, the notices stay here.
      for (const n of notes) notify(n.text, n.severity);
      notify(`Your work is ready on ${lowerLabel()}, in the window that shows it.`, 'info');
      await app.openPlace('local', local.ws);
      return;
    }
    saveNotes(notes);
    let switched = false;
    try {
      const pcName = typeof app.thisComputerName === 'function' ? app.thisComputerName() : '';
      switched = (await app.switchTo('local', local.ws, { name: lastPart(local.root), pcName })) !== false;
    } catch (err) {
      saveNotes([]);
      throw err;
    }
    if (!switched) {
      // Cancelled (or the switch failed): the copy is ready and linked; don't carry the notices to another place.
      saveNotes([]);
      notify(`Your work is ready on ${lowerLabel()}. Open it with Open Recent.`, 'info');
    }
  }

  /** "Which repository?" when the folder has several (the active editor's first). */
  async function pickRepo(repos) {
    const list = (Array.isArray(repos) ? repos : []).filter((r) => r && typeof r.root === 'string');
    if (list.length <= 1) return list[0] || null;
    let path = '';
    try { const a = wb.editors && wb.editors.active ? wb.editors.active() : null; path = a && a.path ? String(a.path).toLowerCase() : ''; } catch { path = ''; }
    const active = path ? list.find((r) => path.startsWith(r.root.toLowerCase())) : null;
    const ordered = active ? [active, ...list.filter((r) => r !== active)] : list;
    const it = await wb.quickPick(ordered.map((r) => ({
      label: lastPart(r.root),
      description: r.branch || '',
      detail: r.root,
      icon: 'repo',
      value: r,
    })), { placeholder: 'Which repository?' });
    return it ? it.value || null : null;
  }

  /** Where the copy goes → {parent} | {use: true, path} | null. */
  async function pickWhere(name) {
    const tc = app.thisComputer;
    let remembered = '';
    try { remembered = localStorage.getItem(PARENT_KEY) || ''; } catch { remembered = ''; }
    const items = [];
    if (remembered) items.push({ label: `Clone into ${joinPath(remembered, name)}`, icon: 'repo-clone', value: 'remembered' });
    items.push({ label: 'Clone into a Folder…', icon: 'folder-opened', value: 'pick' });
    items.push({ label: `Use a Folder Already on ${label()}…`, icon: 'folder', value: 'use' });
    const it = await wb.quickPick(items, { placeholder: `Where should ${lowerLabel()} keep its copy of ${name}?` });
    const v = it && it.value;
    if (v === 'remembered') return { parent: remembered };
    if (v === 'pick') {
      const dir = await tc.pickFolder({ title: `Choose where to clone ${name}` });
      if (!dir) return null;
      try { localStorage.setItem(PARENT_KEY, dir); } catch { /* ignore */ }
      return { parent: dir };
    }
    if (v === 'use') {
      const dir = await tc.pickFolder({ title: `Choose the folder of ${name} on ${lowerLabel()}` });
      return dir ? { use: true, path: dir } : null;
    }
    return null;
  }

  /** A folder already on this computer: it must hold the same repository → {ws, root} | null. */
  async function useFolder(path, repo) {
    const tc = app.thisComputer;
    try {
      const opened = await tc.call('workspace.open', { path }, { timeout: 30000 });
      const ws = opened && opened.ws;
      if (!ws) throw new Error('the folder could not be opened');
      const st = await tc.call('sync.status', { ws }, { timeout: 70000 });
      const want = new Set(repo.tags);
      const hit = (st && Array.isArray(st.repos) ? st.repos : []).find((r) => Array.isArray(r.tags) && r.tags.some((t) => want.has(t)));
      if (hit) return { ws, root: hit.root, made: false };
      notify('That folder holds another repository.', 'warning');
    } catch (err) {
      reportError(err, 'The folder could not be used');
    }
    return null;
  }

  /** sync.export here page by page → sync.import there → sync.apply there (Get all) → the stream id. */
  async function copyWork(repo, kid, localWs) {
    const tc = app.thisComputer;
    const nonce = lib.newNonce();
    let cursor = null;
    let last = null;
    let pages = 0;
    do {
      const p = { tags: repo.tags.slice(0, 2), kid, nonce };
      if (repo.branch) p.branch = repo.branch;
      if (cursor) p.cursor = cursor;
      const page = await wb.call('sync.export', p);
      if (!page || page.nonce !== nonce) {
        const e = new Error(`${pcName()} sent an answer that does not belong to this copy`);
        e.code = 'E_SYNC_DAMAGED';
        throw e;
      }
      last = await tc.call('sync.import', { ws: localWs, page, nonce }, { timeout: LONG_MS });
      const next = typeof page.next === 'string' && page.next ? page.next : null;
      pages++;
      if (next && (next === cursor || pages >= 2000)) {
        const e = new Error(`${pcName()} sent an export that does not end`);
        e.code = 'E_SYNC_DAMAGED';
        throw e;
      }
      cursor = next;
    } while (cursor);
    if (!last || !last.stream) return null;
    await tc.call('sync.apply', { ws: localWs, stream: last.stream }, { timeout: LONG_MS });
    return last.stream;
  }

  /**
   * One argument for the terminal of this computer: single quotes for the Mac and Linux shells (nothing
   * in it is expanded, so an address with $(…) is never run); on Windows (`like` is a Windows path)
   * double quotes without the characters cmd or PowerShell would read in them.
   */
  function shellQuote(text, like) {
    const s = String(text ?? '');
    if (/^[A-Za-z]:[\\/]|^\\\\/.test(String(like || ''))) return `"${s.replace(/["`$]/g, '')}"`;
    return `'${s.replace(/'/g, `'\\''`)}'`;
  }

  function hostOf(url) {
    const s = lib.stripUserinfo(url);
    const m = /^[A-Za-z][A-Za-z0-9+.-]*:\/\/([^/:]+)/.exec(s) || /^(?:[^@/]+@)?([^:/]+):/.exec(s);
    return m ? m[1] : 'the remote';
  }

  /* ---------------------------------------------------------- notices across the switch */
  function saveNotes(notes) {
    try {
      if (notes.length) sessionStorage.setItem(NOTES_KEY, JSON.stringify(notes.slice(0, 6)));
      else sessionStorage.removeItem(NOTES_KEY);
    } catch { /* ignore */ }
  }

  function showSavedNotes() {
    let notes = [];
    try {
      notes = JSON.parse(sessionStorage.getItem(NOTES_KEY) || '[]');
      sessionStorage.removeItem(NOTES_KEY);
    } catch { notes = []; }
    for (const n of Array.isArray(notes) ? notes : []) {
      if (!n || typeof n.text !== 'string') continue;
      const severity = n.severity === 'warning' ? 'warning' : 'info';
      const actions = /Source Control/.test(n.text) ? [{ label: 'Open Source Control', run: showScm }] : [];
      notify(n.text, severity, { actions });
    }
  }

  /* ---------------------------------------------------------- wiring */
  registerCommand(wb, 'termpocket.sync.continueHere', `Continue on ${label()}`, () => continueHere(), { category: 'TermPocket' });
  registerPeerCommand();
  onVsc(wb, 'sync.auto', onAuto);
  onVsc(wb, 'sync.changed', () => refreshSoon());
  appOn(wb, conn, 'features.changed', () => refreshLinks());
  appOn(wb, conn, 'ready', () => { loadedGet = false; refreshLinks(); });
  try {
    if (wb.editors && typeof wb.editors.onDirtyChange === 'function') life.add(wb.editors.onDirtyChange(onDirty));
  } catch (err) { console.warn('[wb] onDirtyChange', err); }
  const ticker = setInterval(() => { if (alive()) render(); else clearInterval(ticker); }, RENDER_EVERY_MS);
  life.add(() => { clearInterval(ticker); clearTimeout(holdTimer); clearTimeout(refreshTimer); });

  loadSyncLib(wb).then((m) => {
    if (!m || !alive()) return;
    lib = m;
    showSavedNotes();
    refreshLinks();
  }).catch((err) => console.warn('[wb] auto-sync', err));

  return {
    continueHere,
    continueOnPeer,
    menuItems,
    link: () => currentLink(),
  };
}
