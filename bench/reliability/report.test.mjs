import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

test('published report requires the measured tag, verified gate evidence even with an owner decision', (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'paperplanes-reliability-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const runtime = { version: 'v0.1.0-alpha.11', commit: 'a'.repeat(40), binary_sha256: 'b'.repeat(64),
    artifact_sha256: 'b'.repeat(64), guest_image_sha256: 'c'.repeat(64) };
  const pilot = { version: 'v0.1.0-alpha.3', commit: 'd'.repeat(40), binary_sha256: 'e'.repeat(64),
    artifact_sha256: 'f'.repeat(64) };
  const faults = ['kill-server', 'restart-server', 'restart-pilot', 'pilot-loss', 'near-full-sandboxes',
    'host-memory-pressure', 'guest-oom', 'clock-skew', 'crash-host'];
  const soak = { run_id: 'test-only', measured_ms: 21_600_000,
    gate: { status: 'incomplete', insufficient: ['24 hours of soak'] },
    host: { services: { 'paperplanes-server': { sha256: runtime.binary_sha256 } } },
    final_leaks: [], faults: faults.map((name) => ({ name, status: 'pass', checks: [{ name: 'fault applied', passed: true }] })) };
  const lease = { run_id: 'test-only-lease', trials: 1, attempts: 1, success: 1, success_rate: 1,
    results: [{ outcome: 'ok' }] };
  const metadata = { runtime, pilot, evidence: { soak: 'https://example.com/soak', lease: 'https://example.com/lease' } };
  function render(folder, data, component = 'runtime', measurement = soak, repeat, availability, interrupted) {
    for (const [file, value] of [['soak.json', measurement], ['lease.json', lease], ['meta.json', data]]) {
      writeFileSync(join(dir, file), JSON.stringify(value));
    }
    const script = fileURLToPath(new URL('./report.mjs', import.meta.url));
    const version = metadata[component].version;
    const out = join(dir, folder);
    const extra = [];
    if (repeat) {
      const file = join(dir, 'retry.json');
      writeFileSync(file, JSON.stringify(repeat));
      extra.push('--fault-retry', file);
    }
    if (availability) {
      const file = join(dir, 'availability.json');
      writeFileSync(file, JSON.stringify(availability));
      extra.push('--availability', file);
    }
    if (interrupted) {
      const file = join(dir, 'interrupted.json');
      writeFileSync(file, JSON.stringify(interrupted));
      extra.push('--interrupted-soak', file);
    }
    execFileSync(process.execPath, [script, '--component', component, '--version', version,
      '--soak', join(dir, 'soak.json'), '--lease', join(dir, 'lease.json'), '--metadata', join(dir, 'meta.json'),
      '--output-dir', out, ...extra]);
    return readFileSync(join(out, version + '.md'), 'utf8');
  }
  assert.match(render('pending', metadata), /paperplanes-reliability runtime v0.1.0-alpha.11 pending/);
  metadata.owner_decision = 'https://example.com/decision';
  const decision = render('decision', metadata);
  assert.match(decision, /paperplanes-reliability runtime v0.1.0-alpha.11 pending/);
  assert.match(decision, /Soak gate \*\*incomplete\*\*/);
  assert.match(decision, /Monthly fleet SLI unmeasured/);
  assert.match(decision, /43 minutes 12 seconds/);
  const unsupportedPass = render('unsupported-pass', metadata, 'runtime',
    { ...soak, evidence_format: 2, provenance: 'clean', gate: { status: 'pass', mode: 'release' } });
  assert.match(unsupportedPass, /Release evidence \*\*pending\*\*/);
  const dirty = render('dirty', metadata, 'runtime', { ...soak, evidence_format: 2, provenance: 'dirty' });
  assert.match(dirty, /paperplanes-reliability runtime v0.1.0-alpha.11 pending/);
  assert.match(dirty, /Release evidence is ineligible.*dirty or unavailable harness provenance/);
  assert.match(render('short', metadata, 'runtime', { ...soak, measured_ms: 21_599_999 }), /pending/);
  assert.match(render('pilot', metadata, 'pilot'),
    new RegExp('tested-artifact ' + pilot.commit + ' ' + pilot.artifact_sha256));
  const firstCrash = { name: 'crash-host', status: 'fail', checks: [{ name: 'fault applied', passed: false }] };
  const initial = { ...soak, faults: [...soak.faults.slice(0, -1), firstCrash] };
  assert.match(render('unapplied', metadata, 'runtime', initial), /paperplanes-reliability runtime v0.1.0-alpha.11 pending/);
  const retry = { ...soak, run_id: 'test-repeat', faults: soak.faults.slice(-1) };
  const retried = render('retried', metadata, 'runtime', initial, retry);
  assert.match(retried, /paperplanes-reliability runtime v0.1.0-alpha.11 pending/);
  assert.match(retried, /crash-host.*fail/);
  assert.match(retried, /crash-host.*pass · repeat test-repeat/);
  const recoveryStates = { ...soak, faults: [
    { name: 'pilot-loss', status: 'fail', recovery: { status: 'unobserved' } },
    { name: 'kill-server', status: 'fail', recovery: { status: 'did-not-recover' } },
    { name: 'restart-server', status: 'pass', recovery: { status: 'recovered' }, recovery_ms: 1200 },
  ] };
  const recoverySummary = render('recovery-states', metadata, 'runtime', recoveryStates);
  assert.match(recoverySummary, /pilot-loss.*unobserved \/ 10 s/);
  assert.match(recoverySummary, /kill-server.*did not recover \/ 30 s/);
  assert.match(recoverySummary, /restart-server.*1200\.0 ms \/ 30 s/);

  const interrupted = { ...soak, run_id: 'test-interrupted', gate: { status: 'interrupted' },
    host_interruptions: [{ cause: 'spot-reclaim', terminal: true, started_unix_ms: 1_000,
      last_host_sample_unix_ms: 900, notice_status: 'observed', affected_operations: { delete: 2, 'host-sample': 1 } }] };
  const partial = render('interrupted', metadata, 'runtime', interrupted);
  assert.match(partial, /paperplanes-reliability runtime v0.1.0-alpha.11 pending/);
  assert.match(partial, /## Host interruptions \(1\)/);
  assert.match(partial, /test-interrupted \| spot-reclaim \| 1970-01-01T00:00:01\.000Z .*observed \| delete 2, host-sample 1/);
  const inconsistent = render('inconsistent', metadata, 'runtime', { ...soak, host_interruptions: [],
    host_state_error: 'Host state is inconsistent' });
  assert.match(inconsistent, /paperplanes-reliability runtime v0.1.0-alpha.11 pending/);
  assert.match(inconsistent, /Host state error Host state is inconsistent/);
  const withPrior = render('with-prior', metadata, 'runtime', { ...soak, host_interruptions: [
    { cause: 'crash-host', started_unix_ms: 2_000, recovered_unix_ms: 3_000 },
  ] }, undefined, undefined, interrupted);
  assert.match(withPrior, /paperplanes-reliability runtime v0.1.0-alpha.11 pending/);
  assert.match(withPrior, /## Host interruptions \(2\)/);
  assert.match(withPrior, /test-only \| crash-host .*1970-01-01T00:00:03\.000Z/);

  const availability = { month: '2026-11', good_minutes: 43157, failed_minutes: 40, unobserved_minutes: 3,
    evidence_url: 'https://example.com/fleet', hosts: [
      { id: 'first', zone: 'us-east-2a', purchase_option: 'on-demand' },
      { id: 'second', zone: 'us-east-2b', purchase_option: 'on-demand' },
    ] };
  const passes = render('monthly-pass', metadata, 'runtime', soak, undefined, availability);
  assert.match(passes, /43157\/43200 \| 40 \| 3 \| 43\.20 \| met/);
  const misses = render('monthly-miss', metadata, 'runtime', soak, undefined,
    { ...availability, good_minutes: 43156, unobserved_minutes: 4 });
  assert.match(misses, /43156\/43200 \| 40 \| 4 \| 43\.20 \| missed/);
});

test('exec tail analysis agrees with the soak SLIs after terminal host loss', (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'paperplanes-reliability-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const version = 'v0.1.0-alpha.11';
  const events = [
    { outcome: 'ok', elapsed_ms: 100, duration_ms: 11, phase: 'test' },
    { outcome: 'ok', elapsed_ms: 105, duration_ms: 20, phase: 'fsync-marker', role: 'recovery-probe' },
    { outcome: 'timeout', elapsed_ms: 500, duration_ms: 22, phase: 'customer-timeout', fault: 1 },
    { outcome: 'failed', elapsed_ms: 595, duration_ms: 24, phase: 'lost-transport' },
    { outcome: 'ok', elapsed_ms: 700, duration_ms: 75, phase: 'after-loss' },
  ];
  const soak = { run_id: 'exec-tail-test', duration_ms: 1_000, measured_ms: 650, faults: [],
    host_interruptions: [{ cause: 'host-stopped', terminal: true, started_unix_ms: 1_650,
      elapsed_start_ms: 650, last_host_sample_unix_ms: 1_600 }],
    slis: {
      steady: { exec: { latency_ms: { n: 1, p50: 11, p95: 11, p99: 11 } } },
      all: { exec: { latency_ms: { n: 2, p50: 11, p95: 22, p99: 22 } } },
    } };
  const soakFile = join(dir, 'soak.json');
  const metadata = join(dir, 'metadata.json');
  const execEvents = join(dir, 'events.jsonl');
  writeFileSync(soakFile, JSON.stringify(soak));
  writeFileSync(metadata, JSON.stringify({ runtime: { version } }));
  writeFileSync(execEvents, events.map((event) => JSON.stringify({ operation: 'exec', ...event })).join('\n') + '\n');
  execFileSync(process.execPath, [fileURLToPath(new URL('./report.mjs', import.meta.url)), '--version', version,
    '--soak', soakFile, '--metadata', metadata, '--exec-events', execEvents, '--output-dir', dir]);
  const report = readFileSync(join(dir, version + '.md'), 'utf8');
  assert.match(report, /Steady state \| p99 \| 11\.0 ms \| 1 \| test 1/);
  assert.match(report, /All windows \| p99 \| 22\.0 ms \| 1 \| customer-timeout 1/);
  assert.doesNotMatch(report, /after-loss|lost-transport/);
  assert.match(report, /## Host interruptions \(1\)/);
});

test('generates the paired reports from the archived soak, with identical SLI and exec-tail tables', (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'paperplanes-reliability-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const script = fileURLToPath(new URL('./report.mjs', import.meta.url));
  const evidence = fileURLToPath(new URL('../../docs/reliability/v0.1.0-alpha.11-evidence/', import.meta.url));
  const runtimeDir = join(dir, 'runtime');
  const pilotDir = join(dir, 'pilot');
  execFileSync(process.execPath, [script, '--version', 'v0.1.0-alpha.11',
    '--soak', join(evidence, 'soak/report.json'), '--exec-events', join(evidence, 'soak/events.jsonl.gz'),
    '--lease', join(evidence, 'lease.json'), '--metadata', join(evidence, 'release-metadata.json'),
    '--output-dir', runtimeDir, '--pilot-output-dir', pilotDir]);

  const runtime = readFileSync(join(runtimeDir, 'v0.1.0-alpha.11.md'), 'utf8');
  const pilot = readFileSync(join(pilotDir, 'v0.1.0-alpha.3.md'), 'utf8');
  assert.equal(runtime, readFileSync(join(evidence, '../v0.1.0-alpha.11.md'), 'utf8'));
  const slis = /## Service-level indicators\n[\s\S]+?(?=## Fault matrix)/;
  assert.equal(runtime.match(slis)[0], pilot.match(slis)[0]);
  assert.match(pilot, /paperplanes-reliability pilot v0.1.0-alpha.3 pending/);
  assert.match(pilot, /Steady state \| p95 \| 3293\.4 ms \| 881 \| test 881/);
  assert.match(pilot, /Steady state \| p99 \| 3454\.4 ms \| 177 \| test 177/);
});
