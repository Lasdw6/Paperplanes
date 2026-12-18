import { isDeepStrictEqual } from 'node:util';
import { sameRunnerNetwork } from '../density/runner-network.mjs';
import { verifiedHookManifest } from './archive.mjs';
import { compareResourceSamples, resourceFindings } from './audit.mjs';
import { rebootInterruption, rebootTiming } from './interruptions.mjs';
import { defaultCommandGapMs, measuredRuntimeAttempt, nodeContinuity, preservesNode, runtimeIdentity, runtimePhases,
  upgradeCommandGaps, upgradeTransitionReplayVersion } from './runtime-evidence.mjs';
import { releasePredecessor } from './runtime-releases.mjs';
import { attemptFault, checkCredits, confirmedHostMemoryPressure, confirmedNearFull, crashSnapshotFleet, evidenceFormat, exposure, finishSandboxDelete, leftovers, missingInventories,
  faultScenario, hostMemoryReplayVersion, nearFullReplayVersion, nodeContinuityCheck, nodeRestartFault, observeSandboxSample, offlineSli, plannedLossReplayVersion, preFaultLosses, recoveryAfter, recoveryProbeRole, releaseGate, scenarios, scoreFault,
  simultaneousRoleExposure, SoakCounters, storageAdmissions, storageProxyReplayVersion, storageProxySamples, unexpectedNeighborDeaths, unattributedNetwork,
  untrackedFindings, verifiedExec, verifySandboxLive } from './results.mjs';

const sampleMs = 5_000;
const graceMs = 30_000;
const knownFault = (name) => Object.hasOwn(scenarios, name);
const completeAt = (row) => row.elapsed_ms + (row.duration_ms ?? 0);
const only = (rows, match) => {
  const found = rows.filter(match);
  return found.length === 1 ? found[0] : undefined;
};
const validTime = (value) => Number.isFinite(value) && value >= 0;
const serviceOutageFaults = new Set(['kill-node', 'restart-node', 'kill-server', 'restart-server',
  'reboot', 'crash-host', 'sqlite-read-only', 'sqlite-fsync']);
const acknowledged = (row) => row.operation === 'create' && row.outcome === 'ok' &&
  row.status === 201 && row.state === 'running' && typeof row.id === 'string';
const snapshotInstance = (sample, id) => sample.node_diagnostics?.instances?.find((row) => row.sandbox_id === id)?.instance_id;
const present = (sample, id, instance) => !!sample.cgroups?.[snapshotInstance(sample, id) ?? instance ?? id]?.length;

function schedule(events, plan, duration, runtime) {
  if (!Array.isArray(plan) || !plan.length) return;
  const stages = new Set(['start', 'inject', 'pass', 'fail', 'incomplete', 'interrupted']);
  const lifecycle = events.filter((row) => row.operation === 'fault' && stages.has(row.outcome));
  const terminal = new Set(['pass', 'fail', 'incomplete', 'interrupted']);
  if (lifecycle.length !== 3 * plan.length || events.some((row) => row.operation === 'fault' &&
      plan[row.fault - 1]?.name !== row.name)) return;
  const scheduled = [];
  for (const [offset, entry] of plan.entries()) {
    const { name, index, at, hold } = entry;
    if (!knownFault(name) || index !== offset + 1 || !Number.isSafeInteger(at) ||
        at <= (plan[offset - 1]?.at ?? 0) || at * 1000 >= duration || !Number.isSafeInteger(hold) ||
        hold < 5 || hold > 120 || (scenarios[name].hook && !entry.hook_evidence?.verified)) return;
    const rows = events.filter((row) => row.operation === 'fault' && row.fault === index);
    if (rows.some((row) => row.name !== name)) return;
    const start = only(rows, (row) => row.outcome === 'start');
    const inject = only(rows, (row) => row.outcome === 'inject');
    const end = only(rows, (row) => terminal.has(row.outcome));
    if (!start || !inject || !end || !(start.elapsed_ms >= at * 1000 - 1 &&
        inject.elapsed_ms >= start.elapsed_ms && end.elapsed_ms > inject.elapsed_ms &&
        end.elapsed_ms <= duration && (!offset || start.elapsed_ms >= scheduled[offset - 1].end.elapsed_ms))) return;
    const preserving = nodeRestartFault(name) && preservesNode(runtime);
    scheduled.push({ ...entry, start, inject, end, rows, preserving, spec: faultScenario(name, preserving),
      elapsed_start_ms: inject.elapsed_ms, elapsed_end_ms: end.elapsed_ms });
    if (name === 'upgrade') runtime = runtimeIdentity(only(rows, (row) => row.outcome === 'runtime-build')?.runtime_build);
  }
  return scheduled;
}

