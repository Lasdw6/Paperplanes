import assert from 'node:assert/strict';
import dns from 'node:dns';
import test from 'node:test';
import { setTimeout as sleep } from 'node:timers/promises';
import { DpopKey, OutcomeUnknownError, PaperplanesClient } from '../dist/index.js';
import { accountKey, bytes, credential, json, jsonBody, keyPair, listen, proof, tlsFixture } from './helpers.mjs';

const id = '10000000-0000-4000-8000-000000000001';
const prefix = `/data/v1/sandboxes/${id}`;
const apiKey = accountKey('reconnect');
const operations = ['exec', 'files:read', 'files:write'];

async function setup(t, {
  oldReply, newReply, initialGeneration = 1, initialLifetime = 120, pinNew = true,
  startWithCreate = false, startWithOpen = false, refreshReply,
} = {}) {
  const tls = await tlsFixture(t);
  const signer = keyPair();
  const key = await DpopKey.generate();
  const seen = new Set();
  const controlCalls = [];
  const oldCalls = [];
  const newCalls = [];
  const tokens = new Map();
  const nonce = 'fixture-nonce';
  const issued = ({ origin, generation, grantId, lifetime = 120, claims = {} }) => {
    const token = credential(signer.privateKey, { typ: 'pp-bootstrap+jwt', alg: 'ES256', kid: 'fixture' }, {
      sub: id, cnf: { jkt: key.thumbprint }, grant_id: grantId,
      ...(generation === undefined ? {} : { generation }), ...claims,
    }, lifetime);
    tokens.set(token.access_token, origin);
    return { origin, ...token };
  };
  const runtimeServer = (calls, reply) => listen(t, async (req, res) => {
    const url = new URL(req.url, `https://${req.headers.host}`);
    const body = await bytes(req);
    assert(url.pathname.startsWith(prefix + '/'));
    if (url.pathname === prefix + '/session-challenges') {
      assert.equal(req.headers.authorization, undefined);
      assert.deepEqual(JSON.parse(body), { grant_id: 'old-grant' });
    } else if (url.pathname === prefix + '/sessions') {
      assert.equal(req.headers.authorization, undefined);
      assert.equal(proof(req, url.origin + url.pathname, seen, undefined, nonce), key.thumbprint);
    } else {
      const token = req.headers.authorization?.slice('DPoP '.length);
      assert.equal(req.headers.authorization, `DPoP ${token}`);
      assert.equal(tokens.get(token), url.origin);
      assert.equal(proof(req, url.origin + url.pathname, seen, token), key.thumbprint);
    }
    calls.push({ method: req.method, path: url.pathname, body });
    if (reply) return reply(req, res, calls.length, { issued, nonce, origin: url.origin });
    if (req.method === 'GET') return res.writeHead(200).end('new host');
    if (req.method === 'PUT') return res.writeHead(204).end();
    return json(res, 200, { exit_code: 0, stdout: 'new host', stderr: '' });
  }, tls);
  const old = await runtimeServer(oldCalls, oldReply);
  const target = await runtimeServer(newCalls, newReply);
  const initial = () => issued({
    origin: old.url, generation: initialGeneration, grantId: 'old-grant', lifetime: initialLifetime,
  });
  const moved = overrides => issued({ origin: target.url, generation: initialGeneration + 1, grantId: 'new-grant', ...overrides });
  const control = await listen(t, async (req, res) => {
    if (req.method === 'DELETE') {
      assert.equal(req.url, `/v1/sandboxes/${id}`);
      return res.writeHead(204).end();
    }
    assert.equal(req.method, 'POST');
    assert.equal(req.headers.authorization, `Bearer ${apiKey}`);
    assert.equal(proof(req, control.url + req.url, seen), key.thumbprint);
    const body = await jsonBody(req);
    controlCalls.push(req.url);
    if (req.url === '/v1/sandboxes' && startWithCreate) {
      assert.deepEqual(body.access.operations, operations);
      assert.equal(body.access.key_thumbprint, key.thumbprint);
      return json(res, 201, { id, data_origin: old.url, data: initial() }, { ETag: '"1"' });
    }
    assert.equal(req.url, `/v1/sandboxes/${id}/access-tokens`);
    assert.deepEqual(body, { operations });
    if (controlCalls.length === 1 && !startWithOpen) return json(res, 200, initial());
    if (refreshReply) return refreshReply(res, { initial, moved, old, count: controlCalls.length });
    return json(res, 200, moved());
  });
  const client = new PaperplanesClient({
    baseUrl: control.url + '/v1', allowInsecureLoopback: true, apiKey,
    runtimeOrigins: { [old.url]: { ca: tls.cert }, ...(pinNew ? { [target.url]: { ca: tls.cert } } : {}) },
  });
  let closing;
  const closeClient = () => closing ??= client.close();
  t.after(closeClient);
  const requested = operations.slice();
  const runtime = startWithCreate
    ? (await client.createSandbox({ profile_id: 'agent', access: { operations: requested } }, { key })).runtime
    : startWithOpen ? client.openRuntime({ id, origin: old.url, grantId: 'old-grant', key })
      : await client.exchangeAccess(id, key, requested);
  requested.splice(0);
  return { runtime, client, closeClient, key, controlCalls, oldCalls, newCalls, old, target, control, tls };
}

