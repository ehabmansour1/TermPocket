// A stand-in for the Tauri host of the desktop app's editor window, for the README screenshots.
//
// apps/desktop/ui/workbench.js talks to the Rust side only through window.__TAURI__ (core.invoke,
// event.listen, window.getCurrentWindow) and window.__TP_BOOT__. In a plain browser those are
// missing and the page stops ("only works inside the app"). tauriShim(cfg) is added to the page as an
// init script (Playwright addInitScript: it is serialized, so it must not use anything from this
// module) and answers the commands the window uses, the way commands.rs answers them:
//
//   window_boot / window_switch     the window's target {machineId, ws}, kept in sessionStorage so a
//                                   switch (the page reloads itself) boots into the new place
//   machine_connect {id:'local'}    the engine's loopback /ws and its token (memory only, as in the app)
//   machines_list                   This PC + cfg.savedPcs (made-up PCs whose routes do not answer)
//   host_status                     engine "running", a sample relay (pc.example.com) and Tailscale name
//   update_status / update_activity / autostart_get / sync_key_status   fixed, quiet answers
// Everything else (pick_folder, pair_open, app_quit, migration_*, sync_key_* changes …) is refused with
// a message, as a Tauri command error would be. The page is served from http://tauri.localhost/ (the
// WebView2 origin of the Windows app), which the engine accepts on /ws (server.js DESKTOP_APP_ORIGINS).

/**
 * @param {{port: number, token: string, machineId: string, name: string, os: string, titleBar: string,
 *   version: string, initialWs: string|null, savedPcs: object[], seed: Record<string, unknown>}} cfg
 */
export function tauriShim(cfg) {
  const TARGET_KEY = 'tp-shim.target';
  const wsUrl = `ws://127.0.0.1:${cfg.port}/ws`;
  const readTarget = () => {
    try {
      const t = JSON.parse(sessionStorage.getItem(TARGET_KEY) || 'null');
      if (t && typeof t.machineId === 'string' && t.machineId) return { machineId: t.machineId, ws: t.ws || null };
    } catch { /* storage unavailable */ }
    return { machineId: 'local', ws: cfg.initialWs || null };
  };
  const writeTarget = (machineId, ws) => {
    try { sessionStorage.setItem(TARGET_KEY, JSON.stringify({ machineId: String(machineId || 'local'), ws: ws || null })); } catch { /* ignore */ }
  };

  // localStorage seeds (the per-PC cache of the saved PCs: last seen, their folders).
  try {
    for (const [k, v] of Object.entries(cfg.seed || {})) if (localStorage.getItem(k) === null) localStorage.setItem(k, JSON.stringify(v));
  } catch { /* storage unavailable */ }

  const first = readTarget();
  window.__TP_BOOT__ = { dynamic: true, machineId: first.machineId, ws: first.ws, device: cfg.name, titleBar: cfg.titleBar, os: cfg.os };

  const localMachine = () => ({
    id: 'local', name: cfg.name, url: `http://127.0.0.1:${cfg.port}`, machineId: cfg.machineId, routes: {}, lastUsed: null, local: true,
  });
  const saved = (cfg.savedPcs || []).map((m) => ({ ...m, local: false }));
  const status = () => ({
    engine: 'running',
    port: cfg.port,
    machineId: cfg.machineId,
    hostname: cfg.name,
    relay: { state: 'connected', url: 'https://pc.example.com', version: '1.2.0', multi: true, isDefault: true, app: true },
    tailscale: { state: 'on', url: 'https://dev-pc.tail1234.ts.net' },
    pairUrl: `http://127.0.0.1:${cfg.port}/pair`,
    migration: { state: 'none' },
    pairRequests: [],
    lastDevice: null,
  });
  const updates = () => ({
    state: 'idle', current: cfg.version, version: null, notes: null, error: null, checkedAt: Date.now() - 20 * 60 * 1000, manual: false, auto: true,
    install: false, source: null, failedBefore: false,
  });
  const refuse = (cmd) => () => { throw `${cmd} is not available in the screenshot run`; };

  const handlers = {
    window_boot: () => ({ ...readTarget(), device: cfg.name, titleBar: cfg.titleBar, os: cfg.os }),
    window_switch: ({ machineId, ws } = {}) => { writeTarget(machineId, ws); return null; },
    window_open: ({ machineId, ws } = {}) => { writeTarget(machineId, ws); setTimeout(() => location.reload(), 0); return null; },
    window_list: () => { const t = readTarget(); return [{ machineId: t.machineId, ws: t.ws || null, current: true }]; },
    host_status: status,
    machines_list: () => [localMachine(), ...saved],
    machine_connect: ({ id } = {}) => {
      if (id === 'local') return { wsUrl, routes: [{ kind: 'local', wsUrl }], token: cfg.token, name: cfg.name, machineId: cfg.machineId };
      const m = saved.find((x) => x.id === id);
      if (!m) throw 'That PC is not saved any more';
      return { wsUrl: m.wsUrl, routes: [{ kind: m.routeKind || 'tailscale', wsUrl: m.wsUrl }], token: 'demo-token-of-a-pc-that-is-offline', name: m.name, machineId: m.machineId };
    },
    machine_save: ({ machine } = {}) => ({ ...(machine || {}), local: false }),
    machine_delete: () => null,
    autostart_get: () => true,
    autostart_set: () => null,
    update_status: updates,
    update_check: updates,
    update_auto_set: updates,
    update_self_set: updates,
    update_activity: () => null,
    sync_key_status: () => ({ state: 'none' }),
    reveal: () => null,
    pick_folder: () => null,
    folder_open: refuse('Opening a folder'),
    pair_open: refuse('The pairing window'),
    'plugin:opener|open_url': refuse('Opening links'),
    app_quit: refuse('Quit'),
    update_install: refuse('Installing updates'),
    update_window_open: refuse('The update window'),
  };

  let maximized = true;
  const fakeWindow = {
    label: 'wb-main',
    isMaximized: async () => maximized,
    isFullscreen: async () => false,
    toggleMaximize: async () => { maximized = !maximized; },
    minimize: async () => {},
    close: async () => {},
    destroy: async () => {},
    setTitle: async () => {},
    setFocus: async () => {},
    onResized: async () => () => {},
    onCloseRequested: async () => () => {},
    addEventListener: () => {},
  };

  window.__TAURI__ = {
    core: {
      invoke: async (cmd, args) => {
        const fn = handlers[cmd];
        if (!fn) throw `${cmd} is not available in the screenshot run`;
        return fn(args || {});
      },
    },
    event: { listen: async () => () => {}, emit: async () => {} },
    window: { getCurrentWindow: () => fakeWindow },
  };
}
