import assert from 'node:assert/strict';
import test from 'node:test';
import { attemptFault, checkCredits, createOutcome, execOutcome, exposure, faultSandboxes, finishSandboxDelete, freshContinuity as replayContinuity, killVmmTargets, leftovers, observeSandboxSample, offlineSli, recoveryAfter as replayRecovery, recoveryProbeRole, releaseGate, replacementGeneration, requiredFaultChecks, retiringSandbox, scenarios, scoreFault, simultaneousRoleExposure, SliCounters, SoakCounters, storageAdmissions, verifiedExec, verifyGuestLiveness, verifySandboxLive } from './results.mjs';
const successfulExec = { phase: 'test', status: 200, exit_code: 0 };
const marker = { marker_expected_sha256: 'a'.repeat(64), marker_observed_sha256: 'a'.repeat(64) };
const recoveryAfter = (events, origin, options) => replayRecovery(events, origin, { format: 2, ...options });
const freshContinuity = (events) => replayContinuity(events, 2);

import { rebootInterruption } from './interruptions.mjs';
import { confirmedNearFull, confirmedHostMemoryPressure, plannedLossReplayVersion } from './results.mjs';

test('SQLite credits only marked proxy errors covered by an independent server-outage sample', () => {
  const reply = { operation: 'create', outcome: 'failed', started_ms: 17_980, time_ms: 18_000, status: 502,
    proxy_upstream_unavailable: true };
  const typed = { ...reply, status: 503, error: { code: 'storage_unavailable' } };
  const absent = { unix_ms: 23_500, unavailable: true };
  const present = { unix_ms: 17_990, unavailable: false };
  const score = (attempts, samples) => storageAdmissions('sqlite-fsync', attempts, true, samples);
  assert.deepEqual(score([typed, reply, { ...reply, status: 504 }], [absent]),
    { ok: true, attempts: 3, committed: 0, rejected: 3 });
  assert.equal(score([reply], [present]).ok, false);
  assert.equal(score([reply], [present, absent]).ok, false);
  assert.equal(score([{ ...reply, proxy_upstream_unavailable: undefined }], [absent]).ok, false);
  assert.equal(score([reply], [{ ...absent, unix_ms: 24_001 }]).ok, false);
  assert.equal(score([reply], undefined).ok, false);
  assert.equal(score([typed], undefined).ok, true);
  assert.equal(score([reply, { ...reply, status: 201, state: 'running', outcome: 'ok' }], [absent]).ok, false);
});

test('a reclaimed disk requires a new full window covered by injector and host observations', () => {
  const reserve = 1024 * 1024 * 1024;
  const target = 64 * 1024 * 1024;
  const injection = {
    nearly_full: true, active_from_ms: 1250, active_to_ms: 6250,
    reserve_bytes: reserve, available_bytes: target, max_available_bytes: target,
    top_ups: [{ before_sample: 1, before_bytes: 1_191_174_144, allocated_bytes: 1_191_174_144 - target, after_bytes: target }],
    near_full_start_sample: 2,
    near_full_samples: [{ time_ms: 1000, available_bytes: target }, { time_ms: 1250, available_bytes: 1_191_174_144 },
      ...Array.from({ length: 21 }, (_, index) => ({ time_ms: 1250 + index * 250, available_bytes: target }))],
  };
  const sample = (unix_ms, available_bytes) => ({ unix_ms, sandbox_fs: { available_bytes } });
  const host = [sample(1200, reserve), sample(4000, target)];
  assert.equal(confirmedNearFull(injection, host, 5), true);
  assert.equal(confirmedNearFull({ ...injection, near_full_start_sample: 1 }, host, 5), false);
  assert.equal(confirmedNearFull(injection, [...host, sample(5000, reserve)], 5), false);
  assert.equal(confirmedNearFull(injection, [], 5), false);
  const gap = structuredClone(injection);
  gap.near_full_samples.splice(7, 5);
  assert.equal(confirmedNearFull(gap, host, 5), false);
  const breach = structuredClone(injection);
  breach.near_full_samples[6].available_bytes = reserve;
  assert.equal(confirmedNearFull(breach, host, 5), false);
});

