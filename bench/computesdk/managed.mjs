import { createHash, randomBytes } from 'node:crypto';
import { writeFileSync, renameSync } from 'node:fs';
import { cpus, platform, release } from 'node:os';
import { setTimeout as sleep } from 'node:timers/promises';

import { Daytona } from '@daytonaio/sdk';
import { Sandbox } from 'e2b';
import { workloads } from '../density/workloads.mjs';

const [provider, run, burstArg, holdArg, output] = process.argv.slice(2);
const burstSize = Number(burstArg);
const holdSize = Number(holdArg);
if (!['e2b', 'daytona'].includes(provider) || !/^ppbench-[a-z0-9-]+$/.test(run ?? '') ||
    !output || !Number.isInteger(burstSize) || burstSize < 1 || burstSize > 100 ||
    !Number.isInteger(holdSize) || holdSize < 0 || holdSize > 10) {
  throw new Error('Usage: node managed.mjs <e2b|daytona> <ppbench-run-id> <burst-size> <hold-size|0> <output.json>');
}

const isE2B = provider === 'e2b';
const mode = process.env.PP_MEASURE_MODE ?? 'all';
if (!['all', 'hold', 'lifecycle'].includes(mode)) throw new Error('Unknown PP_MEASURE_MODE');
const keyName = isE2B ? 'E2B_API_KEY' : 'DAYTONA_API_KEY';
if (!process.env[keyName]) throw new Error('Missing environment variable ' + keyName);
const e2bTemplate = process.env.PP_E2B_TEMPLATE ?? 'ppr-scry-compiler-x86-64';
const smallHold = !isE2B && process.env.PP_DAYTONA_SMALL_HOLD === '1';
const daytona = isE2B ? null : new Daytona({ apiUrl: 'https://app.daytona.io/api', target: 'us' });
const select = { ppbench: run };
const sandboxTimeout = { requestTimeoutMs: 120_000 };
const requestTimeout = { requestTimeoutMs: 30_000 };
const ioTimeout = { requestTimeoutMs: 120_000 };
const durationMs = 30 * 60_000;
const records = {
  provider, run, startedAt: new Date().toISOString(),
  runner: {
    instance: process.env.PP_RUNNER_INSTANCE_TYPE, region: process.env.PP_RUNNER_REGION,
    availabilityZone: process.env.PP_RUNNER_AZ, node: process.version,
    logicalCpus: cpus().length, cpuModel: cpus()[0].model, platform: platform(), kernel: release(),
  },
  configuration: {
    mode, burstSize, holdSize, durationMs, burstCommand: 'node -v', execCommand: 'true', warmExecCount: 200,
    template: isE2B ? e2bTemplate : 'daytona-medium', holdTemplate: smallHold ? 'daytona-small' : null,
  },
  errors: [], cleanup: { deletions: [], sweeps: [] },
  lifetimes: [],
};
const tracked = new Map();
const aliases = new Map();
let stopping = false;
let snapshotCreated = false;
for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) process.on(signal, () => { stopping = true; });

function save() {
  writeFileSync(output + '.tmp', JSON.stringify(records, null, 2) + '\n');
  renameSync(output + '.tmp', output);
}