test('a listed address also reaches its extra server, with the same port and CA', async t => {
  let extra;
  const { control, tls, target, key, newCalls } = await setup(t, { refreshReply: (res, { moved }) => json(res, 200, moved({ origin: extra })) });
  const { port } = new URL(target.url);
  extra = `https://extra.runtime.example.com:${port}`;
  t.mock.method(dns, 'lookup', (host, options, done) => {
    assert.equal(host, 'extra.runtime.example.com');
    return options.all ? done(null, [{ address: '127.0.0.1', family: 4 }]) : done(null, '127.0.0.1', 4);
  });
  const other = await tlsFixture(t);
  for (const [main, ca, works] of [
    [`https://runtime.example.com:${port}`, tls.cert, true],
    [`https://runtime.example.com:${port}`, other.cert, false],
    ['https://runtime.example.com', tls.cert, false],
  ]) {
    const client = new PaperplanesClient({
      baseUrl: control.url + '/v1', allowInsecureLoopback: true, apiKey, runtimeOrigins: { [main]: { ca } },
    });
    t.after(() => client.close());
    const read = async () => (await client.exchangeAccess(id, key, operations)).downloadFile('/fixture');
    if (works) assert.equal((await read()).toString(), 'new host');
    else await assert.rejects(read());
  }
  assert.equal(newCalls.length, 1);
});

for (const [label, status, code] of [
  ['connection loss', undefined, undefined],
  ['404', 404, 'not_found'],
  ['410', 410, 'lease_expired'],
  ['sandbox_moved code', 409, 'sandbox_moved'],
]) {
  test(`reconnects a file read after ${label} with the original key and scopes`, async t => {
    const { runtime, key, controlCalls, oldCalls, newCalls, target } = await setup(t, {
      oldReply: (req, res) => status ? json(res, status, { code }) : req.socket.destroy(),
    });
    assert.equal((await runtime.downloadFile('/fixture')).toString(), 'new host');
    assert.deepEqual(runtime.getBinding(), { id, origin: target.url, grantId: 'new-grant', generation: 2, key });
    assert.deepEqual([controlCalls.length, oldCalls.length, newCalls.length], [2, 1, 1]);
  });
}

test('a failed renewal on a created handle reconnects before sending its command', async t => {
  const { runtime, controlCalls, oldCalls, newCalls } = await setup(t, {
    startWithCreate: true, initialLifetime: 3,
    oldReply: (_, res) => json(res, 410, { code: 'sandbox_moved' }),
  });
  assert.equal((await runtime.exec({ argv: ['echo', 'fixture'] })).stdout, 'new host');
  assert.deepEqual(oldCalls.map(call => call.path), [prefix + '/session-challenges']);
  assert.deepEqual(newCalls.map(call => call.path), [prefix + '/exec']);
  assert.equal(controlCalls.length, 2);
});