test('host memory pressure starts a fresh hold after reclamation and proves headroom without OOM', () => {
  const mib = 1024 * 1024;
  const reserve = 2048 * mib;
  const target = 1920 * mib;
  const observed = (time_ms, available_bytes = target, oom_kills = 3) => ({ time_ms, available_bytes, oom_kills });
  const injection = {
    pressure_observed: true, active_from_ms: 1250, active_to_ms: 6250, reserve_bytes: reserve,
    target_bytes: target, host_oom_kill_delta: 0, memory_oom_kills_before: 3, memory_start_sample: 2,
    memory_samples: [observed(1000), observed(1250, 2432 * mib),
      ...Array.from({ length: 21 }, (_, index) => observed(1250 + index * 250))],
    memory_adjustments: [{ before_sample: 1, action: 'top-up', bytes: 512 * mib,
      before_bytes: 2432 * mib, after_bytes: target }],
  };
  injection.memory_samples.splice(5, 0, observed(2000, 1536 * mib));
  injection.memory_adjustments.push({ before_sample: 5, action: 'release', bytes: 384 * mib,
    before_bytes: 1536 * mib, after_bytes: target });
  const hostSample = (unix_ms, bytes = target, oom_kill = 3) => ({ unix_ms,
    memory_kib: { MemAvailable: bytes / 1024 }, oom_kills: { oom_kill } });
  const host = [hostSample(1200, reserve), hostSample(4000)];
  assert.equal(confirmedHostMemoryPressure(injection, host, 5), true);
  assert.equal(confirmedHostMemoryPressure({ ...injection, active_to_ms: 6249 }, host, 5), false);
  assert.equal(confirmedHostMemoryPressure(injection, [], 5), false);
  assert.equal(confirmedHostMemoryPressure(injection, [...host, hostSample(5000, reserve)], 5), false);
  assert.equal(confirmedHostMemoryPressure(injection, [...host, hostSample(5000, 700 * mib)], 5), false);
  assert.equal(confirmedHostMemoryPressure(injection, [...host, hostSample(5000, target, 4)], 5), false);
  const changed = (alter) => { const candidate = structuredClone(injection); alter(candidate); return candidate; };
  assert.equal(confirmedHostMemoryPressure(changed((row) => row.memory_samples[0].oom_kills++), host, 5), false);
  assert.equal(confirmedHostMemoryPressure(changed((row) => row.memory_samples.splice(10, 5)), host, 5), false);
  assert.equal(confirmedHostMemoryPressure(changed((row) => row.memory_adjustments.pop()), host, 5), false);
  assert.equal(confirmedHostMemoryPressure(changed((row) => row.memory_samples[5].available_bytes = 700 * mib), host, 5), false);
});

test('retiring sandboxes stay out of fault injection cohorts', () => {
  const agent = { id: 'agent', role: 'agent', durable: true };
  const parked = { id: 'parked', role: 'parked', durable: true };
  const retiring = { id: 'ci', role: 'ci', durable: true, deleteStarted: 1 };
  const planned = { id: 'planned', role: 'ci', durable: true, plannedLoss: true };
  assert.equal(retiringSandbox(retiring), true);
  assert.equal(retiringSandbox({ durable: true, deleting: true }), false);
  assert.deepEqual(faultSandboxes(new Map(Object.entries({ agent, parked, ci: retiring, planned })), 'kill-vmm'),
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

test('crash-host uses the pre-fault inventory for a seeded CI guest absent from the lane cache', () => {
  const ci = { id: 'ci', role: 'ci', durable: true, born: 33_297_065 };
  const agent = { id: 'agent', role: 'agent', durable: true, instance: 'agent-vmm' };
  const parked = { id: 'parked', role: 'parked', durable: true, instance: 'parked-vmm' };
  const live = new Map([ci, agent, parked].map((vm) => [vm.id, vm]));
  // The archived host read began before the CI create was acknowledged.
  assert.equal(observeSandboxSample(ci, 33_296_803, true), false);
  const snapshot = {
    sqlite: { active: { ci: {}, agent: {}, parked: {}, 'sqlite-only': {} } },
    node_diagnostics: { instances: [
      { sandbox_id: 'agent', instance_id: 'agent-vmm' },
      { sandbox_id: 'parked', instance_id: 'parked-vmm' },
      { sandbox_id: 'ci', instance_id: 'ci-vmm' },
      { sandbox_id: 'node-only', instance_id: 'node-only-vmm' },
      { sandbox_id: 'warm', instance_id: 'warm-vmm', internal: true },
    ] },
  };
  assert.deepEqual(faultSandboxes(live, 'crash-host', snapshot)
    .map(({ id, instance }) => [id, instance]),
  [['agent', 'agent-vmm'], ['parked', 'parked-vmm'], ['ci', 'ci-vmm']]);
  ci.durable = false;
  assert.throws(() => faultSandboxes(live, 'crash-host', snapshot), /durable marker/);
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

test('v6 keeps an unrelated typed 410 during a verified reboot in the steady failures', () => {
  const reboot = { elapsed_start_ms: 5, elapsed_end_ms: 20 };
  const windows = [{ index: 1, elapsed_start_ms: 6, elapsed_end_ms: 30 }];
  const losses = new Map([['victim', { index: 1, elapsed_start_ms: 6 }]]);
  const counters = new SoakCounters(plannedLossReplayVersion);
  for (const id of ['victim', 'other']) {
    const event = { id, operation: 'resume', outcome: 'failed', status: 410, elapsed_ms: 10, duration_ms: 1,
      error: { code: 'sandbox_dead' } };
    counters.add({ ...event, fault: attemptFault(event, windows, losses) }, 100, [reboot], 2);
  }
  assert.equal(counters.all.summarize(0).resume.failed, 2);
  assert.equal(counters.steady.summarize(0).resume.failed, 1);
  assert.equal(counters.interruptions.size, 0);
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
    { operation: 'exec', outcome: 'timeout', phase: 'customer-timeout', status: 200, exit_code: 124 }, { operation: 'exec', outcome: 'failed' });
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
  ]) counters.add({ operation, outcome, duration_ms,
    ...(outcome === 'timeout' ? { phase: 'customer-timeout', status: 200, exit_code: 124 } : successfulExec) });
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
    { id: 'first', operation: 'exec', ...successfulExec, phase: 'heartbeat', outcome: 'ok', ...marker },
    { id: 'first', operation: 'exec', phase: 'customer-timeout', outcome: 'timeout', status: 200, exit_code: 124 },
    { id: 'second', operation: 'download', outcome: 'failed' },
    { id: 'new', operation: 'exec', ...successfulExec, phase: 'heartbeat', outcome: 'ok', ...marker },
  ], new Set(['first', 'second']), 2);
  assert.deepEqual(result, { attempts: 3, success: 2, failed: 1, success_rate: 2 / 3,
    sentinels: 2, verified_sentinels: 1 });
  assert.equal(attemptFault({ operation: 'download', elapsed_ms: 5, duration_ms: 10 },
    [{ index: 7, elapsed_start_ms: 10, elapsed_end_ms: 30 }]), 7);
});

