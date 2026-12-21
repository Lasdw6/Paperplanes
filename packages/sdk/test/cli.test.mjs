import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { chmod, mkdtemp, readFile, rm, stat, writeFile, mkdir } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';
const { Sandbox, DpopKey } = await import(process.env.PP_SDK_TEST_PACKAGE ?? '@paperplanes/sdk');
import { accountKey, bytes, credential, json, jsonBody, keyPair, listen, proof, tlsFixture } from './helpers.mjs';
import { startRuntime } from './runtime-harness.mjs';

const bin = process.env.PP_CLI_TEST_BIN ?? fileURLToPath(new URL('../dist/cli.js', import.meta.url));
const key = accountKey('cli-work');
const deleteKey = accountKey('cli-delete');
const binary = process.env.PP_SDK_RUNTIME;
const live = process.env.PP_CLI_LIVE === '1';
const fake = Boolean(binary && !live);
const operations = ['exec', 'files:read', 'files:write'];

async function cliHarness(t) {
  const dir = await mkdtemp(join(tmpdir(), 'paperplanes-cli-'));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const env = { ...process.env, XDG_CONFIG_HOME: dir, XDG_STATE_HOME: dir, APPDATA: dir, LOCALAPPDATA: dir, PAPERPLANES_ALLOW_INSECURE_LOOPBACK: '1' };
  for (const name of ['API_KEY', 'DELETE_KEY', 'BASE_URL', 'PROFILE', 'RUNTIME_ORIGIN', 'RUNTIME_CA_FILE']) {
    delete env['PAPERPLANES_' + name];
  }
  function call(args, { input = '', override = {}, processStarted } = {}) {
    return new Promise((resolve, reject) => {
      const child = spawn(process.execPath, [bin, ...args], { cwd: dir, env: { ...env, ...override } });
      const out = [];
      const err = [];
      child.stdin.on('error', reject);
      child.stdin.end(input);
      child.stdout.on('data', chunk => out.push(chunk));
      child.stderr.on('data', chunk => err.push(chunk));
      child.on('error', reject);
      child.on('close', code => resolve({ code, stdout: Buffer.concat(out).toString(), stderr: Buffer.concat(err).toString() }));
      processStarted?.(child);
    });
  }
  return { dir, call, configPath: join(dir, 'paperplanes', 'config.json') };
}

