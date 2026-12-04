import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { request } from 'node:http';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { DpopKey, PaperplanesClient } from '@paperplanes/sdk';
import { accountKey, credential, json, jsonBody, jwt, keyPair, listen, proof, tlsFixture } from './helpers.mjs';

const binary = process.env.PP_SDK_RUNTIME;
assert(binary, 'Set PP_SDK_RUNTIME to the local paperplanes executable');

async function reservePorts() {
  const servers = [createServer(), createServer(), createServer()];
  await Promise.all(servers.map(server => once(server.listen(0, '127.0.0.1'), 'listening')));
  const ports = servers.map(server => server.address().port);
  await Promise.all(servers.map(server => new Promise(resolve => server.close(resolve))));
  return ports;
}

test('hosted SDK uses the real runtime verifier and renews with the control server offline', { timeout: 45_000 }, async t => {
  const dir = await mkdtemp(join(tmpdir(), 'paperplanes-sdk-runtime-'));
  const tls = await tlsFixture(t);
  const root = keyPair();
  const signer = keyPair();
  const localSigner = keyPair();
  const [standalonePort, managementPort, dataPort] = await reservePorts();
  const data = await listen(t, (req, res) => new Promise((resolve, reject) => {
    assert(!req.headers.authorization?.startsWith('Bearer '), 'account key reached the runtime');
    const upstream = request({
      hostname: '127.0.0.1', port: dataPort, method: req.method, path: req.url, headers: req.headers,
    }, reply => {
      res.writeHead(reply.statusCode, reply.headers);
      reply.pipe(res);
      reply.once('end', resolve);
      reply.once('error', reject);
    });
    upstream.once('error', reject);
    req.pipe(upstream);
  }), tls);

  const enrollment = { account_id: 'sdk-test', host_id: 'local-host' };
  const rootId = 'test-trust-root';
  const signerId = 'test-bootstrap-signer';
  const issuer = 'https://sdk-control.example.invalid';
  const credentials = ['standalone', 'lifecycle', 'customer-delete', 'trust-admin', 'local-operator'];
  for (const token of credentials) {
    const hash = createHash('sha256').update(token).digest('hex');
    await writeFile(join(dir, token + '.json'), JSON.stringify([{ scope: 'admin', sha256: hash }]));
  }
  await writeFile(join(dir, 'session.pkcs8'), localSigner.privateKey.export({ format: 'der', type: 'pkcs8' }));
  const config = join(dir, 'hosted.json');
  await writeFile(config, JSON.stringify({
    management_bind: `127.0.0.1:${managementPort}`,
    data_bind: `127.0.0.1:${dataPort}`,
    enrollment: {
      ...enrollment, data_origin: data.url, trust_root_id: rootId,
      profiles: { agent: { revision: 'rev-1', lease: { default_seconds: 60, maximum_seconds: 300 } } },
    },
    bootstrap_issuer: issuer,
    root_public_jwk: root.publicKey.export({ format: 'jwk' }),
    session_issuer: data.url,
    session_kid: 'test-local-signer',
    session_key_file: 'session.pkcs8',
    lifecycle_token_file: 'lifecycle.json',
    customer_delete_token_file: 'customer-delete.json',
    trust_admin_token_file: 'trust-admin.json',
    local_operator_token_file: 'local-operator.json',
  }));
  const child = spawn(binary, [
    'server', '--fake', '--bind', `127.0.0.1:${standalonePort}`, '--database', join(dir, 'runtime.sqlite3'),
    '--token-file', join(dir, 'standalone.json'), '--hosted-config', config,
  ], { stdio: ['ignore', 'pipe', 'pipe'] });
  let logs = '';
  child.stdout.on('data', chunk => { logs += chunk; });
  child.stderr.on('data', chunk => { logs += chunk; });
  const stopped = once(child, 'close');
  // Stop the child before removing its SQLite files.
  t.after(async () => {
    child.kill();
    await stopped;
    await rm(dir, { recursive: true, force: true });
  });
  const health = `http://127.0.0.1:${standalonePort}/healthz`;
  let ready = false;
  for (let i = 0; i < 100 && child.exitCode === null; ++i) {
    try {
      const response = await fetch(health, { signal: AbortSignal.timeout(200) });
      await response.body?.cancel();
      if (response.ok) { ready = true; break; }
    } catch {
      // The listener may not have bound yet.
    }
    await delay(50);
  }
  assert(ready, logs);
  const runtime = async (path, method, token, body) => {
    const response = await fetch(`http://127.0.0.1:${managementPort}/hosted/v1/${path}`, {
      method, body: JSON.stringify(body), signal: AbortSignal.timeout(5000),
      headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${token}` },
    });
    assert.equal(response.status, 200, await (response.ok ? '' : response.text()));
    return response.json();
  };
  const signedSet = jwt(root.privateKey, { typ: 'pp-signers+jwt', alg: 'ES256', kid: rootId }, {
    account_id: enrollment.account_id, root_id: rootId, version: 1,
    signers: [{ kid: signerId, public_jwk: signer.publicKey.export({ format: 'jwk' }) }],
  });
  assert.equal((await runtime('signer-set', 'PUT', 'trust-admin', { ...enrollment, signed_set: signedSet })).version, 1);

  const seen = new Set();
  const operationId = 'op_10000000-0000-4000-8000-000000000004';
  const attempt = { ...enrollment, operation_id: operationId, attempt_key: 'runtime-attempt' };
  const grantId = 'runtime-grant';
  const operations = ['exec', 'files:read', 'files:write'];
  const budget = () => ({ deadline_ms: Date.now() + 20_000, remaining_ms: 20_000 });
  let created;
  let originalBody;
  const control = await listen(t, async (req, res) => {
    assert.equal(req.headers.authorization, `Bearer ${accountKey('test-account-key')}`);
    if (req.method === 'GET') {
      assert.equal(req.url, `/v1/operations/${operationId}`);
      const outcome = await runtime('create-status', 'POST', 'lifecycle', { attempt });
      assert.equal(outcome.state, 'ready');
      return json(res, 200, { id: operationId, state: 'succeeded', resource_id: outcome.sandbox.target.sandbox_id });
    }
    assert.equal(req.url, '/v1/sandboxes');
    assert.equal(req.headers['idempotency-key'], 'logical-create');
    const body = await jsonBody(req);
    const jkt = proof(req, control.url + req.url, seen);
    assert.equal(jkt, body.access.key_thumbprint);
    if (!created) {
      originalBody = body;
      const outcome = await runtime('sandboxes', 'POST', 'lifecycle', {
        attempt, budget: budget(), profile_id: body.profile_id, profile_revision: 'rev-1', metadata: {},
        binding: {
          grant_id: grantId, originating_key_id: 'account-key-id', operations: body.access.operations,
          client_key_thumbprint: jkt,
        },
      });
      assert.equal(outcome.state, 'ready', JSON.stringify(outcome));
      created = outcome.sandbox;
      return json(res, 202, { id: operationId, state: 'pending' }, { Location: `/v1/operations/${operationId}`, 'Retry-After': '1' });
    }
    assert.deepEqual(body, originalBody);
    const { sandbox_id: id, generation } = created.target;
    const bootstrap = credential(signer.privateKey, { typ: 'pp-bootstrap+jwt', alg: 'ES256', kid: signerId }, {
      iss: issuer, aud: 'paperplanes.runtime.data.v1', ...enrollment, sub: id, generation,
      grant_id: grantId, operations, cnf: { jkt },
    }, 45);
    return json(res, 201, {
      id, state: created.state, profile_id: created.profile_id, workload_id: null, region: 'us-east-2',
      metadata: created.metadata, created_at: created.lease.ready_at, observed_at: created.observed_at,
      stale: false, expires_at: created.lease.expires_at, data_origin: data.url,
      data: { ...bootstrap, origin: data.url },
    }, { ETag: '"1"', 'Cache-Control': 'no-store', Location: `/v1/sandboxes/${id}` });
  });
  const options = {
    allowInsecureLoopback: true, baseUrl: control.url + '/v1', apiKey: accountKey('test-account-key'), runtimeOrigins: { [data.url]: { ca: tls.cert } },
  };
  const client = new PaperplanesClient(options);
  t.after(() => client.close());
  const handle = await client.createSandbox({
    profile_id: 'agent', access: { operations },
  }, { idempotencyKey: 'logical-create', key: await DpopKey.generate({ extractable: true }) });
  assert.equal(handle.sandbox.id, created.target.sandbox_id);
  // The fake VMM has no guest. A 503 from dispatch proves a real request passed
  // the runtime's bootstrap, DPoP, resource and scope checks.
  await assert.rejects(handle.runtime.exec({ argv: ['/bin/true'] }), { code: 'result_unavailable' });

  const binding = handle.runtime.getBinding();
  const exported = await binding.key.exportPkcs8();
  await control.close();
  const reopenedClient = new PaperplanesClient(options);
  t.after(() => reopenedClient.close());
  const reopened = reopenedClient.openRuntime({ ...binding, key: await DpopKey.fromPkcs8(exported) });
  await reopened.renew();
  await assert.rejects(reopened.exec({ argv: ['/bin/true'] }), { code: 'result_unavailable' });
  await assert.rejects(reopened.uploadFile('/tmp/file &?.txt', new Uint8Array([0, 255])), { code: 'result_unavailable' });
  await assert.rejects(reopened.downloadFile('/tmp/file &?.txt'), { code: 'result_unavailable' });
  const wrongClient = new PaperplanesClient(options);
  t.after(() => wrongClient.close());
  const wrongKey = wrongClient.openRuntime({ ...binding, key: await DpopKey.generate() });
  await assert.rejects(wrongKey.renew(), { code: 'invalid_dpop_proof' });
});
