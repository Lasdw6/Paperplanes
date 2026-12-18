import { hostInterruptionFor } from './interruptions.mjs';

export const recoveryProbeRole = 'recovery-probe';
export const nearFullReplayVersion = 3;
export const hostMemoryReplayVersion = 4;
export const storageProxyReplayVersion = 5;
export const plannedLossReplayVersion = 6;
export const storageProxyErrorHeader = 'x-paperplanes-gate-proxy-error';
export const storageProxyErrorMarker = 'upstream-unavailable';

export const scenarios = {
  'kill-node': { max_ms: 90_000, losesFleet: true, service: 'paperplanes-node' },
  'kill-server': { max_ms: 30_000, preserve: true, service: 'paperplanes-server' },
  'kill-vmm': { max_ms: 60_000, preserve: true },
  'restart-node': { max_ms: 90_000, losesFleet: true, service: 'paperplanes-node' },
  'restart-server': { max_ms: 30_000, preserve: true, service: 'paperplanes-server' },
  reboot: { max_ms: 180_000, losesFleet: true },
  'crash-host': { max_ms: 180_000, losesFleet: true, hook: true },
  'full-sandboxes': { max_ms: 60_000, preserve: true, storage: true },
  'full-state': { max_ms: 60_000, preserve: true, storage: true },
  'sqlite-read-only': { max_ms: 60_000, preserve: true, storage: true },
  'sqlite-fsync': { max_ms: 60_000, preserve: true, storage: true, hook: true },
  'pilot-loss': { max_ms: 10_000, preserve: true, available: true },
  'restart-pilot': { max_ms: 30_000, preserve: true, pilot: true, service: 'pilot' },
  'near-full-sandboxes': { max_ms: 60_000, preserve: true, storage: true },
  'host-memory-pressure': { max_ms: 60_000, preserve: true, held: true },
  'guest-oom': { max_ms: 30_000, preserve: true },
  'clock-skew': { max_ms: 30_000, preserve: true, held: true },
  'runner-loss': { max_ms: 30_000, preserve: true, hook: true },
  'spot-notice': { max_ms: 30_000, preserve: true, held: true, hook: true },
  upgrade: { max_ms: 180_000, hook: true, preserve: true },
};

export function retiringSandbox(vm) {
  return Boolean(!vm.death && vm.deleteStarted !== undefined && !vm.end);
}

export function observeSandboxSample(vm, requested, present) {
  if (requested < vm.born || requested <= vm.lastSampleAt || vm.end) return false;
  vm.lastSampleAt = requested;
  if (present) verifySandboxLive(vm, requested);
  return true;
}

export function verifySandboxLive(vm, at) {
  vm.lastLiveAt = Math.max(vm.lastLiveAt ?? vm.born, at);
  if (vm.missing && at >= vm.missing.at) vm.missing = undefined;
}

export function verifyGuestLiveness(vm, outcome, at) {
  if (outcome === 'ok' || outcome === 'timeout') verifySandboxLive(vm, at);
}

export function unexpectedNeighborDeaths(events, victim) {
  return events.filter((event) => event.operation === 'survival' && event.outcome === 'death' && event.id !== victim)
    .map((event) => event.id);
}

export function preFaultLosses(ids, events) {
  const cohort = new Set(ids);
  const deleted = new Map();
  const completed = (event) => event.elapsed_ms + (event.duration_ms ?? 0);
  for (const event of events) {
    if (cohort.has(event.id) && event.operation === 'delete' && event.status === 204) {
      deleted.set(event.id, Math.min(completed(event), deleted.get(event.id) ?? Infinity));
    }
  }
  return events.filter((event) => cohort.has(event.id) &&
    ((event.operation === 'survival' && event.outcome !== 'retired') ||
      (['delete', 'exec', 'pause', 'resume'].includes(event.operation) && event.status === 404 &&
        completed(event) < (deleted.get(event.id) ?? Infinity))));
}

export function finishSandboxDelete(vm, status, requested) {
  vm.end ??= status === 404 ? vm.lastLiveAt ?? vm.born : requested;
}

export function replacementGeneration(samples, service, oldPid, dispatch) {
  if (!Number.isInteger(oldPid) || oldPid <= 0) return;
  const current = samples.filter((sample) => sample.requested >= dispatch).reduce((latest, sample) =>
    !latest || sample.requested > latest.requested ? sample : latest, undefined);
  const replacement = current?.services[service];
  if (replacement?.ready === true && Number.isInteger(replacement.pid) &&
      replacement.pid > 0 && replacement.pid !== oldPid) return current;
}

export function crashSnapshotFleet(snapshot) {
  const active = snapshot?.sqlite?.active;
  const instances = snapshot?.node_diagnostics?.instances;
  if (snapshot?.sqlite?.error || !active || typeof active !== 'object' ||
      Array.isArray(active) || !Array.isArray(instances)) return;
  const fleet = new Map();
  for (const { internal, sandbox_id, instance_id } of instances) {
    if (internal || !Object.hasOwn(active, sandbox_id)) continue;
    if (!instance_id || fleet.has(sandbox_id)) return;
    fleet.set(sandbox_id, instance_id);
  }
  return fleet;
}

export function faultSandboxes(live, faultName, snapshot) {
  if (faultName === 'crash-host') {
    const fleet = crashSnapshotFleet(snapshot);
    if (!fleet?.size) throw new Error('Crash requires a pre-fault node and SQLite inventory of the workload');
    return Array.from(fleet, ([id, instance]) => {
      const vm = live.get(id);
      if (!vm?.durable || vm.role === recoveryProbeRole || vm.role === 'pairing' ||
          vm.death || vm.plannedLoss || retiringSandbox(vm)) {
        throw new Error('Every pre-crash sandbox needs a durable marker and an observed instance: ' + id);
      }
      return { ...vm, instance };
    });
  }
  return [...live.values()].filter((vm) => vm.role !== recoveryProbeRole && vm.durable && !vm.plannedLoss && !retiringSandbox(vm) &&
    (faultName !== 'kill-vmm' || !vm.death));
}

export function killVmmTargets(candidates) {
  const sentinels = candidates.filter((vm) => vm.role === 'agent' || vm.role === 'parked');
  if (sentinels.length === 0) return [];
  if (sentinels.length === 1) return candidates.filter((vm) => vm.role === 'ci');
  return candidates;
}

export function createOutcome(status, data) {
  if (status === 409 && data?.error?.code === 'capacity_exceeded') return 'capacity';
  return status === 201 && typeof data?.id === 'string' && data.state === 'running' ? 'ok' : 'failed';
}

export function execOutcome(status, data, expectedTimeout, customerDeadline = expectedTimeout) {
  if (status !== 200 || data?.guest_oom_kills > 0) return 'failed';
  if (customerDeadline && data?.exit_code === 124) return 'timeout';
  return !expectedTimeout && data?.exit_code === 0 ? 'ok' : 'failed';
}