async function apiFixture(t) {
  const target = binary && await startRuntime(t, { binary, fake });
  const tls = target ? target.tls : await tlsFixture(t);
  const signer = target?.signer ?? keyPair();
  const signerId = target?.signerId ?? 'test-signer';
  const enrollment = target?.enrollment ?? {};
  const issuer = target?.issuer ?? 'mock-issuer';
  const attempts = new Map();
  const resources = new Map();
  const operationsById = new Map();
  const usedProofs = new Set();
  const runtime = target?.runtime;
  const budget = () => ({ deadline_ms: Date.now() + 25_000, remaining_ms: 25_000 });
  const data = target?.data ?? await listen(t, async (req, res) => {
    const url = new URL(req.url, data.url);
    const [id, route] = url.pathname.split('/').slice(4);
    const state = resources.get(id);
    assert(state);
    if (route === 'session-challenges') {
      assert.deepEqual(await jsonBody(req), { grant_id: state.grant });
      return json(res, 200, { nonce: 'cli-nonce', expires_at: new Date(Date.now() + 30_000).toISOString() }, {
        'DPoP-Nonce': 'cli-nonce',
      });
    }
    if (route === 'sessions') {
      assert.equal(proof(req, data.url + url.pathname, usedProofs, undefined, 'cli-nonce'), state.jkt);
      return json(res, 200, issue(state));
    }
    assert.equal(req.headers.authorization, 'DPoP ' + state.token);
    assert.equal(proof(req, data.url + url.pathname, usedProofs, state.token), state.jkt);
    if (route === 'exec') {
      const { argv } = await jsonBody(req);
      if (argv[0] === 'ppr-fixture-wait') {
        onExec?.();
        return;
      }
      assert.deepEqual(argv, ['/bin/sh', '-c', 'printf guest-out; printf guest-err >&2; exit 7']);
      return json(res, 200, { exit_code: 7, stdout: 'guest-out', stderr: 'guest-err' });
    }
    assert.equal(route, 'files');
    if (req.method === 'PUT') {
      state.file = await bytes(req);
      return res.writeHead(204).end();
    }
    assert.equal(req.method, 'GET');
    return res.writeHead(200).end(state.file);
  }, tls);
  function issue(state) {
    const { sandbox_id: id, generation } = state.observation.target;
    const token = credential(signer.privateKey, { typ: 'pp-bootstrap+jwt', alg: 'ES256', kid: signerId }, {
      iss: issuer, aud: 'paperplanes.runtime.data.v1', ...enrollment, sub: id, generation,
      grant_id: state.grant, operations, cnf: { jkt: state.jkt },
    }, 45);
    state.token = token.access_token;
    return token;
  }
  function display(state) {
    const observation = state.observation;
    return {
      id: observation.target.sandbox_id, state: observation.state, profile_id: 'agent',
      workload_id: null, region: 'test', metadata: {}, stale: false, created_at: observation.lease.ready_at,
      observed_at: observation.observed_at, expires_at: observation.lease.expires_at, data_origin: data.url,
    };
  }
  function accepted(res, op, resource) {
    operationsById.set(op, resource);
    return json(res, 202, { id: op, state: 'pending' }, { Location: '/v1/operations/' + op, 'Retry-After': '0' });
  }
  let onExec;
  let failCleanup = false;
  const control = await listen(t, async (req, res) => {
    assert.match(req.headers['user-agent'], /^paperplanes-sdk\/\d+\.\d+\.\d+$/);
    const url = new URL(req.url, control.url);
    const [route, id, subresource] = url.pathname.split('/').slice(2);
    const op = route === 'operations' && operationsById.get(id);
    assert.equal(req.headers.authorization, 'Bearer ' + (req.method === 'DELETE' || op?.deletion ? deleteKey : key));
    if (op) return json(res, 200, { id, state: 'succeeded', resource_id: op.id });
    if (route === 'profiles') return json(res, 200, { items: [{
      id: 'agent', resource_class: 'agent', data_operations: operations, binding_tier: 'hosted',
      lease_policy: { default_seconds: 60, maximum_seconds: 300 },
    }], next_cursor: null });
    assert.equal(route, 'sandboxes');
    if (!id && req.method === 'GET') return json(res, 200, { items: [...resources.values()].map(display), next_cursor: null });
    if (req.method === 'POST' && subresource === 'access-tokens') {
      const state = resources.get(id);
      assert(state);
      assert.deepEqual(await jsonBody(req), { operations });
      assert.equal(proof(req, control.url + req.url, usedProofs), state.jkt);
      return json(res, 200, { ...issue(state), origin: data.url });
    }
    if (req.method === 'POST') {
      assert.equal(id, undefined);
      const input = await jsonBody(req);
      const jkt = proof(req, control.url + req.url, usedProofs);
      assert.equal(input.access.key_thumbprint, jkt);
      const attemptKey = req.headers['idempotency-key'];
      let state = attempts.get(attemptKey);
      if (state) {
        assert.equal(state.jkt, jkt);
        assert.deepEqual(input, state.input);
        return json(res, 201, { ...display(state), data: { ...issue(state), origin: data.url } }, { ETag: '"1"' });
      }
      const op = 'op_' + randomUUID();
      const grant = randomUUID();
      const now = Date.now();
      const observation = runtime ? await runtime('sandboxes', 'POST', 'lifecycle', {
        attempt: { ...enrollment, operation_id: op, attempt_key: attemptKey }, budget: budget(),
        profile_id: input.profile_id, profile_revision: 'rev-1', timeout_seconds: input.timeout_seconds, metadata: {},
        binding: { grant_id: grant, originating_key_id: 'work-key', operations, client_key_thumbprint: jkt },
      }).then(outcome => {
        assert.equal(outcome.state, 'ready', JSON.stringify(outcome));
        return outcome.sandbox;
      }) : {
        target: { sandbox_id: randomUUID(), generation: 1 }, revision: 1, state: 'running',
        observed_at: new Date(now).toISOString(),
        lease: { ready_at: new Date(now).toISOString(), expires_at: new Date(now + 60_000).toISOString() },
      };
      state = { observation, grant, jkt, input };
      attempts.set(attemptKey, state);
      resources.set(observation.target.sandbox_id, state);
      return accepted(res, op, { id: observation.target.sandbox_id });
    }
    const state = resources.get(id);
    if (!state) return json(res, 404, { error: { code: 'not_found' } });
    const { target: sandboxTarget } = state.observation;
    if (req.method === 'GET') {
      return json(res, 200, display(state), { ETag: '"' + state.observation.revision + '"' });
    }
    const opId = 'op_' + randomUUID();
    if (req.method === 'PATCH') {
      const { expires_at } = await jsonBody(req);
      const expected_revision = state.observation.revision;
      assert.equal(req.headers['if-match'], '"' + expected_revision + '"');
      if (runtime) {
        const result = await runtime('sandboxes', 'PATCH', 'lifecycle', {
          target: sandboxTarget, budget: budget(), expires_at, expected_revision, mutation_id: randomUUID(),
        });
        assert.equal(result.state, 'applied', JSON.stringify(result));
        state.observation = result.sandbox;
      } else {
        state.observation.lease.expires_at = expires_at;
        state.observation.revision++;
      }
      return accepted(res, opId, { id });
    }
    assert.equal(req.method, 'DELETE');
    if (failCleanup) return json(res, 503, { error: { code: 'service_unavailable' } });
    if (runtime) {
      const result = await runtime('sandboxes/delete', 'POST', 'customer-delete', {
        target: sandboxTarget, budget: budget(), operation_id: opId, originating_key_id: 'delete-key',
      });
      assert.equal(result.state, 'absent', JSON.stringify(result));
    }
    resources.delete(id);
    return accepted(res, opId, { id, deletion: true });
  });
  return {
    data, tls, baseUrl: control.url + '/v1', resources, attempts,
    onExec: callback => { onExec = callback; }, failCleanup: value => { failCleanup = value; },
  };
}

