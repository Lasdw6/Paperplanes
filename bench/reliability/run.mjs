import { execFile } from 'node:child_process';
import { createHash, randomBytes, randomInt, randomUUID } from 'node:crypto';
import { appendFileSync, createReadStream, mkdirSync, readFileSync, renameSync, statSync, writeFileSync } from 'node:fs';
import { join, relative, sep } from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as sleep } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { isDeepStrictEqual, parseArgs, promisify } from 'node:util';
import { PaperplanesHttpClient } from '../../clients/node/index.js';
import { describeRunnerNetwork, measureRunnerNetwork, requireQualifiedRunnerNetwork, sameRunnerNetwork } from '../density/runner-network.mjs';
import { workloads } from '../density/workloads.mjs';
import { archiveEvent, archiveHost, archiveReport, archiveInputs, archiveLogs, archivedHookFailure, hookEvidence, readVerifiedArchive } from './archive.mjs';
import { confirmResourceAudit, observeReconciliation } from './audit.mjs';
import { platformReturnTimeoutMs, readHostState, rebootInterruption, rebootTiming } from './interruptions.mjs';
import { verifyPilotArtifact } from './pilot-artifact.mjs';
import { replaySoak } from './replay.mjs';
import { defaultCommandGapMs, nodeContinuity, preservesNode, runtimeIdentity, upgradeCommandGaps } from './runtime-evidence.mjs';
import { releasePredecessor, runtimeVersionPattern, stagedBaselinePattern, verifyRuntimeReleases } from './runtime-releases.mjs';
import { attemptFault, checkCredits, confirmedHostMemoryPressure, confirmedNearFull, createOutcome, execOutcome, evidenceFormat, exposure, faultSandboxes, faultScenario, finishSandboxDelete, freshContinuity, killVmmTargets, leftovers, missingInventories, nodeContinuityCheck, nodeRestartFault, observeSandboxSample, offlineSli, plannedLossReplayVersion, preFaultLosses, recoveryAfter, recoveryProbeRole, releaseGate, replacementGeneration, retiringSandbox, scenarios, scoreFault, simultaneousRoleExposure, SoakCounters, storageAdmissions, storageProxyErrorHeader, storageProxyErrorMarker, storageProxySamples, summarizeProbes, unexpectedNeighborDeaths, unattributedNetwork, untrackedFindings, verifiedExec, verifyGuestLiveness } from './results.mjs';

const { values: options } = parseArgs({ options: {
  density: { type: 'string' }, fraction: { type: 'string', default: '0.8' },
  seconds: { type: 'string', default: '86400' }, out: { type: 'string' },
  host: { type: 'string' }, local: { type: 'boolean' }, 'host-script': { type: 'string' },
  'fault-plan': { type: 'string' }, 'approve-faults': { type: 'boolean' },
  'probe-interval-ms': { type: 'string', default: '1000' },
  'max-command-gap-ms': { type: 'string', default: String(defaultCommandGapMs) },
  'approve-delete-created': { type: 'boolean' }, 'cleanup-run': { type: 'string' },
  'clone-hook': { type: 'string' }, 'clone-at': { type: 'string' },
  'host-state': { type: 'string' },
  'package-guard': { type: 'boolean' }, 'pilot-archive': { type: 'string' },
  'runtime-release': { type: 'string' }, 'staged-runtime-baseline': { type: 'string' },
  release: { type: 'boolean' }, help: { type: 'boolean' },
} });
const usage = 'node bench/reliability/run.mjs --density REPORT --fraction 0.8 --seconds 86400 ' +
  '(--host USER@HOST | --local) --host-script /ABS/host.py --out NEW_DIR --approve-delete-created ' +
  '[--fault-plan FILE --approve-faults] [--probe-interval-ms 1000] [--max-command-gap-ms 30000] ' +
  '[--clone-hook /ABS/PROGRAM --clone-at SECONDS] [--host-state FILE] [--package-guard] [--pilot-archive FILE] ' +
  '[--release --runtime-release VERSION [--staged-runtime-baseline TAG@COMMIT:SHA256]]';
if (options.help) {
  console.log(usage);
  process.exit(0);
}

const { PP_BENCH_URL: url, PP_BENCH_OPERATE_TOKEN: operate, PP_BENCH_ADMIN_TOKEN: admin } = process.env;
if (!url || !operate || !admin || !options['approve-delete-created']) throw new Error(usage);
const runLabel = 'bench.reliability.run';
const roleLabel = 'bench.reliability.role';
const isUuid = (id) => typeof id === 'string' && /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.test(id);
const runId = options['cleanup-run'] ?? randomUUID();
if (!isUuid(runId)) throw new Error('Invalid run UUID');

const client = new PaperplanesHttpClient(url);
const execute = promisify(execFile);
const safeEnv = Object.fromEntries(Object.entries(process.env).filter(([name]) => !name.startsWith('PP_BENCH_')));
const json = (file) => JSON.parse(readFileSync(file, 'utf8'));
const calculate = (min, max, value) => Number.isSafeInteger(value) && value >= min && value <= max;
const instanceOf = (sample, vm) => sample?.node_diagnostics?.instances
  .find((instance) => instance.sandbox_id === vm.id && !instance.internal)?.instance_id ?? vm.instance;
const hasVmm = (sample, vm) => Boolean(sample?.cgroups[instanceOf(sample, vm)]?.length);
const guestMarker = '/root/.paperplanes-reliability-marker';
const sampleMs = 5000;
const cleanupGraceMs = 60_000;
const reconciliationGraceMs = 30_000;
const probeTimeoutMs = 25_000;
const probeIntervalMs = Number(options['probe-interval-ms']);
const maxCommandGapMs = Number(options['max-command-gap-ms']);
const known = new Set();
const live = new Map();
const plannedLosses = new Map();
const history = [];
const networkHistory = {};
const hostTrends = new Map();
const interruptions = [];
const hostLost = new AbortController();
const soakStop = new AbortController();
let counters = new SoakCounters(plannedLossReplayVersion);
let counterRefresh = Promise.resolve();
let eventsDuringRefresh;
let terminalInterruption;
let ambiguousCreate = false;
const faults = [];
let activeFault;
let retiringProbe;
let pendingProbeKey;
const acknowledgedProbes = new Set();
const workloadCreates = new Set();
const workloadPreparations = new Set();
const workloadMutations = new Set();
let workloadAdmission;
let wakeVmmSelection;
let started;
let deadline;
let lastHost;
let lastHostRequested;
let lastHostReceived;
let pendingHostSamples = 0;
let nextSampleId = 0;
let baseline;
let warmed;
let measuredMs = 0;
let sampling;
let report;
let releaseReplay;
let runningRuntime;

for (const sig of ['SIGINT', 'SIGTERM']) process.on(sig, () => soakStop.abort());

function record(event, at = performance.now()) {
  if (started === undefined) return;
  const row = { time_ms: Date.now(), elapsed_ms: at - started, observed_elapsed_ms: performance.now() - started, ...event };
  if (row.operation !== 'fault' || row.fault === undefined) {
    row.fault = attemptFault(row, activeFault ? [...faults, activeFault] : faults, plannedLosses);
  }
  appendFileSync(join(options.out, 'events.jsonl'), JSON.stringify(archiveEvent(row)) + '\n');
  counters.add(row, deadline - started, interruptions, evidenceFormat);
  eventsDuringRefresh?.push(row);
  if (activeFault && (row.operation === 'survival' ? row.observed_elapsed_ms >= activeFault.elapsed_start_ms :
    attemptFault(row, [{ ...activeFault, sli_end_elapsed_ms: undefined }]) === activeFault.index)) {
    activeFault.events.push(row);
  }
  if (row.operation === 'create' && row.role !== recoveryProbeRole && row.outcome === 'failed' && !row.status) {
    ambiguousCreate = true;
  }
}

function refreshCounters() {
  counterRefresh = counterRefresh.then(async () => {
    // Independent host evidence can arrive after affected requests were logged.
    const file = join(options.out, 'events.jsonl');
    const input = createReadStream(file, { end: statSync(file).size - 1 });
    const updated = new SoakCounters(plannedLossReplayVersion);
    const windows = [...interruptions];
    const faultWindows = activeFault ? [...faults, { ...activeFault }] : [...faults];
    const add = (row) => updated.add({ ...row, fault: attemptFault(row, faultWindows, plannedLosses) },
      deadline - started, windows, evidenceFormat);
    eventsDuringRefresh = [];
    try {
      for await (const line of createInterface({ input, crlfDelay: Infinity })) {
        add(JSON.parse(line));
      }
      for (const row of eventsDuringRefresh) add(row);
      counters = updated;
    } finally {
      eventsDuringRefresh = undefined;
    }
    save();
  }).catch((error) => {
    soakStop.abort();
    report.error ??= error.message;
  });
  return counterRefresh;
}

function observeHostState() {
  // Let outstanding samples settle so a successful reply can contradict the claim.
  if (!options['host-state'] || pendingHostSamples || terminalInterruption || report.host_state_error) return;
  try {
    terminalInterruption = readHostState(options['host-state'], {
      runId, startedUnixMs: report.started_unix_ms, lastHostReceived, now: Date.now(),
    });
  } catch (error) {
    report.host_state_error = error.message;
    soakStop.abort();
    measuredMs = Math.min(deadline - started, performance.now() - started);
    save();
    return;
  }
  if (!terminalInterruption) return;
  interruptions.push(terminalInterruption);
  record({ operation: 'host-interruption', outcome: terminalInterruption.cause, ...terminalInterruption });
  measuredMs = Math.min(deadline - started, performance.now() - started);
  soakStop.abort();
  hostLost.abort();
  void refreshCounters();
}

async function host(args, timeout = 15_000) {
  hostLost.signal.throwIfAborted();
  const command = ['sudo', '-n', 'python3', '-B', options['host-script'], ...args];
  const transport = options.local ? command : ['ssh', '-T', '-o', 'BatchMode=yes',
    '-o', 'ConnectTimeout=5', '-o', 'ServerAliveInterval=5', '-o', 'ServerAliveCountMax=2',
    '--', options.host, ...command];
  const [bin, ...argv] = transport;
  const result = await execute(bin, argv, {
    timeout: Math.max(1, Math.ceil(timeout)), maxBuffer: 16 * 1024 * 1024, env: safeEnv, signal: hostLost.signal,
  });
  return JSON.parse(result.stdout);
}

