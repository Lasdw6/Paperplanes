import { deepEqual, equal, throws } from 'node:assert/strict';
import { test } from 'node:test';
import { assess, planCounts, quantiles, ratioCounts, runningCgroups, summarizeHost } from './results.mjs';

const id = '00000000-0000-4000-8000-000000000001';
const baseline = { create: { p50: 100, p95: 100 } };
const meta = { profile: { resources: { memory_mb: 2048 } }, service_fd_limits: {} };

test('identifies the running warm cohort by host ID and excludes parked or unknown VMs', () => {
  deepEqual(runningCgroups({ vms: {
    [id]: { state: 'Running' },
    parked: { state: 'Paused' },
    starting: { state: null },
  } }), [id]);
});

function syntheticRun({ memoryStall = 0, ioStall = 0, oom = 0 } = {}) {
  const snapshots = [0, 1, 2, 3].map((n) => ({
    seq: n, monotonic_ms: 2000 * n, diskstats: Array(11).fill(0),
    psi_us: { memory: { full: n * memoryStall }, io: { full: n * ioStall }, cpu: { some: 0 } },
    cpu_ticks: [0, 0, 0, 200 * n, 0, 0, 0, 0],
    vmstat: { oom_kill: n === 3 ? oom : 0 },
    parent_cgroup: { mem_events: { oom_kill: 0 }, mem_current: n ? 100 * 1024 * 1024 : 0 },
    memory_kib: { MemAvailable: 1024 * (16384 - n * 50), MemTotal: 1024 * 16384 },
    vms: n ? { [id]: { rss_kib: { VmRSS: 100 * 1024, RssAnon: 20 * 1024 } } } : {},
    network: {}, service_fds: {}, disk_available_bytes: 1,
  }));
  const windows = { create: [0, 1], hold: [1, 3] };
  const host = summarizeHost(snapshots, windows, [id], meta, {});
  return { vms: [{ metrics: { create: [100] } }], metrics: { create: { n: 10 } }, windows, host };
}

test('uses nearest ranks and needs both strict regression thresholds', () => {
  deepEqual(quantiles([100, 2, 1, 3]), { n: 4, p50: 2, p95: 100, max: 100 });
  const step = syntheticRun();
  Object.assign(step.metrics.create, { p50: 111, p95: 120 });
  deepEqual(assess(step, baseline, ['create']), []);
  Object.assign(step.metrics.create, { p50: 110, p95: 121 });
  deepEqual(assess(step, baseline, ['create']), []);
  Object.assign(step.metrics.create, { p50: 111, p95: 121 });
  deepEqual(assess(step, baseline, ['create']), ['create p50/p95 regression']);
});

test('tests the actual admission boundary even beyond the vCPU ratio targets', () => {
  deepEqual(ratioCounts(32, 2), [16, 32, 64]);
  deepEqual(planCounts(32, 2, 16), [2, 4, 8, 16, 17]);
  deepEqual(planCounts(4, 2, 12), [2, 4, 8, 10, 13]);
  deepEqual(planCounts(32, 2, 128, '96,64,96'), [64, 96]);
});

test('counts sustained full PSI and OOM even when latency passes', () => {
  const step = syntheticRun({ memoryStall: 21_000, ioStall: 101_000, oom: 1 });
  Object.assign(step.metrics.create, { p50: 100, p95: 100 });
  deepEqual(assess(step, baseline, ['create']), ['host OOM kill', 'host memory PSI full', 'host I/O PSI full']);
  equal(step.host.memory_footprint.per_vm_rss_mib.p50, 100);
  equal(step.host.memory_footprint.nominal_guest_mib, 2048);
});

test('fails admission and distinguishes missing telemetry', () => {
  const step = syntheticRun();
  step.vms.push({ metrics: {}, failure: { stage: 'create', status: 429, message: 'sandbox capacity reached',
    details: { scope: 'profile', limit: 16 } } });
  deepEqual(assess(step, baseline, ['create']), ['create failure (HTTP 429)']);
  deepEqual(step.evidence, ['admission scope profile (limit 16)']);
  step.host.phases.hold.max_gap_ms = 9000;
  throws(() => assess(step, baseline, ['create']), /telemetry gap/);
});