const rate = (n, d) => d ? n / d : null;
export const execPhases = new Set(['fsync-marker', 'heartbeat', 'fixture', 'install', 'test', 'cpu', 'customer-timeout']);

export function verifiedExec(event, format) {
  if (event.operation !== 'exec' || !execPhases.has(event.phase) || event.status !== 200) return false;
  if (event.phase === 'customer-timeout') return event.outcome === 'timeout' && event.exit_code === 124;
  if (event.outcome !== 'ok' || event.exit_code !== 0) return false;
  return !['fsync-marker', 'heartbeat'].includes(event.phase) ||
    (format === evidenceFormat && verifiedMarker(event));
}

const measuredOperations = new Set(['create', 'exec', 'upload', 'download', 'delete', 'pause', 'resume', 'survival']);

export function latency(samples) {
  const times = [...samples].sort((a, b) => a - b);
  const percentile = (p) => times[Math.ceil(p * times.length) - 1] ?? null;
  return { n: times.length, p50: percentile(0.5), p95: percentile(0.95),
    p99: percentile(0.99), p999: percentile(0.999) };
}

function outcomes(attempts, success) {
  return { attempts, success, failed: attempts - success, success_rate: rate(success, attempts) };
}

export function offlineSli(events, sentinels, format) {
  const attempts = events.filter((event) => sentinels.has(event.id) &&
    ['exec', 'upload', 'download'].includes(event.operation));
  const verified = (event) => format === evidenceFormat &&
    (event.operation === 'exec' ? verifiedExec(event, format) :
      event.outcome === 'ok' && event.status === (event.operation === 'upload' ? 204 : 200));
  const good = attempts.filter(verified);
  const passing = new Set(good.filter((e) => e.operation === 'exec' && e.phase === 'heartbeat').map((e) => e.id));
  return { ...outcomes(attempts.length, good.length),
    sentinels: sentinels.size, verified_sentinels: passing.size };
}

// The host collector sleeps for five seconds between completed samples. Allow
// one second of collector overhead when correlating a proxy response with it.
const storageProxySampleWindowMs = 6_000;

export function storageProxySamples(injection, samples) {
  const { active_from_ms: from, active_to_ms: to, sqlite_io_error, read_only } = injection;
  if (!(sqlite_io_error === true || read_only === true) || !Number.isFinite(from) ||
      !Number.isFinite(to) || to <= from) return [];
  return samples.filter((row) => row.unix_ms >= from && row.unix_ms <= to &&
    Object.hasOwn(row.services ?? {}, 'paperplanes-server')).map((row) => ({ unix_ms: row.unix_ms,
    unavailable: row.services['paperplanes-server'] === null &&
      (row.state_mount === null || row.state_mount?.writable === false) }));
}

function confirmedProxyStorageFailure(event, samples) {
  const { status, started_ms: start, time_ms: end } = event;
  if (event.proxy_upstream_unavailable !== true || ![502, 504].includes(status) || event.error?.code ||
      !Number.isFinite(start) || !Number.isFinite(end) || end < start) return false;
  return samples.some(({ unix_ms, unavailable }) => unavailable === true &&
    Math.abs(unix_ms - end) <= storageProxySampleWindowMs) &&
    !samples.some(({ unix_ms, unavailable }) => unavailable === false && unix_ms >= start && unix_ms <= end);
}

export function storageAdmissions(scenario, attempts, apiOffline = false, proxySamples = []) {
  // A full state volume can still reuse allocated SQLite/WAL pages.
  const committed = attempts.filter((event) => event.outcome === 'ok' && event.status === 201 && event.state === 'running').length;
  const sqliteFault = scenario === 'sqlite-fsync' || scenario === 'sqlite-read-only';
  const sandboxFault = scenario === 'near-full-sandboxes' || scenario === 'full-sandboxes';
  const capacity = (event) => event.outcome === 'capacity' && event.status === 409 && event.error?.code === 'capacity_exceeded';
  const rejected = attempts.filter((event) => {
    if (sandboxFault) return capacity(event);
    if (event.outcome !== 'failed') return false;
    const gated = event.status === 503 && event.error?.code === 'storage_unavailable';
    return sqliteFault ? gated || (apiOffline && (!event.status || confirmedProxyStorageFailure(event, proxySamples)))
      : gated || event.status === 500;
  }).length;
  const diskRejected = attempts.some((event) => capacity(event) &&
    event.error.details?.scope === 'host' && event.error.details.resource === 'disk');
  const ok = sandboxFault ? diskRejected && rejected === attempts.length :
    sqliteFault ? attempts.length > 0 && rejected === attempts.length :
    scenario === 'full-state' ? attempts.length > 0 && committed + rejected === attempts.length :
    rejected > 0;
  return { ok, attempts: attempts.length, committed, rejected };
}

const goneSandboxRequest = (event) => event.status === 410 && measuredOperations.has(event.operation);

export function attemptFault(event, windows, plannedLosses) {
  if (plannedLosses && goneSandboxRequest(event)) {
    const loss = plannedLosses.get(event.id);
    return event.error?.code === 'sandbox_dead' && loss && event.elapsed_ms >= loss.elapsed_start_ms
      ? loss.index : undefined;
  }
  const end = event.elapsed_ms + (event.operation === 'survival' ? 0 : event.duration_ms ?? 0);
  return windows.find((fault) =>
    end >= fault.elapsed_start_ms &&
    event.elapsed_ms < (fault.sli_end_elapsed_ms ?? fault.elapsed_end_ms ?? Infinity))?.index;
}

export function confirmedNearFull(injection, host, holdSeconds) {
  const { nearly_full, active_from_ms: from, active_to_ms: to, available_bytes, max_available_bytes,
    reserve_bytes, near_full_samples: samples, near_full_start_sample: first, top_ups: topUps } = injection;
  const target = 64 * 1024 * 1024;
  if (nearly_full !== true || !Array.isArray(samples) || !Number.isSafeInteger(first) || first < 0 || first >= samples.length ||
      !Array.isArray(topUps) || !Number.isSafeInteger(reserve_bytes) || !Number.isSafeInteger(holdSeconds) ||
      to - from < holdSeconds * 1000) return false;
  if ((first > 0 && !topUps.some((row) => row?.before_sample + 1 === first)) ||
      !topUps.every((row) => Number.isSafeInteger(row?.before_sample) && row.before_sample >= 0 &&
        samples[row.before_sample]?.available_bytes === row.before_bytes &&
        samples[row.before_sample + 1]?.available_bytes === row.after_bytes &&
        row.allocated_bytes === row.before_bytes - target && row.allocated_bytes > 0)) return false;
  const window = samples.slice(first);
  const initial = window[0];
  const belowReserve = (bytes) => Number.isSafeInteger(bytes) && bytes >= 0 && bytes < reserve_bytes;
  if (initial?.time_ms !== from || window.at(-1)?.time_ms !== to || initial.available_bytes !== available_bytes ||
      !(available_bytes > 0 && available_bytes <= target)) return false;
  if (!window.every((sample, i) => Number.isSafeInteger(sample?.time_ms) && belowReserve(sample.available_bytes) &&
      (!i || (sample.time_ms >= window[i - 1].time_ms && sample.time_ms - window[i - 1].time_ms <= 1_000))) ||
      Math.max(...window.map((sample) => sample.available_bytes)) !== max_available_bytes) return false;
  const observations = host.filter((row) => row.unix_ms >= from && row.unix_ms <= to);
  return observations.length > 0 && observations.every((row) => belowReserve(row.sandbox_fs?.available_bytes));
}