async function snapshot(check = false, timeout) {
  const requested = performance.now();
  let result;
  let receivedUnix;
  pendingHostSamples++;
  try {
    result = await host(check ? ['sample', '--check'] : ['sample'], timeout);
    receivedUnix = Date.now();
    const observedAt = performance.now();
    result = { ...result, sample_id: ++nextSampleId, runner_unix_ms: receivedUnix,
      elapsed_ms: started === undefined ? null : requested - started,
      observed_elapsed_ms: started === undefined ? null : observedAt - started, fault: activeFault?.index };
    appendFileSync(join(options.out, 'host.jsonl'), JSON.stringify(archiveHost(result)) + '\n');
    lastHostReceived = receivedUnix;
    if (lastHostRequested === undefined || requested > lastHostRequested) {
      lastHost = result;
      lastHostRequested = requested;
    }
  } finally {
    pendingHostSamples--;
    if (started !== undefined) observeHostState();
  }
  if (activeFault?.oldBoot && activeFault.elapsed_start_ms !== undefined &&
      requested - started >= activeFault.elapsed_start_ms && result.boot_id) {
    if (result.boot_id === activeFault.oldBoot) activeFault.lastOldBootUnixMs = receivedUnix;
    else activeFault.firstNewBoot ??= { boot_id: result.boot_id, received_unix_ms: receivedUnix };
  }
  if (activeFault?.elapsed_start_ms !== undefined && requested - started >= activeFault.elapsed_start_ms) {
    activeFault.nodeSamples?.push(result);
    activeFault.storageHostSamples?.push(result);
    activeFault.pressureHostSamples?.push({ unix_ms: result.unix_ms, sandbox_fs: result.sandbox_fs,
      memory_kib: result.memory_kib, oom_kills: result.oom_kills });
    activeFault.generations.push({ requested, sample_id: result.sample_id, unix_ms: result.unix_ms, services: result.services });
    if (activeFault.storageHostSamples && result.state_mount?.writable !== true &&
        !result.services['paperplanes-server']) {
      activeFault.state_mount_outages ??= [];
      activeFault.state_mount_outages.push({ unix_ms: result.unix_ms, mount: result.state_mount ?? null });
    }
  } else if (started !== undefined && !retiringProbe && !pendingProbeKey) updateHostTrends(result);
  for (const vm of live.values()) {
    const present = hasVmm(result, vm);
    if (!observeSandboxSample(vm, requested, present)) continue;
    vm.instance = instanceOf(result, vm);
    if (vm.instance) {
      networkHistory[vm.id] = {
        ...networkHistory[vm.id], ...result.jails[vm.instance]?.network, instance_id: vm.instance,
      };
    }
    if (present) {
      vm.present = true;
      vm.boot = result.boot_id;
      vm.missing = undefined;
    } else if (requested >= (vm.lastLiveAt ?? vm.born) && (vm.present ||
        (result.node_diagnostics && result.sqlite.active) ||
        result.sqlite.active?.[vm.id] || (vm.instance && result.jails[vm.instance]))) {
      const injected = activeFault?.elapsed_start_ms !== undefined && requested - started >= activeFault.elapsed_start_ms;
      vm.missing ??= { at: requested, fault: injected ? activeFault.index : undefined,
        planned: injected && (
          ((activeFault.name === 'reboot' || activeFault.name === 'crash-host') &&
            activeFault.firstNewBoot && vm.boot === activeFault.oldBoot) ||
          activeFault.fleet?.has(vm.id) ||
          (activeFault.before.has(vm.id) && activeFault.spec.losesFleet)) };
      if (requested - vm.missing.at >= sampleMs) {
        const vmmTarget = activeFault?.index === vm.missing.fault && activeFault?.vmm_targets?.includes(vm.id);
        // A host sample can see the killed process before the injector names its victim.
        if (vmmTarget && !activeFault.injection) continue;
        const planned = vm.missing.planned || (vmmTarget && activeFault.injection.victim === vm.id);
        vm.end = vm.missing.at;
        vm.death = true;
        vm.deathFault = vm.missing.fault;
        live.delete(vm.id);
        const outcome = vm.deleteStarted <= vm.end ? 'retired' : planned ? 'planned-loss' : 'death';
        record({ operation: 'survival', outcome, id: vm.id, role: vm.role, fault: vm.deathFault }, vm.end);
      }
    }
  }
  return result;
}

function updateHostTrends(sample) {
  const node = sample.services['paperplanes-node'];
  const server = sample.services['paperplanes-server'];
  if (!node || !server || !sample.sqlite.active) return;
  const vms = Object.values(sample.cgroups).flat();
  const customers = Object.keys(sample.sqlite.active).length;
  const key = [sample.boot_id, node.pid, server.pid, customers, vms.length].join(':');
  const data = {
    unix_ms: sample.unix_ms, node_rss_kib: node.rss_kib?.VmRSS, node_fds: node.fds,
    server_rss_kib: server.rss_kib?.VmRSS, server_fds: server.fds,
    vmm_fds: vms.reduce((sum, process) => sum + (process.fds ?? 0), 0),
    vmm_rss_kib: vms.reduce((sum, process) => sum + (process.rss_kib?.VmRSS ?? 0), 0),
    netns: sample.netns.length, conntrack: sample.conntrack.count?.trim(),
    sandbox_free_bytes: sample.sandbox_fs.available_bytes, state_free_bytes: sample.state_fs.available_bytes,
  };
  if (!hostTrends.has(key)) hostTrends.set(key, { customers, vms: vms.length, first: data, samples: 0 });
  const group = hostTrends.get(key);
  group.last = data;
  group.samples++;
}

async function sampleContinuously(closeRuntimeWindow) {
  while (active()) {
    const at = performance.now();
    try {
      await snapshot();
    } catch (error) {
      const remaining = Math.floor(sampleMs - (performance.now() - at));
      const retry = remaining > 0 && !activeFault && !soakStop.signal.aborted && !options.local && error.code === 255;
      let failure = { operation: 'host-sample', outcome: 'failed', duration_ms: performance.now() - at,
        error: commandFailure(error) };
      if (retry) {
        const retryAt = performance.now();
        try {
          await snapshot(false, remaining);
          if (performance.now() - at < sampleMs) failure.outcome = 'retried';
          record(failure, at);
        } catch (retryError) {
          record({ ...failure, outcome: 'retry-failed' }, at);
          failure = { ...failure, error: commandFailure(retryError), duration_ms: performance.now() - retryAt };
          record(failure, retryAt);
        }
      } else {
        record(failure, at);
      }
    }
    if (!soakStop.signal.aborted) await sleep(Math.max(0, Math.min(sampleMs, deadline - performance.now())));
  }
  // Close identity coverage at the deadline even if a workload lane is still
  // waiting for an in-flight command and the final checkpoint cannot start yet.
  if (closeRuntimeWindow && !terminalInterruption && performance.now() >= deadline) {
    const at = performance.now();
    try {
      await snapshot();
    } catch (error) {
      record({ operation: 'host-sample', outcome: 'failed', duration_ms: performance.now() - at,
        error: commandFailure(error) }, at);
    }
  }
}

function commandFailure(error) {
  return { code: error.code, signal: error.signal,
    message: error.message.split('\n')[0], stderr: error.stderr?.trim().slice(-2048) };
}

async function packageGuard() {
  const script = fileURLToPath(new URL('./packages.sh', import.meta.url));
  const local = async () => JSON.parse((await execute('sudo', ['-n', 'bash', script, 'status'],
    { timeout: 15_000, env: safeEnv })).stdout);
  const checks = await Promise.allSettled([local(), options.local ? local() : host(['package-status'])]);
  return Object.fromEntries(checks.map((result, index) => [index === 0 ? 'runner' : 'fixture',
    result.status === 'fulfilled' ? result.value : { error: commandFailure(result.reason) }]));
}

async function request(method, path, data, key, timeout = probeTimeoutMs, binary = false, signal = hostLost.signal) {
  hostLost.signal.throwIfAborted();
  try {
    const response = await client.request('/v0/sandboxes' + path, {
      method,
      headers: {
        Authorization: 'Bearer ' + (method === 'DELETE' ? admin : operate),
        ...(data && { 'Content-Type': binary ? 'application/octet-stream' : 'application/json' }),
        ...(key && { 'Idempotency-Key': key }),
      },
      body: binary ? data : data && JSON.stringify(data),
      signal: AbortSignal.any([hostLost.signal, signal, AbortSignal.timeout(timeout)]),
    });
    const body = response.status === 204 ? undefined : binary && response.ok
      ? Buffer.from(await response.arrayBuffer()) : await response.json().catch(() => undefined);
    return { status: response.status, body,
      ...([502, 504].includes(response.status) && response.headers.get(storageProxyErrorHeader) === storageProxyErrorMarker &&
        { proxy_upstream_unavailable: true }) };
  } catch (error) {
    return { error: error.cause?.code ?? error.name };
  }
}

async function inventory({ timeout, signal } = {}) {
  const reply = await request('GET', '', undefined, undefined, timeout, false, signal);
  if (reply.status !== 200 || !Array.isArray(reply.body?.items)) {
    throw new Error('Unable to read API inventory: ' + (reply.status ?? reply.error));
  }
  return reply.body.items;
}

async function create(role, key = randomUUID(), { retry = false, attempt_id } = {}) {
  const at = performance.now();
  const wall = Date.now();
  const reply = await request('POST', '', {
    profile_id: 'agent', labels: { [runLabel]: runId, [roleLabel]: role },
  }, key);
  const data = reply.body;
  const owned = isUuid(data?.id) && data.labels?.[runLabel] === runId && !Object.hasOwn(data.labels, 'ppr.ignore');
  let outcome = createOutcome(reply.status, data);
  if (outcome === 'ok' && !owned) outcome = 'failed';
  const id = outcome === 'ok' ? data.id : undefined;
  record({ operation: 'create', role, id, key, attempt_id, started_ms: wall, outcome, status: reply.status, state: id ? 'running' : undefined,
    phase: retry ? 'probe-reconcile' : undefined, proxy_upstream_unavailable: reply.proxy_upstream_unavailable,
    error: reply.error ?? data?.error, duration_ms: performance.now() - at }, at);
  if (!id) return { outcome, ambiguous: reply.status === undefined ||
    (reply.status === 201 && !(owned && data.state === 'dead')) };
  const vm = { id, role, born: performance.now(), seed: randomUUID() };
  vm.sha256 = createHash('sha256').update(vm.seed).digest('hex');
  known.add(id);
  history.push(vm);
  live.set(id, vm);
  return { vm, outcome };
}

async function guest(vm, phase, argv, { timeout = 15_000, expectedTimeout = false, stdout, attempt_id } = {}) {
  if (vm.pendingVmmLoss) await vm.pendingVmmLoss;
  if (vm.plannedLoss) return false;
  const at = performance.now();
  const wall = Date.now();
  const reply = await request('POST', '/' + vm.id + '/exec', { argv, timeout_ms: timeout },
    undefined, timeout + 5_000);
  let outcome = execOutcome(reply.status, reply.body, expectedTimeout);
  const observed = reply.body?.stdout?.trim();
  if (outcome === 'ok' && stdout !== undefined && observed !== stdout) outcome = 'failed';
  verifyGuestLiveness(vm, outcome, performance.now());
  const marker = ['fsync-marker', 'heartbeat'].includes(phase);
  const evidence = marker && outcome === 'ok' ? {
    marker_expected_sha256: stdout.split(' ')[0], marker_observed_sha256: observed.split(' ')[0],
  } : {};
  record({ operation: 'exec', phase, role: vm.role, id: vm.id, attempt_id, started_ms: wall, outcome,
    status: reply.status, error: reply.error ?? reply.body?.error, exit_code: reply.body?.exit_code,
    stderr: !marker && outcome === 'failed' ? reply.body?.stderr?.slice(-512) : undefined, ...evidence,
    duration_ms: performance.now() - at }, at);
  return outcome === 'ok' || (expectedTimeout && outcome === 'timeout');
}

async function seed(vm, attempt_id) {
  const ok = await guest(vm, 'fsync-marker', ['sh', '-euc',
    'printf %s "$1" > "$2"; sync "$2"; sync /root; sha256sum "$2"',
    'reliability', vm.seed, guestMarker], { stdout: vm.sha256 + '  ' + guestMarker, attempt_id });
  vm.durable = ok;
  if (ok && vm.role !== recoveryProbeRole) wakeVmmSelection?.();
  return ok;
}

function heartbeat(vm) {
  return guest(vm, 'heartbeat', ['sha256sum', guestMarker], { stdout: vm.sha256 + '  ' + guestMarker });
}

async function transfer(vm) {
  const bytes = randomBytes(64 * 1024);
  const path = '/' + vm.id + '/files?path=/root/.paperplanes-reliability-transfer';
  for (const [operation, method, data] of [['upload', 'PUT', bytes], ['download', 'GET', undefined]]) {
    if (vm.pendingVmmLoss) await vm.pendingVmmLoss;
    if (vm.plannedLoss) return;
    const at = performance.now();
    const started_ms = Date.now();
    const reply = await request(method, path, data, undefined, probeTimeoutMs, true);
    const ok = method === 'PUT' ? reply.status === 204 : reply.status === 200 && bytes.equals(reply.body);
    record({ operation, id: vm.id, role: vm.role, started_ms, status: reply.status,
      duration_ms: performance.now() - at, outcome: ok ? 'ok' : 'failed', error: reply.error ?? reply.body?.error }, at);
    if (!ok) return;
  }
}

