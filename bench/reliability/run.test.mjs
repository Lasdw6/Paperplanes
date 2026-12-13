import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { delimiter, join } from 'node:path';
import test from 'node:test';
import { setTimeout as sleep } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { createHash, randomUUID } from 'node:crypto';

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
  console.log(JSON.stringify({ boot_id: 'fake-boot', unix_ms: Date.now(), services: {}, jails: {}, cgroups,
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
    assert.match(summary, /Host state error Host state is inconsistent/);
    const rejected = report.host_state_error.match(/claimed loss at (\d+) is at or before the last successful host sample at (\d+)/);
    assert.ok(rejected);
    assert.equal(Number(rejected[1]), lossAt);
    assert.ok(Number(rejected[2]) > lossAt);
  });
}

async function runProbeScenario(t, name, admissionLimit, probeInterruption) {
  const dir = mkdtempSync(join(tmpdir(), 'paperplanes-probes-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const out = join(dir, 'soak');
  const liveFile = join(dir, 'live.json');
  const windowFile = join(dir, 'window.json');
  const density = join(dir, 'density.json');
  const profile = JSON.parse(readFileSync(new URL('../../profiles/agent.json', import.meta.url), 'utf8'));
  const metadata = { host: 'fake-host', profile, services: {
    'paperplanes-server': { flags: { '--max-sandboxes': String(admissionLimit) } },
  } };
  writeFileSync(density, JSON.stringify({ tier: 'agent', completed_at: true, knee: { last_pass: 1 }, host: metadata }));
  const plan = join(dir, 'plan.json');
  writeFileSync(plan, JSON.stringify([{ name, at: 15, hold: 8 }]));
  const saveLive = () => {
    writeFileSync(liveFile + '.tmp', JSON.stringify(Object.fromEntries(live)));
    renameSync(liveFile + '.tmp', liveFile);
  };
  const live = new Map();
  saveLive();
  writeFileSync(join(dir, 'sudo'), `#!/usr/bin/env node
const fs = require('node:fs');
const [, , , , , , action, name, , hold] = process.argv;
if (action === 'metadata') console.log(${JSON.stringify(JSON.stringify(metadata))});
else if (action === 'fault') {
  const active_from_ms = Date.now() + 100;
  const active_to_ms = active_from_ms + Number(hold) * 1000;
  const evidence = { active_from_ms, active_to_ms, nearly_full: name === 'near-full-sandboxes',
    control_plane_disconnected: true, control_plane_reconnected: true };
  const file = ${JSON.stringify(windowFile)};
  fs.writeFileSync(file + '.tmp', JSON.stringify(evidence));
  fs.renameSync(file + '.tmp', file);
  setTimeout(() => console.log(JSON.stringify(evidence)), Math.max(0, active_to_ms - Date.now()));
} else {
  const active = JSON.parse(fs.readFileSync(${JSON.stringify(liveFile)}, 'utf8'));
  const ids = Object.keys(active);
  console.log(JSON.stringify({ boot_id: 'fake-boot', unix_ms: Date.now(), diagnostic_monotonic_ms: Date.now(),
    services: { 'paperplanes-server': null }, jails: {}, cgroups: Object.fromEntries(ids.map(id => [id, [{}]])),
    mounts: [], netns: [], host_veths: [], sandbox_fs: { available_bytes: 100 },
    node_diagnostics: { instances: ids.map(id => ({ sandbox_id: id, instance_id: id })),
      launch_credits: { available_mib: 100, capacity_mib: 100, refill_mib_per_second: 0, granted_mib: 0 } },
    sqlite: { active, quick_check: ['ok'] } }));
}
`, { mode: 0o755 });

  let probePeak = 0;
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
    if (request.method === 'DELETE') {
      if (interruptProbe(live.get(id), 'delete')) return request.socket.destroy();
      const existed = live.delete(id);
      saveLive();
      return reply(existed ? 204 : 404);
    }
    const vm = live.get(id);
    if (request.method === 'GET') {
      return id ? response.end(vm.bytes) : reply(200, { items: [...live.values()] });
    }
    if (request.method === 'PUT') {
      vm.bytes = Buffer.concat(body);
      return reply(204);
    }
    const data = JSON.parse(Buffer.concat(body));
    if (command === 'exec') {
      const argv = data.argv;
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
  const run = spawn(process.execPath, [fileURLToPath(new URL('./run.mjs', import.meta.url)), '--local',
    '--host-script', '/fake/host.py', '--density', density, '--seconds', '1800', '--out', out, '--fraction', '1',
    '--fault-plan', plan, '--approve-faults', '--approve-delete-created', '--probe-interval-ms', '250'], {
    env: { ...process.env, PATH: [dir, process.env.PATH].join(delimiter), PP_BENCH_URL: `http://127.0.0.1:${api.address().port}`,
      PP_BENCH_OPERATE_TOKEN: 'unused-fixture', PP_BENCH_ADMIN_TOKEN: 'unused-fixture' },
  });
  t.after(() => run.kill());
  let stderr = '';
  run.stderr.setEncoding('utf8').on('data', (chunk) => { stderr += chunk; });
  run.stdout.resume();
  const closed = once(run, 'close');
  const reportFile = join(out, 'report.json');
  const until = Date.now() + (probeInterruption === 'create-delete' ? 90_000 : 65_000);
  while (run.exitCode === null && Date.now() < until && !JSON.parse(readOptional(reportFile) ?? '{}').faults?.length) {
    await sleep(100);
  }
  run.kill('SIGTERM');
  const [code] = await closed;
  assert.equal(code, 0, stderr);
  assert.equal(live.size, 0);
  const report = JSON.parse(readFileSync(reportFile, 'utf8'));
  const events = readFileSync(join(out, 'events.jsonl'), 'utf8').trimEnd().split('\n').map(JSON.parse);
  const summary = readFileSync(join(out, 'summary.md'), 'utf8');
  return { report, events, summary, probePeak };
}

function readOptional(file) {
  try {
    return readFileSync(file, 'utf8');
  } catch (error) {
    if (error.code !== 'ENOENT') throw error;
  }
}

test('fault probes exercise a single occupied workload lane, Pilot and storage admission',
  { ...fixtureOptions, concurrency: 5, timeout: 120_000 }, async (t) => {
    await Promise.all([
      ['pilot-loss', 2], ['near-full-sandboxes', 2], ['pilot-loss', 1],
      ['kill-server', 2, 'create'], ['kill-server', 2, 'delete'],
    ].map(([name, admissionLimit, probeInterruption]) => t.test(
      `${name} with admission limit ${admissionLimit}${probeInterruption ? ' and failed probe ' + probeInterruption : ''}`, async (t) => {
      const { report, events, summary, probePeak } = await runProbeScenario(t, name, admissionLimit, probeInterruption);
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
        assert.equal(fault.probes_during.create_attempts, 0);
        assert.equal(fault.checks.find((c) => c.name === 'local data plane available during injected interval').passed, false);
        assert.match(summary, /unobserved \(no configured admission slot.*\| 0 \/ 0 \|/);
        assert.equal(probePeak, 0);
        return;
      }
      assert.equal(probePeak, 1);
      assert.equal(fault.status, 'pass', JSON.stringify(fault.checks.filter((c) => !c.passed)));
      assert.equal(fault.recovery.status, 'recovered');
      assert.ok(fault.recovery.round_trip_ms > 0);
      const recovered = events.filter((e) => e.operation === 'recovery-probe' && e.outcome === 'ok' &&
        e.phase !== 'probe-cleanup' && e.started_ms >= fault.injection.active_to_ms);
      assert.equal(recovered.length, 3);
      assert.equal(new Set(recovered.map((e) => e.id)).size, 3);
      for (const trip of recovered) {
        assert.ok(events.some((e) => e.operation === 'create' && e.id === trip.id && e.outcome === 'ok'));
        assert.ok(events.some((e) => e.operation === 'exec' && e.id === trip.id &&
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

test('already-acknowledged probe ids are ignored when the API replays a retired create',
  { ...fixtureOptions, timeout: 120_000 }, async (t) => {
  const { events } = await runProbeScenario(t, 'kill-server', 2, 'create');
  const reconciled = events.find((e) => e.operation === 'create' && e.phase === 'probe-reconcile' && e.outcome === 'ok');
  assert.ok(reconciled);
  assert.equal(events.filter((e) => e.operation === 'recovery-probe' && e.outcome === 'ok' &&
    e.id === reconciled.id && e.phase !== 'probe-cleanup').length, 0);
});

test('recovery probes tolerate a replayed create followed by a delayed delete',
  { ...fixtureOptions, timeout: 120_000 }, async (t) => {
  const { report, events } = await runProbeScenario(t, 'kill-server', 2, 'create-delete');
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
