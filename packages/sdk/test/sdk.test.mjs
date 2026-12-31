import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdir, mkdtemp, readFile, rm, symlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { inspect } from 'node:util';
import Ajv from 'ajv/dist/2020.js';
import addFormats from 'ajv-formats';
import { CreateHandle, CreateRecoveryError, DpopKey, PaperplanesClient, PaperplanesError, RuntimeSandbox } from '@paperplanes/sdk';
import { paperplanes } from '@paperplanes/sdk/computesdk';
import { Transport } from '../dist/transport.js';
import { Response } from 'undici';
import { CONTROL_ERROR_CODES, DATA_ERROR_CODES } from '../dist/errors.js';
import { accountKey, bytes, credential, fixture, json, jsonBody, keyPair, listen, proof, tlsFixture } from './helpers.mjs';
import { goawayFixture } from '../../../clients/node/test-fixtures/goaway.mjs';

test('selects vCPUs by profile and rejects per-create resource overrides', async (t) => {
  const client = new PaperplanesClient({ apiKey: accountKey('fixture') });
  t.after(() => client.close());
  for (const override of [{ vcpu: 0 }, { vcpu_count: 1.5 }, { resources: { vcpu: 2 } }]) {
    await assert.rejects(client.prepareCreate({ profile_id: 'agent', ...override }), /Select vCPUs with profile_id/);
  }
  const handle = await client.prepareCreate({ profile_id: 'agent' });
  assert.deepEqual(handle.request, { profile_id: 'agent' });
});

test('the hosted Node transport replays refused POSTs and leaves ambiguous mutations failed', { timeout: 10_000 }, async (t) => {
  const tls = await tlsFixture(t);
  const { origin, accepted, frames } = await goawayFixture(t, tls);
  const transport = new Transport(origin, 'data', tls.cert);
  t.after(() => transport.close());
  await (await transport.send(new URL('/warm', origin), {})).text();

  const send = (path, body) => transport.send(new URL(path, origin), {
    method: 'POST', body, signal: AbortSignal.timeout(5000),
  });
  const post = (path, body) => send(path, body).then(response => response.text());
  const view = Uint8Array.of(1, 0, 255, 2).subarray(1, 3);
  const [drain, ambiguous, json, upload, typed, arrayBuffer, blob, params] = await Promise.allSettled([
    post('/drain', ''), post('/ambiguous', '{}'),
    post('/exec', '{"argv":["example"]}'), post('/upload', Buffer.from('binary')),
    send('/view', view).then(async response => Buffer.from(await response.arrayBuffer())),
    post('/array-buffer', Uint8Array.of(65, 66).buffer),
    post('/blob', new Blob(['immutable'])),
    post('/params', new URLSearchParams({ value: 'a b' })),
  ]);
  assert.deepEqual(drain, { status: 'fulfilled', value: 'drained' });
  assert.equal(ambiguous.status, 'rejected');
  assert(ambiguous.reason instanceof PaperplanesError);
  assert.equal(ambiguous.reason.code, 'transport_error');
  assert.deepEqual(json, { status: 'fulfilled', value: '{"argv":["example"]}' });
  assert.deepEqual(upload, { status: 'fulfilled', value: 'binary' });
  assert.deepEqual(typed, { status: 'fulfilled', value: Buffer.from([0, 255]) });
  assert.deepEqual(arrayBuffer, { status: 'fulfilled', value: 'AB' });
  assert.deepEqual(blob, { status: 'fulfilled', value: 'immutable' });
  assert.deepEqual(params, { status: 'fulfilled', value: 'value=a+b' });
  assert.deepEqual(accepted.slice().sort(), ['/ambiguous', '/array-buffer', '/blob', '/drain', '/exec', '/params', '/upload', '/view', '/warm']);
  assert.deepEqual(frames, [{ code: 0, lastStreamId: 5 }]);
});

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
const createPath = `/v1/operations/${pending.id}`;
const deleteId = 'op_10000000-0000-4000-8000-000000000002';
const deletePath = `/v1/operations/${deleteId}`;
const updateId = 'op_10000000-0000-4000-8000-000000000003';
const updatePath = `/v1/operations/${updateId}`;

test('public error codes match the OpenAPI and runtime schemas', () => {
  const codes = spec.components.schemas.ErrorDetail.oneOf.flatMap(item => item.properties.code.enum);
  assert.deepEqual([...CONTROL_ERROR_CODES].sort(), codes.sort());
  const runtimeCodes = runtimeSchema.$defs.DataError.properties.code.enum;
  // The SDK understands the move response ahead of its runtime rollout. The
  // last two belong to the sleep and wake routes, outside the pinned contract.
  const added = ['sandbox_moved', 'sandbox_in_use', 'sleep_unavailable'];
  assert.deepEqual([...DATA_ERROR_CODES].sort(), [...new Set([...runtimeCodes, ...added])].sort());
  checkSchema('Sandbox', sandbox);
  checkSchema('Operation', pending);
  checkSchema('Operation', reconciling);
  checkSchema('Operation', complete);
  checkSchema('Error', fixture.revisionMismatch);
  checkSchema('Error', fixture.quotaExceeded);
});

