import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { once } from 'node:events';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { createServer } from 'node:http';
import { createSecureServer } from 'node:http2';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { getCACertificates, setDefaultCACertificates } from 'node:tls';
import { PaperplanesHttpClient } from './index.js';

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
  const directory = mkdtempSync(join(tmpdir(), 'paperplanes-http-test-'));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const key = join(directory, 'key.pem');
  const cert = join(directory, 'cert.pem');
  execFileSync('openssl', [
    'req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1',
    '-subj', '/CN=localhost', '-addext', 'subjectAltName=IP:127.0.0.1',
    '-keyout', key, '-out', cert,
  ], { stdio: 'ignore' });
  const defaultCas = getCACertificates('default');
  setDefaultCACertificates([...defaultCas, readFileSync(cert, 'utf8')]);
  t.after(() => setDefaultCACertificates(defaultCas));

  const server = createSecureServer({ key: readFileSync(key), cert: readFileSync(cert), allowHTTP1: true });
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
