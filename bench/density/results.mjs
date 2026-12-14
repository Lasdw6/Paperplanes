// Linux counters are cumulative. Calculate rates within each recorded phase.
export function quantiles(values) {
  if (!values.length) return null;
  const sorted = [...values].sort((a, b) => a - b);
  const at = (p) => sorted[Math.ceil(sorted.length * p) - 1];
  return { n: sorted.length, p50: at(0.5), p95: at(0.95), max: sorted.at(-1) };
}

export const ratioCounts = (cpus, vcpu) => [1, 2, 4, 8].map((ratio) => Math.floor(cpus / vcpu * ratio));

export function planCounts(cpus, vcpu, admission, override) {
  if (!Number.isSafeInteger(admission) || admission < 1) {
    throw new Error('Cannot determine the installed server and profile admission limits');
  }
  const ratios = ratioCounts(cpus, vcpu);
  const ceiling = admission + 1;
  const sequence = override ? override.split(',').map(Number)
    : [2, 4, 8, 16, 32, 48, 64, 96, ...ratios, Math.ceil(ratios[2] * 1.25),
      Math.ceil(ratios[3] * 1.25), ceiling]
      .filter((n) => n >= 2 && n <= ceiling);
  if (sequence.some((n) => !Number.isSafeInteger(n) || n < 2)) {
    throw new Error('Step counts must be integers of at least 2');
  }
  return [...new Set(sequence)].sort((a, b) => a - b);
}

const max = (values) => Math.max(0, ...values);
const delta = (a, b, i) => b[i] - a[i];
const sum = (values) => values.reduce((total, n) => total + n, 0);
const oomCount = (s) => s.parent_cgroup.mem_events?.oom_kill ?? 0;
const MIB = 1024 * 1024;
const memoryCutoff = 1;
const memoryHoldCutoff = 0.5;
const memoryWindowCutoff = 5;
const ioCutoff = 5;
const swapInCutoff = 1024;

function summarizePhase(samples, capacity, meta) {
  const a = samples[0];
  const b = samples.at(-1);
  const intervals = samples.slice(1).map((end, i) => {
    const start = samples[i];
    const ms = end.monotonic_ms - start.monotonic_ms;
    const ticks = sum(end.cpu_ticks.map((tick, j) => tick - start.cpu_ticks[j]));
    const stall = (resource, kind) =>
      100 * (end.psi_us[resource][kind] - start.psi_us[resource][kind]) / (ms * 1000);
    const bytes = 512 * (delta(start.diskstats, end.diskstats, 2) + delta(start.diskstats, end.diskstats, 6));
    const ops = delta(start.diskstats, end.diskstats, 0) + delta(start.diskstats, end.diskstats, 4);
    const uplinkStart = start.network[capacity.uplink];
    const uplinkEnd = end.network[capacity.uplink];
    return {
      ms, mem: stall('memory', 'full'), io: stall('io', 'full'),
      cpu_psi: stall('cpu', 'some'),
      swap_in_pages_s: ((end.vmstat.pswpin ?? 0) - (start.vmstat.pswpin ?? 0)) * 1000 / ms,
      cpu_work: ticks > 0 ? 100 * sum(end.cpu_ticks.slice(0, 3).map((tick, j) => tick - start.cpu_ticks[j])) / ticks : 0,
      cpu_steal: ticks > 0 ? 100 * delta(start.cpu_ticks, end.cpu_ticks, 7) / ticks : 0,
      disk_mib_s: bytes / MIB * 1000 / ms,
      disk_iops: ops * 1000 / ms,
      uplink_mbit_s: uplinkStart && uplinkEnd
        ? Math.max(delta(uplinkStart, uplinkEnd, 0), delta(uplinkStart, uplinkEnd, 8)) * 8 / (ms * 1000)
        : null,
    };
  });
  const consecutive = (key, limit) => intervals.some((t, i) => i > 0
    && t[key] > limit && intervals[i - 1][key] > limit);
  return {
    samples: samples.length, max_gap_ms: max(intervals.map((t) => t.ms)),
    memory_full_pct: quantiles(intervals.map((t) => t.mem)),
    memory_full_hold_pct: 100 * (b.psi_us.memory.full - a.psi_us.memory.full)
      / ((b.monotonic_ms - a.monotonic_ms) * 1000),
    io_full_pct: quantiles(intervals.map((t) => t.io)),
    cpu_some_pct: quantiles(intervals.map((t) => t.cpu_psi)),
    cpu_work_pct: quantiles(intervals.map((t) => t.cpu_work)),
    cpu_steal_pct: quantiles(intervals.map((t) => t.cpu_steal)),
    disk_mib_s: quantiles(intervals.map((t) => t.disk_mib_s)),
    disk_iops: quantiles(intervals.map((t) => t.disk_iops)),
    uplink_mbit_s: quantiles(intervals.map((t) => t.uplink_mbit_s).filter((v) => v !== null)),
    near_fd_limit: samples.some((t) => Object.entries(t.service_fds).some(([service, count]) =>
      count >= 0.90 * Number(meta.service_fd_limits[service]))),
    capacity_reference: capacity,
    host_oom_kills: b.vmstat.oom_kill - a.vmstat.oom_kill,
    vm_cgroup_oom_kills: oomCount(b) - oomCount(a),
    min_mem_available_mib: Math.min(...samples.map((t) => t.memory_kib.MemAvailable)) / 1024,
    min_disk_available_mib: Math.min(...samples.map((t) => t.disk_available_bytes)) / MIB,
    sustained_memory_full: consecutive('mem', memoryCutoff),
    sustained_io_full: consecutive('io', ioCutoff),
    sustained_swap_in: consecutive('swap_in_pages_s', swapInCutoff),
  };
}

