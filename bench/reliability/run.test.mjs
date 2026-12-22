import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { delimiter, join } from 'node:path';
import test from 'node:test';
import { nodeContinuityCheck, scoreFault } from './results.mjs';
import { setTimeout as sleep } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { createHash, randomUUID } from 'node:crypto';
import { gunzipSync } from 'node:zlib';

const fixtureBoot = '00000000-0000-4000-8000-000000000001';
const restartedBoot = '00000000-0000-4000-8000-000000000002';

async function runHostStateScenario(t, scenario) {
  const dir = mkdtempSync(join(tmpdir(), 'paperplanes-soak-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const out = join(dir, 'soak');
  const stateFile = join(dir, 'host-state.json');
  const reportFile = join(out, 'report.json');
  const delayedSample = join(dir, 'delayed-sample');
  const liveFile = join(dir, 'live');
  const density = join(dir, 'density.json');
  const profile = JSON.parse(readFileSync(new URL('../../profiles/agent.json', import.meta.url), 'utf8'));
  const metadata = { host: 'fake-host', services: {}, profile };
  writeFileSync(density, JSON.stringify({ tier: 'agent', completed_at: true, knee: { last_pass: 1 }, host: metadata }));
  writeFileSync(join(dir, 'sudo'), `#!/usr/bin/env node
const fs = require('node:fs');
function sample() {
  const cgroups = fs.existsSync(${JSON.stringify(liveFile)}) ? { [fs.readFileSync(${JSON.stringify(liveFile)}, 'utf8')]: [{}] } : {};
  console.log(JSON.stringify({ boot_id: ${JSON.stringify(fixtureBoot)}, unix_ms: Date.now(), services: {}, jails: {}, cgroups,
    mounts: [], netns: [], host_veths: [], sandbox_fs: { available_bytes: 100 },
    node_diagnostics: { instances: Object.keys(cgroups).map(id => ({ sandbox_id: id, instance_id: id })) },
    sqlite: { active: {}, quick_check: ['ok'] } }));
}
if (process.argv.at(-1) === 'metadata') console.log(${JSON.stringify(JSON.stringify(metadata))});
else if (${scenario === 'lost'} && fs.existsSync(${JSON.stringify(stateFile)})) process.exit(1);
else if (${scenario === 'sample-race'} && fs.existsSync(${JSON.stringify(reportFile)}) && !fs.existsSync(${JSON.stringify(delayedSample)})) {
  fs.writeFileSync(${JSON.stringify(delayedSample)}, '');
  setTimeout(sample, 6500);
} else sample();
`, { mode: 0o755 });

  const canary = randomUUID();
  let creates = 0;
  let deletes = 0;
  let lastSampleAtClaim;
  let claim;
  const api = createServer(async (request, response) => {
    const reply = (status, data) => response.writeHead(status, { 'Content-Type': 'application/json' }).end(JSON.stringify(data));
    const body = [];
    for await (const chunk of request) body.push(chunk);
    if (request.method === 'GET') return reply(200, { items: [] });
    if (request.method === 'DELETE') {
      deletes++;
      rmSync(liveFile, { force: true });
      return reply(204);
    }
    const data = JSON.parse(Buffer.concat(body));
    if (request.url.endsWith('/exec')) {
      const marker = createHash('sha256').update(data.argv[4]).digest('hex');
      return reply(200, { exit_code: 0, stdout: marker + '  ' + data.argv[5] });
    }
    if (++creates === 1) {
      writeFileSync(liveFile, canary);
      return reply(201, { id: canary, state: 'running', labels: data.labels });
    }
    if (creates === 3) {
      const last = readFileSync(join(out, 'host.jsonl'), 'utf8').trimEnd().split('\n').at(-1);
      lastSampleAtClaim = JSON.parse(last).runner_unix_ms;
      claim = { run_id: data.labels['bench.reliability.run'], cause: 'spot-reclaim', notice_status: 'observed',
        interrupted_unix_ms: scenario === 'backdated' ? lastSampleAtClaim - 1 : Date.now() - 20 };
      writeFileSync(stateFile + '.tmp', JSON.stringify(claim));
      renameSync(stateFile + '.tmp', stateFile);
      if (scenario === 'lost') return request.socket.destroy();
    }
    if (scenario !== 'lost' || creates === 2) return reply(500, { error: { code: 'runtime_error' } });
  });
  api.listen(0, '127.0.0.1');
  t.after(() => { api.closeAllConnections(); api.close(); });
  await once(api, 'listening');
  const run = spawn(process.execPath, [fileURLToPath(new URL('./run.mjs', import.meta.url)), '--local',
    '--host-script', '/fake/host.py', '--density', density, '--seconds', '60', '--out', out,
    '--host-state', stateFile, '--approve-delete-created'], { env: { ...process.env,
    PATH: [dir, process.env.PATH].join(delimiter), PP_BENCH_URL: `http://127.0.0.1:${api.address().port}`,
    PP_BENCH_OPERATE_TOKEN: 'unused-fixture', PP_BENCH_ADMIN_TOKEN: 'unused-fixture',
  } });
  t.after(() => run.kill());
  let stderr = '';
  run.stderr.setEncoding('utf8').on('data', (chunk) => { stderr += chunk; });
  run.stdout.resume();
  const [code] = await once(run, 'close');
  assert.equal(code, 1, stderr);
  assert.equal(stderr, '');
  assert.equal(deletes, 1);
  assert.ok(claim);
  const report = JSON.parse(readFileSync(reportFile, 'utf8'));
  assert.equal(report.cleanup_error, undefined);
  return { report, claim, lastSampleAtClaim, creates, summary: readFileSync(join(out, 'summary.md'), 'utf8') };
}

const fixtureOptions = { skip: process.platform === 'win32', timeout: 30_000 };

test('a terminal state checkpoints the live window and stops retrying the lost host', fixtureOptions, async (t) => {
  const { report, summary, lastSampleAtClaim } = await runHostStateScenario(t, 'lost');
  assert.equal(report.gate.status, 'interrupted');
  assert.equal(report.final_checkpoint, undefined);
  assert.equal(report.slis.all.create.failed, 1);
  const [interruption] = report.host_interruptions;
  assert.equal(interruption.cause, 'spot-reclaim');
  assert.equal(interruption.notice_status, 'observed');
  assert.equal(interruption.last_host_sample_unix_ms, lastSampleAtClaim);
  assert.equal(report.last_host_sample_unix_ms, lastSampleAtClaim);
  assert.equal(report.measured_ms, interruption.started_unix_ms - report.started_unix_ms);
  assert.ok(interruption.affected_operations.create >= 1);
  assert.match(summary, /Host interruptions \(1\)/);
});

for (const scenario of ['backdated', 'sample-race']) {
  const title = scenario === 'backdated' ? 'a backdated claim fails the soak and preserves data-plane failures'
    : 'an in-flight host sample received after the loss time rejects the claim';
  test(title, fixtureOptions, async (t) => {
    const { report, claim, lastSampleAtClaim, creates, summary } = await runHostStateScenario(t, scenario);
    const lossAt = claim.interrupted_unix_ms;
    assert.equal(lossAt < lastSampleAtClaim, scenario === 'backdated');
    assert.equal(report.gate.status, 'flagged');
    assert.deepEqual(report.host_interruptions, []);
    assert.ok(report.last_host_sample_unix_ms > lossAt);
    assert.ok(report.measured_ms > lossAt - report.started_unix_ms);
    assert.equal(report.slis.all.create.failed, creates - 1);
    assert.match(report.host_state_error, /^sha256:[a-f0-9]{64}$/);
    assert.match(summary, /Host state error sha256:/);
  });
}

// The mock keeps the chosen victim and the collateral sandbox distinct even
// when a surviving lane is listed first in the injector arguments.
function fixtureDeaths(dispatched, ciIds) {
  const victim = ciIds.find((id) => dispatched.includes(id)) ?? dispatched[0];
  return { victim, removed: [victim, ...ciIds.filter((id) => id !== victim).slice(0, 1)] };
}

test('fixture selects a dispatched CI victim and only waits for removed IDs', () => {
  assert.deepEqual(fixtureDeaths(['agent', 'ci-1', 'ci-2'], ['ci-2', 'ci-1']),
    { victim: 'ci-2', removed: ['ci-2', 'ci-1'] });
});

async function runFaultScenario(t, name, admissionLimit,
  { probeInterruption, retirement, replayRetiredProbe, lockedConfirmation, restartHook,
    seconds = 1800, faultAt = 15, postRecoveryLoss, preexistingPid, collateralDeath, failPause, reattachNode,
    naturalFinish = false, cloneFailure = false, parkedVmmVictim = false, parkedVmmHook = false, vmmCohort, vmmInventory } = {}) {
  const dir = mkdtempSync(join(tmpdir(), 'paperplanes-probes-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const out = join(dir, 'soak');
  const liveFile = join(dir, 'live.json');
  const windowFile = join(dir, 'window.json');
  const checkedSampleFile = join(dir, 'checked.json');
  const changedPidFile = join(dir, 'new-pid');
  const collateralFile = join(dir, 'collateral');
  const deleteStartedFile = join(dir, 'deleting');
  const slowSampleFile = join(dir, 'slow-sample');
  const cohortWaitFile = join(dir, 'cohort-wait.jsonl');
  const cohortTimerFile = join(dir, 'cohort-timer.jsonl');
  const runnerSetup = join(dir, 'runner-setup.mjs');
  const handoff = vmmCohort === 'handoff';
  const delayedAgent = vmmCohort === 'delete-failures';
  const noSentinel = vmmCohort === 'timeout';
  const parkedVictim = parkedVmmVictim || parkedVmmHook;
  if (handoff || parkedVictim || collateralDeath) {
    writeFileSync(runnerSetup, `
import crypto from 'node:crypto';
import { writeFileSync } from 'node:fs';
import { syncBuiltinESMExports } from 'node:module';
import timers from 'node:timers/promises';

// The runner orders eligible victims by role before sampling one.
if (${parkedVmmHook}) crypto.randomInt = () => 0;
else if (${parkedVmmVictim}) crypto.randomInt = (count) => count - 1;
if (${Boolean(collateralDeath)}) crypto.randomInt = (count) => Math.min(1, count - 1);
if (${handoff}) {
  const sleep = timers.setTimeout;
  let intercepted = false;
  timers.setTimeout = async (ms, ...args) => {
    if (!intercepted && ms === 250 && new Error().stack.includes('at faultRun')) {
      intercepted = true;
      writeFileSync(${JSON.stringify(cohortWaitFile)}, '{}\\n');
      const result = await sleep(10_000, ...args);
      writeFileSync(${JSON.stringify(cohortTimerFile)}, JSON.stringify({ time_ms: Date.now() }) + '\\n');
      return result;
    }
    return sleep(ms, ...args);
  };
}
syncBuiltinESMExports();
`);
  }
  const density = join(dir, 'density.json');
  const cloneHook = join(dir, 'clone-hook');
  if (cloneFailure) writeFileSync(cloneHook, `#!/usr/bin/env node
console.log('running 1 test');
console.log('Authorization: Bearer opaque-fixture-clone-secret');
console.error('Device or resource busy (os error 16)');
console.error('opaque-fixture-uncategorized-secret');
process.exitCode = 101;
`, { mode: 0o755 });
  const profile = JSON.parse(readFileSync(new URL('../../profiles/agent.json', import.meta.url), 'utf8'));
  const helperSha = 'd'.repeat(64);
  const runtimeSha = 'e'.repeat(64);
  const candidateSha = 'c'.repeat(64);
  const metadata = { host: 'fake-host', profile, helper_sha256: helperSha, services: {
    'paperplanes-node': { flags: { '--sandbox-dir': '/fake/sandboxes' } },
    'paperplanes-server': { sha256: runtimeSha, flags: { '--max-sandboxes': String(admissionLimit) } },
  } };
  writeFileSync(density, JSON.stringify({ tier: 'agent', completed_at: true,
    knee: { last_pass: collateralDeath || parkedVictim ? 4 : reattachNode ? 3 : name === 'kill-vmm' ? 2 : 1 }, host: metadata }));
  const plan = join(dir, 'plan.json');
  const hook = join(dir, 'restart-hook');
  if (name === 'upgrade') {
    writeFileSync(hook, `#!/usr/bin/env node
const fs = require('node:fs');
const { active_sandboxes } = JSON.parse(process.env.PP_RELIABILITY_CONTEXT);
const instances = Object.fromEntries(active_sandboxes.map(({ id }) => [id, {
  instance_id: id, pid: 1000 + parseInt(id.slice(0, 8), 16), start_ticks: 1,
}]));
const boots = Object.fromEntries(active_sandboxes.map(({ id }) => [id, id]));
const before_version = 'v0.1.0-alpha.14', after_version = 'v0.1.0-alpha.15';
const before_sha256 = ${JSON.stringify(runtimeSha)}, after_sha256 = ${JSON.stringify(candidateSha)};
const active_from_ms = Date.now();
setTimeout(() => {
  const active_to_ms = Date.now();
  fs.writeFileSync(${JSON.stringify(windowFile)}, JSON.stringify({ upgraded: true, active_to_ms }));
  console.log(JSON.stringify({ applied: true, stock_installer: true, installed: true, active_from_ms, active_to_ms,
    before_version, after_version, candidate_version: after_version,
    before_sha256, after_sha256, candidate_sha256: after_sha256,
    rollback_verified: true, active_sandboxes, instances_before: instances, instances_after: instances,
    guest_boot_ids_before: boots, guest_boot_ids_after: boots,
    rollback: { injected: true, exit_code: 2, restored_version: before_version, restored_sha256: before_sha256,
      started_monotonic_ms: 100, finished_monotonic_ms: 180, instances, guest_boot_ids: boots },
    forward: { exit_code: 0, started_monotonic_ms: 200, finished_monotonic_ms: 270 },
    upgrade_probes: Object.fromEntries(active_sandboxes.map(({ id }) => [id, [90, 190, 280].map((requested_ms) =>
      ({ requested_ms, completed_ms: requested_ms + 1, boot_id: id }))])) }));
}, 250);
`, { mode: 0o755 });
  } else if (parkedVmmHook) {
    writeFileSync(hook, `#!/usr/bin/env node
const { execFileSync } = require('node:child_process');
const { markers, hold_seconds } = JSON.parse(process.env.PP_RELIABILITY_CONTEXT);
const victim = markers.find(({ role }) => role === 'parked');
if (!victim) throw new Error('Fixture requires an eligible parked guest');
process.stdout.write(execFileSync(${JSON.stringify(join(dir, 'sudo'))},
  ['-n', 'python3', '-B', '/fake/host.py', 'fault', 'kill-vmm', '--hold', String(hold_seconds), '--sandbox', victim.id]));
`, { mode: 0o755 });
  } else if (restartHook) {
    writeFileSync(hook, `#!/usr/bin/env node
const fs = require('node:fs');
const dispatch_ms = Date.now();
const result = { applied: true, dispatch_ms, node_ready_ms: dispatch_ms + ${restartHook === 'expired' || preexistingPid ? 120_000 : 8_000} };
fs.writeFileSync(${JSON.stringify(windowFile)}, JSON.stringify(result));
console.log(JSON.stringify(result));
`, { mode: 0o755 });
  }
  writeFileSync(plan, JSON.stringify(name ? [{ name, at: faultAt, hold: 8,
    hook: restartHook || parkedVmmHook || name === 'upgrade' ? [hook] : undefined }] : []));
  const eventsFile = join(out, 'events.jsonl');
  const hostFile = join(out, 'host.jsonl');
  const staleRows = new Map();
  const saveLive = () => {
    const active = Object.fromEntries([...live, ...staleRows]);
    const ids = [...live.values()].filter((vm) =>
      !(['unobserved', 'guest-liveness'].includes(retirement) && vm.labels['bench.reliability.role'] === 'ci')).map((vm) => vm.id);
    writeFileSync(liveFile + '.tmp', JSON.stringify({ active, ids }));
    renameSync(liveFile + '.tmp', liveFile);
  };
  const live = new Map();
  saveLive();
  writeFileSync(join(dir, 'sudo'), `#!/usr/bin/env node
const fs = require('node:fs');
const [, , , , , , action, name, , hold] = process.argv;
const windowFile = ${JSON.stringify(windowFile)};
const checkedSampleFile = ${JSON.stringify(checkedSampleFile)};
const deleteStartedFile = ${JSON.stringify(deleteStartedFile)};
const slowSampleFile = ${JSON.stringify(slowSampleFile)};
const hostFile = ${JSON.stringify(hostFile)};
const changedPidFile = ${JSON.stringify(changedPidFile)};
const collateralFile = ${JSON.stringify(collateralFile)};
const fixtureDeaths = ${fixtureDeaths.toString()};
const delayedDelete = ${retirement === 'during-audit'};
const lockedConfirmation = ${Boolean(lockedConfirmation)};
const window = fs.existsSync(windowFile) ? JSON.parse(fs.readFileSync(windowFile, 'utf8')) : {};
const boot_id = Date.now() >= window.reset_scheduled_unix_ms ? ${JSON.stringify(restartedBoot)} : ${JSON.stringify(fixtureBoot)};
function sample(details = {}, missingId) {
  const { active, ids } = JSON.parse(fs.readFileSync(${JSON.stringify(liveFile)}, 'utf8'));
  const removed = window.removed ?? [];
  const visible = boot_id === ${JSON.stringify(restartedBoot)} ? [] : ids.filter(id => !removed.includes(id) && id !== missingId);
  for (const id of removed) delete active[id];
  console.log(JSON.stringify({ boot_id, unix_ms: Date.now(), diagnostic_monotonic_ms: Date.now(),
    services: { 'paperplanes-server': { pid: Date.now() >= window.server_ready_ms ? 202 : 201, ready: true },
      'paperplanes-node': { pid: fs.existsSync(changedPidFile) || Date.now() >= window.node_ready_ms ? 102 : 101, ready: true } },
    jails: {}, cgroups: Object.fromEntries(visible.map(id => [id, [{ pid: 1000 + parseInt(id.slice(0, 8), 16), start_ticks: 1 }]])),
    mounts: [], netns: [], host_veths: [], conntrack: {}, sandbox_fs: { available_bytes: 100 },
    state_fs: { available_bytes: 100 },
    node_diagnostics: { instances: visible.map(id => ({ sandbox_id: id, instance_id: id })),
      launch_credits: { available_mib: 100, capacity_mib: 100, refill_mib_per_second: 0, granted_mib: 0 } },
    sqlite: { active, quick_check: ['ok'] }, mock_victim: window.victim, ...details }));
}
if (action === 'metadata') console.log(${JSON.stringify(JSON.stringify(metadata))});
else if (action === 'runtime-build') {
  const identity = { binary_sha256: window.upgraded ? ${JSON.stringify(candidateSha)} : ${JSON.stringify(runtimeSha)},
    file_id: (window.upgraded ? 'b' : 'f').repeat(64),
    node_protocol: ${JSON.stringify(reattachNode ? 'v2-reattach-7' : 'v2')}, state_schema: 3 };
  console.log(JSON.stringify({ version: window.upgraded ? 'v0.1.0-alpha.15' : 'v0.1.0-alpha.14', services: {
    'paperplanes-node': { ...identity, pid: 101 }, 'paperplanes-server': { ...identity, pid: 201 },
  } }));
}
else if (action === 'boot-id') console.log(JSON.stringify({ boot_id }));
else if (action === 'generation') console.log(JSON.stringify({ unix_ms: Date.now(), pid: name === 'paperplanes-node'
  ? fs.existsSync(changedPidFile) || Date.now() >= window.node_ready_ms ? 102 : 101
  : Date.now() >= window.server_ready_ms ? 202 : 201 }));
else if (action === 'fault') {
  const dispatch_ms = Date.now();
  const active_from_ms = dispatch_ms + 100;
  const immediate = ['kill-node', 'reboot', 'restart-node', 'kill-vmm'].includes(name);
  const active_to_ms = active_from_ms + (immediate ? 0 : Number(hold) * 1000);
  const dispatched = process.argv.slice(10).filter((_, i) => i % 2 === 1);
  const ciIds = fs.existsSync(collateralFile) ? JSON.parse(fs.readFileSync(collateralFile, 'utf8')) : [];
  const { active } = JSON.parse(fs.readFileSync(${JSON.stringify(liveFile)}, 'utf8'));
  const parked = ${parkedVictim} && dispatched.find(id => active[id]?.labels['bench.reliability.role'] === 'parked');
  const { victim, removed } = parked ? { victim: parked, removed: [parked] } : fixtureDeaths(dispatched, ciIds);
  const evidence = { applied: true, active_from_ms, active_to_ms, dispatch_ms, nearly_full: name === 'near-full-sandboxes',
    ...(name === 'near-full-sandboxes' ? { reserve_bytes: 1024 * 1024 * 1024, available_bytes: 100, max_available_bytes: 100,
      near_full_start_sample: 0, top_ups: [], near_full_samples: Array.from({ length: Number(hold) * 4 + 1 }, (_, offset) =>
        ({ time_ms: active_from_ms + offset * 250, available_bytes: 100 })) } : {}),
    ...(name === 'reboot' ? { reset_scheduled_unix_ms: dispatch_ms + 2000 } : {}),
    ...(['restart-node', 'kill-node'].includes(name) ? { service: 'paperplanes-node', old_pid: 101, node_ready_ms: dispatch_ms + 8000 } : {}),
    ...(['restart-server', 'kill-server'].includes(name) ? { server_ready_ms: dispatch_ms + 200 } : {}),
    ...(name === 'kill-vmm' ? { victim, instance_id: victim, dispatched, removed } : {}),
    control_plane_disconnected: true, control_plane_reconnected: true };
  fs.writeFileSync(windowFile + '.tmp', JSON.stringify(evidence));
  fs.renameSync(windowFile + '.tmp', windowFile);
  if (name === 'kill-vmm' && !${vmmInventory === 'stop' || vmmInventory === 'deadline'}) {
    const witness = '"mock_victim":' + JSON.stringify(evidence.victim);
    const wait = setInterval(() => {
      if (fs.existsSync(hostFile) && fs.readFileSync(hostFile, 'utf8').includes(witness)) {
        clearInterval(wait);
        console.log(JSON.stringify({ ...evidence, reported_ms: Date.now() }));
      }
    }, 25);
  } else setTimeout(() => console.log(JSON.stringify(evidence)), Math.max(0, active_to_ms - Date.now()));
} else if (action === 'sample' && !name && fs.existsSync(slowSampleFile)) {
  const missingId = fs.readFileSync(slowSampleFile, 'utf8');
  fs.unlinkSync(slowSampleFile);
  setTimeout(() => sample({ slow_missing: missingId }, missingId), 6500);
} else if (lockedConfirmation && name === '--check' && window.active_to_ms) {
  const previous = fs.existsSync(checkedSampleFile) ? fs.readFileSync(checkedSampleFile, 'utf8') : '';
  fs.writeFileSync(checkedSampleFile, previous ? 'locked' : 'initial');
  sample(previous === 'initial' ? { sqlite: { error: 'database is locked' }, checked: true } : { checked: true });
} else if (delayedDelete && name === '--check' && window.active_to_ms && !fs.existsSync(checkedSampleFile)) {
  const audit_started_ms = Date.now();
  fs.writeFileSync(checkedSampleFile, JSON.stringify({ audit_started_ms }));
  const wait = setInterval(() => {
    if (fs.existsSync(deleteStartedFile)) {
      clearInterval(wait);
      sample({ audit_started_ms });
    }
  }, 25);
} else sample(name === '--check' ? { checked: true } : {});
`, { mode: 0o755 });

  let probePeak = 0;
  let retiredProbe;
  let replayed = false;
  let workloadId;
  let workloadDeletes = 0;
  let resetTask;
  let blockedRestartCreate = false;
  let lateFailures = 0;
  let staleProbe;
  const ciIds = [];
  let inventoryAt;
  let inventoryReturnedAt;
  let inventoryAborted = false;
  let cohortInventories = 0;
  const soakStart = () => readRows(eventsFile).find((event) => event.operation === 'soak' && event.outcome === 'start');
  // The inventory request releases the seed failure and stays pending through host retirement.
  const inventoryStarted = Promise.withResolvers();
  const isRetired = (e) => e.operation === 'survival' && e.outcome === 'retired' && e.id === workloadId;
  const committedCreates = new Map();
  const isProbe = (vm) => vm.labels['bench.reliability.role'] === 'recovery-probe';
  const interruptedCreates = new Set();
  let deleteInterruptIssued = false;
  const interruptOperations = probeInterruption === 'create-delete' ? ['create', 'delete']
    : probeInterruption ? [probeInterruption] : [];
  const interruptProbe = (vm, operation) => {
    if (!vm || !interruptOperations.includes(operation) || !isProbe(vm)) return false;
    if (probeInterruption === 'create-delete' && operation === 'delete' &&
        interruptedCreates.has(vm.id) && !deleteInterruptIssued) {
      deleteInterruptIssued = true;
      return true;
    }
    const { active_to_ms } = JSON.parse(readOptional(windowFile) ?? '{}');
    if (!(Date.now() >= active_to_ms - 500 && Date.now() < active_to_ms + 1500)) return false;
    if (probeInterruption === 'create-delete' && operation === 'create') interruptedCreates.add(vm.id);
    return true;
  };
  const api = createServer(async (request, response) => {
    const reply = (status, data) => response.writeHead(status, { 'Content-Type': 'application/json' }).end(JSON.stringify(data));
    const path = new URL(request.url, 'http://localhost');
    const [, , , id, command] = path.pathname.split('/');
    const body = [];
    for await (const chunk of request) body.push(chunk);
    if (path.pathname === '/healthz') return reply(200, {});
    if (parkedVictim) {
      const { victim } = JSON.parse(readOptional(windowFile) ?? '{}');
      if (victim && live.delete(victim)) saveLive();
      if (id && id === victim && ['pause', 'resume', 'exec'].includes(command)) {
        return reply(410, { error: { code: 'sandbox_dead', message: 'sandbox VM exited' } });
      }
    }
    if (request.method === 'DELETE') {
      if (delayedAgent && live.get(id)?.labels['bench.reliability.role'] === 'ci') {
        const elapsed = Date.now() - soakStart()?.time_ms;
        if (elapsed >= 16_000 && elapsed < 21_000) {
          return reply(500, { error: { code: 'runtime_error' } });
        }
      }
      if (vmmInventory === 'slow' && live.get(id)?.labels['bench.reliability.role'] === 'ci' &&
          inventoryAt !== undefined && Date.now() - inventoryAt < 5_500) {
        return reply(500, { error: { code: 'runtime_error' } });
      }
      if (id === workloadId && retirement === 'during-audit') {
        writeFileSync(deleteStartedFile, '');
        await waitForLog(hostFile, (sample) => sample.audit_started_ms !== undefined);
        await sleep(6_000);
      }
      if (id === workloadId && ['fleet-loss', 'last-live', 'unobserved'].includes(retirement) && ++workloadDeletes === 1) {
        if (retirement === 'fleet-loss') staleRows.set(id, live.get(id));
        live.delete(id);
        saveLive();
        return reply(500, { error: { code: 'runtime_error' } });
      }
      if (id === workloadId && retirement === 'last-live') await waitForLog(eventsFile, isRetired);
      if (id === workloadId && retirement === 'fleet-loss') return reply(500, { error: { code: 'runtime_error' } });
      if (interruptProbe(live.get(id), 'delete')) return request.socket.destroy();
      if (replayRetiredProbe && !retiredProbe && live.has(id) && isProbe(live.get(id))) retiredProbe = live.get(id);
      if (lockedConfirmation && !staleProbe && live.has(id) && isProbe(live.get(id))) {
        staleProbe = id;
        staleRows.set(id, live.get(id));
      }
      const existed = live.delete(id);
      saveLive();
      if (id === workloadId && retirement === 'guest-liveness') return reply(404);
      return reply(existed ? 204 : 404);
    }
    const vm = live.get(id);
    if (request.method === 'GET') {
      if (!id && (noSentinel || handoff || vmmInventory)) {
        const faultEvents = readRows(eventsFile).filter((event) => event.operation === 'fault');
        if (faultEvents.at(-1)?.outcome === 'start' && inventoryAt === undefined) {
          cohortInventories++;
          inventoryAt = Date.now();
          response.on('close', () => { inventoryAborted = !response.writableEnded; });
          const items = [...live.values()];
          if (handoff) {
            // Force the first eligible CI guest to retire while inventory is in flight.
            await waitForLog(eventsFile, ({ role, phase, outcome }) =>
              role === 'ci' && phase === 'test' && outcome === 'ok');
            await waitForLog(eventsFile, ({ role, operation, outcome }) =>
              role === 'ci' && operation === 'delete' && outcome === 'ok');
          } else if (vmmInventory === 'stop') {
            await sleep(100);
            run.kill('SIGTERM');
            await sleep(2_000);
          } else if (vmmInventory === 'sentinel-loss') {
            for (const guest of items) {
              if (['agent', 'parked'].includes(guest.labels['bench.reliability.role'])) live.delete(guest.id);
            }
            saveLive();
          } else {
            await sleep(vmmInventory ? 7_000 : 10_000);
          }
          if (response.destroyed) return;
          inventoryReturnedAt = Date.now();
          return reply(200, { items: vmmInventory === 'sentinel-loss' ? [...live.values()] : items });
        }
      }
      if (!id && preexistingPid && blockedRestartCreate && !readOptional(changedPidFile)) {
        writeFileSync(changedPidFile, 'replacement was running before dispatch');
      }
      if (!id && retirement === 'fleet-loss' && workloadId && inventoryAt === undefined) {
        inventoryAt = Date.now();
        inventoryStarted.resolve();
        await waitForLog(eventsFile, isRetired);
        inventoryReturnedAt = Date.now();
      }
      if (id && !vm) return reply(404);
      return id ? response.end(vm.bytes) : reply(200, { items: [...live.values()] });
    }
    if (request.method === 'PUT') {
      if (!vm) return reply(404);
      vm.bytes = Buffer.concat(body);
      return reply(204);
    }
    if (command === 'pause' || command === 'resume') {
      if (failPause && command === 'pause') return reply(500);
      if (!vm) return reply(404);
      const state = command === 'pause' ? 'paused' : 'running';
      if (reattachNode) {
        vm.state = state;
        saveLive();
      }
      return reply(200, { state });
    }
    const data = JSON.parse(Buffer.concat(body));
    if (command === 'exec') {
      if (!vm) return reply(404);
      if (id === workloadId && !['reboot-gap', 'guest-liveness'].includes(retirement)) {
        if (retirement === 'fleet-loss') await inventoryStarted.promise;
        if (retirement === 'last-live' || retirement === 'slow-missing') {
          const create = readRows(eventsFile).find((e) => e.operation === 'create' && e.id === id);
          await waitForLog(hostFile, (sample) => sample.elapsed_ms > create.elapsed_ms + create.duration_ms && sample.cgroups[id]);
        }
        if (retirement === 'slow-missing') {
          writeFileSync(slowSampleFile, id);
          await waitForLog(hostFile, (sample) => sample.slow_missing === id);
        }
        return reply(500, { error: { code: 'runtime_error' } });
      }
      const argv = data.argv;
      if (reattachNode && argv[1] === '/proc/sys/kernel/random/boot_id') {
        return vm.state === 'paused' ? reply(409) : reply(200, { exit_code: 0, stdout: vm.id });
      }
      if (id === workloadId && retirement === 'guest-liveness') {
        if (argv[3] !== 'reliability') return reply(500);
        await sleep(3000);
      }
      if (postRecoveryLoss && vm.labels['bench.reliability.role'] === 'agent' && argv[0] === 'sha256sum') {
        const window = JSON.parse(readOptional(windowFile) ?? '{}');
        if (Date.now() > window.active_to_ms + 3000) {
          if (++lateFailures === 2) {
            live.delete(id);
            saveLive();
          }
          return reply(500);
        }
      }
      if (id === workloadId && retirement === 'reboot-gap' && argv[3] !== 'reliability') {
        await resetTask;
        return reply(404);
      }
      if (collateralDeath && ciIds.includes(id) && argv[3] !== 'reliability') {
        const until = Date.now() + 45_000;
        while (!readOptional(windowFile) && Date.now() < until) await sleep(25);
        const { removed } = JSON.parse(readOptional(windowFile) ?? '{}');
        if (removed?.includes(id)) {
          await waitForLog(eventsFile, (event) => event.operation === 'survival' && event.id === id, 45_000);
          live.delete(id);
          saveLive();
          return reply(404);
        }
        return reply(200, { exit_code: 0, stdout: vm.marker });
      }
      // A CI guest stays healthy until the mock injector actually selects it.
      // Waiting for a host sample here can block a command issued before injection.
      if (name === 'kill-vmm' && JSON.parse(readOptional(windowFile) ?? '{}').victim === id) {
        live.delete(id);
        saveLive();
        return reply(404);
      }
      if (argv[3] === 'reliability') vm.marker = createHash('sha256').update(argv[4]).digest('hex') + '  ' + argv[5];
      if (isProbe(vm)) await sleep(75);
      return reply(200, { exit_code: 0, stdout: vm.marker });
    }
    const idempotencyKey = request.headers['idempotency-key'];
    if (idempotencyKey && committedCreates.has(idempotencyKey)) {
      const replay = committedCreates.get(idempotencyKey);
      return reply(201, { ...replay, labels: data.labels });
    }
    const next = { id: randomUUID(), state: 'running', labels: data.labels, created_at_ms: Date.now(), ready: true };
    if ((noSentinel || (vmmInventory === 'sentinel-loss' && inventoryAt !== undefined)) &&
        ['agent', 'parked'].includes(data.labels['bench.reliability.role'])) {
      return reply(409, { error: { code: 'capacity_exceeded', details: { scope: 'host' } } });
    }
    if (data.labels['bench.reliability.role'] === 'agent') {
      if (delayedAgent) await sleep(Math.max(0, soakStart().time_ms + 22_000 - Date.now()));
    }
    if (handoff && data.labels['bench.reliability.role'] === 'ci') await waitForLog(cohortWaitFile, Boolean);
    if (collateralDeath && data.labels['bench.reliability.role'] === 'ci' && ciIds.length < 2) {
      ciIds.push(next.id);
      writeFileSync(collateralFile, JSON.stringify(ciIds));
    }
    if (name === 'restart-node' && !reattachNode && !isProbe(next) && data.labels['bench.reliability.role'] !== 'pairing') {
      if (!blockedRestartCreate) {
        blockedRestartCreate = true;
        await waitForLog(eventsFile, (e) => e.operation === 'fault' && e.outcome === 'start');
        return reply(500, { error: { code: 'drain_fixture' } });
      }
      return reply(409, { error: { code: 'capacity_exceeded', details: { scope: 'host' } } });
    }
    if (retirement && !isProbe(next) && data.labels['bench.reliability.role'] !== 'pairing') {
      if (workloadId || (retirement === 'during-audit' && !readOptional(checkedSampleFile))) {
        return reply(409, { error: { code: 'capacity_exceeded', details: { scope: 'host' } } });
      }
      workloadId = next.id;
      if (retirement === 'reboot-gap') {
        await waitForLog(eventsFile, (e) => e.operation === 'fault' && e.outcome === 'start');
        // The old runner dispatches the reset while this create is still in flight.
        await sleep(750);
        resetTask = waitForLog(hostFile, (sample) => sample.boot_id === restartedBoot).then(() => {
          staleRows.set(next.id, next);
          live.delete(next.id);
          saveLive();
        });
      }
    }
    if (isProbe(next) && retiredProbe && !replayed) {
      replayed = true;
      return reply(201, retiredProbe);
    }
    if (interruptProbe(next, 'create')) {
      committedCreates.set(idempotencyKey, next);
      live.set(next.id, next);
      probePeak = Math.max(probePeak, [...live.values()].filter(isProbe).length);
      saveLive();
      return request.socket.destroy();
    }
    if (isProbe(next) && name === 'near-full-sandboxes') {
      const window = JSON.parse(readOptional(windowFile) ?? '{}');
      if (Date.now() >= window.active_from_ms && Date.now() < window.active_to_ms) {
        return reply(409, { error: { code: 'capacity_exceeded', details: { scope: 'host', resource: 'disk' } } });
      }
    }
    live.set(next.id, next);
    probePeak = Math.max(probePeak, [...live.values()].filter(isProbe).length);
    saveLive();
    return reply(201, next);
  });
  api.listen(0, '127.0.0.1');
  t.after(() => { api.closeAllConnections(); api.close(); });
  await once(api, 'listening');
  const preload = handoff || parkedVictim || collateralDeath ? ['--import', runnerSetup] : [];
  const run = spawn(process.execPath, [...preload, fileURLToPath(new URL('./run.mjs', import.meta.url)), '--local',
    '--host-script', '/fake/host.py', '--density', density, '--seconds', String(seconds), '--out', out, '--fraction', '1',
    '--fault-plan', plan, '--approve-faults', '--approve-delete-created', '--probe-interval-ms', '250',
    ...(cloneFailure ? ['--clone-hook', cloneHook, '--clone-at', '1'] : [])], {
    env: { ...process.env, PATH: [dir, process.env.PATH].join(delimiter), PP_BENCH_URL: `http://127.0.0.1:${api.address().port}`,
      PP_BENCH_OPERATE_TOKEN: 'unused-fixture', PP_BENCH_ADMIN_TOKEN: 'unused-fixture' },
  });
  t.after(() => run.kill());
  let stderr = '';
  run.stderr.setEncoding('utf8').on('data', (chunk) => { stderr += chunk; });
  run.stdout.resume();
  const closed = once(run, 'close');
  const reportFile = join(out, 'report.json');
  const slow = ['fleet-loss', 'reboot-gap', 'during-audit'].includes(retirement) || probeInterruption === 'create-delete';
  const until = Date.now() + (naturalFinish ? (seconds + 20) * 1000 : slow ? 110_000 : 70_000);
  const finished = naturalFinish ? () => false : name ? () => JSON.parse(readOptional(reportFile) ?? '{}').faults?.length
    : cloneFailure ? () => readRows(eventsFile).some((event) => event.operation === 'clone-init' && event.outcome === 'failed')
    : retirement === 'slow-missing' ? () => readRows(hostFile).some((sample) => sample.slow_missing)
    : () => readRows(eventsFile).some((e) => e.operation === 'delete' && e.id === workloadId && e.status === 404);
  while (run.exitCode === null && Date.now() < until && !finished()) {
    await sleep(100);
  }
  if (run.exitCode === null) run.kill('SIGTERM');
  const [code] = await closed;
  const report = JSON.parse(readFileSync(reportFile, 'utf8'));
  assert.equal(code, 0, stderr || JSON.stringify({ error: report.error, cleanup: report.cleanup_error, archive: report.archive_error }));
  assert.equal(live.size, 0, 'fixture sandboxes remained after cleanup');
  const { inputs, events: archivedEvents, host: archivedHost } = report.raw_evidence;
  const archivedInputs = JSON.parse(readFileSync(join(out, inputs), 'utf8'));
  assert.equal(archivedInputs.run_id, report.run_id);
  assert.equal(archivedInputs.host_helper_sha256, helperSha);
  assert.deepEqual(archivedInputs.fault_plan.map((fault) => fault.name), name ? [name] : []);
  for (const [archive, original] of [[archivedEvents, eventsFile], [archivedHost, hostFile]]) {
    assert.deepEqual(gunzipSync(readFileSync(join(out, archive))), readFileSync(original));
  }
  const events = readRows(eventsFile);
  const boundaries = events.filter(({ operation }) => operation === 'soak');
  assert.deepEqual(boundaries.map(({ outcome, run_id }) => [outcome, run_id]),
    [['start', archivedInputs.run_id], ['finish', archivedInputs.run_id]]);
  const summary = readFileSync(join(out, 'summary.md'), 'utf8');
  return { report, events, summary, probePeak, retiredProbe, workloadId, inventoryAt, inventoryReturnedAt,
    cohortInventories, cohortTimer: readRows(cohortTimerFile)[0], inventoryAborted,
    samples: readRows(hostFile) };
}

function readOptional(file) {
  try {
    return readFileSync(file, 'utf8');
  } catch (error) {
    if (error.code !== 'ENOENT') throw error;
  }
}

function readRows(file) {
  return (readOptional(file) ?? '').split('\n').slice(0, -1).map(JSON.parse);
}

async function waitForLog(file, predicate, timeout = 20_000) {
  const deadline = Date.now() + timeout;
  while (!readRows(file).some(predicate)) {
    assert.ok(Date.now() < deadline, 'Timed out waiting for a fixture log entry in ' + file);
    await sleep(25);
  }
}

test('a failed clone hook archives its exit code and redacted stdout and stderr', { ...fixtureOptions, timeout: 90_000 }, async (t) => {
  const { events, report } = await runFaultScenario(t, undefined, 1, { cloneFailure: true });
  assert.equal(report.clone_init.status, 'fail');
  const failure = events.find(({ operation, outcome }) => operation === 'clone-init' && outcome === 'failed');
  assert.deepEqual(failure.hook_failure, { exit_code: 101, stdout: 'running 1 test\n[redacted]',
    stderr: 'Device or resource busy (os error 16)\n[redacted]' });
  assert.doesNotMatch(JSON.stringify(events), /opaque-fixture/);
});

test('fault probes exercise a single occupied workload lane, Pilot and storage admission',
  { ...fixtureOptions, concurrency: 5, timeout: 120_000 }, async (t) => {
    await Promise.all([
      ['pilot-loss', 2], ['near-full-sandboxes', 2], ['pilot-loss', 1],
      ['kill-server', 2, 'create'], ['kill-server', 2, 'delete'],
    ].map(([name, admissionLimit, probeInterruption]) => t.test(
      `${name} with admission limit ${admissionLimit}${probeInterruption ? ' and failed probe ' + probeInterruption : ''}`, async (t) => {
      const { report, events, summary, probePeak } = await runFaultScenario(t, name, admissionLimit, { probeInterruption });
      const [fault] = report.faults;
      assert.equal(report.error, undefined);
      assert.equal(report.cleanup_error, undefined);
      assert.equal(report.target, 1);
      assert.equal(report.fraction_actual, 1);
      assert.equal(report.recovery_probes.slot_reserved, admissionLimit > 1);
      const agent = events.find((e) => e.operation === 'create' && e.role === 'agent');
      assert.deepEqual(fault.before, [agent.id]);
      assert.ok(events.find((e) => e.operation === 'delete' && e.id === agent.id).time_ms >= fault.end);
      const workload = events.filter((e) => e.role !== 'recovery-probe');
      assert.equal(report.slis.all.create.attempts, workload.filter((e) => e.operation === 'create').length);
      assert.equal(report.slis.all.exec.attempts, workload.filter((e) => e.operation === 'exec').length);
      assert.equal(report.slis.all.delete.attempts, workload.filter((e) => e.operation === 'delete').length);
      let lower = 0;
      let upper = 0;
      for (const create of workload.filter((e) => e.operation === 'create')) {
        const deleted = workload.find((e) => e.operation === 'delete' && e.id === create.id);
        const seeded = workload.find((e) => e.phase === 'fsync-marker' && e.id === create.id);
        const end = Math.min(deleted.elapsed_ms, report.measured_ms);
        lower += end - seeded.elapsed_ms;
        upper += end - create.elapsed_ms - create.duration_ms;
      }
      const sandboxMs = report.slis.all.survival.sandbox_hours * 3_600_000;
      assert.ok(sandboxMs >= lower && sandboxMs <= upper, JSON.stringify({ lower, sandboxMs, upper }));
      if (admissionLimit === 1) {
        assert.equal(fault.recovery.status, 'unobserved');
        assert.equal(fault.recovery_ms, null);
        assert.equal(fault.status, 'incomplete');
        assert.ok(!report.gate.failed.includes(name));
        assert.equal(fault.probes_during.create_attempts, 0);
        assert.equal(fault.checks.find((c) => c.name === 'local data plane available during injected interval').passed, null);
        assert.match(summary, /unobserved \(no configured admission slot.*\| 0 \/ 0 \|/);
        assert.equal(probePeak, 0);
        return;
      }
      assert.equal(probePeak, 1);
      assert.equal(fault.status, 'pass', JSON.stringify(fault.checks.filter((c) => !c.passed)));
      assert.equal(scoreFault(fault, report.evidence_format), 'pass', 'archived evidence reproduces the runner score');
      assert.equal(fault.recovery.status, 'recovered');
      assert.ok(fault.recovery.round_trip_ms > 0);
      const recovered = events.filter((e) => e.operation === 'recovery-probe' && e.outcome === 'ok' &&
        e.phase !== 'probe-cleanup' && e.started_ms >= fault.injection.active_to_ms);
      assert.equal(recovered.length, 3);
      assert.equal(new Set(recovered.map((e) => e.id)).size, 3);
      for (const trip of recovered) {
        assert.ok(trip.attempt_id);
        const evidence = events.filter((e) => e.attempt_id === trip.attempt_id && e.role === 'recovery-probe');
        assert.ok(evidence.some((e) => e.operation === 'create' && e.id === trip.id && e.outcome === 'ok'));
        assert.ok(evidence.some((e) => e.operation === 'exec' && e.id === trip.id &&
          e.phase === 'fsync-marker' && e.outcome === 'ok'));
      }
      if (probeInterruption === 'create' || probeInterruption === 'create-delete') {
        const reconciled = events.find((e) => e.operation === 'create' && e.phase === 'probe-reconcile' && e.outcome === 'ok');
        assert.ok(reconciled);
        assert.ok(recovered.every((e) => e.id !== reconciled.id));
        const reconciledTrips = events.filter((e) => e.operation === 'recovery-probe' && e.outcome === 'ok' &&
          e.phase !== 'probe-cleanup' && e.id === reconciled.id);
        assert.equal(reconciledTrips.length, 0);
      }
      if (probeInterruption === 'delete' || probeInterruption === 'create-delete') {
        const failedCleanup = events.filter((e) => e.operation === 'recovery-probe' && e.phase === 'probe-cleanup' &&
          e.outcome === 'failed' && e.started_ms >= fault.injection.active_to_ms);
        assert.ok(failedCleanup.length >= 1);
        assert.ok(events.some((e) => e.operation === 'recovery-probe' && e.phase === 'probe-cleanup' &&
          e.outcome === 'ok' && e.id === failedCleanup[0].id && e.started_ms > failedCleanup[0].started_ms));
        assert.ok(events.some((e) => e.operation === 'recovery-probe' && e.outcome === 'ok' &&
          e.phase !== 'probe-cleanup' && e.id === failedCleanup[0].id));
      }
      if (name === 'pilot-loss') {
        assert.ok(fault.probes_during.verified_round_trips > 0);
        assert.equal(fault.recovery_ms, 0);
      } else if (name === 'near-full-sandboxes') {
        assert.ok(fault.probes_during.capacity_rejections > 0);
        assert.equal(fault.probes_during.capacity_by_scope.host, fault.probes_during.capacity_rejections);
        assert.equal(fault.probes_during.verified_round_trips, 0);
        assert.equal(report.slis.all.create.capacity, 0);
      }
    })));
  });

test('fleet-loss audit detects a stale row for a sandbox that starts retiring during inventory',
  { ...fixtureOptions, timeout: 120_000 }, async (t) => {
  const { report, events, samples, workloadId, inventoryAt, inventoryReturnedAt } =
    await runFaultScenario(t, 'kill-node', 1, { retirement: 'fleet-loss' });
  const [fault] = report.faults;
  const deleted = events.find((e) => e.operation === 'delete' && e.id === workloadId);
  const retired = events.find((e) => e.operation === 'survival' && e.id === workloadId && e.outcome === 'retired');
  assert.ok(inventoryAt <= deleted.started_ms && deleted.started_ms < inventoryReturnedAt);
  assert.ok(retired.time_ms <= inventoryReturnedAt);
  assert.ok(!fault.before.includes(workloadId));
  assert.ok(!fault.pendingRetirementAtStart.includes(workloadId));
  assert.equal(samples.at(-1).cgroups[workloadId], undefined);
  assert.ok(samples.at(-1).sqlite.active[workloadId]);
  assert.deepEqual(fault.leaks, ['SQLite active ' + workloadId]);
  assert.equal(fault.checks.find((c) => c.name === 'no fault resource leaks').passed, false);
});

test('reboot dispatch waits for in-flight admission and audits its stale row after the reset',
  { ...fixtureOptions, timeout: 120_000 }, async (t) => {
  const { report, events, samples, workloadId } = await runFaultScenario(t, 'reboot', 1, { retirement: 'reboot-gap' });
  const [fault] = report.faults;
  const created = events.find((e) => e.operation === 'create' && e.id === workloadId);
  assert.ok(created.started_ms < fault.start && created.time_ms >= fault.start);
  assert.ok(created.time_ms <= fault.injection.dispatch_ms);
  assert.equal(fault.injection.reset_scheduled_unix_ms - fault.injection.dispatch_ms, 2000);
  assert.ok(fault.fleet_before_injection.includes(workloadId));
  assert.ok(samples.some((sample) => sample.boot_id === restartedBoot &&
    !sample.cgroups[workloadId] && sample.sqlite.active[workloadId]));
  assert.deepEqual(fault.leaks, ['SQLite active ' + workloadId]);
});

test('a DELETE starting during the audit snapshot has time to clear before leak confirmation',
  { ...fixtureOptions, timeout: 120_000 }, async (t) => {
  const { report, events, samples, workloadId } = await runFaultScenario(t, 'kill-server', 1, { retirement: 'during-audit' });
  const [fault] = report.faults;
  const deleted = events.find((e) => e.operation === 'delete' && e.id === workloadId);
  const first = samples.find((sample) => sample.audit_started_ms !== undefined);
  assert.ok(first.audit_started_ms <= deleted.started_ms);
  assert.ok(deleted.started_ms <= first.runner_unix_ms && first.runner_unix_ms < deleted.time_ms);
  assert.ok(first.sqlite.active[workloadId] && first.cgroups[workloadId]?.length);
  const confirmation = samples.find((sample) => sample.checked && sample.fault === fault.index);
  assert.ok(confirmation.unix_ms - deleted.started_ms >= 29_990);
  assert.equal(confirmation.sqlite.active[workloadId], undefined);
  assert.deepEqual(fault.leaks, []);
  assert.equal(fault.checks.find((c) => c.name === 'no fault resource leaks').passed, true);
});

test('round-6 fault and sampling regressions', { ...fixtureOptions, concurrency: 4, timeout: 120_000 }, async (t) => {
  await Promise.all([
    t.test('a locked confirmation marks an otherwise passing fault incomplete', async (t) => {
      const { report, samples } = await runFaultScenario(t, 'kill-server', 2, { lockedConfirmation: true });
      const [fault] = report.faults;
    assert.ok(samples.some((sample) => sample.fault === fault.index && /^sha256:/.test(sample.sqlite.error)));
      assert.equal(fault.status, 'incomplete');
      assert.equal(fault.leaks, null);
      assert.equal(fault.resource_audit.status, 'incomplete');
      assert.equal(fault.resource_audit.reason, 'SQLite inventory unavailable');
      assert.ok(fault.resource_audit.possible_leaks.some((finding) => finding.startsWith('SQLite active ')));
      assert.equal(fault.checks.find((check) => check.name === 'no fault resource leaks').passed, null);
    }),
    t.test('restart-node holds admission until the new PID and counts pre-injection HTTP failures as steady', async (t) => {
      const { report, events, samples } = await runFaultScenario(t, 'restart-node', 1);
      const [fault] = report.faults;
      const creates = events.filter((event) => event.operation === 'create' && event.role !== 'recovery-probe');
      const [drained, resumed] = creates;
      const replacement = samples.find((sample) => sample.services['paperplanes-node']?.pid === 102);
      assert.equal(drained.status, 500);
      assert.ok(drained.started_ms < fault.admission_pause_unix_ms);
      assert.ok(drained.time_ms >= fault.admission_pause_unix_ms && drained.time_ms <= fault.injection_unix_ms);
      assert.equal(drained.fault, undefined);
      assert.equal(report.slis.steady.create.failed, 1);
      assert.ok(replacement && resumed);
      assert.ok(replacement.runner_unix_ms >= fault.injection.node_ready_ms);
      assert.ok(resumed.started_ms >= replacement.runner_unix_ms);
      assert.ok(fault.generation_observed_unix_ms >= replacement.runner_unix_ms);
    }),
    t.test('one slow missing host sample leaves sandbox exposure open', async (t) => {
      const { report, events, samples, workloadId } =
        await runFaultScenario(t, undefined, 1, { retirement: 'slow-missing' });
      const missing = samples.find((sample) => sample.slow_missing === workloadId);
      const create = events.find((e) => e.operation === 'create' && e.id === workloadId);
      const firstAbsentExposure = missing.elapsed_ms - create.elapsed_ms - create.duration_ms;
      assert.ok(!events.some((e) => e.operation === 'survival' && e.id === workloadId));
      assert.ok(report.slis.all.survival.sandbox_hours * 3_600_000 > firstAbsentExposure + 5_000);
    }),
    t.test('two workload lanes dispatch only the CI victim and preserve the agent marker', async (t) => {
      const { report, events, samples } = await runFaultScenario(t, 'kill-vmm', 3);
      const [fault] = report.faults;
      assert.ok(fault, 'kill-vmm did not produce a fault report');
      const faultDetails = JSON.stringify({ status: fault.status, checks: fault.checks, audit: fault.resource_audit });
      const dispatch = events.find(({ operation, outcome }) => operation === 'fault' && outcome === 'inject');
      assert.ok(dispatch, 'kill-vmm dispatch missing: ' + faultDetails);
      assert.ok(fault.injection, 'kill-vmm injector result missing: ' + faultDetails);
      const victim = dispatch.cohort.find(({ id }) => id === fault.injection.victim);
      const sentinel = dispatch.cohort.find(({ role }) => role === 'agent');
      assert.equal(victim?.role, 'ci');
      assert.ok(sentinel);
      assert.deepEqual(fault.injection.dispatched, [victim.id]);
      assert.deepEqual(fault.vmm_targets, [victim.id]);
      assert.ok(events.some((event) => event.role === 'ci' && event.phase === 'fixture' &&
        event.outcome === 'ok' && event.time_ms < fault.injection.dispatch_ms), 'CI work completes before dispatch');
      assert.ok(events.some((event) => event.operation === 'survival' && event.id === victim.id &&
        event.outcome === 'planned-loss'));
      const firstMissing = samples.find((sample) => sample.fault === fault.index &&
        sample.mock_victim === victim.id && !sample.cgroups[victim.id] && sample.cgroups[sentinel.id]);
      assert.ok(firstMissing && firstMissing.runner_unix_ms <= fault.injection.reported_ms);
      const heartbeat = events.find((event) => event.id === sentinel.id && event.phase === 'heartbeat' &&
        event.outcome === 'ok' && event.started_ms > fault.injection.dispatch_ms);
      assert.ok(heartbeat);
      assert.match(heartbeat.marker_expected_sha256, /^[a-f0-9]{64}$/);
      assert.equal(heartbeat.marker_observed_sha256, heartbeat.marker_expected_sha256);
      const sentinelCheck = fault.checks.find((check) => check.name === 'surviving sentinels preserved');
      assert.ok(sentinelCheck, 'kill-vmm sentinel check missing: ' + faultDetails);
      assert.equal(sentinelCheck.passed, true);
      assert.equal(fault.status, 'pass');
    }),
  ]);
});

test('kill-vmm cohort selection', { ...fixtureOptions, concurrency: 3, timeout: 120_000 }, async (t) => {
  await Promise.all([
    t.test('CI DELETE failures remain steady while the sentinel is unavailable', async (t) => {
      const { report, events } = await runFaultScenario(t, 'kill-vmm', 3, { vmmCohort: 'delete-failures' });
      const failedDeletes = events.filter(({ operation, role, status }) =>
        operation === 'delete' && role === 'ci' && status === 500);
      assert.ok(failedDeletes.length > 0, 'the CI lane must attempt ordinary retirement before the sentinel is ready');
      assert.ok(failedDeletes.every(({ fault }) => fault === undefined));
      assert.equal(report.slis.steady.delete.failed, failedDeletes.length);
      assert.ok(report.gate.failed.includes('delete'));
    }),
    t.test('seeding wakes selection and dispatch uses the cohort after inventory', async (t) => {
      const { report, events, cohortInventories, cohortTimer, inventoryReturnedAt } =
        await runFaultScenario(t, 'kill-vmm', 3, { vmmCohort: 'handoff' });
      const [fault] = report.faults;
      assert.ok(cohortTimer, 'the fixture delayed the first cohort timer');
      assert.ok(fault?.injection, 'the seeded cohort must reach dispatch');
      assert.ok(fault.injection_unix_ms < cohortTimer.time_ms, 'seeding must wake the selector before its timer');
      const { victim, dispatched } = fault.injection;
      assert.deepEqual(dispatched, [victim]);
      assert.equal(cohortInventories, 1);
      assert.ok(events.some(({ id, phase, outcome }) => id === victim && phase === 'fsync-marker' && outcome === 'ok'));
      assert.ok(events.some(({ id, role, operation, outcome, time_ms }) =>
        id !== victim && role === 'ci' && operation === 'delete' && outcome === 'ok' && time_ms <= inventoryReturnedAt),
        'the first eligible guest must be free to retire during inventory');
      assert.ok(!events.some(({ id, operation, elapsed_ms }) =>
        id === victim && operation === 'delete' && elapsed_ms < fault.elapsed_start_ms),
        'the selected victim must be live at dispatch');
      assert.equal(fault.status, 'pass');
    }),
    t.test('selection timeout records a failure before requesting inventory', async (t) => {
      const { report, events, cohortInventories } =
        await runFaultScenario(t, 'kill-vmm', 3, { vmmCohort: 'timeout' });
      const [fault] = report.faults;
      assert.equal(fault.status, 'fail');
      assert.equal(cohortInventories, 0);
      assert.deepEqual(fault.checks.find(({ name }) => name === 'VMM cohort available'), {
        name: 'VMM cohort available', passed: false,
        evidence: 'VMM loss requires a seeded victim and a separate agent or parked sentinel',
      });
      assert.ok(!events.some(({ operation, outcome }) => operation === 'fault' && outcome === 'inject'));
    }),
  ]);
});

test('kill-vmm inventory ordering', { ...fixtureOptions, concurrency: 4, timeout: 120_000 }, async (t) => {
  await Promise.all([
    t.test('CI DELETE failures remain steady during slow inventory', async (t) => {
      const { report, events, inventoryAt, inventoryReturnedAt } =
        await runFaultScenario(t, 'kill-vmm', 3, { vmmInventory: 'slow' });
      const failedDeletes = events.filter(({ operation, role, status }) =>
        operation === 'delete' && role === 'ci' && status === 500);
      assert.ok(failedDeletes.length > 0, 'CI retirement must proceed during inventory');
      assert.ok(failedDeletes.every(({ fault, started_ms }) =>
        fault === undefined && started_ms >= inventoryAt && started_ms <= inventoryReturnedAt));
      assert.equal(report.slis.steady.delete.failed, failedDeletes.length);
      assert.ok(report.gate.failed.includes('delete'));
    }),
    ...[
      ['SIGTERM', 'stop', {}],
      ['the soak deadline', 'deadline', { seconds: 60, faultAt: 57, naturalFinish: true }],
    ].map(([reason, vmmInventory, schedule]) => t.test(`${reason} cancels pending inventory without dispatch`, async (t) => {
      const { events, inventoryAt, inventoryAborted } =
        await runFaultScenario(t, 'kill-vmm', 3, { vmmInventory, ...schedule });
      assert.ok(inventoryAt, 'the fixture reached inventory before stopping');
      assert.ok(!events.some(({ operation, outcome }) => operation === 'fault' && outcome === 'inject'),
        'the runner must not dispatch after the soak stops');
      assert.equal(inventoryAborted, true, 'the runner must abort the pending request');
    })),
    t.test('a sentinel missing from inventory prevents dispatch', async (t) => {
      const { report, events, inventoryReturnedAt } =
        await runFaultScenario(t, 'kill-vmm', 3, { vmmInventory: 'sentinel-loss' });
      assert.ok(inventoryReturnedAt, 'the fixture returned inventory without the sentinel');
      assert.ok(!events.some(({ operation, outcome }) => operation === 'fault' && outcome === 'inject'));
      assert.equal(report.faults[0].checks.find(({ name }) => name === 'VMM cohort available')?.passed, false);
    }),
  ]);
});

test('reattaching node restart witnesses every guest and restores parked state', { ...fixtureOptions, timeout: 120_000 }, async (t) => {
  const { report, events } = await runFaultScenario(t, 'restart-node', 4, { reattachNode: true });
  const [fault] = report.faults;
  assert.equal(fault.status, 'pass', JSON.stringify(fault.checks.filter(({ passed }) => !passed)));
  assert.equal(fault.checks.find(({ name }) => name === nodeContinuityCheck).passed, true);
  assert.ok(fault.fleet_before_injection.length >= 2);
  const parked = events.find((row) => row.operation === 'create' && row.outcome === 'ok' && row.role === 'parked').id;
  const [pre, post] = events.filter((row) => row.id === parked && row.outcome.startsWith('node-probe-'));
  assert.equal(pre.boot_id, post.boot_id);
  assert.ok(events.some((row) => row.id === parked && row.operation === 'pause' && row.outcome === 'ok' &&
    row.elapsed_ms > post.elapsed_ms));
});

test('kill-vmm retires a parked lane at dispatch before the host confirms the victim loss',
  { ...fixtureOptions, timeout: 120_000 }, async (t) => {
    const { report, events } = await runFaultScenario(t, 'kill-vmm', 6, { parkedVmmVictim: true, faultAt: 19 });
    const [fault] = report.faults;
    const victim = events.find((event) => event.id === fault.injection.victim && event.operation === 'create');
    assert.equal(victim.role, 'parked');
    assert.ok(events.some((event) => event.id === victim.id && event.operation === 'pause' && event.outcome === 'ok'));
    const attempts = events.filter((event) => event.id === victim.id && event.elapsed_ms >= fault.elapsed_start_ms &&
      ['pause', 'resume', 'exec'].includes(event.operation));
    assert.deepEqual(attempts.map(({ operation, status }) => ({ operation, status })), []);
    assert.ok(events.some((event) => event.id === victim.id && event.outcome === 'planned-loss'));
    assert.equal(fault.status, 'pass');
  });

test('a kill-vmm hook can choose an eligible parked victim', { ...fixtureOptions, timeout: 120_000 }, async (t) => {
  const { report, events } = await runFaultScenario(t, 'kill-vmm', 6, { parkedVmmHook: true, faultAt: 19 });
  const [fault] = report.faults;
  assert.ok(fault?.injection?.victim, 'the custom injector must report its victim');
  const { victim } = fault.injection;
  assert.equal(events.find((event) => event.id === victim && event.operation === 'create')?.role, 'parked');
  assert.ok(fault.vmm_targets.includes(victim), 'the reported victim must be one of the eligible targets');
  assert.ok(events.some((event) => event.id === victim && event.outcome === 'planned-loss'));
  assert.equal(fault.status, 'pass', JSON.stringify(fault.checks.filter(({ passed }) => !passed)));
});

test('a live upgrade resumes workload sessions before scoring their real heartbeats', { ...fixtureOptions, timeout: 120_000 }, async (t) => {
  const { report, events, samples } = await runFaultScenario(t, 'upgrade', 4, { reattachNode: true, seconds: 80, naturalFinish: true });
  const [fault] = report.faults;
  assert.equal(fault.status, 'pass', JSON.stringify(fault.checks.filter(({ passed }) => !passed)));
  const inject = events.find((row) => row.operation === 'fault' && row.outcome === 'inject');
  const verified = events.find((row) => row.operation === 'fault' && row.outcome === 'runtime-build');
  const continuity = fault.checks.find(({ name }) => name === nodeContinuityCheck);
  assert.equal(continuity.passed, true);
  assert.deepEqual(new Set(continuity.evidence.map(({ id }) => id)), new Set(inject.fleet));
  for (const id of inject.fleet) {
    const [before, after] = events.filter((row) => row.operation === 'fault' && row.id === id && row.outcome.startsWith('node-probe-'));
    assert.ok(before.observed_elapsed_ms <= inject.elapsed_ms);
    assert.ok(after.elapsed_ms >= verified.observed_elapsed_ms);
    assert.equal(before.boot_id, after.boot_id);
  }
  for (const vm of inject.cohort.filter(({ role }) => ['agent', 'parked'].includes(role))) {
    assert.ok(events.some((row) => row.id === vm.id && row.phase === 'heartbeat' && row.outcome === 'ok' &&
      row.elapsed_ms > verified.observed_elapsed_ms && row.observed_elapsed_ms < fault.elapsed_end_ms), vm.role);
  }
  const finish = events.find((row) => row.operation === 'soak' && row.outcome === 'finish');
  assert.equal(finish.measured_ms, 80_000);
  assert.ok(samples.some((row) => row.elapsed_ms >= finish.measured_ms &&
    row.observed_elapsed_ms <= finish.runtime_requested_elapsed_ms), 'identity coverage closes before the final cleanup');
});

test('round-8 runner regressions', { ...fixtureOptions, concurrency: 2, timeout: 120_000 }, async (t) => {
  await Promise.all([
    t.test('a node PID already ready before hook dispatch cannot prove replacement', async (t) => {
      const { report, events } = await runFaultScenario(t, 'restart-node', 1,
        { restartHook: true, preexistingPid: true, seconds: 60 });
      const [fault] = report.faults;
      assert.equal(fault.generation, undefined);
      assert.equal(fault.status, 'incomplete');
      assert.ok(events.some((event) => event.outcome === 'generation-captured' && event.pid === 102 &&
        event.time_ms <= fault.injection_unix_ms));
      assert.equal(report.run_incomplete, true);
      assert.ok(!events.some((event) => event.operation === 'create' && event.role !== 'recovery-probe' &&
        event.started_ms >= fault.injection_unix_ms));
    }),
    t.test('kill-vmm flags an unexpected CI death and failed pauses give no parked coverage', async (t) => {
      const { report, events } = await runFaultScenario(t, 'kill-vmm', 6, { collateralDeath: true, failPause: true });
      const [fault] = report.faults;
      const collateral = events.find((event) => event.operation === 'survival' && event.role === 'ci' &&
        event.id !== fault.injection.victim && event.outcome === 'death');
      assert.ok(collateral, 'the host confirmed a second CI death');
      assert.ok(events.some((event) => event.operation === 'survival' && event.id === fault.injection.victim &&
        event.role === 'ci' && event.outcome === 'planned-loss'));
      assert.deepEqual(fault.unexpected_deaths, [collateral.id]);
      assert.equal(fault.checks.find((check) => check.name === 'surviving sentinels preserved').passed, true);
      assert.equal(fault.status, 'fail');
      assert.ok(events.some((event) => event.operation === 'pause' && event.status === 500 && event.fault === undefined));
      assert.equal(report.steady_all_roles_ms, 0);
      assert.ok(report.slis.steady.pause.failed > 0);
      assert.ok(report.gate.failed.includes('pause'));
    }),
  ]);
});

test('round-7 runner regressions', { ...fixtureOptions, concurrency: 5, timeout: 120_000 }, async (t) => {
  await Promise.all([
    t.test('hook restarts with no service output keep admission closed until a ready node replaces the old PID', async (t) => {
      const { report, events, samples } = await runFaultScenario(t, 'restart-node', 1, { restartHook: true });
      const [fault] = report.faults;
      assert.equal(fault.injection.service, undefined);
      const resumed = events.filter((event) => event.operation === 'create' && event.role !== 'recovery-probe')[1];
      const replacement = samples.find((sample) => sample.services['paperplanes-node']?.pid === 102);
      assert.ok(replacement && resumed);
      assert.ok(resumed.started_ms >= replacement.runner_unix_ms);
      assert.ok(fault.generation_observed_unix_ms >= fault.injection.node_ready_ms);
    }),
    t.test('a restart hook whose replacement misses the deadline ends the run incomplete with admission closed', async (t) => {
      const { report, events } = await runFaultScenario(t, 'restart-node', 1, { restartHook: 'expired', seconds: 60 });
      const [fault] = report.faults;
      assert.equal(report.run_incomplete, true);
      assert.equal(fault.status, 'incomplete');
      assert.equal(fault.recovery.reason, 'replacement generation unobserved');
      assert.ok(!events.some((event) => event.operation === 'create' && event.role !== 'recovery-probe' &&
        event.started_ms >= fault.injection_unix_ms));
    }),
    t.test('workload failures and an unexpected death after recovery still fail the steady gate', async (t) => {
      const { report, events } = await runFaultScenario(t, 'kill-server', 2, { postRecoveryLoss: true });
      const [fault] = report.faults;
      assert.equal(fault.recovery.status, 'recovered');
      assert.ok(fault.sli_end_elapsed_ms < fault.elapsed_end_ms);
      assert.equal(events.filter((event) => event.operation === 'exec' && event.phase === 'heartbeat' &&
        event.status === 500 && event.elapsed_ms >= fault.sli_end_elapsed_ms).length, 2);
      assert.ok(report.slis.steady.exec.failed >= 2);
      assert.equal(report.slis.steady.survival.unexpected_deaths, 1);
      assert.ok(report.gate.failed.includes('exec success'));
      assert.ok(report.gate.failed.includes('sandbox survival'));
    }),
    t.test('a soak ending before the full reconciliation grace marks the audit incomplete', async (t) => {
      const { report } = await runFaultScenario(t, 'kill-server', 2, { seconds: 60, faultAt: 35 });
      const [fault] = report.faults;
      assert.equal(fault.recovery.status, 'recovered');
      assert.equal(fault.resource_audit.status, 'incomplete');
      assert.equal(fault.resource_audit.reason, 'soak ended before reconciliation grace elapsed');
      assert.equal(fault.status, 'incomplete');
    }),
    t.test('a successful three-second guest exec survives a subsequent 404 in the exposure accounting', async (t) => {
      const { report, events, samples, workloadId } =
        await runFaultScenario(t, undefined, 1, { retirement: 'guest-liveness' });
      const related = events.filter((event) => event.id === workloadId);
      const marker = related.find((event) => event.operation === 'exec' && event.phase === 'fsync-marker');
      assert.equal(marker.outcome, 'ok');
      assert.ok(marker.duration_ms >= 2900);
      assert.ok(related.some((event) => event.operation === 'delete' && event.status === 404));
      assert.ok(samples.every((sample) => !sample.cgroups[workloadId]));
      assert.ok(report.slis.all.survival.sandbox_hours * 3_600_000 >= 2900);
    }),
  ]);
});

for (const retirement of ['last-live', 'unobserved']) {
  test('a retirement DELETE 404 ends exposure at ' + (retirement === 'last-live' ? 'the confirmed loss' : 'creation acknowledgement'),
    { ...fixtureOptions, timeout: 60_000 }, async (t) => {
    const { report, events, samples, workloadId } = await runFaultScenario(t, undefined, 1, { retirement });
    const related = events.filter((e) => e.id === workloadId);
    const created = related.find((e) => e.operation === 'create' && e.outcome === 'ok');
    assert.ok(created);
    assert.deepEqual(related.filter((e) => e.operation === 'delete').map((e) => e.status), [500, 404]);
    const lastLive = samples.findLast((sample) => sample.elapsed_ms !== null && sample.cgroups[workloadId]);
    const sandboxMs = report.slis.all.survival.sandbox_hours * 3_600_000;
    if (retirement === 'last-live') {
      assert.ok(lastLive);
      const loss = related.find((e) => e.operation === 'survival' && e.outcome === 'retired');
      assert.ok(loss && loss.elapsed_ms > lastLive.elapsed_ms);
      const expectedMs = loss.elapsed_ms - (created.elapsed_ms + created.duration_ms);
      assert.ok(Math.abs(sandboxMs - expectedMs) < 100, JSON.stringify({ sandboxMs, expectedMs }));
    } else {
      assert.equal(lastLive, undefined);
      assert.equal(sandboxMs, 0);
    }
  });
}

test('already-acknowledged probe ids are ignored when the API replays a retired create',
  { ...fixtureOptions, timeout: 120_000 }, async (t) => {
  const { events, retiredProbe } = await runFaultScenario(t, 'kill-server', 2, { replayRetiredProbe: true });
  assert.ok(retiredProbe);
  const related = events.filter((e) => e.id === retiredProbe.id);
  const creates = related.filter((e) => e.operation === 'create');
  assert.equal(creates.length, 2);
  assert.ok(creates.every((e) => e.outcome === 'ok'));
  assert.notEqual(creates[0].key, creates[1].key);
  assert.deepEqual(related.filter((e) => e.operation === 'exec').map((e) => e.outcome), ['ok']);
  assert.deepEqual(related.filter((e) => e.operation === 'delete').map((e) => e.status), [204]);
  assert.ok(related.findIndex((e) => e.status === 204) < related.indexOf(creates[1]));
});

test('recovery probes tolerate a replayed create followed by a delayed delete',
  { ...fixtureOptions, timeout: 120_000 }, async (t) => {
  const { report, events } = await runFaultScenario(t, 'kill-server', 2, { probeInterruption: 'create-delete' });
  const [fault] = report.faults;
  assert.equal(fault.status, 'pass');
  const reconciled = events.find((e) => e.operation === 'create' && e.phase === 'probe-reconcile' && e.outcome === 'ok');
  assert.ok(reconciled);
  const failedCleanup = events.filter((e) => e.operation === 'recovery-probe' && e.phase === 'probe-cleanup' &&
    e.outcome === 'failed' && e.started_ms >= fault.injection.active_to_ms);
  assert.ok(failedCleanup.length >= 1);
  assert.ok(events.some((e) => e.operation === 'recovery-probe' && e.phase === 'probe-cleanup' &&
    e.outcome === 'ok' && e.id === failedCleanup[0].id));
  assert.equal(report.error, undefined);
});
