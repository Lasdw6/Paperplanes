import { isDeepStrictEqual } from 'node:util';

export const runtimeServices = ['paperplanes-node', 'paperplanes-server'];
const digest = (value) => typeof value === 'string' && /^[0-9a-f]{64}$/.test(value);
const nodeProtocol = /^[0-9A-Za-z.-]{1,64}$/;
const releaseVersion = /^v\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/;
const bootId = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const positiveInteger = (value) => Number.isSafeInteger(value) && value > 0;
const identityIntervalMs = 35_000;
const observationWindow = ({ elapsed_ms: from, observed_elapsed_ms: to }) =>
  Number.isFinite(from) && Number.isFinite(to) && from <= to ? [from, to] : undefined;
const boundaryWindow = (event) => observationWindow({ elapsed_ms: event.runtime_requested_elapsed_ms,
  observed_elapsed_ms: event.runtime_observed_elapsed_ms });

export const defaultCommandGapMs = 30_000;
export const upgradeTransitionReplayVersion = 2;
export const preservesNode = (identity) => /^v2-reattach-[0-9A-Za-z.-]+$/.test(identity?.node_protocol ?? '');

export function runtimeIdentity(observation) {
  const { version, services } = observation ?? {};
  if (!(version === 'source' || releaseVersion.test(version)) || !runtimeServices.every((name) => {
    const service = services?.[name];
    return digest(service?.binary_sha256) && digest(service.file_id) && Number.isSafeInteger(service.pid) &&
      service.pid > 0 && nodeProtocol.test(service.node_protocol ?? '') &&
      (service.state_schema === undefined && !service.node_protocol.startsWith('v2-reattach-') ||
        Number.isSafeInteger(service.state_schema) && service.state_schema > 0);
  })) return;
  const [node, server] = runtimeServices.map((name) => services[name]);
  const { binary_sha256, node_protocol, state_schema } = node;
  if (server.binary_sha256 !== binary_sha256 || server.node_protocol !== node_protocol ||
      server.state_schema !== state_schema) return;
  return { version, binary_sha256, node_protocol, state_schema,
    file_ids: Object.fromEntries(runtimeServices.map((name) => [name, services[name].file_id])) };
}

function matchesBuild(observed, build) {
  return observed?.version === build?.version && observed?.binary_sha256 === build?.binary_sha256 &&
    observed?.node_protocol === build?.node_protocol && observed?.state_schema === build?.state_schema;
}

