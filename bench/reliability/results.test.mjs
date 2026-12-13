import assert from 'node:assert/strict';
import test from 'node:test';
import { attemptFault, checkCredits, createOutcome, execOutcome, exposure, faultSandboxes, freshContinuity, killVmmTargets, leftovers, offlineSli, recoveryAfter, recoveryProbeRole, releaseGate, retiringSandbox, simultaneousRoleExposure, SliCounters, SoakCounters, storageAdmissions } from './results.mjs';
import { rebootInterruption } from './interruptions.mjs';

test('retiring sandboxes stay out of fault injection cohorts', () => {
  const agent = { id: 'agent', role: 'agent', durable: true };
  const parked = { id: 'parked', role: 'parked', durable: true };
  const retiring = { id: 'ci', role: 'ci', durable: true, deleteStarted: 1 };
  assert.equal(retiringSandbox(retiring), true);
  assert.equal(retiringSandbox({ durable: true, deleting: true }), false);
  assert.deepEqual(faultSandboxes(new Map(Object.entries({ agent, parked, ci: retiring })), 'kill-vmm'),
    [agent, parked]);
  assert.deepEqual(killVmmTargets(faultSandboxes(new Map([['agent', agent], ['ci', retiring]]), 'kill-vmm')), []);
});

test('VMM victims leave an independent durable sentinel at two lanes', () => {
  const ci = { id: 'ci', role: 'ci' };
  const agent = { id: 'agent', role: 'agent' };
  const parked = { id: 'parked', role: 'parked' };
  assert.deepEqual(killVmmTargets([agent, ci]), [ci]);
  assert.deepEqual(killVmmTargets([ci, parked]), [ci]);
  assert.deepEqual(killVmmTargets([agent, parked, ci]), [agent, parked, ci]);
  assert.deepEqual(killVmmTargets([agent]), []);
  assert.deepEqual(killVmmTargets([ci]), []);
});

test('simultaneous role coverage requires real overlapping steady sandbox lifetimes', () => {
  const roles = [
    { role: 'ci', from: 0, to: 12 }, { role: 'ci', from: 4, to: 13 },
    { role: 'agent', from: 2, to: 10 }, { role: 'parked', from: 4, to: 14 },
  ];
  assert.equal(simultaneousRoleExposure(roles, [[5, 7]]), 4);
  assert.equal(simultaneousRoleExposure(roles.slice(0, 3), []), 0);
});

test('host interruption accounting retains normal outages and post-reboot data-plane failures', () => {
  const fault = { name: 'reboot', index: 1, start: 1000, oldBoot: 'old', lastOldBootUnixMs: 1020 };
  assert.equal(rebootInterruption(fault, 1000), undefined);
  fault.firstNewBoot = { boot_id: 'new', received_unix_ms: 1040 };
  const reboot = rebootInterruption(fault, 1000);
  const terminal = { cause: 'backstop-termination', terminal: true, elapsed_start_ms: 60,
    started_unix_ms: 1060, last_host_sample_unix_ms: 1048 };
  const counters = new SoakCounters();
  for (const event of [
    { operation: 'create', outcome: 'ok', elapsed_ms: 4, duration_ms: 6 },
    { operation: 'create', outcome: 'failed', elapsed_ms: 10, duration_ms: 5 },
    { operation: 'create', outcome: 'failed', elapsed_ms: 18, duration_ms: 5, fault: 1 },
    { operation: 'exec', outcome: 'failed', elapsed_ms: 38, duration_ms: 5, fault: 1 },
    { operation: 'exec', outcome: 'failed', elapsed_ms: 41, duration_ms: 5, fault: 1 },
    { operation: 'survival', outcome: 'planned-loss', elapsed_ms: 42, fault: 1 },
    { operation: 'delete', outcome: 'failed', elapsed_ms: 45, duration_ms: 3 },
    { operation: 'delete', outcome: 'failed', elapsed_ms: 48, duration_ms: 3 },
    { operation: 'create', outcome: 'failed', status: 500, elapsed_ms: 52, duration_ms: 5 },
    { operation: 'delete', outcome: 'failed', elapsed_ms: 57, duration_ms: 5 },
    { operation: 'create', outcome: 'ok', elapsed_ms: 61, duration_ms: 5 },
    { operation: 'host-sample', outcome: 'failed', elapsed_ms: 61, duration_ms: 5 },
  ]) counters.add(event, 100, [reboot, terminal]);
  assert.deepEqual(counters.interruptions.get(reboot), { create: 1, exec: 1 });
  assert.deepEqual(counters.interruptions.get(terminal), { delete: 2, create: 1, 'host-sample': 1 });
  assert.equal(counters.telemetryErrors, 0);
  assert.equal(counters.all.summarize(0).create.attempts, 3);
  assert.equal(counters.steady.summarize(0).create.failed, 2);
  assert.equal(counters.steady.summarize(0).delete.failed, 1);
  assert.equal(counters.all.summarize(0).exec.failed, 1);
  assert.equal(counters.all.summarize(0).survival.planned_deaths, 1);
});

