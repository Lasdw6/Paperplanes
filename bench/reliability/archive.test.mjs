import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { appendFileSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { gunzipSync } from 'node:zlib';
import { archiveEvent, archiveHost, archiveInputs, archiveLogs, archiveReport, archivedHookFailure, hookEvidence,
  stockAdapterConfigKeys, verifyArchive } from './archive.mjs';
import { leftovers } from './results.mjs';

function fixture(t) {
  const dir = mkdtempSync(join(tmpdir(), 'paperplanes-archive-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

test('canonical hook fingerprints distinguish public settings and ignore secret values and key order', (t) => {
  const dir = fixture(t);
  const program = fileURLToPath(new URL('./hooks.py', import.meta.url));
  const config = join(dir, 'config.json');
  const fingerprint = (data) => {
    writeFileSync(config, JSON.stringify(data));
    return hookEvidence([program, 'spot', config]);
  };
  const first = fingerprint({ port: 1234, api_key: 'first fixture credential', release: 'v1.2.3' });
  assert.match(first.executable_sha256, /^[a-f0-9]{64}$/);
  assert.deepEqual(first, fingerprint({ release: 'v1.2.3', api_key: 'second fixture credential', port: 1234 }));
  assert.notEqual(first.redacted_inputs_sha256,
    fingerprint({ port: 1235, api_key: 'first fixture credential', release: 'v1.2.3' }).redacted_inputs_sha256);
  assert.notEqual(first.redacted_inputs_sha256,
    fingerprint({ port: 1234, api_key: 'first fixture credential', release: 'v1.2.4' }).redacted_inputs_sha256);
});

test('the stock hook configurations and archive allowlists agree for every adapter', () => {
  const program = fileURLToPath(new URL('./hooks.py', import.meta.url));
  const keys = JSON.parse(execFileSync('python3', ['-B', '-c', `
import ast
import json
import sys
from pathlib import Path

module = ast.parse(Path(sys.argv[1]).read_text())
functions = {node.name: node for node in module.body if isinstance(node, ast.FunctionDef)}

def config_reference(node):
    return isinstance(node, ast.Name) and node.id == "config"

def config_keys(function, seen):
    if function in seen:
        return set()
    seen.add(function)
    keys = set()
    for node in ast.walk(functions[function]):
        if (isinstance(node, ast.Subscript) and config_reference(node.value)
                and isinstance(node.slice, ast.Constant) and isinstance(node.slice.value, str)):
            keys.add(node.slice.value)
        if isinstance(node, ast.Call):
            if (isinstance(node.func, ast.Attribute) and node.func.attr == "get"
                    and config_reference(node.func.value) and node.args
                    and isinstance(node.args[0], ast.Constant) and isinstance(node.args[0].value, str)):
                keys.add(node.args[0].value)
            if (isinstance(node.func, ast.Name) and node.func.id in functions
                    and any(config_reference(arg) for arg in node.args)):
                keys.update(config_keys(node.func.id, seen))
    return keys

modes = {"window": "window", "runner": "runner_partition", "spot": "spot", "upgrade": "upgrade", "crash": "crash"}
cli_modes = next(ast.literal_eval(keyword.value) for node in ast.walk(functions["main"])
                 if isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute)
                 and node.func.attr == "add_argument" and node.args
                 and isinstance(node.args[0], ast.Constant) and node.args[0].value == "mode"
                 for keyword in node.keywords if keyword.arg == "choices")
assert set(modes) == set(cli_modes), "Every stock CLI adapter must be covered"
print(json.dumps({mode: sorted(config_keys(function, set())) for mode, function in modes.items()}))
`, program], { encoding: 'utf8' }));
  assert.deepEqual(keys, Object.fromEntries(Object.entries(stockAdapterConfigKeys).map(([mode, keys]) =>
    [mode, [...keys].sort()])));
});

test('stock upgrade evidence binds only the canonical credential path and never needs its contents', (t) => {
  const dir = fixture(t);
  const program = fileURLToPath(new URL('./hooks.py', import.meta.url));
  const config = join(dir, 'upgrade.json');
  const installer = join(dir, 'install.sh');
  const sums = join(dir, 'SHA256SUMS');
  const sha = (value) => createHash('sha256').update(value).digest('hex');
  writeFileSync(installer, 'installer');
  writeFileSync(sums, 'manifest');
  const valid = { installer, artifacts: dir, release: 'v1.2.3', installer_sha256: sha('installer'),
    checksums_sha256: sha('manifest'), operate_token_file: '/etc/paperplanes-bench/credentials/operate', api_port: 8080 };
  const fingerprint = (settings) => {
    writeFileSync(config, JSON.stringify(settings));
    return hookEvidence([program, 'upgrade', config]);
  };
  const accepted = fingerprint(valid);
  assert.equal(accepted.verified, true);
  assert.equal(accepted.operate_token_file, valid.operate_token_file);
  assert.notEqual(accepted.redacted_inputs_sha256, fingerprint({ ...valid, api_port: 8443 }).redacted_inputs_sha256);
  const inline = 'Bearer opaque-fixture-inline-secret';
  for (const attempt of [
    { ...valid, operate_token_file: inline },
    { ...valid, operate_token_file: '/etc/paperplanes-bench/credentials/../operate' },
    { ...valid, operate_token_file: '/etc/paperplanes-bench/credentials/opaque-fixture-inline-secret' },
    { ...valid, operate_token: inline },
    { ...valid, api_port: inline },
  ]) {
    const denied = fingerprint(attempt);
    assert.equal(denied.verified, false);
    assert.equal(denied.operate_token_file, undefined);
    assert.doesNotMatch(JSON.stringify(denied), /opaque-fixture-inline-secret/);
  }
});

test('inline diagnostic credentials are digested while structured evidence remains available', () => {
  const message = 'remote adapter refused inline api_key=opaque-fixture-inline-key';
  const evidence = archiveEvent({ operation: 'exec', status: 500, stderr: message,
    error: { code: 'ECONNRESET', message, api_key: 'opaque-fixture-inline-key' } });
  const expected = 'sha256:' + createHash('sha256').update(message).digest('hex');
  assert.equal(evidence.stderr, expected);
  assert.equal(evidence.error.code, 'ECONNRESET');
  assert.equal(evidence.error.message, expected);
  assert.match(evidence.error.extra_sha256, /^[a-z0-9]{64}$/);
  assert.ok(!JSON.stringify(evidence).includes('opaque-fixture-inline-key'));
});

test('failed adapter streams keep bounded recognized diagnostics without free-form text', () => {
  const hook_failure = archivedHookFailure({ code: 101, stdout: 'opaque-output-secret\n'.repeat(1000) + 'running 1 test\n',
    stderr: 'Authorization: Bearer opaque-error-secret\n' +
      'crates/pp-vmm/src/firecracker/warm/metal_tests.rs:72:14\nDevice or resource busy (os error 16)\n' });
  const archived = archiveEvent({ operation: 'fault', name: 'sqlite-fsync', fault: 1, outcome: 'failed', hook_failure });
  assert.equal(archived.hook_failure.exit_code, 101);
  assert.match(archived.hook_failure.stdout, /running 1 test$/);
  assert.ok(archived.hook_failure.stdout.split('\n').length <= 24);
  assert.match(archived.hook_failure.stderr, /metal_tests\.rs:72:14\nDevice or resource busy \(os error 16\)/);
  assert.doesNotMatch(JSON.stringify(archived), /opaque-|Bearer|Authorization/);
});

test('fault journal evidence keeps only known sources and diagnostic fields', () => {
  const message_sha256 = 'a'.repeat(64);
  const event = archiveEvent({ operation: 'fault', name: 'sqlite-fsync', fault: 1, outcome: 'diagnostics',
    diagnostics: { sources: [{ source: 'proxy', available: true, entries: [{ at_ms: 10,
      kind: 'upstream-connection-refused', message_sha256, message: 'opaque-output-secret' }] }] } });
  const entry = event.diagnostics.sources[0].entries[0];
  assert.equal(entry.kind, 'upstream-connection-refused');
  assert.equal(entry.message_sha256, message_sha256);
  assert.doesNotMatch(JSON.stringify(event), /opaque-output-secret/);
});

test('dirty YAML and secret shapes in inputs and diagnostics never enter archive bytes', async (t) => {
  const dir = fixture(t);
  const source = join(dir, 'bench', 'reliability');
  mkdirSync(source, { recursive: true });
  const out = join(dir, 'output');
  mkdirSync(out);
  const git = (...args) => execFileSync('git', args, { cwd: dir }).toString().trim();
  git('init', '-q');
  const yaml = join(source, 'adapter.yaml');
  writeFileSync(yaml, 'port: 1234\n');
  const old = join(source, 'old.mjs');
  writeFileSync(old, 'export const old = true;\n');
  const trackedSecret = 'AKIA0000000000000002';
  const trackedPath = join(source, trackedSecret + '.yaml');
  writeFileSync(trackedPath, 'port: 1234\n');
  git('add', 'bench');
  git('-c', 'user.name=Test', '-c', 'user.email=test@example.invalid', '-c', 'commit.gpgsign=false',
    'commit', '-qm', 'fixture');
  rmSync(old);
  const secrets = [
    'opaque-fixture-yaml-unquoted', 'opaque-fixture-json-value', 'opaque-fixture-env-value',
    '12345678-abcd-4abc-8def-0123456789ab', 'AKIA0000000000000001', trackedSecret,
  ];
  const payload = [
    'api_key: ' + secrets[0], JSON.stringify({ api_key: secrets[1] }), 'KEY=' + secrets[2],
    'Authorization: Bearer ' + secrets[3], 'access=' + secrets[4],
  ].join('\n');
  writeFileSync(yaml, payload);
  writeFileSync(trackedPath, payload);
  const config = join(source, 'adapter.json');
  writeFileSync(config, JSON.stringify({ port: 1234, api_key: payload, nested: { [payload]: payload } }));
  const privatePath = join(source, secrets[1] + '.mjs');
  writeFileSync(privatePath, payload);
  const executable = join(source, 'hook.sh');
  writeFileSync(executable, payload);

  const [yamlSecret, jsonSecret, envSecret, bearerUuid, awsKey] = secrets;
  const opaque = { key: bearerUuid, id: bearerUuid, scope: payload, status: payload, [awsKey]: payload };
  const event = archiveEvent({ operation: 'exec', status: 500, phase: payload, error: { message: payload, details: opaque },
    injection: opaque, stderr: payload });
  const host = archiveHost({ services: { 'paperplanes-node': { pid: 5, stderr: payload }, [envSecret]: opaque },
    mounts: [{ pid: 5, root: '/run/' + yamlSecret, mount_point: '/mount/' + jsonSecret }],
    sqlite: { error: payload }, [awsKey]: opaque });
  const report = archiveReport({ error: payload, density_report: trackedPath, host: { host: payload, mount: payload },
    faults: [{ name: 'kill-node', injection: { details: opaque, stderr: payload }, checks: [{
      name: 'fault applied', passed: true, evidence: opaque,
    }] }] });
  const { provenance } = await archiveInputs(out, {
    host: payload, options: { host: payload, key: payload }, density: { error: payload },
    fault_plan: [{ name: 'kill-node', hook: [executable, payload], hook_evidence: hookEvidence([executable, config, payload]) }],
    host_helper_sha256: payload, clone_hook_evidence: hookEvidence([executable, config, payload]),
  }, dir);
  appendFileSync(join(out, 'events.jsonl'), JSON.stringify(event) + '\n');
  appendFileSync(join(out, 'host.jsonl'), JSON.stringify(host) + '\n');
  writeFileSync(join(out, 'report.json'), JSON.stringify(report));
  assert.match(report.faults[0].injection.details, /^sha256:[a-f0-9]{64}$/);
  await archiveLogs(out);

  assert.equal(provenance, 'dirty');
  const { harness } = JSON.parse(readFileSync(join(out, 'run-inputs.json')));
  assert.equal(harness.revision, git('rev-parse', 'HEAD'));
  assert.equal(harness.provenance, 'dirty');
  const sha = (value) => createHash('sha256').update(value).digest('hex');
  assert.ok(harness.changed_files.some((file) => file.path_sha256 === sha('bench/reliability/adapter.yaml') &&
    file.sha256 === sha(payload)));
  assert.ok(harness.changed_files.some((file) =>
    file.path_sha256 === sha('bench/reliability/old.mjs') && file.sha256 === null));
  assert.ok(harness.changed_files.some((file) => file.path_sha256 === sha('bench/reliability/' + trackedSecret + '.yaml')));
  assert.ok(harness.changed_files.some((file) => file.path === undefined && /^[0-9a-f]{64}$/.test(file.path_sha256)));
  for (const file of readdirSync(out)) {
    const bytes = readFileSync(join(out, file));
    for (const secret of secrets) {
      assert.ok(!bytes.includes(secret), file + ' contains a secret');
      if (file.endsWith('.gz')) assert.ok(!gunzipSync(bytes).includes(secret), file + ' expands to a secret');
    }
  }
  assert.ok(!readdirSync(out).includes('harness.patch'));
});

test('archive replay reconciles jail mounts using structured instance identity', () => {
  const instance = '5a5a5a5a-abcd-4abc-8def-0123456789ab';
  const snapshot = { mounts: [{ instance_id: instance, pid: 1,
    root: '/path/credentials', mount_point: '/private/' + instance }],
    sqlite: { active: {} }, node_diagnostics: { instances: [] }, cgroups: {}, jails: {}, host_veths: [], netns: [] };
  const archived = archiveHost(snapshot);
  assert.equal(archived.mounts[0].instance_id, instance);
  assert.match(archived.mounts[0].mount_point, /^sha256:/);
  assert.deepEqual(leftovers(archived, [instance], {}, { known: new Set([instance]) }), ['jailer mount ' + instance]);
});

test('window hook fingerprints bind the executed command and script identity', { skip: process.platform === 'win32' }, (t) => {
  const dir = fixture(t);
  const executable = fileURLToPath(new URL('./hooks.py', import.meta.url));
  const config = join(dir, 'hook.json');
  const script = join(dir, 'apply.sh');
  writeFileSync(script, 'echo a');
  const fingerprint = (apply) => {
    writeFileSync(config, JSON.stringify({ apply, restore: ['/bin/true'] }));
    return hookEvidence([executable, 'window', config]);
  };
  const first = fingerprint(['/bin/true']);
  const second = fingerprint(['/bin/false']);
  assert.equal(first.verified, true);
  assert.equal(second.verified, true);
  assert.notEqual(first.redacted_inputs_sha256, second.redacted_inputs_sha256);
  const scripted = fingerprint(['/bin/sh', script]);
  writeFileSync(script, 'echo b');
  assert.notEqual(scripted.redacted_inputs_sha256, fingerprint(['/bin/sh', script]).redacted_inputs_sha256);
  assert.equal(fingerprint(['/bin/sh', '-c', 'arbitrary settings']).verified, false);
});

test('release archive verification requires the manifest and both matching streams', async (t) => {
  const dir = fixture(t);
  const revision = 'b'.repeat(40);
  const helper = 'd'.repeat(64);
  const id = 'abcdef12-3456-7890-abcd-ef1234567890';
  const manifest = { run_id: id, evidence_format: 2, provenance: 'clean', host_helper_sha256: helper,
    harness: { revision, provenance: 'clean' }, fault_plan: [], clone_hook_evidence: { verified: true } };
  writeFileSync(join(dir, 'run-inputs.json'), JSON.stringify(manifest));
  writeFileSync(join(dir, 'events.jsonl'), ['start', 'finish'].map((outcome) =>
    JSON.stringify(archiveEvent({ operation: 'soak', outcome, run_id: id })) + '\n').join(''));
  writeFileSync(join(dir, 'host.jsonl'), '{}');
  const raw_evidence = await archiveLogs(dir);
  const report = { raw_evidence, run_id: id, revision, evidence_format: 2, host: { helper_sha256: helper } };
  assert.equal(await verifyArchive(dir, report), true);
  assert.equal(await verifyArchive(dir, { ...report, evidence_format: undefined }), false);
  appendFileSync(join(dir, 'events.jsonl.gz'), '{}');
  assert.equal(await verifyArchive(dir, report), false);
  rmSync(join(dir, 'host.jsonl.gz'));
  assert.equal(await verifyArchive(dir, report), false);
});

test('custom adapter config changes bind the exact file contents and opaque args are unverified', (t) => {
  const dir = fixture(t);
  const custom = join(dir, 'custom-hook');
  const config = join(dir, 'config.json');
  writeFileSync(custom, 'custom handler');
  writeFileSync(config, JSON.stringify({ port: 1234, apply_command: '/bin/true' }));
  const first = hookEvidence([custom, config]);
  assert.equal(first.verified, true);
  writeFileSync(config, JSON.stringify({ port: 1234, apply_command: '/bin/false' }));
  const second = hookEvidence([custom, config]);
  assert.equal(second.verified, true);
  assert.notEqual(second.redacted_inputs_sha256, first.redacted_inputs_sha256);
  assert.equal(hookEvidence([custom, 'window', config]).verified, false);
  rmSync(config);
  assert.equal(hookEvidence([custom, config]).verified, false);
});