function probe(start, outcome = 'ok', id = String(start)) {
  const identity = { role: recoveryProbeRole, id, attempt_id: 'attempt-' + start };
  return [
    { ...identity, operation: 'create', outcome: 'ok', status: 201, state: 'running', started_ms: start, time_ms: start + 1 },
    { ...identity, operation: 'exec', phase: 'fsync-marker', outcome: 'ok', status: 200, exit_code: 0, ...marker, started_ms: start + 1, time_ms: start + 2 },
    { ...identity, operation: 'recovery-probe', started_ms: start, time_ms: start + 2, outcome },
  ];
}

test('current-format replay rejects an ok marker with missing or mismatched digests', () => {
  const current = (start, observed = 'a'.repeat(64)) => {
    const [create, exec, trip] = probe(start).map((row) => ({ ...row, evidence_format: 2 }));
    return [create, { ...exec, marker_expected_sha256: 'a'.repeat(64), marker_observed_sha256: observed }, trip];
  };
  const prefix = [...current(10), ...current(20)];
  assert.equal(recoveryAfter([...prefix, ...current(30)], 0).status, 'recovered');
  assert.equal(replayRecovery([...prefix, ...current(30)], 0).status, 'unobserved');
  const unsupported = [...probe(10), ...probe(20), ...probe(30)].map(({ marker_expected_sha256, marker_observed_sha256, ...row }) => row);
  assert.equal(recoveryAfter(unsupported, 0).status, 'unobserved');
  assert.equal(replayContinuity(unsupported).ok, false);
  const sentinel = { id: 'agent', operation: 'exec', ...successfulExec, phase: 'heartbeat', outcome: 'ok' };
  const sentinels = new Set([sentinel.id]);
  assert.equal(offlineSli([{ ...sentinel, ...marker }], sentinels, 2).verified_sentinels, 1);
  assert.equal(offlineSli([{ ...sentinel, ...marker }], sentinels).verified_sentinels, 0);
  assert.equal(offlineSli([{ ...sentinel, ...marker, marker_observed_sha256: 'f'.repeat(64) }], sentinels, 2).verified_sentinels, 0);
  for (const observed of ['b'.repeat(64), 'malformed', null]) {
    assert.equal(recoveryAfter([...prefix, ...current(30, observed)], 0).status, 'unobserved');
    assert.equal(freshContinuity(current(30, observed)).ok, false);
  }
});

test('ready replacement evidence comes from the latest ordered sample, never the old PID', () => {
  const sample = (requested, pid, ready) => ({ requested, services: { 'paperplanes-node': { pid, ready } } });
  const old = sample(1, 101, true);
  const starting = sample(2, 102, false);
  const ready = sample(3, 102, true);
  assert.equal(replacementGeneration([old], 'paperplanes-node', 101, 2), undefined);
  assert.equal(replacementGeneration([starting, old], 'paperplanes-node', 101, 2), undefined);
  assert.equal(replacementGeneration([ready, old, starting], 'paperplanes-node', 101, 2), ready);
  assert.equal(replacementGeneration([ready], 'paperplanes-node', 102, 2), undefined);
  assert.equal(replacementGeneration([ready], 'paperplanes-node', 101, 4), undefined);
});

