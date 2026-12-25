import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { once } from 'node:events';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { accountKey, fixture, json, jsonBody, listen, tlsFixture } from './helpers.mjs';

const bun = process.env.PP_TEST_BUN ?? 'bun';
const missing = spawnSync(bun, ['--version']).status !== 0;

test('the hosted client sends requests and verifies TLS under Bun', { skip: missing && !process.env.PP_TEST_BUN && 'Bun is not installed' }, async t => {
  const tls = await tlsFixture(t);
  const { sandbox } = fixture;
  const dir = await mkdtemp(join(tmpdir(), 'paperplanes-sdk-bun-'));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const caPath = join(dir, 'ca.pem');
  await writeFile(caPath, tls.cert);
  let reads = 0;
  const server = await listen(t, async (request, response) => {
    if (request.url === '/warm') return response.end('ok');
    if (request.url === '/slow') return setTimeout(() => response.end('{"ok":true}'), 900);
    if (request.url === '/endless') return response.write('{');
    if (request.url.endsWith('/00000000-0000-4000-8000-000000000001')) {
      response.writeHead(200, { 'Content-Type': 'application/json' }).write('{');
      return setTimeout(() => response.end('}'), 600);
    }
    if (request.url.endsWith('/00000000-0000-4000-8000-000000000000')) return response.writeHead(307, { Location: '/v1/elsewhere' }).end();
    assert.equal(request.url, `/v1/sandboxes/${sandbox.id}`);
    assert.equal(request.headers.authorization, `Bearer ${accountKey('bun')}`);
    if (request.method === 'PATCH') {
      assert.equal(request.headers['if-match'], '"7"');
      return json(response, 200, { ...sandbox, ...await jsonBody(request) }, { ETag: '"8"' });
    }
    reads++;
    json(response, 200, sandbox, { ETag: '"7"' });
  }, tls);
  const run = async trusted => {
    const { NODE_EXTRA_CA_CERTS: _, ...inherited } = process.env;
    const child = spawn(bun, [fileURLToPath(new URL('./bun-client.mjs', import.meta.url))], {
      stdio: ['ignore', 'pipe', 'inherit'],
      env: { ...inherited, NODE_TLS_REJECT_UNAUTHORIZED: '0', ...(trusted ? { NODE_EXTRA_CA_CERTS: caPath } : {}),
        PP_BUN_FIXTURE: JSON.stringify({ url: server.url, ca: tls.cert.toString(), apiKey: accountKey('bun'), id: sandbox.id, trusted }) },
    });
    let output = '';
    child.stdout.setEncoding('utf8').on('data', chunk => { output += chunk; });
    const [status] = await once(child, 'close');
    assert.equal(status, 0);
    return JSON.parse(output);
  };
  assert.deepEqual(await run(true), {
    read: { id: sandbox.id },
    patch: { expires: '2026-12-03T19:00:00Z' },
    redirect: { code: 'unexpected_response' },
    refused: { code: 'transport_error', transport: 'connection' },
    customCa: ['TypeError', 'TypeError'],
    closed: { answered: true, next: 'transport_error' },
    bodyReadBeforeClose: true,
  });
  assert.deepEqual(await run(false), { untrusted: { code: 'transport_error', transport: 'tls' } });
  assert.equal(reads, 1, 'The untrusted client must not reach the server');
});
