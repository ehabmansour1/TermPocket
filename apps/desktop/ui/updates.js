// TermPocket desktop app: in-app updates in the editor window. The host checks, downloads and
// installs (src-tauri/src/updater.rs); this module only shows it and asks.
//
// - Status bar (right): "$(sync~spin) Downloading Update…" while a newer version downloads, then
//   "$(cloud-download) Restart to Update" (click: restart now).
// - A notice once per version (this device): "TermPocket x.y.z is ready…" with Later / Restart to
//   Update.
// - Palette: "TermPocket: Check for Updates..." (answers "latest version" / the error too) and
//   "TermPocket: Restart to Update".
// Restarting quits like "Quit (terminals keep running)": the host sends tp-before-quit (unsaved
// editors are backed up), terminals keep running, and the new version opens this window again.
// The state comes from `update_status` and the host's `tp-update` events.

const NOTICED_KEY = 'termpocket.update.noticed'; // localStorage: the version whose notice was shown

const errText = (err) => (err && err.message) || (typeof err === 'string' ? err : String(err || 'Unknown error'));

/**
 * installUpdates({wb, invoke, listen}) → {status(), check(), restart()}.
 * invoke(cmd, args) and listen(event, fn(payload)) are the page's Tauri wrappers.
 */
export function installUpdates({ wb, invoke, listen }) {
  let status = null;
  let asked = false; // this window asked for a check: it also says "latest version" or the error
  const item = wb.status.add({
    id: 'status.tp.update', side: 'right', order: 95, text: '', tooltip: '',
    onClick: () => { if (status && status.state === 'ready') restart(); },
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
      item.set({ text: '$(cloud-download) Restart to Update', tooltip: `TermPocket ${v} is ready. Restart TermPocket to update (your terminals keep running).` });
    } else if (st.state === 'downloading') {
      item.set({ text: '$(sync~spin) Downloading Update…', tooltip: `Downloading TermPocket ${v}…` });
    } else if (st.state === 'installing') {
      item.set({ text: '$(sync~spin) Restarting to Update…', tooltip: `Installing TermPocket ${v}…` });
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
    if (st.state === 'ready' && v && (asked || !noticed(v))) {
      asked = false;
      markNoticed(v);
      wb.notify(`TermPocket ${v} is ready. Restart TermPocket to update; your terminals keep running.`, {
        severity: 'info',
        timeout: 60000,
        actions: [{ label: 'Later', run: () => {} }, { label: 'Restart to Update', run: () => restart() }],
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

  async function restart() {
    try {
      await invoke('update_install');
    } catch (err) {
      wb.notify(errText(err), { severity: 'info' });
    }
  }

  const reg = (id, title, fn) => {
    try { wb.commands.register(id, title, fn, { category: 'TermPocket' }); } catch (err) { console.warn('[termpocket] command', id, err); }
  };
  reg('termpocket.checkForUpdates', 'Check for Updates...', () => check());
  reg('termpocket.restartToUpdate', 'Restart to Update', () => {
    if (status && status.state === 'ready') return restart();
    wb.notify('No update is ready yet. Use "TermPocket: Check for Updates..." first.', { severity: 'info' });
    return undefined;
  });

  listen('tp-update', apply).catch(() => {});
  invoke('update_status').then(apply, (err) => console.warn('[termpocket] update_status failed', errText(err)));
  return { status: () => status, check, restart };
}
