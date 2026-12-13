import { randomUUID } from 'node:crypto';
import { readFileSync, writeFileSync } from 'node:fs';
import { isDeepStrictEqual, parseArgs } from 'node:util';
import { setTimeout as sleep } from 'node:timers/promises';

const { values: options } = parseArgs({ options: {
  config: { type: 'string' }, out: { type: 'string' }, trials: { type: 'string', default: '10' },
  'approve-delete-created': { type: 'boolean' }, help: { type: 'boolean' },
} });
const usage = 'node bench/reliability/lease.mjs --config HOSTED.json --out LEASE.json [--trials 10] --approve-delete-created';
if (options.help) {
  console.log(usage);
  process.exit(0);
}

const trials = Number(options.trials);
if (!options.config || !options.out || !options['approve-delete-created'] ||
    !Number.isSafeInteger(trials) || trials < 1 || trials > 1000) throw new Error(usage);
const config = JSON.parse(readFileSync(options.config, 'utf8'));
if (typeof config.runtime_version !== 'string' || !/^v\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(config.runtime_version)) {
  throw new Error('Provide the installed runtime release in runtime_version');
}
const origin = new URL(config.management_url);
if (origin.protocol !== 'http:' || !['127.0.0.1', '[::1]'].includes(origin.hostname) ||
    origin.username || origin.password || origin.pathname !== '/' || origin.search || origin.hash) {
  throw new Error('Use the private hosted management listener on loopback or an SSH tunnel to it');
}
const scope = { account_id: config.account_id, host_id: config.host_id };
if (![...Object.values(scope), config.profile_revision].every((value) => typeof value === 'string' && value.length)) {
  throw new Error('Provide account_id, host_id and profile_revision for the dedicated fixture');
}
const lifecycle = readFileSync(config.lifecycle_token_file, 'utf8').trim();
const customerDelete = readFileSync(config.customer_delete_token_file, 'utf8').trim();
if (!lifecycle || !customerDelete || lifecycle === customerDelete) throw new Error('Use distinct scoped token files');

const runId = randomUUID();
const label = 'bench.reliability.run';
const results = [];
const budget = () => ({ deadline_ms: Date.now() + 8000, remaining_ms: 8000 });
let stopping = false;
for (const signal of ['SIGINT', 'SIGTERM']) process.on(signal, () => { stopping = true; });

async function request(path, payload, method = 'POST', token = lifecycle) {
  const reply = await fetch(new URL('/hosted/v1' + path, origin), {
    method, headers: { authorization: 'Bearer ' + token, 'content-type': 'application/json' },
    body: JSON.stringify(payload), signal: AbortSignal.timeout(9000), redirect: 'error',
  });
  if (!reply.ok) {
    await reply.body?.cancel();
    throw new Error(path + ' returned HTTP ' + reply.status);
  }
  return reply.json();
}

function exactTarget(sandbox) {
  const { target, metadata } = sandbox;
  if (target?.account_id !== scope.account_id || target?.host_id !== scope.host_id ||
      typeof target?.sandbox_id !== 'string' || !Number.isSafeInteger(target.generation) ||
      metadata?.[label] !== runId || Object.hasOwn(metadata, 'ppr.ignore')) {
    throw new Error('Hosted response did not identify a sandbox owned by this run');
  }
  return target;
}

async function reconcile(attempt) {
  for (let retry = 0; retry < 12; retry++) {
    const status = await request('/create-status', { attempt, fence_if_missing: true });
    if (status.state === 'ready') return exactTarget(status.sandbox);
    if (['rejected', 'failed', 'fenced_no_effect'].includes(status.state)) return;
    await sleep(1000);
  }
  throw new Error('Unresolved create ' + attempt.attempt_key);
}

async function remove(target) {
  const operation_id = randomUUID();
  const payload = { target, operation_id, originating_key_id: 'reliability-operator' };
  for (let retry = 0; retry < 3; retry++) {
    try {
      const deleted = await request('/sandboxes/delete', { ...payload, budget: budget() }, 'POST', customerDelete);
      if (deleted.state === 'absent' && deleted.operation_id === operation_id &&
          isDeepStrictEqual(deleted.target, target)) return;
      throw new Error('Hosted delete was not acknowledged for ' + target.sandbox_id);
    } catch (error) {
      if (retry === 2) throw error;
      await sleep(1000);
    }
  }
}