export function confirmedHostMemoryPressure(injection, host, holdSeconds) {
  const { pressure_observed, active_from_ms: from, active_to_ms: to, reserve_bytes: reserve, target_bytes: target,
    host_oom_kill_delta: oomDelta, memory_oom_kills_before: oomBefore, memory_samples: samples,
    memory_start_sample: first, memory_adjustments: adjustments } = injection;
  const mib = 1024 * 1024;
  const slack = 64 * mib;
  const safe = (bytes) => Number.isSafeInteger(bytes) && bytes >= 768 * mib;
  const qualifies = (bytes) => safe(bytes) && bytes < reserve;
  if (pressure_observed !== true || oomDelta !== 0 || !Number.isSafeInteger(oomBefore) || oomBefore < 0 ||
      !Number.isSafeInteger(reserve) || target !== Math.min(4096 * mib, reserve - 128 * mib) || target < 1536 * mib ||
      !Number.isSafeInteger(holdSeconds) || holdSeconds <= 0 || !Array.isArray(adjustments) || !Array.isArray(samples) ||
      !Number.isSafeInteger(first) || first < 0 || first >= samples.length || samples[first]?.time_ms !== from ||
      samples.at(-1)?.time_ms !== to || to - from < holdSeconds * 1000 ||
      to - samples[0]?.time_ms > (holdSeconds + 30) * 1000) return false;
  if (!samples.every((sample, index) => Number.isSafeInteger(sample?.time_ms) && safe(sample.available_bytes) &&
      sample.oom_kills === oomBefore && (!index || (sample.time_ms >= samples[index - 1].time_ms &&
        sample.time_ms - samples[index - 1].time_ms <= 1_000)))) return false;
  const lastBreach = samples.findLastIndex((sample) => sample.available_bytes >= reserve);
  if (first !== lastBreach + 1 || samples[first].available_bytes > target + slack) return false;

  const bySample = new Map(adjustments.map((row) => [row?.before_sample, row]));
  if (bySample.size !== adjustments.length || !adjustments.every((row) => Number.isSafeInteger(row?.before_sample) &&
      row.before_sample > 0 && samples[row.before_sample]?.available_bytes === row.before_bytes &&
      samples[row.before_sample + 1]?.available_bytes === row.after_bytes &&
      Number.isSafeInteger(row.bytes) && row.bytes > 0 && row.bytes % (32 * mib) === 0 &&
      (row.before_bytes > target + slack ? row.action === 'top-up' :
        row.before_bytes < target - slack && row.action === 'release'))) return false;
  if (samples.some(({ available_bytes: bytes }, index) => index > 0 && !bySample.has(index - 1) &&
      Math.abs(bytes - target) > slack && !bySample.has(index))) return false;

  const observations = host.filter((row) => row.unix_ms >= from && row.unix_ms <= to);
  return observations.length > 0 && observations.every((row) =>
    qualifies(row.memory_kib?.MemAvailable * 1024) && row.oom_kills?.oom_kill === oomBefore);
}

export function exposure(from, to, windows) {
  const all = Math.max(0, to - from);
  const injected = windows.reduce((sum, [a, b]) => sum + Math.max(0, Math.min(to, b) - Math.max(from, a)), 0);
  return { all, steady: Math.max(0, all - injected) };
}

export function simultaneousRoleExposure(intervals, windows) {
  const roles = new Map();
  const changes = intervals.flatMap(({ role, from, to }) => to > from
    ? [{ at: from, role, delta: 1 }, { at: to, role, delta: -1 }] : []);
  changes.sort((a, b) => a.at - b.at);
  let previous = 0;
  let steady = 0;
  for (const { at, role, delta } of changes) {
    if (roles.size === 3) steady += exposure(previous, at, windows).steady;
    const count = (roles.get(role) ?? 0) + delta;
    if (count) roles.set(role, count);
    else roles.delete(role);
    previous = at;
  }
  return steady;
}

export class SliCounters {
  createAttempts = 0;
  createCapacity = 0;
  capacityByScope = new Map();
  latencies = [];
  execAttempts = 0;
  execGood = 0;
  execLatencies = [];
  timeouts = 0;
  deaths = 0;
  plannedDeaths = 0;
  calls = new Map();

  add(event, format) {
    if (['upload', 'download', 'delete', 'pause', 'resume'].includes(event.operation)) {
      const counts = this.calls.get(event.operation) ?? { attempts: 0, success: 0, already_absent: 0 };
      counts.attempts++;
      const verifiedTransition = !['pause', 'resume'].includes(event.operation) ||
        (event.status === 200 && event.state === (event.operation === 'pause' ? 'paused' : 'running'));
      if (event.outcome === 'ok' && verifiedTransition) counts.success++;
      if (event.outcome === 'absent') counts.already_absent++;
      this.calls.set(event.operation, counts);
      return;
    }
    switch (event.operation) {
      case 'create':
        this.createAttempts++;
        if (event.outcome === 'ok') this.latencies.push(event.duration_ms);
        if (event.outcome === 'capacity') {
          this.createCapacity++;
          const scope = event.error?.details?.scope ?? 'missing';
          this.capacityByScope.set(scope, (this.capacityByScope.get(scope) ?? 0) + 1);
        }
        break;
      case 'exec':
        this.execAttempts++;
        if (verifiedExec(event, format)) {
          this.execGood++;
          if (Number.isFinite(event.duration_ms)) this.execLatencies.push(event.duration_ms);
        }
        if (event.outcome === 'timeout' && verifiedExec(event, format)) this.timeouts++;
        break;
      case 'survival':
        if (event.outcome === 'death') this.deaths++;
        if (event.outcome === 'planned-loss') this.plannedDeaths++;
        break;
    }
  }

