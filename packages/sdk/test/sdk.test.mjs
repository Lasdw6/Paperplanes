import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import test from 'node:test';
import { inspect } from 'node:util';
import Ajv from 'ajv/dist/2020.js';
import addFormats from 'ajv-formats';
import { CreateHandle, CreateRecoveryError, DpopKey, PaperplanesClient, PaperplanesError } from '@paperplanes/sdk';
import { paperplanes } from '@paperplanes/sdk/computesdk';
import { CONTROL_ERROR_CODES, DATA_ERROR_CODES } from '../dist/errors.js';
import { bytes, credential, fixture, json, jsonBody, keyPair, listen, proof, tlsFixture } from './helpers.mjs';

const spec = JSON.parse(await readFile(new URL('./fixtures/openapi.json', import.meta.url), 'utf8'));
const runtimeSchema = JSON.parse(await readFile(new URL('../../../contracts/runtime-api/hosted-v1/schema.json', import.meta.url), 'utf8'));
const runtimeFixture = JSON.parse(await readFile(new URL('../../../contracts/runtime-api/hosted-v1/conformance.json', import.meta.url), 'utf8'));
const schemaId = 'https://example.invalid/paperplanes/v1/openapi.json';
const ajv = addFormats(new Ajv({ strict: false }));
ajv.addSchema({ $id: schemaId, components: spec.components });
function checkSchema(schema, value) {
  const validate = ajv.compile({ $ref: schemaId + '#/components/schemas/' + schema });
  assert(validate(value), ajv.errorsText(validate.errors));
}
const { sandbox, pending, reconciling, complete } = fixture;
const { id } = sandbox;

test('public error codes match the OpenAPI and runtime schemas', () => {
  const codes = spec.components.schemas.ErrorDetail.oneOf.flatMap(item => item.properties.code.enum);
  assert.deepEqual([...CONTROL_ERROR_CODES].sort(), codes.sort());
  const runtimeCodes = runtimeSchema.$defs.DataError.properties.code.enum;
  assert.deepEqual([...DATA_ERROR_CODES].sort(), runtimeCodes.sort());
  checkSchema('Sandbox', sandbox);
  checkSchema('Operation', pending);
  checkSchema('Operation', reconciling);
  checkSchema('Operation', complete);
  checkSchema('Error', fixture.revisionMismatch);
  checkSchema('Error', fixture.quotaExceeded);
});

test('create retains its body and key after a lost reply and polls before replaying', async t => {
  const seen = new Set();
  const create = [];
  let polls = 0;
  const signer = keyPair();
  const control = await listen(t, async (req, res) => {
    assert.equal(req.headers.authorization, 'Bearer customer-key');
    if (req.method === 'GET') {
      assert.equal(req.url, '/v1/operations/op-create');
      assert.equal(req.headers.dpop, undefined);
      const operation = ++polls === 1 ? reconciling : complete;
      checkSchema('Operation', operation);
      return json(res, 200, operation, { 'Retry-After': '1' });
    }
    const body = await jsonBody(req);
    checkSchema('CreateSandbox', body);
    const { key_thumbprint } = body.access;
    const retryWithNonce = create.length === 2;
    assert.equal(proof(req, control.url + '/v1/sandboxes', seen, undefined, retryWithNonce ? 'control-nonce' : undefined), key_thumbprint);
    create.push({ body, idempotency: req.headers['idempotency-key'] });
    if (create.length === 1) return req.socket.destroy();
    if (create.length === 2) {
      return json(res, 401, { error: { code: 'use_dpop_nonce', message: 'Sign the nonce', request_id: 'req-1' } }, {
        'DPoP-Nonce': 'control-nonce',
      });
    }
    if (create.length === 3) {
      return json(res, 202, pending, { Location: '/v1/operations/op-create', 'Retry-After': '1' });
    }
    const data = {
      origin: sandbox.data_origin,
      ...credential(signer.privateKey, { typ: 'pp-bootstrap+jwt', alg: 'ES256', kid: 'fixture' }, {
        sub: id, cnf: { jkt: key_thumbprint }, grant_id: 'grant-1',
      }),
    };
    checkSchema('CreatedSandbox', { ...sandbox, data });
    return json(res, 201, { ...sandbox, data }, { ETag: '"1"', Location: `/v1/sandboxes/${id}`, 'Cache-Control': 'no-store' });
  });
  const client = new PaperplanesClient({
    allowInsecureLoopback: true, baseUrl: control.url + '/v1', apiKey: 'customer-key', runtimeOrigins: { [sandbox.data_origin]: {} },
  });
  t.after(() => client.close());
  const result = await client.createSandbox({ profile_id: 'agent', access: { operations: ['exec'] } });
  assert.deepEqual(result.sandbox, sandbox);
  assert.equal(result.etag, '"1"');
  assert.equal(result.runtime?.id, id);
  assert.equal(create.length, 4);
  assert(create.every(item => JSON.stringify(item) === JSON.stringify(create[0])));
  assert.match(create[0].idempotency, /^[0-9a-f-]{36}$/);
  assert.equal(seen.size, 4);
  assert.equal(polls, 2);
});

