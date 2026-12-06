import assert from 'node:assert/strict';
import { once } from 'node:events';
import { createServer } from 'node:http';
import { createSecureServer } from 'node:http2';
import test from 'node:test';
import { PaperplanesHttpClient } from './index.js';
import { goawayFixture } from './test-fixtures/goaway.mjs';
import { trustedTls } from './test-fixtures/tls.mjs';

async function listen(server, protocol) {
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return `${protocol}://127.0.0.1:${server.address().port}`;
}

async function runWave(client, path, count) {
  const credentials = Array.from({ length: count }, (_, index) => `Bearer ${path}-${index}`);
  const replies = await Promise.all(credentials.map(async (authorization) => {
    const response = await client.request(path, {
      method: 'POST', body: '{}', headers: { Authorization: authorization },
    });
    assert.equal(response.status, 200);
    return response.text();
  }));
  assert.deepEqual(replies, credentials);
}

test('uses and reuses a bounded HTTP/1.1 pool', async (t) => {
  let connections = 0;
  let concurrent = 0;
  let peakConcurrent = 0;
  const server = createServer((request, response) => {
    if (request.url === '/redirect') {
      response.writeHead(302, { location: '/' }).end();
      return;
    }
    concurrent++;
    peakConcurrent = Math.max(peakConcurrent, concurrent);
    request.resume();
    setTimeout(() => {
      concurrent--;
      response.end(request.headers.authorization);
    }, 20);
  });
  server.on('connection', () => connections++);
  t.after(() => server.close());
  const origin = await listen(server, 'http');
  const client = new PaperplanesHttpClient(origin, { connections: 2 });
  t.after(() => client.close());
  await runWave(client, '/create', 4);
  await runWave(client, '/exec', 4);
  assert.equal(connections, 2);
  assert.equal(peakConcurrent, 2);
  await assert.rejects(client.request('//example.invalid/', { headers: { Authorization: 'Bearer test' } }), /runtime API origin/);
  await assert.rejects(client.request(`blob:${origin}/test`), /runtime API origin/);
  await assert.rejects(client.request('/', { headers: { Host: 'another.example' } }), /origin determines the Host/);
  await assert.rejects(client.request('/redirect'), TypeError);
});

test('bounds active and queued requests and recovers when a request completes', async (t) => {
  let release;
  const held = new Promise((resolve) => { release = resolve; });
  const server = createServer(async (_request, response) => {
    await held;
    response.end('ok');
  });
  const client = new PaperplanesHttpClient(await listen(server, 'http'), { connections: 1, maxRequests: 2 });
  t.after(async () => {
    release();
    await client.close();
    server.close();
  });
  const started = once(server, 'request');
  const first = client.request('/');
  await started;
  const second = client.request('/');
  await assert.rejects(client.request('/'), (error) => {
    assert.equal(error.cause?.message, 'Paperplanes HTTP request limit reached');
    return true;
  });
  release();
  for (const pending of [first, second]) {
    assert.equal(await (await pending).text(), 'ok');
  }
  assert.equal(await (await client.request('/')).text(), 'ok');
});

test('negotiates TLS HTTP/2 and multiplexes both request waves', async (t) => {
  const server = createSecureServer({ ...trustedTls(t), allowHTTP1: true });
  let sessions = 0;
  let concurrent = 0;
  let peakConcurrent = 0;
  server.on('session', () => sessions++);
  server.on('request', (request, response) => {
    concurrent++;
    peakConcurrent = Math.max(peakConcurrent, concurrent);
    request.resume();
    setTimeout(() => {
      concurrent--;
      response.end(request.headers.authorization);
    }, 20);
  });
  t.after(() => server.close());
  const client = new PaperplanesHttpClient(await listen(server, 'https'));
  t.after(() => client.close());
  await runWave(client, '/create', 100);
  await runWave(client, '/exec', 100);
  await assert.rejects(client.request('/', { headers: { host: 'another.example' } }), /origin determines the Host/);
  assert.equal(sessions, 1);
  assert.ok(peakConcurrent > 1);
});

test('drains accepted requests and retries only refused replayable bodies in an active wave', { timeout: 10_000 }, async (t) => {
  const { origin, accepted, frames } = await goawayFixture(t, trustedTls(t));
  const codes = [];
  const client = new PaperplanesHttpClient(origin, { connections: 1, onGoaway: code => codes.push(code) });
  t.after(() => client.close());
  await (await client.request('/warm')).text();

  const post = (path, body) => client.request(path, {
    method: 'POST', body, signal: AbortSignal.timeout(5000),
  }).then(response => response.text());
  const bodies = [
    ['string', '{"value":"π"}'],
    ['buffer', Buffer.from([0, 42, 255])],
    ['view', Uint8Array.of(36, 20, 21, 37).subarray(1, 3)],
    ['blob', new Blob(['immutable'])],
  ];
  const [drain, ambiguous, streaming, ...retried] = await Promise.allSettled([
    post('/drain', ''), post('/ambiguous', '{}'),
    client.request('/streaming', {
      method: 'POST', duplex: 'half', signal: AbortSignal.timeout(5000),
      body: new ReadableStream({ start(controller) { controller.enqueue(Uint8Array.of(42)); controller.close(); } }),
    }),
    ...bodies.map(([path, body]) => client.request('/' + path, {
      method: 'POST', body, signal: AbortSignal.timeout(5000),
    }).then(async response => Buffer.from(await response.arrayBuffer()))),
  ]);
  assert.deepEqual(drain, { status: 'fulfilled', value: 'drained' });
  assert.equal(ambiguous.status, 'rejected');
  assert.equal(streaming.status, 'rejected');
  assert.deepEqual(retried, [
    Buffer.from('{"value":"π"}'), Buffer.from([0, 42, 255]), Buffer.from([20, 21]), Buffer.from('immutable'),
  ].map(value => ({ status: 'fulfilled', value })));
  assert.deepEqual(accepted.slice().sort(), ['/ambiguous', '/blob', '/buffer', '/drain', '/string', '/view', '/warm']);
  assert.deepEqual(frames, [{ code: 0, lastStreamId: 5 }]);
  assert.deepEqual(codes, [0]);
});