test('only typed capacity rejections leave the create denominator', () => {
  assert.equal(createOutcome(409, { error: { code: 'capacity_exceeded' } }), 'capacity');
  assert.equal(createOutcome(409, { error: { code: 'conflict' } }), 'failed');
  assert.equal(createOutcome(201, { id: 'vm', state: 'starting' }), 'failed');
  assert.equal(createOutcome(201, { id: 'vm', state: 'running' }), 'ok');
});

test('customer deadline response is successful and a transport timeout fails', () => {
  assert.equal(execOutcome(200, { exit_code: 124 }, true), 'timeout');
  assert.equal(execOutcome(200, { exit_code: 124 }, false), 'failed');
  assert.equal(execOutcome(200, { exit_code: 124 }, false, true), 'timeout');
  assert.equal(execOutcome(undefined, undefined, true), 'failed');
  assert.equal(execOutcome(200, { exit_code: 0, guest_oom_kills: 1 }, false), 'failed');
});

test('rates keep zero denominators missing and tails use nearest rank', () => {
  const counters = new SliCounters();
  const empty = counters.summarize(0);
  assert.equal(empty.create.success_rate, null);
  assert.equal(empty.survival.deaths_per_1000_hours, null);
  const rows = Array.from({ length: 1000 }, (_, i) => ({
    operation: 'create', outcome: 'ok', duration_ms: i + 1,
  }));
  rows.push({ operation: 'create', outcome: 'capacity' }, { operation: 'create', outcome: 'failed' },
    { operation: 'exec', outcome: 'timeout' }, { operation: 'exec', outcome: 'failed' });
  rows.push({ operation: 'survival', outcome: 'death' }, { operation: 'survival', outcome: 'death' },
    { operation: 'survival', outcome: 'retired' });
  for (const row of rows) counters.add(row);
  const stats = counters.summarize(7_200_000);
  assert.equal(stats.create.success_rate, 1000 / 1001);
  assert.equal(stats.create.capacity_rate, 1 / 1002);
  assert.deepEqual(stats.create.latency_ms, { n: 1000, p50: 500, p95: 950, p99: 990, p999: 999 });
  assert.equal(stats.exec.success_rate, 0.5);
  assert.equal(stats.survival.deaths_per_1000_hours, 1000);
  assert.equal(releaseGate(stats, [], [], 600_000, false).status, 'flagged');
  assert.equal(releaseGate(empty, [], [], 600_000, true).status, 'incomplete');
});