function coveringStreams(events, samples, start, finish, duration, resets) {
  if (!start || !finish || start.elapsed_ms !== 0 || !validTime(start.time_ms) ||
      finish.measured_ms !== duration || finish.elapsed_ms < duration || finish.time_ms < start.time_ms + duration - 1000) return false;
  const workload = events.filter((row) => acknowledged(row) && row.role !== recoveryProbeRole && row.role !== 'pairing');
  if (!workload.some((row) => row.elapsed_ms >= 0 && row.elapsed_ms < 300_000) ||
      !workload.some((row) => row.elapsed_ms >= duration - 300_000 && row.elapsed_ms < duration)) return false;
  const observed = samples.filter((sample) => validTime(sample.elapsed_ms))
    .map((sample) => sample.elapsed_ms).sort((a, b) => a - b);
  if (observed.length < 2 || observed.at(-1) < duration) return false;
  return observed.every((at, index) => exposure(index ? observed[index - 1] : 0, Math.min(at, duration), resets).steady <= 35_000);
}

function identities(samples) {
  const networks = {};
  for (const sample of samples) {
    for (const row of sample.node_diagnostics?.instances ?? []) {
      networks[row.sandbox_id] = { ...networks[row.sandbox_id],
        ...sample.jails?.[row.instance_id]?.network, instance_id: row.instance_id };
    }
  }
  return networks;
}

function lifecycle(events, samples, scheduled) {
  const machines = new Map();
  const live = new Set();
  const survival = [];
  const deletes = new Map();
  const plannedLosses = new Map();
  const timeline = [];
  for (const event of events) {
    if (event.operation === 'delete' && event.id) {
      if (!deletes.has(event.id)) deletes.set(event.id, []);
      deletes.get(event.id).push(event);
    }
    if (validTime(event.observed_elapsed_ms)) timeline.push({ at: event.observed_elapsed_ms, event });
  }
  for (const sample of samples) {
    if (validTime(sample.observed_elapsed_ms) && validTime(sample.elapsed_ms)) {
      timeline.push({ at: sample.observed_elapsed_ms, sample });
    }
  }
  timeline.sort((a, b) => a.at - b.at);
  for (const { sample, event, at } of timeline) {
    if (sample) {
      for (const vm of live) {
        const instance = snapshotInstance(sample, vm.id) ?? vm.instance;
        const seen = present(sample, vm.id, instance);
        if (!observeSandboxSample(vm, sample.elapsed_ms, seen)) continue;
        vm.instance = instance;
        if (seen) {
          vm.present = true;
          continue;
        }
        if (!(vm.present || (sample.node_diagnostics && sample.sqlite?.active)) ||
            sample.elapsed_ms < (vm.lastLiveAt ?? vm.born)) continue;
        vm.missing ??= { at: sample.elapsed_ms };
        if (sample.elapsed_ms - vm.missing.at < sampleMs) continue;
        const fault = scheduled.find((row) => vm.missing.at >= row.elapsed_start_ms && vm.missing.at < row.elapsed_end_ms);
        const injection = fault?.rows.find((row) => row.outcome === 'injection-result')?.injection;
        const victim = injection?.victim;
        const planned = victim === vm.id || (fault?.spec.losesFleet && fault.inject.fleet?.includes(vm.id));
        const retiring = deletes.get(vm.id)?.some((row) => row.elapsed_ms <= vm.missing.at);
        if (planned && !retiring && injection?.applied === true && vm.born <= fault.elapsed_start_ms &&
            (fault.spec.losesFleet || (fault.name === 'kill-vmm' && fault.inject.ids?.includes(vm.id)))) {
          plannedLosses.set(vm.id, { index: fault.index, elapsed_start_ms: fault.elapsed_start_ms });
        }
        vm.end = vm.missing.at;
        live.delete(vm);
        survival.push({ operation: 'survival', elapsed_ms: vm.end, observed_elapsed_ms: at, id: vm.id, role: vm.role,
          outcome: retiring ? 'retired' : planned ? 'planned-loss' : 'death' });
      }
    } else if (acknowledged(event) && !machines.has(event.id)) {
      const vm = { id: event.id, role: event.role, born: at, pauses: [] };
      machines.set(event.id, vm);
      live.add(vm);
    } else if (event.id) {
      const vm = machines.get(event.id);
      if (!vm) continue;
      if (verifiedExec(event, evidenceFormat)) {
        verifySandboxLive(vm, at);
        if (event.phase === 'fsync-marker') vm.marker = event.marker_expected_sha256;
      }
      if (event.operation === 'pause' && event.outcome === 'ok' && event.status === 200 && event.state === 'paused') {
        vm.pauses.push([at, Infinity]);
      } else if (event.operation === 'resume' && vm.pauses.at(-1)?.[1] === Infinity) {
        vm.pauses.at(-1)[1] = event.elapsed_ms;
      } else if (event.operation === 'delete' && [204, 404].includes(event.status)) {
        finishSandboxDelete(vm, event.status, event.elapsed_ms);
        live.delete(vm);
      }
    }
  }
  return { machines, survival, deletes, plannedLosses };
}

