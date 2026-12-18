import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { archiveEvent, archiveHost, archiveLogs, readVerifiedArchive } from './archive.mjs';
import { publicationChecks, verifiedLeases } from './publication.mjs';
import { replaySoak } from './replay.mjs';
import { nodeContinuity, upgradeCommandGaps, upgradeTransitionReplayVersion } from './runtime-evidence.mjs';
import { faultScenario, hostMemoryReplayVersion, nearFullReplayVersion, nodeContinuityCheck, nodeRestartFault,
  plannedLossReplayVersion, scenarios, storageProxyReplayVersion } from './results.mjs';

const duration = 25 * 3_600_000;
const epoch = 1_760_000_000_000;
const sha = (letter) => letter.repeat(64);
const uuid = (n) => '00000000-0000-4000-8000-' + n.toString(16).padStart(12, '0');
const marker = { marker_expected_sha256: sha('a'), marker_observed_sha256: sha('a') };
const probeRole = 'recovery-probe';
const run = uuid(1);
const runtime = { version: 'v1.2.3', commit: 'a'.repeat(40), binary_sha256: sha('b'), artifact_sha256: sha('b'),
  guest_image_sha256: sha('c') };
const trial = { sandbox_id: uuid(2), outcome: 'ok', original_revision: 1, extended_revision: 2,
  extension_acknowledged_ms: epoch + 10, original_expires_ms: epoch + 20, running_observed_ms: epoch + 30,
  extended_expires_ms: epoch + 40, expired_observed_ms: epoch + 50, cleanup_acknowledged: true };
const lease = { run_id: uuid(3), runtime_version: runtime.version, started_unix_ms: epoch, finished_unix_ms: epoch + 60,
  trials: 1, attempts: 1, success: 1, results: [trial] };
const pilot = { version: 'v2.3.4', commit: 'b'.repeat(40), binary_sha256: sha('e'), artifact_sha256: sha('f') };
const metadata = { runtime, pilot, evidence: { soak: 'https://example.test/soak', lease: 'https://example.test/lease' } };

function privateRunnerNetwork() {
  const placement = { region: 'us-east-2', availability_zone: 'us-east-2c', vpc_id: 'vpc-0123456789abcdef0' };
  return { kind: 'ec2-private', runner: { ...placement, instance_id: 'i-0123456789abcdef0' },
    fixture: { ...placement, instance_id: 'i-0123456789abcdef1' },
    endpoint_sha256: sha('9'), tcp_rtt_ms: Array(20).fill(0.75) };
}