async function pause(vm, pauseVm) {
  if (vm.pendingVmmLoss) await vm.pendingVmmLoss;
  if (vm.plannedLoss) return false;
  const at = performance.now();
  const started_ms = Date.now();
  if (!pauseVm && vm.pausedAt !== undefined) {
    vm.pausedIntervals.push([vm.pausedAt, at]);
    vm.pausedAt = undefined;
  }
  const state = pauseVm ? 'paused' : 'running';
  const operation = pauseVm ? 'pause' : 'resume';
  const response = await request('POST', '/' + vm.id + '/' + operation);
  const ok = response.status === 200 && response.body?.state === state;
  if (ok && pauseVm) {
    vm.pausedIntervals ??= [];
    vm.pausedAt = performance.now();
  }
  record({ operation, id: vm.id, role: vm.role, outcome: ok ? 'ok' : 'failed', started_ms,
    status: response.status, state: ok ? state : undefined, error: response.error ?? response.body?.error,
    duration_ms: performance.now() - at }, at);
  return ok;
}

function workloadMutation(operation) {
  workloadMutations.add(operation);
  return operation.finally(() => workloadMutations.delete(operation));
}

async function destroy(vm) {
  const at = performance.now();
  const started_ms = Date.now();
  vm.deleteStarted ??= at;
  vm.lastDeleteStarted = at;
  vm.deleting = true;
  let response;
  try {
    response = await request('DELETE', '/' + vm.id);
  } finally {
    vm.deleting = false;
  }
  const ok = [204, 404].includes(response.status);
  if (ok) {
    finishSandboxDelete(vm, response.status, at);
    live.delete(vm.id);
  }
  record({ operation: 'delete', id: vm.id, role: vm.role, started_ms,
    outcome: response.status === 204 ? 'ok' : ok ? 'absent' : 'failed',
    status: response.status, error: response.error ?? response.body?.error,
    duration_ms: performance.now() - at }, at);
  return ok;
}

async function cleanup() {
  const until = performance.now() + cleanupGraceMs;
  let error;
  while (!terminalInterruption && performance.now() < until) {
    try {
      const owned = (await inventory()).filter((vm) => vm.labels?.[runLabel] === runId);
      for (const vm of owned) {
        if (!isUuid(vm.id) || Object.hasOwn(vm.labels, 'ppr.ignore')) throw new Error('Protected or invalid sandbox');
      }
      await Promise.all(owned.map((vm) => destroy(live.get(vm.id) ?? { ...vm, role: vm.labels[roleLabel] })));
      error = owned.length ? 'owned sandboxes still present' : undefined;
      if (!error && !options['cleanup-run'] && !ambiguousCreate && !pendingProbeKey) return;
    } catch (cause) {
      error = cause.message;
    }
    if (!terminalInterruption) await sleep(sampleMs);
  }
  if (error && !terminalInterruption) throw new Error('Cleanup incomplete: ' + error);
}

const active = () => !soakStop.signal.aborted && performance.now() < deadline;

async function until(at, vm) {
  while (active() && !vm?.plannedLoss) {
    const remaining = at - performance.now();
    if (remaining <= 0) return;
    await sleep(Math.min(500, remaining));
  }
}

async function ci(vm, firstExec) {
  if (!firstExec || (activeFault && activeFault.spec.storage)) return;
  const fixture = workloads.agent;
  await transfer(vm);
  if (!await guest(vm, 'fixture', fixture.prepare, { timeout: 30_000 })) return;
  for (const [phase, argv] of fixture.phases) {
    if (!await guest(vm, phase, argv, { timeout: 60_000 })) return;
  }
}

async function session(vm, firstExec, lifetime, interval) {
  if (!firstExec) return;
  const end = Math.min(deadline, performance.now() + lifetime);
  let laps = 0;
  const waitForSessions = async () => {
    while (active() && activeFault?.suspendsSessions) await sleep(100);
  };
  const available = () => active() && !vm.death && !vm.plannedLoss;
  while (available() && (performance.now() < end || activeFault?.before.has(vm.id))) {
    if (activeFault?.suspendsSessions) await waitForSessions();
    if (!available()) break;
    if (vm.role === 'parked') await workloadMutation(pause(vm, true));
    await until(activeFault?.before.has(vm.id) ? performance.now() + interval : Math.min(end, performance.now() + interval), vm);
    if (!available()) break;
    if (activeFault?.suspendsSessions) await waitForSessions();
    if (!available()) break;
    if (vm.role === 'parked' && !await workloadMutation(pause(vm, false))) continue;
    await heartbeat(vm);
    if (vm.role === 'agent' && laps % 4 === 0) await transfer(vm);
    if (vm.role === 'agent' && ++laps % 8 === 0) {
      await guest(vm, 'customer-timeout', ['sleep', '60'], { timeout: 100, expectedTimeout: true });
    }
  }
}

function preserveForFault(vm) {
  if (vm.pendingVmmLoss || activeFault?.name === 'upgrade' || activeFault?.preserves_node ||
      (activeFault?.name === 'crash-host' && workloadAdmission)) return true;
  return Boolean(activeFault?.spec.losesFleet && (activeFault.fleet?.has(vm.id) || activeFault.before.has(vm.id)));
}

async function lane(roles, duration, index) {
  let turn = 0;
  let retiring;
  while (active()) {
    if (retiring?.plannedLoss) retiring = undefined;
    if (retiring) {
      if (preserveForFault(retiring)) {
        await until(performance.now() + sampleMs);
        continue;
      }
      if (!retiring.death && !await workloadMutation(destroy(retiring))) {
        await until(performance.now() + 2000);
        continue;
      }
      retiring = undefined;
    }
    if (workloadAdmission) {
      await workloadAdmission.promise;
      continue;
    }
    const role = roles[turn++ % roles.length];
    const creating = create(role);
    workloadCreates.add(creating);
    const preparing = creating.finally(() => workloadCreates.delete(creating))
      .then(async ({ vm }) => ({ vm, hasSeed: vm ? await seed(vm) : false }));
    workloadPreparations.add(preparing);
    const { vm, hasSeed } = await preparing.finally(() => workloadPreparations.delete(preparing));
    if (vm) {
      if (role === 'ci') await ci(vm, hasSeed);
      else {
        const localDwell = Math.max(15_000, Math.min(120_000, duration / 12));
        const lifetime = duration < 3_600_000 ? localDwell * (roles.length === 1 ? 3 : 1)
          : role === 'agent' ? (4 + (index % 3)) * 3_600_000 : 30 * 60_000;
        await session(vm, hasSeed, lifetime, duration < 3_600_000 ? 10_000 : 30_000);
      }
      if (vm.plannedLoss) continue;
      if (!terminalInterruption && !vm.death && !preserveForFault(vm) && !await workloadMutation(destroy(vm))) retiring = vm;
      // Wait for host evidence instead of hiding a fault victim with an API DELETE.
      while (active() && !vm.death && !vm.plannedLoss && preserveForFault(vm)) await until(performance.now() + sampleMs, vm);
      if (!vm.death && !vm.plannedLoss && live.has(vm.id) && !retiring && active() && !await workloadMutation(destroy(vm))) retiring = vm;
    }
    await until(performance.now() + (vm ? 500 : 2000));
  }
}

function recordProbeCleanup(at, started_ms, vm, outcome) {
  record({ operation: 'recovery-probe', role: recoveryProbeRole, id: vm.id, started_ms,
    phase: 'probe-cleanup', outcome, duration_ms: performance.now() - at }, at);
}

async function recoveryProbe() {
  const at = performance.now();
  const started_ms = Date.now();
  if (retiringProbe) {
    if (acknowledgedProbes.has(retiringProbe.id)) {
      retiringProbe = undefined;
      return;
    }
    if (await destroy(retiringProbe)) {
      acknowledgedProbes.add(retiringProbe.id);
      recordProbeCleanup(at, started_ms, retiringProbe, 'ok');
      retiringProbe = undefined;
    } else recordProbeCleanup(at, started_ms, retiringProbe, 'failed');
    return;
  }
  const retry = pendingProbeKey !== undefined;
  const key = pendingProbeKey ?? randomUUID();
  const attempt_id = randomUUID();
  const finish = (outcome, id) => record({ operation: 'recovery-probe', role: recoveryProbeRole, id,
    attempt_id, started_ms, outcome, retry: retry || undefined, duration_ms: performance.now() - at }, at);
  const { vm, outcome, ambiguous } = await create(recoveryProbeRole, key, { retry, attempt_id });
  // Resolve a potentially committed create with its original key before using the slot again.
  pendingProbeKey = ambiguous ? key : undefined;
  if (!vm) {
    finish(outcome);
    return;
  }
  if (acknowledgedProbes.has(vm.id)) {
    pendingProbeKey = undefined;
    live.delete(vm.id);
    finish('replayed', vm.id);
    return;
  }
  retiringProbe = vm;
  const seeded = await seed(vm, attempt_id);
  finish(seeded ? (retry ? 'reconciled' : 'ok') : 'failed', vm.id);
  if (!seeded) {
    if (!terminalInterruption && !await destroy(vm)) recordProbeCleanup(at, started_ms, vm, 'failed');
    else if (!terminalInterruption) {
      acknowledgedProbes.add(vm.id);
      retiringProbe = undefined;
    }
    return;
  }
  if (terminalInterruption) return;
  if (await destroy(vm)) {
    acknowledgedProbes.add(vm.id);
    retiringProbe = undefined;
  } else recordProbeCleanup(at, started_ms, vm, 'failed');
}

async function runFaultProbes(signal, shouldProbe) {
  while (active() && !signal.aborted && shouldProbe()) {
    const at = performance.now();
    await recoveryProbe();
    try {
      await sleep(Math.max(0, probeIntervalMs - (performance.now() - at)), undefined, { signal });
    } catch (error) {
      if (!signal.aborted) throw error;
    }
  }
}

async function observeRunnerPath(signal) {
  while (active() && !signal.aborted) {
    const at = performance.now();
    const started_ms = Date.now();
    let status;
    let error;
    try {
      status = (await client.request('/healthz', { signal: AbortSignal.timeout(2000) })).status;
    } catch (cause) {
      error = cause.cause?.code ?? cause.name;
    }
    record({ operation: 'runner-transport', started_ms, status, error,
      outcome: status === undefined ? 'failed' : 'ok', duration_ms: performance.now() - at }, at);
    await sleep(500, undefined, { signal }).catch((cause) => {
      if (!signal.aborted) throw cause;
    });
  }
}

function setupPlan(duration) {
  const plan = options['fault-plan'] ? json(options['fault-plan']) : [];
  if (!Array.isArray(plan) || (plan.length && !options['approve-faults'])) throw new Error('Approve fault injection on the dedicated host');
  const cloneAt = options['clone-hook'] ? Number(options['clone-at'] ?? 60) : undefined;
  if (cloneAt !== undefined && (!options['clone-hook'].startsWith('/') || !calculate(1, duration / 1000 - 1, cloneAt))) {
    throw new Error('Supply an absolute clone hook and a valid --clone-at');
  }
  let previous = 0;
  return plan.map(({ name, at, hold = 20, hook }, index) => {
    const spec = Object.hasOwn(scenarios, name) ? scenarios[name] : undefined;
    if (!spec || !calculate(Math.max(previous + 1, 15), duration / 1000 - 1, at) ||
        !calculate(5, 120, hold) || (spec.hook && !hook) ||
        (hook && (!Array.isArray(hook) || !hook[0]?.startsWith('/') || hook.some((v) => typeof v !== 'string')))) {
      throw new Error('Invalid scheduled fault: ' + name);
    }
    previous = at;
    return { index: index + 1, name, at, hold, hook, spec };
  });
}

async function runHook(argv, context, timeout) {
  let result;
  try {
    result = await execute(argv[0], argv.slice(1), {
      timeout, maxBuffer: 2 * 1024 * 1024, signal: hostLost.signal,
      env: { ...safeEnv, PP_RELIABILITY_CONTEXT: JSON.stringify(context) },
    });
  } catch (error) {
    // execFile errors can include the adapter's private command line and stderr.
    throw Object.assign(new Error('Fault adapter command failed'), {
      code: error.code, signal: error.signal, hookFailure: archivedHookFailure(error),
    });
  }
  try {
    return JSON.parse(result.stdout);
  } catch {
    throw new Error('Fault adapter did not return valid JSON');
  }
}

async function waitForPlatform(fault, resetAt) {
  const platformDeadline = performance.now() + Math.max(0, resetAt - Date.now()) + platformReturnTimeoutMs;
  while (active() && performance.now() < platformDeadline) {
    try {
      const { boot_id } = await host(['boot-id'], 8000);
      if (boot_id && boot_id !== fault.oldBoot) {
        return { boot_id, received_unix_ms: Date.now() };
      }
    } catch {
      // Full host samples retain the SSH diagnostics during the reboot.
    }
    await sleep(2000);
  }
}