test('inventory, strong revisions, typed failures and customer-scoped delete', async t => {
  const updated = { ...sandbox, expires_at: '2026-12-03T19:00:00Z' };
  let deleted = false;
  const control = await listen(t, async (req, res) => {
    const url = new URL(req.url, control.url);
    if (req.method === 'DELETE') {
      assert.equal(req.headers.authorization, 'Bearer delete-key');
      assert.equal(url.pathname, `/v1/sandboxes/${id}`);
      deleted = true;
      return json(res, 202, { id: 'op-delete', state: 'reconciling' }, {
        Location: '/v1/operations/op-delete', 'Retry-After': '1',
      });
    }
    assert.equal(req.headers.authorization, req.url === '/v1/operations/op-delete' ? 'Bearer delete-key' : 'Bearer reader');
    if (url.pathname === '/v1/operations/op-delete') {
      assert(deleted);
      return json(res, 200, { id: 'op-delete', state: 'succeeded', resource_id: id });
    }
    if (url.pathname === '/v1/sandboxes') {
      const query = Object.fromEntries(url.searchParams);
      assert.deepEqual(query, { region: 'us-east-2', state: 'running', limit: '1', cursor: 'a+/#' });
      const page = { items: [sandbox], next_cursor: null };
      checkSchema('SandboxPage', page);
      return json(res, 200, page);
    }
    assert.equal(url.pathname, `/v1/sandboxes/${id}`);
    if (req.method === 'GET') return json(res, 200, sandbox, { ETag: '"1"' });
    const patch = await jsonBody(req);
    checkSchema('SandboxPatch', patch);
    assert.deepEqual(patch, { expires_at: updated.expires_at });
    if (req.headers['if-match'] === '"2"') return json(res, 412, fixture.revisionMismatch);
    assert.equal(req.headers['if-match'], '"1"');
    return json(res, 200, updated, { ETag: '"2"' });
  });
  const baseUrl = control.url + '/v1';
  const client = new PaperplanesClient({ baseUrl, allowInsecureLoopback: true, apiKey: 'reader' });
  const deleteClient = new PaperplanesClient({ baseUrl, allowInsecureLoopback: true, apiKey: 'delete-key' });
  t.after(() => Promise.all([client.close(), deleteClient.close()]));
  const got = await client.getSandbox(id);
  assert.deepEqual(got, { sandbox, etag: '"1"' });
  assert.deepEqual(await client.listSandboxes({ region: 'us-east-2', state: 'running', limit: 1, cursor: 'a+/#' }), {
    items: [sandbox], next_cursor: null,
  });
  assert.deepEqual(await client.patchSandbox(id, { expires_at: updated.expires_at }, got), {
    state: 'applied', sandbox: updated, etag: '"2"',
  });
  await assert.rejects(client.patchSandbox(id, { expires_at: updated.expires_at }, { etag: '"2"' }), error =>
    error instanceof PaperplanesError && error.code === 'revision_mismatch' &&
    error.options.status === 412 && error.options.requestId === 'req-patch');
  await deleteClient.deleteSandbox(id);
});

