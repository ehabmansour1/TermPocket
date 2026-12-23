// Paired devices (PROTOCOL.md §10.13): devices.json next to config.json, one device token per device.
//
//   devices.json (mode 0600, written atomically):
//     {version:1, legacy:{enabled, lastSeen}, devices:[{id, name, kind, scope, tokenHash, createdAt, lastSeen,
//      via, relayKeyShared?}]}
//
// A device token is `d_<26 Crockford chars>.<43 base64url chars>`; only base64url(sha256(token)) is stored, and
// every check is a constant-time compare (a dummy compare for unknown ids). "Legacy pairing" is the master
// token of config.json: accepted from other devices only while legacy.enabled (server.js decides; this module
// keeps the switch). A missing file means "legacy on, no devices" and is written on the first change only, so
// an install that never pairs anything is unchanged on disk. A damaged file is moved aside to
// devices.json.corrupt and the store starts over with legacy ON (old phones must keep working); that reset is
// reported through warning() until the next successful write.

import crypto from 'node:crypto';
import fs from 'node:fs';
import { writeJsonAtomic } from './config.js';

export const DEVICE_ID_RE = /^d_[0-9A-HJKMNP-TV-Z]{26}$/;
export const DEVICE_TOKEN_RE = /^d_[0-9A-HJKMNP-TV-Z]{26}\.[A-Za-z0-9_-]{43}$/;
export const KINDS = new Set(['computer', 'phone', 'browser']);
/** At most this many paired devices (mint refuses more with E_BUSY). */
export const MAX_DEVICES = 64;
/** How a device was last reached (`local` = this PC itself, never stored for a device in practice). */
export const VIAS = new Set(['local', 'direct', 'tailscale', 'relay']);

const CROCKFORD = '0123456789ABCDEFGHJKMNPQRSTVWXYZ';
const HASH_RE = /^[A-Za-z0-9_-]{43}$/;
const FLUSH_MS = 300_000;
/** Compared against for unknown ids, so a miss costs the same as a hit. */
const DUMMY_HASH = crypto.createHash('sha256').update('termpocket-no-such-device', 'utf8').digest();
export const CORRUPT_WARNING = 'devices.json was damaged: paired devices were reset and legacy pairing is on';

/** A UTF-16 surrogate without its partner (not representable in UTF-8; the services host refuses it). */
const LONE_SURROGATE_RE = /[\ud800-\udbff](?![\udc00-\udfff])|(?<![\ud800-\udbff])[\udc00-\udfff]/g;

/**
 * A device name (`auth.device`, a pairing request's name): a string, control characters (C0, DEL and C1: the
 * desktop host drops a `pair.request` line whose name has any) and lone surrogates removed, trimmed, at most
 * 64 characters (never cutting an emoji in half); else ''.
 */
export function cleanDevice(v) {
  if (typeof v !== 'string') return '';
  let s = v.replace(/[\x00-\x1f\x7f-\x9f]/g, '').replace(LONE_SURROGATE_RE, '').trim().slice(0, 64);
  if (/[\ud800-\udbff]$/.test(s)) s = s.slice(0, -1);
  return s.trim();
}

/** An Error that rpc.js sends with its code: `{t:'res', ok:false, e, code}`. */
export function codedError(message, code) {
  return Object.assign(new Error(message), { code });
}

/** base64url(sha256(token)). */
export function hashToken(token) {
  return crypto.createHash('sha256').update(String(token), 'utf8').digest('base64url');
}

function newDeviceId() {
  let s = 'd_';
  for (let i = 0; i < 26; i++) s += CROCKFORD[crypto.randomInt(32)];
  return s;
}

const finiteOrNull = (v) => (typeof v === 'number' && Number.isFinite(v) ? v : null);

/** A stored entry from the file, or null when it must be dropped (bad id or hash). */
function sanitizeEntry(e) {
  if (!e || typeof e !== 'object' || Array.isArray(e)) return null;
  if (typeof e.id !== 'string' || !DEVICE_ID_RE.test(e.id)) return null;
  if (typeof e.tokenHash !== 'string' || !HASH_RE.test(e.tokenHash)) return null;
  const d = {
    id: e.id,
    name: cleanDevice(e.name) || 'Unnamed device',
    kind: KINDS.has(e.kind) ? e.kind : 'browser',
    scope: 'full',
    tokenHash: e.tokenHash,
    createdAt: finiteOrNull(e.createdAt) ?? 0,
    lastSeen: finiteOrNull(e.lastSeen),
    via: VIAS.has(e.via) ? e.via : null,
  };
  if (e.relayKeyShared === true) d.relayKeyShared = true;
  return d;
}