test('latency, transfer, delete, and planned loss keep their own denominators', () => {
  const counters = new SliCounters();
  for (const [operation, outcome, duration_ms] of [
    ['exec', 'ok', 20], ['exec', 'timeout', 100], ['exec', 'failed', 200],
    ['upload', 'ok'], ['download', 'failed'], ['delete', 'ok'], ['delete', 'absent'],
    ['survival', 'planned-loss'],
  ]) counters.add({ operation, outcome, duration_ms });
  const result = counters.summarize(3_600_000);
  assert.equal(result.exec.success_rate, 2 / 3);
  assert.deepEqual(result.exec.latency_ms, { n: 2, p50: 20, p95: 100, p99: 100, p999: 100 });
  assert.equal(result.file_transfer.success_rate, 0.5);
  assert.equal(result.delete.success_rate, 0.5);
  assert.equal(result.delete.already_absent, 1);
  assert.equal(result.survival.planned_deaths, 1);
  assert.equal(result.survival.deaths_per_1000_hours, 0);
});

test('offline continuity counts only pre-existing sentinels and verifies each heartbeat', () => {
  const result = offlineSli([
    { id: 'first', operation: 'exec', phase: 'heartbeat', outcome: 'ok' },
    { id: 'first', operation: 'exec', phase: 'customer-timeout', outcome: 'timeout' },
    { id: 'second', operation: 'download', outcome: 'failed' },
    { id: 'new', operation: 'exec', phase: 'heartbeat', outcome: 'ok' },
  ], new Set(['first', 'second']));
  assert.deepEqual(result, { attempts: 3, success: 2, failed: 1, success_rate: 2 / 3,
    sentinels: 2, verified_sentinels: 1 });
  assert.equal(attemptFault({ operation: 'download', elapsed_ms: 5, duration_ms: 10 },
    [{ index: 7, elapsed_start_ms: 10, elapsed_end_ms: 30 }]), 7);
});

test('recovery needs three completed probes after restoration and after the last failure', () => {
  const probe = (start, outcome, id = String(start)) => [
    { operation: 'create', role: recoveryProbeRole, id, outcome: 'ok', started_ms: start },
    { operation: 'exec', id, phase: 'fsync-marker', outcome: 'ok', started_ms: start + 1 },
    { operation: 'recovery-probe', started_ms: start, time_ms: start + 2, outcome, id },
  ];
  const initial = [...probe(1, 'ok'), ...probe(2, 'ok'), ...probe(3, 'ok'), ...probe(4, 'failed'),
    ...probe(5, 'ok'), ...probe(6, 'ok')];
  assert.deepEqual(recoveryAfter(initial, 3), { status: 'did-not-recover', round_trip_ms: null });
  const recovered = [...initial, ...probe(7, 'ok')];
  assert.deepEqual(recoveryAfter(recovered, 3), { status: 'recovered', round_trip_ms: 6 });
  assert.equal(recoveryAfter([...probe(1, 'ok', 'dup'), ...probe(2, 'ok', 'dup'), ...probe(3, 'ok', 'dup')], 0).status,
    'unobserved');
  assert.equal(recoveryAfter(recovered, 3, { eligibleFrom: 6 }).status, 'unobserved');
  assert.equal(recoveryAfter(recovered, 3, { until: 7 }).status, 'did-not-recover');
  assert.equal(recoveryAfter(initial, 3, { budgetObserved: false }).status, 'unobserved');
});

test('cleanup retries and successes do not count toward the recovery streak', () => {
  const round = (start, id) => [
    { operation: 'create', role: recoveryProbeRole, id, outcome: 'ok', started_ms: start },
    { operation: 'exec', id, phase: 'fsync-marker', outcome: 'ok', started_ms: start + 1 },
    { operation: 'recovery-probe', started_ms: start, time_ms: start + 2, outcome: 'ok', id },
  ];
  const events = [
    ...round(1, 'a'), ...round(2, 'b'),
    { operation: 'recovery-probe', phase: 'probe-cleanup', started_ms: 3, time_ms: 4, outcome: 'failed', id: 'c' },
    { operation: 'recovery-probe', phase: 'probe-cleanup', started_ms: 5, time_ms: 6, outcome: 'ok', id: 'c' },
  ];
  assert.equal(recoveryAfter(events, 0).status, 'unobserved');
  const recoveredAfterCleanupNoise = [
    ...round(1, 'a'), ...round(2, 'b'), ...round(3, 'c'),
    { operation: 'recovery-probe', phase: 'probe-cleanup', started_ms: 4, time_ms: 5, outcome: 'failed', id: 'd' },
    { operation: 'recovery-probe', phase: 'probe-cleanup', started_ms: 6, time_ms: 7, outcome: 'ok', id: 'd' },
  ];
  assert.equal(recoveryAfter(recoveredAfterCleanupNoise, 0).status, 'recovered');
});