test('a 404 preserves an already-confirmed loss and never rewinds live exposure', () => {
  const vm = { born: 100 };
  verifyGuestLiveness(vm, execOutcome(200, { exit_code: 124 }, true), 3100);
  observeSandboxSample(vm, 2100, true);
  finishSandboxDelete(vm, 404, 4000);
  assert.equal(vm.end, 3100);
  const lost = { born: 100, lastLiveAt: 3100, end: 4500 };
  finishSandboxDelete(lost, 404, 5000);
  assert.equal(lost.end, 4500);
});

function passingFault(name) {
  const spec = scenarios[name];
  const events = [10, 20, 30].flatMap((start) => probe(start).map((row) => ({
    ...row, elapsed_ms: row.started_ms, duration_ms: row.time_ms - row.started_ms,
  })));
  const heartbeat = { id: 'sentinel', role: 'agent', operation: 'exec', ...successfulExec, phase: 'heartbeat',
    outcome: 'ok', ...marker, started_ms: 5, time_ms: 6 };
  const mount = { uuid: 'state', fstype: 'ext4', writable: true };
  const blocked = { operation: 'create', started_ms: 5, time_ms: 6, outcome: 'failed',
    status: 503, error: { code: 'storage_unavailable' } };
  const diskCapacity = { ...blocked, outcome: 'capacity', status: 409,
    error: { code: 'capacity_exceeded', details: { scope: 'host', resource: 'disk' } } };
  const spotCapacity = { ...diskCapacity, error: { details: { resource: 'spot interruption' } } };
  const evidence = { 'SQLite quick_check': ['ok'], 'launch disk credit balance': { ok: true },
    'surviving sentinels preserved': [heartbeat.id], 'pre-fault sandbox VMMs gone': [{ sandbox_id: 'prior', present: false }],
    'warm pool repopulated': 'warm', 'same writable state filesystem recovered': { before: mount, after: mount },
    'existing guest service or verified state-mount outage': { guest_exec: heartbeat },
    'offline disk integrity before node cleanup': [{ id: 'prior', sha256: marker.marker_expected_sha256 }],
    'runner lost transport during partition': [{ operation: 'runner-transport', started_ms: 4, time_ms: 5, error: 'closed' }],
    'independent data-plane probe remained available': { expected_sha256: marker.marker_expected_sha256 },
    'new creates receive the Spot drain reason': [spotCapacity], 'selected VMM gone': 'victim' };
  const instances = { [heartbeat.id]: { instance_id: 'vm', pid: 42, start_ticks: 10 } };
  const boots = { [heartbeat.id]: '00000000-0000-4000-8000-000000000001' };
  const upgradeEvidence = { rollback_verified: true, before_sha256: 'a'.repeat(64),
    after_sha256: 'b'.repeat(64), candidate_sha256: 'b'.repeat(64), candidate_version: '2',
    instances_before: structuredClone(instances), instances_after: structuredClone(instances),
    guest_boot_ids_before: { ...boots }, guest_boot_ids_after: { ...boots },
    rollback: { injected: true, exit_code: 2, restored_sha256: 'a'.repeat(64), restored_version: '1', instances,
      guest_boot_ids: { ...boots } },
    forward: { exit_code: 0 } };
  return { name, status: 'pass', checks: requiredFaultChecks(name).map((name) => ({ name, passed: true, evidence: evidence[name] })),
    injection: { ...upgradeEvidence, applied: true, restored: true, active_from_ms: 1, active_to_ms: 50, victim: 'victim', instance_id: 'instance',
      nearly_full: true, enospc: true, read_only: true, sqlite_io_error: true, response_status: 200, exit_code: 137,
      oom_kill_delta: 1, heartbeat_ok: true, pressure_observed: true, host_oom_kill_delta: 0, observed_offset_ms: 120_000,
      restored_offset_ms: 0, notice_observed: true, installed: true, stock_installer: true, before_version: '1', after_version: '2',
      control_plane_disconnected: true, control_plane_reconnected: true, active_sandboxes: [{ id: heartbeat.id, state: 'running' }],
      independent_probe: { status: 200, exit_code: 0, started_ms: 5, finished_ms: 6, sha256: marker.marker_expected_sha256 },
      disks: [{ id: 'prior', fsck_ok: true, before_runtime_start: true, sha256: marker.marker_expected_sha256 }] },
    fleet_before_injection: ['prior'], before: name === 'crash-host' ? ['prior'] : [heartbeat.id],
    storage_admissions: [/full-sandboxes/.test(name) ? diskCapacity : blocked],
    elapsed_start_ms: 1, leaks: [], resource_audit: { status: 'complete', leaks: [] },
    recovery: recoveryAfter(events, 1, { until: 50, eligibleFrom: spec.service ? 2 : 1, includeProof: true }),
    generation_before: { service: spec.service, pid: 2, unix_ms: 1, elapsed_ms: 0 },
    generation: spec.service ? { service: spec.service, old_pid: 2, new_pid: 3, ready: true,
      before_elapsed_ms: 0, after_elapsed_ms: 2, observed_elapsed_ms: 2, observed_unix_ms: 2 } : undefined,
    sentinel_heartbeats: [heartbeat], interval_continuity: { sentinels: [heartbeat.id], events: [heartbeat, ...events] },
    boot_transition: { old_boot_id: 'old', new_boot_id: 'new' },
    vmm_targets: ['victim'], unexpected_deaths: [],
  };
}