test('waits with the client deadline and keeps the idempotency key through polling', async t => {
  const posts = [];
  const control = await listen(t, async (req, res) => {
    if (req.method === 'GET') {
      assert.equal(req.url, createPath);
      return json(res, 200, complete);
    }
    if (req.method === 'DELETE') {
      assert.equal(req.url, createPath);
      res.writeHead(204).end();
      return;
    }
    assert.equal(req.url, '/v1/sandboxes?wait_for_capacity=3000');
    assert.deepEqual(await jsonBody(req), { profile_id: 'agent' });
    posts.push(req.headers['idempotency-key']);
    if (posts.length === 1) return json(res, 202, pending, { Location: createPath, 'Retry-After': '1' });
    return json(res, 201, sandbox, { ETag: '"1"' });
  });
  const client = new PaperplanesClient({ allowInsecureLoopback: true, baseUrl: control.url + '/v1',
    apiKey: accountKey('wait-test'), timeoutMs: 3000 });
  t.after(() => client.close());
  await assert.rejects(client.prepareCreate({ profile_id: 'agent' }, { waitForCapacity: 0 }), RangeError);
  const handle = await client.prepareCreate({ profile_id: 'agent' }, { waitForCapacity: true, idempotencyKey: 'wait-test' });
  assert.equal((await client.resumeCreate(new CreateHandle(handle.snapshot()))).sandbox.id, id);
  assert.deepEqual(posts, ['wait-test', 'wait-test']);
  await client.cancelCapacityWait(pending.id);
});

test('capacity opt-in preserves a legacy API 503 when the API ignores the wait query', async t => {
  const requests = [];
  const control = await listen(t, async (req, res) => {
    const url = new URL(req.url, 'http://fixture');
    requests.push({ method: req.method, path: url.pathname, optedIn: url.searchParams.has('wait_for_capacity') });
    assert.deepEqual(await jsonBody(req), { profile_id: 'agent' });
    return json(res, 503, {
      error: { code: 'capacity_exhausted', message: 'No capacity', request_id: fixture.revisionMismatch.error.request_id },
    }, { 'Retry-After': '2' });
  });
  const client = new PaperplanesClient({ allowInsecureLoopback: true, baseUrl: control.url + '/v1',
    apiKey: accountKey('legacy-capacity'), timeoutMs: 3000 });
  t.after(() => client.close());
  await assert.rejects(client.createSandbox({ profile_id: 'agent' }), { code: 'capacity_exhausted' });
  await assert.rejects(client.createSandbox({ profile_id: 'agent' }, { waitForCapacity: true }), { code: 'capacity_exhausted' });
  assert.deepEqual(requests, [
    { method: 'POST', path: '/v1/sandboxes', optedIn: false },
    { method: 'POST', path: '/v1/sandboxes', optedIn: true },
  ]);
});

test('returns an existing named sandbox without replacing its runtime binding', async t => {
  const control = await listen(t, async (req, res) => {
    assert.equal(req.url, '/v1/sandboxes');
    const body = await jsonBody(req);
    assert.equal(body.name, 'daily');
    assert.equal(body.if_exists, 'return');
    assert.equal(body.ifExists, undefined);
    checkSchema('CreateSandbox', body);
    return json(res, 200, sandbox, { ETag: '"1"' });
  });
  const client = new PaperplanesClient({ allowInsecureLoopback: true, baseUrl: control.url + '/v1',
    apiKey: accountKey('named-test'), runtimeOrigins: { [sandbox.data_origin]: {} } });
  t.after(() => client.close());
  const result = await client.createSandbox({ profile_id: 'agent', name: 'daily', ifExists: 'return',
    access: { operations: ['exec'] } });
  assert.equal(result.sandbox.id, id);
  assert.equal(result.reused, true);
  assert.equal(result.runtime, undefined);
});

test('an API without named creates fails explicitly and receives no unnamed fallback', async t => {
  const posts = [];
  const control = await listen(t, async (req, res) => {
    assert.equal(req.method, 'POST');
    assert.equal(req.url, '/v1/sandboxes');
    posts.push(await jsonBody(req));
    return json(res, 400, {
      error: { code: 'invalid_request', message: 'Invalid sandbox create request', request_id: fixture.revisionMismatch.error.request_id },
    });
  });
  const client = new PaperplanesClient({ allowInsecureLoopback: true, baseUrl: control.url + '/v1',
    apiKey: accountKey('legacy-names') });
  t.after(() => client.close());
  await assert.rejects(client.createSandbox({ profile_id: 'agent', name: 'daily', ifExists: 'return' }), { code: 'invalid_request' });
  assert.deepEqual(posts, [{ profile_id: 'agent', name: 'daily', if_exists: 'return' }]);
});