test('missing attempts, capacity rejection and an incomplete successful streak are unobserved', () => {
  const result = (outcome, value, id = String(value)) => [
    ...(outcome === 'ok' ? [{ operation: 'create', role: recoveryProbeRole, id, outcome: 'ok', started_ms: value },
      { operation: 'exec', id, phase: 'fsync-marker', outcome: 'ok', started_ms: value + 1 }] : []),
    { operation: 'recovery-probe', started_ms: value, time_ms: value + 2, outcome, id: outcome === 'ok' ? id : undefined },
  ];
  assert.deepEqual(recoveryAfter([], 1), { status: 'unobserved', round_trip_ms: null, reason: 'no eligible probes' });
  assert.deepEqual(recoveryAfter([...result('capacity', 1), ...result('capacity', 2)], 1),
    { status: 'unobserved', round_trip_ms: null, reason: 'capacity rejected every eligible probe' });
  assert.equal(recoveryAfter([...result('ok', 1), ...result('ok', 2)], 1).status, 'unobserved');
  assert.equal(recoveryAfter([
    ...result('ok', 1, 'a'), ...result('ok', 2, 'b'),
    { operation: 'recovery-probe', started_ms: 3, time_ms: 4, outcome: 'ok' },
  ], 0).status, 'unobserved');
});

test('recovery ignores supporting create and exec events from before restoration', () => {
  const restored = 100;
  const stale = [
    { operation: 'create', role: recoveryProbeRole, id: 'stale', outcome: 'ok', started_ms: 1 },
    { operation: 'exec', id: 'stale', phase: 'fsync-marker', outcome: 'ok', started_ms: 2 },
  ];
  const probe = (start, id) => [
    { operation: 'create', role: recoveryProbeRole, id, outcome: 'ok', started_ms: start },
    { operation: 'exec', id, phase: 'fsync-marker', outcome: 'ok', started_ms: start + 1 },
    { operation: 'recovery-probe', started_ms: start, time_ms: start + 2, outcome: 'ok', id },
  ];
  const events = [...stale, ...probe(restored, 'a'), ...probe(restored + 3, 'b'), {
    operation: 'recovery-probe', started_ms: restored + 6, time_ms: restored + 8, outcome: 'ok', id: 'stale',
  }];
  assert.equal(recoveryAfter(events, restored, { eligibleFrom: restored }).status, 'unobserved');
  assert.equal(recoveryAfter([...stale, ...probe(restored, 'a'), ...probe(restored + 3, 'b'),
    ...probe(restored + 6, 'c')], restored, { eligibleFrom: restored }).status, 'recovered');
});

test('partition continuity needs its own completed round trip and records zero create attempts', () => {
  const heartbeat = { operation: 'exec', outcome: 'ok', role: 'agent' };
  const round = (start, id = 'probe') => [
    { operation: 'create', outcome: 'ok', role: recoveryProbeRole, id, started_ms: start },
    { operation: 'exec', id, phase: 'fsync-marker', outcome: 'ok', started_ms: start + 1 },
    { operation: 'recovery-probe', outcome: 'ok', role: recoveryProbeRole, id, started_ms: start, time_ms: start + 2 },
  ];
  const capacity = { operation: 'create', outcome: 'capacity', role: recoveryProbeRole,
    error: { details: { scope: 'host' } } };
  assert.deepEqual(freshContinuity([heartbeat]), { ok: false, create_attempts: 0, capacity_rejections: 0,
    capacity_by_scope: {}, verified_round_trips: 0 });
  assert.equal(freshContinuity([heartbeat, ...round(5)]).ok, true);
  assert.equal(freshContinuity([heartbeat, ...round(5), capacity]).ok, false);
  assert.equal(freshContinuity([{
    operation: 'recovery-probe', outcome: 'ok', phase: 'probe-cleanup', started_ms: 1, time_ms: 2, id: 'x',
  }]).ok, false);
  const blocked = [...round(5), { operation: 'recovery-probe', outcome: 'failed', phase: 'probe-cleanup',
    role: recoveryProbeRole, started_ms: 8, time_ms: 9, id: 'probe' }];
  assert.equal(freshContinuity(blocked).ok, false);
});