test('authenticated sandbox_moved rejects a command before dispatch and permits a retry', async t => {
  const { runtime, oldCalls, newCalls } = await setup(t, {
    oldReply: (_, res) => json(res, 410, { code: 'sandbox_moved' }),
  });
  assert.equal((await runtime.exec({ argv: ['echo', 'fixture'] })).stdout, 'new host');
  assert.deepEqual(oldCalls[0].body, newCalls[0].body);
});

for (const operation of ['exec', 'uploadFile']) {
  test(`reports unknown outcome when ${operation} was received and the connection drops`, async t => {
    const { runtime, controlCalls, oldCalls, newCalls } = await setup(t, {
      oldReply: (req, res) => {
        if (operation === 'uploadFile') return req.socket.destroy();
        res.writeHead(200, { 'Content-Length': 100 });
        res.write('{"exit_code":', () => res.destroy());
      },
    });
    const call = operation === 'exec' ? runtime.exec({ argv: ['change-state'] }) : runtime.uploadFile('/fixture', Buffer.from('data'));
    await assert.rejects(call, error => error instanceof OutcomeUnknownError &&
      error.code === 'transport_error' && error.operation === operation && error.options.transport === 'connection');
    assert.deepEqual([controlCalls.length, oldCalls.length, newCalls.length], [2, 1, 0]);
    assert.equal((await runtime.downloadFile('/fixture')).toString(), 'new host');
  });
}

test('sleep and wake repeat safely after a dropped reply and a move', async t => {
  for (const operation of ['sleep', 'wake']) {
    const reply = { state: operation === 'sleep' ? 'asleep' : 'awake', boot: 1, started_from_disk: false };
    const { runtime, oldCalls, newCalls } = await setup(t, {
      initialLifetime: 600,
      oldReply: req => req.socket.destroy(),
      newReply: (req, res, _, { issued, nonce, origin }) => {
        if (req.url.endsWith('/session-challenges')) {
          return json(res, 200, { nonce, expires_at: new Date(Date.now() + 30_000).toISOString() }, { 'DPoP-Nonce': nonce });
        }
        if (req.url.endsWith('/sessions')) return json(res, 200, issued({ origin, generation: 2, grantId: 'new-grant', lifetime: 600 }));
        return json(res, 200, reply);
      },
      refreshReply: (res, { moved }) => json(res, 200, moved({ lifetime: 600 })),
    });
    assert.deepEqual(await runtime[operation](), reply);
    assert.deepEqual(oldCalls.map(call => call.path), [`${prefix}/${operation}`]);
    assert.deepEqual(newCalls.map(call => [call.path, call.body.length]), [[`${prefix}/${operation}`, 0]]);
  }
});

test('sleep on an older server says so', async t => {
  const { runtime, newCalls } = await setup(t, {
    initialLifetime: 600,
    oldReply: (_, res) => json(res, 404, { code: 'not_found' }),
    refreshReply: (res, { initial }) => json(res, 200, initial()),
  });
  await assert.rejects(runtime.sleep(), error => error.code === 'not_found' && /too old for sleep/.test(error.message));
  assert.equal(newCalls.length, 0);
});

test('a generic 404 with a newer placement never replays a write', async t => {
  const { runtime, oldCalls, newCalls } = await setup(t, {
    oldReply: (_, res) => json(res, 404, { code: 'not_found' }),
  });
  await assert.rejects(runtime.uploadFile('/fixture', Buffer.alloc(0)), OutcomeUnknownError);
  assert.deepEqual([oldCalls.length, newCalls.length], [1, 0]);
  assert.equal(runtime.getBinding().generation, 2);
});