const evidenceFor = (fault, name) => fault.checks.find((row) => row.name === name).evidence;
const omitCohort = (fault) => fault.fleet_before_injection.push('omitted');
const noGeneration = (fault) => { fault.generation.new_pid = fault.generation.old_pid; };
const noAdmission = (fault) => { fault.storage_admissions[0].outcome = 'ok'; };
const scenarioPredicates = {
  'kill-node': omitCohort,
  'restart-node': omitCohort,
  'kill-server': noGeneration,
  'restart-server': noGeneration,
  'kill-vmm': (fault) => fault.unexpected_deaths.push('neighbor'),
  reboot: (fault) => { fault.boot_transition.new_boot_id = fault.boot_transition.old_boot_id; },
  'crash-host': (fault) => { fault.injection.disks[0].fsck_ok = false; },
  'full-sandboxes': noAdmission,
  'near-full-sandboxes': noAdmission,
  'full-state': (fault) => { fault.storage_admissions[0].status = 418; },
  'sqlite-read-only': noAdmission,
  'sqlite-fsync': noAdmission,
  'pilot-loss': (fault) => { fault.injection.control_plane_disconnected = false; },
  'restart-pilot': (fault) => { fault.injection.control_plane_reconnected = false; },
  'host-memory-pressure': (fault) => { fault.injection.host_oom_kill_delta = 1; },
  'guest-oom': (fault) => { fault.injection.exit_code = 0; },
  'clock-skew': (fault) => { fault.injection.restored_offset_ms = 5000; },
  'runner-loss': (fault) => { fault.injection.independent_probe.sha256 = 'b'.repeat(64); },
  'spot-notice': (fault) => { fault.injection.notice_observed = false; },
  upgrade: (fault) => { fault.injection.after_version = fault.injection.before_version; },
};

for (const [name, contradict] of Object.entries(scenarioPredicates)) {
  test(name + ' rejects contradictory raw scenario evidence', () => {
    const fault = passingFault(name);
    assert.equal(scoreFault(fault, 2), 'pass');
    contradict(fault);
    assert.notEqual(scoreFault(fault, 2), 'pass');
  });
}

test('reboot rejects a pre-fault sandbox omitted from the disappearance observations', () => {
  const fault = passingFault('reboot');
  omitCohort(fault);
  assert.equal(scoreFault(fault, 2), 'incomplete');
});

test('crash rejects a pre-fault disk omitted from expected markers', () => {
  const fault = passingFault('crash-host');
  fault.before.push('omitted-disk');
  assert.deepEqual(evidenceFor(fault, 'offline disk integrity before node cleanup').map((marker) => marker.id), ['prior']);
  assert.equal(scoreFault(fault, 2), 'incomplete');
});

test('restart rejects three valid probes started before the replacement was observed', () => {
  const fault = passingFault('restart-server');
  for (const field of ['observed_elapsed_ms', 'observed_unix_ms']) {
    const changed = { ...fault, generation: { ...fault.generation, [field]: 25 } };
    assert.equal(scoreFault(changed, 2), 'incomplete', field);
  }
});

test('upgrade requires evidence of active load', () => {
  const fault = passingFault('upgrade');
  fault.injection.active_sandboxes = [];
  assert.equal(scoreFault(fault, 2), 'incomplete');
});

test('unobserved recovery leaves the fault incomplete rather than flagged', () => {
  const fault = passingFault('kill-server');
  fault.recovery = { status: 'unobserved', round_trip_ms: null };
  fault.checks.find(({ name }) => name === 'three fresh create and exec round trips').passed = false;
  assert.equal(scoreFault(fault, 2), 'incomplete');
});

test('sentinel verification requires an exec heartbeat with a recognized phase and successful response', () => {
  const fault = passingFault('pilot-loss');
  const [heartbeat] = fault.sentinel_heartbeats;
  const sentinels = new Set([heartbeat.id]);
  for (const fields of [{ status: 503 }, { exit_code: 124 }, { phase: undefined }, { operation: 'upload', status: 204 }]) {
    const row = { ...heartbeat, ...fields };
    assert.equal(verifiedExec(row, 2), false);
    assert.equal(offlineSli([row], sentinels, 2).verified_sentinels, 0);
    assert.equal(scoreFault({ ...fault, sentinel_heartbeats: [row] }, 2), 'incomplete');
  }
});

