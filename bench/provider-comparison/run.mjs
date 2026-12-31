import { createHash, pbkdf2Sync, randomBytes } from 'node:crypto';
import { appendFileSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { cpus, platform, release } from 'node:os';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { setTimeout as wait } from 'node:timers/promises';

import { summarize } from './summary.mjs';

const planned = { serial: 100, burst: 100, sleep: 5 };
const bytes = randomBytes(1024 * 1024);
const sha = data => createHash('sha256').update(data).digest('hex');
const script = readFileSync(new URL('./guest.cjs', import.meta.url));
const nodeVersion = /^v\d+\.\d+\.\d+$/;
const cpuDigest = pbkdf2Sync('paperplanes-bench', 'shared-cpu-task', 1_000_000, 32, 'sha256').toString('hex');
const diskDigest = '3975f20d3bb8b0acac57d3b59b22a0b321551414eaa57765718ace9d2c384aba';
const createBudgetMs = 120_000;
const sleepBudgetMs = 90_000;
const firstCommandMs = 15_000;

function env(name, pattern) {
  const value = process.env[name];
  if (!value || (pattern && !pattern.test(value))) throw new Error('Set ' + name);
  return value;
}

export function liveConfig(args, density = false) {
  const [provider, size, startMode, run, output] = args;
  if (args.length !== 5 || provider !== 'paperplanes' || !['small', 'standard'].includes(size) ||
      !['cold', 'warm'].includes(startMode) || !/^ppbench-[a-z0-9-]{8,48}$/.test(run ?? '') || !output) {
    throw new Error('Usage: node run.mjs paperplanes small|standard cold|warm ppbench-<unique-id> <output-dir>');
  }
  if (platform() !== 'linux') throw new Error('Use the dedicated Linux benchmark runner');
  const region = env('BENCH_REGION', /^us-(east|west)-[12]$/);
  const zone = env('BENCH_ZONE', new RegExp('^' + region + '[a-z]$'));
  if (process.env.BENCH_LIVE_APPROVED !== '1') throw new Error('Set BENCH_LIVE_APPROVED only after go and onboarding clearance');
  const instance = env('BENCH_RUNNER_TYPE', /^[cmr][0-9][a-z]*\.(large|xlarge|[0-9]+xlarge)$/);
  const host = env('BENCH_HOST_TYPE', /^(c8i\.(2|8)xlarge|c7i\.metal-24xl)$/);
  const imageFingerprints = env('BENCH_IMAGE_FINGERPRINTS', /^([a-f0-9]{64}:){3}[a-f0-9]{64}$/).split(':');
  return {
    provider, size, startMode, run, output, region, zone, host, instance, imageFingerprints,
    vcpus: size === 'small' ? 1 : 2,
    memoryMiB: density ? 2048 : size === 'small' ? 1024 : 4096,
    sleepObserver: env('BENCH_SLEEP_OBSERVER'),
    leaseSeconds: 600,
  };
}

export function failure(error) {
  // Provider diagnostics can include endpoints, identifiers and credentials.
  const status = error.status ?? error.statusCode ?? error.response?.status;
  const allowed = /^[a-z][a-z0-9_-]{1,55}$/i;
  return {
    type: allowed.test(error.name ?? '') ? error.name : 'Error',
    code: allowed.test(error.code ?? '') ? error.code : null,
    status: Number.isInteger(status) ? status : null,
    exitCode: Number.isInteger(error.exitCode) ? error.exitCode : null,
  };
}

export function reject(code, exitCode) {
  throw Object.assign(new Error(code), { code, exitCode });
}

export async function command(box, argv, timeoutMs = 20_000, signal) {
  const result = await box.run(argv, timeoutMs, signal);
  if (result.exit_code !== 0 || result.timed_out || result.guest_oom_kills > 0) {
    reject(result.timed_out ? 'guest_timeout' : result.guest_oom_kills > 0 ? 'guest_oom' : 'command_failed', result.exit_code);
  }
  return result.stdout.trim();
}

async function step(record, name, fn) {
  const started = performance.now();
  try {
    const value = await fn();
    record.metrics[name] = { ok: true, ms: performance.now() - started };
    return value;
  } catch (error) {
    record.metrics[name] = { ok: false, ms: performance.now() - started, error: failure(error) };
    throw error;
  }
}

export async function setupGuest(box, record, config, directory) {
  const main = directory + '/guest.cjs';
  await step(record, 'inspect', async () => {
    await command(box, ['/bin/mkdir', '-m', '700', directory]);
    await box.write(main, script);
    const details = JSON.parse(await command(box, ['node', main, 'inspect', directory]));
    record.guest = details;
    if (details.vcpus !== config.vcpus || details.memoryKiB > config.memoryMiB * 1024 ||
        details.memoryKiB < config.memoryMiB * 900) reject('guest_size_mismatch');
    if (details.fingerprints.join(':') !== config.imageFingerprints.join(':')) reject('image_mismatch');
    if (details.fsType === '1021994' || details.fsType === '858458f6') reject('memory_filesystem');
  });
  return main;
}

async function workload(box, record, directory, main) {
  const file = directory + '/transfer';
  await step(record, 'upload', () => box.write(file, bytes));
  await step(record, 'download', async () => {
    if (sha(await box.read(file)) !== sha(bytes)) reject('file_digest_mismatch');
  });
  await step(record, 'cpu', async () => {
    const result = JSON.parse(await command(box, ['node', main, 'cpu', '2'], 25_000));
    if (result.length !== 2 || result.some(value => value !== cpuDigest)) reject('cpu_result_mismatch');
  });
  await step(record, 'disk', async () => {
    const result = JSON.parse(await command(box, ['node', main, 'disk', directory], 25_000));
    if (result.bytes !== 64 * 1024 * 1024 || result.sha256 !== diskDigest) reject('disk_result_mismatch');
    record.disk = result;
  });
}

async function memoryWake(adapter, box, record, directory, main) {
  const socket = directory + '/memory.sock';
  const before = await adapter.counters();
  const state = await step(record, 'memorySetup', async () => {
    const value = JSON.parse(await command(box, ['node', main, 'memory-start', socket]));
    if (!/^[a-f0-9]{64}$/.test(value.nonce) || value.sequence !== 1) reject('memory_setup_failed');
    return value;
  });
  const asleep = await step(record, 'sleep', async () => {
    const start = performance.now();
    while (performance.now() - start < sleepBudgetMs) {
      const current = await adapter.counters();
      if (current.epoch !== before.epoch || current.wakes !== before.wakes ||
          current.sleeps < before.sleeps || current.sleeps > before.sleeps + 1) {
        reject('ambiguous_sleep_evidence');
      }
      if (current.sleeps === before.sleeps + 1) return current;
      await wait(1000);
    }
    reject('sleep_not_observed');
  });
  const nonceHash = await step(record, 'wake', async () => {
    const next = JSON.parse(await command(box, ['node', main, 'memory-read', socket], 25_000, AbortSignal.timeout(40_000)));
    if (next.nonce !== state.nonce || next.sequence !== state.sequence + 1) reject('memory_lost');
    return sha(next.nonce);
  });
  let after;
  try {
    after = await adapter.counters();
    if (after.epoch !== before.epoch || after.sleeps !== asleep.sleeps || after.wakes !== before.wakes + 1) {
      reject('ambiguous_wake_evidence');
    }
  } catch (error) {
    record.metrics.wake.ok = false;
    record.metrics.wake.error = failure(error);
    throw error;
  }
  record.sleepProof = { before, asleep, after, memorySha256: nonceHash, nextSequence: 2 };
}

async function sample(adapter, config, group, index, live, write) {
  const record = {
    kind: 'sample', group, index, startedAt: new Date().toISOString(),
    ok: false, usefulMs: 0, usableSandboxMs: 0, metrics: {},
  };
  const start = performance.now();
  let ready;
  let box;
  try {
    const deadline = AbortSignal.timeout(createBudgetMs);
    box = await step(record, 'create', () => adapter.create(group + '-' + index, deadline));
    live.set(box.id, { group, index });
    const version = await step(record, 'firstCommand', async () => {
      const version = await command(box, ['node', '-v'], firstCommandMs, deadline);
      if (!nodeVersion.test(version)) reject('unexpected_first_output');
      return version;
    });
    if (box.region !== config.region) reject('guest_region_mismatch');
    ready = performance.now();
    record.ttiMs = ready - start;
    record.nodeVersion = version;
    if (group !== 'burst') {
      const directory = '/var/tmp/ppbench';
      const main = await setupGuest(box, record, config, directory);
      if (group === 'serial') await workload(box, record, directory, main);
      if (group === 'sleep') await memoryWake(adapter, box, record, directory, main);
    }
    record.ok = true;
    record.usefulMs = ['firstCommand', 'upload', 'download', 'cpu', 'disk'].reduce(
      (sum, name) => sum + (record.metrics[name]?.ms ?? 0), 0,
    );
    record.usableSandboxMs = ready === undefined ? 0 : performance.now() - ready -
      (record.metrics.sleep?.ms ?? 0) - (record.metrics.wake?.ms ?? 0);
  } catch (error) {
    record.error = failure(error);
  } finally {
    record.elapsedMs = performance.now() - start;
    if (box && group === 'burst' && record.ok) live.get(box.id).readyAt = ready;
    if (box && group !== 'burst') await destroy(adapter, box.id, live, write);
    write(record);
  }
}

export async function destroy(adapter, id, live, write) {
  const { group, index, readyAt } = live.get(id);
  const sample = { group, index };
  const usableBurstMs = readyAt === undefined ? 0 : performance.now() - readyAt;
  try {
    await adapter.destroy(id);
    live.delete(id);
    write({ kind: 'delete', sample, ok: true, usableBurstMs });
  } catch (error) {
    write({ kind: 'delete', sample, ok: false, error: failure(error) });
  }
}

export async function sweep(adapter, config, live, write) {
  // Scope the fallback search to the unique SDK metadata value, including creates whose response was lost.
  for (let attempt = 1; attempt <= 4; attempt++) {
    try {
      for (const sandbox of await adapter.list()) {
        if (sandbox.metadata?.ppbench === config.run) live.set(sandbox.id, { group: 'sweep' });
      }
      for (const id of live.keys()) await destroy(adapter, id, live, write);
      const remaining = (await adapter.list()).filter(sandbox => sandbox.metadata?.ppbench === config.run).length;
      write({ kind: 'cleanup', attempt, remaining, tracked: live.size });
      if (remaining === 0 && live.size === 0) return true;
    } catch (error) {
      write({ kind: 'cleanup', attempt, error: failure(error) });
    }
    if (attempt < 4) await wait(2000);
  }
  return false;
}

export async function waitForEmpty(adapter) {
  for (let attempt = 0; attempt < 8; attempt++) {
    if (!(await adapter.list()).length) return;
    if (attempt < 7) await wait(2000);
  }
  reject('sandbox_cleanup_pending');
}

async function main() {
  const args = process.argv.slice(2);
  if (args.length === 1 && args[0] === '--dry') {
    console.log(JSON.stringify({ planned, sdk: '@paperplanes/sdk@0.3.1', payloadBytes: bytes.length, guestSha256: sha(script) }));
    return;
  }
  const config = liveConfig(args);
  const { paperplanes } = await import('./paperplanes.mjs');
  const adapter = paperplanes(config);
  const out = resolve(config.output);
  mkdirSync(out, { mode: 0o700 });
  const raw = resolve(out, 'raw.jsonl');
  writeFileSync(raw, '', { flag: 'wx', mode: 0o600 });
  const write = row => appendFileSync(raw, JSON.stringify(row) + '\n');
  const live = new Map();
  let interrupted = false;
  for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) process.on(signal, () => { interrupted = true; });
  try {
    write({
      kind: 'config', provider: config.provider, size: config.size, startMode: config.startMode,
      run: config.run, profile: adapter.profile, host: config.host, instance: config.instance,
      region: config.region, zone: config.zone, vcpus: config.vcpus, memoryMiB: config.memoryMiB,
      planned, imageFingerprints: config.imageFingerprints, guestSha256: sha(script), payloadSha256: sha(bytes),
      runner: { node: process.version, linux: release(), cpus: cpus().length, cpuModel: cpus()[0]?.model },
      startedAt: new Date().toISOString(),
    });
    if ((await adapter.list()).length) reject('test_account_not_empty');
    await adapter.counters();
    for (let index = 1; index <= planned.serial && !interrupted; index++) {
      await sample(adapter, config, 'serial', index, live, write);
      // No later serial request can overlap an unresolved live sandbox.
      if (live.size > 0) reject('serial_cleanup_pending');
      await waitForEmpty(adapter);
    }
    if (!interrupted) {
      const burstStart = performance.now();
      await Promise.all(Array.from({ length: planned.burst }, (_, index) =>
        sample(adapter, config, 'burst', index + 1, live, write)));
      write({ kind: 'burst', wallMs: performance.now() - burstStart });
      for (const id of live.keys()) await destroy(adapter, id, live, write);
    }
    if (!interrupted && !(await sweep(adapter, config, live, write))) reject('pre_sleep_cleanup_pending');
    for (let index = 1; index <= planned.sleep && !interrupted; index++) {
      if ((await adapter.list()).length) reject('sleep_host_not_empty');
      await sample(adapter, config, 'sleep', index, live, write);
    }
  } catch (error) {
    write({ kind: 'run-error', error: failure(error) });
    console.error('Run stopped. See raw.jsonl for the recorded error.');
  } finally {
    const clean = await sweep(adapter, config, live, write);
    await adapter.close();
    const result = summarize(raw);
    writeFileSync(resolve(out, 'summary.json'), JSON.stringify(result, null, 2) + '\n', { mode: 0o600 });
    if (interrupted || !clean || !result.completed || result.failures || result.cleanupFailures) process.exitCode = 1;
  }
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  main().catch(error => {
    // Usage errors are generated locally. SDK errors are handled inside main.
    if (error.message?.startsWith('Set ') || error.message?.startsWith('Usage: ')) console.error(error.message);
    else console.error('Benchmark could not start or finish.', failure(error));
    process.exitCode = 1;
  });
}