test('fleet-loss audit keeps sandboxes that entered retirement before the fault', () => {
  const retired = ['fleet-a'];
  const pendingAtStart = ['retiring-b'];
  const sample = {
    sqlite: { active: { 'retiring-b': { ready: true, labels: { 'bench.reliability.run': 'run' } } } },
    jails: {}, cgroups: {}, mounts: [], netns: [], host_veths: [], node_diagnostics: { instances: [] },
  };
  assert.deepEqual(leftovers(sample, [...new Set([...retired, ...pendingAtStart])], {},
    { runId: 'run', known: new Set(retired) }),
  ['SQLite active retiring-b', 'unacknowledged create retiring-b']);
});

test('a delete 404 ends exposure no earlier than the last known-live sample', () => {
  const end = (lastLive, firstAbsent, at) => firstAbsent === undefined
    ? lastLive : Math.min(Math.max(lastLive, firstAbsent), at);
  assert.equal(end(1000, 1050, 1100), 1050);
  assert.equal(end(1000, undefined, 1100), 1000);
  assert.ok(end(1000, 1050, 1100) > 500);
});

test('dedicated probe creates, execs and deletes leave workload SLIs unchanged', () => {
  const counters = new SoakCounters();
  const workload = { operation: 'create', outcome: 'ok', role: 'agent', elapsed_ms: 2, duration_ms: 1 };
  counters.add(workload, 100, []);
  for (const [operation, outcome] of [['create', 'capacity'], ['create', 'ok'], ['exec', 'ok'], ['delete', 'failed']]) {
    counters.add({ ...workload, operation, outcome, role: recoveryProbeRole, fault: 1 }, 100, []);
  }
  assert.deepEqual(counters.all.summarize(1), counters.steady.summarize(1));
  assert.equal(counters.all.summarize(1).create.attempts, 1);
});

test('retired resources and unacknowledged creates remain visible beside warm pool resources', () => {
  const sample = {
    sqlite: { active: { stale: { ready: true, labels: { 'bench.reliability.run': 'run' } } }, tombstones: 25 },
    jails: { warm: {}, physical: {} }, cgroups: { physical: [], warm: [{ pid: 1 }] },
    netns: ['pp-warm', 'pp-old'], host_veths: ['ppv1'], mounts: [],
  };
  assert.deepEqual(leftovers(sample, ['old'], { old: { instance_id: 'physical', host_dev: 'ppv1', namespace: 'pp-old' } },
    { runId: 'run', known: new Set(['old']) }),
  ['jailer directory old', 'cgroup old', 'veth/slot old', 'TAP/network namespace old', 'unacknowledged create stale']);
});

test('credit accounting tolerates grant timing and detects a lost launch balance', () => {
  const snapshot = (ms, available, granted, pid = 1) => ({
    boot_id: 'boot', diagnostic_monotonic_ms: ms, services: { 'paperplanes-node': { pid } },
    node_diagnostics: { launch_credits: {
      available_mib: available, granted_mib: granted, capacity_mib: 12000, refill_mib_per_second: 125,
    } },
  });
  const before = snapshot(0, 6000, 0);
  assert.equal(checkCredits(before, snapshot(10000, 6250, 1000)).ok, true);
  assert.equal(checkCredits(before, snapshot(10000, 5000, 1000)).ok, false);
  assert.equal(checkCredits(before, snapshot(10000, 12000, 0, 2)).ok, true);
});

