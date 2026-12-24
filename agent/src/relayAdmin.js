// relay.share / relay.set / relay.makeDefault (PROTOCOL.md §10.13): a second computer uses the same relay.
//
//  * relay.share {} → {url, key}: this PC itself, or a paired device of kind `computer` (never a phone, a
//    browser or a master-token socket). The device is marked `relayKeyShared` (Devices says "had your relay
//    key" and asks for a key rotation when it is revoked). The key is never logged.
//  * relay.set {url|null, key?, default?} (this PC only): probes the relay's /healthz first and refuses a relay
//    older than 1.1 (two PCs on a 1.0 relay replace each other); keeps relay.json.bak; writes relay.json with
//    "app": true and restarts the relay client. `url: null` removes only a relay.json this method wrote.
//  * relay.makeDefault {} (this PC only): old phone links (no machine id) open this PC.

import { DEVICE_ID_RE, codedError } from './devices.js';
import { loadRelayConfig, probeRelay, removeRelayConfig, writeRelayConfig } from './relayClient.js';

const MAX_URL = 300;
const WAIT_STATE_MS = 5000;

/** `wss://host[:port]` (no path, query, fragment or user info), or null. */
export function normalizeRelayUrl(value) {
  if (typeof value !== 'string') return null;
  const text = value.trim().replace(/\/+$/, '');
  if (!text || text.length > MAX_URL || !/^wss?:\/\//i.test(text)) return null;
  let u;
  try {
    u = new URL(text);
  } catch {
    return null;
  }
  if (u.protocol !== 'wss:' && u.protocol !== 'ws:') return null;
  if (u.username || u.password || u.search || u.hash || (u.pathname && u.pathname !== '/')) return null;
  if (!u.hostname) return null;
  return `${u.protocol}//${u.host}`;
}

/** A relay key the app accepts (relay.set): 32–256 characters, no white space. Exported for the vectors test. */
export function validKey(key) {
  return typeof key === 'string' && key.length >= 32 && key.length <= 256 && !/\s/.test(key);
}

const forbidden = () => codedError('only TermPocket on this PC can do that', 'E_FORBIDDEN');

/**
 * @param {object} opts
 * @param {string|null} opts.configDir
 * @param {object} opts.devices                         the device store (kind / relayKeyShared)
 * @param {() => object|null} opts.getRelay              current relay config ({url, key, mayDefault, app}) or null
 * @param {(cfg: object|null) => Promise<{state, detail}>|void} opts.restart  restart (or stop) the relay client;
 *                                                       may resolve with its first connected/error state
 * @param {() => boolean} [opts.makeDefault]             send {t:"make-default"} to the relay
 * @param {() => void} [opts.invalidateHosts]            the Host policy forgets its relay-host cache
 * @param {() => void} [opts.onChanged]                  devices changed (relayKeyShared)
 * @param {object} [opts.log]
 * @param {() => boolean} [opts.delegated]               desktop app M6 (PROTOCOL.md §10.19): the host's door runs
 *                                                       the relay; relay.* are then forwarded to it (callDoor)
 * @param {(m: string, p: object, client: object) => Promise<object>} [opts.callDoor]
 */
export function createRelayAdmin({
  configDir = null,
  devices,
  getRelay = () => null,
  restart = () => {},
  makeDefault = () => false,
  invalidateHosts = () => {},
  onChanged = () => {},
  log,
  delegated = () => false,
  callDoor = null,
} = {}) {
  const logger = log ?? { info() {}, warn() {}, error() {}, debug() {} };
  /** The door runs the relay: forward (it owns relay.json, the key and the client). */
  const viaDoor = () => typeof callDoor === 'function' && delegated() === true;

  function requireLocal(client) {
    if (client?.local !== true) throw forbidden();
  }

  /** The relay.json on disk ({…, app}) or null; a damaged file counts as written by hand. */
  function currentFile() {
    if (!configDir) return null;
    try {
      return loadRelayConfig(configDir);
    } catch {
      return { app: false, damaged: true };
    }
  }

  /** Waits up to 5 s for the restarted client's first connected/error state (or nothing). */
  async function settle(pending) {
    if (!pending || typeof pending.then !== 'function') return null;
    let timer;
    const timeout = new Promise((resolve) => {
      timer = setTimeout(() => resolve(null), WAIT_STATE_MS);
      timer.unref?.();
    });
    try {
      return await Promise.race([pending, timeout]);
    } catch {
      return null;
    } finally {
      clearTimeout(timer);
    }
  }

  const methods = {
    'relay.share': (_p, client) => {
      let device = null;
      if (client?.local !== true) {
        const id = client?.deviceId;
        device = typeof id === 'string' && DEVICE_ID_RE.test(id) ? devices?.get(id) : null;
        // Phones, browsers and master-token sockets never get the key (a key holder can register as any PC).
        if (!device || device.kind !== 'computer') throw forbidden();
      }
      if (viaDoor()) return shareViaDoor(_p, client, device);
      const relay = getRelay();
      if (!relay || typeof relay.url !== 'string' || typeof relay.key !== 'string') throw codedError('this PC does not use a relay', 'E_RELAY');
      if (device) {
        devices.markRelayShared(device.id);
        onChanged();
        logger.info(`relay key shared with ${device.name}`);
      } else {
        logger.info('relay key shared with this PC');
      }
      return { url: relay.url, key: relay.key };
    },

    'relay.set': async (p, client) => {
      requireLocal(client);
      if (viaDoor()) return callDoor('relay.set', p, client);
      if (!configDir) throw codedError('this PC has no config folder', 'E_RELAY');
      if (p.url === null) {
        const file = currentFile();
        if (!file) {
          await settle(restart(null));
          return { url: null };
        }
        if (file.app !== true) throw codedError('relay.json was set up by hand: edit or remove it yourself', 'E_FORBIDDEN');
        removeRelayConfig(configDir);
        invalidateHosts();
        await settle(restart(null));
        logger.info('relay removed (relay.json renamed to relay.json.removed)');
        return { url: null };
      }
      const url = normalizeRelayUrl(p.url);
      if (!url) throw codedError('missing or invalid parameter: url', 'E_BADPARAM');
      let key = p.key;
      if (key === undefined || key === null) {
        const relay = getRelay();
        key = relay && normalizeRelayUrl(relay.url) === url ? relay.key : undefined;
      }
      if (!validKey(key)) throw codedError('missing or invalid parameter: key', 'E_BADPARAM');
      if (p.default !== undefined && typeof p.default !== 'boolean') throw codedError('missing or invalid parameter: default', 'E_BADPARAM');

      let health;
      try {
        health = await probeRelay(url, { timeoutMs: WAIT_STATE_MS });
      } catch (err) {
        throw codedError(`cannot reach the relay at ${url}: ${err?.message || 'no answer'}`, 'E_RELAY');
      }
      if (!health || health.multi !== true) {
        const v = health && health.version ? String(health.version).slice(0, 32) : 'older than 1.1';
        throw codedError(`the relay at ${url} is version ${v}: update it to 1.1.0 or later before a second PC uses it`, 'E_RELAY_OLD');
      }
      writeRelayConfig(configDir, { url, key, mayDefault: p.default === true });
      invalidateHosts();
      const cfg = loadRelayConfig(configDir);
      const state = await settle(restart(cfg));
      logger.info(`relay set to ${url} (relay ${health.version || '?'}${p.default === true ? '' : ', not the default PC'})`);
      if (state && state.state === 'error' && /HTTP 401/.test(String(state.detail ?? ''))) {
        throw codedError('the relay refused the key (HTTP 401)', 'E_RELAY');
      }
      return { url, version: health.version ?? null, multi: true };
    },

    'relay.makeDefault': (_p, client) => {
      requireLocal(client);
      if (viaDoor()) return callDoor('relay.makeDefault', _p, client);
      if (!getRelay()) throw codedError('this PC does not use a relay', 'E_RELAY');
      makeDefault();
      logger.info('asked the relay to open old phone links on this PC');
      return { sent: true };
    },
  };

  /** relay.share through the door; this engine keeps devices.json, so it records who got the key. */
  async function shareViaDoor(p, client, device) {
    const r = await callDoor('relay.share', p, client);
    if (device) {
      devices.markRelayShared(device.id);
      onChanged();
      logger.info(`relay key shared with ${device.name}`);
    }
    return r;
  }

  return { methods };
}
