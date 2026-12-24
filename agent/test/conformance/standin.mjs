// A scriptable stand-in relay for 82-relay-client and 88-syncnet (m67-spec §11.4): the relay protocol of
// PROTOCOL.md §10.14 (control socket /agent, data sockets /agent/data) on raw `ws` servers, plus a recording
// /sync/v1 API (§10.16). Everything is on 127.0.0.1, port 0. A test sets the behaviour on the returned object
// (hello, refuse, pong, sync) and reads what the relay client did (agents, datas, requests).

import crypto from 'node:crypto';
import http from 'node:http';
import net from 'node:net';
import { WebSocket, WebSocketServer } from 'ws';

import { waitFor } from './lib.mjs';

const json = (res, status, body) => {
  const text = JSON.stringify(body);
  res.writeHead(status, { 'Content-Type': 'application/json', 'Content-Length': Buffer.byteLength(text) });
  res.end(text);
};

/** A 16-hex epoch, a sync device id and secret in the relay's formats. */
export const newEpoch = () => crypto.randomBytes(8).toString('hex');
export const newSyncId = () => `s_${crypto.randomBytes(12).toString('hex')}`;
export const newSyncSecret = () => crypto.randomBytes(32).toString('base64url');

/**
 * Start a stand-in relay. Options and the matching mutable fields of the result:
 *   key          the relay key it accepts (Authorization: Bearer <key>); random by default
 *   hello(q)     the hello frame for an /agent connection with query `q` (URLSearchParams), or null for none
 *   refuse(kind, q, req)  an HTTP status to refuse an upgrade with (e.g. 401, 502), or null to accept
 *   pong         answer {t:"ping"} with {t:"pong"} and protocol pings with pongs (false: a silent relay)
 *   sync         the /sync/v1 behaviour: "on" (default) | "old" (404 everywhere) | "off" (503 E_SYNC_OFF) |
 *                "hang" (never answers) | a function (req, url, body) → {status, body} | undefined (default)
 *   drop         (field only) true: every /sync/v1 request gets its connection reset (a network error)
 * Result: {url, http, port, key, agents[], datas[], requests[], openPhone(agent, opts), closeAgents(code, reason),
 *          send(agent, obj), waitAgent(pred, ms), close()}; agents[i] = {ws, query, headers, msgs[], at, closed}.
 */