  summarize(sandboxMs) {
    const success = this.latencies.length;
    const upload = this.calls.get('upload') ?? { attempts: 0, success: 0 };
    const download = this.calls.get('download') ?? { attempts: 0, success: 0 };
    const deleted = this.calls.get('delete') ?? { attempts: 0, success: 0, already_absent: 0 };
    const transitions = Object.fromEntries(['pause', 'resume'].map((operation) => {
      const result = this.calls.get(operation);
      return [operation, outcomes(result?.attempts ?? 0, result?.success ?? 0)];
    }));
    const hours = sandboxMs / 3_600_000;
    return {
      create: {
        attempts: this.createAttempts, success, capacity: this.createCapacity,
        capacity_by_scope: Object.fromEntries(this.capacityByScope),
        failed: this.createAttempts - success - this.createCapacity,
        success_rate: rate(success, this.createAttempts - this.createCapacity),
        gross_success_rate: rate(success, this.createAttempts),
        capacity_rate: rate(this.createCapacity, this.createAttempts),
        latency_ms: latency(this.latencies),
      },
      exec: { ...outcomes(this.execAttempts, this.execGood),
        customer_timeouts: this.timeouts, latency_ms: latency(this.execLatencies) },
      file_transfer: { ...outcomes(upload.attempts + download.attempts, upload.success + download.success),
        upload: outcomes(upload.attempts, upload.success), download: outcomes(download.attempts, download.success) },
      delete: { ...outcomes(deleted.attempts, deleted.success), already_absent: deleted.already_absent },
      ...transitions,
      survival: { unexpected_deaths: this.deaths, planned_deaths: this.plannedDeaths, sandbox_hours: hours,
        deaths_per_1000_hours: rate(this.deaths * 1000, hours),
        zero_death_95pct_upper_per_1000_hours: this.deaths === 0 ? rate(-Math.log(0.05) * 1000, hours) : null },
    };
  }
}

export class SoakCounters {
  all = new SliCounters();
  steady = new SliCounters();
  interruptions = new Map();
  telemetryErrors = 0;
  steadyTelemetryFailure = false;

  constructor(replayVersion = storageProxyReplayVersion) {
    this.replayVersion = replayVersion;
  }

  add(event, durationMs, interruptions, format) {
    const telemetry = event.operation === 'host-sample' && event.outcome === 'failed';
    if (!telemetry && (!measuredOperations.has(event.operation) ||
        event.elapsed_ms < 0 || event.elapsed_ms >= durationMs)) return;
    const windows = this.replayVersion >= plannedLossReplayVersion && goneSandboxRequest(event)
      ? interruptions.filter((window) => window.terminal) : interruptions;
    const interruption = hostInterruptionFor(event, windows);
    if (interruption) {
      const counts = this.interruptions.get(interruption) ?? {};
      counts[event.operation] = (counts[event.operation] ?? 0) + 1;
      this.interruptions.set(interruption, counts);
    } else if (telemetry) {
      this.telemetryErrors++;
      if (event.fault === undefined) this.steadyTelemetryFailure = true;
    } else if (event.role !== recoveryProbeRole) {
      this.all.add(event, format);
      if (event.fault === undefined) this.steady.add(event, format);
    }
  }
}

export const evidenceFormat = 2;

const commonFaultChecks = [
  'fault applied', 'three fresh create and exec round trips', 'no fault resource leaks',
  'launch disk credit balance', 'SQLite quick_check',
];
const controllerChecks = ['controller connection loss confirmed', 'controller connection restored',
  'existing agent sandboxes served while controller was unreachable'];
const specificFaultChecks = {
  'kill-vmm': ['selected VMM gone', 'no unexpected non-victim deaths'],
  reboot: ['host boot ID changed'],
  'crash-host': ['host boot ID changed', 'offline disk integrity before node cleanup',
    'same writable state filesystem recovered'],
  'sqlite-fsync': ['same writable state filesystem recovered', 'injector restored the faulted path'],
  'pilot-loss': [...controllerChecks, 'local data plane available during injected interval'],
  'restart-pilot': controllerChecks,
  'host-memory-pressure': ['host memory was pressured without an OOM kill'],
  'guest-oom': ['guest OOM killed the workload and spared the sandbox'],
  'clock-skew': ['host skew was observed and the clock restored'],
  'runner-loss': ['runner lost transport during partition', 'independent data-plane probe remained available'],
  'spot-notice': ['consumer observed the interruption notice', 'new creates receive the Spot drain reason'],
  upgrade: ['next version installed under load', 'injected upgrade rolled back with original VMs', 'pre-fault sandboxes survived'],
};

export const nodeRestartFault = (name) => name === 'kill-node' || name === 'restart-node';
export const nodeContinuityCheck = 'pre-fault sandbox processes and guests preserved';

export function faultScenario(name, preservesNode) {
  const spec = Object.hasOwn(scenarios, name) && scenarios[name];
  return nodeRestartFault(name) && preservesNode ? { ...spec, losesFleet: false } : spec;
}

export function requiredFaultChecks(name, preservesNode = false) {
  const spec = faultScenario(name, preservesNode);
  if (!spec) return [];
  return [...commonFaultChecks, ...(specificFaultChecks[name] ?? []),
    ...(spec.service ? ['service process replaced'] : []),
    ...(spec.hook && ['runner-loss', 'spot-notice'].includes(name) ? ['injector restored the faulted path'] : []),
    ...(spec.losesFleet ? ['pre-fault sandbox VMMs gone', 'warm pool repopulated'] : []),
    ...(name === 'upgrade' || (nodeRestartFault(name) && preservesNode) ? [nodeContinuityCheck] : []),
    ...(spec.preserve ? ['surviving sentinels preserved'] : []),
    ...(spec.held ? ['existing guest work served throughout the held fault'] : []),
    ...(spec.storage ? ['storage impairment confirmed', 'create behavior during confirmed storage fault',
      'existing guest service or verified state-mount outage'] : []),
    ...(spec.storage || spec.available || spec.held || spec.pilot || name === 'runner-loss' ? ['verified fault interval'] : []),
  ];
}

const nonnegative = (value) => Number.isFinite(value) && value >= 0;
const count = (value) => Number.isSafeInteger(value) && value >= 0;
const isRate = (value) => nonnegative(value) && value <= 1;
const sha256 = (value) => typeof value === 'string' && /^[0-9a-f]{64}$/.test(value);
const validPid = (value) => Number.isSafeInteger(value) && value > 0;
const guestBootId = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const sameIds = (expected, actual) => Array.isArray(expected) && Array.isArray(actual) && expected.length > 0 &&
  expected.length === actual.length && new Set(actual).size === actual.length && expected.every((id) => actual.includes(id));