function fixture({ upgrading = true, reattaching = upgrading, compatiblePredecessor = upgrading,
  stagedBaseline = false, parkedVmmVictim = false, duration: soakDuration = duration } = {}) {
  let next = 100;
  const bootChanges = [[0, uuid(5)]];
  const serviceNames = ['paperplanes-server', 'paperplanes-node', 'pilot'];
  const pids = Object.fromEntries(serviceNames.map((name, i) => [name, [[0, i + 1]]]));
  const snapshots = new Map();
  const lifetimes = [];
  const events = [];
  const plan = [];
  const warmVm = { sandbox_id: uuid(10), instance_id: uuid(11), internal: true };
  const active = [];
  const runtimeServices = serviceNames.filter((name) => name !== 'pilot');
  const compatibility = { guest_protocol: '1', kernel_sha256: sha('c'), firecracker_version: 'v1.0.0' };
  const previous = { version: 'v1.2.2', commit: 'b'.repeat(40), binary_sha256: sha('a'),
    ...(compatiblePredecessor ? { node_protocol: 'v2-reattach-7', state_schema: 3, compatibility } : { node_protocol: 'v2' }) };
  const publishedAt = '2026-12-12T12:00:00Z';
  const runtimeReleases = { releases: [
    { version: previous.version, draft: stagedBaseline, published_at: stagedBaseline ? null : publishedAt },
    { version: runtime.version, draft: true, published_at: null },
  ], candidate: {
    version: runtime.version, commit: runtime.commit, binary_sha256: runtime.binary_sha256,
    node_protocol: reattaching ? 'v2-reattach-7' : 'v2',
    ...(reattaching && { state_schema: 3, compatibility }),
  }, predecessors: reattaching && !stagedBaseline ? [previous] : [], ...(stagedBaseline && { staged_baseline: previous }) };
  const runtimeBuild = (candidate) => ({
    version: candidate ? runtime.version : 'v1.2.2',
    services: Object.fromEntries(runtimeServices.map((name, index) => [name, {
      pid: index + 1, binary_sha256: candidate ? runtime.binary_sha256 : sha('a'),
      file_id: candidate ? sha('3') : sha('1'), node_protocol: reattaching ? 'v2-reattach-7' : 'v2',
      ...(reattaching && { state_schema: 3 }),
    }])),
  });
  const mark = (at, row, duration_ms = 1) => events.push({
    elapsed_ms: at, observed_elapsed_ms: at + duration_ms, started_ms: epoch + at, time_ms: epoch + at + duration_ms,
    duration_ms, ...row,
  });
  const exec = (vm, at, extra = {}) => mark(at, { operation: 'exec', id: vm.id, role: vm.role,
    phase: 'heartbeat', outcome: 'ok', status: 200, exit_code: 0, ...marker, ...extra });
  const open = (role, at, attempt_id) => {
    const vm = { id: uuid(++next), instance_id: uuid(++next), role, born: at + 1 };
    lifetimes.push(vm);
    mark(at, { operation: 'create', status: 201, outcome: 'ok', state: 'running', role, id: vm.id, attempt_id });
    exec(vm, at + 2, { phase: 'fsync-marker', attempt_id });
    return vm;
  };
  const close = (vm, at) => {
    vm.end = at;
    mark(at, { operation: 'delete', status: 204, outcome: 'ok', id: vm.id, role: vm.role });
  };
  const pause = (vm, at, paused) => mark(at, { operation: paused ? 'pause' : 'resume', status: 200,
    outcome: 'ok', id: vm.id, role: vm.role, state: paused ? 'paused' : 'running' });
  const probe = (at) => {
    const attempt_id = uuid(++next);
    const vm = open(probeRole, at + 1, attempt_id);
    mark(at, { operation: 'recovery-probe', outcome: 'ok', role: vm.role, id: vm.id, attempt_id }, 5);
    close(vm, at + 6);
  };
  const snapshot = (at, fault) => {
    const reference = { sample_id: ++next, at, fault };
    snapshots.set(at, reference);
    return reference.sample_id;
  };
  const warm_sample_id = snapshot(-1);
  const firstBuild = runtimeBuild(!upgrading);
  mark(0, { operation: 'soak', outcome: 'start', run_id: run, time_ms: epoch, warm_sample_id,
    runtime_requested_elapsed_ms: -2, runtime_observed_elapsed_ms: -1,
    runtime_sha256: firstBuild.services['paperplanes-server'].binary_sha256, runtime_build: firstBuild,
    host_helper_sha256: sha('d'), pilot_sha256: pilot.binary_sha256, pilot_build: pilot,
    runner_network: privateRunnerNetwork() });
  mark(100, { operation: 'clone-init', outcome: 'ok' });
  const newLanes = (at) => {
    for (const role of ['ci', 'ci', 'agent', 'agent', 'parked', 'parked']) {
      const vm = open(role, at);
      if (role === 'parked') pause(vm, at + 10, true);
      active.push(vm);
    }
  };
  newLanes(20);

  const faultNames = Object.keys(scenarios).filter((name) => name !== 'upgrade');
  if (upgrading) faultNames.unshift('upgrade');
  let commitAt = 0;
  for (const [offset, name] of faultNames.entries()) {
    const preserving = reattaching && nodeRestartFault(name);
    const spec = faultScenario(name, preserving);
    const index = offset + 1;
    const at = index * 200;
    const t = at * 1000;
    const injection = { applied: true, restored: true, active_from_ms: epoch + t + 1000,
      active_to_ms: epoch + t + 10_000, nearly_full: true, enospc: true, read_only: true, sqlite_io_error: true,
      control_plane_disconnected: true, control_plane_reconnected: true, pressure_observed: true, host_oom_kill_delta: 0,
      observed_offset_ms: 120_000, restored_offset_ms: 0, response_status: 200, exit_code: 137, oom_kill_delta: 1,
      heartbeat_ok: true, notice_observed: true, stock_installer: true, installed: true, before_version: 'v1.2.2',
      after_version: 'v1.2.3', active_sandboxes: active.map(({ id }) => ({ id, state: 'running' })) };
    if (name === 'upgrade') {
      const instances = Object.fromEntries(active.map(({ id, instance_id }, index) =>
        [id, { instance_id, pid: 100 + index, start_ticks: 5 }]));
      const boots = Object.fromEntries(active.map(({ id }) => [id, id]));
      Object.assign(injection, {
        candidate_version: 'v1.2.3', before_sha256: sha('a'), after_sha256: sha('b'), candidate_sha256: sha('b'),
        instances_before: instances, instances_after: instances, rollback_verified: true,
        guest_boot_ids_before: boots, guest_boot_ids_after: boots,
        rollback: { injected: true, exit_code: 2, restored_version: 'v1.2.2', restored_sha256: sha('a'), instances,
          guest_boot_ids: boots },
        forward: { exit_code: 0 },
      });
    }
    plan.push({ at, hold: 10, name, index, ...(spec.hook && { hook_evidence: { verified: true } }) });
    const before_sample_id = snapshot(t - 1000);
    const cohort = active.map(({ id, instance_id, role }) => ({ id, role, instance_id, sha256: sha('a') }));
    const agent = active.find((vm) => vm.role === 'agent');
    const vmmVictim = parkedVmmVictim ? active.find((vm) => vm.role === 'parked') : active[0];
    mark(t, { operation: 'fault', outcome: 'start', name, fault: index });
    mark(t + 100, { operation: 'fault', outcome: 'inject', name, fault: index, before_sample_id, cohort,
      fleet: spec.losesFleet || preserving || name === 'upgrade' ? active.map((vm) => vm.id) : undefined,
      ids: name === 'kill-vmm' ? [vmmVictim.id] : undefined });
    if (spec.service) {
      const pid = pids[spec.service].at(-1)[1];
      mark(t + 50, { operation: 'fault', outcome: 'generation-captured', name, fault: index, service: spec.service,
        unix_ms: epoch + t + 50, pid });
      pids[spec.service].push([t + 2000, pid + 100]);
      const sample_id = snapshot(t + 3_000, index);
      mark(t + 4000, { operation: 'fault', outcome: 'generation-observed', name, fault: index,
        service: spec.service, sample_id, status: 200 });
    }
    if (preserving) {
      for (const vm of active) {
        for (const [when, outcome] of [[t, 'node-probe-before'], [t + 4500, 'node-probe-after']]) {
          mark(when, { operation: 'fault', outcome, name, fault: index, id: vm.id, boot_id: vm.id, status: 200, exit_code: 0 });
        }
      }
    }
    if (name === 'reboot' || name === 'crash-host') {
      const boot_id = uuid(++next);
      bootChanges.push([t + 2_000, boot_id]);
      injection.reset_scheduled_unix_ms = epoch + t + 1500;
      mark(t + 5000, { operation: 'fault', outcome: 'platform-return', name, fault: index, boot_id,
        unix_ms: epoch + t + 5000 });
    }
    if (name === 'crash-host') injection.disks = cohort.map(({ id, sha256 }) =>
      ({ id, sha256, fsck_ok: true, before_runtime_start: true }));
    if (spec.losesFleet) {
      for (const vm of active) vm.end = t + 2000;
      active.length = 0;
    }
    if (name === 'kill-vmm') {
      active.splice(active.indexOf(vmmVictim), 1);
      injection.victim = vmmVictim.id;
      injection.instance_id = vmmVictim.instance_id;
      vmmVictim.end = t + 2000;
    }
    if (spec.losesFleet || name === 'kill-vmm') {
      snapshot(t + 8000, index);
      snapshot(t + 13_000, index);
    }
    if (spec.held || spec.pilot || spec.available) {
      for (const vm of active.filter((vm) => vm.role === 'agent')) exec(vm, t + 2500);
      if (spec.available) probe(t + 3000);
    }
    if (name === 'host-memory-pressure' || name === 'sqlite-fsync') snapshot(t + 2500, index);
    if (spec.storage || name === 'spot-notice') {
      const disk = name === 'near-full-sandboxes' || name === 'full-sandboxes';
      const spot = name === 'spot-notice';
      mark(t + 3000, { operation: 'create', role: probeRole, outcome: disk || spot ? 'capacity' : 'failed',
        status: disk || spot ? 409 : 503,
        error: { code: disk || spot ? 'capacity_exceeded' : 'storage_unavailable',
          details: { scope: 'host', resource: spot ? 'spot interruption' : 'disk' } } });
      exec(agent, t + 3500);
    }
    if (name === 'runner-loss') {
      mark(t + 3000, { operation: 'runner-transport', outcome: 'failed', error: 'fixture transport unavailable' });
      injection.independent_probe = { status: 200, exit_code: 0, sandbox_id: agent.id, sha256: sha('a'),
        started_ms: epoch + t + 2000, finished_ms: epoch + t + 4000 };
    }
    mark(t + 10_500, { operation: 'fault', outcome: 'injection-result', name, fault: index, injection });
    if (name === 'upgrade') {
      commitAt = t + 11_000;
      mark(commitAt, { operation: 'fault', outcome: 'runtime-build', name, fault: index, runtime_build: runtimeBuild(true) });
      for (const vm of active) {
        for (const [when, outcome] of [[t + 49, 'node-probe-before'], [commitAt + 5, 'node-probe-after']]) {
          mark(when, { operation: 'fault', outcome, name, fault: index, id: vm.id, boot_id: vm.id, status: 200, exit_code: 0 });
        }
      }
    }
    for (const offset of [12_000, 13_000, 14_000]) probe(t + offset);
    if (spec.preserve) for (const vm of active.filter((vm) => vm.role !== 'ci')) exec(vm, t + 15_000);
    const initial_sample_id = snapshot(t + 50_000, index);
    const confirmation_sample_id = snapshot(t + 56_000, index);
    mark(t + 57_000, { operation: 'fault', outcome: 'audit-samples', name, fault: index, initial_sample_id, confirmation_sample_id });
    mark(t + 58_000, { operation: 'fault', outcome: 'pass', name, fault: index });
    if (spec.losesFleet) newLanes(t + 59_000);
    if (name === 'kill-vmm') active.push(open('ci', t + 59_000));
  }
  for (let i = 0; i < 1050; i++) {
    const at = 5_000_000 + i * 40;
    const vm = open('ci', at);
    exec(vm, at + 5, { phase: 'test' });
    if (i === 0) {
      mark(at + 7, { operation: 'upload', id: vm.id, role: vm.role, status: 204, outcome: 'ok' });
      mark(at + 9, { operation: 'download', id: vm.id, role: vm.role, status: 200, outcome: 'ok' });
    }
    close(vm, at + 20);
  }
  const last = open('ci', soakDuration - 10_000);
  close(last, soakDuration - 9000);
  for (const vm of active) {
    if (vm.role === 'parked') pause(vm, soakDuration - 3500, false);
    close(vm, soakDuration - 3000);
  }
  for (let at = 0; at < soakDuration; at += 25_000) if (!snapshots.has(at)) snapshot(at);
  const final_sample_id = snapshot(soakDuration + 5000);
  mark(soakDuration + 6000, { operation: 'soak', outcome: 'finish', run_id: run, measured_ms: soakDuration, final_sample_id,
    runtime_requested_elapsed_ms: soakDuration + 5002, runtime_observed_elapsed_ms: soakDuration + 6000,
    runtime_build: runtimeBuild(true), runner_network: privateRunnerNetwork(),
    pilot_sha256: pilot.binary_sha256, pilot_version: pilot.version,
    run_failed: false, run_incomplete: false, terminal: false });

  const host = [...snapshots.values()].sort((a, b) => a.at - b.at).map(({ at, fault, sample_id }) => {
    const running = lifetimes.filter((vm) => vm.born <= at && (vm.end ?? Infinity) > at);
    const instances = [warmVm, ...running.map((vm) => ({ sandbox_id: vm.id, instance_id: vm.instance_id, internal: false }))];
    const sqlite = { quick_check: ['ok'], active: Object.fromEntries(running.map((vm) => [vm.id, {
      created_at_ms: epoch + vm.born, ready: true, state: vm.role === 'parked' ? 'paused' : 'running',
      labels: { 'bench.reliability.run': run, 'bench.reliability.role': vm.role },
    }])) };
    return archiveHost({ elapsed_ms: at < 0 ? null : at, observed_elapsed_ms: at < 0 ? null : at + 1,
      sample_id, fault, services: Object.fromEntries(serviceNames.map((name) => [name, {
        pid: pids[name].findLast(([from]) => from <= at)?.[1] ?? 1, ready: true,
        file_id: (at >= commitAt ? sha('3') : sha('1')),
      }])), runner_unix_ms: epoch + at + 1, unix_ms: epoch + at, diagnostic_monotonic_ms: at,
      boot_id: bootChanges.findLast(([from]) => from <= at)?.[1] ?? uuid(5), sqlite,
      node_diagnostics: { instances, launch_credits: { available_mib: 10, capacity_mib: 10, granted_mib: 0, refill_mib_per_second: 0 } },
      cgroups: Object.fromEntries(instances.map((vm) => [vm.instance_id, [{
        pid: Number.parseInt(vm.instance_id.slice(-8), 16), start_ticks: 5,
      }]])),
      jails: {}, mounts: [], netns: [], host_veths: [], state_mount: { uuid: uuid(6), writable: true, fstype: 'ext4' },
    });
  });
  return { host, events: events.sort((a, b) => a.observed_elapsed_ms - b.observed_elapsed_ms).map(archiveEvent), manifest: {
    evidence_format: 2, replay_version: 1, run_id: run, provenance: 'clean', host_helper_sha256: sha('d'), pilot_build: pilot,
    harness: { revision: 'a'.repeat(40), provenance: 'clean' }, clone_hook_evidence: { verified: true },
    density: { tier: 'agent', knee: { last_pass: 8 }, host: { kernel: 'sha256:' + sha('1'), mount: 'sha256:' + sha('2') },
      runner_network: privateRunnerNetwork() },
    runtime_releases: runtimeReleases,
    options: { release: true, seconds: soakDuration / 1000, fraction: 0.75,
      ...(stagedBaseline && { 'staged-runtime-baseline': `${previous.version}@${previous.commit}:${previous.binary_sha256}` }) },
    fault_plan: plan,
  } };
}