export function runningCgroups(sample) {
  return Object.keys(sample.vms).filter((id) => sample.vms[id].state === 'Running');
}

export function cycleSamples(metrics, phases) {
  const series = phases.map((phase) => metrics[phase] ?? []);
  return phases.length ? Array.from({ length: Math.min(...series.map((items) => items.length)) },
    (_, i) => sum(series.map((items) => items[i]))) : [];
}

export async function confirmedOutcome(count, attempts, measure, confirmPass = false) {
  const outcomes = () => attempts.filter((step) => step.count === count)
    .map((step) => step.reasons.length === 0);
  let seen = outcomes();
  while (true) {
    if (seen.filter(Boolean).length >= 2) return true;
    if (seen.filter((passed) => !passed).length >= 2) return false;
    if (!confirmPass && seen.length === 1 && seen[0]) return true;
    await measure(count);
    seen = outcomes();
  }
}

export function summarizeHost(samples, windows, ids, meta, capacity) {
  const phases = {};
  for (const [phase, [from, to]] of Object.entries(windows)) {
    phases[phase] = summarizePhase(samples.filter(({ seq }) => seq >= from && seq <= to), capacity, meta);
  }
  const empty = samples[0];
  const lastCreate = samples.find(({ seq }) => seq === windows.create[1]);
  const held = windows.hold
    ? samples.filter(({ seq }) => seq >= windows.hold[0] && seq <= windows.hold[1]) : [];
  const live = held.filter((t) => ids.every((id) => t.vms[id]));
  const last = live.at(-1);
  const rssPerVm = last ? ids.map((id) => last.vms[id].rss_kib.VmRSS / 1024) : [];
  const charged = last ? last.parent_cgroup.mem_current - empty.parent_cgroup.mem_current : null;
  return {
    phases,
    vms_seen_at_create: ids.filter((id) => lastCreate.vms[id]).length,
    live_hold_samples: live.length,
    host_memory_mib: empty.memory_kib.MemTotal / 1024,
    memory_footprint: last ? {
      per_vm_rss_mib: quantiles(rssPerVm),
      total_rss_mib: sum(rssPerVm),
      total_anon_rss_mib: sum(ids.map((id) => last.vms[id].rss_kib.RssAnon / 1024)),
      cgroup_increment_mib: charged / MIB,
      host_mem_available_drop_mib: (empty.memory_kib.MemAvailable - last.memory_kib.MemAvailable) / 1024,
      nominal_guest_mib: ids.length * meta.profile.resources.memory_mb,
    } : null,
  };
}

export const latencySamples = 20;

function assessLatency(reasons, step, baseline, expected, gateSizing) {
  for (const metric of expected) {
    const current = step.metrics[metric];
    if (!current?.n) throw new Error('Missing required benchmark metric: ' + metric);
    if (!baseline) continue;
    const single = baseline[metric];
    if (!(current.n >= latencySamples && single?.n >= latencySamples)) {
      throw new Error(`${metric} requires at least ${latencySamples} observations in both the baseline and cohort`);
    }
    if (metric === 'cycle') {
      if (current.p50 * 100 > single.p50 * 115) reasons.add('workload cycle p50 regression');
      continue;
    }
    const spread = metric === 'fixture' ? Math.max(1, single.p95 - single.p50) : 0;
    const medianFloor = metric === 'create' ? 25 : metric === 'exec' ? 5 : spread;
    const tailFloor = metric === 'create' || metric === 'exec' ? 20 : spread;
    const regression = current.p50 > single.p50 + Math.max(single.p50 * 0.10, medianFloor) &&
      current.p95 > single.p95 + Math.max(single.p95 * 0.20, tailFloor);
    if (metric === 'create') {
      step.create_concurrency = { ...current, regression };
      if (gateSizing) continue;
    }
    if (regression) {
      reasons.add(metric + ' p50/p95 regression');
    }
  }
}