test('terminal operation failures preserve structured codes and foreign polls stay blocked', async t => {
  const control = await listen(t, async (req, res) => {
    if (req.url === '/v1/operations/op-create') {
      const failed = { id: 'op-create', state: 'failed', error: fixture.quotaExceeded.error };
      checkSchema('Operation', failed);
      return json(res, 200, failed);
    }
    const { profile_id } = await jsonBody(req);
    return json(res, 202, pending, {
      Location: profile_id === 'invalid-location' ? 'https://example.invalid/v1/operations/op-create' : '/v1/operations/op-create',
      'Retry-After': '1',
    });
  });
  const client = new PaperplanesClient({ allowInsecureLoopback: true, baseUrl: control.url + '/v1', apiKey: 'reader' });
  t.after(() => client.close());
  await assert.rejects(client.createSandbox({ profile_id: 'invalid-location' }), { code: 'unexpected_response' });
  await assert.rejects(client.createSandbox({ profile_id: 'agent' }), error =>
    error.code === 'account_quota_exceeded' && error.options.operationId === 'op-create' &&
    error.options.details.quota === 'active_slots');
});

test('ComputeSDK maps lifecycle and guest operations, with local renewal and no preview', async t => {
  const tls = await tlsFixture(t);
  const seen = new Set();
  const signer = keyPair();
  const files = new Map();
  let thumbprint;
  let token;
  let challengeCount = 0;
  let fileReads = 0;
  const nonce = 'local-challenge-fixture';
  const prefix = `/data/v1/sandboxes/${id}`;
  const raw = Buffer.from([0, 16, 255]);
  const grantId = 'grant-1';
  const signed = (jkt, kind, ttl) => credential(signer.privateKey, { typ: kind, alg: 'ES256', kid: 'fixture' }, {
    sub: id, cnf: { jkt }, grant_id: grantId,
  }, ttl);
  const data = await listen(t, async (req, res) => {
    const url = new URL(req.url, data.url);
    const htu = url.origin + url.pathname;
    if (url.pathname === prefix + '/session-challenges') {
      assert.equal(req.headers.authorization, undefined);
      assert.equal(req.headers.dpop, undefined);
      assert.deepEqual(await jsonBody(req), { grant_id: grantId });
      ++challengeCount;
      return json(res, 200, { nonce, expires_at: new Date(Date.now() + 60_000).toISOString() }, { 'DPoP-Nonce': nonce });
    }
    if (url.pathname === prefix + '/sessions') {
      assert.equal(req.headers.authorization, undefined);
      assert.equal(proof(req, htu, seen, undefined, nonce), thumbprint);
      assert.deepEqual(await jsonBody(req), { grant_id: grantId });
      const next = signed(thumbprint, 'pp-session+jwt');
      token = next.access_token;
      return json(res, 200, next);
    }
    assert.equal(req.headers.authorization, `DPoP ${token}`);
    if (url.pathname === prefix + '/exec') {
      assert.equal(proof(req, htu, seen, token), thumbprint);
      const { argv } = await jsonBody(req);
      assert.deepEqual(argv, ['/bin/sh', '-c', 'printf hello']);
      return json(res, 200, { exit_code: 0, stdout: 'hello', stderr: '' });
    }
    assert.equal(url.pathname, prefix + '/files');
    const path = url.searchParams.get('path');
    if (!['/tmp/fixture &?.txt', '/tmp/binary'].includes(path)) {
      // ComputeSDK probes for an egress configuration when attaching an instance.
      assert.equal(req.method, 'GET');
      assert.equal(proof(req, htu, seen, token), thumbprint);
      return json(res, 404, { code: 'not_found', message: 'File not found' });
    }
    if (req.method === 'PUT') {
      assert.equal(proof(req, htu, seen, token), thumbprint);
      assert.equal(req.headers['content-type'], 'application/octet-stream');
      files.set(path, await bytes(req));
      return res.writeHead(204).end();
    }
    if (++fileReads === 1) {
      assert.equal(proof(req, htu, seen, token), thumbprint);
      return json(res, 401, { code: 'use_dpop_nonce', message: 'Sign the nonce' }, { 'DPoP-Nonce': 'file-nonce' });
    }
    assert.equal(proof(req, htu, seen, token, fileReads === 2 ? 'file-nonce' : undefined), thumbprint);
    return res.writeHead(200, { 'Content-Type': 'application/octet-stream' }).end(files.get(path));
  }, tls);
  const observed = { ...sandbox, data_origin: data.url };
  let listing = 0;
  let deleted = 0;
  const control = await listen(t, async (req, res) => {
    assert.equal(req.headers.authorization, 'Bearer account-key');
    const url = new URL(req.url, control.url);
    if (req.method === 'POST') {
      const body = await jsonBody(req);
      checkSchema('CreateSandbox', body);
      assert.equal(body.profile_id, 'agent');
      assert.equal(body.timeout_seconds, 6);
      thumbprint = proof(req, url.origin + url.pathname, seen);
      assert.equal(body.access.key_thumbprint, thumbprint);
      const bootstrap = signed(thumbprint, 'pp-bootstrap+jwt', -1);
      return json(res, 201, { ...observed, data: { origin: data.url, ...bootstrap } }, { ETag: '"1"' });
    }
    if (req.method === 'DELETE') {
      ++deleted;
      return res.writeHead(204).end();
    }
    if (url.pathname === '/v1/sandboxes') {
      ++listing;
      return json(res, 200, url.searchParams.has('cursor') ? { items: [observed], next_cursor: null } : {
        items: [], next_cursor: 'page-2',
      });
    }
    return json(res, 200, observed, { ETag: '"1"' });
  });
  const client = new PaperplanesClient({
    allowInsecureLoopback: true, baseUrl: control.url + '/v1', apiKey: 'account-key', runtimeOrigins: { [data.url]: { ca: tls.cert } },
  });
  t.after(() => client.close());
  const compute = paperplanes({ client, profileId: 'agent', profiles: { 'e2b-template': 'agent' } });
  await assert.rejects(compute.instances.create({ image: 'e2b-template' }), /Map the requested ComputeSDK image/);
  const created = await compute.instances.create({ templateId: 'e2b-template', timeout: 5500 });
  assert.equal((await compute.instances.list())[0].instanceId, id);
  assert.equal(listing, 2);
  assert.equal((await compute.instances.getById(id)).instanceId, id);
  assert.equal((await created.getInfo()).status, 'running');
  await assert.rejects(created.getUrl({ port: 8080 }), /does not support port URLs/);
  await created.filesystem.writeFile('/tmp/fixture &?.txt', 'contents');
  assert.equal(await created.filesystem.readFile('/tmp/fixture &?.txt'), 'contents');
  const binding = client.runtimeFor(id).getBinding();
  const reopened = client.openRuntime({ ...binding, key: binding.key });
  await Promise.all([reopened.uploadFile('/tmp/binary', raw), created.runCommand('printf hello').then(result => assert.equal(result.stdout, 'hello'))]);
  assert.deepEqual(await reopened.downloadFile('/tmp/binary'), raw);
  assert.equal(challengeCount, 2);
  // The checked-in runtime fixture and the SDK use the same three data operation names.
  const grant = runtimeFixture.samples.find(sample => sample.schema === 'ContinuationGrant').value;
  assert(grant.operations.every(operation => ['exec', 'files:read', 'files:write'].includes(operation)));
  await created.destroy();
  assert.equal(deleted, 1);
});