const passingGateProof = {
  revision: 'a'.repeat(40), format: 2, archived: true, helperSha256: 'b'.repeat(64), hooksVerified: true,
  runtimeBuildVerified: true, runnerNetworkVerified: true,
  completed: true, runFailed: false, cloneStatus: 'pass', roleOverlapMs: 100, finalVerified: true, interrupted: false,
};

for (const name of Object.keys(scenarios)) {
  test(name + ' requires positive evidence for every fault check', () => {
    const fault = passingFault(name);
    assert.equal(scoreFault(fault, 2), 'pass');
    for (const check of fault.checks) {
      assert.equal(scoreFault({ ...fault, checks: fault.checks.filter((row) => row !== check) }, 2), 'incomplete', check.name);
    }
    assert.equal(scoreFault({ ...fault, checks: [...fault.checks, { ...fault.checks[0], passed: false }] }, 2), 'fail');
    assert.equal(scoreFault({ ...fault, recovery: { ...fault.recovery, proof: undefined } }, 2), 'incomplete');
    assert.equal(scoreFault({ ...fault, resource_audit: undefined }, 2), 'incomplete');
    assert.equal(scoreFault({ ...fault, injection: { ...fault.injection, applied: undefined } }, 2), 'incomplete');
    if (scenarios[name].service) assert.equal(scoreFault({ ...fault, generation: undefined }, 2), 'incomplete');
    if (scenarios[name].preserve) assert.equal(scoreFault({ ...fault, sentinel_heartbeats: [] }, 2), 'incomplete');
    if (scenarios[name].held || scenarios[name].pilot || scenarios[name].available) {
      assert.equal(scoreFault({ ...fault, interval_continuity: undefined }, 2), 'incomplete');
    }
  });
}

function passingRelease() {
  const counters = new SliCounters();
  for (let i = 0; i < 2000; i++) {
    if (i < 1000) counters.add({ operation: 'create', outcome: 'ok', duration_ms: 2 });
    counters.add({ operation: 'exec', ...successfulExec, outcome: 'ok', duration_ms: 2 });
  }
  for (const operation of ['upload', 'download', 'delete', 'pause', 'resume']) counters.add({
    operation, outcome: 'ok', status: 200, state: operation === 'pause' ? 'paused' : 'running',
  });
  return { sli: counters.summarize(100 * 3600_000), faults: Object.keys(scenarios).map(passingFault), leaks: [],
    duration: 24 * 3600_000, release: true, provenance: 'clean', proof: { ...passingGateProof } };
}

for (const [name, strip] of Object.entries({
  'release eligibility': ({ proof }) => { delete proof.hooksVerified; },
  'runtime build identity': ({ proof }) => { delete proof.runtimeBuildVerified; },
  'qualified in-region runner': ({ proof }) => { delete proof.runnerNetworkVerified; },
  'soak and workload coverage': ({ proof }) => { delete proof.roleOverlapMs; },
  'create success and capacity': ({ sli }) => {
    sli.create.attempts += 2;
    sli.create.capacity = 2;
    sli.create.capacity_rate = 2 / sli.create.attempts;
  },
  'create latency': ({ sli }) => { delete sli.create.latency_ms.p999; },
  'exec and survival': ({ sli }) => {
    sli.survival.unexpected_deaths = 1;
    sli.survival.deaths_per_1000_hours = 1000 / sli.survival.sandbox_hours;
  },
  'transfers, delete and pause transitions': ({ sli }) => { delete sli.pause; },
  'completion, clone-init and final checkpoint': ({ proof }) => { delete proof.finalVerified; },
  'every fault': ({ faults }) => { for (const fault of faults) delete fault.resource_audit.status; },
})) {
  test('release PASS requires ' + name, () => {
    const run = passingRelease();
    const score = ({ sli, faults, leaks, duration, release, provenance, proof }) =>
      releaseGate(sli, faults, leaks, duration, release, provenance, proof);
    assert.equal(score(run).status, 'pass');
    strip(run);
    assert.notEqual(score(run).status, 'pass');
  });
}

test('release PASS requires a verified evidence archive', () => {
  const { sli, faults, leaks, duration, release, provenance, proof } = passingRelease();
  assert.equal(releaseGate(sli, faults, leaks, duration, release, provenance, { ...proof, archived: false }).status, 'incomplete');
});

test('guest OOM requires an increase in the guest OOM-kill counter', () => {
  const fault = passingFault('guest-oom');
  fault.injection.oom_kill_delta = 0;
  assert.equal(scoreFault(fault, 2), 'incomplete');
});