function replayAudit({ current, started, recovered, first, second, deletes, networks, known, duration, runId }) {
  if (!first || !second || first.fault !== current.index || second.fault !== current.index ||
      first.elapsed_ms < recovered + graceMs || second.elapsed_ms < first.observed_elapsed_ms + sampleMs - 5 ||
      second.observed_elapsed_ms > duration || missingInventories(first).length || missingInventories(second).length) {
    return { status: 'incomplete' };
  }
  // Live audit membership is fixed when the initial sample is observed. A
  // subsequent DELETE can extend the grace for an existing member, but cannot add one.
  const cutoff = first.observed_elapsed_ms;
  const created = known.filter((row) => row.role === recoveryProbeRole && row.elapsed_ms >= current.elapsed_start_ms &&
    completeAt(row) <= cutoff).map((row) => row.id);
  const retired = [...deletes].filter(([, calls]) => calls.some((row) => row.elapsed_ms <= cutoff &&
    completeAt(row) >= started)).map(([id]) => id);
  const victim = current.rows.find((row) => row.outcome === 'injection-result')?.injection?.victim;
  const lost = current.spec.losesFleet ? current.inject.fleet ?? [] : [];
  const ids = new Set([...lost, ...created, ...retired, ...(victim ? [victim] : [])]);
  const context = { ids, networks,
    owned: { runId, known: new Set(known.filter((row) => completeAt(row) <= second.elapsed_ms).map((row) => row.id)),
      minUnacknowledgedAgeMs: graceMs } };
  const possible = resourceFindings(first, context);
  if (possible.some(({ id }) => ids.has(id) && deletes.get(id)?.some((row) => row.elapsed_ms <= second.observed_elapsed_ms &&
      (completeAt(row) > second.elapsed_ms || row.elapsed_ms + graceMs > second.elapsed_ms)))) return { status: 'incomplete' };
  return compareResourceSamples(possible, second, context);
}

