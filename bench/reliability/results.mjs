import { hostInterruptionFor } from './interruptions.mjs';

export const recoveryProbeRole = 'recovery-probe';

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
  upgrade: { max_ms: 180_000, hook: true },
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

export function finishSandboxDelete(vm, status, requested) {
  vm.end ??= status === 404 ? vm.lastLiveAt ?? vm.born : requested;
}

export function replacementGeneration(samples, service, oldPid) {
  if (!Number.isInteger(oldPid) || oldPid <= 0) return;
  const current = samples.reduce((latest, sample) =>
    !latest || sample.requested > latest.requested ? sample : latest, undefined);
  const replacement = current?.services[service];
  if (replacement?.ready === true && Number.isInteger(replacement.pid) &&
      replacement.pid > 0 && replacement.pid !== oldPid) return current;
}

export function faultSandboxes(live, faultName) {
  return [...live.values()].filter((vm) => vm.role !== recoveryProbeRole && vm.durable && !retiringSandbox(vm) &&
    (faultName !== 'crash-host' || (vm.role !== 'ci' && vm.instance)) &&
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
const measuredOperations = new Set(['create', 'exec', 'upload', 'download', 'delete', 'survival']);

export function latency(samples) {
  const times = [...samples].sort((a, b) => a - b);
  const percentile = (p) => times[Math.ceil(p * times.length) - 1] ?? null;
  return { n: times.length, p50: percentile(0.5), p95: percentile(0.95),
    p99: percentile(0.99), p999: percentile(0.999) };
}

function outcomes(attempts, success) {
  return { attempts, success, failed: attempts - success, success_rate: rate(success, attempts) };
}

export function offlineSli(events, sentinels) {
  const attempts = events.filter((event) => sentinels.has(event.id) &&
    ['exec', 'upload', 'download'].includes(event.operation));
  const passing = new Set(attempts.filter((e) => e.phase === 'heartbeat' && e.outcome === 'ok').map((e) => e.id));
  return { ...outcomes(attempts.length, attempts.filter((e) => ['ok', 'timeout'].includes(e.outcome)).length),
    sentinels: sentinels.size, verified_sentinels: passing.size };
}

export function storageAdmissions(scenario, attempts, apiOffline = false) {
  // A full state volume can still reuse allocated SQLite/WAL pages.
  const committed = attempts.filter((event) => event.outcome === 'ok').length;
  const sqliteFault = scenario === 'sqlite-fsync' || scenario === 'sqlite-read-only';
  const rejected = attempts.filter((event) => {
    const gated = event.status === 503 && event.error?.code === 'storage_unavailable';
    if (sqliteFault) return gated || (apiOffline && !event.status && event.outcome === 'failed');
    return gated || event.status === 500 ||
      (['full-sandboxes', 'near-full-sandboxes'].includes(scenario) && event.outcome === 'capacity');
  }).length;
  const sandboxFault = scenario === 'near-full-sandboxes' || scenario === 'full-sandboxes';
  const diskRejected = attempts.some((event) => event.outcome === 'capacity' &&
    event.error?.details?.scope === 'host' && event.error.details.resource === 'disk');
  const ok = sandboxFault
    ? diskRejected && attempts.every((event) => event.outcome === 'capacity')
    : sqliteFault
    ? attempts.length > 0 && rejected === attempts.length
    : scenario === 'full-state'
    ? attempts.length > 0 && committed + rejected === attempts.length
    : rejected > 0;
  return { ok, attempts: attempts.length, committed, rejected };
}

export function attemptFault(event, windows) {
  const end = event.elapsed_ms + (event.operation === 'survival' ? 0 : event.duration_ms ?? 0);
  return windows.find((fault) =>
    end >= fault.elapsed_start_ms &&
    event.elapsed_ms < (fault.sli_end_elapsed_ms ?? fault.elapsed_end_ms ?? Infinity))?.index;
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

  add(event) {
    if (['upload', 'download', 'delete'].includes(event.operation)) {
      const counts = this.calls.get(event.operation) ?? { attempts: 0, success: 0, already_absent: 0 };
      counts.attempts++;
      if (event.outcome === 'ok') counts.success++;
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
        if (event.outcome === 'ok' || event.outcome === 'timeout') {
          this.execGood++;
          if (Number.isFinite(event.duration_ms)) this.execLatencies.push(event.duration_ms);
        }
        if (event.outcome === 'timeout') this.timeouts++;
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

  add(event, durationMs, interruptions) {
    const telemetry = event.operation === 'host-sample' && event.outcome === 'failed';
    if (!telemetry && (!measuredOperations.has(event.operation) ||
        event.elapsed_ms < 0 || event.elapsed_ms >= durationMs)) return;
    const interruption = hostInterruptionFor(event, interruptions);
    if (interruption) {
      const counts = this.interruptions.get(interruption) ?? {};
      counts[event.operation] = (counts[event.operation] ?? 0) + 1;
      this.interruptions.set(interruption, counts);
    } else if (telemetry) {
      this.telemetryErrors++;
      if (event.fault === undefined) this.steadyTelemetryFailure = true;
    } else if (event.role !== recoveryProbeRole) {
      this.all.add(event);
      if (event.fault === undefined) this.steady.add(event);
    }
  }
}

export function releaseGate(sli, faults, leaks, durationMs, release, provenance) {
  const failed = [];
  const insufficient = [];
  if (provenance !== undefined && provenance !== 'clean') insufficient.push('clean harness provenance');
  const { create, exec, survival } = sli;
  for (const [name, value, target] of [
    ['create success', create.success_rate, 0.999], ['exec success', exec.success_rate, 0.9995],
    ['capacity headroom', create.capacity_rate === null ? null : 1 - create.capacity_rate, 0.999],
  ]) {
    if (value === null) insufficient.push(name);
    else if (value < target) failed.push(name);
  }
  for (const [key, target] of [['p50', 300], ['p99', 1000], ['p999', 2500]]) {
    if (create.latency_ms[key] === null) insufficient.push('create latency ' + key);
    else if (create.latency_ms[key] > target) failed.push('create latency ' + key);
  }
  if (survival.deaths_per_1000_hours > 1) failed.push('sandbox survival');
  if (survival.sandbox_hours < 100) insufficient.push('100 sandbox-hours');
  if (create.latency_ms.n < 1000) insufficient.push('1000 successful creates');
  if (exec.attempts < 2000) insufficient.push('2000 execs');
  for (const [name, result] of [['upload', sli.file_transfer.upload], ['download', sli.file_transfer.download], ['delete', sli.delete]]) {
    if (!result.attempts) insufficient.push(name);
    else if (result.failed > (result.already_absent ?? 0)) failed.push(name);
  }
  if (durationMs < 24 * 3_600_000) insufficient.push('24 hours of soak');
  if (!leaks) insufficient.push('final resource checkpoint');
  else if (leaks.length) failed.push('final resource leaks');
  for (const name of Object.keys(scenarios)) {
    const runs = faults.filter((fault) => fault.name === name);
    if (runs.some((fault) => fault.status === 'fail')) failed.push(name);
    if (!runs.some((fault) => fault.status === 'pass') &&
        !(name === 'sqlite-fsync' && faults.some((f) => f.name === 'sqlite-read-only' && f.status === 'pass')) &&
        !(name === 'sqlite-read-only' && faults.some((f) => f.name === 'sqlite-fsync' && f.status === 'pass'))) {
      insufficient.push(name);
    }
  }
  return { status: failed.length ? 'flagged' : insufficient.length || !release ? 'incomplete' : 'pass',
    failed, insufficient, mode: release ? 'release' : 'local' };
}

function verifiedRoundTrip(event, events, { eligibleFrom = -Infinity, until = Infinity } = {}) {
  if (event.outcome !== 'ok' || event.role !== recoveryProbeRole || event.phase === 'probe-cleanup') return false;
  const { id, attempt_id: attempt } = event;
  if (!id || !attempt) return false;
  const { started_ms: probeAt, time_ms: probeComplete } = event;
  if (!(probeAt >= eligibleFrom && probeComplete <= until)) return false;
  const supports = (row) => row.id === id && row.attempt_id === attempt &&
    row.role === recoveryProbeRole && row.outcome === 'ok';
  return events.some((exec) => exec.operation === 'exec' && exec.phase === 'fsync-marker' && supports(exec) &&
    (event.evidence_format !== 2 && exec.evidence_format !== 2 || verifiedMarker(exec)) &&
    exec.started_ms <= exec.time_ms && exec.time_ms <= probeComplete &&
    events.some((create) => create.operation === 'create' && supports(create) && create.started_ms >= probeAt &&
      create.started_ms <= create.time_ms && create.time_ms <= exec.started_ms));
}

export function verifiedMarker(event) {
  return typeof event.marker_expected_sha256 === 'string' && /^[0-9a-f]{64}$/.test(event.marker_expected_sha256) &&
    event.marker_expected_sha256 === event.marker_observed_sha256;
}

export function recoveryAfter(events, origin, { eligibleFrom = origin, until = Infinity, budgetObserved = true } = {}) {
  const probes = events.filter((event) => event.operation === 'recovery-probe' &&
    event.started_ms >= eligibleFrom && event.time_ms <= until);
  const roundTrips = probes.filter((event) => event.phase !== 'probe-cleanup');
  const sandboxes = new Set();
  const attempts = new Set();
  let consecutive = 0;
  let recoveredAt;
  for (const event of roundTrips) {
    if (sandboxes.has(event.id) || attempts.has(event.attempt_id) ||
        !verifiedRoundTrip(event, events, { eligibleFrom, until })) {
      consecutive = 0;
      recoveredAt = undefined;
      continue;
    }
    sandboxes.add(event.id);
    attempts.add(event.attempt_id);
    if (++consecutive === 3) recoveredAt = event;
  }
  if (recoveredAt !== undefined) return { status: 'recovered', round_trip_ms: recoveredAt.time_ms - origin,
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

export function summarizeProbes(events, { eligibleFrom = -Infinity, until = Infinity } = {}) {
  const counters = new SliCounters();
  const creates = events.filter((event) => event.role === recoveryProbeRole && event.operation === 'create');
  for (const event of creates) counters.add(event);
  const { attempts, capacity, capacity_by_scope } = counters.summarize(0).create;
  return { create_attempts: attempts, capacity_rejections: capacity, capacity_by_scope,
    verified_round_trips: events.filter((event) => event.operation === 'recovery-probe' &&
      verifiedRoundTrip(event, events, { eligibleFrom, until })).length };
}

export function freshContinuity(events) {
  const evidence = summarizeProbes(events);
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
  if (!Array.isArray(snapshot?.node_diagnostics?.instances)) missing.push('node diagnostics unavailable');
  if (!inventory(snapshot?.jails) || !inventory(snapshot?.cgroups) ||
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
    if (snapshot.mounts.some((mount) => mount.slice(1).some((path) => path.includes(instance)))) {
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
  return [['cgroups', 'cgroup'], ['jails', 'jail']].flatMap(([inventory, kind]) =>
    Object.keys(snapshot[inventory]).filter((id) => !tracked.has(id))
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
