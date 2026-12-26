// TermPocket desktop app: in-app updates in the editor window. The host checks, downloads and
// installs (src-tauri/src/updater.rs); the update window (update.html) shows a ready update and
// asks; this module only shows the state and opens that window.
//
// - Status bar (right): "$(sync~spin) Downloading Update…" while a newer version downloads, then
//   "$(cloud-download) Update to x.y.z" (click: the update window), "$(sync~spin) Updating
//   TermPocket…" while it installs.
// - A notice once per version (this device), only when "Update by itself" is off or the version
//   did not install last time: "TermPocket x.y.z is ready…" with Later / See Update.
// - Palette: "TermPocket: Check for Updates..." (answers "latest version" / the error too; a
//   ready update opens the update window) and "TermPocket: Update TermPocket...".
// - Key and pointer presses are reported (`update_activity`, at most every 15 s): "Update by
//   itself" waits until TermPocket was not used for 2 minutes.
// - Right before "Update by itself" installs, the host asks (`tp-update-backup`, a round number):
//   this window backs up its unsaved editors and answers `update_backed_up {id, ok}`. ok is false
//   when some could not be backed up (a PC that cannot be reached): then nothing installs by
//   itself, as nobody is there to answer Save All / Don't Save.
// Updating quits like "Quit (terminals keep running)": the host sends tp-before-quit (unsaved
// editors are backed up), terminals keep running, and the new version opens this window again.
// The state comes from `update_status` and the host's `tp-update` events.

const NOTICED_KEY = 'termpocket.update.noticed'; // localStorage: the version whose notice was shown
const ACTIVITY_EVERY = 15000;

const errText = (err) => (err && err.message) || (typeof err === 'string' ? err : String(err || 'Unknown error'));

/**
 * installUpdates({wb, invoke, listen, backup}) → {status(), check(), open()}.
 * invoke(cmd, args) and listen(event, fn(payload)) are the page's Tauri wrappers; backup() backs up
 * the unsaved editors and resolves true when every one is safe (or none is unsaved).
 */
export function installUpdates({ wb, invoke, listen, backup = async () => false }) {
  let status = null;
  let asked = false; // this window asked for a check: it also says "latest version" or the error
  let lastActivity = 0;
  const item = wb.status.add({
    id: 'status.tp.update', side: 'right', order: 95, text: '', tooltip: '',
    onClick: () => { if (status && status.state === 'ready') open(); },
  });

  function noticed(version) {
    try { return localStorage.getItem(NOTICED_KEY) === version; } catch { return false; }
  }
  function markNoticed(version) {
    try { localStorage.setItem(NOTICED_KEY, version); } catch { /* storage unavailable */ }
  }

  function render() {
    const st = status || {};
    const v = typeof st.version === 'string' ? st.version : '';
    if (st.state === 'ready') {
      const tooltip = st.install && !st.failedBefore
        ? `TermPocket ${v} is ready. It updates by itself when you have not used TermPocket for 2 minutes. Click to update now.`
        : `TermPocket ${v} is ready. Click to see what is new and update. Your terminals keep running.`;
      item.set({ text: `$(cloud-download) Update to ${v}`, tooltip });
    } else if (st.state === 'downloading') {
      item.set({ text: '$(sync~spin) Downloading Update…', tooltip: `Downloading TermPocket ${v}…` });
    } else if (st.state === 'installing') {
      item.set({ text: '$(sync~spin) Updating TermPocket…', tooltip: `Installing TermPocket ${v}…` });
    } else {
      item.set({ text: '', tooltip: '' });
    }
  }

  function apply(st) {
    if (!st || typeof st !== 'object') return;
    const before = status;
    status = st;
    render();
    const v = typeof st.version === 'string' ? st.version : '';
    if (st.state === 'ready' && v) {
      if (asked) {
        // A check this window asked for: the update window shows the update.
        asked = false;
        markNoticed(v);
        open();
        return;
      }
      if (noticed(v) || (st.install && !st.failedBefore)) return;
      markNoticed(v);
      wb.notify(`TermPocket ${v} is ready. Your terminals keep running when you update.`, {
        severity: 'info',
        timeout: 60000,
        actions: [{ label: 'Later', run: () => {} }, { label: 'See Update', run: () => open() }],
      });
      return;
    }
    if (!asked) return;
    if (st.state === 'idle' && before && before.state === 'checking') {
      asked = false;
      wb.notify(`TermPocket ${st.current || ''} is the latest version.`, { severity: 'info' });
    } else if (st.state === 'error') {
      asked = false;
      wb.notify(`Could not check for updates: ${st.error || 'unknown error'}`, { severity: 'error' });
    }
  }

  async function check() {
    asked = true;
    try {
      apply(await invoke('update_check'));
    } catch (err) {
      asked = false;
      wb.notify(`Could not check for updates: ${errText(err)}`, { severity: 'error' });
    }
  }

  async function open() {
    try {
      await invoke('update_window_open');
    } catch (err) {
      wb.notify(errText(err), { severity: 'info' });
    }
  }

  function activity() {
    const now = Date.now();
    if (now - lastActivity < ACTIVITY_EVERY) return;
    lastActivity = now;
    invoke('update_activity').catch(() => {});
  }

  const reg = (id, title, fn) => {
    try { wb.commands.register(id, title, fn, { category: 'TermPocket' }); } catch (err) { console.warn('[termpocket] command', id, err); }
  };
  reg('termpocket.checkForUpdates', 'Check for Updates...', () => check());
  reg('termpocket.restartToUpdate', 'Update TermPocket...', () => {
    if (status && status.state === 'ready') return open();
    wb.notify('No update is ready yet. Use "TermPocket: Check for Updates..." first.', { severity: 'info' });
    return undefined;
  });

  /** tp-update-backup: "Update by itself" installs only when every unsaved editor is backed up. */
  async function answerBackup(id) {
    if (!Number.isSafeInteger(id)) return;
    let ok = false;
    try { ok = (await backup()) === true; } catch { ok = false; }
    invoke('update_backed_up', { id, ok }).catch((err) => console.warn('[termpocket] update_backed_up failed', errText(err)));
  }

  window.addEventListener('keydown', activity, { capture: true, passive: true });
  window.addEventListener('pointerdown', activity, { capture: true, passive: true });
  listen('tp-update', apply).catch(() => {});
  listen('tp-update-backup', answerBackup).catch(() => {});
  invoke('update_status').then(apply, (err) => console.warn('[termpocket] update_status failed', errText(err)));
  return { status: () => status, check, open };
}