function replayFault(current, context) {
  const { events, samples, byId, known, machines, survival, deletes, networks, duration, runId, commandGapMs, replayVersion } = context;
  const { name, index, inject, start, end, rows, spec, preserving, elapsed_start_ms, elapsed_end_ms } = current;
  const observation = only(rows, (row) => row.outcome === 'injection-result');
  const references = only(rows, (row) => row.outcome === 'audit-samples');
  const before = byId.get(inject.before_sample_id);
  const first = byId.get(references?.initial_sample_id);
  const second = byId.get(references?.confirmation_sample_id);
  const cohort = inject.cohort;
  const fault = { name, index, elapsed_start_ms, elapsed_end_ms, checks: [],
    ...(preserving && { preserves_node: true }),
    fleet_before_injection: inject.fleet, before: cohort?.map((row) => row.id), vmm_targets: inject.ids,
    injection: observation?.injection };
  const check = (name, evidence, passed = true) => fault.checks.push({ name, evidence, passed });
  const finish = () => ({ ...fault, status: scoreFault(fault, evidenceFormat) });
  if (!Array.isArray(cohort) || !before || !first || !second || !observation ||
      observation.elapsed_ms < elapsed_start_ms || observation.elapsed_ms > first.elapsed_ms ||
      before.observed_elapsed_ms > elapsed_start_ms || second.observed_elapsed_ms > elapsed_end_ms) return finish();
  const injected = fault.injection;
  const boot = only(rows, (row) => row.outcome === 'platform-return');
  const faultEvents = events.filter((row) => row.operation !== 'survival' &&
    completeAt(row) >= elapsed_start_ms && row.elapsed_ms < elapsed_end_ms);
  const sinceSeed = new Map();
  for (const row of events) {
    if (completeAt(row) > elapsed_start_ms) continue;
    if (row.phase === 'fsync-marker' && verifiedExec(row, evidenceFormat)) sinceSeed.set(row.id, row.marker_expected_sha256);
  }
  if (cohort.some((vm) => !machines.has(vm.id) || vm.sha256 !== sinceSeed.get(vm.id) ||
      machines.get(vm.id).role !== vm.role)) return finish();
  const deathsAt = new Map(survival.map((row) => [row.id, row.observed_elapsed_ms]));
  const removedBefore = (id, cutoff) => deletes.get(id)?.some((row) => [204, 404].includes(row.status) &&
    row.observed_elapsed_ms <= cutoff) || deathsAt.get(id) <= cutoff;
  let committed;
  if (preserving || name === 'upgrade') {
    const captured = preserving ? inject.fleet : injected?.active_sandboxes?.map(({ id }) => id);
    committed = new Set(known.filter((row) => completeAt(row) <= elapsed_start_ms &&
      !removedBefore(row.id, elapsed_start_ms)).map(({ id }) => id));
    const complete = Array.isArray(captured) && captured.length > 0 && captured.length === committed.size &&
      new Set(captured).size === captured.length && captured.every((id) => committed.has(id));
    check('pre-fault sandbox cohort complete', undefined, complete);
    if (!complete) return finish();
  }
  if (name === 'crash-host') {
    const fleet = crashSnapshotFleet(before);
    const recorded = new Map(cohort.map(({ id, instance_id }) => [id, instance_id]));
    if (!fleet?.size || fleet.size !== cohort.length || recorded.size !== cohort.length ||
        [...fleet].some(([id, instance]) => recorded.get(id) !== instance)) return finish();
  }
  if (spec.losesFleet && (!Array.isArray(inject.fleet) || cohort.some((vm) => !inject.fleet.includes(vm.id)) ||
      known.some((row) => row.role !== recoveryProbeRole && row.role !== 'pairing' &&
        completeAt(row) <= elapsed_start_ms && completeAt(row) <= duration &&
        (nodeRestartFault(name) ? !removedBefore(row.id, start.elapsed_ms) : (machines.get(row.id)?.end ?? Infinity) >= start.elapsed_ms) &&
        !inject.fleet.includes(row.id)))) return finish();
  if (!injected || injected.observation_error || injected.restored === false) return finish();
  check('fault applied', undefined, injected.applied === true);
  let origin = injected.restored_unix_ms ?? injected.active_to_ms ?? injected.active_from_ms ?? inject.time_ms;
  if (name === 'reboot' || name === 'crash-host') {
    const verified = boot && boot.boot_id !== before.boot_id && first.boot_id === boot.boot_id &&
      boot.unix_ms >= (injected.reset_scheduled_unix_ms ?? inject.time_ms);
    if (!verified) return finish();
    origin = boot.unix_ms;
    fault.boot_transition = { old_boot_id: before.boot_id, new_boot_id: boot.boot_id };
    check('host boot ID changed');
  }
  let eligible = origin;
  if (spec.service) {
    const baseline = only(rows, (row) => row.outcome === 'generation-captured');
    const observed = only(rows, (row) => row.outcome === 'generation-observed');
    const replacement = byId.get(observed?.sample_id);
    const process = replacement?.services?.[spec.service];
    if (!baseline || !observed || !replacement || baseline.service !== spec.service ||
        observed.service !== spec.service || observed.status !== 200 || process?.ready !== true ||
        replacement.fault !== index || replacement.elapsed_ms < elapsed_start_ms ||
        replacement.observed_elapsed_ms > observed.elapsed_ms || observed.time_ms < replacement.runner_unix_ms ||
        (injected.old_pid !== undefined && injected.old_pid !== baseline.pid)) return finish();
    fault.generation_before = baseline;
    fault.generation = { service: spec.service, old_pid: baseline.pid, new_pid: process.pid, ready: true,
      before_elapsed_ms: baseline.elapsed_ms, after_elapsed_ms: replacement.elapsed_ms,
      observed_unix_ms: observed.time_ms, observed_elapsed_ms: observed.elapsed_ms };
    check('service process replaced', fault.generation);
    eligible = Math.max(origin, observed.time_ms);
  }
  fault.recovery = recoveryAfter(faultEvents, origin, { format: evidenceFormat, eligibleFrom: eligible,
    until: origin + spec.max_ms, budgetObserved: end.time_ms >= origin + spec.max_ms, includeProof: true });
  if (fault.recovery.status !== 'recovered') {
    check('three fresh create and exec round trips', fault.recovery, fault.recovery.status === 'unobserved' ? null : false);
    return finish();
  }
  fault.sli_end_elapsed_ms = fault.recovery.completed_elapsed_ms;
  fault.recovery_ms = spec.available ? 0 : fault.recovery.round_trip_ms;
  if (boot) fault.reboot_timing = rebootTiming(injected.reset_scheduled_unix_ms ?? inject.time_ms, origin, fault.recovery_ms);
  check('three fresh create and exec round trips', fault.recovery);
  const during = faultEvents.filter((row) => row.started_ms >= injected.active_from_ms && row.time_ms <= injected.active_to_ms);
  const agents = cohort.filter((vm) => vm.role === 'agent').map((vm) => vm.id);
  const sentinels = cohort.filter((vm) => ['agent', 'parked'].includes(vm.role) && vm.id !== injected.victim &&
    ((machines.get(vm.id)?.end ?? Infinity) >= first.elapsed_ms ||
      survival.some((event) => event.id === vm.id && event.outcome === 'death' &&
        event.elapsed_ms >= elapsed_start_ms && event.elapsed_ms < first.elapsed_ms)));
  const successorObserved = name === 'upgrade' ? only(rows, (row) => row.outcome === 'runtime-build')?.time_ms : origin;
  fault.sentinel_heartbeats = faultEvents.filter((row) => row.phase === 'heartbeat' && verifiedExec(row, evidenceFormat) &&
    row.started_ms >= Math.max(origin, successorObserved) && sentinels.some((vm) => vm.id === row.id));
  if (spec.preserve) check('surviving sentinels preserved', sentinels.map((vm) => vm.id),
    sentinels.length > 0 && sentinels.every((vm) => present(first, vm.id, networks[vm.id]?.instance_id) &&
      first.sqlite?.active?.[vm.id]));
  fault.interval_continuity = { sentinels: agents, events: during };
  if (spec.storage) {
    fault.storage_admissions = during.filter((row) => row.operation === 'create');
    fault.state_mount_outages = samples.filter((sample) => sample.fault === index && sample.state_mount?.writable !== true &&
      !sample.services?.['paperplanes-server']).map((sample) => ({ unix_ms: sample.unix_ms, mount: sample.state_mount }));
    const apiOffline = fault.state_mount_outages.some((sample) => sample.unix_ms >= injected.active_from_ms &&
      sample.unix_ms <= injected.active_to_ms);
    if (replayVersion >= storageProxyReplayVersion && ['sqlite-fsync', 'sqlite-read-only'].includes(name)) {
      fault.storage_proxy_samples = storageProxySamples(injected, samples.filter((sample) => sample.fault === index));
    }
    check('create behavior during confirmed storage fault', undefined,
      storageAdmissions(name, fault.storage_admissions, apiOffline, fault.storage_proxy_samples).ok);
    check('existing guest service or verified state-mount outage', { api_offline: apiOffline,
      guest_exec: during.find((row) => fault.before.includes(row.id) && verifiedExec(row, evidenceFormat)) });
  }
  if (spec.losesFleet) {
    check('pre-fault sandbox VMMs gone', inject.fleet.map((id) => ({
      sandbox_id: id, present: present(first, id, networks[id]?.instance_id),
    })));
    check('warm pool repopulated', first.node_diagnostics?.instances.find((vm) => vm.internal &&
      first.cgroups?.[vm.instance_id]?.length)?.instance_id);
  }
  const losses = committed && preFaultLosses(committed, [...faultEvents, ...survival.filter((row) =>
    row.observed_elapsed_ms >= elapsed_start_ms && row.observed_elapsed_ms < elapsed_end_ms)]);
  if (preserving || name === 'upgrade') {
    const ready = preserving ? fault.generation.observed_elapsed_ms : only(rows, (row) => row.outcome === 'runtime-build')?.observed_elapsed_ms;
    const useTransitions = name === 'upgrade' && replayVersion >= upgradeTransitionReplayVersion;
    const upgradeGaps = useTransitions ? upgradeCommandGaps(injected, [...committed], commandGapMs) : undefined;
    const evidence = (!useTransitions || upgradeGaps) && Number.isFinite(ready) && ready >= elapsed_start_ms && nodeContinuity({ fleet: [...committed], before,
      after: first, samples, probes: rows, dispatch: elapsed_start_ms, ready, end: elapsed_end_ms, limit: commandGapMs,
      losses, upgradeGaps });
    check(nodeContinuityCheck, evidence, Boolean(evidence) && (preserving || evidence.every(({ id, boot_id }) =>
      injected.guest_boot_ids_before?.[id] === boot_id)));
  }
  if (name === 'crash-host') check('offline disk integrity before node cleanup', cohort.map(({ id, sha256 }) => ({ id, sha256 })));
  if (name === 'sqlite-fsync' || name === 'crash-host') {
    check('same writable state filesystem recovered', { before: before.state_mount, after: first.state_mount });
  }
  if (name === 'kill-vmm') {
    check('selected VMM gone', injected.victim, cohort.some((vm) => vm.id === injected.victim) &&
      !present(first, injected.victim, injected.instance_id));
    fault.unexpected_deaths = unexpectedNeighborDeaths(survival.filter((row) =>
      row.elapsed_ms >= elapsed_start_ms && row.elapsed_ms < elapsed_end_ms), injected.victim);
    check('no unexpected non-victim deaths', fault.unexpected_deaths);
  }
  if (name === 'runner-loss') {
    check('runner lost transport during partition', during.filter((row) => row.operation === 'runner-transport'));
    check('independent data-plane probe remained available', {
      expected_sha256: cohort.find((vm) => vm.role === 'agent' && vm.id === injected.independent_probe?.sandbox_id)?.sha256,
    });
  }
  if (name === 'spot-notice') check('new creates receive the Spot drain reason', during.filter((row) => row.operation === 'create'));
  if (name === 'upgrade' && !injected.active_sandboxes?.some((vm) => vm.state === 'running' &&
    committed.has(vm.id))) return finish();
  fault.resource_audit = replayAudit({ current, started: start.elapsed_ms, recovered: fault.sli_end_elapsed_ms,
    first, second, deletes, networks, known, duration, runId });
  fault.leaks = fault.resource_audit.leaks ?? null;
  check('no fault resource leaks', fault.resource_audit, fault.resource_audit.status === 'complete' ? fault.leaks.length === 0 : null);
  const credits = checkCredits(before, first);
  check('launch disk credit balance', credits, credits.ok);
  check('SQLite quick_check', first.sqlite?.quick_check, isDeepStrictEqual(first.sqlite?.quick_check, ['ok']));
  const applyWindow = spec.storage || spec.available || spec.held || spec.pilot || name === 'runner-loss';
  if (applyWindow) check('verified fault interval', undefined, validTime(injected.active_from_ms) &&
    validTime(injected.active_to_ms) && injected.active_to_ms > injected.active_from_ms);
  if (name === 'runner-loss' || name === 'spot-notice' || name === 'sqlite-fsync') {
    check('injector restored the faulted path', undefined, injected.restored === true);
  }
  if (spec.storage) {
    const flag = name.startsWith('full-') ? 'enospc' : name === 'near-full-sandboxes' ? 'nearly_full' :
      name === 'sqlite-fsync' ? 'sqlite_io_error' : 'read_only';
    check('storage impairment confirmed', undefined, name === 'near-full-sandboxes' && replayVersion >= nearFullReplayVersion
      ? confirmedNearFull(injected, samples, current.hold) : injected[flag] === true);
  }
  if (spec.held || spec.pilot || spec.available) {
    const continuity = offlineSli(during, new Set(agents), evidenceFormat);
    const verified = agents.length > 0 && continuity.success_rate === 1 && continuity.verified_sentinels === agents.length;
    if (spec.held) check('existing guest work served throughout the held fault', continuity, verified);
    if (spec.pilot || spec.available) {
      fault.offline_sli = continuity;
      check('controller connection loss confirmed', undefined, injected.control_plane_disconnected === true);
      check('controller connection restored', undefined, injected.control_plane_reconnected === true);
      check('existing agent sandboxes served while controller was unreachable', continuity, verified);
    }
    if (spec.available) check('local data plane available during injected interval', continuity, verified);
  }
  if (name === 'guest-oom') check('guest OOM killed the workload and spared the sandbox', injected, injected.heartbeat_ok === true);
  if (name === 'host-memory-pressure') check('host memory was pressured without an OOM kill', injected,
    replayVersion >= hostMemoryReplayVersion ? confirmedHostMemoryPressure(injected, samples, current.hold)
      : injected.pressure_observed === true);
  if (name === 'clock-skew') check('host skew was observed and the clock restored', injected, validTime(Math.abs(injected.observed_offset_ms)));
  if (name === 'spot-notice') check('consumer observed the interruption notice', undefined, injected.notice_observed === true);
  if (name === 'upgrade') {
    check('next version installed under load', undefined, injected.installed === true);
    check('injected upgrade rolled back with original VMs', injected.rollback, injected.rollback_verified === true);
    check('pre-fault sandboxes survived', losses.map(({ id }) => id), losses.length === 0);
  }
  return finish();
}