function claims(result, bundle) {
  return { run_id: run, evidence_format: 2, revision: bundle.manifest.harness.revision, provenance: 'clean',
    hooks_verified: true, host: { services: { 'paperplanes-server': { sha256: result.start.runtime_sha256 } }, helper_sha256: sha('d') },
    started_unix_ms: epoch, duration_ms: result.duration, measured_ms: result.duration, slis: result.slis,
    host_interruptions: result.hostInterruptions,
    faults: result.faults, gate: result.gate, final_leaks: result.finalLeaks,
    final_checkpoint: result.final, steady_all_roles_ms: result.proof.roleOverlapMs,
  };
}

const bundle = fixture();
const positive = replaySoak(bundle);
const report = claims(positive, bundle);

test('a complete release bundle replays all fault outcomes and the steady gate', () => {
  assert.equal(positive.gate.status, 'pass', JSON.stringify(positive.gate));
  assert.ok(positive.faults.every(({ status }) => status === 'pass'));
  assert.deepEqual(Object.values(publicationChecks(positive, report, lease, metadata)), [true, true, true, true]);
  assert.equal(positive.runtime.baseline.version, 'v1.2.2');
  assert.equal(positive.runtime.tested.version, runtime.version);
  assert.equal(positive.runtime.tested.binary_sha256, runtime.binary_sha256);
});

test('fault audit freezes CI retirements at the initial snapshot and keeps the 30-second grace', () => {
  const value = structuredClone(bundle);
  value.manifest.replay_version = plannedLossReplayVersion;
  const name = 'kill-server';
  const inject = value.events.find((row) => row.name === name && row.outcome === 'inject');
  const refs = value.events.find((row) => row.name === name && row.outcome === 'audit-samples');
  const initial = value.host.find((row) => row.sample_id === refs.initial_sample_id);
  const confirmation = value.host.find((row) => row.sample_id === refs.confirmation_sample_id);
  // Relative timings from the alpha.17 kill-server audit. The two CI DELETEs
  // returned 204 after the initial sample and before the confirmation sample.
  initial.observed_elapsed_ms = initial.elapsed_ms + 343.354110;
  confirmation.elapsed_ms = initial.elapsed_ms + 5347.049853;
  confirmation.observed_elapsed_ms = confirmation.elapsed_ms + 553.705100;
  const ci = inject.cohort.filter(({ role }) => role === 'ci');
  const deletions = ci.map(({ id, role, instance_id }, index) => {
    assert.ok(initial.sqlite.active[id]);
    delete confirmation.sqlite.active[id];
    delete confirmation.cgroups[instance_id];
    confirmation.node_diagnostics.instances = confirmation.node_diagnostics.instances
      .filter((row) => row.instance_id !== instance_id);
    return archiveEvent({ operation: 'delete', id, role, outcome: 'ok', status: 204,
      elapsed_ms: confirmation.elapsed_ms - [2706.521241, 2374.938039][index],
      duration_ms: [103.500734, 82.698322][index] });
  });
  const setOrder = () => {
    for (const row of deletions) {
      row.observed_elapsed_ms = row.elapsed_ms + row.duration_ms;
      row.started_ms = epoch + row.elapsed_ms;
      row.time_ms = epoch + row.observed_elapsed_ms;
    }
    value.events.sort((a, b) => a.observed_elapsed_ms - b.observed_elapsed_ms);
  };
  value.events.push(...deletions);
  setOrder();
  const result = () => replaySoak(value).faults.find((row) => row.name === name);
  assert.equal(result().status, 'pass');

  // An already-started DELETE is still in scope, even during sample collection.
  deletions[0].elapsed_ms = initial.observed_elapsed_ms - 1;
  setOrder();
  assert.equal(result().status, 'incomplete');
  assert.equal(result().checks.find(({ name }) => name === 'no fault resource leaks').passed, null);
  deletions[0].elapsed_ms = confirmation.elapsed_ms - 29_999;
  setOrder();
  assert.equal(result().status, 'incomplete');
  deletions[0].elapsed_ms -= 1;
  setOrder();
  assert.equal(result().status, 'pass');
});

test('crash-host replay requires disk proof for all CI guests in both pre-fault inventories', () => {
  const value = structuredClone(bundle);
  value.manifest.replay_version = plannedLossReplayVersion;
  const name = 'crash-host';
  const inject = value.events.find((row) => row.name === name && row.outcome === 'inject');
  const observation = value.events.find((row) => row.name === name && row.outcome === 'injection-result');
  const before = value.host.find((row) => row.sample_id === inject.before_sample_id);
  const guest = inject.cohort.find(({ role }) => role === 'ci');
  const disk = observation.injection.disks.find(({ id }) => id === guest.id);
  // Model the service-identity gap with host inventories still available.
  for (const sample of value.host.filter((row) => row.elapsed_ms >= before.elapsed_ms &&
      row.elapsed_ms < inject.elapsed_ms + 15_000)) {
    delete sample.services['paperplanes-node'];
    delete sample.services['paperplanes-server'];
  }
  inject.cohort = inject.cohort.filter(({ id }) => id !== guest.id);
  observation.injection.disks = observation.injection.disks.filter(({ id }) => id !== guest.id);
  const result = () => replaySoak(value).faults.find((row) => row.name === name);
  assert.ok(before.sqlite.active[guest.id]);
  assert.ok(before.node_diagnostics.instances.some(({ sandbox_id }) => sandbox_id === guest.id));
  assert.equal(result().status, 'incomplete');
  assert.ok(replaySoak(value).runtime.gaps.some(([from, to]) => from < inject.elapsed_ms && to > inject.elapsed_ms));
  assert.equal(replaySoak(value).proof.runtimeBuildVerified, false);

  // Cohort completeness comes from SQLite and node, independently of the cgroup roster.
  delete before.cgroups[guest.instance_id];
  assert.equal(result().status, 'incomplete');
  inject.cohort.push(guest);
  assert.equal(result().status, 'incomplete', 'a cohort row alone cannot supply offline disk proof');
  observation.injection.disks.push(disk);
  assert.equal(result().status, 'pass');
  assert.equal(replaySoak(value).proof.runtimeBuildVerified, true);
});

test('memory pressure requires the independent window in v4 and preserves v3 replay', () => {
  const value = structuredClone(bundle);
  const memoryResult = () => replaySoak(value).faults.find((row) => row.name === 'host-memory-pressure');
  const memoryCheck = () => memoryResult().checks.find((row) => row.name === 'host memory was pressured without an OOM kill');
  value.manifest.replay_version = nearFullReplayVersion;
  assert.equal(memoryResult().status, 'pass');
  value.manifest.replay_version = hostMemoryReplayVersion;
  assert.equal(memoryCheck().passed, false);

  const row = value.events.find((event) => event.name === 'host-memory-pressure' && event.outcome === 'injection-result');
  const mib = 1024 * 1024;
  const target = 1920 * mib;
  const start = row.injection.active_from_ms;
  const hold = value.manifest.fault_plan.find((step) => step.name === row.name).hold;
  Object.assign(row.injection, {
    active_to_ms: start + hold * 1000, reserve_bytes: 2048 * mib, target_bytes: target,
    memory_start_sample: 0, memory_oom_kills_before: 2, memory_adjustments: [],
    memory_samples: Array.from({ length: hold * 4 + 1 }, (_, i) =>
      ({ time_ms: start + i * 250, available_bytes: target, oom_kills: 2 })),
  });
  row.injection = archiveEvent(row).injection;
  const hostSample = value.host.find((sample) => sample.unix_ms >= start && sample.unix_ms <= row.injection.active_to_ms);
  assert.ok(hostSample);
  hostSample.memory_kib = { MemAvailable: target / 1024 };
  hostSample.oom_kills = { oom_kill: 2 };
  assert.equal(memoryCheck().passed, true);
  hostSample.oom_kills.oom_kill++;
  assert.equal(memoryCheck().passed, false);
});