for (const [label, overrides] of [
  ['same generation', { generation: 2 }],
  ['lower generation', { generation: 1 }],
  ['no generation', { generation: undefined }],
  ['invalid generation', { generation: '3' }],
  ['different key', { claims: { cnf: { jkt: 'wrong-key' } } }],
  ['different sandbox', { claims: { sub: 'wrong-sandbox' } }],
]) {
  test(`refuses a new placement with ${label}`, async t => {
    const { runtime, old, newCalls } = await setup(t, {
      initialGeneration: 2,
      oldReply: (_, res) => json(res, 410, { code: 'sandbox_moved' }),
      refreshReply: (res, { moved }) => json(res, 200, moved(overrides)),
    });
    const malformed = ['invalid generation', 'different key', 'different sandbox'].includes(label);
    await assert.rejects(runtime.downloadFile('/fixture'), error => malformed
      ? error.code === 'sandbox_moved' && error.reconnectError?.code === 'unexpected_response'
      : error.code === 'unexpected_response');
    assert.equal(runtime.origin, old.url);
    assert.equal(newCalls.length, 0);
  });
}

test('accepts a newer grant on the same pinned origin', async t => {
  const { runtime, old, oldCalls } = await setup(t, {
    oldReply: (_, res, count) => count === 1
      ? json(res, 410, { code: 'sandbox_moved' }) : res.writeHead(200).end('same host'),
    refreshReply: (res, { moved, old }) => json(res, 200, moved({ origin: old.url })),
  });
  assert.equal((await runtime.downloadFile('/fixture')).toString(), 'same host');
  assert.equal(runtime.origin, old.url);
  assert.equal(runtime.getBinding().grantId, 'new-grant');
  assert.equal(oldCalls.length, 2);
});

test('names an unpinned destination even when a command outcome is unknown', async t => {
  const { runtime, newCalls, target } = await setup(t, {
    pinNew: false, oldReply: req => req.socket.destroy(),
  });
  await assert.rejects(runtime.exec({ argv: ['change-state'] }), error => error instanceof OutcomeUnknownError &&
    error.message.includes(target.url) && error.reconnectError.options.runtimeOrigin === target.url);
  await assert.rejects(runtime.downloadFile('/fixture'), error => error.code === 'unexpected_response' &&
    error.message.includes(target.url));
  assert.equal(newCalls.length, 0);
});

for (const gone of [false, true]) {
  test(`preserves runtime not_found when ${gone ? 'the sandbox is gone' : 'the placement is unchanged'}`, async t => {
    const { runtime, controlCalls, oldCalls, newCalls } = await setup(t, {
      oldReply: (_, res) => json(res, 404, { code: 'not_found' }),
      refreshReply: (res, { initial }) => gone
        ? json(res, 404, { error: { code: 'not_found' } }) : json(res, 200, initial()),
    });
    await assert.rejects(runtime.downloadFile('/missing'), error => error.code === 'not_found' &&
      error.options.status === 404 && error.options.plane === 'data');
    assert.deepEqual([controlCalls.length, oldCalls.length, newCalls.length], [2, 1, 0]);
  });
}

test('an old error arriving after a completed move causes a fresh lookup', async t => {
  const firstArrived = Promise.withResolvers();
  const secondArrived = Promise.withResolvers();
  const releaseFirst = Promise.withResolvers();
  const releaseSecond = Promise.withResolvers();
  const { runtime, controlCalls, oldCalls, newCalls } = await setup(t, {
    oldReply: async (_, res, count) => {
      (count === 1 ? firstArrived : secondArrived).resolve();
      await (count === 1 ? releaseFirst : releaseSecond).promise;
      json(res, 410, { code: 'sandbox_moved' });
    },
  });
  const first = runtime.downloadFile('/first');
  await firstArrived.promise;
  const second = runtime.downloadFile('/second');
  await secondArrived.promise;
  releaseFirst.resolve();
  try {
    assert.equal((await first).toString(), 'new host');
  } finally {
    releaseSecond.resolve();
  }
  assert.equal((await second).toString(), 'new host');
  assert.deepEqual([controlCalls.length, oldCalls.length, newCalls.length], [3, 2, 2]);
});