test('create retains its body and key after a lost reply and polls before replaying', async t => {
  const seen = new Set();
  const create = [];
  let polls = 0;
  const signer = keyPair();
  const control = await listen(t, async (req, res) => {
    assert.equal(req.headers.authorization, `Bearer ${accountKey('customer-key')}`);
    if (req.method === 'GET') {
      assert.equal(req.url, createPath);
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
      return json(res, 202, pending, { Location: createPath, 'Retry-After': '1' });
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
    allowInsecureLoopback: true, baseUrl: control.url + '/v1', apiKey: accountKey('customer-key'), runtimeOrigins: { [sandbox.data_origin]: {} },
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
      assert.equal(req.headers.authorization, `Bearer ${accountKey('delete-key')}`);
      assert.equal(url.pathname, `/v1/sandboxes/${id}`);
      deleted = true;
      return json(res, 202, { id: deleteId, state: 'reconciling' }, {
        Location: deletePath, 'Retry-After': '1',
      });
    }
    assert.equal(req.headers.authorization, req.url === deletePath ? `Bearer ${accountKey('delete-key')}` : `Bearer ${accountKey('reader')}`);
    if (url.pathname === deletePath) {
      assert(deleted);
      return json(res, 200, { id: deleteId, state: 'succeeded', resource_id: id });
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
  const client = new PaperplanesClient({ baseUrl, allowInsecureLoopback: true, apiKey: accountKey('reader') });
  const deleteClient = new PaperplanesClient({ baseUrl, allowInsecureLoopback: true, apiKey: accountKey('delete-key') });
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
    error.options.status === 412 && error.options.requestId === fixture.revisionMismatch.error.request_id);
  await deleteClient.deleteSandbox(id);
});

test('terminal operation failures preserve structured codes and foreign polls stay blocked', async t => {
  const control = await listen(t, async (req, res) => {
    if (req.url === createPath) {
      const failed = { id: pending.id, state: 'failed', error: fixture.quotaExceeded.error };
      checkSchema('Operation', failed);
      return json(res, 200, failed);
    }
    const { profile_id } = await jsonBody(req);
    return json(res, 202, pending, {
      Location: profile_id === 'invalid-location' ? ('https://example.invalid' + createPath) : createPath,
      'Retry-After': '1',
    });
  });
  const client = new PaperplanesClient({ allowInsecureLoopback: true, baseUrl: control.url + '/v1', apiKey: accountKey('reader') });
  t.after(() => client.close());
  await assert.rejects(client.createSandbox({ profile_id: 'invalid-location' }), { code: 'unexpected_response' });
  await assert.rejects(client.createSandbox({ profile_id: 'agent' }), error =>
    error.code === 'account_quota_exceeded' && error.options.operationId === pending.id &&
    error.options.details.quota === 'active_slots');
});

test('guest backpressure retries with a fresh proof and leaves ambiguous failures alone', async t => {
  const origin = 'https://runtime.example.invalid';
  const key = await DpopKey.generate();
  const transport = new Transport(origin, 'data');
  t.after(() => transport.close());
  const token = { value: 'signed-access-fixture', expires: Date.now() + 120_000, renewAt: Date.now() + 110_000 };
  const runtime = new RuntimeSandbox({ id, origin, key, grantId: 'queue-test' }, transport, token);
  const seen = new Set();
  const replies = [
    [429, { code: 'guest_queue_full', message: 'Backlog is full' }, '1'],
    [503, { code: 'guest_queue_timeout', message: 'Wait expired' }, '0'],
    [200, { exit_code: 0, stdout: 'complete', stderr: '' }],
    [503, { code: 'result_unavailable', message: 'Unknown result' }, '0'],
  ];
  const calls = [];
  t.mock.method(transport, 'send', async (url, init) => {
    calls.push(performance.now());
    assert.equal(proof({ method: init.method, headers: { dpop: init.headers.DPoP } }, url.href, seen, token.value), key.thumbprint);
    assert.deepEqual(JSON.parse(init.body), { argv: ['true'] });
    const [status, body, retry] = replies.shift();
    return new Response(JSON.stringify(body), { status, headers: retry === undefined ? {} : { 'Retry-After': retry } });
  });
  assert.equal((await runtime.exec({ argv: ['true'] })).stdout, 'complete');
  assert(calls[1] - calls[0] >= 990);
  await assert.rejects(runtime.exec({ argv: ['true'] }), { code: 'result_unavailable' });
  assert.equal(calls.length, 4);
  assert.equal(seen.size, 4);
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
    assert.equal(req.headers.authorization, `Bearer ${accountKey('account-key')}`);
    const url = new URL(req.url, control.url);
    if (url.pathname === `/v1/sandboxes/${id}/access-tokens`) {
      assert.equal(proof(req, url.origin + url.pathname, seen), thumbprint);
      assert.deepEqual((await jsonBody(req)).operations, ['exec', 'files:read', 'files:write']);
      return json(res, 200, { origin: data.url, ...signed(thumbprint, 'pp-bootstrap+jwt') });
    }
    if (req.method === 'POST') {
      const body = await jsonBody(req);
      checkSchema('CreateSandbox', body);
      assert.equal(body.profile_id, 'agent');
      assert.equal(body.timeout_seconds, 6);
      assert.equal(Object.hasOwn(body, 'placement'), false);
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
    allowInsecureLoopback: true, baseUrl: control.url + '/v1', apiKey: accountKey('account-key'), runtimeOrigins: { [data.url]: { ca: tls.cert } },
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
    assert.equal(req.headers.authorization, `Bearer ${accountKey('update-only')}`);
    if (req.method === 'PATCH') {
      assert.equal(req.url, `/v1/sandboxes/${id}`);
      assert.equal(req.headers['if-match'], '"1"');
      const patch = await jsonBody(req);
      checkSchema('SandboxPatch', patch);
      return json(res, 202, { id: updateId, state: 'pending' }, { Location: updatePath, 'Retry-After': '1' });
    }
    assert.equal(req.url, updatePath);
    return json(res, 200, { id: updateId, state: 'succeeded', resource_id: id });
  });
  const client = new PaperplanesClient({ allowInsecureLoopback: true, baseUrl: control.url + '/v1', apiKey: accountKey('update-only') });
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
    allowInsecureLoopback: true, baseUrl: control.url + '/v1', apiKey: accountKey('customer-key'), runtimeOrigins: { [sandbox.data_origin]: {} },
  });
  t.after(() => client.close());
  await assert.rejects(client.getSandbox(id), { code: 'unexpected_response' });
  await assert.rejects(client.createSandbox({ profile_id: 'agent', access: { operations: ['exec'] } }), {
    code: 'unexpected_response',
    message: 'Pin the customer-verified runtime origin https://unknown.example.invalid in runtimeOrigins',
  });
  assert.equal(forwarded, false);
});