/** A copy without the token hash (what every caller outside this module sees). */
function publicCopy(d) {
  return {
    id: d.id,
    name: d.name,
    kind: d.kind,
    scope: d.scope,
    createdAt: d.createdAt,
    lastSeen: d.lastSeen,
    via: d.via,
    relayKeyShared: d.relayKeyShared === true,
  };
}

/**
 * @param {object} opts
 * @param {string|null} opts.file   <configDir>/devices.json; null = memory only (tests, fixtures without a config dir)
 * @param {object} [opts.log]
 * @param {() => number} [opts.now]
 * @param {number} [opts.flushMs]   how often `seen()` updates are written (at most)
 */
export function createDeviceStore({ file = null, log, now = Date.now, flushMs = FLUSH_MS } = {}) {
  const logger = log ?? { info() {}, warn() {}, error() {}, debug() {} };
  /** id → stored entry (with tokenHash) */
  const devices = new Map();
  const legacy = { enabled: true, lastSeen: null };
  let warning = null;
  /** The file exists (loaded or written): `seen()` updates are only persisted then. */
  let onDisk = false;
  /** A change that is not on disk yet (a failed write, or `seen()`). */
  let dirty = false;
  let disposed = false;

  load();

  // `flush` is a function declaration below (hoisted).
  const flushTimer = setInterval(() => flush(), Math.max(1000, flushMs));
  flushTimer.unref?.();

  function load() {
    if (!file) return;
    let text;
    try {
      text = fs.readFileSync(file, 'utf8');
    } catch (err) {
      if (err.code === 'ENOENT') return;
      // Unreadable (permissions, a folder…): keep legacy on, do not touch the file, say so.
      warning = CORRUPT_WARNING;
      logger.error(`cannot read ${file}: ${err.message}; paired devices are not available and legacy pairing is on`);
      return;
    }
    let data = null;
    try {
      data = JSON.parse(text.replace(/^\ufeff/, ''));
    } catch {
      data = null;
    }
    if (!data || typeof data !== 'object' || Array.isArray(data) || data.version !== 1 || !Array.isArray(data.devices)) {
      const aside = `${file}.corrupt`;
      try {
        fs.renameSync(file, aside);
      } catch (err) {
        logger.warn(`cannot move the damaged ${file} aside: ${err.message}`);
      }
      warning = CORRUPT_WARNING;
      logger.error(`${file} is damaged (moved to ${aside}): paired devices were reset, legacy pairing is on; computers paired by code must pair again`);
      return;
    }
    onDisk = true;
    const l = data.legacy && typeof data.legacy === 'object' ? data.legacy : {};
    legacy.enabled = l.enabled !== false;
    legacy.lastSeen = finiteOrNull(l.lastSeen);
    let dropped = 0;
    for (const raw of data.devices) {
      const d = sanitizeEntry(raw);
      if (!d || devices.has(d.id)) {
        dropped += 1;
        continue;
      }
      devices.set(d.id, d);
    }
    if (dropped) logger.warn(`${file}: ${dropped} invalid device entr${dropped === 1 ? 'y' : 'ies'} ignored`);
  }

  function snapshot() {
    return {
      version: 1,
      legacy: { enabled: legacy.enabled, lastSeen: legacy.lastSeen },
      devices: [...devices.values()].map((d) => {
        const out = { id: d.id, name: d.name, kind: d.kind, scope: d.scope, tokenHash: d.tokenHash, createdAt: d.createdAt, lastSeen: d.lastSeen, via: d.via };
        if (d.relayKeyShared) out.relayKeyShared = true;
        return out;
      }),
    };
  }

  /** Write the file now. Returns true on success; a failure is logged and retried by the next flush. */
  function persist(why) {
    if (!file) {
      dirty = false;
      warning = null;
      return true;
    }
    try {
      writeJsonAtomic(file, snapshot());
      onDisk = true;
      dirty = false;
      warning = null;
      return true;
    } catch (err) {
      dirty = true;
      logger.error(`cannot write ${file} (${why}): ${err.message}`);
      return false;
    }
  }

  /** A change that must be on disk now (rename, revoke, legacy switch): kept in memory even if the write fails. */
  function change(why) {
    dirty = true;
    persist(why);
  }

  /** Write pending `seen()` updates (only once the file exists: an untouched install stays untouched). */
  function flush() {
    if (dirty && (onDisk || devices.size > 0)) persist('flush');
  }

  return {
    legacyEnabled() {
      return legacy.enabled;
    },

    setLegacy(enabled) {
      const v = enabled === true;
      if (legacy.enabled === v) return;
      legacy.enabled = v;
      change(v ? 'legacy pairing on' : 'legacy pairing off');
    },

    legacy() {
      return { enabled: legacy.enabled, lastSeen: legacy.lastSeen };
    },

    list() {
      return [...devices.values()].map(publicCopy);
    },

    get(id) {
      const d = typeof id === 'string' ? devices.get(id) : undefined;
      return d ? publicCopy(d) : null;
    },

    get size() {
      return devices.size;
    },

    /**
     * Pair a new device: → {device, token}. The token is returned once and never stored or logged.
     * Throws E_BADPARAM (empty name), E_BUSY (64 devices) or the write error (nothing is kept then).
     */
    mint({ name, kind, via } = {}) {
      const clean = cleanDevice(name);
      if (!clean) throw codedError('missing or invalid parameter: name', 'E_BADPARAM');
      if (devices.size >= MAX_DEVICES) throw codedError(`too many paired devices (${MAX_DEVICES}): revoke one first`, 'E_BUSY');
      let id = newDeviceId();
      while (devices.has(id)) id = newDeviceId();
      const token = `${id}.${crypto.randomBytes(32).toString('base64url')}`;
      const d = {
        id,
        name: clean,
        kind: KINDS.has(kind) ? kind : 'browser',
        scope: 'full',
        tokenHash: hashToken(token),
        createdAt: now(),
        lastSeen: null,
        via: VIAS.has(via) ? via : null,
      };
      devices.set(id, d);
      if (!persist('pair')) {
        devices.delete(id);
        throw codedError(`cannot save the new device: devices.json could not be written`, 'E_IO');
      }
      logger.info(`device paired: ${d.name} (${d.kind}, ${id})`);
      return { device: publicCopy(d), token };
    },

    /** The device a token belongs to, or null. Constant time with respect to the stored hashes. */
    verify(token) {
      if (typeof token !== 'string' || !DEVICE_TOKEN_RE.test(token)) return null;
      const id = token.slice(0, 28);
      const d = devices.get(id);
      const given = crypto.createHash('sha256').update(token, 'utf8').digest();
      const expected = d ? Buffer.from(d.tokenHash, 'base64url') : DUMMY_HASH;
      const ok = expected.length === given.length && crypto.timingSafeEqual(expected, given);
      return d && ok ? publicCopy(d) : null;
    },

    rename(id, name) {
      const d = typeof id === 'string' ? devices.get(id) : undefined;
      const clean = cleanDevice(name);
      if (!d || !clean) return false;
      if (d.name !== clean) {
        d.name = clean;
        change('rename');
      }
      return true;
    },

    remove(id) {
      if (typeof id !== 'string' || !devices.has(id)) return false;
      const d = devices.get(id);
      devices.delete(id);
      change('revoke');
      logger.info(`device revoked: ${d.name} (${id})`);
      return true;
    },

    markRelayShared(id) {
      const d = typeof id === 'string' ? devices.get(id) : undefined;
      if (!d) return false;
      if (!d.relayKeyShared) {
        d.relayKeyShared = true;
        change('relay key shared');
      }
      return true;
    },

    warning() {
      return warning;
    },

    /** A device (or 'legacy') connected: lastSeen/via in memory, written by the next flush. */
    seen(id, via) {
      const t = now();
      if (id === 'legacy') {
        legacy.lastSeen = t;
        dirty = true;
        return;
      }
      const d = typeof id === 'string' ? devices.get(id) : undefined;
      if (!d) return;
      d.lastSeen = t;
      if (VIAS.has(via)) d.via = via;
      dirty = true;
    },

    flush,

    dispose() {
      if (disposed) return;
      disposed = true;
      clearInterval(flushTimer);
      flush();
    },
  };
}
