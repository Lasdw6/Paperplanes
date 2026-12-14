import { randomUUID } from 'node:crypto';
import { execFile, execFileSync, spawn } from 'node:child_process';
import { once } from 'node:events';
import { appendFileSync, copyFileSync, createReadStream, mkdirSync, readFileSync, writeFileSync, openSync, closeSync, realpathSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as sleep } from 'node:timers/promises';
import { parseArgs, promisify } from 'node:util';
import { PaperplanesHttpClient } from '../../clients/node/index.js';
import { summarizeHost, assess, latencySamples, quantiles, ratioCounts, planCounts, runningCgroups, cycleSamples, confirmedOutcome } from './results.mjs';
import { describeRunnerNetwork, measureRunnerNetwork, requireQualifiedRunnerNetwork, sameRunnerNetwork } from './runner-network.mjs';
import { openTrialTransport, recordProxyConnection, transportAttempt } from './transport.mjs';
import { minimumWorkload, workloads } from './workloads.mjs';

const { positionals: [tier], values: options } = parseArgs({
  allowPositionals: true,
  options: {
    local: { type: 'boolean' }, host: { type: 'string' }, 'host-script': { type: 'string' },
    'dry-run': { type: 'boolean' }, 'gate-sizing': { type: 'boolean' }, release: { type: 'boolean' },
    out: { type: 'string' }, profile: { type: 'string' },
    'guest-memory-mib': { type: 'string' },
    'health-only': { type: 'boolean' }, 'capacity-only': { type: 'boolean' }, 'create-batch': { type: 'string' },
    'baseline-trials': { type: 'string', default: '20' }, counts: { type: 'string' }, 'hold-seconds': { type: 'string', default: '300' },
    'setup-batch': { type: 'string' },
    'disk-mib-s': { type: 'string' }, 'disk-iops': { type: 'string' },
    'large-diagnostics': { type: 'boolean' },
    uplink: { type: 'string' }, 'uplink-mbit-s': { type: 'string' },
    'approve-delete-created': { type: 'boolean' },
    'cleanup-run': { type: 'string' }, resume: { type: 'string' }, help: { type: 'boolean', short: 'h' },
  },
});
const usage = 'node bench/density/run.mjs agent|idle|small|large|min-idle|min-light (--host USER@HOST | --local) --host-script /ABS/host.py --out NEW_DIR --approve-delete-created';
if (options.help) {
  console.log(usage);
  console.log('  --setup-batch N  Small-tier fixture uploads per batch (default 8)');
  console.log('  --guest-memory-mib 128|256|512  Required for the minimum-size tiers');
  console.log('  --health-only  Use completion and health criteria for the minimum-size tiers');
  console.log('  --capacity-only  Test explicit idle, small or minimum-size counts without a latency baseline');
  console.log('  --create-batch N  Build a standing cohort in groups of N (default: one burst)');
  console.log('  --gate-sizing  Grade the agent knee on health and steady-state work');
  console.log('  --release  Require --gate-sizing and a qualified in-region EC2 runner');
  console.log('  --dry-run  Exercise the agent sweep using a loopback stub and synthetic telemetry');
  process.exit(0);
}
const minimum = tier === 'min-idle' || tier === 'min-light';
const minimumMemory = Number(options['guest-memory-mib']);
if (minimum ? ![128, 256, 512].includes(minimumMemory) : options['guest-memory-mib'] !== undefined) {
  throw new Error('Use --guest-memory-mib 128, 256 or 512 with min-idle or min-light');
}
const workout = minimum ? minimumWorkload(minimumMemory, tier === 'min-light') : workloads[tier];
const dryRun = Boolean(options['dry-run']);
const gateSizing = Boolean(options['gate-sizing']);
if (gateSizing && tier !== 'agent') throw new Error('--gate-sizing requires the agent tier');
if (options.release && (!gateSizing || options.local || dryRun)) {
  throw new Error('Release density requires --gate-sizing and a separate EC2 runner');
}
if (dryRun && (tier !== 'agent' || options['baseline-trials'] !== '20' || options['hold-seconds'] !== '300'
    || Object.keys(options).some((key) => !['dry-run', 'gate-sizing', 'out', 'baseline-trials', 'hold-seconds'].includes(key)))) {
  throw new Error('Use agent --dry-run --out NEW_DIR without live fixture options');
}
const healthOnly = Boolean(options['health-only']);
const capacityOnly = Boolean(options['capacity-only']);
const measureLatency = !healthOnly && !capacityOnly;
const holdMetrics = gateSizing ? ['create', 'exec', 'fixture', 'cycle'] :
  healthOnly ? ['create', 'exec'] : workout?.metrics;
