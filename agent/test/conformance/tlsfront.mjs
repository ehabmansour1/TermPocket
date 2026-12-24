// A TLS front for a test relay (m67-spec §11.4, 82-relay-client): terminates TLS on 127.0.0.1 with the test CA's
// leaf (agent/test/fixtures/tls, SAN IP:127.0.0.1 + DNS:localhost) and pipes the plain bytes to the relay behind
// it, so a relay client talks wss:// / https:// to it exactly as to a real relay behind a proxy. Only the test
// trusts the CA: the door through `--test --test-extra-root <CA_PEM>`, Node through NODE_EXTRA_CA_CERTS.
// Records every TLS connection's SNI (servername) for the test.

import fs from 'node:fs';
import net from 'node:net';
import path from 'node:path';
import tls from 'node:tls';
import { fileURLToPath } from 'node:url';

const FIXTURES = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', 'fixtures', 'tls');
/** The test CA (a trust anchor for the clients under test). */
export const CA_PEM = path.join(FIXTURES, 'ca.pem');

/**
 * Start a TLS front for `target` ({port}, e.g. a startRelay() result). Resolves {port, url: "wss://…",
 * http: "https://…", connections: [{servername}], close()}. `host`: the name in the URLs (127.0.0.1 or
 * localhost; both are in the leaf's SAN).
 */
export async function startTlsFront(target, { host = '127.0.0.1' } = {}) {
  const connections = [];
  const sockets = new Set();
  const server = tls.createServer(
    {
      key: fs.readFileSync(path.join(FIXTURES, 'relay-key.pem')),
      cert: fs.readFileSync(path.join(FIXTURES, 'relay.pem')),
      minVersion: 'TLSv1.2',
    },
    (clear) => {
      connections.push({ servername: clear.servername || null });
      const plain = net.connect(target.port, '127.0.0.1');
      for (const s of [clear, plain]) {
        sockets.add(s);
        s.on('close', () => sockets.delete(s));
        s.on('error', () => {
          clear.destroy();
          plain.destroy();
        });
      }
      clear.pipe(plain);
      plain.pipe(clear);
    },
  );
  server.on('tlsClientError', () => {});
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', resolve);
  });
  const { port } = server.address();
  return {
    port,
    url: `wss://${host}:${port}`,
    http: `https://${host}:${port}`,
    connections,
    close() {
      for (const s of sockets) s.destroy();
      return new Promise((r) => server.close(() => r()));
    },
  };
}