test('overlapping failures share an in-flight lookup and one operation cannot follow a second move', async t => {
  const secondArrived = Promise.withResolvers();
  const exchangeArrived = Promise.withResolvers();
  const release = Promise.withResolvers();
  const { runtime, controlCalls, oldCalls, newCalls } = await setup(t, {
    oldReply: async (_, res, count) => {
      if (count === 2) secondArrived.resolve();
      await secondArrived.promise;
      return json(res, 410, { code: 'sandbox_moved' });
    },
    newReply: (_, res) => json(res, 410, { code: 'sandbox_moved' }),
    refreshReply: async (res, { moved }) => {
      exchangeArrived.resolve();
      await release.promise;
      json(res, 200, moved());
    },
  });
  const first = assert.rejects(runtime.downloadFile('/first'), { code: 'sandbox_moved' });
  const second = assert.rejects(runtime.downloadFile('/second'), { code: 'sandbox_moved' });
  await exchangeArrived.promise;
  await sleep(50);
  release.resolve();
  await Promise.all([first, second]);
  assert.deepEqual([controlCalls.length, oldCalls.length, newCalls.length], [2, 2, 2]);
});

test('a delayed refresh cannot roll back a newer explicit exchange', async t => {
  const exchangeArrived = Promise.withResolvers();
  const release = Promise.withResolvers();
  const { client, key, runtime, controlCalls, newCalls } = await setup(t, {
    oldReply: (_, res) => json(res, 410, { code: 'sandbox_moved' }),
    refreshReply: async (res, { moved, count }) => {
      if (count === 2) {
        exchangeArrived.resolve();
        await release.promise;
        return json(res, 200, moved());
      }
      return json(res, 200, moved({ generation: 3, grantId: 'third-grant' }));
    },
  });
  const read = assert.rejects(runtime.downloadFile('/stale'), { code: 'unexpected_response' });
  await exchangeArrived.promise;
  try {
    const newest = await client.exchangeAccess(id, key, operations);
    assert.equal(newest.getBinding().generation, 3);
    assert.equal((await newest.downloadFile('/latest')).toString(), 'new host');
  } finally {
    release.resolve();
  }
  await read;
  assert.equal(runtime.getBinding().generation, 1);
  assert.deepEqual([controlCalls.length, newCalls.length], [3, 1]);
});

for (const [status, code] of [[410, 'lease_expired'], [409, 'sandbox_moved']]) {
  test(`a mutation answered with ${status} ${code} is never replayed`, async t => {
    const { runtime, oldCalls, newCalls } = await setup(t, {
      oldReply: (_, res) => json(res, status, { code }),
    });
    await assert.rejects(runtime.exec({ argv: ['edit'] }), OutcomeUnknownError);
    assert.deepEqual([oldCalls.length, newCalls.length], [1, 0]);
  });
}

test('a pin refusal propagates after a read 404 and preserves uncertainty after a write 404', async t => {
  const { runtime, newCalls, target } = await setup(t, {
    pinNew: false, oldReply: (_, res) => json(res, 404, { code: 'not_found' }),
  });
  await assert.rejects(runtime.downloadFile('/missing'), error => error.options.runtimeOrigin === target.url);
  await assert.rejects(runtime.uploadFile('/out', Buffer.from('write')), error =>
    error instanceof OutcomeUnknownError && error.options.status === 404 &&
    error.reconnectError.options.runtimeOrigin === target.url);
  assert.equal(newCalls.length, 0);
});

for (const [status, code] of [[503, 'host_unreachable'], [403, 'scope_required'], [200, undefined]]) {
  test(`lookup reply ${status} preserves the original runtime error`, async t => {
    const { runtime } = await setup(t, {
      oldReply: (_, res) => json(res, 404, { code: 'not_found' }),
      refreshReply: res => json(res, status, code ? { error: { code } } : { origin: 'https://malformed.example' }),
    });
    await assert.rejects(runtime.downloadFile('/missing'), error =>
      error.code === 'not_found' && error.options.plane === 'data' &&
      error.reconnectError?.code === (code ?? 'unexpected_response'));
  });
}

