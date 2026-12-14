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

function syntheticRun({ memoryStall = 0, ioStall = 0, oom = 0, swapIn = 0, holdTrace } = {}) {
  const timestamps = holdTrace ? [0, ...holdTrace.times.map((time) => time + 2000)] : [0, 2000, 4000, 6000];
  const snapshots = timestamps.map((time, n) => ({
    seq: n, monotonic_ms: time, diskstats: Array(11).fill(0),
    psi_us: { memory: { full: holdTrace?.totals[Math.max(0, n - 1)] ?? n * memoryStall },
      io: { full: n * ioStall }, cpu: { some: 0 } },
    cpu_ticks: [0, 0, 0, 200 * n, 0, 0, 0, 0],
    vmstat: { oom_kill: n === timestamps.length - 1 ? oom : 0, pswpin: n * swapIn },
    parent_cgroup: { mem_events: { oom_kill: 0 }, mem_current: n ? 100 * 1024 * 1024 : 0 },
    memory_kib: { MemAvailable: 1024 * (16384 - n * 50), MemTotal: 1024 * 16384 },
    vms: n ? { [id]: { rss_kib: { VmRSS: 100 * 1024, RssAnon: 20 * 1024 } } } : {},
    network: {}, service_fds: {}, disk_available_bytes: 1,
  }));
  const windows = { create: [0, 1], hold: [1, timestamps.length - 1] };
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
  const rounds = [syntheticRun(), syntheticRun({ memoryStall: 20_000 })];
  const metrics = { create: quantiles(Array(20).fill(100)) };
  const step = { ...rounds[0], rounds, metrics };
  deepEqual(assess(step, baseline, ['create']), ['full memory pressure during hold']);
  deepEqual(step.grades, { held: true, healthy: false });
});

test('passes the archived baseline-10 PSI blip', () => {
  const times = [0, 2002, 4004, 6006, 8008, 10010, 12012, 14014, 16016, 18018, 20020, 22022,
    24024, 26026, 28028, 30030, 32032, 34034, 36036, 38038, 40040, 42042, 44044, 46046,
    48049, 50051, 52053, 54055, 56056, 58059, 60061, 62063, 64065, 66067, 68069, 70071,
    72072, 74075, 76077];
  const step = syntheticRun({ holdTrace: { times, totals: times.map((_, index) => index < 33 ? 17 : 377) } });
  equal(step.host.phases.hold.memory_full_pct.p95, 0);
  equal(step.host.phases.hold.memory_full_pct.max, 100 * 360 / 2_002_000);
  deepEqual(assess(step, null, ['create']), []);
});

test('fails a sustained one-percent memory stall or a single ten-percent window', () => {
  const sustained = syntheticRun({ memoryStall: 20_000 });
  equal(sustained.host.phases.hold.memory_full_pct.max, 1);
  deepEqual(assess(sustained, null, ['create']), ['full memory pressure during hold']);

  const times = Array.from({ length: 39 }, (_, index) => index * 2000);
  const spike = syntheticRun({ holdTrace: { times, totals: times.map((_, index) => index < 30 ? 0 : 200_000) } });
  equal(spike.host.phases.hold.memory_full_pct.max, 10);
  deepEqual(assess(spike, null, ['create']), ['full memory pressure during hold']);
});

test('treats sustained swap-in as a hard failure', () => {
  const step = syntheticRun({ swapIn: 3000 });
  deepEqual(assess(step, null, ['create']), ['sustained swap-in']);
  equal(step.grades.healthy, false);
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

const gateMetrics = ['create', 'exec', 'fixture', 'cycle'];
const observed = (values) => Object.fromEntries(gateMetrics.map((metric, index) => {
  const [p50, p95] = values[index];
  return [metric, { n: 20, p50, p95 }];
}));
const metalBaseline = observed([
  [90.03956199996173, 148.09657000005245], [39.26122400001623, 124.58268500003032],
  [122.41071500000544, 303.71192400017753], [3209.302246999927, 3414.1540799997747],
]);
const metalPairs = [
  observed([
    [156.1542160003446, 284.07359899999574], [45.013889000052586, 86.62888800003566],
    [125.71030499995686, 256.2524310001172], [3230.9535969998688, 3514.2702689999714],
  ]),
  observed([
    [149.03131700027734, 268.81694000028074], [41.42534000007436, 134.86822500033304],
    [183.815671000164, 409.3270439999178], [3254.697158999741, 3376.277584000025],
  ]),
];

test('continues gate sizing past the archived two-guest create bursts', async () => {
  const attempts = [];
  const passed = await confirmedOutcome(2, attempts, async (count) => {
    const metrics = metalPairs[attempts.length];
    const round = { ...syntheticRun(), metrics };
    const step = { ...round, count, rounds: [round] };
    deepEqual(assess(step, metalBaseline, gateMetrics), ['create p50/p95 regression']);
    step.reasons = assess(step, metalBaseline, gateMetrics, { gateSizing: true });
    attempts.push(step);
  }, true);
  equal(passed, true);
  deepEqual(attempts.map(({ create_concurrency }) => create_concurrency),
    metalPairs.map(({ create }) => ({ ...create, regression: true })));
});

test('still stops gate sizing at a confirmed steady-state regression', async () => {
  const attempts = [];
  const passed = await confirmedOutcome(4, attempts, async (count) => {
    const pair = metalPairs[attempts.length];
    const metrics = { ...pair, cycle: { ...pair.cycle, p50: metalBaseline.cycle.p50 * 1.5 } };
    const round = { ...syntheticRun(), metrics };
    const step = { ...round, count, rounds: [round] };
    step.reasons = assess(step, metalBaseline, gateMetrics, { gateSizing: true });
    attempts.push(step);
  });
  equal(passed, false);
  deepEqual(attempts.map(({ reasons }) => reasons),
    [['workload cycle p50 regression'], ['workload cycle p50 regression']]);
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
  deepEqual(assess(memory, null, ['create']), []);
  deepEqual(memory.grades, { held: true, healthy: true });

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
