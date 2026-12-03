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
  const replies = await Promise.all(Array.from({ length: count }, async () => {
    const response = await client.request(path, { method: 'POST', body: '{}' });
    assert.equal(response.status, 200);
    return response.text();
  }));
  assert.deepEqual(replies, Array(count).fill('ok'));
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
      response.end('ok');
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
  await assert.rejects(client.request('/redirect'), TypeError);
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
      response.end('ok');
    }, 20);
  });
  t.after(() => server.close());
  const client = new PaperplanesHttpClient(await listen(server, 'https'));
  t.after(() => client.close());
  await runWave(client, '/create', 100);
  await runWave(client, '/exec', 100);
  assert.equal(sessions, 1);
  assert.ok(peakConcurrent > 1);
});
