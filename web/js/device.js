// This device's display name, sent with auth (PROTOCOL §10.6) and shown to other devices
// ("Unsaved changes from Phone", "open on Browser"). A label only: never used to decide anything.
//
// localStorage['termpocket.deviceName'] overrides it; otherwise "Phone" on a phone or tablet and
// "Browser" elsewhere. No DOM access at import time.

const NAME_KEY = 'termpocket.deviceName';

/** The device name (at most 64 characters, no control characters). */
export function deviceName() {
  let stored = null;
  try { stored = globalThis.localStorage ? globalThis.localStorage.getItem(NAME_KEY) : null; } catch { stored = null; }
  if (typeof stored === 'string' && stored.trim()) {
    let name = stored.trim();
    // Tolerate a JSON-encoded string (written through ui.js `store`).
    if (/^".*"$/.test(name)) { try { const v = JSON.parse(name); if (typeof v === 'string') name = v.trim(); } catch { /* keep as is */ } }
    // eslint-disable-next-line no-control-regex
    name = name.replace(/[\u0000-\u001f\u007f]/g, '').slice(0, 64);
    if (name) return name;
  }
  const ua = globalThis.navigator && typeof globalThis.navigator.userAgent === 'string' ? globalThis.navigator.userAgent : '';
  return /Mobi|Android|iPhone|iPad/.test(ua) ? 'Phone' : 'Browser';
}