test('post-recovery workload failures count in the steady release gate', () => {
  const counters = new SoakCounters();
  const duration = 24 * 3600_000;
  const window = { index: 1, elapsed_start_ms: 5000, sli_end_elapsed_ms: 6000, elapsed_end_ms: 36_000 };
  const add = (event) => counters.add({ ...event, fault: attemptFault(event, [window]) }, duration, []);
  for (let i = 0; i < 2000; i++) {
    if (i < 1000) add({ operation: 'create', outcome: 'ok', elapsed_ms: i, duration_ms: 1 });
    add({ operation: 'exec', ...successfulExec, outcome: 'ok', elapsed_ms: i, duration_ms: 1 });
  }
  for (const operation of ['upload', 'download', 'delete', 'pause', 'resume']) add({
    operation, outcome: 'ok', elapsed_ms: 3000, status: 200, state: operation === 'pause' ? 'paused' : 'running',
  });
  const faults = Object.keys(scenarios).map(passingFault);
  const gate = (provenance = 'clean') => releaseGate(counters.steady.summarize(100 * 3600_000), faults,
    [], duration, true, provenance, passingGateProof);
  assert.equal(gate().status, 'pass');
  assert.equal(gate('dirty').status, 'incomplete');
  assert.ok(gate('dirty').insufficient.includes('clean harness provenance'));
  for (const elapsed_ms of [6100, 6200]) add({ operation: 'exec', outcome: 'failed', elapsed_ms, duration_ms: 1 });
  add({ operation: 'survival', outcome: 'death', elapsed_ms: 6300 });
  assert.equal(gate().status, 'flagged');
  assert.deepEqual(gate().failed, ['exec success', 'sandbox survival']);
});

test('recovery needs three completed probes after restoration and after the last failure', () => {
  const initial = [...probe(1), ...probe(2), ...probe(3), ...probe(4, 'failed'), ...probe(5), ...probe(6)];
  assert.deepEqual(recoveryAfter(initial, 3), { status: 'did-not-recover', round_trip_ms: null });
  const recovered = [...initial, ...probe(7)];
  assert.deepEqual(recoveryAfter(recovered, 3), { status: 'recovered', round_trip_ms: 6 });
  assert.equal(recoveryAfter([...probe(1, 'ok', 'dup'), ...probe(2, 'ok', 'dup'), ...probe(3, 'ok', 'dup')], 0).status,
    'unobserved');
  assert.equal(recoveryAfter(recovered, 3, { eligibleFrom: 6 }).status, 'unobserved');
  assert.equal(recoveryAfter(recovered, 3, { until: 7 }).status, 'did-not-recover');
  assert.equal(recoveryAfter(initial, 3, { budgetObserved: false }).status, 'unobserved');
});

test('cleanup retries and successes do not count toward the recovery streak', () => {
  const events = [
    ...probe(1, 'ok', 'a'), ...probe(2, 'ok', 'b'),
    { operation: 'recovery-probe', phase: 'probe-cleanup', started_ms: 3, time_ms: 4, outcome: 'failed', id: 'c' },
    { operation: 'recovery-probe', phase: 'probe-cleanup', started_ms: 5, time_ms: 6, outcome: 'ok', id: 'c' },
  ];
  assert.equal(recoveryAfter(events, 0).status, 'unobserved');
  const recoveredAfterCleanupNoise = [
    ...probe(1, 'ok', 'a'), ...probe(2, 'ok', 'b'), ...probe(3, 'ok', 'c'),
    { operation: 'recovery-probe', phase: 'probe-cleanup', started_ms: 4, time_ms: 5, outcome: 'failed', id: 'd' },
    { operation: 'recovery-probe', phase: 'probe-cleanup', started_ms: 6, time_ms: 7, outcome: 'ok', id: 'd' },
  ];
  assert.equal(recoveryAfter(recoveredAfterCleanupNoise, 0).status, 'recovered');
});

test('an unverified successful probe breaks the recovery streak', () => {
  const gap = probe(30).at(-1);
  const events = [...probe(10), ...probe(20), gap, ...probe(40)];
  assert.equal(recoveryAfter(events, 0).status, 'unobserved');
  assert.deepEqual(recoveryAfter([...events, ...probe(50), ...probe(60)], 0),
    { status: 'recovered', round_trip_ms: 62 });
});

test('missing attempts, capacity rejection and an incomplete successful streak are unobserved', () => {
  const capacity = (started_ms) => ({ operation: 'recovery-probe', started_ms, time_ms: started_ms + 2, outcome: 'capacity' });
  assert.deepEqual(recoveryAfter([], 1), { status: 'unobserved', round_trip_ms: null, reason: 'no eligible probes' });
  assert.deepEqual(recoveryAfter([capacity(1), capacity(2)], 1),
    { status: 'unobserved', round_trip_ms: null, reason: 'capacity rejected every eligible probe' });
  assert.equal(recoveryAfter([...probe(1), ...probe(2)], 1).status, 'unobserved');
  assert.equal(recoveryAfter([
    ...probe(1, 'ok', 'a'), ...probe(2, 'ok', 'b'),
    { operation: 'recovery-probe', started_ms: 3, time_ms: 4, outcome: 'ok' },
  ], 0).status, 'unobserved');
});