test('a confirmed unchanged placement cools down 404 lookups, but a move or lost connection bypasses it', async t => {
  const { runtime, controlCalls } = await setup(t, {
    oldReply: (req, res, count) => {
      if (count >= 4) return req.socket.destroy();
      return json(res, 404, { code: count === 3 ? 'sandbox_moved' : 'not_found' });
    },
    refreshReply: (res, { count, initial, moved }) => json(res, 200, count === 4 ? moved() : initial()),
  });
  for (let n = 0; n < 2; n++) await assert.rejects(runtime.downloadFile('/missing'), { code: 'not_found' });
  assert.equal(controlCalls.length, 2);
  await assert.rejects(runtime.downloadFile('/moved'), { code: 'sandbox_moved' });
  assert.equal(controlCalls.length, 3);
  assert.equal((await runtime.downloadFile('/new')).toString(), 'new host');
  assert.equal(controlCalls.length, 4);
});

test('an unreachable old address triggers a lookup', async t => {
  const { runtime, old, controlCalls } = await setup(t);
  await old.close();
  assert.equal((await runtime.downloadFile('/fixture')).toString(), 'new host');
  assert.equal(controlCalls.length, 2);
});

test('a silent old address triggers a bounded lookup for the following call', async t => {
  const timeout = AbortSignal.timeout.bind(AbortSignal);
  t.mock.method(AbortSignal, 'timeout', ms => timeout(ms === 60_000 ? 300 : ms));
  const { runtime, oldCalls, controlCalls } = await setup(t, { oldReply: () => {} });
  await assert.rejects(runtime.downloadFile('/silent'), error => error.code === 'transport_error' &&
    error.options.transport === 'timeout');
  assert.equal((await runtime.downloadFile('/following')).toString(), 'new host');
  assert.deepEqual([oldCalls.length, controlCalls.length], [1, 2]);
});

test('a silent renewal preserves the SDK timeout error shape', async t => {
  const timeout = AbortSignal.timeout.bind(AbortSignal);
  t.mock.method(AbortSignal, 'timeout', ms => timeout(ms === 30_000 ? 300 : ms));
  const { runtime, controlCalls } = await setup(t, {
    oldReply: () => {},
    refreshReply: (res, { initial }) => json(res, 200, initial()),
  });
  await assert.rejects(runtime.renew(), error => error.code === 'transport_error' && error.options.transport === 'timeout');
  assert.equal(controlCalls.length, 2);
});

test('caller cancellation keeps the original abort diagnostic and does not look up a placement', async t => {
  const arrived = Promise.withResolvers();
  const abort = new AbortController();
  const { runtime, controlCalls } = await setup(t, { oldReply: () => arrived.resolve() });
  const command = assert.rejects(runtime.exec({ argv: ['write'] }, { signal: abort.signal }), error =>
    !(error instanceof OutcomeUnknownError) && error.code === 'transport_error' && error.options.transport === 'aborted');
  await arrived.promise;
  abort.abort();
  await command;
  assert.equal(controlCalls.length, 1);
});

test('an access handle stops looking up a sandbox after a confirmed delete', async t => {
  const { runtime, client, controlCalls, newCalls } = await setup(t, {
    oldReply: (_, res) => json(res, 404, { code: 'not_found' }),
  });
  await client.deleteSandbox(id);
  await assert.rejects(runtime.downloadFile('/deleted'), { code: 'not_found' });
  assert.deepEqual([controlCalls.length, newCalls.length], [1, 0]);
});

test('a lookup started before a later send is not reused for that send', async t => {
  const lookingUp = Promise.withResolvers();
  const secondArrived = Promise.withResolvers();
  const release = Promise.withResolvers();
  const { runtime, controlCalls } = await setup(t, {
    oldReply: (_, res, count) => {
      if (count === 2) secondArrived.resolve();
      return json(res, 410, { code: 'sandbox_moved' });
    },
    refreshReply: async (res, { count, initial, moved }) => {
      if (count === 2) {
        lookingUp.resolve();
        await release.promise;
        return json(res, 200, initial());
      }
      return json(res, 200, moved());
    },
  });
  const first = assert.rejects(runtime.downloadFile('/first'), { code: 'sandbox_moved' });
  await lookingUp.promise;
  const second = runtime.downloadFile('/second');
  await secondArrived.promise;
  release.resolve();
  await first;
  assert.equal((await second).toString(), 'new host');
  assert.equal(controlCalls.length, 3);
});