function context(scoped, marked = [...live.values()]) {
  return { run_id: runId, scenario: scoped.name, hold_seconds: scoped.hold,
    boot_id: lastHost?.boot_id,
    markers: marked.filter((vm) => vm.role !== recoveryProbeRole && vm.durable && vm.instance)
      .map((vm) => ({ id: vm.id, instance_id: vm.instance, seed_sha256: vm.sha256, guest_path: guestMarker, role: vm.role })),
    api_url: url, storage_dir: report.host.services['paperplanes-node'].flags['--sandbox-dir'] };
}

async function guestOom(candidate) {
  const vm = candidate.find((vm) => vm.role === 'agent');
  if (!vm) throw new Error('Guest OOM requires a running agent sentinel');
  const vmstat = async () => {
    const reply = await request('POST', '/' + vm.id + '/exec', {
      argv: ['awk', '$1 == "oom_kill" {print $2}', '/proc/vmstat'], timeout_ms: 5000,
    });
    const value = reply.body?.stdout?.trim();
    if (reply.status !== 200 || reply.body?.exit_code !== 0 || !/^\d+$/.test(value)) {
      throw new Error('Unable to read guest oom_kill counter');
    }
    return Number(value);
  };
  const before = await vmstat();
  const reply = await request('POST', '/' + vm.id + '/exec', {
    argv: ['node', '-e', 'const held=[]; for (let i=0; i<64; i++) held.push(Buffer.alloc(32*1024*1024, 1));'],
    timeout_ms: 15_000,
  }, undefined, 20_000);
  const after = await vmstat();
  return { applied: true, sandbox_id: vm.id, oom_kill_delta: after - before,
    response_status: reply.status, exit_code: reply.body?.exit_code,
    reported_oom_kills: reply.body?.guest_oom_kills, heartbeat_ok: await heartbeat(vm) };
}

async function nodeProbe(fault, id, outcome) {
  const at = performance.now();
  const reply = await request('POST', '/' + id + '/exec', {
    argv: ['cat', '/proc/sys/kernel/random/boot_id'], timeout_ms: 1_000,
  }, undefined, 2_000);
  const boot = reply.body?.stdout?.trim();
  const row = { operation: 'fault', fault: fault.index, name: fault.name, outcome, id,
    elapsed_ms: at - started, duration_ms: performance.now() - at,
    status: reply.status, exit_code: reply.body?.exit_code, boot_id: isUuid(boot) ? boot : undefined };
  fault.nodeProbes.push(row);
  record(row, at);
  return row;
}

async function waitForVmmCohort(candidates, by) {
  let seeded = Promise.withResolvers();
  wakeVmmSelection = () => seeded.resolve();
  try {
    while (active() && performance.now() < by) {
      if (killVmmTargets(candidates()).length) return true;
      // Seeding wakes selection immediately. The timer notices stops and other liveness updates.
      await Promise.race([seeded.promise, sleep(Math.min(250, Math.max(0, by - performance.now())))]);
      seeded = Promise.withResolvers();
    }
    return false;
  } finally {
    wakeVmmSelection = undefined;
  }
}