test('retains the enrolled authority for DPoP when TLS normalizes a default port', async t => {
  const pinned = sandbox.data_origin;
  const enrolled = pinned + ':443';
  const key = await DpopKey.generate();
  const client = new PaperplanesClient({ apiKey: accountKey('fixture'), runtimeOrigins: { [pinned]: {} } });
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
    allowInsecureLoopback: true, baseUrl: control.url + '/v1', apiKey: accountKey('customer-key'),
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
      assert.equal(req.url, createPath);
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
    if (posts.length === 1) return json(res, 202, pending, { Location: createPath, 'Retry-After': '1' });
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
    allowInsecureLoopback: true, baseUrl: control.url + '/v1', apiKey: accountKey('customer-key'),
    runtimeOrigins: { [sandbox.data_origin]: {} },
  });
  t.after(() => client.close());
  const hostLabels = { pool: 'fast' };
  const compute = paperplanes({ client, profileId: 'agent', region: 'east', zone: 'east-1a', hostLabels });
  let handle;
  const expectedFailure = error => {
    assert(error instanceof CreateRecoveryError);
    assert.equal(error.code, 'service_unavailable');
    handle = error.handle;
    assert.equal(handle.operationId, pending.id);
    assert.equal(handle.key.thumbprint, posts[0].body.access.key_thumbprint);
    return true;
  };
  await assert.rejects(compute.instances.create(), expectedFailure);
  assert.deepEqual(posts[0].body.placement, {
    region: 'east', zone: 'east-1a', host_labels: { pool: 'fast' },
  });
  hostLabels.pool = 'slow';
  await assert.rejects(compute.instances.create({ paperplanesCreate: handle }), expectedFailure);
  const created = await compute.instances.create({ paperplanesCreate: handle });
  assert.equal(created.instanceId, id);
  assert.deepEqual(posts, [posts[0], posts[0], posts[0]]);
  assert.equal(polls, 3);
});

test('a prepared create can be restored with an explicitly persisted signer', async t => {
  const key = await DpopKey.generate({ extractable: true });
  const options = { apiKey: accountKey('fixture'), runtimeOrigins: { [sandbox.data_origin]: {} } };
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
  const secret = accountKey('canary');
  const control = await listen(t, async (req, res) => {
    assert.equal(req.headers.authorization, `Bearer ${secret}`);
    const echoed = { message: secret, request_id: secret.toUpperCase() };
    if (req.url === createPath) {
      return json(res, 200, { id: pending.id, state: 'failed', error: { code: secret, ...echoed, details: { secret } } });
    }
    if (req.method === 'GET') {
      return json(res, 503, {
        error: { code: 'no_eligible_host', ...echoed, details: { scope: 'fleet', region: secret, profile_id: secret } },
      });
    }
    await jsonBody(req);
    return json(res, 202, pending, { Location: createPath, 'Retry-After': '1' });
  });
  const client = new PaperplanesClient({
    allowInsecureLoopback: true, baseUrl: control.url + '/v1', apiKey: secret,
  });
  t.after(() => client.close());
  const safe = value => {
    assert(!inspect(value, { showHidden: true }).toLowerCase().includes(secret));
    assert(!JSON.stringify(value).toLowerCase().includes(secret));
  };
  await assert.rejects(client.getSandbox(id), error => {
    safe(error);
    assert.equal(error.code, 'no_eligible_host');
    assert.deepEqual(error.options.details, { scope: 'fleet' });
    assert.equal(error.options.requestId, undefined);
    return true;
  });
  const failed = await client.getOperation(pending.id);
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
    baseUrl: control.url + '/v1', apiKey: accountKey('control-key'), runtimeOrigins: { [data.url]: {} },
  });
  t.after(() => client.close());
  const refused = error => error.code === 'transport_error' && error.options.transport === 'tls' && !error.cause;
  await assert.rejects(client.getSandbox(id), refused);
  const runtime = client.openRuntime({ id, origin: data.url, grantId: 'grant-1', key: await DpopKey.generate() });
  await assert.rejects(runtime.renew(), refused);
  assert.equal(reached, false);
  assert.throws(() => new PaperplanesClient({ baseUrl: 'http://127.0.0.1:8080/v1', apiKey: accountKey('fixture') }), /Expected an HTTPS origin/);
  assert.throws(() => new PaperplanesClient({
    baseUrl: 'http://127.0.0.1:8080/v1', apiKey: accountKey('fixture'), allowInsecureLoopback: 'false',
  }), /Expected an HTTPS origin/);
  assert.throws(() => new PaperplanesClient({
    baseUrl: 'http://example.invalid/v1', apiKey: accountKey('fixture'), allowInsecureLoopback: true,
  }), /Expected an HTTPS origin/);
});

test('restored creates bind to the original account and expire at 24 hours', async t => {
  const originalAccount = 'original-tenant';
  const firstKey = accountKey('first', originalAccount);
  const rotatedKey = accountKey('rotated', originalAccount);
  const otherKey = accountKey('other', 'different-tenant');
  let posts = 0;
  const control = await listen(t, async (req, res) => {
    assert.equal(req.method, 'POST');
    assert.equal(req.headers.authorization, `Bearer ${rotatedKey}`);
    assert.equal(req.headers['idempotency-key'], 'logical-attempt');
    assert.deepEqual(await jsonBody(req), { profile_id: 'agent' });
    ++posts;
    return json(res, 201, sandbox, { ETag: '"1"' });
  });
  const client = key => new PaperplanesClient({
    apiKey: key, baseUrl: control.url + '/v1', allowInsecureLoopback: true,
  });
  const [original, rotated, other] = [firstKey, rotatedKey, otherKey].map(client);
  t.after(() => Promise.all([original.close(), rotated.close(), other.close()]));

  let now = Date.now();
  t.mock.method(Date, 'now', () => now);
  const handle = await original.prepareCreate({ profile_id: 'agent' }, { idempotencyKey: 'logical-attempt' });
  assert.equal(handle.accountLocator, originalAccount);
  assert.equal(handle.replayDeadline, now + 24 * 60 * 60 * 1000);
  const restored = new CreateHandle(JSON.parse(JSON.stringify(handle.snapshot())));
  await assert.rejects(other.resumeCreate(restored), {
    code: 'create_account_mismatch', message: /Look up the operation or sandbox/,
  });
  assert.equal(posts, 0);
  now = handle.replayDeadline - 5000;
  assert.equal((await rotated.resumeCreate(restored)).sandbox.id, id);
  assert.equal(posts, 1);
  now = handle.replayDeadline;
  await assert.rejects(rotated.resumeCreate(restored), {
    code: 'create_replay_expired', message: /Look up the operation or sandbox/,
  });
  await assert.rejects(original.createSandbox({ profile_id: 'agent' }, { idempotencyKey: 'logical-attempt' }), {
    code: 'create_replay_expired',
  });
  const withoutTimestamp = new CreateHandle({ ...restored.snapshot(), preparedAt: undefined });
  await assert.rejects(rotated.resumeCreate(withoutTimestamp), { code: 'create_replay_expired' });
  assert.equal(posts, 1);
});