test('a legacy binding learns its generation from renewal and refuses older placements', async t => {
  let renewedGeneration = 3;
  const { runtime, client, key } = await setup(t, {
    startWithOpen: true,
    oldReply: (req, res, _, { issued, nonce, origin }) => {
      if (req.url.endsWith('session-challenges')) {
        return json(res, 200, { nonce, expires_at: new Date(Date.now() + 30_000).toISOString() }, { 'DPoP-Nonce': nonce });
      }
      return json(res, 200, issued({ origin, generation: renewedGeneration, grantId: 'old-grant' }));
    },
    refreshReply: (res, { moved }) => json(res, 200, moved({ generation: 2 })),
  });
  assert.equal(runtime.getBinding().generation, undefined);
  await assert.rejects(client.exchangeAccess(id, key, operations), { code: 'unexpected_response' });
  await runtime.renew();
  assert.equal(runtime.getBinding().generation, 3);
  await assert.rejects(client.exchangeAccess(id, key, operations), { code: 'unexpected_response' });
  renewedGeneration = 2;
  await assert.rejects(runtime.renew(), { code: 'unexpected_response' });
});

test('deleting a sandbox during lookup prevents a late grant from being installed', async t => {
  const lookingUp = Promise.withResolvers();
  const release = Promise.withResolvers();
  const { runtime, client, old, newCalls } = await setup(t, {
    oldReply: (_, res) => json(res, 410, { code: 'sandbox_moved' }),
    refreshReply: async (res, { moved }) => {
      lookingUp.resolve();
      await release.promise;
      return json(res, 200, moved());
    },
  });
  const read = assert.rejects(runtime.downloadFile('/deleted'), { code: 'sandbox_moved' });
  await lookingUp.promise;
  try {
    await client.deleteSandbox(id);
  } finally {
    release.resolve();
  }
  await read;
  assert.equal(runtime.origin, old.url);
  assert.equal(newCalls.length, 0);
});

for (const [status, code] of [[404, 'not_found'], [410, 'lease_expired']]) {
  test(`failed lookup cools down file reads with ${code} but a command still observes a move`, async t => {
    const { runtime, controlCalls, newCalls } = await setup(t, {
      oldReply: (_, res) => json(res, status, { code }),
      refreshReply: (res, { count, moved }) => count === 2
        ? json(res, 403, { error: { code: 'scope_required' } }) : json(res, 200, moved()),
    });
    await assert.rejects(runtime.downloadFile('/first'), error => error.code === code &&
      error.reconnectError?.code === 'scope_required');
    await assert.rejects(runtime.downloadFile('/second'), { code });
    assert.equal(controlCalls.length, 2);
    await assert.rejects(runtime.exec({ argv: ['edit'] }), OutcomeUnknownError);
    assert.equal(controlCalls.length, 3);
    assert.equal(newCalls.length, 0);
  });
}

test('renewal bypasses a file-read quiet period', async t => {
  const { runtime, controlCalls } = await setup(t, {
    oldReply: (_, res) => json(res, 404, { code: 'not_found' }),
    refreshReply: (res, { count, initial, moved }) => json(res, 200, count === 2 ? initial() : moved()),
  });
  await assert.rejects(runtime.downloadFile('/missing'), { code: 'not_found' });
  await runtime.renew();
  assert.equal(runtime.getBinding().generation, 2);
  assert.equal(controlCalls.length, 3);
});