test('the built CLI keeps config, pins, recovery and access across processes', { timeout: 150_000 }, async t => {
  const { call, dir, configPath } = await cliHarness(t);
  const api = await apiFixture(t);
  const opts = ['--json'];
  const ok = async (args, options) => {
    const result = await call([...opts, ...args], options);
    assert.equal(result.code, 0, result.stderr);
    assert.equal(result.stderr, '');
    return JSON.parse(result.stdout);
  };
  assert.match((await ok(['version'])).version, /^\d+\.\d+\.\d+$/);
  assert.deepEqual(await ok(['login', '--key-stdin', '--base-url', api.baseUrl], { input: key + '\n' }), {
    configured: true, baseUrl: api.baseUrl,
  });
  assert.deepEqual(await ok(['login', '--delete', '--key-stdin'], { input: deleteKey + '\n' }), {
    configured: true, baseUrl: api.baseUrl,
  });
  assert.deepEqual(await ok(['whoami']), { baseUrl: api.baseUrl, keySource: 'config', deleteKeySource: 'config', runtimeOrigins: [] });
  if (process.platform !== 'win32') assert.equal((await stat(configPath)).mode & 0o777, 0o600);
  assert.deepEqual(await ok(['pin', 'https://other.example']), { origin: 'https://other.example', customCa: false });
  const create = await call(['--json', 'create', '--profile', 'agent', '--lease', '60s']);
  assert.equal(create.code, 3, create.stderr);
  assert.match(JSON.parse(create.stderr).error.message, /ppr pin/);
  assert(create.stderr.includes(api.data.url));
  assert.equal(api.attempts.size, 1);
  assert.equal((await call(['create', '--profile', 'agent'])).code, 2);
  assert.equal(api.attempts.size, 1);
  const ca = join(dir, 'runtime.pem');
  await writeFile(ca, api.tls.cert);
  assert.deepEqual(await ok(['pin', api.data.url, '--ca', ca]), { origin: api.data.url, customCa: true });
  assert.equal((await call(['pin', api.data.url])).code, 2);
  const { sandbox, etag } = await ok(['create', '--resume']);
  assert.equal(etag, '"1"');
  assert.equal(api.attempts.size, 1);
  assert.deepEqual(await ok(['ls']), { items: [sandbox], next_cursor: null });
  assert.deepEqual(await ok(['info', sandbox.id]), { sandbox, etag });
  assert.equal((await ok(['profiles'])).items[0].id, 'agent');
  const exec = ['/bin/sh', '-c', 'printf guest-out; printf guest-err >&2; exit 7'];
  const isolated = await call(['exec', sandbox.id, '--', ...exec], {
    override: { PAPERPLANES_API_KEY: accountKey('different', 'other-account') },
  });
  assert.equal(isolated.code, 2);
  assert.match(isolated.stderr, /original binding/);
  const result = await call(['exec', sandbox.id, '--', ...exec]);
  const upload = join(dir, 'upload.bin');
  const download = join(dir, 'download.bin');
  const payload = Buffer.from([0, 1, 255]);
  await writeFile(upload, payload);
  const remote = sandbox.id + ':/tmp/file &?.bin';
  if (fake) {
    assert.equal(result.code, 3, result.stderr);
    assert.match(result.stderr, /could not return a guest result/);
    for (const pair of [[upload, remote], [remote, download]]) {
      const copy = await call(['--json', 'cp', ...pair]);
      assert.equal(copy.code, 3, copy.stderr);
      assert.equal(JSON.parse(copy.stderr).error.code, 'result_unavailable');
    }
  } else {
    assert.deepEqual(result, { code: 7, stdout: 'guest-out', stderr: 'guest-err' });
    const guest = await call(['exec', '--json', sandbox.id, '--', ...exec]);
    assert.equal(guest.code, 7);
    const { guest_oom_kills, ...output } = JSON.parse(guest.stdout);
    assert.deepEqual(output, { exit_code: 7, stdout: 'guest-out', stderr: 'guest-err' });
    assert.equal(guest.stderr, '');
    assert.deepEqual(await ok(['cp', upload, remote]), { bytes: payload.length });
    assert.deepEqual(await ok(['cp', remote, download]), { bytes: payload.length });
    assert.deepEqual(await readFile(download), payload);
  }
  await writeFile(upload, Buffer.alloc(1024 * 1024 + 1));
  const oversized = await call(['cp', upload, remote]);
  assert.equal(oversized.code, 2, oversized.stderr);
  assert.match(oversized.stderr, /1 MiB/);
  assert.deepEqual(await ok(['extend', sandbox.id, '15s']), { state: 'confirmed', id: sandbox.id });
  assert.equal(Date.parse((await ok(['get', sandbox.id])).sandbox.expires_at), Date.parse(sandbox.expires_at) + 15_000);
  assert.deepEqual(await ok(['rm', sandbox.id]), { deleted: [sandbox.id] });
  const removed = await call(['exec', sandbox.id, '--', ...exec]);
  assert.equal(removed.code, 2);
  assert.match(removed.stderr, /original binding/);
  assert.deepEqual(await ok(['list']), { items: [], next_cursor: null });

  const run = await call(['run', '--json', '--profile', 'agent', '--lease', '60s', '--', ...exec]);
  assert.equal(run.code, fake ? 3 : 7, run.stderr);
  assert.equal(api.resources.size, 0);
  if (!fake) {
    assert.deepEqual(Object.keys(JSON.parse(run.stdout)).slice(0, 4), ['sandboxId', 'exit_code', 'stdout', 'stderr']);
    api.failCleanup(true);
    const badCleanup = await call(['run', '--json', '--profile', 'agent', '--', ...exec]);
    assert.equal(badCleanup.code, 7, badCleanup.stderr);
    const failed = JSON.parse(badCleanup.stderr).error;
    assert.equal(failed.cleanupFailed, true);
    assert.equal(failed.sandboxId, JSON.parse(badCleanup.stdout).sandboxId);
    api.failCleanup(false);
    await ok(['rm', failed.sandboxId]);
  }
  if (!binary && process.platform !== 'win32') {
    let child;
    api.onExec(() => child.kill('SIGINT'));
    const cancelled = await call(['--json', 'run', '--profile', 'agent', '--', 'ppr-fixture-wait'], {
      processStarted: process => { child = process; },
    });
    assert.equal(cancelled.code, 130, cancelled.stderr);
    assert.equal(api.resources.size, 0);
  }
  assert.deepEqual(await ok(['logout']), { configured: false });
});