if (healthOnly && !minimum) throw new Error('--health-only requires a minimum-size tier');
if (capacityOnly && ((!minimum && !['idle', 'small'].includes(tier)) || !options.counts || options.resume)) {
  throw new Error('--capacity-only requires idle, small or a minimum-size tier with explicit --counts and a fresh report');
}
const createBatch = options['create-batch'] === undefined ? null : Number(options['create-batch']);
if (createBatch !== null && (!Number.isSafeInteger(createBatch) || createBatch < 1)) {
  throw new Error('--create-batch must be a positive integer');
}
const smallSetupBatch = Number(options['setup-batch'] ?? 8);
if (options['setup-batch'] !== undefined && tier !== 'small') throw new Error('--setup-batch requires the small tier');
if (!Number.isSafeInteger(smallSetupBatch) || smallSetupBatch < 1) throw new Error('--setup-batch must be a positive integer');
const largeDiagnostics = options['large-diagnostics'];
if (largeDiagnostics && tier !== 'large') throw new Error('--large-diagnostics requires the large tier');
let url = process.env.PP_BENCH_URL;
const operate = dryRun ? 'stub-operate' : process.env.PP_BENCH_OPERATE_TOKEN;
const admin = dryRun ? 'stub-admin' : process.env.PP_BENCH_ADMIN_TOKEN;
if (!dryRun && (!url || !operate || !admin || !options['approve-delete-created'])) {
  throw new Error('Supply PP_BENCH_URL, the operate and admin bearers, and human approval via --approve-delete-created.');
}

const isUuid = (id) => /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/.test(id);
const execute = promisify(execFile);
const runId = options['cleanup-run'] ?? randomUUID();
if (!isUuid(runId)) throw new Error('Invalid --cleanup-run UUID');
const report = {
  run_id: runId, started_at: new Date().toISOString(), tier,
  typecheck_concurrency: workout?.typecheckConcurrency, light_heap_mib: workout?.lightHeapMib,
  health_only: healthOnly,
  dry_run: dryRun || undefined,
  capacity_only: capacityOnly || undefined,
  knee_policy: gateSizing ? 'steady-state' : undefined,
  latency_samples: measureLatency ? latencySamples : undefined,
  create_batch: createBatch, baseline_trials: [], baseline_attempts: [], steps: [],
};
let stub;
let client;
let trialTransport;
let npmArchive;
const completedIds = new Set();
let interrupted = false;
for (const signal of ['SIGINT', 'SIGTERM']) {
  process.on(signal, () => {
    interrupted = true;
    console.error('Stopping after in-flight calls; preserving results and checking owned VMs.');
  });
}
const assertRunning = () => {
  if (interrupted) throw new Error('Interrupted by operator');
};

async function request(method, path = '', body, timeout = 60_000, key, format = 'json') {
  const binary = Buffer.isBuffer(body);
  const response = await transportAttempt(() => client.request('/v0/sandboxes' + path, {
    method,
    headers: {
      Authorization: 'Bearer ' + (method === 'DELETE' ? admin : operate),
      ...(body && { 'Content-Type': binary ? 'application/octet-stream' : 'application/json' }),
      ...(key && { 'Idempotency-Key': key }),
    },
    body: binary ? body : body && JSON.stringify(body),
    signal: AbortSignal.timeout(timeout),
  }));
  if (trialTransport) recordProxyConnection(trialTransport, response);
  if (response.status === 204 || (method === 'DELETE' && response.status === 404)) {
    await response.body?.cancel();
    return null;
  }
  if (response.ok && format === 'bytes') return Buffer.from(await transportAttempt(() => response.arrayBuffer()));
  const text = await transportAttempt(() => response.text());
  let data;
  try {
    data = JSON.parse(text);
  } catch (error) {
    if (response.ok) throw error;
    data = {};
  }
  if (!response.ok) {
    const failure = new Error(data.error?.message ?? 'HTTP ' + response.status);
    failure.status = response.status;
    failure.details = data.error?.details;
    throw failure;
  }
  return data;
}

async function cleanup(ambiguous = false) {
  // A canceled create may finish on the server. Check the label again after
  // a quiet period in that case, and leave a recovery command in the report.
  const attempts = ambiguous ? 7 : 2;
  for (let attempt = 0; attempt < attempts; attempt++) {
    const owned = (await request('GET')).items.filter((vm) => vm.labels?.['bench.density.run'] === runId);
    const protectedVm = owned.find((vm) => 'ppr.ignore' in vm.labels || !isUuid(vm.id));
    if (protectedVm) throw new Error('Owned VM is protected or has an invalid ID: ' + protectedVm.id);
    if (owned.length === 0 && (!ambiguous || attempt === attempts - 1)) return;
    for (let offset = 0; offset < owned.length; offset += 16) {
      const deleted = await Promise.allSettled(owned.slice(offset, offset + 16)
        .map((vm) => request('DELETE', '/' + vm.id)));
      const failed = deleted.find((result) => result.status === 'rejected');
      if (failed) throw failed.reason;
    }
    if (ambiguous) await sleep(10_000);
  }
  if ((await request('GET')).items.some((vm) => vm.labels?.['bench.density.run'] === runId)) {
    throw new Error('Benchmark VMs remain after cleanup');
  }
}

const failureOf = (error, stage) => ({
  stage, message: error.message, status: error.status, details: error.details,
  transport: error.transport,
});