export function assess(step, baseline, expected, { gateSizing = false } = {}) {
  if (step.rounds) {
    const reasons = new Set(step.rounds.flatMap((round) => assess(round, null, expected)));
    step.evidence = [...new Set(step.rounds.flatMap((round) => round.evidence))];
    step.transport_interrupted = step.rounds.some((round) => round.transport_interrupted);
    step.grades = { held: step.rounds.every((round) => round.grades.held), healthy: reasons.size === 0 };
    if (baseline && step.grades.healthy) assessLatency(reasons, step, baseline, expected, gateSizing);
    return [...reasons];
  }
  const reasons = new Set();
  const evidence = new Set();
  const failures = step.vms.map((vm) => vm.failure).filter(Boolean);
  const rotated = Boolean(step.transport?.goaway?.length);
  if (rotated) {
    reasons.add('HTTP/2 proxy connection rotation');
    evidence.add('HTTP/2 transport GOAWAY');
  }
  step.transport_interrupted = rotated || failures.some(failure => failure.transport);
  step.evidence = [];
  for (const failure of failures) {
    if (failure.transport) {
      reasons.add(failure.stage + ' transport failure');
      evidence.add('runtime API transport interruption');
      continue;
    }
    reasons.add(failure.stage + ' failure' + (failure.status ? ' (HTTP ' + failure.status + ')' : ''));
    if (failure.details?.scope) {
      evidence.add('admission scope ' + failure.details.scope + ' (limit ' + failure.details.limit + ')');
    }
    if (/guest busy/i.test(failure.message)) evidence.add('runtime guest worker slots');
    if (/sandbox.*(pool|namespace)|network.*pool/i.test(failure.message)) evidence.add('runtime TAP/netns pool');
    if (/OOM kill counter increased|OOM [1-9]/i.test(failure.message)) evidence.add('guest memory OOM');
    if (/too many open files|file descriptor/i.test(failure.message)) evidence.add('file descriptor headroom');
  }
  for (const phase of Object.values(step.host.phases)) {
    if (phase.samples < 2 || phase.max_gap_ms > 8000) throw new Error('Host telemetry gap invalidates trial');
    if (phase.host_oom_kills > 0 || phase.vm_cgroup_oom_kills > 0) {
      reasons.add('host OOM kill');
      evidence.add('host or VM cgroup memory OOM');
    }
    if (phase.sustained_swap_in) {
      reasons.add('sustained swap-in');
      evidence.add('host swap-in pressure');
    }
    if (phase.sustained_memory_full) {
      evidence.add('host memory pressure');
    }
    const reference = phase.capacity_reference;
    const near = (observed, limit) => limit && observed?.p95 >= 0.90 * limit;
    if (phase.sustained_io_full) {
      evidence.add('host I/O pressure; compare device bandwidth and IOPS with configured caps');
    }
    if (near(phase.disk_mib_s, reference.disk_mib_s)) evidence.add('device bandwidth near provisioned rate');
    if (near(phase.disk_iops, reference.disk_iops)) evidence.add('device IOPS near provisioned rate');
    if (near(phase.uplink_mbit_s, reference.uplink_mbit_s)) evidence.add('uplink near provisioned rate');
    if (phase.near_fd_limit) evidence.add('runtime process near file descriptor limit');
    if (phase.cpu_some_pct?.p95 > 10 && phase.cpu_work_pct?.p95 > 90) {
      evidence.add('CPU saturation (host busy >90% and runnable-task PSI >10% at p95)');
    }
  }
  const successfulCreates = step.vms.filter((vm) => vm.metrics.create).length;
  if (!step.transport_interrupted && step.host.vms_seen_at_create !== successfulCreates) {
    throw new Error('The sampler did not observe every successfully created VM on this host');
  }
  const hold = step.host.phases.hold;
  const held = hold ? successfulCreates === step.count && step.host.live_hold_samples === hold.samples : null;
  if (hold) {
    if (!held) reasons.add('VM disappeared during hold');
    // Older summaries have interval percentiles but lack the hold's counter endpoints.
    const fullMemoryPressure = hold.memory_full_hold_pct === undefined
      ? step.reasons?.includes('full memory pressure during hold')
      : hold.memory_full_hold_pct > memoryHoldCutoff || hold.memory_full_pct.max > memoryWindowCutoff;
    if (fullMemoryPressure) reasons.add('full memory pressure during hold');
    if (hold.sustained_io_full) reasons.add('sustained full I/O pressure during hold');
  }
  step.grades = { held, healthy: reasons.size === 0 };
  if (failures.length === 0 && !step.transport_interrupted) {
    assessLatency(reasons, step, baseline, expected, gateSizing);
  }
  step.evidence = [...evidence];
  return [...reasons];
}