function scenarioEvidence(fault, spec, checks, format) {
  const { name, injection } = fault;
  const during = (event) => event.started_ms >= injection.active_from_ms && event.time_ms <= injection.active_to_ms;
  if (spec.losesFleet) {
    const fleet = fault.fleet_before_injection;
    const observed = checks.get('pre-fault sandbox VMMs gone');
    if (!Array.isArray(observed) || !sameIds(fleet, observed.map((vm) => vm.sandbox_id)) ||
        !observed.every((vm) => vm.present === false) ||
        !checks.get('warm pool repopulated')) return false;
  }
  if (spec.storage) {
    const flag = name === 'near-full-sandboxes' ? 'nearly_full' : name.startsWith('full-') ? 'enospc'
      : name === 'sqlite-read-only' ? 'read_only' : 'sqlite_io_error';
    const service = checks.get('existing guest service or verified state-mount outage');
    const outage = service?.api_offline === true && fault.state_mount_outages?.some((row) =>
      row.unix_ms >= injection.active_from_ms && row.unix_ms <= injection.active_to_ms && row.mount?.writable !== true);
    const guest = service?.guest_exec;
    const cohort = new Set(fault.before);
    if (injection[flag] !== true || !Array.isArray(fault.storage_admissions) ||
        fault.storage_admissions.some((row) => row.operation !== 'create' || !during(row)) ||
        !storageAdmissions(name, fault.storage_admissions, outage, fault.storage_proxy_samples).ok ||
        !(outage || (guest && guest.operation === 'exec' && during(guest) &&
          cohort.has(guest.id) && verifiedExec(guest, format)))) return false;
  }
  if (name === 'crash-host' || name === 'sqlite-fsync') {
    const { before, after } = checks.get('same writable state filesystem recovered') ?? {};
    if (!before?.uuid || !before.fstype || after?.uuid !== before.uuid || after.fstype !== before.fstype ||
        after.writable !== true) return false;
  }
  if (name === 'crash-host') {
    const markers = checks.get('offline disk integrity before node cleanup');
    if (!Array.isArray(markers) || !sameIds([...new Set(fault.before)], markers.map((marker) => marker.id)) ||
        !Array.isArray(injection.disks) || !sameIds(markers.map((marker) => marker.id), injection.disks.map((disk) => disk.id)) ||
        !markers.every((marker) => sha256(marker.sha256) && injection.disks.some((disk) => disk.id === marker.id &&
          disk.fsck_ok === true && disk.before_runtime_start === true && disk.sha256 === marker.sha256))) return false;
  }
  if (spec.available || spec.pilot) {
    if (injection.control_plane_disconnected !== true || injection.control_plane_reconnected !== true) return false;
  }
  if (name === 'guest-oom') return injection.response_status === 200 && injection.exit_code === 137 &&
    injection.oom_kill_delta > 0 && injection.heartbeat_ok === true;
  if (name === 'host-memory-pressure') return injection.pressure_observed === true && injection.host_oom_kill_delta === 0;
  if (name === 'clock-skew') return Math.abs(injection.observed_offset_ms) >= 100_000 &&
    Math.abs(injection.restored_offset_ms) < 2_000;
  if (name === 'runner-loss') {
    const attempts = checks.get('runner lost transport during partition');
    const probe = injection.independent_probe;
    return Array.isArray(attempts) && attempts.length > 0 && attempts.every((row) =>
      row.operation === 'runner-transport' && during(row) && !row.status && row.error) &&
      probe?.status === 200 && probe.exit_code === 0 && probe.started_ms >= injection.active_from_ms &&
      probe.finished_ms <= injection.active_to_ms && sha256(probe.sha256) &&
      probe.sha256 === checks.get('independent data-plane probe remained available')?.expected_sha256;
  }
  if (name === 'spot-notice') {
    const creates = checks.get('new creates receive the Spot drain reason');
    return injection.notice_observed === true && Array.isArray(creates) && creates.length > 0 && creates.every((row) =>
      row.operation === 'create' && during(row) && row.outcome === 'capacity' &&
      row.error?.details?.resource === 'spot interruption');
  }
  if (name === 'upgrade') {
    const { rollback, forward, instances_before, instances_after, active_sandboxes,
      guest_boot_ids_before, guest_boot_ids_after } = injection;
    if (!Array.isArray(active_sandboxes)) return false;
    const ids = active_sandboxes.map((vm) => vm?.id);
    return injection.installed === true && injection.stock_installer === true &&
      injection.rollback_verified === true && rollback?.injected === true && rollback.exit_code === 2 &&
      forward?.exit_code === 0 && injection.before_version !== injection.after_version &&
      injection.after_version === injection.candidate_version &&
      sha256(injection.before_sha256) && sha256(injection.candidate_sha256) &&
      injection.before_sha256 !== injection.candidate_sha256 &&
      rollback.restored_sha256 === injection.before_sha256 && rollback.restored_version === injection.before_version &&
      injection.after_sha256 === injection.candidate_sha256 &&
      sameIds(ids, Object.keys(instances_before ?? {})) &&
      sameIds(ids, Object.keys(instances_after ?? {})) && sameIds(ids, Object.keys(rollback.instances ?? {})) &&
      [guest_boot_ids_before, rollback.guest_boot_ids, guest_boot_ids_after].every((boots) => sameIds(ids, Object.keys(boots ?? {}))) &&
      active_sandboxes.some((vm) => vm?.state === 'running') &&
      ids.every((id) => {
        const prior = instances_before[id];
        const boot = guest_boot_ids_before[id];
        return guestBootId.test(boot ?? '') && rollback.guest_boot_ids[id] === boot && guest_boot_ids_after[id] === boot &&
          typeof prior?.instance_id === 'string' && validPid(prior.pid) && validPid(prior.start_ticks) &&
          [instances_after[id], rollback.instances[id]].every((vm) => vm?.instance_id === prior.instance_id &&
            vm.pid === prior.pid && vm.start_ticks === prior.start_ticks);
      });
  }
  return true;
}