test('a pending create cannot POST again if polling crosses the replay deadline', async t => {
  let now = Date.now();
  t.mock.method(Date, 'now', () => now);
  let posts = 0;
  let polls = 0;
  let deadline;
  const control = await listen(t, async (req, res) => {
    if (req.method === 'GET') {
      ++polls;
      now = deadline;
      return json(res, 200, complete);
    }
    await jsonBody(req);
    assert.equal(++posts, 1);
    return json(res, 202, pending, { Location: createPath, 'Retry-After': '1' });
  });
  const client = new PaperplanesClient({
    apiKey: accountKey('deadline'), baseUrl: control.url + '/v1', allowInsecureLoopback: true,
  });
  t.after(() => client.close());
  const handle = await client.prepareCreate({ profile_id: 'agent' });
  deadline = handle.replayDeadline;
  now = deadline - 10_000;
  await assert.rejects(client.resumeCreate(handle), error => {
    assert.equal(error.code, 'create_replay_expired');
    assert.equal(error.handle.operationId, pending.id);
    return true;
  });
  assert.equal(posts, 1);
  assert.equal(polls, 1);
});

test('only safe UUID IDs survive HTTP and operation errors', async t => {
  const bearer = accountKey('canary');
  const echoedOp = 'op_30000000-0000-4000-8000-000000000001';
  const echoedRequest = 'req_30000000-0000-4000-8000-000000000002';
  const polledRequest = 'req_30000000-0000-4000-8000-000000000003';
  const expected = { code: 'service_unavailable', message: 'fixture' };
  const bearerShapedLikeRequestId = 'req_30000000-0000-4000-8000-000000000004';
  const control = await listen(t, async (req, res) => {
    if (req.headers.authorization === `Bearer ${bearerShapedLikeRequestId}`) {
      return json(res, 503, { error: { ...expected, request_id: bearerShapedLikeRequestId } });
    }
    if (req.url === createPath) {
      return json(res, 200, { ...pending, state: 'failed', error: { ...expected, request_id: polledRequest } });
    }
    if (req.url === `/v1/operations/${echoedOp}`) {
      return json(res, 200, { id: echoedOp, state: 'failed', error: expected });
    }
    const { profile_id } = await jsonBody(req);
    const key = req.headers['idempotency-key'];
    if (profile_id === 'echo-request') {
      assert.equal(key, echoedRequest);
      return json(res, 503, {
        error: { ...expected, request_id: echoedRequest, message: `echo ${key} ${bearer}` },
      });
    }
    if (profile_id === 'echo-operation') {
      assert.equal(key, echoedOp);
      return json(res, 202, { ...pending, id: key }, {
        Location: `/v1/operations/${key}`, 'Retry-After': '1',
      });
    }
    if (profile_id === 'malformed-request') {
      return json(res, 503, { error: { ...expected, request_id: 'req_canary' } });
    }
    if (profile_id === 'malformed-operation') {
      return json(res, 202, { ...pending, id: 'op/canary' }, {
        Location: '/v1/operations/op/canary', 'Retry-After': '1',
      });
    }
    assert.equal(key, polledRequest);
    return json(res, 202, pending, { Location: createPath, 'Retry-After': '1' });
  });
  const client = new PaperplanesClient({
    apiKey: bearer, baseUrl: control.url + '/v1', allowInsecureLoopback: true,
  });
  t.after(() => client.close());
  const safe = (code, redacted, operationId, retainedOperation = operationId) => error => {
    assert.equal(error.code, code);
    assert.equal(error.options.requestId, undefined);
    assert.equal(error.options.operationId, operationId);
    assert.equal(error.handle.operationId, retainedOperation);
    for (const secret of [bearer, redacted]) {
      assert(!inspect(error, { showHidden: true }).includes(secret));
      assert(!JSON.stringify(error).includes(secret));
    }
    return true;
  };
  await assert.rejects(client.createSandbox({ profile_id: 'echo-request' }, { idempotencyKey: echoedRequest }),
    safe('service_unavailable', echoedRequest));
  await assert.rejects(client.createSandbox({ profile_id: 'echo-operation' }, { idempotencyKey: echoedOp }),
    safe('service_unavailable', echoedOp, undefined, echoedOp));
  await assert.rejects(client.createSandbox({ profile_id: 'polling-error' }, { idempotencyKey: polledRequest }),
    safe('service_unavailable', polledRequest, pending.id));
  await assert.rejects(client.createSandbox({ profile_id: 'malformed-request' }), safe('service_unavailable', 'req_canary'));
  await assert.rejects(client.createSandbox({ profile_id: 'malformed-operation' }), safe('unexpected_response', 'op/canary'));
  const readClient = new PaperplanesClient({
    apiKey: bearerShapedLikeRequestId, baseUrl: control.url + '/v1', allowInsecureLoopback: true,
  });
  t.after(() => readClient.close());
  await assert.rejects(readClient.getSandbox(id), error => {
    assert.equal(error.code, 'service_unavailable');
    assert.equal(error.options.requestId, undefined);
    assert(!JSON.stringify(error).includes(bearerShapedLikeRequestId));
    return true;
  });
});