function finalAudit(final, warm, known, networks, runId) {
  if (missingInventories(final).length || !warm || unattributedNetwork(final).length) return null;
  const ids = new Set([...known.map((row) => row.id), ...Object.keys(final.sqlite.active),
    ...final.node_diagnostics.instances.filter((row) => !row.internal).map((row) => row.sandbox_id)]);
  const leaks = [...leftovers(final, ids, networks, { runId, known: ids }),
    ...untrackedFindings(final).map(({ description }) => description)];
  if (!isDeepStrictEqual(final.sqlite.quick_check, ['ok'])) leaks.push('SQLite quick_check');
  if (!checkCredits(warm, final).ok) leaks.push('launch disk credit balance');
  return [...new Set(leaks)];
}

function replayPilotBuild(manifest, start, finish) {
  const build = start.pilot_build;
  if (build && isDeepStrictEqual(build, manifest.pilot_build) &&
      /^v\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(build.version) && /^[0-9a-f]{40}$/.test(build.commit) &&
      /^[0-9a-f]{64}$/.test(build.artifact_sha256) && /^[0-9a-f]{64}$/.test(build.binary_sha256) &&
      build.binary_sha256 === start.pilot_sha256 && build.binary_sha256 === finish.pilot_sha256 &&
      build.version === finish.pilot_version) return build;
}