for (const [kind, waitMs] of [['missing', 2000], ['connection', 10_000]]) {
  test(`the ${kind} lookup wait starts at the failure and is bounded`, async t => {
    const calls = [];
    const entered = Promise.withResolvers();
    const timeout = AbortSignal.timeout.bind(AbortSignal);
    t.mock.method(AbortSignal, 'timeout', ms => {
      calls.push(ms);
      return timeout(ms === waitMs ? 100 : ms === 30_000 ? 800 : ms);
    });
    const { runtime, controlCalls } = await setup(t, {
      oldReply: (req, res) => kind === 'missing' ? json(res, 404, { code: 'not_found' }) : req.socket.destroy(),
      refreshReply: () => entered.resolve(),
    });
    const checked = assert.rejects(runtime.downloadFile('/one'), error =>
      error.code === (kind === 'missing' ? 'not_found' : 'transport_error') &&
      error.reconnectError?.options.transport === 'timeout');
    await entered.promise;
    assert(calls.includes(waitMs));
    await checked;
    if (kind === 'missing') {
      await assert.rejects(runtime.downloadFile('/two'), { code: 'not_found' });
      assert.equal(controlCalls.length, 2);
    }
  });
}

for (const operation of ['read', 'exec', 'renew']) {
  test(`cancellation during ${operation} lookup preserves the runtime failure`, async t => {
    const entered = Promise.withResolvers();
    const caller = new AbortController();
    const { runtime } = await setup(t, {
      oldReply: (_, res) => json(res, 404, { code: 'not_found' }),
      refreshReply: () => entered.resolve(),
    });
    const call = operation === 'read' ? runtime.downloadFile('/missing', { signal: caller.signal })
      : operation === 'exec' ? runtime.exec({ argv: ['write'] }, { signal: caller.signal })
        : runtime.renew({ signal: caller.signal });
    const checked = assert.rejects(call, error => operation === 'exec'
      ? error instanceof OutcomeUnknownError && error.options.status === 404
      : error.code === 'not_found' && error.options.status === 404);
    await entered.promise;
    caller.abort();
    await checked;
  });
}

test('closing a client aborts a hung placement lookup', async t => {
  const entered = Promise.withResolvers();
  const disconnected = Promise.withResolvers();
  const { closeClient, runtime } = await setup(t, {
    oldReply: (_, res) => json(res, 404, { code: 'not_found' }),
    refreshReply: res => {
      res.on('close', disconnected.resolve);
      entered.resolve();
    },
  });
  const checked = assert.rejects(runtime.downloadFile('/missing'), { code: 'not_found' });
  await entered.promise;
  await Promise.race([
    Promise.all([closeClient(), disconnected.promise]),
    sleep(1500).then(() => { throw new Error('Close left the lookup connected'); }),
  ]);
  await checked;
});

test('a connection failure starts a fresh lookup after an earlier unchanged result finished', async t => {
  const arrived = Promise.withResolvers();
  const release = Promise.withResolvers();
  const { runtime, controlCalls } = await setup(t, {
    oldReply: async (req, res) => {
      if (new URL(req.url, 'https://fixture.test').searchParams.get('path') === '/slow') {
        arrived.resolve();
        await release.promise;
        return req.socket.destroy();
      }
      return json(res, 404, { code: 'not_found' });
    },
    refreshReply: (res, { count, initial, moved }) => json(res, 200, count === 2 ? initial() : moved()),
  });
  const slow = runtime.downloadFile('/slow');
  await arrived.promise;
  await assert.rejects(runtime.downloadFile('/missing'), { code: 'not_found' });
  release.resolve();
  assert.equal((await slow).toString(), 'new host');
  assert.equal(controlCalls.length, 3);
});

for (const operation of ['exec', 'upload']) {
  test(`a connection refusal before ${operation} sends no request and can follow a move`, async t => {
    const { runtime, old, oldCalls, newCalls } = await setup(t);
    await old.close();
    if (operation === 'exec') {
      assert.equal((await runtime.exec({ argv: ['edit'] })).stdout, 'new host');
    } else {
      await runtime.uploadFile('/file', Buffer.from('fixture'));
    }
    assert.equal(oldCalls.length, 0);
    assert.equal(newCalls.length, 1);
  });
}

test('a null renewal challenge reports a typed invalid-response error', async t => {
  const { runtime, controlCalls } = await setup(t, { oldReply: (_, res) => json(res, 200, null) });
  await assert.rejects(runtime.renew(), { name: 'PaperplanesError', code: 'unexpected_response' });
  assert.equal(controlCalls.length, 1);
});
