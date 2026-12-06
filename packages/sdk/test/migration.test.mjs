import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { delimiter, join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { PaperplanesClient } from '@paperplanes/sdk';
import { accountKey, bytes, credential, json, jsonBody, keyPair, listen, proof, tlsFixture } from './helpers.mjs';
import { startRuntime } from './runtime-harness.mjs';

const contractFile = new URL('../../../contracts/sdk-migration/v1/compatibility.json', import.meta.url);
const contract = JSON.parse(await readFile(contractFile, 'utf8'));
const smoke = contract.smoke;
const live = process.env.PP_SDK_LIVE === '1';
const budget = () => ({ deadline_ms: Date.now() + 25_000, remaining_ms: 25_000 });
const workKey = accountKey('compatibility-work');
const deleteKey = accountKey('compatibility-delete');

async function mockRuntime(t) {
  const tls = await tlsFixture(t);
  const signer = keyPair();
  const signerId = 'fixture-bootstrap';
  const issuer = 'https://fixture.example.invalid';
  const enrollment = { account_id: 'migration-fixture', host_id: 'test-host' };
  const seen = new Set();
  const targets = new Map();
  const grants = new Map();
  const data = await listen(t, async (req, res) => {
    const url = new URL(req.url, data.url);
    const [id, action] = url.pathname.split('/').slice(4);
    const entry = targets.get(id);
    if (!entry) return json(res, 404, { code: 'not_found' });
    const { grant, file, token } = grants.get(id);
    if (action === 'session-challenges') {
      assert.deepEqual(await jsonBody(req), { grant_id: grant });
      const nonce = 'migration-nonce';
      return json(res, 200, { nonce, expires_at: new Date(Date.now() + 30_000).toISOString() }, { 'DPoP-Nonce': nonce });
    }
    if (action === 'sessions') {
      assert.equal(req.headers.authorization, undefined);
      assert.equal(proof(req, data.url + url.pathname, seen, undefined, 'migration-nonce'), entry.jkt);
      return json(res, 200, issue(entry));
    }
    assert.equal(req.headers.authorization, `DPoP ${token}`);
    assert.equal(proof(req, data.url + url.pathname, seen, token), entry.jkt);
    if (action === 'exec') {
      assert.deepEqual(await jsonBody(req), { argv: smoke.argv, timeout_ms: smoke.command_timeout_ms });
      return json(res, 200, { exit_code: smoke.exit_code, stdout: smoke.stdout, stderr: smoke.stderr });
    }
    assert.equal(action, 'files');
    assert.equal(url.searchParams.get('path'), smoke.guest_path);
    if (req.method === 'PUT') {
      grants.get(id).file = await bytes(req);
      return res.writeHead(204).end();
    }
    assert.equal(req.method, 'GET');
    return res.writeHead(200).end(file);
  }, tls);

  function issue(entry) {
    const id = entry.target.sandbox_id;
    const grant = grants.get(id);
    const value = credential(signer.privateKey, { typ: 'pp-bootstrap+jwt', alg: 'ES256', kid: signerId }, {
      sub: id, grant_id: grant.grant, cnf: { jkt: entry.jkt },
    }, 45);
    grant.token = value.access_token;
    return value;
  }

  async function runtime(path, method, token, body) {
    if (method === 'POST' && path === 'sandboxes') {
      const id = randomUUID();
      const ready = Date.now();
      const sandbox = {
        target: { ...enrollment, sandbox_id: id, generation: 1 }, revision: 1,
        profile_id: body.profile_id, state: 'running', data_origin: data.url, metadata: body.metadata,
        observed_at: new Date(ready).toISOString(),
        lease: { ready_at: new Date(ready).toISOString(), expires_at: new Date(ready + body.timeout_seconds * 1000).toISOString() },
        jkt: body.binding.client_key_thumbprint,
      };
      targets.set(id, sandbox);
      grants.set(id, { grant: body.binding.grant_id });
      return { state: 'ready', sandbox };
    }
    const id = body.target.sandbox_id;
    const sandbox = targets.get(id);
    if (path === 'sandboxes/get') return sandbox ?? null;
    assert(sandbox);
    if (method === 'PATCH') {
      assert.equal(body.expected_revision, sandbox.revision);
      sandbox.revision += 1;
      sandbox.lease.expires_at = body.expires_at;
      return { state: 'applied', sandbox };
    }
    assert.equal(path, 'sandboxes/delete');
    targets.delete(id);
    grants.delete(id);
    return { state: 'absent' };
  }
  return { runtime, data, enrollment, issuer, signer, signerId, tls, issue };
}

async function controlFixture(t, target) {
  const { runtime, data, enrollment, issuer, signer, signerId } = target;
  const attempts = new Map();
  const operations = new Map();
  const resources = new Map();
  const proofIds = new Set();
  const publicSandbox = s => ({
    id: s.target.sandbox_id, state: s.state, profile_id: s.profile_id, workload_id: null, region: 'us-east-2',
    metadata: s.metadata, created_at: s.lease.ready_at, observed_at: s.observed_at,
    stale: false, expires_at: s.lease.expires_at, data_origin: s.data_origin,
  });
  const control = await listen(t, async (req, res) => {
    if (req.url.startsWith('/v1/operations/')) {
      const id = req.url.split('/').at(-1);
      const operation = operations.get(id);
      assert(operation);
      const { resource_id, key } = operation;
      assert.equal(req.headers.authorization, `Bearer ${key}`);
      return json(res, 200, { id, state: 'succeeded', resource_id });
    }
    assert.equal(req.headers.authorization, `Bearer ${req.method === 'DELETE' ? deleteKey : workKey}`);
    if (req.method === 'POST' && req.url === '/v1/sandboxes') {
      const input = await jsonBody(req);
      const jkt = proof(req, control.url + req.url, proofIds);
      assert.equal(input.access.key_thumbprint, jkt);
      assert.equal(input.profile_id, smoke.profile_id);
      assert.equal(input.timeout_seconds, smoke.create_timeout_seconds);
      assert.deepEqual(input.access.operations, smoke.data_operations);
      const key = req.headers['idempotency-key'];
      const created = attempts.get(key);
      if (created) {
        assert.deepEqual(input, created.input);
        const { sandbox, grant } = created;
        const id = sandbox.target.sandbox_id;
        const token = target.issue?.(sandbox) ?? credential(signer.privateKey, { typ: 'pp-bootstrap+jwt', alg: 'ES256', kid: signerId }, {
          iss: issuer, aud: 'paperplanes.runtime.data.v1', ...enrollment, sub: id, generation: sandbox.target.generation,
          grant_id: grant, operations: input.access.operations, cnf: { jkt },
        }, 45);
        return json(res, 201, { ...publicSandbox(sandbox), data: { ...token, origin: data.url } }, {
          ETag: `"${sandbox.revision}"`, Location: `/v1/sandboxes/${id}`,
        });
      }
      const id = `op_${randomUUID()}`;
      const grant = randomUUID();
      const response = await runtime('sandboxes', 'POST', 'lifecycle', {
        attempt: { ...enrollment, operation_id: id, attempt_key: key }, budget: budget(),
        profile_id: input.profile_id, profile_revision: 'rev-1', metadata: input.metadata, timeout_seconds: input.timeout_seconds,
        binding: { grant_id: grant, originating_key_id: 'work-key', operations: input.access.operations, client_key_thumbprint: jkt },
      });
      assert.equal(response.state, 'ready', JSON.stringify(response));
      const { sandbox } = response;
      attempts.set(key, { sandbox, grant, input });
      resources.set(sandbox.target.sandbox_id, sandbox.target);
      operations.set(id, { resource_id: sandbox.target.sandbox_id, key: workKey });
      return json(res, 202, { id, state: 'pending' }, { Location: `/v1/operations/${id}`, 'Retry-After': '0' });
    }
    const id = req.url.split('/').at(-1);
    const sandboxTarget = resources.get(id);
    if (!sandboxTarget) throw new Error('Unexpected sandbox target');
    if (req.method === 'PATCH') {
      const { expires_at } = await jsonBody(req);
      const expected_revision = Number(req.headers['if-match'].replaceAll('"', ''));
      const result = await runtime('sandboxes', 'PATCH', 'lifecycle', {
        target: sandboxTarget, budget: budget(), expires_at, expected_revision, mutation_id: randomUUID(),
      });
      assert.equal(result.state, 'applied', JSON.stringify(result));
      assert(result.sandbox.revision > expected_revision);
      const op = `op_${randomUUID()}`;
      operations.set(op, { resource_id: id, key: workKey });
      return json(res, 202, { id: op, state: 'pending' }, { Location: `/v1/operations/${op}`, 'Retry-After': '0' });
    }
    if (req.method === 'DELETE') {
      const op = `op_${randomUUID()}`;
      const result = await runtime('sandboxes/delete', 'POST', 'customer-delete', {
        target: sandboxTarget, budget: budget(), operation_id: op, originating_key_id: 'delete-key',
      });
      assert.equal(result.state, 'absent', JSON.stringify(result));
      operations.set(op, { resource_id: id, key: deleteKey });
      return json(res, 202, { id: op, state: 'pending' }, { Location: `/v1/operations/${op}`, 'Retry-After': '0' });
    }
    assert.equal(req.method, 'GET');
    const sandbox = await runtime('sandboxes/get', 'POST', 'lifecycle', { target: sandboxTarget });
    if (!sandbox) return json(res, 404, { error: { code: 'not_found' } });
    return json(res, 200, publicSandbox(sandbox), { ETag: `"${sandbox.revision}"` });
  });
  return control.url + '/v1';
}

test('v1 migration fixtures cover E2B and Daytona in both SDKs', { timeout: 150_000 }, async t => {
  assert.equal(contract.schema_version, 1);
  assert.equal(contract.default_status, 'report-only');
  const names = contract.mappings.map(m => `${m.provider}/${m.language}`).sort();
  assert.deepEqual(names, ['daytona/python', 'daytona/typescript', 'e2b/python', 'e2b/typescript']);
  for (const { provider, language, operations } of contract.mappings) {
    assert.deepEqual(Object.keys(operations).sort(), Object.keys(contract.operations).sort());
    for (const name of smoke.unsupported_operations) assert.equal(operations[name].status, 'report-only');
    assert.equal(operations.lease.status, provider === 'daytona' ? 'report-only' : 'conditional');
    for (const [name, mapping] of Object.entries(operations)) {
      assert(mapping.symbol);
      if (mapping.status === 'conditional') assert(contract.operations[name].target[language]);
      else assert(mapping.reason);
    }
  }

  if (live) assert(process.env.PP_SDK_RUNTIME, 'Set PP_SDK_RUNTIME to an installed real runtime');
  const target = live ? await startRuntime(t, { binary: process.env.PP_SDK_RUNTIME, fake: false }) : await mockRuntime(t);
  const baseUrl = await controlFixture(t, target);
  const clients = { baseUrl, allowInsecureLoopback: true, timeoutMs: 30_000 };
  const client = new PaperplanesClient({ ...clients, apiKey: workKey, runtimeOrigins: { [target.data.url]: { ca: target.tls.cert } } });
  const cleanup = new PaperplanesClient({ ...clients, apiKey: deleteKey });
  t.after(() => Promise.all([client.close(), cleanup.close()]));

  for (const { provider, operations, example } of contract.mappings.filter(m => m.language === 'typescript')) {
    const timeout_seconds = operations.create.unit === 'milliseconds' ? example.create_lease / 1000
      : example.create_lease ?? smoke.create_timeout_seconds;
    const timeout_ms = operations.exec.unit === 'seconds' ? example.command_timeout * 1000 : example.command_timeout;
    const { sandbox, runtime, etag } = await client.createSandbox({
      profile_id: smoke.profile_id, timeout_seconds,
      metadata: { migration: `${provider}-typescript` }, access: { operations: smoke.data_operations },
    });
    try {
      assert(runtime);
      await runtime.renew();
      const result = await runtime.exec({ argv: smoke.argv, timeout_ms });
      assert.deepEqual([result.exit_code, result.stdout, result.stderr], [smoke.exit_code, smoke.stdout, smoke.stderr]);
      const contents = Buffer.from(smoke.bytes_hex, 'hex');
      await runtime.uploadFile(smoke.guest_path, contents);
      assert.deepEqual(await runtime.downloadFile(smoke.guest_path), contents);
      if (operations.lease.status === 'conditional') {
        const expires_at = new Date(Date.parse(sandbox.expires_at) + smoke.lease_extension_seconds * 1000).toISOString();
        await client.patchSandbox(sandbox.id, { expires_at }, { etag });
        assert.equal(Date.parse((await client.getSandbox(sandbox.id)).sandbox.expires_at), Date.parse(expires_at));
      }
    } finally {
      await cleanup.deleteSandbox(sandbox.id);
      await assert.rejects(client.getSandbox(sandbox.id), { code: 'not_found' });
    }
    t.diagnostic(`${provider}/typescript passed (${live ? 'Firecracker' : 'contract fixture'})`);
  }

  const dir = await mkdtemp(join(tmpdir(), 'paperplanes-migration-tls-'));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const cert = join(dir, 'runtime.pem');
  await writeFile(cert, target.tls.cert);
  const pythonDir = new URL('../../sdk-python/', import.meta.url);
  const { stdout } = await promisify(execFile)(process.env.PP_SDK_PYTHON ?? 'python3', [
    '-B', fileURLToPath(new URL('tests/migration_smoke.py', pythonDir)), fileURLToPath(contractFile),
  ], { timeout: 75_000, env: {
    ...process.env, PYTHONPATH: [fileURLToPath(new URL('src/', pythonDir)), process.env.PYTHONPATH].filter(Boolean).join(delimiter),
    PP_TEST_CONTROL: baseUrl, PP_TEST_DATA: target.data.url, PP_TEST_CA: cert,
    PP_TEST_WORK_KEY: workKey, PP_TEST_DELETE_KEY: deleteKey,
  } });
  for (const line of stdout.trim().split('\n')) t.diagnostic(`${line} (${live ? 'Firecracker' : 'contract fixture'})`);
});