test('recovery and continuity require create and exec to finish in order within the probe', () => {
  const [create, exec, trip] = probe(120);
  const prior = [...probe(100), ...probe(110)];
  assert.equal(recoveryAfter([...prior, create, exec, trip], 100).status, 'recovered');
  assert.equal(freshContinuity([create, exec, trip]).ok, true);
  for (const [name, supporting] of [
    ['create began before restoration', [{ ...create, started_ms: 99 }, exec]],
    ['create began after restoration but before this probe', [{ ...create, started_ms: 119 }, exec]],
    ['exec began before this probe', [create, { ...exec, started_ms: 119 }]],
    ['exec began before create completed', [create, { ...exec, started_ms: 120 }]],
    ['create finished after probe completed', [{ ...create, time_ms: 123 }, exec]],
    ['exec finished after probe completed', [create, { ...exec, time_ms: 123 }]],
    ['exec belongs to a workload lane', [create, { ...exec, role: 'agent' }]],
    ['create belongs to another attempt', [{ ...create, attempt_id: 'other' }, exec]],
    ['exec belongs to another attempt', [create, { ...exec, attempt_id: 'other' }]],
  ]) {
    assert.equal(recoveryAfter([...prior, ...supporting, trip], 100).status, 'unobserved', name);
    assert.equal(freshContinuity([...supporting, trip]).verified_round_trips, 0, name);
  }
  assert.equal(freshContinuity([create, exec, { ...trip, role: 'agent' }]).ok, false);
});

test('a live sample completing out of order preserves the most recent live observation', async () => {
  const vm = { born: 0 };
  const earlier = Promise.withResolvers();
  const later = Promise.withResolvers();
  const first = earlier.promise.then(() => observeSandboxSample(vm, 100, true));
  const second = later.promise.then(() => observeSandboxSample(vm, 200, true));
  later.resolve();
  assert.equal(await second, true);
  earlier.resolve();
  assert.equal(await first, false);
  assert.equal(vm.lastLiveAt, 200);
});

test('partition continuity needs its own completed round trip and records zero create attempts', () => {
  const heartbeat = { operation: 'exec', outcome: 'ok', role: 'agent' };
  const round = probe(5, 'ok', 'probe');
  const capacity = { operation: 'create', outcome: 'capacity', role: recoveryProbeRole,
    error: { details: { scope: 'host' } } };
  assert.deepEqual(freshContinuity([heartbeat]), { ok: false, create_attempts: 0, capacity_rejections: 0,
    capacity_by_scope: {}, verified_round_trips: 0 });
  assert.equal(freshContinuity([heartbeat, ...round]).ok, true);
  assert.equal(freshContinuity([heartbeat, ...round, capacity]).ok, false);
  assert.equal(freshContinuity([{
    operation: 'recovery-probe', outcome: 'ok', phase: 'probe-cleanup', started_ms: 1, time_ms: 2, id: 'x',
  }]).ok, false);
  const blocked = [...round, { operation: 'recovery-probe', outcome: 'failed', phase: 'probe-cleanup',
    role: recoveryProbeRole, started_ms: 8, time_ms: 9, id: 'probe' }];
  assert.equal(freshContinuity(blocked).ok, false);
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
  const commit = { outcome: 'ok', status: 201, state: 'running' };
  const rejected = { outcome: 'failed', status: 500 };
  assert.deepEqual(storageAdmissions('full-state', [commit, rejected]),
    { ok: true, attempts: 2, committed: 1, rejected: 1 });
  assert.equal(storageAdmissions('full-state', []).ok, false);
  assert.equal(storageAdmissions('full-state', [{ outcome: 'failed' }]).ok, false);
});

test('sandbox disk faults need a typed disk rejection and zero admitted creates', () => {
  const disk = { outcome: 'capacity', status: 409, error: { code: 'capacity_exceeded', details: { scope: 'host', resource: 'disk' } } };
  const cpu = { outcome: 'capacity', status: 409, error: { code: 'capacity_exceeded', details: { scope: 'host', resource: 'vCPU' } } };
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

test('upgrade rejects a replaced Firecracker process and a missing rollback', () => {
  const replaced = passingFault('upgrade');
  Object.values(replaced.injection.instances_after)[0].start_ticks++;
  assert.equal(scoreFault(replaced, 2), 'incomplete');
  const untested = passingFault('upgrade');
  untested.injection.rollback.injected = false;
  assert.equal(scoreFault(untested, 2), 'incomplete');
});