test('async lease confirmation needs update scope only', async t => {
  const control = await listen(t, async (req, res) => {
    assert.equal(req.headers.authorization, 'Bearer update-only');
    if (req.method === 'PATCH') {
      assert.equal(req.url, `/v1/sandboxes/${id}`);
      assert.equal(req.headers['if-match'], '"1"');
      const patch = await jsonBody(req);
      checkSchema('SandboxPatch', patch);
      return json(res, 202, { id: 'op-update', state: 'pending' }, { Location: '/v1/operations/op-update', 'Retry-After': '1' });
    }
    assert.equal(req.url, '/v1/operations/op-update');
    return json(res, 200, { id: 'op-update', state: 'succeeded', resource_id: id });
  });
  const client = new PaperplanesClient({ allowInsecureLoopback: true, baseUrl: control.url + '/v1', apiKey: 'update-only' });
  t.after(() => client.close());
  assert.deepEqual(await client.patchSandbox(id, { expires_at: '2026-12-03T19:00:00Z' }, { etag: '"1"' }), {
    state: 'confirmed', id,
  });
});

test('control redirects and unpinned runtime destinations are rejected', async t => {
  let forwarded = false;
  const destination = await listen(t, (_, res) => {
    forwarded = true;
    res.writeHead(204).end();
  });
  const signer = keyPair();
  const control = await listen(t, async (req, res) => {
    if (req.method === 'GET') return res.writeHead(307, { Location: destination.url }).end();
    const { access } = await jsonBody(req);
    const origin = 'https://unknown.example.invalid';
    const data = {
      origin,
      ...credential(signer.privateKey, { typ: 'pp-bootstrap+jwt', alg: 'ES256', kid: 'fixture' }, {
        sub: id, cnf: { jkt: access.key_thumbprint }, grant_id: 'grant-1',
      }),
    };
    return json(res, 201, { ...sandbox, data_origin: origin, data }, { ETag: '"1"' });
  });
  const client = new PaperplanesClient({
    allowInsecureLoopback: true, baseUrl: control.url + '/v1', apiKey: 'customer-key', runtimeOrigins: { [sandbox.data_origin]: {} },
  });
  t.after(() => client.close());
  await assert.rejects(client.getSandbox(id), { code: 'unexpected_response' });
  await assert.rejects(client.createSandbox({ profile_id: 'agent', access: { operations: ['exec'] } }), {
    code: 'unexpected_response',
    message: 'Runtime origin is outside the customer-pinned origins',
  });
  assert.equal(forwarded, false);
});