test('v5 replays a marked SQLite proxy outage using the independent host stream', () => {
  const value = structuredClone(bundle);
  const step = value.manifest.fault_plan.find(({ name }) => name === 'sqlite-fsync');
  const attempt = value.events.find((row) => row.operation === 'create' && row.elapsed_ms === step.at * 1000 + 3000);
  const sample = value.host.find((row) => row.fault === step.index && row.elapsed_ms === step.at * 1000 + 2500);
  const check = () => replaySoak(value).faults.find(({ name }) => name === step.name).checks
    .find(({ name }) => name === 'create behavior during confirmed storage fault').passed;
  const server = sample.services['paperplanes-server'];
  sample.services['paperplanes-server'] = null;
  sample.state_mount = null;
  attempt.status = 502;
  delete attempt.error;
  attempt.proxy_upstream_unavailable = true;
  assert.equal(archiveEvent(attempt).proxy_upstream_unavailable, true);

  value.manifest.replay_version = hostMemoryReplayVersion;
  assert.equal(check(), false);
  value.manifest.replay_version = storageProxyReplayVersion;
  assert.equal(check(), true);
  sample.services['paperplanes-server'] = server;
  assert.equal(check(), false);
  sample.services['paperplanes-server'] = null;
  delete attempt.proxy_upstream_unavailable;
  assert.equal(check(), false);
});

function addDeadRequest(value, operation, id, at, code = 'sandbox_dead') {
  const { role } = value.events.find((row) => row.operation === 'create' && row.id === id);
  value.events.push(archiveEvent({ operation, id, role, status: 410, outcome: 'failed',
    ...(operation === 'exec' && { phase: 'heartbeat' }),
    error: { code, message: 'sandbox VM exited' }, elapsed_ms: at, duration_ms: 1.5,
    observed_elapsed_ms: at + 1.5, started_ms: epoch + at, time_ms: epoch + at + 1.5 }));
}

test('v6 attributes the parked victim’s two typed 410s after kill-vmm recovery to the exact loss', () => {
  const value = fixture({ parkedVmmVictim: true });
  const { injection, sli_end_elapsed_ms: cutoff } = replaySoak(value).faults.find(({ name }) => name === 'kill-vmm');
  addDeadRequest(value, 'resume', injection.victim, cutoff + 868);
  addDeadRequest(value, 'pause', injection.victim, cutoff + 870);
  addDeadRequest(value, 'exec', injection.victim, cutoff + 872);
  addDeadRequest(value, 'download', injection.victim, cutoff + 874);
  value.manifest.replay_version = storageProxyReplayVersion;
  assert.deepEqual(replaySoak(value).gate.failed.filter((name) => ['pause', 'resume'].includes(name)), ['pause', 'resume']);

  value.manifest.replay_version = plannedLossReplayVersion;
  const replay = replaySoak(value);
  assert.ok(replay.gate && !replay.gate.failed.some((name) => ['pause', 'resume'].includes(name)));
  assert.equal(replay.slis.steady.pause.failed, 0);
  assert.equal(replay.slis.steady.resume.failed, 0);
  assert.equal(replay.slis.steady.exec.failed, 0);
  assert.equal(replay.slis.steady.file_transfer.failed, 0);
});

test('v6 rejects a premature 410, the wrong sandbox, and an untyped 410', () => {
  const base = fixture({ parkedVmmVictim: true });
  const step = base.events.find((row) => row.name === 'kill-vmm' && row.outcome === 'inject');
  const { injection, sli_end_elapsed_ms: cutoff } = replaySoak(base).faults.find(({ name }) => name === 'kill-vmm');
  const neighbor = step.cohort.find(({ id, role }) => id !== injection.victim && role === 'parked').id;
  for (const [id, at, code] of [[injection.victim, step.elapsed_ms - 10, 'sandbox_dead'],
    [neighbor, cutoff - 2, 'sandbox_dead'], [injection.victim, cutoff + 868, 'runtime_error']]) {
    const value = structuredClone(base);
    value.manifest.replay_version = plannedLossReplayVersion;
    addDeadRequest(value, 'pause', id, at, code);
    addDeadRequest(value, 'upload', id, at, code);
    const replayed = replaySoak(value);
    assert.ok(replayed.gate?.failed.includes('pause'), `${id} at ${at} with ${code}`);
    assert.equal(replayed.slis.steady.file_transfer.failed, 1, `${id} at ${at} with ${code}`);
  }
});

test('v6 credits typed 410s for proven fleet losses and rejects them for reattached guests', () => {
  const value = fixture({ upgrading: false });
  for (const name of ['kill-node', 'restart-node', 'reboot', 'crash-host']) {
    const dispatch = value.events.find((row) => row.name === name && row.outcome === 'inject');
    const fault = replaySoak(value).faults.find((row) => row.name === name);
    const victim = dispatch.cohort.find(({ role }) => role === 'parked').id;
    addDeadRequest(value, 'resume', victim, fault.sli_end_elapsed_ms + 868);
  }
  value.manifest.replay_version = plannedLossReplayVersion;
  const replay = replaySoak(value);
  assert.equal(replay.slis?.steady.resume.failed, 0);
  assert.equal(replay.slis.all.resume.failed, 4);
  const preserving = fixture();
  const dispatch = preserving.events.find((row) => row.name === 'kill-node' && row.outcome === 'inject');
  const { sli_end_elapsed_ms: cutoff } = replaySoak(preserving).faults.find((row) => row.name === 'kill-node');
  preserving.manifest.replay_version = plannedLossReplayVersion;
  addDeadRequest(preserving, 'resume', dispatch.cohort.find(({ role }) => role === 'parked').id, cutoff + 868);
  assert.ok(replaySoak(preserving).gate?.failed.includes('resume'));
});

test('publication replays qualified density and soak network evidence', () => {
  for (const [phase, mutate] of Object.entries({
    'WAN density': (density) => { density.tcp_rtt_ms.fill(40); },
    'missing density evidence': (density) => { delete density.tcp_rtt_ms; },
    'missing soak evidence': (_, start) => { delete start.runner_network; },
    'different soak runner': (_, start) => { start.runner_network.runner.instance_id = 'i-0123456789abcdef2'; },
    'finish RTT above bound': (_, __, finish) => { finish.runner_network.tcp_rtt_ms.fill(6); },
    'different fixture endpoint': (_, __, finish) => { finish.runner_network.endpoint_sha256 = sha('0'); },
  })) {
    const value = structuredClone(bundle);
    mutate(value.manifest.density.runner_network,
      value.events.find((row) => row.operation === 'soak' && row.outcome === 'start'),
      value.events.find((row) => row.operation === 'soak' && row.outcome === 'finish'));
    const replayed = replaySoak(value);
    assert.ok(replayed.gate.insufficient.includes('qualified in-region runner'), phase);
    assert.equal(publicationChecks(replayed, claims(replayed, value), lease, metadata).replay, false, phase);
  }
});

test('a compatible attested predecessor requires its upgrade even on an otherwise passing candidate-only soak', () => {
  const candidateOnly = fixture({ upgrading: false, reattaching: true, compatiblePredecessor: true });
  const replayed = replaySoak(candidateOnly);
  assert.ok(replayed.faults.every(({ status }) => status === 'pass'));
  assert.deepEqual(replayed.gate.insufficient, ['upgrade']);
  const incompatible = fixture({ upgrading: false, reattaching: true, compatiblePredecessor: false });
  assert.equal(replaySoak(incompatible).gate.status, 'pass');
  incompatible.manifest.runtime_releases.predecessors = [];
  assert.ok(replaySoak(incompatible).gate.insufficient.includes('upgrade'));
});

test('missing runtime identities cannot supply the candidate measurement window', () => {
  const copy = structuredClone(bundle);
  for (const row of copy.host.filter(({ elapsed_ms }) => elapsed_ms > 3_600_000 && elapsed_ms < duration - 3_600_000)) {
    for (const service of ['paperplanes-node', 'paperplanes-server']) row.services[service] = { ready: false };
  }
  const replayed = replaySoak(copy);
  assert.ok(replayed.gate.insufficient.includes('verified runtime build'));
  assert.ok(replayed.gate.insufficient.includes('24 hours of soak'));
  assert.ok(replayed.gate.insufficient.includes('100 sandbox-hours'));
});

test('identity observations cover the successor at completion, including slow requests', () => {
  const at = 6_000_000;
  for (const delay of [14_000, 36_000]) {
    const copy = structuredClone(bundle);
    const sample = copy.host.find((row) => row.elapsed_ms === at + 25_000);
    sample.elapsed_ms = at + 35_000;
    sample.observed_elapsed_ms = sample.elapsed_ms + delay;
    const replayed = replaySoak(copy);
    assert.equal(replayed.runtime.covered, false, `request latency ${delay}`);
    assert.ok(replayed.runtime.gaps.some(([from, to]) => from === at && to >= sample.observed_elapsed_ms));
    assert.ok(replayed.runtime.measuredMs < positive.runtime.measuredMs);
    assert.ok(replayed.slis.steady.survival.sandbox_hours < positive.slis.steady.survival.sandbox_hours);
  }
});