async function faultRun(scheduled) {
  const { name, hold, hook } = scheduled;
  const preserving = nodeRestartFault(name) && preservesNode(runningRuntime);
  const upgrade = name === 'upgrade';
  const observeGuests = preserving || upgrade;
  const spec = faultScenario(name, preserving);
  const currentCandidates = () => faultSandboxes(live, name).filter((vm) => name !== 'kill-vmm' || !vm.missing);
  const cohortDeadline = () => Math.min(deadline, performance.now() + probeTimeoutMs);
  // A missing cohort can fail without inventory. This readiness check leaves every lane running.
  const cohortReady = name !== 'kill-vmm' || await waitForVmmCohort(currentCandidates, cohortDeadline());
  if (!active()) return;
  let candidate = name === 'crash-host' || name === 'kill-vmm' ? [] : currentCandidates();
  let victims = [];
  let vmmSelection;
  const releaseVmmSelection = () => {
    if (!vmmSelection) return;
    for (const vm of victims) delete vm.pendingVmmLoss;
    vmmSelection.resolve();
    vmmSelection = undefined;
  };
  const start = Date.now();
  const faultStarted = performance.now();
  const before = new Set(candidate.map((vm) => vm.id));
  const fleetAtStart = spec.losesFleet ? [...live.keys()] : [];
  const historyAtStart = history.length;
  let beforeHost = lastHost;
  const oldBoot = beforeHost?.boot_id;
  const fault = { ...scheduled, spec, start, before, oldBoot,
    suspendsSessions: observeGuests,
    ...(preserving && { preserves_node: true }),
    ...(observeGuests && { nodeSamples: [], nodeProbes: [] }),
    ...(['sqlite-fsync', 'sqlite-read-only'].includes(name) && { storageHostSamples: [] }),
    ...(['near-full-sandboxes', 'host-memory-pressure'].includes(name) && { pressureHostSamples: [] }),
    lastOldBootUnixMs: lastHostReceived, pendingRetirementAtStart: [...live.values()].filter(retiringSandbox)
      .map((vm) => vm.id),
    checks: [], events: [], generations: [] };
  activeFault = fault;
  record({ operation: 'fault', outcome: 'start', name, fault: fault.index });
  const check = (name, passed, evidence) =>
    fault.checks.push({ name, passed: passed === null ? null : Boolean(passed), evidence });
  const missingCohort = () =>
    check('VMM cohort available', false, 'VMM loss requires a seeded victim and a separate agent or parked sentinel');
  const probeStop = new AbortController();
  let probeTask;
  let runnerPathTask;
  let shouldProbe = () => true;
  let generationDeadline;
  const resumed = [];
  let guests;
  let guestBefore;
  let continuityReady;
  if (spec.losesFleet || preserving || name.startsWith('restart-') || name === 'upgrade') {
    workloadAdmission = Promise.withResolvers();
    fault.admission_pause_unix_ms = start;
    fault.admission_pause_elapsed_ms = faultStarted - started;
  }
  const resumeWorkload = () => {
    fault.suspendsSessions = false;
    workloadAdmission?.resolve();
    workloadAdmission = undefined;
  };
  const restorePausedGuests = async () => {
    const guests = resumed.splice(0);
    const restored = await Promise.all(guests.map((vm) => pause(vm, true)));
    if (restored.some((ok) => !ok)) check(nodeContinuityCheck, false);
    return restored.every(Boolean);
  };
  const preparePausedGuests = async () => {
    const prepared = await Promise.all(guests.filter(({ state }) => state === 'paused').map(async ({ id }) => {
      const vm = live.get(id);
      if (!vm || !await pause(vm, false)) return false;
      resumed.push(vm);
      return true;
    }));
    if (prepared.some((ok) => !ok)) throw new Error('Unable to resume every paused guest in the pre-fault cohort');
  };
  let successorObserved;
  try {
    if (!cohortReady) {
      missingCohort();
      return;
    }
    if (name === 'crash-host') await Promise.all(workloadPreparations);
    else if (workloadAdmission) await Promise.all(workloadCreates);
    if (preserving || name === 'upgrade' || name === 'crash-host') await Promise.all(workloadMutations);
    if (!active()) return;
    const inventoryStarted = performance.now();
    const timeout = Math.min(probeTimeoutMs, Math.max(1, Math.ceil(deadline - inventoryStarted)));
    const fleet = await inventory({ timeout, signal: soakStop.signal }).catch((error) => {
      if (active()) throw error;
    });
    if (!active()) return;
    if (fleet.some((vm) => vm.labels?.[runLabel] !== runId || Object.hasOwn(vm.labels, 'ppr.ignore'))) {
      throw new Error('Fault injection requires a dedicated fleet containing only this run');
    }
    // Churn and host sampling can move sandboxes out of live while inventory is pending.
    if (spec.losesFleet) {
      fault.fleet = new Set([...fleetAtStart, ...history.slice(historyAtStart).map((vm) => vm.id), ...fleet.map((vm) => vm.id)]);
      fault.fleet_before_injection = [...fault.fleet];
    }
    if (name === 'crash-host') {
      // Sample after closing admission and draining creates, marker writes and deletes.
      beforeHost = await snapshot();
      if (!oldBoot || beforeHost.boot_id !== oldBoot) throw new Error('Host boot changed before the crash was dispatched');
      candidate = faultSandboxes(live, name, beforeHost);
      for (const { id } of candidate) before.add(id);
    }
    if (observeGuests) {
      guests = fleet.filter(({ state }) => state === 'running' || state === 'paused');
      if (!guests.length || (upgrade && guests.length !== fleet.length)) throw new Error('Unable to prepare the full pre-fault guest cohort');
      fault.fleet_before_injection = guests.map(({ id }) => id);
      await preparePausedGuests();
      beforeHost = await snapshot();
      guestBefore = await Promise.all(guests.map(({ id }) => nodeProbe(fault, id, 'node-probe-before')));
      if (guestBefore.some((row) => row.status !== 200 || row.exit_code !== 0 || !row.boot_id)) {
        throw new Error('Unable to observe every pre-fault guest boot ID');
      }
      if (upgrade && !await restorePausedGuests()) throw new Error('Unable to restore paused guests before upgrade dispatch');
    }
    const service = spec.service;
    let beforeGeneration;
    if (service) {
      const requested = performance.now();
      const observed = await host(['generation', service], Math.max(1, Math.min(15_000, deadline - requested)));
      beforeGeneration = { service, pid: observed.pid, unix_ms: observed.unix_ms, elapsed_ms: performance.now() - started };
      fault.generation_before = beforeGeneration;
      record({ operation: 'fault', outcome: 'generation-captured', name, fault: fault.index, ...beforeGeneration });
      if (!Number.isSafeInteger(beforeGeneration.pid) || beforeGeneration.pid <= 0 ||
          !Number.isSafeInteger(beforeGeneration.unix_ms) || !active()) {
        check('service process replaced', null, beforeGeneration);
        report.run_incomplete = true;
        return;
      }
    }
    if (name === 'kill-vmm') {
      const inventoried = new Set(fleet.filter(({ state }) => state === 'running' || state === 'paused').map(({ id }) => id));
      // A guest admitted by this runner during or after inventory can join the current cohort.
      const liveCohort = () => currentCandidates().filter((vm) => inventoried.has(vm.id) || vm.born >= inventoryStarted);
      const by = cohortDeadline();
      while (await waitForVmmCohort(liveCohort, by)) {
        candidate = liveCohort();
        const eligible = killVmmTargets(candidate).toSorted((a, b) => a.role.localeCompare(b.role));
        if (!eligible.length) continue;
        victims = hook ? eligible : [eligible[randomInt(eligible.length)]];
        break;
      }
      if (!active()) return;
      if (!victims.length) {
        missingCohort();
        return;
      }
      for (const { id } of candidate) before.add(id);
      beforeHost = lastHost;
      fault.vmm_targets = victims.map(({ id }) => id);
    }
    // Preparation can outlast the measurement. There are no waits from here to dispatch.
    if (!active()) return;
    const args = ['fault', name, '--hold', String(hold), ...victims.flatMap(({ id }) => ['--sandbox', id])];
    const injectingAt = Date.now();
    fault.injection_unix_ms = injectingAt;
    const dispatch = performance.now();
    fault.elapsed_start_ms = dispatch - started;
    if (spec.losesFleet) {
      for (const id of fault.fleet) {
        const vm = live.get(id);
        if (vm) vm.plannedLoss = true;
      }
    } else if (victims.length) {
      // A custom hook can choose any eligible victim. Those lanes wait for its result.
      vmmSelection = Promise.withResolvers();
      for (const vm of victims) vm.pendingVmmLoss = vmmSelection.promise;
    }
    if (service) generationDeadline = Math.min(deadline, dispatch + spec.max_ms + (spec.pilot ? hold * 1000 : 0));
    record({ operation: 'fault', outcome: 'inject', name, fault: fault.index, time_ms: injectingAt,
      before_sample_id: beforeHost?.sample_id, fleet: fault.fleet_before_injection,
      ids: fault.vmm_targets, cohort: candidate.map((vm) => ({ id: vm.id, role: vm.role,
        instance_id: vm.instance, sha256: vm.sha256 })) }, dispatch);
    const rebooted = name === 'reboot' || name === 'crash-host';
    const dispatchBudget = generationDeadline === undefined ? Infinity : Math.max(1, generationDeadline - performance.now());
    const injecting = hook ? runHook(hook, { ...context(scheduled, candidate),
      active_sandboxes: fleet.filter((vm) => vm.state === 'running' || (name === 'upgrade' && vm.state === 'paused'))
        .map(({ id, state }) => ({ id, state })) },
      Math.ceil(Math.min(dispatchBudget, rebooted ? platformReturnTimeoutMs + (hold + 120) * 1000
        : (hold + (name === 'upgrade' ? 360 : 210)) * 1000)))
      : name === 'guest-oom' ? guestOom(candidate) : host(args, Math.min(dispatchBudget, (hold + 60) * 1000));
    if (name === 'runner-loss') runnerPathTask = observeRunnerPath(probeStop.signal);
    if (report.recovery_probes.slot_reserved) {
      const probe = async () => {
        if (name === 'upgrade') await injecting;
        return runFaultProbes(probeStop.signal, () => shouldProbe());
      };
      probeTask = probe().catch((error) => {
        if (!terminalInterruption) check('recovery probe execution', false, error.message);
      });
    }
    const injected = fault.injection = await injecting;
    record({ operation: 'fault', outcome: 'injection-result', name, fault: fault.index, injection: injected });
    if (injected.applied === true) {
      if (name === 'kill-vmm' && !fault.vmm_targets.includes(injected.victim)) {
        throw new Error('The injector selected a VMM outside the dispatched targets');
      }
      const lost = spec.losesFleet ? fault.fleet : name === 'kill-vmm' ? [injected.victim] : [];
      for (const id of lost) {
        plannedLosses.set(id, { index: fault.index, elapsed_start_ms: fault.elapsed_start_ms });
        const vm = live.get(id);
        if (vm) vm.plannedLoss = true;
      }
    }
    releaseVmmSelection();
    if (name === 'upgrade' && injected.installed === true) {
      const requested = performance.now();
      const observed = await host(['runtime-build'], 30_000);
      continuityReady = performance.now() - started;
      runningRuntime = runtimeIdentity(observed);
      successorObserved = Date.now();
      record({ operation: 'fault', outcome: 'runtime-build', name, fault: fault.index,
        time_ms: successorObserved, observed_elapsed_ms: continuityReady, runtime_build: observed }, requested);
      if (!runningRuntime || runningRuntime.binary_sha256 !== injected.after_sha256) {
        throw new Error('Running runtime does not match the committed upgrade');
      }
    }
    check('fault applied', injected.applied === true);
    if (service && injected.old_pid !== undefined && injected.old_pid !== beforeGeneration.pid) {
      check('service process replaced', null, beforeGeneration);
      report.run_incomplete = true;
      return;
    }
    if (Object.hasOwn(injected, 'restored')) {
      check('injector restored the faulted path', injected.restored === true, injected.restore_error);
    }
    if (injected.observation_error) check('adapter observed the fault window', false, injected.observation_error);
    if (spec.storage || spec.available || spec.held || spec.pilot || name === 'runner-loss') {
      const valid = Number.isFinite(injected.active_from_ms) && Number.isFinite(injected.active_to_ms) &&
        injected.active_to_ms > injected.active_from_ms;
      check('verified fault interval', valid);
      if (!valid) return;
    }
    const resetAt = injected.reset_scheduled_unix_ms ?? injectingAt;
    let recoveryOrigin = injected.restored_unix_ms ?? injected.active_to_ms ?? injected.active_from_ms ?? injectingAt;
    if (rebooted) {
      const observed = name === 'reboot' ? await waitForPlatform(fault, resetAt)
        : { boot_id: injected.new_boot_id, received_unix_ms: injected.platform_return_unix_ms };
      const valid = observed?.boot_id && observed.boot_id !== oldBoot &&
        Number.isSafeInteger(observed.received_unix_ms) && observed.received_unix_ms >= resetAt;
      fault.reboot_timing = rebootTiming(resetAt, valid ? observed.received_unix_ms : null);
      if (!valid) throw new Error('New host boot did not return over SSH within the platform observation window');
      fault.firstNewBoot = observed;
      record({ operation: 'fault', outcome: 'platform-return', name, fault: fault.index,
        boot_id: observed.boot_id, unix_ms: observed.received_unix_ms });
      fault.boot_transition = { old_boot_id: oldBoot, new_boot_id: observed.boot_id };
      recoveryOrigin = observed.received_unix_ms;
    }
    const stopBy = recoveryOrigin + spec.max_ms;
    const postInjectionAt = injected.active_to_ms ?? injected.reset_scheduled_unix_ms ?? Date.now();
    let generationAt = rebooted ? recoveryOrigin : postInjectionAt;
    if (service) {
      let replacement;
      while (active() && performance.now() < generationDeadline) {
        replacement = replacementGeneration(fault.generations, service, beforeGeneration.pid, dispatch);
        if (replacement) {
          const waitMs = Math.ceil(Math.min(2_000, generationDeadline - performance.now()));
          const healthy = service !== 'paperplanes-server' || (waitMs > 0 && await client.request('/healthz',
            { signal: AbortSignal.timeout(waitMs) }).then((response) => response.status === 200, () => false));
          if (healthy && performance.now() < generationDeadline &&
              replacementGeneration(fault.generations, service, beforeGeneration.pid, dispatch)?.services[service].pid ===
                replacement.services[service].pid) break;
          replacement = undefined;
        }
        await sleep(Math.max(0, Math.min(probeIntervalMs, generationDeadline - performance.now())));
      }
      if (!replacement) {
        check('service process replaced', null, lastHost?.services[service]);
        fault.status = 'incomplete';
        report.run_incomplete = true;
        fault.recovery = { status: 'unobserved', round_trip_ms: null, reason: 'replacement generation unobserved' };
        return;
      }
      generationAt = Date.now();
      const observedAt = performance.now();
      continuityReady = observedAt - started;
      fault.generation_observed_unix_ms = generationAt;
      fault.generation = { service, old_pid: beforeGeneration.pid, new_pid: replacement.services[service].pid,
        ready: true, before_elapsed_ms: beforeGeneration.elapsed_ms, after_elapsed_ms: replacement.requested - started,
        observed_elapsed_ms: observedAt - started, observed_unix_ms: generationAt };
      record({ operation: 'fault', outcome: 'generation-observed', name, fault: fault.index, service,
        sample_id: replacement.sample_id, status: 200, time_ms: generationAt }, observedAt);
      check('service process replaced', true, fault.generation);
    }
    if (observeGuests && continuityReady !== undefined) {
      if (upgrade) await preparePausedGuests();
      await Promise.all(guestBefore.map(async (prior) => {
        const limit = started + (upgrade ? continuityReady : prior.elapsed_ms) + maxCommandGapMs;
        do {
          if (!active()) return;
          const next = await nodeProbe(fault, prior.id, 'node-probe-after');
          if (next.status === 200 && next.exit_code === 0 && next.boot_id) return;
          if (performance.now() < limit) await sleep(250);
        } while (performance.now() < limit);
      }));
      await restorePausedGuests();
    }
    resumeWorkload();
    let cutoff = Math.min(stopBy, report.started_unix_ms + report.duration_ms);
    const recovery = (budgetObserved) => recoveryAfter(fault.events, recoveryOrigin,
      { eligibleFrom: Math.max(recoveryOrigin, generationAt), until: cutoff, budgetObserved,
        format: evidenceFormat, includeProof: true });
    shouldProbe = () => Date.now() < stopBy && recovery(false).status !== 'recovered';
    while (active() && report.recovery_probes.slot_reserved && shouldProbe()) await sleep(Math.min(250, probeIntervalMs));
    if (soakStop.signal.aborted) cutoff = Math.min(cutoff, Date.now());
    const budgetObserved = cutoff === stopBy && Date.now() >= stopBy;
    probeStop.abort();
    await Promise.all([probeTask, runnerPathTask]);
    if (terminalInterruption) return;
    fault.recovery = recovery(budgetObserved);
    if (fault.recovery.status === 'recovered') fault.sli_end_elapsed_ms = fault.recovery.completed_elapsed_ms;
    if (!report.recovery_probes.slot_reserved) fault.recovery.reason = 'no configured admission slot beyond the workload target';
    const during = fault.events.filter((e) => e.started_ms >= (injected.active_from_ms ?? injectingAt) &&
      (injected.active_to_ms === undefined || e.time_ms <= injected.active_to_ms));
    const fresh = freshContinuity(during, evidenceFormat);
    const confirmedContinuity = spec.available && fresh.ok && (name !== 'pilot-loss' ||
      injected.control_plane_disconnected === true);
    fault.recovery_ms = confirmedContinuity && fault.recovery.status === 'recovered' ? 0 : fault.recovery.round_trip_ms;
    if (rebooted) fault.reboot_timing = rebootTiming(resetAt, recoveryOrigin, fault.recovery_ms);
    fault.probes_during = summarizeProbes(during, { format: evidenceFormat });
    check('three fresh create and exec round trips',
      fault.recovery.status === 'unobserved' ? null : fault.recovery.status === 'recovered', fault.recovery);
    if (spec.storage) {
      const apiOffline = fault.state_mount_outages?.some(({ unix_ms }) =>
        unix_ms >= injected.active_from_ms && unix_ms <= injected.active_to_ms) ?? false;
      fault.storage_admissions = during.filter((e) => e.operation === 'create');
      if (fault.storageHostSamples) fault.storage_proxy_samples = storageProxySamples(injected, fault.storageHostSamples);
      const admissions = storageAdmissions(name, fault.storage_admissions, apiOffline, fault.storage_proxy_samples);
      check('create behavior during confirmed storage fault', admissions.ok, admissions);
      const guestExec = during.find((e) => e.operation === 'exec' && e.outcome === 'ok' && before.has(e.id));
      check('existing guest service or verified state-mount outage', apiOffline || Boolean(guestExec),
        { api_offline: apiOffline, guest_exec: guestExec });
      check('storage impairment confirmed', name === 'near-full-sandboxes' ? confirmedNearFull(injected, fault.pressureHostSamples, hold)
        : name.startsWith('full-') ? injected.enospc === true
          : name === 'sqlite-read-only' ? injected.read_only === true : injected.sqlite_io_error === true);
    }
    if (spec.available || spec.pilot || spec.held) {
      const ids = candidate.filter((vm) => vm.role === 'agent').map((vm) => vm.id);
      fault.interval_continuity = { sentinels: ids, events: during.filter((e) =>
        ids.includes(e.id) || (spec.available && e.role === recoveryProbeRole)) };
    }
    if (name === 'pilot-loss' || spec.pilot) {
      check('controller connection loss confirmed', injected.control_plane_disconnected === true);
      check('controller connection restored', injected.control_plane_reconnected === true);
      const sentinels = new Set(candidate.filter((vm) => vm.role === 'agent').map((vm) => vm.id));
      fault.offline_sli = offlineSli(during, sentinels, evidenceFormat);
      check('existing agent sandboxes served while controller was unreachable',
        fault.offline_sli.success_rate === 1 && fault.offline_sli.verified_sentinels === sentinels.size,
        fault.offline_sli);
    }
    if (spec.available) {
      check('local data plane available during injected interval',
        report.recovery_probes.slot_reserved ? confirmedContinuity : null, fresh);
    }
    if (name === 'guest-oom') check('guest OOM killed the workload and spared the sandbox',
      injected.response_status === 200 && injected.exit_code === 137 && injected.oom_kill_delta > 0 &&
      injected.heartbeat_ok === true, injected);
    if (name === 'host-memory-pressure') check('host memory was pressured without an OOM kill',
      confirmedHostMemoryPressure(injected, fault.pressureHostSamples, hold), injected);
    if (name === 'clock-skew') check('host skew was observed and the clock restored',
      Math.abs(injected.observed_offset_ms) >= 100_000 && Math.abs(injected.restored_offset_ms) < 2_000, injected);
    if (spec.held) {
      const sentinels = new Set(candidate.filter((vm) => vm.role === 'agent').map((vm) => vm.id));
      const continuity = offlineSli(during, sentinels, evidenceFormat);
      check('existing guest work served throughout the held fault',
        continuity.success_rate === 1 && continuity.verified_sentinels === sentinels.size, continuity);
    }
    if (name === 'runner-loss') {
      const attempts = during.filter((e) => e.operation === 'runner-transport');
      check('runner lost transport during partition', attempts.length > 0 &&
        attempts.every((e) => !e.status && e.error), attempts);
      const observation = injected.independent_probe;
      check('independent data-plane probe remained available', observation?.status === 200 &&
        observation.exit_code === 0 && observation.started_ms >= injected.active_from_ms &&
        observation.finished_ms <= injected.active_to_ms &&
        candidate.some((vm) => vm.role === 'agent' && vm.id === observation.sandbox_id &&
          vm.sha256 === observation.sha256), {
        expected_sha256: candidate.find((vm) => vm.role === 'agent' && vm.id === observation?.sandbox_id)?.sha256,
      });
    }
    if (name === 'spot-notice') {
      check('consumer observed the interruption notice', injected.notice_observed === true);
      const creates = during.filter((e) => e.operation === 'create');
      check('new creates receive the Spot drain reason', creates.length > 0 && creates.every((e) =>
        e.outcome === 'capacity' && e.error?.details?.resource === 'spot interruption'), creates);
    }
    if (name === 'upgrade') {
      check('next version installed under load', injected.installed === true &&
        injected.before_version && injected.before_version !== injected.after_version &&
        injected.after_version === injected.candidate_version &&
        injected.after_sha256 === injected.candidate_sha256 &&
        injected.stock_installer === true && injected.active_sandboxes?.some((vm) => vm.state === 'running'), injected.forward?.exit_code);
      check('injected upgrade rolled back with original VMs', injected.rollback_verified === true, injected.rollback);
    }
    if (name === 'reboot' || name === 'crash-host') {
      check('host boot ID changed', lastHost?.boot_id && lastHost.boot_id !== oldBoot);
    }
    if (name === 'crash-host') {
      const disks = injected.disks ?? [];
      const markers = candidate.map((vm) => ({ id: vm.id, sha256: vm.sha256 }));
      check('offline disk integrity before node cleanup', markers.length > 0 &&
        markers.every((marker) => disks.some((disk) => disk.id === marker.id && disk.fsck_ok === true &&
          disk.sha256 === marker.sha256 && disk.before_runtime_start === true)), markers);
    }
    // Let the standard five-second reconciler run several times before reading
    // its state. The victims remain untouched by the runner through this point.
    const graceObserved = await observeReconciliation(until, reconciliationGraceMs, () => performance.now(), deadline);
    if (terminalInterruption) return;
    if (!graceObserved) {
      fault.resource_audit = { status: 'incomplete', reason: 'soak ended before reconciliation grace elapsed' };
      fault.leaks = null;
      check('no fault resource leaks', null, fault.resource_audit);
      fault.status = fault.checks.some((item) => item.passed === false) ? 'fail' : 'incomplete';
      report.run_incomplete = true;
      return;
    }
    const after = await snapshot(true).catch(() => undefined);
    if (terminalInterruption) return;
    const unavailable = after ? missingInventories(after) : ['initial audit snapshot unavailable'];
    if (unavailable.length) {
      fault.resource_audit = { status: 'incomplete', reason: unavailable.join(', ') };
      fault.leaks = null;
      check('no fault resource leaks', null, fault.resource_audit);
      fault.status = fault.checks.some((item) => item.passed === false) ? 'fail' : 'incomplete';
      return;
    }
    if (name === 'crash-host' || name === 'sqlite-fsync') {
      const mountIdentity = beforeHost?.state_mount?.uuid;
      check('same writable state filesystem recovered', mountIdentity ? after.state_mount?.writable === true &&
        after.state_mount.uuid === beforeHost.state_mount.uuid &&
        after.state_mount.fstype === beforeHost.state_mount.fstype : null,
      { before: beforeHost?.state_mount, after: after.state_mount });
    }
    if (spec.losesFleet) {
      const knownFleet = new Map(history.map((vm) => [vm.id, vm]));
      const observed = [...fault.fleet].map((id) => ({
        sandbox_id: id, present: hasVmm(after, knownFleet.get(id) ?? { id }),
      }));
      check('pre-fault sandbox VMMs gone', observed.length > 0 && observed.every((entry) => !entry.present), observed);
      const warm = after.node_diagnostics?.instances
        .find((vm) => vm.internal && after.cgroups[vm.instance_id]?.length);
      check('warm pool repopulated', Boolean(warm), warm?.instance_id);
    }
    if (name === 'kill-vmm') {
      check('selected VMM gone', before.has(injected.victim) && !after.cgroups[injected.instance_id]?.length, injected.victim);
    }
    if (spec.preserve) {
      const sentinels = candidate.filter((vm) => vm.role !== 'ci' && vm.id !== injected.victim &&
        (!vm.end || vm.death));
      const ids = new Set(sentinels.map(({ id }) => id));
      const since = Math.max(recoveryOrigin, successorObserved ?? 0);
      const heartbeats = () => fault.events.filter((e) => ids.has(e.id) && e.phase === 'heartbeat' &&
        verifiedExec(e, evidenceFormat) && e.started_ms >= since);
      fault.sentinel_heartbeats = heartbeats();
      if (name === 'upgrade' && successorObserved !== undefined) {
        // Long-lived sessions can take one 30-second cadence to run after resuming.
        const heartbeatDeadline = performance.now() + Math.min(45_000, Math.max(0, stopBy - Date.now()));
        while (active() && performance.now() < heartbeatDeadline &&
            new Set(fault.sentinel_heartbeats.map(({ id }) => id)).size < ids.size) {
          await sleep(Math.min(250, Math.max(0, heartbeatDeadline - performance.now())));
          fault.sentinel_heartbeats = heartbeats();
        }
      }
      check('surviving sentinels preserved', sentinels.length > 0 && sentinels.every((vm) =>
        hasVmm(after, vm) && after.sqlite.active?.[vm.id] && fault.sentinel_heartbeats.some((e) => vm.id === e.id)),
      sentinels.map((vm) => vm.id));
    }
    const retired = spec.losesFleet ? [...fault.fleet] : name === 'kill-vmm' ? [injected.victim] : [];
    const pendingAtStart = new Set(fault.pendingRetirementAtStart);
    const auditCutoff = after.observed_elapsed_ms;
    const retirements = history.filter((vm) => vm.deleteStarted <= started + auditCutoff &&
      (vm.deleteStarted >= faultStarted || pendingAtStart.has(vm.id)));
    const owned = { runId, known, minUnacknowledgedAgeMs: reconciliationGraceMs };
    const probeIds = fault.events.filter((event) => event.operation === 'create' &&
      event.role === recoveryProbeRole && event.id && event.elapsed_ms + event.duration_ms <= auditCutoff)
      .map((event) => event.id);
    const auditIds = new Set([...retired.filter(Boolean), ...probeIds, ...retirements.map((vm) => vm.id)]);
    let confirmation;
    const audit = fault.resource_audit = await confirmResourceAudit(after, {
      ids: auditIds, networks: networkHistory, owned, retirements: history.filter((vm) => auditIds.has(vm.id)),
      snapshot: async (timeout) => (confirmation = await snapshot(true, Math.min(timeout, 15_000))),
      sampleMs, graceMs: reconciliationGraceMs, budgetMs: Math.min(cleanupGraceMs, deadline - performance.now()),
      signal: hostLost.signal,
    });
    record({ operation: 'fault', outcome: 'audit-samples', name, fault: fault.index,
      initial_sample_id: after.sample_id, confirmation_sample_id: confirmation?.sample_id, ids: [...auditIds] });
    if (observeGuests && !fault.checks.some(({ name }) => name === nodeContinuityCheck)) {
      const upgradeGaps = upgrade ? upgradeCommandGaps(injected, fault.fleet_before_injection, maxCommandGapMs) : undefined;
      const evidence = (!upgrade || upgradeGaps) && continuityReady !== undefined && nodeContinuity({ fleet: fault.fleet_before_injection, before: beforeHost, after,
        samples: fault.nodeSamples, probes: fault.nodeProbes, dispatch: fault.elapsed_start_ms,
        ready: continuityReady, end: performance.now() - started, limit: maxCommandGapMs, upgradeGaps,
        losses: preFaultLosses(fault.fleet_before_injection, fault.events) });
      check(nodeContinuityCheck, Boolean(evidence) && (!upgrade || evidence.every(({ id, boot_id }) =>
        injected.guest_boot_ids_before?.[id] === boot_id)), evidence);
    }
    fault.leaks = audit.leaks ?? null;
    check('no fault resource leaks', audit.leaks ? audit.leaks.length === 0 : null, audit.leaks ?? audit);
    const credits = checkCredits(beforeHost, after);
    check('launch disk credit balance', credits.ok, credits);
    check('SQLite quick_check', after.sqlite?.quick_check ? isDeepStrictEqual(after.sqlite.quick_check, ['ok']) : null,
      after.sqlite?.quick_check);
  } catch (error) {
    if (!terminalInterruption) {
      if (error.hookFailure) record({ operation: 'fault', outcome: 'failed', name, fault: fault.index,
        hook_failure: error.hookFailure });
      const expired = workloadAdmission && generationDeadline !== undefined && performance.now() >= generationDeadline;
      check('fault execution and observation', expired ? null : false, commandFailure(error));
      if (expired) {
        fault.status = 'incomplete';
        report.run_incomplete = true;
      }
    }
    if (name === 'sqlite-fsync' && !terminalInterruption) {
      // A hook may fail after restoring the mapper. Observe the host and API
      // independently, even if the injection interval cannot be scored.
      const after = await snapshot(true).catch(() => null);
      const health = await client.request('/healthz', { signal: AbortSignal.timeout(3000) }).catch(() => null);
      if (!Object.hasOwn(fault.injection ?? {}, 'restored')) {
        check('injector restoration reported', false, 'The adapter did not report restoration');
      }
      check('post-hook writable state mount', after?.state_mount?.writable === true &&
        after.state_mount.uuid === beforeHost?.state_mount?.uuid, after?.state_mount ?? null);
      check('post-hook SQLite quick_check', isDeepStrictEqual(after?.sqlite?.quick_check, ['ok']),
        after?.sqlite?.quick_check ?? null);
      check('post-hook API health', health?.status === 200, health?.status ?? null);
    }
  } finally {
    releaseVmmSelection();
    if (resumed.length && !terminalInterruption) {
      try {
        await restorePausedGuests();
      } catch (error) {
        check('fault execution and observation', false, commandFailure(error));
      }
    }
    if (workloadAdmission && fault.elapsed_start_ms !== undefined) soakStop.abort();
    resumeWorkload();
    probeStop.abort();
    await Promise.all([probeTask, runnerPathTask]);
    if (terminalInterruption) fault.status = 'interrupted';
    if (name === 'kill-vmm' && fault.injection?.victim) {
      fault.unexpected_deaths = unexpectedNeighborDeaths(fault.events, fault.injection.victim);
      const unresolved = [...live.values()].some((vm) => vm.id !== fault.injection.victim &&
        vm.missing?.fault === fault.index && !retiringSandbox(vm));
      check('no unexpected non-victim deaths', fault.unexpected_deaths.length ? false : unresolved ? null : true,
        fault.unexpected_deaths);
    }
    if (name === 'upgrade' && fault.fleet_before_injection) {
      const losses = preFaultLosses(fault.fleet_before_injection, fault.events).map(({ id }) => id);
      check('pre-fault sandboxes survived', losses.length === 0, losses);
    }
    fault.status = scoreFault(fault, evidenceFormat);
    fault.recovery ??= { status: 'unobserved', round_trip_ms: null,
      reason: terminalInterruption ? 'host lost' : 'fault execution or observation incomplete' };
    fault.recovery_ms ??= fault.recovery.round_trip_ms;
    fault.probes = summarizeProbes(fault.events, { format: evidenceFormat });
    record({ operation: 'fault', outcome: fault.status, name, fault: fault.index });
    const interruption = rebootInterruption(fault, report.started_unix_ms);
    if (interruption) {
      interruptions.push(interruption);
      record({ operation: 'host-interruption', outcome: interruption.cause, ...interruption });
    }
    activeFault = undefined;
    fault.end = Date.now();
    fault.elapsed_end_ms = performance.now() - started;
    if (options.release && !terminalInterruption) {
      let diagnostics;
      try {
        diagnostics = await host(['fault-diagnostics', String(fault.start - 2_000), String(fault.end)], 22_000);
      } catch (error) {
        diagnostics = { error: commandFailure(error) };
      }
      record({ operation: 'fault', outcome: 'diagnostics', name, fault: fault.index, diagnostics });
    }
    const { spec: _spec, hook: _hook, events: _events, generations: _generations, suspendsSessions: _suspended,
      fleet: _fleet, oldBoot: _boot, firstNewBoot: _newBoot, pressureHostSamples: _pressureHostSamples,
      lastOldBootUnixMs: _lastOldBoot, storageHostSamples: _storageHostSamples, ...result } = fault;
    faults.push({ ...result, before: [...before] });
    if (interruption || fault.sli_end_elapsed_ms !== undefined) await refreshCounters();
    else save();
  }
}