test('retains the enrolled authority for DPoP when TLS normalizes a default port', async t => {
  const pinned = sandbox.data_origin;
  const enrolled = pinned + ':443';
  const key = await DpopKey.generate();
  const client = new PaperplanesClient({ apiKey: 'fixture', runtimeOrigins: { [pinned]: {} } });
  t.after(() => client.close());
  const runtime = client.openRuntime({ id, origin: enrolled, grantId: 'grant-1', key });
  assert.equal(runtime.getBinding().origin, enrolled);
  const htu = enrolled + `/data/v1/sandboxes/${id}/files`;
  assert.equal(proof({ method: 'GET', headers: { dpop: await key.proof('GET', htu, 'fixture-token') } },
    htu, new Set(), 'fixture-token'), key.thumbprint);
});

test('a timed-out create exposes the autogenerated request and signer for an exact retry', async t => {
  const cancellation = new AbortController();
  const seen = new Set();
  const signer = keyPair();
  const attempts = [];
  const control = await listen(t, async (req, res) => {
    const body = await jsonBody(req);
    const jkt = proof(req, control.url + req.url, seen);
    assert.equal(body.access.key_thumbprint, jkt);
    attempts.push({ body, idempotencyKey: req.headers['idempotency-key'] });
    if (attempts.length === 1) {
      cancellation.abort(new DOMException('test timeout', 'TimeoutError'));
      return req.socket.destroy();
    }
    const data = {
      origin: sandbox.data_origin,
      ...credential(signer.privateKey, { typ: 'pp-bootstrap+jwt', alg: 'ES256', kid: 'fixture' }, {
        sub: id, cnf: { jkt }, grant_id: 'grant-1',
      }),
    };
    return json(res, 201, { ...sandbox, data }, { ETag: '"1"' });
  });
  const client = new PaperplanesClient({
    allowInsecureLoopback: true, baseUrl: control.url + '/v1', apiKey: 'customer-key',
    runtimeOrigins: { [sandbox.data_origin]: {} },
  });
  t.after(() => client.close());

  const input = { profile_id: 'agent', metadata: { pipeline: 'tests' }, access: { operations: ['exec'] } };
  let handle;
  await assert.rejects(client.createSandbox(input, { signal: cancellation.signal }), error => {
    assert(error instanceof CreateRecoveryError);
    assert.equal(error.options.transport, 'timeout');
    handle = error.handle;
    assert.equal(handle.operationId, undefined);
    assert.equal(handle.idempotencyKey, attempts[0].idempotencyKey);
    assert.equal(handle.key.thumbprint, attempts[0].body.access.key_thumbprint);
    assert(!inspect(error, { showHidden: true }).includes(handle.idempotencyKey));
    return true;
  });
  await assert.rejects(handle.key.exportPkcs8(), /without export enabled/);
  input.metadata.pipeline = 'changed';
  handle.request.metadata.pipeline = 'also changed';
  const result = await client.resumeCreate(handle);
  assert.equal(result.sandbox.id, id);
  assert.deepEqual(attempts, [attempts[0], attempts[0]]);
});