export function scoreFault(fault, format) {
  if (fault.status === 'interrupted') return 'interrupted';
  if (fault.status === 'fail' || (Array.isArray(fault.checks) && fault.checks.some((check) => check?.passed === false &&
      (check.name !== 'three fresh create and exec round trips' || fault.recovery?.status !== 'unobserved'))) ||
      fault.resource_audit?.leaks?.length || fault.leaks?.length || fault.unexpected_deaths?.length) return 'fail';
  const spec = faultScenario(fault.name, fault.preserves_node);
  if (format !== evidenceFormat || !spec || fault.status === 'incomplete' || !Array.isArray(fault.checks) ||
      !requiredFaultChecks(fault.name, fault.preserves_node).every((name) => {
        const matches = fault.checks.filter((check) => check?.name === name);
        return matches?.length === 1 && matches[0].passed === true;
      }) || fault.checks.some((check) => check?.passed !== true)) return 'incomplete';
  const checks = new Map(fault.checks.map((check) => [check.name, check.evidence]));
  if (fault.injection?.applied !== true || !Array.isArray(checks.get('SQLite quick_check')) ||
      checks.get('SQLite quick_check').length !== 1 || checks.get('SQLite quick_check')[0] !== 'ok' ||
      checks.get('launch disk credit balance')?.ok !== true) return 'incomplete';
  if (requiredFaultChecks(fault.name).includes('verified fault interval') &&
      (!nonnegative(fault.injection.active_from_ms) || !nonnegative(fault.injection.active_to_ms) ||
        fault.injection.active_to_ms <= fault.injection.active_from_ms)) return 'incomplete';
  if (requiredFaultChecks(fault.name).includes('injector restored the faulted path') &&
      fault.injection.restored !== true) return 'incomplete';
  if (spec.preserve) {
    const sentinels = checks.get('surviving sentinels preserved');
    if (!Array.isArray(sentinels) || !sentinels.length || !Array.isArray(fault.sentinel_heartbeats) ||
        sentinels.some((id) => !fault.sentinel_heartbeats.some((event) => event.id === id &&
          ['agent', 'parked'].includes(event.role) && event.operation === 'exec' && event.phase === 'heartbeat' &&
          event.started_ms >= fault.recovery?.proof?.origin && verifiedExec(event, format)))) return 'incomplete';
  }
  if (spec.held || spec.pilot || spec.available) {
    const observed = fault.interval_continuity;
    if (!Array.isArray(observed?.sentinels) || !observed.sentinels.length || !Array.isArray(observed.events)) return 'incomplete';
    const intervalEvents = observed.events.filter((event) => event.started_ms >= fault.injection.active_from_ms &&
      event.time_ms <= fault.injection.active_to_ms);
    const continuity = offlineSli(intervalEvents, new Set(observed.sentinels), format);
    if (continuity.success_rate !== 1 || continuity.verified_sentinels !== observed.sentinels.length) return 'incomplete';
    if (spec.available && !freshContinuity(intervalEvents, format).ok) return 'incomplete';
  }
  if (!nonnegative(fault.recovery?.round_trip_ms) || fault.recovery.status !== 'recovered' ||
      fault.recovery.round_trip_ms > spec.max_ms || !nonnegative(fault.recovery.completed_elapsed_ms) ||
      !nonnegative(fault.elapsed_start_ms) || fault.recovery.completed_elapsed_ms < fault.elapsed_start_ms ||
      fault.resource_audit?.status !== 'complete' || !Array.isArray(fault.resource_audit.leaks) ||
      fault.resource_audit.possible_leaks?.length || fault.resource_audit.unattributed_network?.length ||
      !Array.isArray(fault.leaks) || fault.leaks.length) return 'incomplete';
  const recoveryProof = fault.recovery.proof;
  if (!recoveryProof || !Array.isArray(recoveryProof.events) || !nonnegative(recoveryProof.origin) ||
      !nonnegative(recoveryProof.eligible_from_ms) || !nonnegative(recoveryProof.until) ||
      recoveryProof.eligible_from_ms < recoveryProof.origin || recoveryProof.until < recoveryProof.eligible_from_ms) {
    return 'incomplete';
  }
  const replay = recoveryAfter(recoveryProof.events, recoveryProof.origin, {
    eligibleFrom: recoveryProof.eligible_from_ms, until: recoveryProof.until, format,
  });
  if (replay.status !== 'recovered' || replay.round_trip_ms !== fault.recovery.round_trip_ms ||
      replay.completed_elapsed_ms !== fault.recovery.completed_elapsed_ms) return 'incomplete';
  if (spec.service) {
    const g = fault.generation;
    const before = fault.generation_before;
    if (!g || !before || before.service !== g.service || before.pid !== g.old_pid ||
        before.elapsed_ms !== g.before_elapsed_ms || !nonnegative(before.unix_ms) || g.service !== spec.service || !validPid(g.old_pid) || !validPid(g.new_pid) ||
        g.old_pid === g.new_pid || g.ready !== true || g.before_elapsed_ms > fault.elapsed_start_ms ||
        !nonnegative(g.before_elapsed_ms) || !nonnegative(g.after_elapsed_ms) ||
        g.after_elapsed_ms < fault.elapsed_start_ms || !nonnegative(g.observed_elapsed_ms) ||
        g.observed_elapsed_ms < g.after_elapsed_ms || g.observed_elapsed_ms > fault.recovery.completed_elapsed_ms ||
        !nonnegative(g.observed_unix_ms) || recoveryProof.eligible_from_ms < g.observed_unix_ms ||
        recoveryProof.events.some((row) => !nonnegative(row.elapsed_ms) || row.elapsed_ms < g.observed_elapsed_ms)) {
      return 'incomplete';
    }
  }
  if ((fault.name === 'reboot' || fault.name === 'crash-host') &&
      (!fault.boot_transition?.old_boot_id || !fault.boot_transition.new_boot_id ||
        fault.boot_transition.old_boot_id === fault.boot_transition.new_boot_id)) return 'incomplete';
  if (fault.name === 'kill-vmm' && (!Array.isArray(fault.unexpected_deaths) || !fault.injection.instance_id ||
      !fault.vmm_targets?.includes(fault.injection.victim) ||
      checks.get('selected VMM gone') !== fault.injection.victim)) return 'incomplete';
  return scenarioEvidence(fault, spec, checks, format) ? 'pass' : 'incomplete';
}