export function runtimePhases(start, finish, scheduled, host, releases, outages) {
  const baseline = runtimeIdentity(start.runtime_build);
  const final = runtimeIdentity(finish.runtime_build);
  if (!baseline || !final || !releaseVersion.test(baseline.version) || !releaseVersion.test(final.version)) return;
  let opening = boundaryWindow(start);
  const finishWindow = boundaryWindow(finish);
  if (!opening || opening[1] > 0 || -opening[0] > identityIntervalMs || !finishWindow ||
      finishWindow[0] < finish.measured_ms || finishWindow[1] > finish.elapsed_ms) return;

  const upgrades = scheduled.filter(({ name }) => name === 'upgrade');
  let tested = baseline;
  let successorAt = 0;
  let transition;
  if (upgrades.length) {
    const [upgrade] = upgrades;
    if (upgrades.length !== 1 || upgrade !== scheduled[0] || upgrade.end.outcome !== 'pass') return;
    const observations = upgrade.rows.filter(({ outcome }) => outcome === 'runtime-build');
    const [observed] = observations;
    const injected = upgrade.rows.find(({ outcome }) => outcome === 'injection-result');
    const window = observed && observationWindow(observed);
    if (observations.length !== 1 || !injected || !window || window[0] < injected.elapsed_ms ||
        window[1] >= upgrade.end.elapsed_ms || window[1] - window[0] > identityIntervalMs) return;
    const proof = injected.injection;
    tested = runtimeIdentity(observed.runtime_build);
    if (!releases?.predecessor || !matchesBuild(baseline, releases.predecessor) ||
        !tested || proof?.before_sha256 !== baseline.binary_sha256 || proof.before_version !== baseline.version ||
        proof.after_sha256 !== tested.binary_sha256 || proof.after_version !== tested.version ||
        tested.binary_sha256 === baseline.binary_sha256 || tested.node_protocol !== baseline.node_protocol) return;
    successorAt = window[1];
    opening = window;
    transition = [upgrade.inject.elapsed_ms, successorAt];
  }
  if (!releases || !matchesBuild(tested, releases.candidate) || !isDeepStrictEqual(final, tested)) return;

  const observations = [{ window: opening, complete: true }, { window: finishWindow, complete: true }];
  let timely = finishWindow[1] - finishWindow[0] <= identityIntervalMs;
  for (const sample of host) {
    if (!Number.isFinite(sample.elapsed_ms) || sample.elapsed_ms < 0) continue;
    if (transition && sample.elapsed_ms <= transition[1] && sample.observed_elapsed_ms >= transition[0]) continue;
    const identity = sample.elapsed_ms >= successorAt ? tested : baseline;
    let complete = true;
    for (const name of runtimeServices) {
      const service = sample.services?.[name];
      if (service?.file_id === identity.file_ids[name]) continue;
      if (service?.file_id || service?.ready) return;
      complete = false;
    }
    if (identity !== tested) continue;
    const window = observationWindow(sample);
    if (!window || window[1] > finish.elapsed_ms) return;
    const slow = window[1] - window[0] > identityIntervalMs;
    if (slow && window[0] < finish.measured_ms) timely = false;
    if (complete || slow) observations.push({ window, complete });
  }
  observations.sort((a, b) => a.window[0] - b.window[0] || a.window[1] - b.window[1]);
  const close = observations.findIndex(({ window, complete }) => complete && window[1] >= finish.measured_ms);
  const gaps = [];
  for (const [index, { window: [, completed] }] of observations.slice(1, close + 1).entries()) {
    const [requested] = observations[index].window;
    const from = Math.max(requested, successorAt);
    if (completed - requested <= identityIntervalMs) continue;
    const to = Math.min(completed, finish.measured_ms);
    if (to <= from) continue;
    const previous = gaps.at(-1);
    if (previous && from <= previous[1]) previous[1] = Math.max(previous[1], to);
    else gaps.push([from, to]);
  }
  const measuredMs = finish.measured_ms - successorAt - gaps.reduce((total, [from, to]) => total + to - from, 0);
  const covered = timely && gaps.every(([from, to]) => outages.some(([start, end]) =>
    from >= start - identityIntervalMs && to <= end + identityIntervalMs));
  return { baseline: { ...baseline, commit: successorAt ? releases.predecessor.commit : releases.candidate.commit },
    stagedBaseline: releases.stagedBaseline === true,
    tested: { ...tested, commit: releases.candidate.commit }, successorAt, measuredMs, gaps, covered };
}

export function measuredRuntimeAttempt(event, runtime) {
  if (!runtime) return true;
  const end = event.elapsed_ms + (event.duration_ms ?? 0);
  return event.elapsed_ms >= runtime.successorAt && !runtime.gaps.some(([from, to]) => event.elapsed_ms < to && end >= from);
}

function sandboxProcesses(snapshot) {
  const instances = new Map();
  for (const { sandbox_id, instance_id, internal } of snapshot.node_diagnostics?.instances ?? []) {
    if (internal) continue;
    const processes = snapshot.cgroups?.[instance_id]?.filter((row) => positiveInteger(row.start_ticks));
    if (instances.has(sandbox_id) || processes?.length !== 1 || !positiveInteger(processes[0].pid)) return;
    const { pid, start_ticks } = processes[0];
    instances.set(sandbox_id, { instance_id, pid, start_ticks });
  }
  return instances;
}

function transitionGap(samples, phase, afterLimit = Infinity, beforeLimit = -Infinity) {
  const before = samples.findLastIndex((row) => row.requested_ms >= beforeLimit && row.completed_ms <= phase.started_monotonic_ms);
  const after = samples.findIndex((row) => row.requested_ms >= phase.finished_monotonic_ms && row.completed_ms <= afterLimit);
  if (before < 0 || after <= before) return;
  let gap = 0;
  for (let index = before + 1; index <= after; index++) {
    gap = Math.max(gap, samples[index].completed_ms - samples[index - 1].requested_ms);
  }
  return gap;
}