function redact(value) {
  let text = String(value ?? '');
  for (const name of ['E2B_API_KEY', 'DAYTONA_API_KEY']) {
    if (process.env[name]) text = text.replaceAll(process.env[name], '[redacted]');
  }
  for (const [id, alias] of aliases) text = text.replaceAll(id, alias);
  return text.replace(/\b[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\b/gi, '[id]')
    .replace(/https?:\/\/[^\s"')]+/g, '[url]').slice(0, 1600);
}

function failure(error) {
  return {
    name: error.name,
    status: error.statusCode ?? error.response?.status ?? error.status ?? null,
    exitCode: error.exitCode ?? null,
    message: redact(error.message).split('\n')[0],
    ...(error.stderr ? { stderr: redact(error.stderr) } : {}),
  };
}

async function time(operation) {
  const start = performance.now();
  try {
    const value = await operation();
    return { ok: true, ms: performance.now() - start, value };
  } catch (error) {
    return { ok: false, ms: performance.now() - start, error: failure(error) };
  }
}

function checkStop() {
  if (stopping) throw new Error('Run interrupted');
}

function idOf(sandbox) {
  return isE2B ? sandbox.sandboxId : sandbox.id;
}

async function list(owned) {
  if (!isE2B) return Array.fromAsync(daytona.list(owned ? { labels: select } : {}));
  const paginator = Sandbox.list({
    query: { state: ['running', 'paused'], ...(owned ? { metadata: select } : {}) }, ...requestTimeout,
  });
  const result = [];
  while (paginator.hasNext) result.push(...await paginator.nextItems());
  return result;
}

async function create(sample, { seconds, ttl, hold = false } = {}) {
  checkStop();
  const requestedAt = new Date().toISOString();
  const sandbox = isE2B
    ? await Sandbox.create(e2bTemplate, {
      ...sandboxTimeout, ...(seconds === undefined ? {} : { timeoutMs: 1000 * seconds }),
      metadata: select, allowInternetAccess: false,
    })
    : await daytona.create({
      name: run + '-' + sample, snapshot: hold && smallHold ? 'daytona-small' : 'daytona-medium',
      labels: select, networkBlockAll: true, autoDeleteInterval: 10, ...(ttl === undefined ? {} : { ttlMinutes: ttl }),
    }, { timeout: 120 });
  const id = idOf(sandbox);
  aliases.set(id, sample);
  const lifetime = { sample, requestedAt, createdAt: new Date().toISOString(), hold, deletedAt: null };
  records.lifetimes.push(lifetime);
  tracked.set(id, { sandbox, lifetime });
  return sandbox;
}

async function getInfo(sandbox) {
  if (isE2B) {
    const info = await sandbox.getInfo(requestTimeout);
    return {
      vcpu: info.cpuCount, memoryMiB: info.memoryMB,
      leaseMs: info.endAt - info.startedAt, state: info.state, lifecycle: info.lifecycle,
      providerStartedAt: info.startedAt, providerEndAt: info.endAt,
      region: null,
    };
  }
  const current = await daytona.get(sandbox.id);
  return {
    vcpu: current.cpu, memoryMiB: current.memory * 1024, diskGiB: current.disk, sandboxClass: current.sandboxClass,
    region: current.target, idleMinutes: current.autoStopInterval, idlePauseMinutes: current.autoPauseInterval,
    providerStartedAt: current.createdAt, providerEndAt: current.autoDestroyAt,
    autoDeleteMinutes: current.autoDeleteInterval, state: current.state,
  };
}

async function exec(sandbox, command, timeout = 30) {
  if (isE2B) {
    const result = await sandbox.commands.run(command, { timeoutMs: timeout * 1000, requestTimeoutMs: (timeout + 10) * 1000 });
    return { output: result.stdout.trim().slice(0, 800), exitCode: result.exitCode };
  }
  const result = await sandbox.process.executeCommand(command, undefined, undefined, timeout);
  if (result.exitCode !== 0) {
    const error = new Error('Command exited with status ' + result.exitCode);
    error.exitCode = result.exitCode;
    error.stderr = result.result;
    throw error;
  }
  return { output: result.result.trim().slice(0, 800), exitCode: result.exitCode };
}

async function write(sandbox, path, data) {
  if (isE2B) {
    const bytes = data.buffer.slice(data.byteOffset, data.byteOffset + data.byteLength);
    await sandbox.files.write(path, bytes, ioTimeout);
  } else {
    await sandbox.fs.uploadFile(data, path, 120);
  }
}

async function read(sandbox, path) {
  if (isE2B) return Buffer.from(await sandbox.files.read(path, { format: 'bytes', ...ioTimeout }));
  return sandbox.fs.downloadFile(path, 120);
}

async function destroy(sandbox) {
  const id = idOf(sandbox);
  const attempt = await time(() => isE2B ? Sandbox.kill(id, requestTimeout) : sandbox.delete(60, true));
  if (attempt.ok && tracked.has(id)) {
    tracked.get(id).lifetime.deletedAt ??= new Date().toISOString();
    tracked.delete(id);
  }
  records.cleanup.deletions.push({ sample: aliases.get(id) ?? 'recovered-orphan', ...attempt });
}

async function finishCleanup() {
  if (snapshotCreated) {
    const result = await time(async () => {
      const snapshot = await daytona.snapshot.get(run).catch(error => {
        if (error.name === 'DaytonaNotFoundError' || error.statusCode === 404) return null;
        throw error;
      });
      if (snapshot) await daytona.snapshot.delete(snapshot);
    });
    records.cleanup.snapshot = result;
  }
  const active = [...tracked.values()].map(({ sandbox }) => sandbox);
  for (let offset = 0; offset < active.length; offset += 10) await Promise.all(active.slice(offset, offset + 10).map(destroy));

  let cleanPasses = 0;
  for (let iteration = 0; iteration < 12 && cleanPasses < 2; iteration++) {
    const scan = await time(() => list(true));
    const count = scan.ok ? scan.value.length : null;
    records.cleanup.sweeps.push({ at: new Date().toISOString(), count, ...(scan.error && { error: scan.error }) });
    cleanPasses = count === 0 ? cleanPasses + 1 : 0;
    if (scan.ok) {
      for (const sandbox of scan.value) await destroy(sandbox);
    }
    save();
    if (cleanPasses < 2) await sleep(5000);
  }
  records.cleanup.verified = cleanPasses === 2;
  const finalList = await time(() => list(false));
  records.cleanup.accountList = finalList.ok ? { count: finalList.value.length, states: groupStates(finalList.value) } : finalList;
}

function groupStates(sandboxes) {
  return Object.fromEntries([...new Set(sandboxes.map(s => s.state))].map(state => [state, sandboxes.filter(s => s.state === state).length]));
}

async function launch(sample, options = {}) {
  const start = performance.now();
  let sandbox;
  let createMs;
  try {
    sandbox = await create(sample, options);
    createMs = performance.now() - start;
    const first = await exec(sandbox, 'node -v');
    if (!/^v\d+\./.test(first.output)) throw new Error('Unexpected node -v response');
    return { sandbox, observation: { sample, ok: true, createMs, ttiMs: performance.now() - start, node: first.output } };
  } catch (error) {
    return { sandbox, observation: { sample, ok: false, createMs, elapsedMs: performance.now() - start, error: failure(error) } };
  }
}

async function tti(sample) {
  const { sandbox, observation } = await launch(sample, isE2B ? {} : { ttl: 5 });
  if (sandbox) await destroy(sandbox);
  return observation;
}

async function fileRoundTrip(sandbox, mib) {
  const data = randomBytes(mib * 1024 * 1024);
  const digest = bytes => createHash('sha256').update(bytes).digest('hex');
  const sha256 = digest(data);
  const path = '/tmp/ppbench-' + mib + 'MiB';
  let writeMs;
  const roundTrip = await time(async () => {
    const start = performance.now();
    await write(sandbox, path, data);
    writeMs = performance.now() - start;
    return read(sandbox, path);
  });
  if (!roundTrip.ok) return { mib, sha256, writeMs, ...roundTrip };
  const bytesRead = roundTrip.value.byteLength;
  return {
    mib, sha256, bytesRead, writeMs, readMs: roundTrip.ms - writeMs, ms: roundTrip.ms,
    ok: bytesRead === data.byteLength && sha256 === digest(roundTrip.value),
  };
}

async function expiryResult(sandbox, beforeInfo, endAt) {
  const prior = Date.parse(endAt);
  while (!stopping && Date.now() < prior) await sleep(Math.min(15_000, Math.max(0, prior - Date.now())));
  const checks = [];
  for (let i = 0; i < 24 && !stopping; i++) {
    const check = await time(() => getInfo(sandbox));
    checks.push({ at: new Date().toISOString(), ...check });
    if ((!check.ok && (check.error.name.includes('NotFound') || check.error.status === 404)) ||
        (check.ok && ['paused', 'stopped', 'destroyed'].includes(check.value.state))) break;
    await sleep(5000);
  }
  return { beforeInfo, expectedEndAt: new Date(prior).toISOString(), checks, execAfter: await time(() => exec(sandbox, 'true', 5)) };
}

async function quick() {
  const warm = await create('warm', isE2B ? {} : { ttl: 15 });
  try {
    records.sizing = await getInfo(warm);
    records.warmup = await exec(warm, 'node -v');
    records.exec = [];
    for (let i = 0; i < 200; i++) {
      checkStop();
      records.exec.push(await time(() => exec(warm, 'true')));
    }
    records.files = [];
    for (const mib of [1, 50]) records.files.push(await fileRoundTrip(warm, mib));
    save();
    await lifecycle(warm);
  } finally {
    await destroy(warm);
  }
}

async function lifecycle(sandbox) {
  const marker = '/tmp/ppbench-lifecycle';
  await write(sandbox, marker, Buffer.from('paperplanes-lifecycle'));
  const section = records.lifecycle = {};
  if (isE2B) {
    section.pause = await time(() => sandbox.pause({ mode: 'full', ...ioTimeout }));
    if (section.pause.ok) {
      section.pausedInfo = await getInfo(sandbox);
      let resumed;
      section.resume = await time(async () => {
        resumed = await Sandbox.connect(sandbox.sandboxId, requestTimeout);
        return exec(resumed, 'true');
      });
      if (resumed) section.filesystemSurvived = (await read(resumed, marker)).toString() === 'paperplanes-lifecycle';
    }
  } else {
    section.pause = await time(() => sandbox.pause(45));
    section.stop = await time(() => sandbox.stop(60));
    if (section.stop.ok) {
      section.restart = await time(async () => {
        await sandbox.start(60);
        return exec(sandbox, 'true');
      });
      if (section.restart.ok) {
        section.restartFilesystemSurvived = (await read(sandbox, marker)).toString() === 'paperplanes-lifecycle';
        section.stopForSnapshot = await time(() => sandbox.stop(60));
      }
    }
    if (section.stopForSnapshot?.ok) {
      snapshotCreated = true;
      const timeout = mode === 'lifecycle' ? 240 : 90;
      section.snapshot = await time(async () => { await sandbox.createSnapshot(run, timeout); });
      if (section.snapshot.ok) {
        section.restore = await time(async () => {
          const restored = await daytona.create({
            name: run + '-restore', snapshot: run, labels: select, networkBlockAll: true, ttlMinutes: 5,
          }, { timeout: 120 });
          aliases.set(restored.id, 'restore');
          const lifetime = { sample: 'restore', createdAt: new Date().toISOString(), hold: false, deletedAt: null };
          records.lifetimes.push(lifetime);
          tracked.set(restored.id, { sandbox: restored, lifetime });
          section.filesystemSurvived = (await read(restored, marker)).toString() === 'paperplanes-lifecycle';
          return await exec(restored, 'true');
        });
        for (const { sandbox: restored, lifetime } of [...tracked.values()]) if (lifetime.sample === 'restore') await destroy(restored);
      }
    }
  }
  save();
}

function asShell(argv) {
  return argv.map(arg => "'" + arg.replaceAll("'", "'\\''") + "'").join(' ');
}

async function failureProbe() {
  const victim = await create('failure-victim', isE2B ? {} : { ttl: 5 });
  try {
    const neighbor = await create('failure-neighbor', isE2B ? {} : { ttl: 5 });
    try {
      const sample = async () => {
        const results = [];
        for (let i = 0; i < 15; i++) {
          results.push(await time(() => exec(neighbor, 'true', 5)));
          await sleep(100);
        }
        return results;
      };
      records.failureProbe = { baseline: await sample(), tests: [] };
      // One memory-limited process, with a fixed-size allocation above its own
      // address-space limit. One fixed, non-recursive child batch.
      const probes = [
        ['memory-limit', "timeout 8s sh -c 'ulimit -v 131072; sleep 2; exec python3 -c \"bytearray(256 * 1024 * 1024)\"'"],
        ['process-batch', "timeout 8s python3 -c 'import subprocess; children=[subprocess.Popen([\"sleep\", \"2\"]) for _ in range(16)]; [p.wait() for p in children]'"],
      ];
      for (const [name, command] of probes) {
        const [victimOutcome, neighborSamples] = await Promise.all([time(() => exec(victim, command, 10)), sample()]);
        records.failureProbe.tests.push({
          name, victim: victimOutcome, neighbor: neighborSamples, victimAfter: await time(() => exec(victim, 'true', 5)),
        });
      }
    } finally {
      await destroy(neighbor);
    }
  } finally {
    await destroy(victim);
  }
}

async function sustained() {
  const attempts = await Promise.all(Array.from({ length: holdSize }, (_, i) =>
    launch('hold-' + (i + 1), isE2B ? { seconds: i === 0 ? 3600 : 2400, hold: true } : { ttl: 40, hold: true })));
  const active = attempts.filter(({ observation }) => observation.ok);
  const section = records.sustained = { admissions: attempts.map(x => x.observation), workers: [] };
  const expirySandbox = isE2B ? active[0]?.sandbox : null;
  if (active.length === 0) return null;
  section.sizing = await getInfo(active[0].sandbox);

  const workload = workloads.small;
  const setup = async ({ sandbox, observation }) => {
    const worker = { sample: observation.sample, setup: {}, cycles: [] };
    section.workers.push(worker);
    const npm = 'mkdir -p /tmp/pp-density && ln -s "$(dirname "$(dirname "$(readlink -f "$(command -v npm)")")")" /tmp/pp-density/npm';
    worker.setup.npm = await time(() => exec(sandbox, npm));
    if (worker.setup.npm.ok) worker.setup.fixture = await time(() => exec(sandbox, asShell(workload.prepare), 60));
    return { sandbox, worker };
  };
  const workers = await Promise.all(active.map(setup));
  const start = performance.now();
  const until = start + durationMs;
  section.startedAt = new Date().toISOString();
  section.elapsedMs = 0;
  save();
  await Promise.all(workers.map(async ({ sandbox, worker }) => {
    if (!worker.setup.fixture?.ok) return;
    while (!stopping && performance.now() < until) {
      const cycle = { atMs: Math.round(performance.now() - start), phases: [] };
      worker.cycles.push(cycle);
      for (const [phase, argv] of [...workload.phases, ['exec', ['true']]]) {
        const result = await time(() => exec(sandbox, asShell(argv), 45));
        cycle.phases.push({ phase, ...result });
        if (!result.ok) break;
      }
      if (!cycle.phases.every(phase => phase.ok)) await sleep(1000);
      // Give each sandbox a fixed five-second minimum start-to-start period.
      await sleep(Math.max(0, Math.min(until, start + cycle.atMs + 5000) - performance.now()));
    }
  }));
  const remaining = until - performance.now();
  if (remaining > 0 && workers.some(({ worker }) => worker.setup.fixture?.ok) && !stopping) await sleep(remaining);
  section.elapsedMs = performance.now() - start;
  section.endedAt = new Date().toISOString();
  await Promise.all(attempts.filter(a => a.sandbox && a.sandbox !== expirySandbox).map(a => destroy(a.sandbox)));
  save();
  return expirySandbox;
}

async function daytonaTerms() {
  const wall = await create('wall-ttl', { ttl: 2 });
  let idle;
  try {
    const info = await getInfo(wall);
    const org = wall.organizationId;
    records.daytonaUsage = await time(async () => {
      const response = await fetch('https://app.daytona.io/api/organizations/' + org + '/usage', {
        headers: { Authorization: 'Bearer ' + process.env.DAYTONA_API_KEY }, signal: AbortSignal.timeout(15_000),
      });
      if (!response.ok) return { status: response.status };
      const data = await response.json();
      return {
        status: response.status, responseFields: Object.keys(data),
        quota: data.regionUsage.filter(x => x.regionId === 'us' && x.sandboxClass === 'container')
          .map(({ totalCpuQuota, totalMemoryQuota, totalDiskQuota }) => ({ totalCpuQuota, totalMemoryQuota, totalDiskQuota })),
      };
    });
    idle = await create('default-idle');
    const idleStart = Date.now();
    const idleInfo = await getInfo(idle);
    save();
    records.expiry = await expiryResult(wall, info, info.providerEndAt);
    await destroy(wall);
    records.idleExpiry = await expiryResult(idle, idleInfo, new Date(idleStart + 60_000 * idleInfo.idleMinutes).toISOString());
  } finally {
    if (idle) await destroy(idle);
  }
}

async function phase(name, operation) {
  console.log(provider, name, new Date().toISOString());
  try {
    return await operation();
  } catch (error) {
    records.errors.push({ phase: name, ...failure(error) });
  } finally {
    save();
  }
}

async function waitForDeleted() {
  for (let i = 0; i < 24; i++) {
    checkStop();
    if ((await list(true)).length === 0) return;
    await sleep(5000);
  }
  throw new Error('Previous benchmark cohort was still listed after 120 seconds');
}

const existing = await list(false);
records.beforeAccountList = { count: existing.length, states: groupStates(existing) };
if ((await list(true)).length) throw new Error('Run label must be new');
save();
try {
  if (mode === 'all') {
    await phase('burst', async () => {
      records.burst = await Promise.all(Array.from({ length: burstSize }, (_, index) => tti('burst-' + (index + 1))));
    });
    await phase('serial', async () => {
      records.serial = [];
      for (let i = 1; i <= 3; i++) records.serial.push(await tti('serial-' + i));
    });
  }
  if (mode === 'lifecycle') {
    await phase('lifecycle retry', async () => {
      const sandbox = await create('lifecycle-retry', isE2B ? {} : { ttl: 15 });
      try {
        records.sizing = await getInfo(sandbox);
        await lifecycle(sandbox);
      } finally {
        await destroy(sandbox);
      }
    });
  }
  if (holdSize > 0 && mode !== 'lifecycle') {
    if (mode === 'all') {
      await phase('warm, file and lifecycle', quick);
      await phase('bounded failure controls', failureProbe);
    }
    await waitForDeleted();
    const sandbox = await phase('sustained', sustained);
    if (sandbox) {
      await phase('one-hour lease', async () => {
        const info = await getInfo(sandbox);
        records.expiry = await expiryResult(sandbox, info, info.providerEndAt);
      });
    }
    if (!isE2B) await phase('wall TTL, default idle and billing scope', daytonaTerms);
  }
} finally {
  try {
    await finishCleanup();
  } finally {
    records.finishedAt = new Date().toISOString();
    save();
  }
}
if (!records.cleanup.verified) process.exitCode = 1;
