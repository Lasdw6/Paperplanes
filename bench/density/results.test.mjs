import { deepEqual, equal, throws } from 'node:assert/strict';
import { test } from 'node:test';
import { assess, confirmedOutcome, cycleSamples, planCounts, quantiles, ratioCounts, runningCgroups, summarizeHost } from './results.mjs';

const id = '00000000-0000-4000-8000-000000000001';
const baseline = { create: { n: 20, p50: 100, p95: 100 } };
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
  return { count: 1, vms: [{ metrics: { create: [100] } }], metrics: { create: { n: 20 } }, windows, host };
}

test('uses nearest ranks and needs both relative and absolute latency floors', () => {
  deepEqual(quantiles([100, 2, 1, 3]), { n: 4, p50: 2, p95: 100, max: 100 });
  const step = syntheticRun();
  Object.assign(step.metrics.create, { p50: 126, p95: 120 });
  deepEqual(assess(step, baseline, ['create']), []);
  Object.assign(step.metrics.create, { p50: 125, p95: 127 });
  deepEqual(assess(step, baseline, ['create']), []);
  Object.assign(step.metrics.create, { p50: 126, p95: 127 });
  deepEqual(assess(step, baseline, ['create']), ['create p50/p95 regression']);
  deepEqual(step.grades, { held: true, healthy: true });
  step.metrics.exec = { n: 20, p50: 6, p95: 9 };
  const execBaseline = { exec: { n: 20, p50: 4, p95: 5 } };
  deepEqual(assess(step, execBaseline, ['exec']), []);
  Object.assign(step.metrics.exec, { p50: 9.1, p95: 25.1 });
  deepEqual(assess(step, execBaseline, ['exec']), ['exec p50/p95 regression']);
});

test('does not use a four-guest tail as a percentile comparison', () => {
  const step = syntheticRun();
  const single = { fixture: quantiles([...Array(10).fill(120), ...Array(10).fill(180)]) };
  step.metrics.fixture = quantiles([150, 160, 170, 420]);
  throws(() => assess(step, single, ['fixture']), /fixture requires at least 20 observations/);

  step.metrics.fixture = quantiles([...Array(19).fill(120), 420]);
  deepEqual(assess(step, single, ['fixture']), []);
  throws(() => assess(step, { fixture: quantiles([120, 180]) }, ['fixture']),
    /fixture requires at least 20 observations/);
});

test('fixture uses baseline spread as a floor and still detects sustained regression', () => {
  const step = syntheticRun();
  const single = { fixture: quantiles([...Array(10).fill(120), ...Array(10).fill(180)]) };
  step.metrics.fixture = quantiles([...Array(10).fill(150), ...Array(10).fill(220)]);
  deepEqual(assess(step, single, ['fixture']), []);

  step.metrics.fixture = quantiles([...Array(10).fill(181), ...Array(10).fill(272)]);
  deepEqual(assess(step, single, ['fixture']), ['fixture p50/p95 regression']);
});

test('compares completed workload cycles at a strict 15 percent median threshold', () => {
  deepEqual(cycleSamples({ install: [4, 6, 8], typecheck: [10, 14] }, ['install', 'typecheck']), [14, 20]);
  const step = syntheticRun();
  step.metrics.cycle = { n: 20, p50: 115 };
  deepEqual(assess(step, { cycle: { n: 20, p50: 100 } }, ['cycle']), []);
  step.metrics.cycle.p50 = 116;
  deepEqual(assess(step, { cycle: { n: 20, p50: 100 } }, ['cycle']), ['workload cycle p50 regression']);
});

test('grades every round before comparing the combined cohort latency', () => {
  const rounds = [syntheticRun(), syntheticRun({ memoryStall: 1 })];
  const metrics = { create: quantiles(Array(20).fill(100)) };
  const step = { ...rounds[0], rounds, metrics };
  deepEqual(assess(step, baseline, ['create']), ['full memory pressure during hold']);
  deepEqual(step.grades, { held: true, healthy: false });
});