test('an observation completing after the measured window can reveal a gap inside it', () => {
  const copy = structuredClone(bundle);
  const at = duration - 32_000;
  const previous = copy.host.find((row) => row.elapsed_ms === duration - 25_000);
  previous.elapsed_ms = at;
  previous.observed_elapsed_ms = at + 1;
  const sample_id = Math.max(...copy.host.map((row) => row.sample_id)) + 1;
  copy.host.splice(-1, 0, { ...previous, sample_id, elapsed_ms: duration - 5000, observed_elapsed_ms: duration + 4000 });
  const replayed = replaySoak(copy);
  assert.equal(replayed.runtime.covered, false);
  assert.deepEqual(replayed.runtime.gaps.at(-1), [at, duration]);
});

test('real identity observations close the finish edge across a 45-second gap', () => {
  const copy = structuredClone(bundle);
  const prior = copy.host.find((row) => row.elapsed_ms === duration - 25_000);
  prior.elapsed_ms = duration - 34_000;
  prior.observed_elapsed_ms = prior.elapsed_ms + 1;
  const final = copy.host.at(-1);
  final.elapsed_ms = duration + 10_999;
  final.observed_elapsed_ms = duration + 11_000;
  const finish = copy.events.find((row) => row.operation === 'soak' && row.outcome === 'finish');
  Object.assign(finish, { elapsed_ms: duration + 14_000, observed_elapsed_ms: duration + 14_001,
    runtime_requested_elapsed_ms: duration + 12_000, runtime_observed_elapsed_ms: duration + 13_000 });
  const replayed = replaySoak(copy);
  assert.equal(replayed.runtime.covered, false);
  assert.deepEqual(replayed.runtime.gaps.at(-1), [prior.elapsed_ms, duration]);
});

test('successor identity coverage begins at the request, so a 64-second first gap is visible', () => {
  const copy = structuredClone(bundle);
  const observed = copy.events.find((row) => row.name === 'upgrade' && row.outcome === 'runtime-build');
  observed.observed_elapsed_ms = observed.elapsed_ms + 29_500;
  const resumed = observed.elapsed_ms + 64_000;
  for (const sample of copy.host.filter((row) => row.elapsed_ms > observed.observed_elapsed_ms && row.elapsed_ms < resumed - 1)) {
    for (const name of ['paperplanes-node', 'paperplanes-server']) sample.services[name] = { ready: false };
  }
  const sample = copy.host.find((row) => row.elapsed_ms === resumed);
  assert.ok(sample);
  sample.elapsed_ms = resumed - 1;
  sample.observed_elapsed_ms = resumed;
  const replayed = replaySoak(copy);
  assert.equal(replayed.runtime.covered, false);
  assert.deepEqual(replayed.runtime.gaps[0], [observed.observed_elapsed_ms, resumed]);
});

test('a 45-second upgrade exec gap fails even with preserved boots and sentinel heartbeats', () => {
  const copy = structuredClone(bundle);
  const dispatch = copy.events.find((row) => row.name === 'upgrade' && row.outcome === 'inject');
  const before = copy.events.find((row) => row.name === 'upgrade' && row.outcome === 'node-probe-before');
  assert.equal(before.elapsed_ms + before.duration_ms, dispatch.elapsed_ms - 50);
  const after = copy.events.find((row) => row.name === 'upgrade' && row.outcome === 'node-probe-after' && row.id === before.id);
  after.elapsed_ms = dispatch.elapsed_ms + 45_000;
  after.observed_elapsed_ms = after.elapsed_ms + after.duration_ms;
  const fault = replaySoak(copy).faults.find(({ name }) => name === 'upgrade');
  assert.equal(fault.status, 'fail');
  assert.equal(fault.checks.find(({ name }) => name === nodeContinuityCheck)?.passed, false);
});

test('upgrade replay requires a successful intervening exec on every guest and reports both transitions', async (t) => {
  const copy = structuredClone(bundle);
  copy.manifest.replay_version = upgradeTransitionReplayVersion;
  const { injection } = copy.events.find((row) => row.name === 'upgrade' && row.outcome === 'injection-result');
  Object.assign(injection.rollback, { started_monotonic_ms: 1000, finished_monotonic_ms: 17_000 });
  Object.assign(injection.forward, { started_monotonic_ms: 17_500, finished_monotonic_ms: 32_000 });
  injection.upgrade_probes = Object.fromEntries(Object.entries(injection.guest_boot_ids_before).map(([id, boot_id]) =>
    [id, [900, 17_100, 32_100].map((requested_ms) => ({ requested_ms, completed_ms: requested_ms + 10, boot_id }))]));
  const pass = replaySoak(copy);
  assert.equal(pass.gate.status, 'pass');
  const [first] = pass.faults.find(({ name }) => name === 'upgrade').checks.find(({ name }) => name === nodeContinuityCheck).evidence;
  assert.equal(first.rollback_command_gap_ms, 16_210);
  assert.equal(first.forward_command_gap_ms, 15_010);
  const pub = publisher(t);
  const genuine = { ...claims(pass, copy), raw_evidence: await pub.writeBundle(copy) };
  const { output, status, stderr } = pub.render(genuine, 'upgrade-transitions');
  assert.equal(status, 0, stderr);
  assert.match(output, /Release evidence \*\*accepted\*\*/);
  assert.ok(output.includes('| rollback | 16000.0 ms | 16210.0 ms |'));
  assert.ok(output.includes('| forward | 14500.0 ms | 15010.0 ms |'));
  Object.values(injection.upgrade_probes)[0].splice(1, 1);
  const failed = replaySoak(copy).faults.find(({ name }) => name === 'upgrade');
  assert.equal(failed.status, 'fail');
  assert.equal(failed.checks.find(({ name }) => name === nodeContinuityCheck).passed, false);
});

test('separate upgrade transitions can pass even when the full bookend exceeds 30 seconds', () => {
  const id = uuid(500);
  const boot_id = uuid(501);
  const injection = {
    rollback: { started_monotonic_ms: 1000, finished_monotonic_ms: 17_000 },
    forward: { started_monotonic_ms: 17_500, finished_monotonic_ms: 32_000 },
    guest_boot_ids_before: { [id]: boot_id },
    upgrade_probes: { [id]: [900, 17_100, 32_100].map((requested_ms) =>
      ({ requested_ms, completed_ms: requested_ms + 10, boot_id })) },
  };
  assert.deepEqual(upgradeCommandGaps(injection, [id], 30_000)?.get(id),
    { rollback_command_gap_ms: 16_210, forward_command_gap_ms: 15_010 });
  const [before, after] = [injection.upgrade_probes[id][0], injection.upgrade_probes[id][2]];
  assert.ok(after.completed_ms - before.requested_ms > 30_000);
  injection.upgrade_probes[id].splice(1, 1);
  assert.equal(upgradeCommandGaps(injection, [id], 30_000), undefined);
});

test('the exec gap includes the earlier request at and beyond the 30-second boundary', () => {
  const id = uuid(50);
  const instance_id = uuid(51);
  const boot_id = uuid(52);
  const snapshot = { boot_id: uuid(53), elapsed_ms: 0,
    node_diagnostics: { instances: [{ sandbox_id: id, instance_id }] },
    cgroups: { [instance_id]: [{ pid: 7, start_ticks: 9 }] }, sqlite: { active: { [id]: { state: 'running' } } } };
  const before = { id, outcome: 'node-probe-before', elapsed_ms: 1, duration_ms: 8000, boot_id, status: 200, exit_code: 0 };
  for (const gap of [30_000, 30_001, 37_000]) {
    const after = { ...before, outcome: 'node-probe-after', elapsed_ms: gap, duration_ms: 1 };
    const evidence = nodeContinuity({ fleet: [id], before: snapshot, after: snapshot, samples: [],
      probes: [before, after], losses: [], dispatch: 8100, ready: 8200, end: 40_000, limit: 30_000 });
    assert.equal(evidence?.[0].command_gap_ms, gap === 30_000 ? gap : undefined, `${gap} ms from request to completion`);
  }
});

test('a sandbox acknowledged after the cohort sample must be included before fault dispatch', () => {
  for (const name of ['kill-node', 'restart-node', 'upgrade']) {
    const copy = structuredClone(bundle);
    const inject = copy.events.find((row) => row.name === name && row.outcome === 'inject');
    const at = inject.elapsed_ms - 50;
    copy.events.push(archiveEvent({ operation: 'create', state: 'running', outcome: 'ok', status: 201,
      role: 'ci', id: uuid(9999), elapsed_ms: at, observed_elapsed_ms: at + 1, duration_ms: 1,
      started_ms: epoch + at, time_ms: epoch + at + 1 }));
    const replayed = replaySoak(copy);
    assert.notEqual(replayed.faults.find((fault) => fault.name === name).status, 'pass', name);
  }
});

