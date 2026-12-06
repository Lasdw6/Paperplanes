import assert from 'node:assert/strict';
import test from 'node:test';
import { goawayFixture } from '../../clients/node/test-fixtures/goaway.mjs';
import { trustedTls } from '../../clients/node/test-fixtures/tls.mjs';
import { assess } from './results.mjs';
import { openTrialTransport, recordProxyConnection, transportAttempt } from './transport.mjs';

test('classifies only known network failures as transport interruptions', async () => {
  for (const [code, message] of [
    ['UND_ERR_INFO', 'HTTP/2: "GOAWAY" frame received with code 0'],
    ['ERR_HTTP2_STREAM_ERROR', 'Stream closed with error code NGHTTP2_REFUSED_STREAM'],
    ['UND_ERR_SOCKET', 'other side closed'],
    ['UND_ERR_HEADERS_TIMEOUT', 'Headers Timeout Error'],
    ['ECONNRESET', 'connection reset'],
  ]) {
    const cause = Object.assign(new Error(message), { code });
    for (const error of [cause, new TypeError('fetch failed', { cause })]) {
      await assert.rejects(transportAttempt(() => Promise.reject(error)), {
        message: 'Runtime API transport interrupted', transport: code,
      });
    }
  }
});

test('preserves client and application failures', async () => {
  for (const error of [
    new TypeError('fetch failed', { cause: new Error('Paperplanes HTTP request limit reached') }),
    Object.assign(new TypeError('Invalid request arguments'), { code: 'UND_ERR_INVALID_ARG' }),
    Object.assign(new Error('Connection information'), { code: 'UND_ERR_INFO' }),
    new TypeError('Unexpected response shape'),
  ]) {
    await assert.rejects(transportAttempt(() => Promise.reject(error)), actual => actual === error);
  }
});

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