export function upgradeCommandGaps(injection, fleet, limit) {
  const { rollback, forward, upgrade_probes: probes, guest_boot_ids_before: boots } = injection ?? {};
  const times = [rollback?.started_monotonic_ms, rollback?.finished_monotonic_ms,
    forward?.started_monotonic_ms, forward?.finished_monotonic_ms];
  if (!positiveInteger(limit) || limit > defaultCommandGapMs || !Array.isArray(fleet) || !fleet.length ||
      !times.every((time, index) => Number.isSafeInteger(time) && time >= 0 && (!index || time >= times[index - 1])) ||
      times[0] === times[1] || times[2] === times[3] || !probes || !boots || Object.keys(probes).length !== fleet.length) return;
  const gaps = new Map();
  const betweenDeadline = Math.min(forward.started_monotonic_ms, rollback.finished_monotonic_ms + defaultCommandGapMs);
  for (const id of fleet) {
    const samples = probes[id];
    if (!Array.isArray(samples) || !bootId.test(boots[id] ?? '') || !samples.every((row, index) =>
      Number.isSafeInteger(row?.requested_ms) && Number.isSafeInteger(row.completed_ms) && row.requested_ms >= 0 &&
      row.completed_ms >= row.requested_ms && row.boot_id === boots[id] &&
      (!index || row.requested_ms >= samples[index - 1].completed_ms))) return;
    const rollback_command_gap_ms = transitionGap(samples, rollback, betweenDeadline);
    const forward_command_gap_ms = transitionGap(samples, forward, Infinity, rollback.finished_monotonic_ms);
    if (rollback_command_gap_ms === undefined || forward_command_gap_ms === undefined ||
        Math.max(rollback_command_gap_ms, forward_command_gap_ms) > limit) return;
    gaps.set(id, { rollback_command_gap_ms, forward_command_gap_ms });
  }
  return gaps;
}

export function nodeContinuity({ fleet, before, after, samples, probes, losses, dispatch, ready, end, limit, upgradeGaps }) {
  if (!Array.isArray(fleet) || !fleet.length || new Set(fleet).size !== fleet.length ||
      !positiveInteger(limit) || limit > defaultCommandGapMs || before.boot_id !== after.boot_id) return;
  const original = sandboxProcesses(before);
  const current = sandboxProcesses(after);
  if (original?.size !== fleet.length || !current || !fleet.every((id) => original.has(id)) ||
      losses.some(({ id, outcome }) => original.has(id) && outcome !== 'retired')) return;
  const evidence = [];
  const completed = (row) => row.elapsed_ms + row.duration_ms;
  const during = samples.filter((row) => row.elapsed_ms >= dispatch && row.observed_elapsed_ms <= end);
  const liveRow = (sample, id) => ['running', 'paused'].includes(sample.sqlite?.active?.[id]?.state);
  for (const id of fleet) {
    const prior = original.get(id);
    const { pid, start_ticks, instance_id } = prior;
    if (!isDeepStrictEqual(current.get(id), prior) ||
        ![before, after].every((sample) => liveRow(sample, id)) ||
        during.some((sample) => sample.boot_id !== before.boot_id || (sample.sqlite?.active && !liveRow(sample, id)) ||
          !sample.cgroups?.[instance_id]?.some((row) => row.pid === pid && row.start_ticks === start_ticks))) return;
    const successful = probes.filter((row) => row.id === id && row.status === 200 && row.exit_code === 0 &&
      bootId.test(row.boot_id ?? '') && Number.isFinite(row.duration_ms) && row.duration_ms >= 0);
    const preceding = successful.filter((row) => row.outcome === 'node-probe-before' &&
      row.elapsed_ms >= before.elapsed_ms && completed(row) <= dispatch);
    const following = successful.filter((row) => row.outcome === 'node-probe-after' &&
      row.elapsed_ms >= ready && completed(row) <= end).sort((a, b) => completed(a) - completed(b));
    if (preceding.length !== 1 || !following.length || following.some((row) => row.boot_id !== preceding[0].boot_id)) return;
    const transition = upgradeGaps?.get(id);
    if (upgradeGaps && !transition) return;
    const gap = transition ? Math.max(transition.rollback_command_gap_ms, transition.forward_command_gap_ms)
      : completed(following[0]) - preceding[0].elapsed_ms;
    if (gap < 0 || gap > limit) return;
    evidence.push({ id, pid, start_ticks, boot_id: preceding[0].boot_id, command_gap_ms: gap, ...transition });
  }
  return evidence;
}