async function trial() {
  const operation_id = randomUUID();
  const attempt = { ...scope, operation_id, attempt_key: operation_id };
  const result = { attempt_key: operation_id, outcome: 'setup-failed' };
  results.push(result);
  let target;
  try {
    const created = await request('/sandboxes', { attempt, budget: budget(), profile_id: 'agent',
      profile_revision: config.profile_revision, timeout_seconds: 12, metadata: { [label]: runId } });
    if (created.state !== 'ready') throw new Error('Hosted create returned ' + created.state);
    const original = created.sandbox;
    target = exactTarget(original);
    result.sandbox_id = target.sandbox_id;
    const originalExpiry = Date.parse(original.lease.expires_at);
    const extendedExpiry = originalExpiry + 12_000;
    if (original.state !== 'running' || !Number.isFinite(originalExpiry) || originalExpiry <= Date.now() ||
        !(extendedExpiry <= Date.parse(original.lease.maximum_expires_at))) {
      throw new Error('Hosted fixture needs a live lease with at least 24 seconds of total allowance');
    }
    result.original_expires_ms = originalExpiry;
    result.original_revision = original.revision;
    const expires_at = new Date(extendedExpiry).toISOString();
    const mutation_id = randomUUID();
    result.outcome = 'failed';
    const at = performance.now();
    try {
      const patched = await request('/sandboxes', { target, budget: budget(), expires_at, mutation_id,
        expected_revision: original.revision }, 'PATCH');
      if (patched.state !== 'applied' || patched.mutation_id !== mutation_id ||
          !isDeepStrictEqual(exactTarget(patched.sandbox), target) || patched.sandbox.revision !== original.revision + 1 ||
          Date.parse(patched.sandbox.lease.expires_at) !== extendedExpiry) {
        throw new Error('Hosted patch did not acknowledge the requested lease and next revision');
      }
      result.extended_expires_ms = Date.parse(patched.sandbox.lease.expires_at);
      result.extended_revision = patched.sandbox.revision;
      result.extension_acknowledged_ms = Date.now();
    } finally {
      result.latency_ms = performance.now() - at;
    }
    await sleep(Math.max(0, originalExpiry + 750 - Date.now()));
    if (Date.now() >= extendedExpiry) throw new Error('Missed the observation window after the original expiry');
    const running = await request('/sandboxes/get', { target });
    if (running.state !== 'running' || Date.parse(running.lease.expires_at) !== extendedExpiry ||
        !isDeepStrictEqual(exactTarget(running), target)) throw new Error('Sandbox did not survive past the original expiry');
    result.running_observed_ms = Date.now();
    await sleep(Math.max(0, extendedExpiry + 750 - Date.now()));
    const expired = await request('/sandboxes/get', { target });
    if (expired.state !== 'expired' || !isDeepStrictEqual(exactTarget(expired), target)) {
      throw new Error('Sandbox did not expire at the extended cutoff');
    }
    result.expired_observed_ms = Date.now();
    result.outcome = 'ok';
  } catch (error) {
    result.error = error.message;
  } finally {
    try {
      target ??= await reconcile(attempt);
      if (target) {
        await remove(target);
        result.cleanup_acknowledged = true;
      }
    } catch (error) {
      result.cleanup_error = error.message;
      stopping = true;
    }
  }
}

const started_unix_ms = Date.now();
let error;
try {
  const inventory = await request('/sandboxes/list', { ...scope, limit: 1 });
  if (!Array.isArray(inventory.items) || inventory.items.length) throw new Error('Use an empty dedicated hosted fixture');
  for (let i = 0; i < trials && !stopping; i++) await trial();
} catch (cause) {
  error = cause.message;
}
const attempts = results.filter((trial) => trial.outcome !== 'setup-failed').length;
const success = results.filter((trial) => trial.outcome === 'ok').length;
writeFileSync(options.out, JSON.stringify({ run_id: runId, runtime_version: config.runtime_version,
  started_unix_ms, finished_unix_ms: Date.now(), trials, attempts, success,
  success_rate: attempts ? success / attempts : null, results, error }, null, 2) + '\n', { flag: 'wx' });
if (success !== trials || error || results.some((trial) => trial.cleanup_error)) process.exitCode = 1;