test('a post-dispatch DELETE 404 cannot erase a pre-dispatch acknowledgement', () => {
  for (const name of ['kill-node', 'restart-node', 'upgrade']) {
    const copy = structuredClone(bundle);
    const inject = copy.events.find((row) => row.name === name && row.outcome === 'inject');
    const at = inject.elapsed_ms - 50;
    const id = uuid(9999);
    const event = (elapsed_ms, row) => archiveEvent({ id, role: 'ci', elapsed_ms, observed_elapsed_ms: elapsed_ms + 1,
      duration_ms: 1, started_ms: epoch + elapsed_ms, time_ms: epoch + elapsed_ms + 1, ...row });
    const created = event(at, { operation: 'create', state: 'running', outcome: 'ok', status: 201 });
    const missing = event(at + 60, { operation: 'delete', outcome: 'absent', status: 404 });
    copy.events.push(created, missing);
    const fault = replaySoak(copy).faults.find((entry) => entry.name === name);
    assert.equal(fault.checks.find((check) => check.name === 'pre-fault sandbox cohort complete')?.passed, false, name);
    copy.events.pop();
    copy.events.push(event(at + 25, { operation: 'delete', outcome: 'ok', status: 204 }));
    const retired = replaySoak(copy).faults.find((entry) => entry.name === name);
    assert.equal(retired.status, 'pass', name);
  }
});

test('an included sandbox returning DELETE 404 after dispatch counts as lost', () => {
  for (const name of ['kill-node', 'restart-node', 'upgrade']) {
    const copy = structuredClone(bundle);
    const inject = copy.events.find((row) => row.name === name && row.outcome === 'inject');
    const { id, role } = inject.cohort.find((row) => row.role === 'ci');
    const elapsed_ms = inject.elapsed_ms + 50;
    for (const operation of ['delete', 'exec']) {
      copy.events.push(archiveEvent({ operation, id, role, outcome: operation === 'delete' ? 'absent' : 'failed',
        status: 404, elapsed_ms, observed_elapsed_ms: elapsed_ms + 1, duration_ms: 1,
        started_ms: epoch + elapsed_ms, time_ms: epoch + elapsed_ms + 1 }));
      const fault = replaySoak(copy).faults.find((entry) => entry.name === name);
      assert.equal(fault.checks.find((check) => check.name === 'pre-fault sandbox cohort complete')?.passed, true, name);
      assert.equal(fault.status, 'fail', `${name} ${operation}`);
      copy.events.pop();
    }
  }
});

test('a reattaching upgrade rejects a guest reboot during either installer attempt', () => {
  for (const phase of ['rollback', 'forward']) {
    const copy = structuredClone(bundle);
    const { injection } = copy.events.find((row) => row.name === 'upgrade' && row.outcome === 'injection-result');
    const boots = Object.fromEntries(injection.active_sandboxes.map(({ id }) => [id, id]));
    injection.guest_boot_ids_before = { ...boots };
    injection.rollback.guest_boot_ids = { ...boots };
    injection.guest_boot_ids_after = { ...boots };
    const [{ id }] = injection.active_sandboxes;
    const changed = phase === 'rollback' ? injection.rollback.guest_boot_ids : injection.guest_boot_ids_after;
    changed[id] = uuid(9999);
    assert.notEqual(replaySoak(copy).faults.find(({ name }) => name === 'upgrade').status, 'pass', phase);
  }
});

test('node faults require preserved processes, identical guest boots and bounded command gaps for reattaching runtimes', () => {
  for (const fault of positive.faults.filter(({ name }) => nodeRestartFault(name))) {
    assert.equal(fault.preserves_node, true);
    assert.equal(fault.checks.find(({ name }) => name === nodeContinuityCheck).passed, true);
  }
  for (const alter of [
    (copy, post) => { post.boot_id = uuid(9999); },
    (copy, post) => { post.elapsed_ms += 30_000; },
    (copy, post) => { post.exit_code = 1; },
    (copy, post) => {
      const sample = copy.host.find((row) => row.fault === post.fault && row.elapsed_ms > post.elapsed_ms);
      const instance = sample.node_diagnostics.instances.find((vm) => vm.sandbox_id === post.id).instance_id;
      sample.cgroups[instance][0].start_ticks++;
    },
    (copy, post) => {
      const sample = copy.host.find((row) => row.fault === post.fault && row.elapsed_ms > post.elapsed_ms);
      delete sample.sqlite.active[post.id];
    },
  ]) {
    const copy = structuredClone(bundle);
    alter(copy, copy.events.find((row) => row.name === 'restart-node' && row.outcome === 'node-probe-after'));
    const replayed = replaySoak(copy);
    assert.equal(replayed.faults.find(({ name }) => name === 'restart-node').status, 'fail');
    assert.equal(replayed.gate.status, 'flagged');
  }
});

test('node faults on a discarding runtime still require the old fleet to disappear', () => {
  const legacy = fixture({ upgrading: false });
  const replayed = replaySoak(legacy);
  assert.equal(replayed.gate.status, 'pass');
  for (const fault of replayed.faults.filter(({ name }) => nodeRestartFault(name))) {
    assert.equal(fault.preserves_node, undefined);
    assert.equal(fault.checks.find(({ name }) => name === 'pre-fault sandbox VMMs gone').passed, true);
  }
  const injected = legacy.events.find((row) => row.name === 'kill-node' && row.outcome === 'inject');
  const before = legacy.host.find((sample) => sample.sample_id === injected.before_sample_id);
  const audit = legacy.events.find((row) => row.name === 'kill-node' && row.outcome === 'audit-samples');
  const after = legacy.host.find((sample) => sample.sample_id === audit.initial_sample_id);
  const old = before.node_diagnostics.instances.find((row) => !row.internal);
  after.cgroups[old.instance_id] = before.cgroups[old.instance_id];
  assert.notEqual(replaySoak(legacy).faults.find(({ name }) => name === 'kill-node').status, 'pass');
});

test('publication rejects a different successor, a mid-soak executable swap, and a changed finish build', () => {
  for (const alter of [
    (copy) => { copy.events.find((row) => row.outcome === 'runtime-build')
      .runtime_build.services['paperplanes-node'].binary_sha256 = sha('d'); },
    (copy) => { copy.host.find((row) => row.elapsed_ms > 900_000)
      .services['paperplanes-server'].file_id = sha('d'); },
    (copy) => { copy.events.find((row) => row.operation === 'soak' && row.outcome === 'finish')
      .runtime_build.services['paperplanes-server'].binary_sha256 = sha('d'); },
  ]) {
    const copy = structuredClone(bundle);
    alter(copy);
    const replayed = replaySoak(copy);
    assert.equal(replayed.runtime, undefined);
    assert.equal(publicationChecks(replayed, report, lease, metadata).artifacts, false);
    assert.notEqual(replayed.gate.status, 'pass');
  }
  const source = { ...runtime, version: positive.runtime.baseline.version, binary_sha256: positive.runtime.baseline.binary_sha256,
    artifact_sha256: positive.runtime.baseline.binary_sha256 };
  assert.equal(publicationChecks(positive, report, lease, { ...metadata, runtime: source }).artifacts, false);
});

test('the successor needs a full 24-hour measured window even when the total soak reaches 24 hours', () => {
  const short = fixture({ duration: 24 * 3_600_000 });
  const replayed = replaySoak(short);
  assert.ok(replayed.runtime.measuredMs < replayed.duration);
  assert.ok(replayed.slis.steady.survival.sandbox_hours >= 100);
  assert.deepEqual(replayed.gate.insufficient, ['24 hours of soak']);
  assert.equal(publicationChecks(replayed, claims(replayed, short), lease, metadata).replay, false);
});

for (const [name, strip] of Object.entries({
  archive: (value) => { value.replayed.duration = 0; },
  replay: (value) => { value.report.slis.steady.exec.success--; },
  leases: (value) => { delete value.lease.results[0].running_observed_ms; },
  artifacts: (value) => { value.metadata.pilot.binary_sha256 = sha('0'); },
})) {
  test('publication PASS requires ' + name, () => {
    const value = { replayed: structuredClone(positive), report: structuredClone(report), lease: structuredClone(lease), metadata: structuredClone(metadata) };
    strip(value);
    const checks = publicationChecks(value.replayed, value.report, value.lease, value.metadata);
    assert.equal(checks[name], false);
    assert.ok(!Object.values(checks).every(Boolean));
  });
}

test('replay rejects an empty or mismatched schedule, truncated observations, and orphan mounts', () => {
  const noPlan = { ...bundle, manifest: { ...bundle.manifest, fault_plan: [] } };
  assert.equal(replaySoak(noPlan).gate, undefined);
  const badSchedule = structuredClone(bundle.manifest);
  badSchedule.fault_plan[0].name = 'kill-server';
  assert.equal(replaySoak({ ...bundle, manifest: badSchedule }).gate, undefined);
  assert.equal(replaySoak({ ...bundle, events: [] }).gate, undefined);
  assert.equal(replaySoak({ ...bundle, host: [] }).gate, undefined);
  assert.equal(replaySoak({ ...bundle, host: bundle.host.filter((row) => row.elapsed_ms < duration / 2) }).gate, undefined);
  const host = bundle.host.slice();
  host[host.length - 1] = { ...host.at(-1), mounts: [{ pid: 1, instance_id: uuid(42) }] };
  const orphan = replaySoak({ ...bundle, host });
  assert.equal(orphan.gate.status, 'flagged');
  assert.deepEqual(orphan.finalLeaks, ['untracked mounts ' + uuid(42)]);
});