test('config migrates legacy fields, preserves additions, and refuses newer schemas', async t => {
  const { call, dir, configPath } = await cliHarness(t);
  await mkdir(join(dir, 'paperplanes'), { mode: 0o700 });
  await writeFile(configPath, JSON.stringify({ schemaVersion: 0, extra: 'preserved', apiKey: key }), { mode: 0o600 });
  assert.equal((await call(['pin', 'https://example.test'])).code, 0);
  assert.equal(JSON.parse(await readFile(configPath)).extra, 'preserved');
  assert.equal(JSON.parse(await readFile(configPath)).schemaVersion, 1);
  const future = '{"schemaVersion":2,"new":"future"}';
  await writeFile(configPath, future);
  const failure = await call(['logout', '--json']);
  assert.equal(failure.code, 2);
  assert.match(JSON.parse(failure.stderr).error.message, /newer/);
  assert.equal(await readFile(configPath, 'utf8'), future);
  if (process.platform !== 'win32') {
    await chmod(configPath, 0o644);
    assert.match((await call(['whoami'])).stderr, /private file/);
  }
});

test('subprocesses preserve arbitrary argv and safely apply cwd and env', { skip: process.platform === 'win32' }, async () => {
  const { guestArgv } = await import(new URL('sandbox.js', pathToFileURL(bin)));
  assert.deepEqual(guestArgv('/program', ['--flag', "a'b\nc"], {}), ['/program', '--flag', "a'b\nc"]);
  const env = { SAMPLE: "-x; 'quotes'\n$(exit 99)", IFS: 'x' };
  const argv = guestArgv('/bin/sh', ['-c', 'printf "%s|%s|%s" "$PWD" "$SAMPLE" "$1"; exit 7', 'sh', '-arg'], {
    cwd: '/tmp', env,
  });
  const result = spawnSync(argv[0], argv.slice(1), { encoding: 'utf8' });
  assert.equal(result.status, 7, result.stderr);
  assert.equal(result.stdout, '/tmp|' + env.SAMPLE + '|-arg');
});

test('Sandbox convenience create, connect, guest result and explicit delete', { skip: Boolean(binary) }, async t => {
  const target = await apiFixture(t);
  const options = {
    apiKey: key, deleteKey, profileId: 'agent', baseUrl: target.baseUrl, allowInsecureLoopback: true,
    runtimeOrigins: { [target.data.url]: { ca: target.tls.cert } },
  };
  const original = await Sandbox.create({ ...options, key: await DpopKey.generate() });
  t.after(() => original.close());
  const reopened = await Sandbox.connect(original.id, { ...options, binding: original.getBinding() });
  t.after(() => reopened.close());
  const result = await reopened.run('/bin/sh', ['-c', 'printf guest-out; printf guest-err >&2; exit 7']);
  assert.equal(result.exit_code, 7);
  const exchanged = await Sandbox.connect(original.id, { ...options, key: original.getBinding().key });
  t.after(() => exchanged.close());
  assert.equal((await exchanged.run('/bin/sh', ['-c', 'printf guest-out; printf guest-err >&2; exit 7'])).exit_code, 7);
  await reopened.kill();
  assert.equal(target.resources.size, 0);
});