function launchSampler(profile, logPath, startSeq = 0) {
  const sampler = ['sudo', '-n', 'python3', '-u', options['host-script'], '--profile', profile];
  const transport = options.local ? sampler : [
    'ssh', '-T', '-o', 'BatchMode=yes', '-o', 'ConnectTimeout=10',
    '-o', 'ServerAliveInterval=5', '-o', 'ServerAliveCountMax=2',
    '--', options.host, ...sampler,
  ];
  const [command, ...args] = transport;
  const ssh = spawn(command, args, { stdio: ['pipe', 'pipe', 'inherit'] });
  const fd = openSync(logPath, startSeq ? 'a' : 'wx');
  let error;
  let ended = false;
  let meta;
  let seq = startSeq;
  let stageSamples = [];
  const notify = new EventTarget();
  ssh.on('error', (reason) => { error = reason; });
  ssh.stdin.on('error', (reason) => { error ??= reason; });
  ssh.once('close', (code) => {
    ended = true;
    if (code !== 0) error ??= new Error('Host sampler exited: ' + code);
    closeSync(fd);
    notify.dispatchEvent(new Event('sample'));
  });
  createInterface({ input: ssh.stdout }).on('line', (line) => {
    try {
      const record = JSON.parse(line);
      if (record.meta) meta = record.meta;
      else if (record.monotonic_ms !== undefined) {
        record.seq = ++seq;
        stageSamples.push(record);
      }
      writeFileSync(fd, JSON.stringify(record) + '\n');
    } catch (reason) {
      error = reason;
    }
    notify.dispatchEvent(new Event('sample'));
  });

  async function nextSample() {
    const previous = seq;
    while (!error && !ended && seq === previous) {
      await once(notify, 'sample', { signal: AbortSignal.timeout(15_000) });
    }
    if (error || ended) throw error ?? new Error('Host telemetry ended');
    return stageSamples.at(-1);
  }
  return {
    nextSample,
    meta: () => meta,
    begin: () => { stageSamples = []; },
    samples: () => stageSamples,
    close: async () => {
      if (!ended) {
        ssh.stdin.end();
        try {
          await once(ssh, 'close', { signal: AbortSignal.timeout(20_000) });
        } catch {
          ssh.kill();
          throw new Error('Host sampler did not exit on EOF');
        }
      }
      if (error) throw error;
    },
  };
}

function recordMetric(vm, name, ms) {
  (vm.metrics[name] ??= []).push(dryRun ? 1 : ms);
}

async function exec(vm, stage, argv, timeout = 300_000) {
  assertRunning();
  const started = performance.now();
  const result = await request('POST', '/' + vm.id + '/exec', { argv, timeout_ms: timeout }, timeout + 5000);
  if (result.exit_code !== 0 || result.guest_oom_kills > 0) {
    throw new Error('guest exec exit ' + result.exit_code + ', OOM ' + (result.guest_oom_kills ?? 0)
      + ': ' + result.stderr.slice(-1600));
  }
  if (stage) recordMetric(vm, stage, performance.now() - started);
  return result.stdout.trim();
}

const diagnosticDir = '/dev/shm/pp-density-diagnostics';
const diskProbe = ['/bin/bash', '-euc', String.raw`
  cd /tmp/pp-density/repo
  df -hP . /tmp
  df -iP . /tmp
  awk '$1 == "oom_kill" {print}' /proc/vmstat
  for path in .git node_modules .turbo ../bun-cache "$HOME/.cache/turbo"; do
    if test -e "$path"; then stat -c '%n %i %s' "$path"; fi
  done
`];

function logGuestDiagnostic(vm, trial, cycle, event) {
  appendFileSync(join(options.out, 'guest.jsonl'), JSON.stringify({
    trial, slot: vm.slot, sandbox_id: vm.id, cycle, unix_ms: Date.now(), ...event,
  }) + '\n');
}

async function readGuestFile(vm, path) {
  return request('GET', '/' + vm.id + '/files?path=' + encodeURIComponent(path),
    undefined, 60_000, undefined, 'bytes');
}

async function readTypecheckLog(vm, name) {
  const path = `${diagnosticDir}/${name}`;
  const length = Number(await exec(vm, null, ['/usr/bin/stat', '-c', '%s', path], 10_000));
  if (!Number.isSafeInteger(length) || length < 0) throw new Error('Invalid typecheck log size');
  const chunkSize = 512 * 1024;
  const chunk = `${diagnosticDir}/chunk`;
  const chunks = [];
  for (let offset = 0; offset < length; offset += chunkSize) {
    let readPath = path;
    if (length > chunkSize) {
      await exec(vm, null, ['/bin/dd', `if=${path}`, `of=${chunk}`, `bs=${chunkSize}`,
        `skip=${offset / chunkSize}`, 'count=1', 'status=none'], 30_000);
      readPath = chunk;
    }
    chunks.push(await readGuestFile(vm, readPath));
  }
  const output = Buffer.concat(chunks);
  if (output.length !== length) throw new Error('Incomplete typecheck log');
  return output.toString('utf8');
}

async function diagnosticTypecheck(vm, trial, cycle, argv) {
  const run = ['/bin/bash', '-euc',
    'directory=$1; shift; exec "$@" >"$directory/stdout" 2>"$directory/stderr"',
    'density-typecheck', diagnosticDir, ...argv];
  let failure;
  try {
    await exec(vm, 'typecheck', run);
  } catch (error) {
    failure = error;
  }
  try {
    const stdout = await readTypecheckLog(vm, 'stdout');
    const stderr = await readTypecheckLog(vm, 'stderr');
    logGuestDiagnostic(vm, trial, cycle, { kind: 'typecheck', stdout, stderr,
      ...(failure && { failure: String(failure.message) }) });
  } catch (error) {
    logGuestDiagnostic(vm, trial, cycle, { kind: 'typecheck_log_error', failure: String(error.message) });
    throw failure ?? error;
  }
  if (failure) throw failure;
}