async function injectPlan(plan) {
  for (const scheduled of plan) {
    await until(started + scheduled.at * 1000);
    if (!active()) break;
    await faultRun(scheduled);
  }
}

async function cloneStress() {
  if (!options['clone-hook']) return;
  await until(started + Number(options['clone-at'] ?? 60) * 1000);
  if (!active()) return;
  try {
    const result = await runHook([options['clone-hook']], { ...context({ name: 'clone-init' }), fixture_host: options.host }, 300_000);
    report.clone_init = { status: result.passed === true ? 'pass' : 'fail', evidence: result };
    record({ operation: 'clone-init', outcome: result.passed === true ? 'ok' : 'failed' });
  } catch (error) {
    if (!terminalInterruption) {
      report.clone_init = { status: 'fail', evidence: error.message };
      record({ operation: 'clone-init', outcome: 'failed', hook_failure: error.hookFailure });
    }
  }
  save();
}

function slis(limit) {
  const windows = faults.filter((f) => f.elapsed_start_ms !== undefined)
    .map((f) => [f.elapsed_start_ms, f.sli_end_elapsed_ms ?? f.elapsed_end_ms]);
  if (activeFault?.elapsed_start_ms !== undefined) windows.push([activeFault.elapsed_start_ms,
    activeFault.sli_end_elapsed_ms ?? limit]);
  const rebootWindows = interruptions.filter((item) => !item.terminal)
    .map((item) => [item.elapsed_start_ms, item.elapsed_end_ms]);
  let total = 0;
  let steady = 0;
  const intervals = [];
  for (const vm of history) {
    if (vm.role === recoveryProbeRole) continue;
    const from = Math.max(0, vm.born - started);
    const to = Math.min(limit, (vm.end ?? deadline) - started);
    if (vm.role === 'parked') {
      for (const [pauseAt, resumeAt] of vm.pausedIntervals ?? []) {
        intervals.push({ role: vm.role, from: Math.max(from, pauseAt - started), to: Math.min(to, resumeAt - started) });
      }
      if (vm.pausedAt !== undefined) intervals.push({ role: vm.role, from: Math.max(from, vm.pausedAt - started), to });
    } else if (['agent', 'ci'].includes(vm.role)) intervals.push({ role: vm.role, from, to });
    total += exposure(from, to, rebootWindows).steady;
    steady += exposure(from, to, windows).steady;
  }
  report.steady_all_roles_ms = simultaneousRoleExposure(intervals, windows);
  return { all: counters.all.summarize(total), steady: counters.steady.summarize(steady) };
}