export function releaseGate(sli, faults, leaks, durationMs, release, provenance, proof = {}) {
  const failed = [];
  const insufficient = [];
  const { create = {}, exec = {}, survival = {} } = sli ?? {};
  const need = (name, condition) => { if (!condition) insufficient.push(name); };
  const target = (name, valid, passes) => {
    if (!valid) insufficient.push(name);
    else if (!passes) failed.push(name);
  };
  need('clean harness provenance', provenance === 'clean' && /^[0-9a-f]{40,64}$/.test(proof.revision ?? ''));
  need('current evidence archive', proof.format === evidenceFormat && proof.archived === true);
  need('deployed host helper digest', sha256(proof.helperSha256));
  need('verified hook fingerprints', proof.hooksVerified === true);
  need('completed run and cleanup', proof.completed === true && proof.runFailed === false);
  need('uninterrupted soak', proof.interrupted === false);
  if (proof.runFailed === true || proof.cloneStatus === 'fail') {
    failed.push('run, cleanup, telemetry or clone-init validation');
  }
  need('clone-init validation', proof.cloneStatus === 'pass');
  need('three simultaneous workload roles', nonnegative(proof.roleOverlapMs) && proof.roleOverlapMs > 0);
  need('accounted SLI observations', [
    [create, create.attempts - create.capacity], [exec, exec.attempts],
  ].every(([stats, denominator]) => count(stats.attempts) && count(stats.success) && count(stats.failed) &&
    count(denominator) && denominator > 0 && stats.success + stats.failed === denominator &&
    stats.success / denominator === stats.success_rate) &&
    count(create.capacity) && create.capacity / create.attempts === create.capacity_rate &&
    count(survival.unexpected_deaths) &&
    survival.unexpected_deaths * 1000 / survival.sandbox_hours === survival.deaths_per_1000_hours);
  target('create success', isRate(create.success_rate), create.success_rate >= 0.999);
  target('exec success', isRate(exec.success_rate), exec.success_rate >= 0.9995);
  target('capacity headroom', isRate(create.capacity_rate), create.capacity_rate <= 0.001);
  for (const [key, limit] of [['p50', 300], ['p99', 1000], ['p999', 2500]]) {
    const observed = create.latency_ms?.[key];
    target('create latency ' + key, nonnegative(observed), observed <= limit);
  }
  target('sandbox survival', nonnegative(survival.deaths_per_1000_hours), survival.deaths_per_1000_hours <= 1);
  need('100 sandbox-hours', nonnegative(survival.sandbox_hours) && survival.sandbox_hours >= 100);
  need('1000 successful creates', count(create.success) && count(create.latency_ms?.n) &&
    create.success >= 1000 && create.latency_ms.n === create.success);
  need('2000 execs', count(exec.attempts) && exec.attempts >= 2000);
  for (const [name, result] of [['upload', sli?.file_transfer?.upload], ['download', sli?.file_transfer?.download],
    ['delete', sli?.delete], ['pause', sli?.pause], ['resume', sli?.resume]]) {
    const absent = result?.already_absent ?? 0;
    const valid = count(result?.attempts) && count(result?.failed) && count(result?.success) &&
      count(absent) && result.failed + result.success === result.attempts && absent <= result.failed;
    if (valid && result.failed > absent) failed.push(name);
    if (!valid || result.success + absent === 0) insufficient.push(name);
  }
  need('24 hours of soak', nonnegative(durationMs) && durationMs >= 24 * 3_600_000);
  need('verified runtime build', proof.runtimeBuildVerified === true);
  need('qualified in-region runner', proof.runnerNetworkVerified === true);
  need('final resource checkpoint', Array.isArray(leaks) && proof.finalVerified === true);
  if (Array.isArray(leaks) && leaks.length) failed.push('final resource leaks');
  for (const name of Object.keys(scenarios)) {
    const runs = faults.filter((fault) => fault.name === name).map((fault) => scoreFault(fault, proof.format));
    // Releases without a compatible predecessor use the documented drain procedure.
    if (name === 'upgrade' && runs.length === 0 && proof.upgradeRequired === false) continue;
    if (runs.includes('fail')) failed.push(name);
    if (!runs.includes('pass') && !(
      ['sqlite-fsync', 'sqlite-read-only'].includes(name) && faults.some((fault) =>
        ['sqlite-fsync', 'sqlite-read-only'].includes(fault.name) && scoreFault(fault, proof.format) === 'pass'))) {
      insufficient.push(name);
    }
  }
  const mode = release === true ? 'release' : 'local';
  const status = proof.interrupted === true ? 'interrupted' : failed.length ? 'flagged'
    : insufficient.length || mode !== 'release' ? 'incomplete' : 'pass';
  return { status, failed, insufficient, mode };
}

function verifiedRoundTrip(event, events, { eligibleFrom = -Infinity, until = Infinity, format } = {}) {
  if (format !== evidenceFormat || event.outcome !== 'ok' || event.role !== recoveryProbeRole || event.phase === 'probe-cleanup') return false;
  const { id, attempt_id: attempt } = event;
  if (!id || !attempt) return false;
  const { started_ms: probeAt, time_ms: probeComplete } = event;
  if (!(probeAt >= eligibleFrom && probeComplete <= until)) return false;
  const support = events.filter((row) => row.id === id && row.attempt_id === attempt &&
    row.role === recoveryProbeRole);
  const creates = support.filter((row) => row.operation === 'create');
  const execs = support.filter((row) => row.operation === 'exec' && row.phase === 'fsync-marker');
  if (creates.length !== 1 || execs.length !== 1) return false;
  const [create] = creates;
  const [exec] = execs;
  return create.outcome === 'ok' && create.status === 201 && create.state === 'running' &&
    verifiedExec(exec, format) &&
    create.started_ms >= probeAt && create.started_ms <= create.time_ms && create.time_ms <= exec.started_ms &&
    exec.started_ms <= exec.time_ms && exec.time_ms <= probeComplete;
}

export function verifiedMarker(event) {
  return sha256(event.marker_expected_sha256) &&
    event.marker_expected_sha256 === event.marker_observed_sha256;
}

export function recoveryAfter(events, origin, { eligibleFrom = origin, until = Infinity, budgetObserved = true, format, includeProof = false } = {}) {
  const probes = events.filter((event) => event.operation === 'recovery-probe' &&
    event.started_ms >= eligibleFrom && event.time_ms <= until);
  const roundTrips = probes.filter((event) => event.phase !== 'probe-cleanup');
  const sandboxes = new Set();
  const attempts = new Set();
  let consecutive = 0;
  let recoveredAt;
  const streak = [];
  let attemptsAtRecovery;
  for (const event of roundTrips) {
    if (sandboxes.has(event.id) || attempts.has(event.attempt_id) ||
        !verifiedRoundTrip(event, events, { eligibleFrom, until, format })) {
      consecutive = 0;
      streak.length = 0;
      recoveredAt = undefined;
      continue;
    }
    sandboxes.add(event.id);
    attempts.add(event.attempt_id);
    streak.push(event);
    if (++consecutive === 3) {
      recoveredAt = event;
      if (includeProof) attemptsAtRecovery = streak.flatMap((trip) => events.filter((row) =>
        row.attempt_id === trip.attempt_id && row.id === trip.id &&
        ['create', 'exec', 'recovery-probe'].includes(row.operation) && row.phase !== 'probe-cleanup'));
    }
  }
  if (recoveredAt !== undefined) return { status: 'recovered', round_trip_ms: recoveredAt.time_ms - origin,
    ...(includeProof ? { proof: { origin, eligible_from_ms: eligibleFrom, until, events: attemptsAtRecovery } } : {}),
    ...(Number.isFinite(recoveredAt.elapsed_ms) ? {
      completed_elapsed_ms: recoveredAt.elapsed_ms + (recoveredAt.duration_ms ?? 0),
    } : {}),
  };
  if (budgetObserved && roundTrips.some((event) => event.outcome === 'failed')) {
    return { status: 'did-not-recover', round_trip_ms: null };
  }
  const reason = !probes.length ? 'no eligible probes'
    : probes.every((event) => event.outcome === 'capacity') ? 'capacity rejected every eligible probe'
    : 'fewer than three consecutive successful probes';
  return { status: 'unobserved', round_trip_ms: null, reason };
}

export function summarizeProbes(events, { eligibleFrom = -Infinity, until = Infinity, format } = {}) {
  const counters = new SliCounters();
  const creates = events.filter((event) => event.role === recoveryProbeRole && event.operation === 'create');
  for (const event of creates) counters.add(event);
  const { attempts, capacity, capacity_by_scope } = counters.summarize(0).create;
  return { create_attempts: attempts, capacity_rejections: capacity, capacity_by_scope,
    verified_round_trips: events.filter((event) => event.operation === 'recovery-probe' &&
      verifiedRoundTrip(event, events, { eligibleFrom, until, format })).length };
}