const oomCommand = ['awk', '$1 == "oom_kill" {print $2}', '/proc/vmstat'];
const guestOom = async (vm) => {
  const count = await exec(vm, null, oomCommand, 10_000);
  if (!/^\d+$/.test(count)) throw new Error('Guest oom_kill counter unavailable');
  return Number(count);
};

async function stageNpm(vm) {
  // The installed guest ships the Node executable, and the pinned runner ships npm too.
  const runnerModules = resolve(dirname(realpathSync(process.execPath)), '../lib/node_modules');
  npmArchive ??= execFileSync('tar', ['-czf', '-', '-C', runnerModules, 'npm'], { maxBuffer: 16 * 1024 * 1024 });
  const partSize = 512 * 1024;
  await exec(vm, null, ['/usr/bin/mkdir', '-p', '/tmp/pp-density']);
  for (let at = 0; at < npmArchive.length; at += partSize) {
    assertRunning();
    const index = String(at / partSize).padStart(4, '0');
    const path = '/tmp/pp-density/npm-part-' + index;
    await request('PUT', '/' + vm.id + '/files?path=' + encodeURIComponent(path), npmArchive.subarray(at, at + partSize));
  }
  await exec(vm, null, ['/bin/bash', '-euc', 'set -o pipefail; cd /tmp/pp-density; cat npm-part-* | tar -xz; rm -f -- npm-part-*']);
}

async function runGuest(vm, isFailed, trialLabel, count) {
  let stage = 'oom-baseline';
  try {
    const oomBefore = await guestOom(vm);
    stage = 'fixture';
    if (tier === 'small') await stageNpm(vm);
    if (workout.fileRoundTrip) {
      const path = '/tmp/pp-density-probe';
      const payload = Buffer.from('density-ready');
      await request('PUT', '/' + vm.id + '/files?path=' + encodeURIComponent(path), payload);
      if (!(await readGuestFile(vm, path)).equals(payload)) throw new Error('File round trip changed contents');
    }
    if (workout.prepare) await exec(vm, stage, workout.prepare);
    if (largeDiagnostics) await exec(vm, stage, ['/bin/mkdir', '-p', diagnosticDir], 10_000);
    const hold = async (endAt) => {
      try {
        let cycles = 0;
        if (minimum && count > 1) await sleep(Math.floor(5000 * vm.slot / count));
        let nextIdleProbe = performance.now();
        do {
          if (interrupted || isFailed()) break;
          const cycle = cycles + 1;
          if (largeDiagnostics) {
            stage = 'disk-probe';
            logGuestDiagnostic(vm, trialLabel, cycle, { kind: 'disk_before', output: await exec(vm, null, diskProbe, 10_000) });
          }
          try {
            for (const [name, argv] of workout.phases) {
              stage = name;
              if (largeDiagnostics && name === 'typecheck') await diagnosticTypecheck(vm, trialLabel, cycle, argv);
              else await exec(vm, name, argv);
            }
          } finally {
            if (largeDiagnostics) {
              try {
                logGuestDiagnostic(vm, trialLabel, cycle, { kind: 'disk_after', output: await exec(vm, null, diskProbe, 10_000) });
              } catch (error) {
                logGuestDiagnostic(vm, trialLabel, cycle, { kind: 'disk_probe_error', failure: String(error.message) });
              }
            }
          }
          stage = 'exec';
          const marker = await exec(vm, stage, ['/bin/echo', 'density-ready'], 10_000);
          if (marker !== 'density-ready') throw new Error('Unexpected probe response');
          cycles++;
          if (tier === 'idle' || workout.paced) {
            nextIdleProbe += 5000;
            await sleep(Math.max(0, Math.min(endAt, nextIdleProbe) - performance.now()));
          }
        } while (performance.now() < endAt || cycles < 4);
      } catch (error) {
        vm.failure = failureOf(error, stage);
      }
    };
    const checkOom = async () => {
      if (vm.failure) return;
      try {
        const oomAfter = await guestOom(vm);
        if (oomAfter > oomBefore) throw new Error('Guest OOM kill counter increased by ' + (oomAfter - oomBefore));
      } catch (error) {
        vm.failure = failureOf(error, 'oom-check');
      }
    };
    return { hold, checkOom };
  } catch (error) {
    vm.failure = failureOf(error, stage);
    return null;
  }
}