export function replaySoak({ manifest, events, host }) {
  if (![1, upgradeTransitionReplayVersion, nearFullReplayVersion, hostMemoryReplayVersion, storageProxyReplayVersion,
    plannedLossReplayVersion].includes(manifest.replay_version) ||
      manifest.evidence_format !== evidenceFormat || !events.length || !host.length) return {};
  const duration = manifest.options?.seconds * 1000;
  if (!validTime(duration)) return {};
  const start = only(events, (row) => row.operation === 'soak' && row.outcome === 'start');
  const finish = only(events, (row) => row.operation === 'soak' && row.outcome === 'finish');
  const scheduled = schedule(events, manifest.fault_plan, duration, runtimeIdentity(start?.runtime_build));
  if (!start || !finish || !scheduled || !manifest.run_id ||
      start.run_id !== manifest.run_id || finish.run_id !== manifest.run_id) return {};
  const byId = new Map(host.map((sample) => [sample.sample_id, sample]));
  if (byId.size !== host.length || host.some((sample) => !Number.isSafeInteger(sample.sample_id))) return {};
  const interruptions = [];
  for (const fault of scheduled.filter(({ name }) => ['reboot', 'crash-host'].includes(name))) {
    const old = byId.get(fault.inject.before_sample_id);
    const platform = only(fault.rows, (row) => row.outcome === 'platform-return');
    const injection = only(fault.rows, (row) => row.outcome === 'injection-result')?.injection;
    const reboot = platform && old?.boot_id && rebootInterruption({ name: fault.name, index: fault.index,
      start: fault.start.time_ms, oldBoot: old.boot_id, lastOldBootUnixMs: old.runner_unix_ms, injection,
      firstNewBoot: { boot_id: platform.boot_id, received_unix_ms: platform.unix_ms },
    }, start.time_ms);
    if (reboot) interruptions.push(reboot);
  }
  const rebootWindows = interruptions.map((row) => [row.elapsed_start_ms, row.elapsed_end_ms]);
  if (!coveringStreams(events, host, start, finish, duration, rebootWindows)) return {};
  const { machines, survival, deletes, plannedLosses } = lifecycle(events, host, scheduled);
  const known = events.filter(acknowledged);
  const networks = identities(host);
  const faults = scheduled.map((fault) => replayFault(fault, {
    events, samples: host, byId, known, machines, survival, deletes, networks, duration, runId: manifest.run_id,
    commandGapMs: manifest.options?.['max-command-gap-ms'] ?? defaultCommandGapMs, replayVersion: manifest.replay_version,
  }));
  const releases = releasePredecessor(manifest.runtime_releases, manifest.options?.['staged-runtime-baseline']);
  const outages = faults.filter(({ status, name }) => status === 'pass' && serviceOutageFaults.has(name))
    .map((fault) => [fault.elapsed_start_ms, fault.sli_end_elapsed_ms]);
  const runtime = runtimePhases(start, finish, scheduled, host, releases, outages);
  const verifiedLosses = manifest.replay_version >= plannedLossReplayVersion
    ? new Map([...plannedLosses].filter(([, loss]) => faults[loss.index - 1].status === 'pass')) : undefined;
  const counters = new SoakCounters(manifest.replay_version);
  for (const event of [...events.filter((row) => row.operation !== 'survival'), ...survival]) {
    const { operation, status, outcome } = event;
    const contradictory = (operation === 'create' && (outcome === 'ok' && !acknowledged(event) ||
      outcome === 'capacity' && (status !== 409 || event.error?.code !== 'capacity_exceeded'))) ||
      (operation === 'upload' && outcome === 'ok' && status !== 204) ||
      (operation === 'download' && outcome === 'ok' && status !== 200) ||
      (operation === 'delete' && (outcome === 'ok' && status !== 204 || outcome === 'absent' && status !== 404));
    const fault = attemptFault(event, faults, verifiedLosses) ?? (measuredRuntimeAttempt(event, runtime) ? undefined : 0);
    counters.add({ ...event, outcome: contradictory ? 'failed' : outcome, fault },
      duration, interruptions, evidenceFormat);
  }
  const windows = [];
  const periods = faults.map((fault) => [fault.elapsed_start_ms, fault.sli_end_elapsed_ms ?? fault.elapsed_end_ms]);
  if (runtime) periods.push([0, runtime.successorAt], ...runtime.gaps);
  for (const [from, to] of periods.sort((a, b) => a[0] - b[0])) {
    const previous = windows.at(-1);
    if (previous && previous[1] >= from) previous[1] = Math.max(previous[1], to);
    else windows.push([from, to]);
  }
  let all = 0;
  let steady = 0;
  const intervals = [];
  for (const { role, born: from, end, pauses } of machines.values()) {
    if (role === recoveryProbeRole || role === 'pairing') continue;
    const to = Math.min(duration, end ?? duration);
    all += exposure(from, to, rebootWindows).steady;
    steady += exposure(from, to, windows).steady;
    if (role === 'parked') {
      for (const [a, b] of pauses) intervals.push({ role, from: Math.max(a, from), to: Math.min(b, to) });
    } else if (role === 'ci' || role === 'agent') intervals.push({ role, from, to });
  }
  const slis = { all: counters.all.summarize(all), steady: counters.steady.summarize(steady) };
  const final = byId.get(finish.final_sample_id);
  const last = host.at(-1);
  const warm = byId.get(start.warm_sample_id);
  const finalLeaks = final && last === final && final.elapsed_ms >= duration && final.observed_elapsed_ms <= finish.elapsed_ms
    ? finalAudit(final, warm, known, networks, manifest.run_id) : null;
  const clone = only(events, (row) => row.operation === 'clone-init' && row.elapsed_ms >= 0 && row.elapsed_ms < duration);
  const runnerNetwork = { density: manifest.density?.runner_network, start: start.runner_network, finish: finish.runner_network };
  const proof = { revision: manifest.harness?.revision, helperSha256: start.host_helper_sha256, format: manifest.evidence_format,
    hooksVerified: verifiedHookManifest(manifest.clone_hook_evidence) &&
      manifest.fault_plan.every((entry) => !entry.hook_evidence || verifiedHookManifest(entry.hook_evidence)),
    archived: start.host_helper_sha256 === manifest.host_helper_sha256,
    completed: finish.run_incomplete === false && !!final,
    runFailed: finish.run_failed !== false || counters.steadyTelemetryFailure,
    interrupted: finish.terminal !== false || events.some((row) => row.operation === 'host-interruption' && row.terminal),
    cloneStatus: clone?.outcome === 'ok' ? 'pass' : clone?.outcome === 'failed' ? 'fail' : 'not-run',
    roleOverlapMs: simultaneousRoleExposure(intervals, windows), finalVerified: Array.isArray(finalLeaks),
    runtimeBuildVerified: runtime?.covered === true,
    runnerNetworkVerified: sameRunnerNetwork(runnerNetwork.density, runnerNetwork.start) &&
      sameRunnerNetwork(runnerNetwork.start, runnerNetwork.finish),
    upgradeRequired: releases ? Boolean(releases.predecessor) : undefined,
  };
  const gate = releaseGate(slis.steady, faults, finalLeaks, runtime?.measuredMs ?? duration,
    manifest.options?.release, manifest.provenance, proof);
  const matchingFaults = scheduled.every((entry, index) => entry.end.outcome === faults[index].status);
  const hostInterruptions = interruptions.map((item) => ({
    ...item, affected_operations: counters.interruptions.get(item) ?? {},
  }));
  return { gate, slis, finalLeaks, final, faults, duration, proof, matchingFaults, start, hostInterruptions, runtime, runnerNetwork,
    pilotBuild: replayPilotBuild(manifest, start, finish) };
}

export function matchesReplay(replayed, report) {
  const outcome = ({ index, name, status, sli_end_elapsed_ms, recovery, recovery_ms, reboot_timing }) =>
    ({ index, name, status, sli_end_elapsed_ms, recovery_status: recovery?.status,
      round_trip_ms: recovery?.round_trip_ms, recovery_ms, reboot_timing });
  return replayed.matchingFaults === true && replayed.gate?.status === 'pass' &&
    isDeepStrictEqual(replayed.gate, report.gate) && isDeepStrictEqual(replayed.slis, report.slis) &&
    isDeepStrictEqual(replayed.finalLeaks, report.final_leaks) && replayed.proof.roleOverlapMs === report.steady_all_roles_ms &&
    replayed.duration === report.duration_ms && replayed.duration === report.measured_ms &&
    replayed.start.time_ms === report.started_unix_ms && isDeepStrictEqual(replayed.final, report.final_checkpoint) &&
    isDeepStrictEqual(replayed.faults.map(outcome), report.faults.map(outcome));
}