test('replay rejects a fault that started before its scheduled time', () => {
  const manifest = structuredClone(bundle.manifest);
  manifest.fault_plan[0].at += 1;
  assert.equal(replaySoak({ ...bundle, manifest }).gate, undefined);
});

test('hosted lease evidence requires expiry after its extended cutoff', () => {
  const early = structuredClone(lease);
  early.results[0].expired_observed_ms = early.results[0].extended_expires_ms - 1;
  assert.equal(verifiedLeases(early, runtime.version, positive), false);
});

test('hosted lease evidence must match the release and verified soak window', () => {
  assert.equal(verifiedLeases({ ...lease, runtime_version: 'v1.2.2' }, runtime.version, positive), false);
  const day = 24 * 3_600_000;
  for (const shift of [-2 * day, 3 * day]) {
    const shifted = structuredClone(lease);
    shifted.started_unix_ms += shift;
    shifted.finished_unix_ms += shift;
    for (const field of Object.keys(shifted.results[0]).filter((key) => key.endsWith('_ms'))) {
      shifted.results[0][field] += shift;
    }
    assert.equal(verifiedLeases(shifted, runtime.version, positive), false);
  }
  const outsideReceipt = { ...lease, started_unix_ms: trial.extension_acknowledged_ms + 1 };
  assert.equal(verifiedLeases(outsideReceipt, runtime.version, positive), false);
});