const settlingMs = dryRun ? 0 : 5000;
const guestProbeBatch = 64;
async function trial(sampler, count, label, full, profile, holdMs) {
  if ((await request('GET')).items.length) throw new Error('Sandbox inventory must be empty before a trial');
  const vms = Array.from({ length: count }, (_, slot) => ({ slot, metrics: {} }));
  const active = { label, count, vms, windows: {} };
  sampler.begin();
  const before = await sampler.nextSample();
  if (runningCgroups(before).length || Object.keys(before.vms).some((id) => completedIds.has(id))) {
    throw new Error('Firecracker guests from an active or previous cohort remain on the dedicated host');
  }
  active.windows.create = [before.seq];
  const create = async (vm) => {
    const started = performance.now();
    try {
      const sandbox = await request('POST', '', {
        profile_id: profile,
        labels: { 'bench.density.run': runId, 'bench.density.trial': label },
      }, 180_000, [runId, label, vm.slot].join('-'));
      if (!isUuid(sandbox.id)) throw new Error('Create response lacks a VM UUID');
      vm.id = sandbox.id;
      if (sandbox.state !== 'running') throw new Error('Create returned a VM that is not running');
      recordMetric(vm, 'create', performance.now() - started);
    } catch (error) {
      vm.failure = failureOf(error, 'create');
    }
  };
  const createWidth = createBatch ?? count;
  for (let offset = 0; offset < count && !interrupted; offset += createWidth) {
    await Promise.all(vms.slice(offset, offset + createWidth).map(create));
    if (vms.slice(offset, offset + createWidth).some((vm) => vm.failure)) break;
  }
  const created = vms.filter((vm) => vm.metrics.create);
  const warm = workout.mode === 'warm';
  let afterCreate = await sampler.nextSample();
  // A sample can start gathering node diagnostics before the last create
  // reply arrives and reach the controller afterward. Verify the next one
  // before treating a partial inventory as a missing VM.
  const complete = warm ? runningCgroups(afterCreate).length === created.length
    : created.every((vm) => afterCreate.vms[vm.id]);
  if (!complete) {
    afterCreate = await sampler.nextSample();
  }
  active.windows.create.push(afterCreate.seq);
  // Adopting a paused clone changes its API ID, while its kernel cgroup keeps the jail ID.
  const hostIds = warm ? runningCgroups(afterCreate) : vms.map((vm) => vm.id).filter(Boolean);

  const isFailed = () => vms.some((vm) => vm.failure);
  if (full && !isFailed() && !interrupted) {
    active.windows.setup = [active.windows.create.at(-1)];
    const guests = [];
    // The small fixture uploads npm before the hold. Bound that traffic so
    // the HTTP/2 proxy can drain upload frames from each setup batch.
    const setupBatch = Math.min(tier === 'small' ? smallSetupBatch : guestProbeBatch, vms.length);
    if (tier === 'small') active.setup_batch = setupBatch;
    for (let offset = 0; offset < vms.length && !isFailed() && !interrupted; offset += setupBatch) {
      const batch = vms.slice(offset, offset + setupBatch);
      guests.push(...await Promise.all(batch.map((vm) => runGuest(vm, isFailed, label, count))));
    }
    active.windows.setup.push((await sampler.nextSample()).seq);
    if (!isFailed() && !interrupted) {
      active.windows.hold = [active.windows.setup.at(-1)];
      const endAt = performance.now() + holdMs;
      await Promise.all(guests.map((guest) => guest.hold(endAt)));
      active.windows.hold.push((await sampler.nextSample()).seq);
      active.windows.oom_check = [active.windows.hold.at(-1)];
      // OOM probes are auxiliary work. Keep them out of the timed hold and
      // below the shared guest worker ceiling as the cohort exits together.
      for (let offset = 0; offset < guests.length && !interrupted; offset += guestProbeBatch) {
        await Promise.all(guests.slice(offset, offset + guestProbeBatch).map((guest) => guest.checkOom()));
      }
      active.windows.oom_check.push((await sampler.nextSample()).seq);
    }
  }
  const samples = sampler.samples();
  active.host_vmm_ids = hostIds;
  active.host = summarizeHost(samples, active.windows, hostIds, sampler.meta(), report.capacity_reference);
  return active;
}

function sampleEvenly(observations, limit) {
  if (observations.length <= limit) return observations;
  return Array.from({ length: limit }, (_, index) =>
    observations[Math.round(index * (observations.length - 1) / (limit - 1))]);
}

function metricSummary(trials, limit = Infinity) {
  const values = {};
  for (const { vms } of trials.flatMap((trial) => trial.rounds ?? [trial])) {
    for (const { metrics } of vms) {
      const series = workout.cycle ? { ...metrics, cycle: cycleSamples(metrics, workout.cycle) } : metrics;
      for (const [metric, observations] of Object.entries(series)) {
        // Sample uniformly within the hold and give each VM equal weight even
        // when some finish more cycles. The unabridged data stays in report.json.
        (values[metric] ??= []).push(...sampleEvenly(observations, 4));
      }
    }
  }
  return Object.fromEntries(Object.entries(values).map(([name, observations]) =>
    [name, quantiles(sampleEvenly(observations, limit))]));
}

async function loadResume(out, holdMs, profile, baselineTrials) {
  if (!options.resume) return {};
  const previous = JSON.parse(readFileSync(join(options.resume, 'report.json'), 'utf8'));
  if (previous.dry_run || previous.tier !== tier || previous.hold_ms !== holdMs || previous.host?.profile?.id !== profile
      || (previous.create_batch ?? null) !== createBatch || Boolean(previous.health_only) !== healthOnly
      || previous.latency_samples !== report.latency_samples
      || Boolean(previous.large_diagnostics) !== Boolean(largeDiagnostics)
      || (!previous.completed_at && !previous.checkpoint_recovered_at) || previous.cleanup_error
      || previous.error || previous.baseline_trials?.length !== baselineTrials) {
    throw new Error('Resume requires a settled same-tier run, its complete baseline, and verified cleanup');
  }
  if (JSON.stringify(previous.capacity_reference) !== JSON.stringify(report.capacity_reference)) {
    throw new Error('Resume requires the same capacity references');
  }
  if (previous.typecheck_concurrency !== report.typecheck_concurrency) {
    throw new Error('Resume requires the same typecheck concurrency. Start a fresh large-tier baseline.');
  }
  const samplePath = join(options.resume, 'host.jsonl');
  let startSeq = 0;
  for await (const line of createInterface({ input: createReadStream(samplePath) })) {
    if (line) startSeq = Math.max(startSeq, JSON.parse(line).seq ?? 0);
  }
  if (!startSeq) throw new Error('Resume requires the original host samples');
  copyFileSync(samplePath, join(out, 'host.jsonl'));
  if (largeDiagnostics) copyFileSync(join(options.resume, 'guest.jsonl'), join(out, 'guest.jsonl'));
  return { previous, startSeq };
}