test('continues after a single noisy failure and confirms both sides of a knee', async () => {
  const attempts = [];
  const observations = { 4: [false, true, true], 8: [false, false] };
  const measure = async (count) => attempts.push({ count, reasons: observations[count].shift() ? [] : ['latency'] });
  equal(await confirmedOutcome(4, attempts, measure), true);
  equal(await confirmedOutcome(4, attempts, measure, true), true);
  equal(await confirmedOutcome(8, attempts, measure), false);
  deepEqual(attempts.map((step) => step.count), [4, 4, 4, 8, 8]);
});

test('tests the actual admission boundary even beyond the vCPU ratio targets', () => {
  deepEqual(ratioCounts(32, 2), [16, 32, 64, 128]);
  deepEqual(planCounts(32, 2, 16), [2, 4, 8, 16, 17]);
  deepEqual(planCounts(4, 2, 12), [2, 4, 8, 10, 13]);
  deepEqual(planCounts(32, 2, 128, '96,64,96'), [64, 96]);
});

test('uses sustained full PSI as evidence and fails on OOM', () => {
  const step = syntheticRun({ memoryStall: 21_000, ioStall: 101_000, oom: 1 });
  Object.assign(step.metrics.create, { p50: 100, p95: 100 });
  deepEqual(assess(step, baseline, ['create']), ['host OOM kill', 'full memory pressure during hold',
    'sustained full I/O pressure during hold']);
  deepEqual(step.evidence, ['host or VM cgroup memory OOM', 'host memory pressure',
    'host I/O pressure; compare device bandwidth and IOPS with configured caps']);
  equal(step.host.memory_footprint.per_vm_rss_mib.p50, 100);
  equal(step.host.memory_footprint.nominal_guest_mib, 2048);
});

test('grades a live cohort as unhealthy under hold pressure without a latency baseline', () => {
  const io = syntheticRun({ ioStall: 101_000 });
  deepEqual(assess(io, null, ['create']), ['sustained full I/O pressure during hold']);
  deepEqual(io.grades, { held: true, healthy: false });

  const memory = syntheticRun({ memoryStall: 1 });
  deepEqual(assess(memory, null, ['create']), ['full memory pressure during hold']);
  deepEqual(memory.grades, { held: true, healthy: false });

  const lightIo = syntheticRun({ ioStall: 100_000 });
  deepEqual(assess(lightIo, null, ['create']), []);
  deepEqual(lightIo.grades, { held: true, healthy: true });

  lightIo.host.live_hold_samples = 1;
  deepEqual(assess(lightIo, null, ['create']), ['VM disappeared during hold']);
  deepEqual(lightIo.grades, { held: false, healthy: false });
});

test('fails admission and distinguishes missing telemetry', () => {
  const step = syntheticRun();
  step.vms.push({ metrics: {}, failure: { stage: 'create', status: 429, message: 'sandbox capacity reached',
    details: { scope: 'profile', limit: 16 } } });
  deepEqual(assess(step, baseline, ['create']), ['create failure (HTTP 429)']);
  deepEqual(step.evidence, ['admission scope profile (limit 16)']);
  equal(step.transport_interrupted, false);
  step.host.phases.hold.max_gap_ms = 9000;
  throws(() => assess(step, baseline, ['create']), /telemetry gap/);
});

test('invalidates a cohort with an observed GOAWAY even when its requests recovered', () => {
  const step = syntheticRun();
  step.transport = { connections: { 1: 3, 2: 1 }, goaway: [{ code: 0 }] };
  deepEqual(assess(step, baseline, ['create']), ['HTTP/2 proxy connection rotation']);
  deepEqual(step.evidence, ['HTTP/2 transport GOAWAY']);
  deepEqual(step.grades, { held: true, healthy: false });
  equal(step.transport_interrupted, true);
});