function save() {
  report.faults = faults;
  report.telemetry_errors = counters.telemetryErrors;
  report.last_host_sample_unix_ms = lastHostReceived ?? null;
  report.host_interruptions = interruptions.map((item) => ({ ...item,
    affected_operations: counters.interruptions.get(item) ?? {} }));
  report.host_trends = [...hostTrends.values()];
  report.disk_credits = 'node launch-bucket balance and per-VM grants; remaining Firecracker byte buckets unavailable';
  report.measured_ms = Math.min(measuredMs, terminalInterruption?.elapsed_start_ms ?? Infinity);
  if (started !== undefined) report.slis = slis(report.measured_ms);
  if (report.slis) {
    report.gate_evidence = {
      revision: report.revision, format: report.evidence_format, helperSha256: report.host.helper_sha256,
      hooksVerified: report.hooks_verified, archived: Boolean(report.raw_evidence),
      completed: measuredMs >= report.duration_ms && !!report.final_checkpoint && !report.run_incomplete,
      runFailed: Boolean(report.error || report.cleanup_error || report.archive_error || report.host_state_error ||
        counters.steadyTelemetryFailure || Object.values(report.package_guard?.after ?? {}).some((check) => check.error)),
      cloneStatus: report.clone_init.status, roleOverlapMs: report.steady_all_roles_ms,
      finalVerified: Array.isArray(report.final_leaks) && !!report.final_checkpoint, interrupted: Boolean(terminalInterruption),
    };
    report.gate = releaseGate(report.slis.steady, faults, report.final_leaks, report.measured_ms, options.release,
      report.provenance, report.gate_evidence);
    if (releaseReplay?.matchingFaults) {
      report.slis = releaseReplay.slis;
      report.gate = releaseReplay.gate;
      report.gate_evidence = releaseReplay.proof;
      report.steady_all_roles_ms = releaseReplay.proof.roleOverlapMs;
      report.final_leaks = releaseReplay.finalLeaks;
      report.faults = faults.map((fault, index) => {
        const { status, recovery, recovery_ms, reboot_timing, sli_end_elapsed_ms } = releaseReplay.faults[index];
        return { ...fault, status, recovery: recovery ?? fault.recovery, recovery_ms, reboot_timing, sli_end_elapsed_ms };
      });
    } else if (report.gate.status === 'pass') {
      report.gate.status = 'incomplete';
      report.gate.insufficient.push('current evidence archive');
    }
  }
  writeReport(archiveReport(report));
}

function writeReport(report) {
  const write = (name, data) => {
    const path = join(options.out, name);
    writeFileSync(path + '.tmp', data, { mode: 0o600 });
    renameSync(path + '.tmp', path);
  };
  write('report.json', JSON.stringify(report, null, 2) + '\n');
  const pct = (n) => n === null || n === undefined ? 'n/a' : (n * 100).toFixed(3) + '%';
  const ms = (n) => typeof n === 'number' ? Math.round(n) : 'n/a';
  const table = [['Window', 'Create', 'Capacity', 'Create p50 / p95 / p99 (ms)', 'Exec',
    'Exec p50 / p95 / p99 (ms)', 'File transfer', 'Delete', 'Deaths / sandbox-hours']];
  for (const [name, sli] of Object.entries(report.slis ?? {})) {
    const { create, exec, file_transfer, delete: deleted, survival } = sli;
    table.push([name, pct(create.success_rate), pct(create.capacity_rate),
      [create.latency_ms.p50, create.latency_ms.p95, create.latency_ms.p99].map(ms).join(' / '),
      pct(exec.success_rate), [exec.latency_ms.p50, exec.latency_ms.p95, exec.latency_ms.p99].map(ms).join(' / '),
      pct(file_transfer.success_rate), pct(deleted.success_rate),
      survival.unexpected_deaths + ' / ' + survival.sandbox_hours.toFixed(3)]);
  }
  table.splice(1, 0, table[0].map(() => '---'));
  const markdown = (rows) => rows.map((row) => '| ' + row.join(' | ') + ' |');
  const network = ['start', 'finish'].map((phase) => {
    const details = describeRunnerNetwork(report.runner_network?.[phase]);
    return details && 'Runner at soak ' + phase + ' · ' + details;
  }).filter(Boolean);
  write('summary.md', ['# Reliability soak ' + report.run_id, '',
    'Gate **' + (report.gate?.status ?? 'pending') + '** · target ' + report.target + ' sandboxes · ' +
      (report.measured_ms / 60_000).toFixed(1) + ' minutes', '', ...markdown(table), '',
    'Harness provenance **' + report.provenance + '**' +
      (report.provenance === 'clean' ? '' : ' · release evidence ineligible'), '',
    ...(network.length ? [...network, ''] : []),
    '## Host interruptions (' + report.host_interruptions.length + ')', '',
    ...report.host_interruptions.map((item) => '- ' + item.cause + ' at ' + new Date(item.started_unix_ms).toISOString() +
      ' · ' + (item.terminal ? 'run ended · notice ' + item.notice_status
        : 'host returned ' + new Date(item.recovered_unix_ms).toISOString()) + ' · ' +
      Object.values(item.affected_operations).reduce((total, count) => total + count, 0) + ' affected observations'), '',
    ...markdown([['Fault', 'Result', 'Recovery', 'Runtime recovery (ms)', 'Platform return (ms)', 'End to end (ms)', 'Probe creates (during / total)', 'Probe capacity rejections', 'Failed checks'],
      ['---', '---', '---', '---', '---', '---', '---', '---', '---'],
      ...report.faults.map((fault) => [fault.name, fault.status,
        fault.recovery.status.replaceAll('-', ' ') + (fault.recovery.reason ? ' (' + fault.recovery.reason + ')' : ''),
        ms(fault.recovery_ms), ms(fault.reboot_timing?.platform_ms), ms(fault.reboot_timing?.end_to_end_ms),
        (fault.probes_during?.create_attempts ?? 'n/a') + ' / ' + fault.probes.create_attempts,
        fault.probes.capacity_rejections,
        fault.checks.filter((check) => !check.passed).map((check) => check.name).join(', ')])]), '',
    'Final resource findings ' + (report.final_leaks?.join(', ') || (report.final_leaks ? 'none' : 'pending')), '',
    ...(report.host_state_error ? ['Host state error ' + report.host_state_error, ''] : []),
    ...(report.error ? ['Run error ' + report.error, ''] : []),
    ...(report.cleanup_error ? ['Cleanup error ' + report.cleanup_error, ''] : []),
    ...(report.archive_error ? ['Archive error ' + report.archive_error, ''] : []),
  ].join('\n'));
}

function verifyDensity(density, actual) {
  if (density.dry_run) throw new Error('A density dry run cannot be used for a soak');
  if (options.release && density.knee_policy !== 'steady-state') {
    throw new Error('Release measurements require density calibration with --gate-sizing');
  }
  if (options.release && (density.hold_ms < 300_000 || density.baseline_trials?.length !== 20)) {
    throw new Error('Release measurements require the default density baseline and hold');
  }
  if (density.tier !== 'agent' || density.error || density.cleanup_error || !density.completed_at ||
      !calculate(1, 16, density.knee?.last_pass)) throw new Error('Use a completed stock agent density report');
  for (const key of ['host', 'kernel', 'profile', 'mount']) {
    if (!isDeepStrictEqual(density.host?.[key], actual[key])) throw new Error('Density mismatch: ' + key);
  }
  for (const name of Object.keys(actual.services)) {
    const { pid: _densityPid, ...previous } = density.host.services[name];
    const { pid: _currentPid, ...current } = actual.services[name];
    if (!isDeepStrictEqual(previous, current)) throw new Error('Density service mismatch: ' + name);
  }
  const stock = json(new URL('../../profiles/agent.json', import.meta.url));
  if (!isDeepStrictEqual(stock, actual.profile)) throw new Error('Expected the stock agent profile');
}