export function freshContinuity(events, format) {
  const evidence = summarizeProbes(events, { format });
  const failed = events.some((event) =>
    ((event.operation === 'create' || event.operation === 'exec') && event.outcome === 'failed') ||
    (event.operation === 'delete' && event.role === recoveryProbeRole && event.outcome === 'failed') ||
    (event.operation === 'recovery-probe' && event.outcome === 'failed'));
  return { ...evidence, ok: evidence.verified_round_trips > 0 && evidence.capacity_rejections === 0 && !failed };
}

export function checkCredits(before, after) {
  const a = before?.node_diagnostics?.launch_credits;
  const b = after?.node_diagnostics?.launch_credits;
  if (!a || !b) return { ok: false, reason: 'missing node credit diagnostics' };
  const bounded = b.available_mib >= 0 && b.available_mib <= b.capacity_mib;
  const restarted = before.boot_id !== after.boot_id ||
    before.services['paperplanes-node']?.pid !== after.services['paperplanes-node']?.pid;
  if (restarted) return { ok: bounded, restarted, current: b };
  const seconds = (after.diagnostic_monotonic_ms - before.diagnostic_monotonic_ms) / 1000;
  const refill = seconds * b.refill_mib_per_second;
  const spent = b.granted_mib - a.granted_mib;
  // Any grant order consistent with the observations lies between these bounds.
  const lower = Math.max(0, Math.min(b.capacity_mib, a.available_mib + refill) - spent);
  const upper = Math.min(b.capacity_mib, a.available_mib + refill - spent);
  const ok = bounded && seconds >= 0 && spent >= 0 &&
    b.available_mib >= lower - 4 && b.available_mib <= upper + 4;
  return { ok, current: b, lower_mib: lower, upper_mib: upper, granted_mib: spent };
}

export function leftovers(snapshot, ids, networks, { runId, known, minUnacknowledgedAgeMs = 0 }) {
  if (!snapshot?.sqlite?.active) return ['SQLite inventory unavailable'];
  return sandboxResources(snapshot, ids, networks, { runId, known, minUnacknowledgedAgeMs })
    .map(({ description }) => description);
}

export function missingInventories(snapshot) {
  const missing = [];
  const inventory = (value) => value && typeof value === 'object' && !Array.isArray(value);
  if (snapshot?.sqlite?.error || !inventory(snapshot?.sqlite?.active)) missing.push('SQLite inventory unavailable');
  if (Array.isArray(snapshot?.mounts) && snapshot.mounts.some((mount) => !mount?.instance_id && !Array.isArray(mount))) {
    missing.push('mount identity unavailable');
  }
  if (!Array.isArray(snapshot?.node_diagnostics?.instances)) missing.push('node diagnostics unavailable');
  if (snapshot?.inventory_valid === false || !inventory(snapshot?.jails) || !inventory(snapshot?.cgroups) ||
      !['mounts', 'host_veths', 'netns'].every((name) => Array.isArray(snapshot?.[name]))) {
    missing.push('host resource inventory unavailable');
  }
  return missing;
}

export function sandboxResources(snapshot, ids, networks, { runId, known, minUnacknowledgedAgeMs = 0 }) {
  const found = [];
  const add = (kind, identity, label, id) => found.push({ key: kind + ':' + identity, description: label + ' ' + id, id });
  for (const id of ids) {
    if (snapshot.sqlite.active[id]) add('sqlite', id, 'SQLite active', id);
    if (snapshot.node_diagnostics?.instances.some((entry) => entry.sandbox_id === id)) {
      add('slot', id, 'node slot and disk grant', id);
    }
    const network = networks[id];
    const instance = network?.instance_id ?? id;
    if (snapshot.jails[instance]) add('jail', instance, 'jailer directory', id);
    if (snapshot.cgroups[instance]) add('cgroup', instance, 'cgroup', id);
    if (snapshot.cgroups[instance]?.length) add('vmm', instance, 'VMM', id);
    if (snapshot.mounts.some((mount) => mount.instance_id === instance ||
      (Array.isArray(mount) && mount.slice(1).some((path) => path.split('/').includes(instance))))) {
      add('mount', instance, 'jailer mount', id);
    }
    if (network && snapshot.host_veths.includes(network.host_dev)) add('veth', network.host_dev, 'veth/slot', id);
    if (snapshot.netns.includes(network?.namespace ?? 'pp-' + instance.replaceAll('-', ''))) {
      add('netns', network?.namespace ?? instance, 'TAP/network namespace', id);
    }
  }
  for (const [id, row] of Object.entries(snapshot.sqlite.active)) {
    const oldEnough = minUnacknowledgedAgeMs === 0 || snapshot.unix_ms - row.created_at_ms >= minUnacknowledgedAgeMs;
    if (row.labels?.['bench.reliability.run'] === runId && !known.has(id) && oldEnough) {
      add('sqlite', id, row.ready ? 'unacknowledged create' : 'pending reservation', id);
    }
  }
  return found;
}

export function untrackedResources(before, after) {
  if (!before?.node_diagnostics || !after?.node_diagnostics) return ['node diagnostics unavailable'];
  const earlier = new Set(untrackedFindings(before).map(({ key }) => key));
  return untrackedFindings(after).filter(({ key }) => earlier.has(key)).map(({ description }) => description);
}

export function untrackedFindings(snapshot) {
  const tracked = new Set(snapshot.node_diagnostics.instances.map(({ instance_id }) => instance_id));
  const mounts = new Set(snapshot.mounts.map((mount) => mount.instance_id).filter(Boolean));
  return [['cgroups', 'cgroup', Object.keys(snapshot.cgroups)], ['jails', 'jail', Object.keys(snapshot.jails)],
    ['mounts', 'mount', [...mounts]]].flatMap(([inventory, kind, identities]) =>
    identities.filter((id) => !tracked.has(id))
      .map((id) => ({ key: kind + ':' + id, description: 'untracked ' + inventory + ' ' + id })));
}

export function unattributedNetwork(snapshot) {
  const ownership = snapshot.node_diagnostics?.network_ownership;
  const active = ownership?.active ?? snapshot.node_diagnostics?.instances?.map(({ instance_id }) =>
    snapshot.jails?.[instance_id]?.network).filter(Boolean) ?? [];
  const owners = [...active, ...(ownership?.prepared ?? [])];
  const names = new Set(owners.map(({ namespace }) => namespace));
  const interfaces = new Set(owners.map(({ host_dev }) => host_dev));
  return [
    ...snapshot.netns.filter((name) => !names.has(name)).map((name) => ({ kind: 'netns', name })),
    ...snapshot.host_veths.filter((name) => !interfaces.has(name)).map((name) => ({ kind: 'veth', name })),
  ];
}