function publisher(t) {
  const dir = mkdtempSync(join(tmpdir(), 'paperplanes-publisher-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  for (const [name, value] of [['meta.json', metadata], ['lease.json', lease]]) {
    writeFileSync(join(dir, name), JSON.stringify(value));
  }
  return {
    dir,
    async writeBundle({ manifest, events, host }) {
      writeFileSync(join(dir, 'run-inputs.json'), JSON.stringify(manifest));
      for (const [name, data] of [['events', events], ['host', host]]) {
        writeFileSync(join(dir, name + '.jsonl'), data.map((row) => JSON.stringify(row) + '\n').join(''));
      }
      return archiveLogs(dir);
    },
    render(destination, label, args = []) {
      writeFileSync(join(dir, 'soak.json'), JSON.stringify(destination));
      const script = fileURLToPath(new URL('./report.mjs', import.meta.url));
      const output = join(dir, label);
      const command = spawnSync(process.execPath, [script, '--version', runtime.version, '--metadata', join(dir, 'meta.json'),
        '--soak', join(dir, 'soak.json'), '--lease', join(dir, 'lease.json'), '--output-dir', output, ...args], { encoding: 'utf8' });
      const path = join(output, runtime.version + '.md');
      return { status: command.status, stderr: command.stderr, output: existsSync(path) ? readFileSync(path, 'utf8') : '' };
    },
  };
}

test('upgrade credential paths replay and injected token-like fields invalidate the archive', async (t) => {
  const pub = publisher(t);
  const supplied = structuredClone(bundle);
  const upgrade = supplied.manifest.fault_plan.find((fault) => fault.name === 'upgrade');
  const credentialPath = '/etc/paperplanes-bench/credentials/operate';
  upgrade.hook_evidence = { verified: true, operate_token_file: credentialPath };
  const admitted = { ...report, raw_evidence: await pub.writeBundle(supplied) };
  const archive = await readVerifiedArchive(pub.dir, admitted);
  assert.equal(archive.manifest.fault_plan.find((fault) => fault.name === 'upgrade').hook_evidence.operate_token_file,
    credentialPath);
  assert.equal(replaySoak(archive).gate.status, 'pass');

  for (const hook_evidence of [
    { verified: true, operate_token_file: 'Bearer opaque-fixture-token' },
    { verified: true, operate_token_file: credentialPath, operate_token: 'opaque-fixture-token' },
  ]) {
    upgrade.hook_evidence = hook_evidence;
    assert.equal(replaySoak(supplied).proof.hooksVerified, false);
    const forged = { ...report, raw_evidence: await pub.writeBundle(supplied) };
    assert.equal(await readVerifiedArchive(pub.dir, forged), undefined);
  }
});

test('publisher accepts verified streams and rejects matching empty gzip claims with an orphan mount', async (t) => {
  const pub = publisher(t);
  const positiveFiles = await pub.writeBundle(bundle);
  assert.match(pub.render({ ...report, raw_evidence: positiveFiles }, 'positive').output, /Release evidence \*\*accepted\*\*/);
  const forged = { ...report, final_checkpoint: {
    ...report.final_checkpoint, mounts: [{ pid: 1, instance_id: uuid(42) }],
  } };
  const emptyFiles = await pub.writeBundle({ manifest: { ...bundle.manifest, fault_plan: [] }, events: [], host: [] });
  const { output } = pub.render({ ...forged, raw_evidence: emptyFiles }, 'forged');
  assert.match(output, /Release evidence \*\*pending\*\*/);
  assert.doesNotMatch(output, /Release evidence \*\*accepted\*\*/);
});

test('a manifest and matching report cannot relabel the run ID in the archived observations', async (t) => {
  const pub = publisher(t);
  const relabeled = { ...bundle, manifest: { ...bundle.manifest, run_id: uuid(5000) } };
  assert.equal(replaySoak(relabeled).gate, undefined);
  const raw_evidence = await pub.writeBundle(relabeled);
  const forged = { ...report, run_id: relabeled.manifest.run_id, raw_evidence };
  assert.ok(!(await readVerifiedArchive(pub.dir, forged)), 'archive reader must reject a relabeled run');
  assert.match(pub.render(forged, 'relabeled').output, /Release evidence \*\*pending\*\*/);
});

test('accepted reports label release metadata that the soak cannot verify', async (t) => {
  const pub = publisher(t);
  const genuine = { ...report, raw_evidence: await pub.writeBundle(bundle) };
  const declared = {
    ...metadata,
    runtime: { ...runtime, guest_image_sha256: sha('2') },
    pilot: { ...pilot, version: 'v2.0.0', commit: '3'.repeat(40), artifact_sha256: sha('4') },
  };
  writeFileSync(join(pub.dir, 'meta.json'), JSON.stringify(declared));

  const { status, stderr, output } = pub.render(genuine, 'declared-identity');
  assert.equal(status, 0, stderr);
  assert.match(output, /Release evidence \*\*accepted\*\*/);
  const rows = output.split('\n');
  for (const [field, value] of [
    ['Runtime version and commit', `${runtime.version} · ${runtime.commit}`],
    ['Guest image SHA-256 (declared)', declared.runtime.guest_image_sha256],
    ['Pilot version and commit (declared)', `${declared.pilot.version} · ${declared.pilot.commit}`],
    ['Pilot release archive SHA-256 (declared)', declared.pilot.artifact_sha256],
    ['Installed runtime SHA-256', positive.runtime.tested.binary_sha256],
    ['Runtime release binary SHA-256', positive.runtime.tested.binary_sha256],
    ['Upgrade source', `published release ${positive.runtime.baseline.version}`],
    ['Upgrade source commit', positive.runtime.baseline.commit],
    ['Upgrade source binary SHA-256', positive.runtime.baseline.binary_sha256],
    ['Installed Pilot SHA-256', positive.start.pilot_sha256],
  ]) {
    const row = `| ${field} | ${value} |`;
    assert.ok(rows.includes(row), row);
  }
});

test('the accepted report identifies a verified staged upgrade source and its exact artifact', async (t) => {
  const pub = publisher(t);
  const staged = fixture({ stagedBaseline: true });
  const replayed = replaySoak(staged);
  assert.equal(replayed.gate.status, 'pass');
  assert.equal(replayed.runtime.stagedBaseline, true);
  const genuine = { ...claims(replayed, staged), raw_evidence: await pub.writeBundle(staged) };
  const { output, status, stderr } = pub.render(genuine, 'staged-upgrade');
  assert.equal(status, 0, stderr);
  assert.match(output, /Release evidence \*\*accepted\*\*/);
  const rows = output.split('\n');
  const { baseline } = replayed.runtime;
  assert.ok(rows.includes(`| Upgrade source | staged draft ${baseline.version} (no published compatible predecessor) |`));
  assert.ok(rows.includes(`| Upgrade source commit | ${baseline.commit} |`));
  assert.ok(rows.includes(`| Upgrade source binary SHA-256 | ${baseline.binary_sha256} |`));
  staged.manifest.options['staged-runtime-baseline'] = `${baseline.version}@${baseline.commit}:${sha('9')}`;
  const invalid = { ...genuine, raw_evidence: await pub.writeBundle(staged) };
  assert.match(pub.render(invalid, 'staged-upgrade-with-wrong-digest').output, /Release evidence \*\*pending\*\*/);
});

test('verified paired reports satisfy the exact runtime and Pilot release workflow lines', async (t) => {
  const pub = publisher(t);
  const genuine = { ...report, raw_evidence: await pub.writeBundle(bundle) };
  const pilotDir = join(pub.dir, 'pilot');

  const rendered = pub.render(genuine, 'runtime', ['--pilot-output-dir', pilotDir]);
  assert.equal(rendered.status, 0, rendered.stderr);
  const pilotReport = readFileSync(join(pilotDir, pilot.version + '.md'), 'utf8');
  for (const [component, release, body] of [['runtime', runtime, rendered.output], ['pilot', pilot, pilotReport]]) {
    const lines = body.split('\n');
    assert.ok(lines.includes(`<!-- paperplanes-reliability ${component} ${release.version} accepted -->`));
    assert.ok(lines.includes(`<!-- tested-artifact ${release.commit} ${release.artifact_sha256} -->`));
  }
});

test('a swapped Pilot archive digest or commit leaves the Pilot report pending', async (t) => {
  const pub = publisher(t);
  const genuine = { ...report, raw_evidence: await pub.writeBundle(bundle) };
  for (const [field, value] of [['artifact_sha256', sha('4')], ['commit', '3'.repeat(40)]]) {
    const declaredPilot = { ...pilot, [field]: value };
    writeFileSync(join(pub.dir, 'meta.json'), JSON.stringify({ ...metadata, pilot: declaredPilot }));
    const pilotDir = join(pub.dir, 'pilot-' + field);
    const rendered = pub.render(genuine, 'runtime-' + field, ['--pilot-output-dir', pilotDir]);
    assert.equal(rendered.status, 0, rendered.stderr);
    assert.match(rendered.output, /<!-- paperplanes-reliability runtime v1\.2\.3 accepted -->/);
    const pilotReport = readFileSync(join(pilotDir, pilot.version + '.md'), 'utf8');
    assert.ok(pilotReport.split('\n').includes(`<!-- paperplanes-reliability pilot ${pilot.version} pending -->`));
    assert.doesNotMatch(pilotReport, /<!-- tested-artifact /);
    assert.ok(pilotReport.includes(`| Pilot version and commit (declared) | ${pilot.version} · ${declaredPilot.commit} |`));
    assert.ok(pilotReport.includes(`| Pilot release archive SHA-256 (declared) | ${declaredPilot.artifact_sha256} |`));
  }
});

test('Pilot build replay requires agreement in the manifest and both soak boundaries', () => {
  assert.deepEqual(positive.pilotBuild, pilot);
  for (const alter of [
    (copy) => { delete copy.manifest.pilot_build; },
    (copy) => { copy.manifest.pilot_build = { ...pilot, artifact_sha256: sha('4') }; },
    (copy) => { copy.events.find((row) => row.operation === 'soak' && row.outcome === 'finish').pilot_sha256 = sha('4'); },
  ]) {
    const copy = structuredClone(bundle);
    alter(copy);
    const replayed = replaySoak(copy);
    assert.equal(replayed.gate.status, 'pass');
    assert.equal(replayed.pilotBuild, undefined);
  }
});

test('accepted reports keep local evidence digests fixed when declared links are swapped', async (t) => {
  const pub = publisher(t);
  const raw_evidence = await pub.writeBundle(bundle);
  const genuine = { ...report, raw_evidence };
  const baseline = pub.render(genuine, 'original-links');
  const evidence = { soak: metadata.evidence.lease, lease: metadata.evidence.soak };
  writeFileSync(join(pub.dir, 'meta.json'), JSON.stringify({ ...metadata, evidence }));

  const swapped = pub.render(genuine, 'swapped-links');
  assert.equal(baseline.status, 0, baseline.stderr);
  assert.equal(swapped.status, 0, swapped.stderr);
  assert.match(swapped.output, /Release evidence \*\*accepted\*\*/);
  const originalLinks = `- Declared evidence links [soak](${metadata.evidence.soak}) · [lease](${metadata.evidence.lease})`;
  const swappedLinks = `- Declared evidence links [soak](${evidence.soak}) · [lease](${evidence.lease})`;
  assert.ok(swapped.output.split('\n').includes(swappedLinks));
  assert.equal(swapped.output, baseline.output.replace(originalLinks, swappedLinks));
  const rows = swapped.output.split('\n');
  assert.ok(rows.includes('- **SHA-256 of local evidence used for verification**'));
  for (const kind of ['inputs', 'events', 'host']) {
    assert.ok(rows.includes(`  - \`${raw_evidence[kind]}\` \`${raw_evidence[kind + '_sha256']}\``));
  }
  const leaseHash = createHash('sha256').update(readFileSync(join(pub.dir, 'lease.json'))).digest('hex');
  assert.ok(rows.includes(`  - Hosted lease report \`${leaseHash}\``));
});

test('accepted output ignores forged report measurement fields and uses the observation archive', async (t) => {
  const pub = publisher(t);
  const genuine = { ...report, raw_evidence: await pub.writeBundle(bundle) };
  const baseline = pub.render(genuine, 'baseline');
  assert.equal(baseline.status, 0, baseline.stderr);
  assert.match(baseline.output, /Release evidence \*\*accepted\*\*/);
  const pilotSli = positive.faults.find(({ name }) => name === 'pilot-loss').offline_sli;
  assert.ok(pilotSli.attempts > 0);
  assert.ok(baseline.output.includes(pilotSli.success + '/' + pilotSli.attempts + ' (100.000%)'));
  assert.ok(baseline.output.includes(bundle.manifest.density.host.kernel));
  assert.ok(baseline.output.includes(bundle.manifest.density.host.mount));
  assert.match(baseline.output, /agent \u00b7 6 concurrent lanes/);
  assert.match(baseline.output, /8 last pass \u00b7 75\.000%/);
  assert.match(baseline.output, /## Host interruptions \(2\)/);
  assert.match(baseline.output, /Workload phases/);
  assert.match(baseline.output, /test 1050/);

  for (const [label, alter] of Object.entries({
    continuity: (value) => {
      value.faults.find(({ name }) => name === 'pilot-loss').offline_sli = {
        attempts: 99999, success: 99999, success_rate: 1, sentinels: 99999, verified_sentinels: 99999,
      };
    },
    kernel: (value) => { value.host.kernel = 'forged-kernel'; },
    mount: (value) => { value.host.mount = 'forged-volume'; },
    profile: (value) => { value.host.profile = { id: 'forged-profile' }; },
    target: (value) => { value.target = 99999; },
    knee: (value) => { value.knee = { last_pass: 99999 }; },
    fraction: (value) => { value.fraction_actual = 999.99; },
    network: (value) => {
      value.runner_network = { start: { ...privateRunnerNetwork(), tcp_rtt_ms: Array(20).fill(4) } };
    },
    failedChecks: (value) => { value.faults[0].checks.push({ name: 'forged-check', passed: false }); },
    interruptions: (value) => {
      value.host_interruptions.push({ cause: 'forged-interruption', affected_operations: { exec: 99999 } });
    },
  })) {
    const forged = structuredClone(genuine);
    alter(forged);
    assert.equal(pub.render(forged, label).output, baseline.output, label);
  }
  const alternate = join(pub.dir, 'alternate-exec.jsonl');
  writeFileSync(alternate, bundle.events.map((row) =>
    JSON.stringify(row.operation === 'exec' && row.phase === 'test' ? { ...row, phase: 'install' } : row)).join('\n'));
  assert.equal(pub.render(genuine, 'alternate-exec', ['--exec-events', alternate]).output, baseline.output);

  writeFileSync(join(pub.dir, 'meta.json'), JSON.stringify({ ...metadata, spend_usd: 99999,
    notes: ['forged-note'], exec_workload: 'forged-workload' }));
  assert.equal(pub.render(genuine, 'unverified-context').output, baseline.output);

  const originalLeaseHash = createHash('sha256').update(JSON.stringify(lease)).digest('hex');
  const modifiedLease = JSON.stringify({ ...lease, success_rate: 99999 });
  writeFileSync(join(pub.dir, 'lease.json'), modifiedLease);
  const modifiedLeaseHash = createHash('sha256').update(modifiedLease).digest('hex');
  assert.equal(pub.render(genuine, 'unverified-lease-claim').output,
    baseline.output.replace(originalLeaseHash, modifiedLeaseHash));
});

test('accepted documents reject unverified supplemental fault repeats and interrupted soaks', async (t) => {
  const pub = publisher(t);
  const genuine = { ...report, raw_evidence: await pub.writeBundle(bundle) };
  const supplemental = join(pub.dir, 'unverified.json');
  const prior = { ...report, run_id: uuid(5000), host: { ...report.host, kernel: bundle.manifest.density.host.kernel },
    host_interruptions: [{ terminal: true, cause: 'forged-interruption', affected_operations: { exec: 99999 } }] };
  writeFileSync(supplemental, JSON.stringify(prior));
  for (const flag of ['fault-retry', 'interrupted-soak']) {
    const denied = pub.render(genuine, flag, ['--' + flag, supplemental]);
    assert.equal(denied.status, 1);
    assert.match(denied.stderr, /supplemental runs/);
    assert.equal(denied.output, '');
  }
});