async function finalCheckpoint() {
  if (terminalInterruption) return;
  await cleanup();
  if (terminalInterruption) return;
  await snapshot();
  await sleep(sampleMs);
  if (terminalInterruption) return;
  const final = await snapshot(true);
  report.final_checkpoint = final;
  if (missingInventories(final).length || unattributedNetwork(final).length) {
    report.final_leaks = null;
    return;
  }
  report.final_leaks = [...leftovers(final, known, networkHistory, { runId, known }),
    ...untrackedFindings(final).map(({ description }) => description)];
  if (!isDeepStrictEqual(final.sqlite.quick_check, ['ok'])) report.final_leaks.push('SQLite quick_check');
  report.final_credits = checkCredits(warmed, final);
  if (!report.final_credits.ok) report.final_leaks.push('launch disk credit balance');
  if (warmed && final.boot_id === warmed.boot_id) {
    report.free_sandbox_bytes_delta = final.sandbox_fs.available_bytes - warmed.sandbox_fs.available_bytes;
  }
}

async function main() {
  if (options['cleanup-run']) {
    if (options['host-state']) throw new Error('--host-state requires a soak');
    await cleanup();
    return;
  }
  const seconds = Number(options.seconds);
  const duration = seconds * 1000;
  const fraction = Number(options.fraction);
  const stagedBaseline = options['staged-runtime-baseline'];
  if (!options.density || !options.out || !calculate(60, 72 * 3600, seconds) || !calculate(250, 10_000, probeIntervalMs) ||
      (options.release && (options.local || !runtimeVersionPattern.test(options['runtime-release'] ?? ''))) ||
      (stagedBaseline !== undefined && (!options.release || !stagedBaselinePattern.test(stagedBaseline))) ||
      !calculate(1, defaultCommandGapMs, maxCommandGapMs) ||
      !(fraction > 0 && fraction <= 1) || (options.local ? options.host : !/^[a-zA-Z0-9_.@:-]+$/.test(options.host ?? '')) ||
      !/^\/[\w./-]+$/.test(options['host-script'] ?? '')) throw new Error(usage);
  const plan = setupPlan(duration);
  const upgrades = plan.filter(({ name }) => name === 'upgrade');
  if (options.release && upgrades.length && (upgrades.length !== 1 || upgrades[0] !== plan[0] ||
      seconds - upgrades[0].at <= 24 * 3600)) {
    throw new Error('Schedule one upgrade as the first fault and leave more than 24 hours after its start');
  }
  const observeRuntime = options.release || plan.some(({ name }) => nodeRestartFault(name) || name === 'upgrade');
  const runtimeReleases = options.release ? await verifyRuntimeReleases(options['runtime-release'], safeEnv, stagedBaseline) : undefined;
  const releases = releasePredecessor(runtimeReleases, stagedBaseline);
  if (options.release && (!releases || Boolean(releases.predecessor) !== Boolean(upgrades.length))) {
    throw new Error('The release plan must match the upgrade requirement from the attested runtime releases');
  }
  const density = json(options.density);
  const meta = await host(['metadata']);
  verifyDensity(density, meta);
  const measureNetwork = () => measureRunnerNetwork(url, () => host(['ec2-placement']));
  let runnerNetwork;
  if (options.release) {
    requireQualifiedRunnerNetwork(density.runner_network);
    runnerNetwork = { density: density.runner_network, start: await measureNetwork() };
    requireQualifiedRunnerNetwork(runnerNetwork.start);
    if (!sameRunnerNetwork(density.runner_network, runnerNetwork.start)) {
      throw new Error('Release soak requires density from the same qualified runner-to-fixture path');
    }
  }
  const { 'clone-hook': cloneHook, 'pilot-archive': pilotArchive, ...archivedOptions } = options;
  const pilotBuild = pilotArchive ? await verifyPilotArtifact(pilotArchive, await host(['pilot-build']), safeEnv) : undefined;
  const target = Math.max(1, Math.floor(density.knee.last_pass * fraction));
  const admissionLimit = Math.min(meta.profile.admission.max_per_node,
    Number(meta.services['paperplanes-server']?.flags?.['--max-sandboxes'] ?? 64));
  if ((await inventory()).length) throw new Error('Runtime must start with an empty dedicated fleet');
  mkdirSync(options.out);
  const fault_plan = plan.map(({ hook, ...fault }) => ({ ...fault, hook_evidence: hook && hookEvidence(hook) }));
  const cloneEvidence = cloneHook ? hookEvidence([cloneHook]) : undefined;
  const { provenance, revision } = await archiveInputs(options.out, { run_id: runId,
    evidence_format: evidenceFormat, replay_version: plannedLossReplayVersion,
    options: { ...archivedOptions, seconds, fraction }, density, fault_plan,
    host_helper_sha256: meta.helper_sha256 ?? null, clone_hook_evidence: cloneEvidence, pilot_build: pilotBuild,
    runtime_releases: runtimeReleases });
  const hooks_verified = (!cloneHook || cloneEvidence.verified) &&
    fault_plan.every((fault) => !fault.hook_evidence || fault.hook_evidence.verified);
  report = { run_id: runId, evidence_format: evidenceFormat, provenance, revision, hooks_verified, host: meta, knee: density.knee,
    density_report: relative(options.out, options.density).split(sep).join('/'),
    fraction_requested: fraction, fraction_actual: target / density.knee.last_pass, target, duration_ms: duration,
    runner_network: runnerNetwork,
    maximum_sandbox_hours: target * duration / 3_600_000,
    recovery_probes: { interval_ms: probeIntervalMs, admission_limit: admissionLimit, slot_reserved: admissionLimit > target },
    clone_init: { status: 'not-run' } };
  console.log('Reliability run ' + runId + ' writing to ' + options.out);
  let hostObserver;
  try {
    if (options.release || options['package-guard']) {
      report.package_guard = { before: await packageGuard() };
      if (Object.values(report.package_guard.before).some((check) => check.error)) {
        throw new Error('Start the dedicated runner and fixture package guards before the soak');
      }
    }
    baseline = await snapshot(true);
    const { vm: canary } = await create('pairing');
    if (!canary) throw new Error('API canary create failed');
    const paired = await snapshot();
    if (!hasVmm(paired, canary) || !await seed(canary) || !await destroy(canary)) {
      throw new Error('API runner and host collector failed the pairing check');
    }
    warmed = await snapshot();
    report.baseline = baseline;
    report.pairing = canary.id;
    const roles = target === 1 ? [['ci', 'agent', 'parked']]
      : target === 2 ? [['ci'], ['agent', 'parked']]
        : Array.from({ length: target }, (_, index) => index < Math.max(1, Math.floor(target * 0.6)) ? ['ci']
          : index < target - Math.max(1, Math.round(target * 0.15)) ? ['agent'] : ['parked']);
    report.roles = roles;
    const pilotStart = pilotBuild && await host(['pilot-build']);
    if (pilotStart && (pilotStart.version !== pilotBuild.version || pilotStart.binary_sha256 !== pilotBuild.binary_sha256)) {
      throw new Error('The running Pilot build changed before the soak started');
    }
    const runtimeStartRequested = performance.now();
    const runtimeStart = observeRuntime ? await host(['runtime-build'], 30_000) : undefined;
    const runtimeStartObserved = performance.now();
    runningRuntime = runtimeIdentity(runtimeStart);
    if (observeRuntime && !runningRuntime) throw new Error('Could not verify both running runtime services');
    if (runningRuntime && runningRuntime.binary_sha256 !== meta.services['paperplanes-server']?.sha256) {
      throw new Error('The running runtime changed before the soak started');
    }
    const expectedRuntime = releases?.predecessor ?? releases?.candidate;
    if (expectedRuntime && (runningRuntime.version !== expectedRuntime.version ||
        runningRuntime.binary_sha256 !== expectedRuntime.binary_sha256)) {
      throw new Error('The installed runtime does not match the attested starting release');
    }
    report.started_unix_ms = Date.now();
    started = performance.now();
    deadline = started + duration;
    record({ operation: 'soak', outcome: 'start', run_id: runId, time_ms: report.started_unix_ms, warm_sample_id: warmed.sample_id,
      runtime_sha256: runningRuntime?.binary_sha256 ?? meta.services['paperplanes-server']?.sha256,
      runtime_build: runtimeStart,
      ...(runtimeStart && { runtime_requested_elapsed_ms: runtimeStartRequested - started,
        runtime_observed_elapsed_ms: runtimeStartObserved - started }),
      pilot_sha256: pilotStart?.binary_sha256 ?? meta.pilot_sha256, pilot_build: pilotBuild,
      host_helper_sha256: meta.helper_sha256, runner_network: runnerNetwork?.start }, started);
    save();
    if (options['host-state']) {
      observeHostState();
      hostObserver = setInterval(observeHostState, sampleMs);
    }
    sampling = sampleContinuously(observeRuntime);
    const checkpoint = setInterval(() => {
      measuredMs = Math.min(duration, performance.now() - started);
      save();
    }, 30_000);
    try {
      const tasks = [...roles.map((role, index) => lane(role, duration, index)), injectPlan(plan), cloneStress()];
      await Promise.all(tasks.map((task) => task.catch((error) => {
        soakStop.abort();
        if (!terminalInterruption) report.error ??= error.message;
      })));
    } finally {
      clearInterval(checkpoint);
    }
  } catch (error) {
    report.error ??= error.message;
  } finally {
    measuredMs = started === undefined ? 0 : Math.min(duration, performance.now() - started);
    soakStop.abort();
    await sampling;
    let runtimeFinish;
    let runtimeFinishTiming;
    if (observeRuntime && started !== undefined && !terminalInterruption) {
      try {
        const requested = performance.now();
        runtimeFinish = await host(['runtime-build'], 30_000);
        runtimeFinishTiming = { runtime_requested_elapsed_ms: requested - started,
          runtime_observed_elapsed_ms: performance.now() - started };
      } catch {
        console.warn('Could not observe both runtime services at the end of the soak');
      }
    }
    try {
      if (started !== undefined) observeHostState();
      await finalCheckpoint();
    } catch (error) {
      if (started !== undefined) observeHostState();
      if (!terminalInterruption) report.cleanup_error = error.message;
    } finally {
      clearInterval(hostObserver);
      if (report.package_guard && started !== undefined && !terminalInterruption) {
        report.package_guard.after = await packageGuard();
        for (const role of ['runner', 'fixture']) {
          if (!report.package_guard.after[role].error &&
              report.package_guard.before[role].held_since_unix_seconds !==
              report.package_guard.after[role].held_since_unix_seconds) {
            report.package_guard.after[role].error = 'Package guard changed during the soak';
          }
        }
      }
    }
    if (started !== undefined) observeHostState();
    let pilotFinish;
    if (pilotBuild && started !== undefined && !terminalInterruption) {
      try {
        pilotFinish = await host(['pilot-build']);
      } catch {
        console.warn('Could not observe the running Pilot build at the end of the soak');
      }
    }
    if (runnerNetwork && started !== undefined && !terminalInterruption) {
      try {
        runnerNetwork.finish = await measureNetwork();
        requireQualifiedRunnerNetwork(runnerNetwork.finish);
        if (!sameRunnerNetwork(runnerNetwork.start, runnerNetwork.finish)) {
          throw new Error('The release soak runner-to-fixture path changed');
        }
      } catch (error) {
        report.error ??= error.message;
      }
    }
    await counterRefresh;
    record({ operation: 'soak', outcome: 'finish', run_id: runId, measured_ms: measuredMs,
      runtime_build: runtimeFinish, ...runtimeFinishTiming, runner_network: runnerNetwork?.finish,
      pilot_sha256: pilotFinish?.binary_sha256, pilot_version: pilotFinish?.version,
      final_sample_id: report.final_checkpoint?.sample_id, terminal: Boolean(terminalInterruption),
      run_incomplete: Boolean(report.run_incomplete),
      run_failed: Boolean(report.error || report.host_state_error || report.cleanup_error ||
        Object.values(report.package_guard?.after ?? {}).some((item) => item.error)) });
    try {
      report.raw_evidence = await archiveLogs(options.out);
      if (options.release) {
        const bundle = await readVerifiedArchive(options.out, report);
        if (bundle) releaseReplay = replaySoak(bundle);
      }
    } catch (error) {
      report.archive_error = error.message;
    }
    save();
  }
  console.log(readFileSync(join(options.out, 'summary.md'), 'utf8'));
  if (terminalInterruption || report.error || report.cleanup_error || report.archive_error || report.host_state_error ||
      (options.release && report.gate?.status !== 'pass')) process.exitCode = 1;
}

try {
  await main();
} finally {
  await client.close();
}