export async function startStandIn({ key = crypto.randomBytes(32).toString('base64url'), hello, refuse = null, pong = true, sync = 'on' } = {}) {
  const agents = [];
  const datas = [];
  const requests = [];
  const devices = new Map();
  const epoch = newEpoch();
  const sr = {
    key,
    hello: hello ?? ((q) => ({ t: 'hello', relay: '1.2.0', multi: true, machine: q.get('m'), isDefault: q.get('default') !== '0', sync: { api: 1, epoch, head: 0 } })),
    refuse,
    pong,
    sync,
    drop: false,
    epoch,
    devices,
    agents,
    datas,
    requests,
  };
  const wss = new WebSocketServer({ noServer: true, autoPong: false, perMessageDeflate: true });
  const server = http.createServer((req, res) => {
    const u = new URL(req.url, 'http://x');
    // A network failure (connection reset) for every /sync/v1 request while `drop` is set.
    if (sr.drop && u.pathname.startsWith('/sync/v1/')) {
      requests.push({ method: req.method, path: u.pathname, search: u.search, headers: req.headers, body: null, at: Date.now(), dropped: true });
      req.socket.destroy();
      return;
    }
    const chunks = [];
    req.on('data', (d) => chunks.push(d));
    req.on('end', () => {
      const body = Buffer.concat(chunks);
      const entry = { method: req.method, path: u.pathname, search: u.search, headers: req.headers, body, at: Date.now() };
      requests.push(entry);
      if (u.pathname === '/healthz') return json(res, 200, { ok: true, relay: '1.2.0', multi: true, online: agents.some((a) => !a.closed) });
      if (!u.pathname.startsWith('/sync/v1/')) return json(res, 404, { ok: false, e: 'not found' });
      if (sr.sync === 'hang') return;
      if (typeof sr.sync === 'function') {
        const r = sr.sync(entry, u, body);
        if (r) return json(res, r.status, r.body);
      }
      if (sr.sync === 'old') return json(res, 404, { ok: false, e: 'not found' });
      if (sr.sync === 'off') return json(res, 503, { ok: false, e: 'Upload/Get is turned off on this relay', code: 'E_SYNC_OFF' });
      const auth = String(req.headers.authorization ?? '');
      if (u.pathname === '/sync/v1/devices' && req.method === 'POST') {
        if (auth !== `Bearer ${sr.key}` && !devices.has(auth.replace(/^TP-Sync /, ''))) return json(res, 401, { ok: false, e: 'bad key', code: 'E_AUTH' });
        let p = {};
        try {
          p = JSON.parse(String(body));
        } catch {
          /* empty */
        }
        const id = newSyncId();
        const secret = newSyncSecret();
        devices.set(`${id}.${secret}`, { id, machineId: p.machineId ?? null, name: p.name ?? null, createdAt: Date.now(), lastSeen: null });
        return json(res, 201, { ok: true, id, secret, epoch });
      }
      const dev = devices.get(auth.replace(/^TP-Sync /, ''));
      if (!dev) return json(res, 401, { ok: false, e: 'unknown device', code: 'E_AUTH' });
      dev.lastSeen = Date.now();
      if (u.pathname === '/sync/v1/usage') return json(res, 200, { ok: true, epoch, used: 0, quota: 1 << 30, limits: { obj: 1048576, log: 65536, have: 1024, records: 64, objs: 256 } });
      if (u.pathname === '/sync/v1/devices' && req.method === 'GET') return json(res, 200, { ok: true, devices: [...devices.values()].map((d) => ({ id: d.id, machineId: d.machineId, name: d.name, createdAt: d.createdAt, lastSeen: d.lastSeen })) });
      if (u.pathname === '/sync/v1/log' && req.method === 'GET') return json(res, 200, { ok: true, epoch, head: 0, records: [] });
      return json(res, 200, { ok: true });
    });
  });
  server.on('upgrade', (req, sock, head) => {
    const u = new URL(req.url, 'http://x');
    const kind = u.pathname === '/agent' ? 'agent' : u.pathname === '/agent/data' ? 'data' : 'other';
    const status = req.headers.authorization !== `Bearer ${sr.key}` ? 401 : typeof sr.refuse === 'function' ? sr.refuse(kind, u.searchParams, req) : null;
    if (kind === 'other' || status) {
      sock.end(`HTTP/1.1 ${status || 404} Refused\r\nConnection: close\r\nContent-Length: 0\r\n\r\n`);
      if (kind === 'agent') agents.push({ ws: null, query: u.searchParams, headers: req.headers, msgs: [], at: Date.now(), closed: true, refused: status });
      return;
    }
    wss.handleUpgrade(req, sock, head, (ws) => {
      if (kind === 'data') {
        const d = { ws, query: u.searchParams, headers: req.headers, at: Date.now() };
        // From the start: the PC may close it at once (a 4429 for a blocked address), before openPhone's
        // poll finds it, and a 'close' listener added then would never fire.
        d.closed = new Promise((resolve) => ws.once('close', (code, reason) => resolve({ code, reason: String(reason) })));
        datas.push(d);
        return;
      }
      const a = { ws, query: u.searchParams, headers: req.headers, msgs: [], at: Date.now(), closed: false, closeCode: null };
      agents.push(a);
      ws.on('ping', (data) => {
        if (sr.pong) ws.pong(data);
      });
      ws.on('message', (data) => {
        let m;
        try {
          m = JSON.parse(String(data));
        } catch {
          return;
        }
        a.msgs.push(m);
        if (m.t === 'ping' && sr.pong) ws.send(JSON.stringify({ t: 'pong', at: m.at }));
      });
      ws.on('close', (code) => {
        a.closed = true;
        a.closeCode = code;
      });
      ws.on('error', () => {});
      const h = sr.hello(u.searchParams);
      if (h) ws.send(JSON.stringify(h));
    });
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address();
  Object.assign(sr, {
    port,
    url: `ws://127.0.0.1:${port}`,
    http: `http://127.0.0.1:${port}`,
    /** The open control sockets. */
    live: () => agents.filter((a) => a.ws && !a.closed),
    waitAgent: (pred = () => true, ms = 30_000, what = 'a control socket') => waitFor(() => agents.find((a) => a.ws && !a.closed && pred(a)), ms, what),
    send: (a, obj) => a.ws.send(JSON.stringify(obj)),
    closeAgents(code = 1011, reason = '') {
      for (const a of sr.live()) a.ws.close(code, reason);
    },
    /**
     * A phone through the relay: {t:"open"} on `agent`'s control socket, then the relay client's data socket is
     * this phone's socket. Resolves {data, request(m,p), call(m,p), closed}.
     */
    async openPhone(a, { ip = '203.0.113.5', origin = null } = {}) {
      const id = crypto.randomBytes(9).toString('base64url');
      sr.send(a, { t: 'open', id, ip, ...(origin ? { origin } : {}), ua: 'conformance' });
      const d = await waitFor(() => datas.find((x) => x.query.get('id') === id), 15_000, 'the data socket');
      return phoneOver(d);
    },
    close() {
      for (const a of agents) a.ws?.terminate();
      for (const d of datas) d.ws.terminate();
      return new Promise((r) => server.close(() => r()));
    },
  });
  return sr;
}

/** The phone end of a data socket: request/call like lib.mjs wsClient, plus `closed` {code, reason}. */
function phoneOver(d) {
  const ws = d.ws;
  let nextId = 1;
  const pending = new Map();
  const closed = d.closed;
  ws.on('message', (data, isBinary) => {
    if (isBinary) return;
    let m;
    try {
      m = JSON.parse(String(data));
    } catch {
      return;
    }
    if (m.t === 'res' && pending.has(m.id)) {
      pending.get(m.id)(m);
      pending.delete(m.id);
    }
  });
  const phone = {
    data: d,
    closed,
    request(m, p = {}, ms = 15_000) {
      if (ws.readyState !== WebSocket.OPEN) return Promise.resolve({ t: 'res', ok: false, e: 'socket not open', code: 'TEST_CLOSED' });
      const id = nextId++;
      return new Promise((resolve, reject) => {
        const t = setTimeout(() => reject(new Error(`no answer to ${m}`)), ms);
        pending.set(id, (msg) => {
          clearTimeout(t);
          resolve(msg);
        });
        ws.send(JSON.stringify({ t: 'req', id, m, p }));
      });
    },
    async call(m, p) {
      const f = await phone.request(m, p);
      if (f.ok) return f.r;
      throw Object.assign(new Error(f.e), { code: f.code, frame: f });
    },
    close: () => ws.close(),
  };
  return phone;
}

/**
 * A recording HTTP proxy in front of a relay (`target`: {port}, e.g. startRelay()): every request is recorded
 * ({method, path, search, headers, at, end}) and forwarded; WebSocket upgrades are piped as raw TCP. `hold`:
 * (entry) → a Promise to wait for before forwarding, "hang" to never answer, or null. Tracks the requests to
 * /sync/v1 in flight (`inflight`, `maxInflight`). Result: {url, http, port, requests, upgrades, hold, close()}.
 */
export async function startRecordingProxy(target) {
  const requests = [];
  const upgrades = [];
  const sockets = new Set();
  const px = { requests, upgrades, hold: null, inflight: 0, maxInflight: 0 };
  const server = http.createServer(async (req, res) => {
    const u = new URL(req.url, 'http://x');
    const entry = { method: req.method, path: u.pathname, search: u.search, headers: req.headers, at: Date.now(), end: null };
    requests.push(entry);
    const syncReq = u.pathname.startsWith('/sync/v1/');
    if (syncReq) {
      px.inflight += 1;
      px.maxInflight = Math.max(px.maxInflight, px.inflight);
    }
    const done = () => {
      if (entry.end !== null) return;
      entry.end = Date.now();
      if (syncReq) px.inflight -= 1;
    };
    res.on('close', done);
    const h = typeof px.hold === 'function' ? px.hold(entry) : null;
    if (h === 'hang') return;
    if (h && typeof h.then === 'function') await h;
    const up = http.request({ host: '127.0.0.1', port: target.port, method: req.method, path: req.url, headers: req.headers }, (r) => {
      res.writeHead(r.statusCode ?? 502, r.headers);
      r.pipe(res);
    });
    up.on('error', () => {
      if (!res.headersSent) res.writeHead(502);
      res.end();
    });
    req.pipe(up);
  });
  server.on('upgrade', (req, sock, head) => {
    upgrades.push({ path: req.url, headers: req.headers, at: Date.now() });
    const up = net.connect(target.port, '127.0.0.1', () => {
      const lines = [`${req.method} ${req.url} HTTP/${req.httpVersion}`];
      for (let i = 0; i < req.rawHeaders.length; i += 2) lines.push(`${req.rawHeaders[i]}: ${req.rawHeaders[i + 1]}`);
      up.write(`${lines.join('\r\n')}\r\n\r\n`);
      if (head?.length) up.write(head);
      sock.pipe(up);
      up.pipe(sock);
    });
    for (const s of [sock, up]) {
      sockets.add(s);
      s.on('close', () => sockets.delete(s));
      s.on('error', () => {
        sock.destroy();
        up.destroy();
      });
    }
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address();
  return Object.assign(px, {
    port,
    url: `ws://127.0.0.1:${port}`,
    http: `http://127.0.0.1:${port}`,
    close() {
      for (const s of sockets) s.destroy();
      server.closeAllConnections?.();
      return new Promise((r) => server.close(() => r()));
    },
  });
}
