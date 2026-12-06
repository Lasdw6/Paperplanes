import { once } from 'node:events';
import { createSecureServer, constants } from 'node:http2';

const { NGHTTP2_NO_ERROR, NGHTTP2_INTERNAL_ERROR } = constants;

// Send GOAWAY at a request budget while one accepted POST is still draining
// and another accepted POST loses its response. Ignore requests above the
// advertised last stream ID as a proxy would after reaching its limit.
export async function goawayFixture(t, tls, budget = 3) {
  const server = createSecureServer(tls);
  const sessions = new Map();
  const accepted = [];
  const frames = [];
  let initial;
  let lastAccepted;
  let draining;
  let ambiguous;
  let count = 0;
  let connections = 0;

  server.on('session', session => {
    initial ??= session;
    sessions.set(session, ++connections);
    session.once('close', () => sessions.delete(session));
  });

  server.on('stream', (stream, headers) => {
    stream.on('error', () => {}); // The test closes streams deliberately.
    const path = headers[':path'];
    if (stream.session === initial && ++count > budget) {
      if (frames.length === 0) {
        frames.push({ code: NGHTTP2_NO_ERROR, lastStreamId: lastAccepted });
        stream.session.goaway(NGHTTP2_NO_ERROR, lastAccepted);
        draining.respond({ 'x-paperplanes-bench-connection': `1:${(draining.id + 1) / 2}` });
        draining.end('drained');
        ambiguous.close(NGHTTP2_INTERNAL_ERROR);
      }
      return;
    }
    if (stream.session === initial) lastAccepted = stream.id;
    accepted.push(path);
    if (stream.session === initial && path === '/drain') {
      draining = stream;
    } else if (stream.session === initial && path === '/ambiguous') {
      ambiguous = stream;
    } else {
      const connection = sessions.get(stream.session);
      const chunks = [];
      stream.on('data', chunk => chunks.push(chunk));
      stream.on('end', () => {
        stream.respond({ 'x-paperplanes-bench-connection': `${connection}:${(stream.id + 1) / 2}` });
        stream.end(Buffer.concat(chunks));
      });
    }
  });

  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(() => {
    for (const session of sessions.keys()) session.destroy();
    return new Promise(resolve => server.close(resolve));
  });
  return { origin: `https://127.0.0.1:${server.address().port}`, accepted, frames };
}