test('ComputeSDK resumes the original operation and create replay with the same binding', async t => {
  const seen = new Set();
  const signer = keyPair();
  const posts = [];
  let polls = 0;
  const control = await listen(t, async (req, res) => {
    if (req.method === 'GET') {
      assert.equal(req.url, '/v1/operations/op-create');
      ++polls;
      if (polls === 1) {
        return json(res, 503, { error: { code: 'service_unavailable', message: 'fixture', request_id: 'req-poll' } });
      }
      return json(res, 200, complete);
    }
    const jkt = proof(req, control.url + req.url, seen);
    const body = await jsonBody(req);
    assert.equal(jkt, body.access.key_thumbprint);
    posts.push({ body, idempotencyKey: req.headers['idempotency-key'] });
    if (posts.length === 1) return json(res, 202, pending, { Location: '/v1/operations/op-create', 'Retry-After': '1' });
    if (posts.length === 2) {
      return json(res, 503, { error: { code: 'service_unavailable', message: 'fixture', request_id: 'req-replay' } });
    }
    const data = {
      origin: sandbox.data_origin,
      ...credential(signer.privateKey, { typ: 'pp-bootstrap+jwt', alg: 'ES256', kid: 'fixture' }, {
        sub: id, cnf: { jkt }, grant_id: 'grant-1',
      }),
    };
    return json(res, 201, { ...sandbox, data }, { ETag: '"1"' });
  });
  const client = new PaperplanesClient({
    allowInsecureLoopback: true, baseUrl: control.url + '/v1', apiKey: 'customer-key',
    runtimeOrigins: { [sandbox.data_origin]: {} },
  });
  t.after(() => client.close());
  const compute = paperplanes({ client, profileId: 'agent' });
  let handle;
  const expectedFailure = error => {
    assert(error instanceof CreateRecoveryError);
    assert.equal(error.code, 'service_unavailable');
    handle = error.handle;
    assert.equal(handle.operationId, 'op-create');
    assert.equal(handle.key.thumbprint, posts[0].body.access.key_thumbprint);
    return true;
  };
  await assert.rejects(compute.instances.create(), expectedFailure);
  await assert.rejects(compute.instances.create({ paperplanesCreate: handle }), expectedFailure);
  const created = await compute.instances.create({ paperplanesCreate: handle });
  assert.equal(created.instanceId, id);
  assert.deepEqual(posts, [posts[0], posts[0], posts[0]]);
  assert.equal(polls, 3);
});