function summary() {
  const createColumn = gateSizing ? 'Concurrent create p50/p95 ms (diagnostic)' : 'Create p50/p95 ms';
  const runnerNetwork = describeRunnerNetwork(report.runner_network);
  const rows = [
    ...(runnerNetwork ? [runnerNetwork, ''] : []),
    ...(gateSizing ? ['The gate knee uses health, exec, fixture setup, and workload cycles.', ''] : []),
    '| Trial | N | vCPU / host CPU | ' + createColumn + ' | Exec p50/p95 ms | Peak round median RSS MiB/VM | Held | Healthy | Result |',
    '| --- | ---: | ---: | ---: | ---: | ---: | --- | --- | --- |',
  ];
  const timing = (p) => p ? p.p50.toFixed(2) + ' / ' + p.p95.toFixed(2) : '—';
  const rss = (row) => {
    const medians = (row.rounds ?? [row]).map(({ host }) => host.memory_footprint?.per_vm_rss_mib.p50)
      .filter(Number.isFinite);
    return medians.length ? Math.max(...medians).toFixed(1) : '—';
  };
  const grade = (value) => value == null ? '—' : value ? 'yes' : 'no';
  if (report.baseline) {
    rows.push('| Baseline | 1 | — | ' + timing(report.baseline.create) + ' | ' + timing(report.baseline.exec) + ' | — | — | yes | single VM |');
  }
  for (const row of report.steps) {
    const create = timing(row.metrics.create) +
      (gateSizing && row.create_concurrency?.regression ? ' (regression)' : '');
    rows.push('| ' + [row.label, row.count, row.ratio.toFixed(2), create, timing(row.metrics.exec),
      rss(row), grade(row.grades?.held), grade(row.grades?.healthy), !row.reasons ? 'invalid'
        : row.transport_interrupted ? 'invalid (transport interruption)'
        : row.reasons.length ? 'degraded (' + row.reasons.join(', ') + ')' : 'pass'].join(' | ') + ' |');
  }
  if (report.knee) {
    rows.push('', 'Highest passing count: ' + report.knee.last_pass
      + (report.knee.first_fail ? '. First failing count: ' + report.knee.first_fail : ' (lower bound).'),
    'Binding-resource evidence: ' + (report.knee.evidence.join('; ') || 'undetermined'));
    for (const cap of report.overcommit) {
      rows.push('- ' + cap.cap + ':1 target (' + cap.target + ' VMs): ' + cap.status
        + ', highest measured passing N within cap ' + (cap.last_pass ?? 'â€”'));
    }
  }
  if (report.error) rows.push('', 'Incomplete: ' + report.error.message);
  return rows.join('\n') + '\n';
}

