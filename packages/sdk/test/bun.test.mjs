import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { once } from 'node:events';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { accountKey, fixture, json, jsonBody, listen, tlsFixture } from './helpers.mjs';

const bun = process.env.PP_TEST_BUN ?? 'bun';
const missing = spawnSync(bun, ['--version']).status !== 0;

test('the hosted client sends requests and verifies TLS under Bun', { skip: missing && !process.env.PP_TEST_BUN && 'Bun is not installed' }, async t => {
  const tls = await tlsFixture(t);
  const { sandbox } = fixture;
  let reads = 0;
  const server = await listen(t, async (request, response) => {
    if (request.url.endsWith('/00000000-0000-4000-8000-000000000000')) return response.writeHead(307, { Location: '/v1/elsewhere' }).end();
    if (request.url === '/warm') return response.end('ok');
    assert.equal(request.url, `/v1/sandboxes/${sandbox.id}`);
    assert.equal(request.headers.authorization, `Bearer ${accountKey('bun')}`);
    if (request.method === 'PATCH') {
      assert.equal(request.headers['if-match'], '"7"');
      return json(response, 200, { ...sandbox, ...await jsonBody(request) }, { ETag: '"8"' });
    }
    reads++;
    json(response, 200, sandbox, { ETag: '"7"' });
  }, tls);
  const child = spawn(bun, [fileURLToPath(new URL('./bun-client.mjs', import.meta.url))], {
    stdio: ['ignore', 'pipe', 'inherit'],
    env: { ...process.env, NODE_TLS_REJECT_UNAUTHORIZED: '0',
      PP_BUN_FIXTURE: JSON.stringify({ url: server.url, ca: tls.cert.toString(), apiKey: accountKey('bun'), id: sandbox.id }) },
  });
  let output = '';
  child.stdout.setEncoding('utf8').on('data', chunk => { output += chunk; });
  const [status] = await once(child, 'close');
  assert.equal(status, 0);
  assert.deepEqual(JSON.parse(output), {
    read: { id: sandbox.id },
    patch: { expires: '2026-12-03T19:00:00Z' },
    untrusted: { code: 'transport_error', transport: 'tls' },
    redirect: { code: 'unexpected_response' },
  });
  assert.equal(reads, 1, 'The untrusted client must not reach the server');
});
