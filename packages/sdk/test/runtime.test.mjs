import assert from 'node:assert/strict';
import test from 'node:test';
const { DpopKey, PaperplanesClient } = await import(process.env.PP_SDK_TEST_PACKAGE ?? '@paperplanes/sdk');
import { accountKey, credential, json, jsonBody, listen, proof } from './helpers.mjs';
import { startRuntime } from './runtime-harness.mjs';

const binary = process.env.PP_SDK_RUNTIME;
assert(binary, 'Set PP_SDK_RUNTIME to the local paperplanes executable');

test('hosted SDK uses the real runtime verifier and renews with the control server offline', { timeout: 45_000 }, async t => {
  const { runtime, data, enrollment, issuer, signer, signerId, tls } = await startRuntime(t, { binary });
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