test('a prepared create can be restored with an explicitly persisted signer', async t => {
  const key = await DpopKey.generate({ extractable: true });
  const options = { apiKey: 'fixture', runtimeOrigins: { [sandbox.data_origin]: {} } };
  const client = new PaperplanesClient(options);
  t.after(() => client.close());
  const handle = await client.prepareCreate({ profile_id: 'agent', access: { operations: ['exec'] } }, { key });
  const { key: original, ...saved } = handle.snapshot();
  const pem = await original.exportPkcs8();
  const restored = new CreateHandle({ ...JSON.parse(JSON.stringify(saved)), key: await DpopKey.fromPkcs8(pem) });
  assert.equal(restored.key.thumbprint, handle.key.thumbprint);
  assert.equal(restored.idempotencyKey, handle.idempotencyKey);
  assert.deepEqual(restored.request, handle.request);
  await assert.rejects(restored.key.exportPkcs8(), /without export enabled/);
});

test('HTTP and failed-operation errors keep echoed credentials out of diagnostics', async t => {
  const secret = 'req-account-key-canary';
  const control = await listen(t, async (req, res) => {
    assert.equal(req.headers.authorization, `Bearer ${secret}`);
    const echoed = { message: secret, request_id: secret };
    if (req.url === '/v1/operations/op-create') {
      return json(res, 200, { id: 'op-create', state: 'failed', error: { code: secret, ...echoed, details: { secret } } });
    }
    if (req.method === 'GET') {
      return json(res, 503, {
        error: { code: 'no_eligible_host', ...echoed, details: { scope: 'fleet', region: secret, profile_id: secret } },
      });
    }
    await jsonBody(req);
    return json(res, 202, pending, { Location: '/v1/operations/op-create', 'Retry-After': '1' });
  });
  const client = new PaperplanesClient({
    allowInsecureLoopback: true, baseUrl: control.url + '/v1', apiKey: secret,
  });
  t.after(() => client.close());
  const safe = value => {
    assert(!inspect(value, { showHidden: true }).includes(secret));
    assert(!JSON.stringify(value).includes(secret));
  };
  await assert.rejects(client.getSandbox(id), error => {
    safe(error);
    assert.equal(error.code, 'no_eligible_host');
    assert.deepEqual(error.options.details, { scope: 'fleet' });
    assert.equal(error.options.requestId, undefined);
    return true;
  });
  const failed = await client.getOperation('op-create');
  safe(failed);
  assert.equal(failed.error.code, 'unexpected_response');
  await assert.rejects(client.createSandbox({ profile_id: 'agent' }), error => {
    safe(error);
    assert.equal(error.code, 'unexpected_response');
    return true;
  });
});

test('both HTTPS pools verify TLS even when Node disables verification by default', async t => {
  const tls = await tlsFixture(t);
  const previous = process.env.NODE_TLS_REJECT_UNAUTHORIZED;
  process.env.NODE_TLS_REJECT_UNAUTHORIZED = '0';
  t.after(() => {
    if (previous === undefined) delete process.env.NODE_TLS_REJECT_UNAUTHORIZED;
    else process.env.NODE_TLS_REJECT_UNAUTHORIZED = previous;
  });
  let reached = false;
  const start = () => listen(t, (_, res) => { reached = true; res.writeHead(204).end(); }, tls);
  const control = await start();
  const data = await start();
  const client = new PaperplanesClient({
    baseUrl: control.url + '/v1', apiKey: 'control-key', runtimeOrigins: { [data.url]: {} },
  });
  t.after(() => client.close());
  const refused = error => error.code === 'transport_error' && error.options.transport === 'tls' && !error.cause;
  await assert.rejects(client.getSandbox(id), refused);
  const runtime = client.openRuntime({ id, origin: data.url, grantId: 'grant-1', key: await DpopKey.generate() });
  await assert.rejects(runtime.renew(), refused);
  assert.equal(reached, false);
  assert.throws(() => new PaperplanesClient({ baseUrl: 'http://127.0.0.1:8080/v1', apiKey: 'fixture' }), /Expected an HTTPS origin/);
  assert.throws(() => new PaperplanesClient({
    baseUrl: 'http://example.invalid/v1', apiKey: 'fixture', allowInsecureLoopback: true,
  }), /Expected an HTTPS origin/);
});