test('steady sandbox time subtracts the birth time and only overlapping fault windows', () => {
  assert.deepEqual(exposure(100, 300, []), { all: 200, steady: 200 });
  assert.deepEqual(exposure(100, 300, [[30, 120], [200, 215], [290, 350]]),
    { all: 200, steady: 155 });
  assert.deepEqual(exposure(100, 90, []), { all: 0, steady: 0 });
});

test('a new in-flight reservation during post-fault churn is not a stranded row', () => {
  const sample = {
    unix_ms: 50_000,
    sqlite: { active: {
      fresh: { ready: false, created_at_ms: 49_900, labels: { 'bench.reliability.run': 'run' } },
      stale: { ready: false, created_at_ms: 10_000, labels: { 'bench.reliability.run': 'run' } },
    } },
  };
  assert.deepEqual(leftovers(sample, [], {}, { runId: 'run', known: new Set(), minUnacknowledgedAgeMs: 30_000 }),
    ['pending reservation stale']);
});

test('an in-flight create or exec interrupted by a fault belongs to the fault window', () => {
  const windows = [{ index: 1, elapsed_start_ms: 20_000, elapsed_end_ms: 50_000 }];
  assert.equal(attemptFault({ operation: 'exec', elapsed_ms: 16_559, duration_ms: 3749 }, windows), 1);
  assert.equal(attemptFault({ operation: 'create', elapsed_ms: 2900, duration_ms: 51_000 }, windows), 1);
  assert.equal(attemptFault({ operation: 'exec', elapsed_ms: 16_000, duration_ms: 1000 }, windows), undefined);
  assert.equal(attemptFault({ operation: 'exec', elapsed_ms: 50_000, duration_ms: 1000 }, windows), undefined);
  assert.equal(attemptFault({ operation: 'survival', elapsed_ms: 16_559, duration_ms: 3749 }, windows), undefined);
});

test('full state can commit from allocated WAL pages or fail safely', () => {
  const commit = { outcome: 'ok', status: 201 };
  const rejected = { outcome: 'failed', status: 500 };
  assert.deepEqual(storageAdmissions('full-state', [commit, rejected]),
    { ok: true, attempts: 2, committed: 1, rejected: 1 });
  assert.equal(storageAdmissions('full-state', []).ok, false);
  assert.equal(storageAdmissions('full-state', [{ outcome: 'failed' }]).ok, false);
});

test('sandbox disk faults need a typed disk rejection and zero admitted creates', () => {
  const disk = { outcome: 'capacity', error: { details: { scope: 'host', resource: 'disk' } } };
  const cpu = { outcome: 'capacity', error: { details: { scope: 'host', resource: 'vCPU' } } };
  for (const scenario of ['near-full-sandboxes', 'full-sandboxes']) {
    assert.equal(storageAdmissions(scenario, [cpu]).ok, false);
    assert.equal(storageAdmissions(scenario, [disk, { outcome: 'ok' }]).ok, false);
    assert.equal(storageAdmissions(scenario, [disk, cpu]).ok, true);
  }
});

test('SQLite admission fails closed during a verified mount outage', () => {
  const rejected = { outcome: 'failed', status: 503, error: { code: 'storage_unavailable' } };
  const disconnected = { outcome: 'failed' };
  assert.equal(storageAdmissions('sqlite-fsync', [rejected]).ok, true);
  assert.equal(storageAdmissions('sqlite-fsync', [disconnected]).ok, false);
  assert.equal(storageAdmissions('sqlite-fsync', [disconnected, rejected], true).ok, true);
  assert.equal(storageAdmissions('sqlite-fsync', [rejected, { outcome: 'ok', status: 201 }], true).ok, false);
  assert.equal(storageAdmissions('sqlite-fsync', [{ outcome: 'failed', status: 500 }], true).ok, false);
});