async function main() {
  if (dryRun) {
    const { startDensityStub } = await import('./dry-run.mjs');
    stub = await startDensityStub();
    url = stub.url;
  }
  client = new PaperplanesHttpClient(url);
  if (options['cleanup-run']) {
    await cleanup(true);
    console.log('Verified cleanup for run ' + runId);
    return;
  }
  if (!workout || !options.out || (!dryRun && ((options.local ? options.host : !/^[\w.@:-]+$/.test(options.host ?? ''))
      || !/^\/[\w./-]+$/.test(options['host-script'] ?? '')))) throw new Error(usage);
  const profile = options.profile ?? workout.profile;
  const holdMs = Number(options['hold-seconds']) * 1000;
  const baselineTrials = Number(options['baseline-trials']);
  if (!Number.isInteger(baselineTrials) || baselineTrials < 5 || baselineTrials > 20 ||
      (!options.local && baselineTrials !== 20)) throw new Error('Short baselines are for --local runs');
  if (!/^[a-z0-9][a-z0-9-]*$/.test(profile) || !Number.isSafeInteger(holdMs) || holdMs < 20_000) {
    throw new Error('Use a valid profile ID and at least 20 seconds of hold time');
  }
  if (options.release && holdMs < 300_000) throw new Error('Release density requires a hold of at least 300 seconds');
  const out = options.out;
  report.capacity_reference = {
    disk_mib_s: Number(options['disk-mib-s'] ?? 0),
    disk_iops: Number(options['disk-iops'] ?? 0),
    uplink: options.uplink,
    uplink_mbit_s: Number(options['uplink-mbit-s'] ?? 0),
  };
  if (Object.values(report.capacity_reference).some((v) => typeof v === 'number' && (!Number.isFinite(v) || v < 0))
      || Boolean(options.uplink) !== Boolean(report.capacity_reference.uplink_mbit_s)) {
    throw new Error('Use nonnegative capacity references and supply --uplink and --uplink-mbit-s together');
  }
  mkdirSync(out);
  const { previous, startSeq } = await loadResume(out, holdMs, profile, baselineTrials);
  report.hold_ms = holdMs;
  report.large_diagnostics = Boolean(largeDiagnostics);
  report.cleanup = 'node bench/density/run.mjs --cleanup-run ' + runId + ' --approve-delete-created';
  const save = () => {
    writeFileSync(join(out, 'report.json'), JSON.stringify(report, null, 2) + '\n');
    writeFileSync(join(out, 'summary.md'), summary());
  };
  save();
  console.error('Density run ' + runId + ' (' + tier + '); recording to ' + out);

  let sampler;
  let needsCleanup = false;
  try {
    if (options.release) {
      report.runner_network = await measureRunnerNetwork(url, async () => {
        const { stdout } = await execute('ssh', [
          '-T', '-o', 'BatchMode=yes', '-o', 'ConnectTimeout=5', '--', options.host,
          'sudo', '-n', 'python3', '-B', options['host-script'], '--ec2-placement',
        ], { timeout: 15_000 });
        return JSON.parse(stdout);
      });
      requireQualifiedRunnerNetwork(report.runner_network);
      if (previous && !sameRunnerNetwork(previous.runner_network, report.runner_network)) {
        throw new Error('Release density can only resume on the original qualified runner-to-fixture path');
      }
    }
    if ((await request('GET')).items.length) throw new Error('Runtime API must start with an empty dedicated fleet');
    const samplePath = join(out, 'host.jsonl');
    sampler = stub ? stub.launchSampler(samplePath) : launchSampler(profile, samplePath, startSeq);
    const firstSample = await sampler.nextSample();
    if (options.uplink && !Object.hasOwn(firstSample.network, options.uplink)) {
      throw new Error('Uplink was not found in host telemetry: ' + options.uplink);
    }
    report.host = sampler.meta();
    report.operator_capacity = firstSample.node_diagnostics?.capacity;
    if (minimum && !report.operator_capacity) {
      throw new Error('Minimum-size trials require node_diagnostics.capacity from the oversubscription-capable runtime');
    }
    if (previous && (report.host.host !== previous.host.host
        || JSON.stringify(report.host.profile) !== JSON.stringify(previous.host.profile)
        || report.host.cpu.physical !== previous.host.cpu.physical
        || report.host.block_major_minor !== previous.host.block_major_minor
        || ['cpu_oversubscription', 'memory_oversubscription', 'memory_reserve_mib',
          'vcpu_limit', 'memory_limit_mib'].some((key) =>
          report.operator_capacity?.[key] !== previous.operator_capacity?.[key])
        || Object.entries(report.host.services).some(([unit, service]) => service.sha256 !== previous.host.services[unit]?.sha256))) {
      throw new Error('Resume requires the original host, runtime, profile and block device');
    }
    const { resources, start, lifecycle } = report.host.profile;
    if (resources.vcpu !== workout.vcpu || resources.memory_mb !== workout.memory || resources.disk_mb !== workout.disk
        || start.mode !== workout.mode || lifecycle.mode !== 'delete') {
      throw new Error('Installed profile does not match the tier allocation, start mode and delete lifecycle');
    }
    const physical = report.host.cpu.physical;
    const serverLimit = Number(report.host.services['paperplanes-server'].flags['--max-sandboxes'] ?? 64);
    const profileLimit = report.host.profile.admission.max_per_node;
    report.admission_limit = {
      server: serverLimit, profile: profileLimit, effective: Math.min(serverLimit, profileLimit),
    };
    // Use the node's logical-CPU denominator when operator policy is active. Old
    // reports used physical cores; preserve that convention for older releases.
    const cpuBase = report.operator_capacity?.host_logical_cpus ?? physical;
    report.cpu_ratio_denominator = report.operator_capacity ? 'logical' : 'physical';
    report.counts = planCounts(cpuBase, workout.vcpu, report.admission_limit.effective, dryRun ? '2' : options.counts);
    const maxRequests = Math.max(256, report.counts.at(-1));

    async function measureRound(count, label, full, roundHoldMs) {
      assertRunning();
      // A fresh pool gives every cohort the proxy's full request and age budgets.
      await client.close();
      const next = openTrialTransport(url, maxRequests);
      client = next.client;
      trialTransport = next.evidence;
      needsCleanup = true;
      const round = await trial(sampler, count, label, full, profile, dryRun ? 0 : roundHoldMs);
      round.transport = structuredClone(trialTransport);
      trialTransport = undefined;
      round.metrics = metricSummary([round]);
      round.reasons = assess(round, null, full ? holdMetrics : ['create']);
      const ambiguous = round.vms.some(({ failure }) => failure?.stage === 'create' && failure.status === undefined);
      await cleanup(ambiguous);
      for (const vm of round.vms) if (vm.id) completedIds.add(vm.id);
      needsCleanup = false;
      await sleep(settlingMs);
      return round;
    }

    async function measure(count, label, full, target, roundCount = 1, holdBudget = holdMs) {
      const rounds = [];
      for (let index = 1; index <= roundCount; index++) {
        const round = await measureRound(count, roundCount === 1 ? label : `${label}-round-${index}`,
          full, holdBudget / roundCount);
        rounds.push(round);
        if (round.reasons.length) break;
      }
      const step = { ...rounds[0], label, ratio: count * workout.vcpu / cpuBase };
      if (rounds.length > 1) step.rounds = rounds;
      step.metrics = metricSummary(rounds, measureLatency ? latencySamples : Infinity);
      target.push(step);
      step.reasons = assess(step, measureLatency ? report.baseline : null, full ? holdMetrics : ['create'], { gateSizing });
      save();
      console.error(label + ': N=' + count + ' ' + (step.reasons.join(', ') || 'pass'));
      return step;
    }

    async function measureCohort(...args) {
      const step = await measure(...args);
      if (step.transport_interrupted) throw new Error(step.label + ': transport interruption invalidated the cohort');
    }

    if (capacityOnly) {
      for (const count of report.counts) {
        await measureCohort(count, `capacity-${count}`, true, report.steps);
      }
      return;
    }

    if (previous) {
      report.resumed_from = previous.run_id;
      report.baseline_trials = previous.baseline_trials;
      report.baseline_attempts = previous.baseline_attempts ?? previous.baseline_trials;
      report.steps = previous.steps;
      for (const trial of [...report.baseline_attempts, ...report.steps]) {
        for (const round of trial.rounds ?? [trial]) {
          for (const id of round.host_vmm_ids ?? []) completedIds.add(id);
        }
      }
      for (const [i, baseline] of report.baseline_trials.entries()) {
        baseline.metrics = metricSummary([baseline]);
        baseline.reasons = assess(baseline, null, measureLatency || i < 5 ? holdMetrics : ['create']);
        if (baseline.reasons.length) throw new Error('Resumed baseline failed: ' + baseline.reasons.join(', '));
      }
    } else {
      const rounds = measureLatency ? Math.ceil(latencySamples / baselineTrials) : 1;
      const baselineHold = measureLatency ? 5 * holdMs / baselineTrials : holdMs;
      for (let i = 1; i <= baselineTrials; i++) {
        let baseline;
        for (let attempt = 1; attempt <= 2; attempt++) {
          baseline = await measure(1, `baseline-${i}-attempt-${attempt}`, measureLatency || i <= 5,
            report.baseline_attempts, rounds, baselineHold);
          if (!baseline.reasons.length) break;
        }
        report.baseline_trials.push(baseline);
        save();
        if (baseline.reasons.length) throw new Error('Single-VM baseline failed: ' + baseline.reasons.join(', '));
      }
    }
    const metricLimit = measureLatency ? latencySamples : Infinity;
    report.baseline = metricSummary(report.baseline_trials, metricLimit);
    for (const step of report.steps) {
      step.metrics = metricSummary([step], metricLimit);
      step.reasons = assess(step, healthOnly ? null : report.baseline, holdMetrics, { gateSizing });
    }
    save();
    const verdict = (count, confirmPass) => count === 1 ? true : confirmedOutcome(count, report.steps, async (n) => {
      const attempt = report.steps.filter((step) => step.count === n).length + 1;
      const rounds = measureLatency ? Math.max(2, Math.ceil(latencySamples / n)) : 1;
      await measureCohort(n, `density-${n}-attempt-${attempt}`, true, report.steps, rounds);
    }, confirmPass);
    let pass = 1;
    let fail;
    for (const count of report.counts) {
      if (!await verdict(count, false)) {
        fail = count;
        break;
      }
      pass = count;
    }
    while (true) {
      while (fail && fail - pass > 1) {
        const count = Math.floor((fail + pass) / 2);
        if (await verdict(count, false)) pass = count;
        else fail = count;
      }
      if (await verdict(pass, true)) break;
      fail = pass;
      pass = Math.max(1, ...report.steps.filter((step) => step.count < fail && !step.reasons.length).map((step) => step.count));
    }
    assertRunning();
    const failed = report.steps.filter((step) => step.count === fail && step.reasons.length);
    report.knee = { last_pass: pass, first_fail: fail ?? null, evidence: [...new Set(failed.flatMap((step) => step.evidence))],
      passing_attempts: pass === 1 ? report.baseline_trials.length : report.steps.filter((step) => step.count === pass && !step.reasons.length).length,
      failing_attempts: failed.length };
    const passing = report.steps.filter((step) => step.count <= pass && !step.reasons.length).map((step) => step.count);
    report.overcommit = ratioCounts(cpuBase, workout.vcpu).map((target, i) => ({
      cap: 2 ** i, target,
      status: target < 1 ? 'one VM exceeds cap'
        : target === 1 || passing.includes(target) ? 'tested and passed'
        : target === fail ? 'tested and degraded'
        : fail && target > fail ? 'above first degradation'
        : 'target untested',
      last_pass: target < 1 ? null : Math.max(1, ...passing.filter((count) => count <= target)),
    }));
  } catch (error) {
    report.error = failureOf(error, 'controller');
    if (trialTransport) report.error.transport_evidence = structuredClone(trialTransport);
    throw error;
  } finally {
    try {
      if (needsCleanup) await cleanup(true);
    } catch (error) {
      report.cleanup_error = failureOf(error, 'cleanup');
      console.error(report.cleanup);
      throw error;
    } finally {
      try {
        await sampler?.close();
      } catch (error) {
        report.error ??= failureOf(error, 'telemetry');
        throw error;
      } finally {
        report.completed_at = new Date().toISOString();
        save();
      }
    }
  }
  console.log(summary());
}

try {
  await main();
} finally {
  try { await client?.close(); } finally { await stub?.close(); }
}
