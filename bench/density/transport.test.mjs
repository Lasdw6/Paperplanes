import assert from 'node:assert/strict';
import test from 'node:test';
import { goawayFixture } from '../../clients/node/test-fixtures/goaway.mjs';
import { trustedTls } from '../../clients/node/test-fixtures/tls.mjs';
import { assess } from './results.mjs';
import { openTrialTransport, recordProxyConnection, transportAttempt } from './transport.mjs';

test('a request-budget GOAWAY invalidates the cohort independently of admission', { timeout: 10_000 }, async t => {
  const { origin, frames } = await goawayFixture(t, trustedTls(t), 4);
  const { client, evidence } = openTrialTransport(origin, 256);
  t.after(() => client.close());
  const send = async (path, body) => {
    const response = await transportAttempt(() => client.request(path, {
      method: 'POST', body, signal: AbortSignal.timeout(5000),
    }));
    recordProxyConnection(evidence, response);
    return transportAttempt(() => response.text());
  };
  await send('/warm', '');
  await send('/warm-again', '');
  const [drain, missing, refused] = await Promise.allSettled([
    send('/drain', ''), send('/ambiguous', '{}'), send('/refused', '{}'),
  ]);
  assert.deepEqual(drain, { status: 'fulfilled', value: 'drained' });
  assert.equal(missing.status, 'rejected');
  assert.deepEqual(refused, { status: 'fulfilled', value: '{}' });
  assert.deepEqual(frames, [{ code: 0, lastStreamId: 7 }]);
  assert.deepEqual(evidence.goaway.map(frame => frame.code), [0]);
  assert.deepEqual(evidence.connections, { '1': 3, '2': 1 });

  const step = {
    transport: evidence,
    vms: [{ metrics: {}, failure: { stage: 'exec', message: missing.reason.message, transport: missing.reason.transport } }],
    host: { phases: {}, vms_seen_at_create: 0 },
  };
  assert.deepEqual(assess(step, null, ['exec']), ['HTTP/2 proxy connection rotation', 'exec transport failure']);
  assert.deepEqual(step.evidence, ['HTTP/2 transport GOAWAY', 'runtime API transport interruption']);
  assert.equal(step.transport_interrupted, true);
});
