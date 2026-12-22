// TermPocket Desktop (the Tauri app): detection and the launcher → workbench session handoff.
//
// The desktop app bundles this web app and talks to an agent elsewhere (this PC, another PC over
// Tailscale, or a relay). Its launcher page (launcher.html) picks a PC and stores the chosen host in
// sessionStorage — {id, name, url, token} — then opens index.html. The token lives only there and in
// the OS keychain (via the Rust side), never in localStorage. In a browser none of this applies.

export const SESSION_KEY = 'termpocket.desktop.session';
export const ERROR_KEY = 'termpocket.desktop.error';

/** True inside the Tauri desktop app (withGlobalTauri exposes __TAURI__; __TAURI_INTERNALS__ is always there). */
export const DESKTOP_APP = typeof window !== 'undefined' && !!(window.__TAURI__ || window.__TAURI_INTERNALS__);

/**
 * Normalise a PC address to its http(s) base URL: scheme + host + port, no path, no trailing slash.
 * A bare host ("mypc.tailnet.ts.net", "127.0.0.1:8765") gets http:// for loopback / LAN-looking
 * hosts and https:// otherwise. Returns null for anything that is not http(s).
 */
export function normalizeHostUrl(text) {
  let s = String(text || '').trim();
  if (!s || /\s/.test(s)) return null;
  if (!/^[a-z][a-z0-9+.-]*:\/\//i.test(s)) {
    const host = s.split(/[/?#]/)[0].toLowerCase();
    // IPv4 literals, localhost, [::1] and single-label names are LAN-ish: plain http.
    const local = /^(?:localhost|\d{1,3}(?:\.\d{1,3}){3}|\[::1\]|[^.:[\]]+)(?::\d+)?$/.test(host);
    s = `${local ? 'http' : 'https'}://${s}`;
  }
  let u;
  try { u = new URL(s); } catch { return null; }
  if (u.protocol !== 'http:' && u.protocol !== 'https:') return null;
  if (!u.hostname || u.username || u.password) return null;
  return `${u.protocol}//${u.host}`;
}

/** ws(s)://host[:port]/ws for an http(s) base URL. */
export function socketUrlFor(baseUrl) {
  const base = normalizeHostUrl(baseUrl);
  if (!base) return null;
  return `${base.replace(/^http/, 'ws')}/ws`;
}

/** Address shown to the user: the base URL without its scheme. */
export function displayAddress(baseUrl) {
  return String(baseUrl || '').replace(/^https?:\/\//i, '');
}

/** The session chosen in the launcher, or null when there is none (or it is malformed). */
export function readSession() {
  let s = null;
  try { s = JSON.parse(sessionStorage.getItem(SESSION_KEY) || 'null'); } catch { return null; }
  if (!s || typeof s !== 'object') return null;
  const url = normalizeHostUrl(s.url);
  const token = typeof s.token === 'string' ? s.token.trim() : '';
  if (!url || !token) return null;
  return {
    id: typeof s.id === 'string' ? s.id : '',
    name: typeof s.name === 'string' && s.name.trim() ? s.name.trim() : displayAddress(url),
    url,
    token,
  };
}

export function writeSession({ id, name, url, token }) {
  try { sessionStorage.setItem(SESSION_KEY, JSON.stringify({ id, name, url, token })); return true; } catch { return false; }
}

export function clearSession() {
  try { sessionStorage.removeItem(SESSION_KEY); } catch { /* storage unavailable */ }
}

/** Error left by the workbench for the launcher to show once (read-and-clear). */
export function takeLauncherError() {
  try {
    const e = sessionStorage.getItem(ERROR_KEY);
    sessionStorage.removeItem(ERROR_KEY);
    return e || '';
  } catch { return ''; }
}

/** Leave the workbench for the PC chooser, optionally with an error for it to show. */
export function goToLauncher(error) {
  clearSession();
  try {
    if (error) sessionStorage.setItem(ERROR_KEY, String(error));
    else sessionStorage.removeItem(ERROR_KEY);
  } catch { /* storage unavailable */ }
  location.replace('launcher.html');
}

/** Call a Tauri command (window.__TAURI__.core.invoke); rejects outside the desktop app. */
export function invoke(cmd, args) {
  const core = window.__TAURI__ && window.__TAURI__.core;
  if (core && typeof core.invoke === 'function') return core.invoke(cmd, args);
  const internals = window.__TAURI_INTERNALS__;
  if (internals && typeof internals.invoke === 'function') return internals.invoke(cmd, args);
  return Promise.reject(new Error('Not running in TermPocket Desktop'));
}