test('IPv6 runtime signs the enrolled authority while each caller can cancel its own renewal wait', { timeout: 5000 }, async t => {
  const normalized = 'https://[::1]';
  const enrolled = 'https://[0:0:0:0:0:0:0:1]:443';
  const prefix = `/data/v1/sandboxes/${id}`;
  const client = new PaperplanesClient({ apiKey: accountKey('fixture'), runtimeOrigins: { [normalized]: {} } });
  t.after(() => client.close());
  const key = await DpopKey.generate();
  const runtime = client.openRuntime({ id, origin: enrolled, grantId: 'ipv6-grant', key });
  const requestReceived = Promise.withResolvers();
  const release = Promise.withResolvers();
  t.after(release.resolve);
  const signer = keyPair();
  const seen = new Set();
  const token = credential(signer.privateKey, { typ: 'pp-session+jwt', alg: 'ES256', kid: 'local-signer' }, {
    sub: id, cnf: { jkt: key.thumbprint }, grant_id: 'ipv6-grant',
  });
  const nonce = 'ipv6-challenge';
  let challenges = 0;
  let sessions = 0;
  let commands = 0;
  t.mock.method(Transport.prototype, 'send', async (url, init) => {
    assert.equal(url.origin, normalized);
    const request = { method: init.method, headers: { dpop: init.headers.DPoP } };
    if (url.pathname === prefix + '/session-challenges') {
      ++challenges;
      requestReceived.resolve();
      await release.promise;
      return new Response(JSON.stringify({ nonce, expires_at: new Date(Date.now() + 15_000).toISOString() }), {
        headers: { 'DPoP-Nonce': nonce },
      });
    }
    if (url.pathname === prefix + '/sessions') {
      ++sessions;
      assert.equal(proof(request, enrolled + url.pathname, seen, undefined, nonce), key.thumbprint);
      return new Response(JSON.stringify(token));
    }
    assert.equal(url.pathname, prefix + '/exec');
    assert.equal(proof(request, enrolled + url.pathname, seen, token.access_token), key.thumbprint);
    ++commands;
    return new Response(JSON.stringify({ exit_code: 0, stdout: 'ipv6', stderr: '' }));
  });

  const controller = new AbortController();
  const renewController = new AbortController();
  const cancelled = assert.rejects(runtime.exec({ argv: ['cancelled'] }, { signal: controller.signal }), { name: 'AbortError' });
  const explicit = assert.rejects(runtime.renew({ signal: renewController.signal }), { name: 'AbortError' });
  const remaining = runtime.exec({ argv: ['continue'] });
  await requestReceived.promise;
  controller.abort();
  renewController.abort();
  await Promise.all([cancelled, explicit]);
  assert.equal(sessions, 0);
  release.resolve();
  assert.equal((await remaining).stdout, 'ipv6');
  assert.deepEqual([challenges, sessions, commands], [1, 1, 1]);
});

test('ComputeSDK cancellation after dispatch returns the original create handle', async t => {
  const cancelled = new AbortController();
  const signer = keyPair();
  const seen = new Set();
  const posts = [];
  const control = await listen(t, async (req, res) => {
    assert.equal(req.method, 'POST');
    const jkt = proof(req, control.url + req.url, seen);
    const body = await jsonBody(req);
    assert.equal(body.access.key_thumbprint, jkt);
    posts.push({ body, idempotencyKey: req.headers['idempotency-key'] });
    if (posts.length === 1) {
      cancelled.abort();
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
    allowInsecureLoopback: true, baseUrl: control.url + '/v1', apiKey: accountKey('cancel'),
    runtimeOrigins: { [sandbox.data_origin]: {} },
  });
  t.after(() => client.close());
  const compute = paperplanes({ client, profileId: 'agent' });
  const early = new AbortController();
  early.abort();
  await assert.rejects(compute.instances.create({ signal: early.signal }), { name: 'AbortError' });
  assert.equal(posts.length, 0);

  let handle;
  await assert.rejects(compute.instances.create({ signal: cancelled.signal }), error => {
    assert(error instanceof CreateRecoveryError);
    assert.equal(error.options.transport, 'aborted');
    handle = error.handle;
    assert.equal(handle.idempotencyKey, posts[0].idempotencyKey);
    assert.equal(handle.key.thumbprint, posts[0].body.access.key_thumbprint);
    return true;
  });
  const created = await compute.instances.create({ paperplanesCreate: handle });
  assert.equal(created.instanceId, id);
  assert.deepEqual(posts, [posts[0], posts[0]]);
});

test('a short idempotency key does not invalidate operation routing', async t => {
  const operationId = 'op_a0000000-0000-4000-8000-000000000001';
  const location = `/v1/operations/${operationId}`;
  let posts = 0;
  let polls = 0;
  const control = await listen(t, async (req, res) => {
    if (req.method === 'GET') {
      assert.equal(req.url, location);
      ++polls;
      return json(res, 200, { ...complete, id: operationId });
    }
    assert.equal(req.headers['idempotency-key'], 'a');
    await jsonBody(req);
    if (++posts === 1) return json(res, 202, { ...pending, id: operationId }, { Location: location, 'Retry-After': '1' });
    return json(res, 201, sandbox, { ETag: '"1"' });
  });
  const client = new PaperplanesClient({
    allowInsecureLoopback: true, baseUrl: control.url + '/v1', apiKey: accountKey('routing'),
  });
  t.after(() => client.close());
  assert.equal((await client.createSandbox({ profile_id: 'agent' }, { idempotencyKey: 'a' })).sandbox.id, id);
  assert.deepEqual([posts, polls], [2, 1]);
});

test('resuming released capacity posts the original create and accepts its new operation', async t => {
  const nextId = 'op_40000000-0000-4000-8000-000000000001';
  const nextPath = `/v1/operations/${nextId}`;
  const signer = keyPair();
  const seen = new Set();
  const posts = [];
  const polls = [];
  const control = await listen(t, async (req, res) => {
    if (req.method === 'GET') {
      polls.push(req.url);
      if (req.url === createPath) {
        return json(res, 200, {
          id: pending.id, state: 'failed',
          error: { code: 'capacity_exhausted', message: 'No capacity', request_id: fixture.revisionMismatch.error.request_id },
        });
      }
      assert.equal(req.url, nextPath);
      return json(res, 200, { ...complete, id: nextId });
    }
    const jkt = proof(req, control.url + req.url, seen);
    const body = await jsonBody(req);
    assert.equal(body.access.key_thumbprint, jkt);
    posts.push({ body, idempotencyKey: req.headers['idempotency-key'] });
    if (posts.length === 1) return json(res, 202, pending, { Location: createPath, 'Retry-After': '1' });
    if (posts.length === 2) {
      return json(res, 202, { ...pending, id: nextId }, { Location: nextPath, 'Retry-After': '1' });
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
    allowInsecureLoopback: true, baseUrl: control.url + '/v1', apiKey: accountKey('capacity'),
    runtimeOrigins: { [sandbox.data_origin]: {} },
  });
  t.after(() => client.close());
  const handle = await client.prepareCreate({ profile_id: 'agent', access: { operations: ['exec'] } });
  let released;
  await assert.rejects(client.resumeCreate(handle), error => {
    assert(error instanceof CreateRecoveryError);
    assert.equal(error.code, 'capacity_exhausted');
    released = new CreateHandle(error.handle.snapshot());
    assert.equal(released.operationId, pending.id);
    assert.equal(released.replayDeadline, handle.replayDeadline);
    return true;
  });
  const expired = new CreateHandle({ ...released.snapshot(), preparedAt: Date.now() - 24 * 60 * 60 * 1000 });
  await assert.rejects(client.resumeCreate(expired), { code: 'create_replay_expired' });
  assert.equal((await client.resumeCreate(released)).sandbox.id, id);
  assert.deepEqual(posts, [posts[0], posts[0], posts[0]]);
  assert.deepEqual(polls, [createPath, nextPath]);
});

test('long exec budgets include renewal and response time and remain cancellable', async t => {
  const original = AbortSignal.timeout;
  const budgets = [];
  t.mock.method(AbortSignal, 'timeout', ms => {
    budgets.push(ms);
    return original(ms);
  });
  const key = await DpopKey.generate();
  const signer = keyPair();
  const client = new PaperplanesClient({
    apiKey: accountKey('long-exec'), runtimeOrigins: { [sandbox.data_origin]: {} },
  });
  t.after(() => client.close());
  const runtime = client.openRuntime({ id, origin: sandbox.data_origin, grantId: 'grant-1', key });
  const dispatched = Promise.withResolvers();
  t.mock.method(Transport.prototype, 'send', async (url, init) => {
    if (url.pathname.endsWith('/session-challenges')) {
      return new Response(JSON.stringify({ nonce: 'fixture-nonce', expires_at: new Date(Date.now() + 60_000).toISOString() }), {
        headers: { 'DPoP-Nonce': 'fixture-nonce' },
      });
    }
    if (url.pathname.endsWith('/sessions')) {
      return new Response(JSON.stringify(credential(signer.privateKey, { alg: 'ES256' }, {
        sub: id, cnf: { jkt: key.thumbprint }, grant_id: 'grant-1',
      }, 300)));
    }
    const { timeout_ms } = JSON.parse(init.body);
    if (timeout_ms === 120_000) return new Response(JSON.stringify({ exit_code: 0, stdout: 'done', stderr: '' }));
    assert.equal(timeout_ms, 400_000);
    return new Promise((_, reject) => {
      init.signal.addEventListener('abort', () => reject(init.signal.reason), { once: true });
      dispatched.resolve();
    });
  });
  assert.equal((await runtime.exec({ argv: ['fixture'], timeout_ms: 120_000 })).stdout, 'done');
  assert.deepEqual(budgets, [180_000, 30_000]);

  const cancel = new AbortController();
  const failure = assert.rejects(runtime.exec({ argv: ['cancel'], timeout_ms: 400_000 }, { signal: cancel.signal }), { name: 'AbortError' });
  await dispatched.promise;
  cancel.abort();
  await failure;
  assert.deepEqual(budgets, [180_000, 30_000, 360_000, 30_000]);
});

test('ComputeSDK readdir rejects a clipped listing and accepts complete listings', async t => {
  const client = new PaperplanesClient({ apiKey: accountKey('listing') });
  t.after(() => client.close());
  t.mock.method(client, 'getSandbox', async () => ({ sandbox, etag: '"1"' }));
  const marker = '\0\0';
  const small = 'file.txt\0f\0folder\0d\0' + marker;
  const full = Array.from({ length: 3000 }, (_, i) => `entry-${i}-${'x'.repeat(55)}\0f\0`).join('') + marker;
  const clipped = Buffer.from(full).subarray(0, 128 * 1024).toString('utf8');
  const outputs = [marker, small, clipped];
  t.mock.method(client, 'runtimeFor', () => ({
    exec: async ({ argv }) => {
      assert.deepEqual(argv.slice(0, 2), ['/bin/sh', '-c']);
      assert(argv[2].includes("&& printf '\\000\\000'"));
      assert.equal(argv[4], '/tmp/fixture directory/');
      return { exit_code: 0, stdout: outputs.shift(), stderr: '' };
    },
  }));
  const instance = await paperplanes({ client, profileId: 'agent' }).instances.getById(id);
  assert.deepEqual(await instance.filesystem.readdir('/tmp/fixture directory'), []);
  assert.deepEqual(await instance.filesystem.readdir('/tmp/fixture directory'), [
    { name: 'file.txt', type: 'file' }, { name: 'folder', type: 'directory' },
  ]);
  await assert.rejects(instance.filesystem.readdir('/tmp/fixture directory'), /directory listing is incomplete/);
});

test('create polls non-UUID operation IDs allowed by OpenAPI', async t => {
  const operationId = 'op_123';
  assert(ajv.compile(spec.components.parameters.OperationId.schema)(operationId));
  const location = `/v1/operations/${operationId}`;
  let posts = 0;
  let polls = 0;
  const control = await listen(t, async (req, res) => {
    if (req.method === 'GET') {
      assert.equal(req.url, location);
      ++polls;
      return json(res, 200, { ...complete, id: operationId });
    }
    assert.equal(req.url, '/v1/sandboxes');
    await jsonBody(req);
    if (++posts === 1) return json(res, 202, { ...pending, id: operationId }, { Location: location, 'Retry-After': '1' });
    return json(res, 201, sandbox, { ETag: '"1"' });
  });
  const client = new PaperplanesClient({
    allowInsecureLoopback: true, baseUrl: control.url + '/v1', apiKey: accountKey('op-id'),
  });
  t.after(() => client.close());
  assert.equal((await client.createSandbox({ profile_id: 'agent' })).sandbox.id, id);
  assert.deepEqual([posts, polls], [2, 1]);
});

test('ComputeSDK readdir rejects regular files and follows links to directories', { skip: process.platform !== 'linux' }, async t => {
  const dir = await mkdtemp(join(tmpdir(), 'paperplanes-sdk-readdir-'));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const target = join(dir, 'target');
  const link = join(dir, 'linked directory');
  const regularFile = join(dir, 'file');
  await mkdir(target);
  await writeFile(join(target, 'entry.txt'), 'fixture');
  await writeFile(regularFile, 'fixture');
  await symlink(target, link, 'dir');

  const client = new PaperplanesClient({ apiKey: accountKey('listing') });
  t.after(() => client.close());
  t.mock.method(client, 'getSandbox', async () => ({ sandbox, etag: '"1"' }));
  t.mock.method(client, 'runtimeFor', () => ({
    exec: async ({ argv }) => {
      const result = spawnSync(argv[0], argv.slice(1), { encoding: 'utf8' });
      assert.ifError(result.error);
      return { exit_code: result.status, stdout: result.stdout, stderr: result.stderr };
    },
  }));

  const instance = await paperplanes({ client, profileId: 'agent' }).instances.getById(id);
  await assert.rejects(instance.filesystem.readdir(regularFile), /guest filesystem command failed/);
  const expected = [{ name: 'entry.txt', type: 'file' }];
  assert.deepEqual(await instance.filesystem.readdir(link), expected);
  assert.deepEqual(await instance.filesystem.readdir(link + '/'), expected);
});

test('new server operation states remain unresolved and additive response data survives', async t => {
  let polls = 0;
  const control = await listen(t, async (req, res) => {
    assert.match(req.headers['user-agent'], /^paperplanes-sdk\/\d+\.\d+\.\d+$/);
    if (req.method === 'PATCH') {
      await jsonBody(req);
      return json(res, 202, { id: pending.id, state: 'provisioning_v2', future: true }, {
        Location: createPath, 'Retry-After': '0',
      });
    }
    if (req.url === createPath) {
      polls++;
      const state = polls > 2 ? 'succeeded' : 'waiting_for_node';
      return json(res, 200, { id: pending.id, state, resource_id: id, future: true }, { 'Retry-After': '0' });
    }
    return json(res, 200, { ...sandbox, state: 'sleeping', extra: { notes: 'future field' } }, { ETag: '"1"' });
  });
  const client = new PaperplanesClient({
    allowInsecureLoopback: true, baseUrl: control.url + '/v1', apiKey: accountKey('future'),
  });
  t.after(() => client.close());
  const result = await client.getSandbox(id);
  assert.equal(result.sandbox.state, 'sleeping');
  assert.deepEqual(result.sandbox.extra, { notes: 'future field' });
  assert.deepEqual(await client.getOperation(pending.id), {
    id: pending.id, state: 'reconciling', serverState: 'waiting_for_node',
  });
  assert.deepEqual(await client.patchSandbox(id, {}, { etag: '"1"' }), { state: 'confirmed', id });
  assert.equal(polls, 3);
});

test('create recovery retains a confirmed sandbox ID before a failed credential replay', async t => {
  let posts = 0;
  const control = await listen(t, async (req, res) => {
    if (req.method === 'GET') {
      assert.equal(req.url, createPath);
      return json(res, 200, { id: pending.id, state: 'succeeded', resource_id: id });
    }
    await jsonBody(req);
    if (++posts === 1) return json(res, 202, pending, { Location: createPath, 'Retry-After': '0' });
    return json(res, 504, { error: { code: 'deadline_exceeded' } });
  });
  const client = new PaperplanesClient({
    allowInsecureLoopback: true, baseUrl: control.url + '/v1', apiKey: accountKey('create-replay'),
  });
  t.after(() => client.close());
  const handle = await client.prepareCreate({ profile_id: 'agent' });
  await assert.rejects(client.resumeCreate(handle), error => {
    assert.equal(error.resourceId, id);
    assert.equal(error.options.resourceId, id);
    assert.equal(error.handle.operationId, pending.id);
    assert.equal(error.options.operationId, pending.id);
    return true;
  });
});
