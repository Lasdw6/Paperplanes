import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { appendFileSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { gunzipSync } from 'node:zlib';
import { archiveEvidence, archiveInputs, archiveLogs, hookEvidence } from './archive.mjs';

function fixture(t) {
  const dir = mkdtempSync(join(tmpdir(), 'paperplanes-archive-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

test('canonical hook fingerprints distinguish public settings and ignore secret values and key order', (t) => {
  const dir = fixture(t);
  const program = join(dir, 'hook');
  const config = join(dir, 'config.json');
  writeFileSync(program, 'fixture executable');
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

test('inline diagnostic credentials are digested while structured evidence remains available', () => {
  const message = 'remote adapter refused inline api_key=opaque-fixture-inline-key';
  const evidence = archiveEvidence({ operation: 'exec', status: 500, stderr: message,
    error: { code: 'ECONNRESET', message, api_key: 'opaque-fixture-inline-key' },
    resource_audit: { status: 'complete' } });
  const expected = 'sha256:' + createHash('sha256').update(message).digest('hex');
  assert.deepEqual(evidence, { operation: 'exec', status: 500, stderr: expected,
    error: { code: 'ECONNRESET', message: expected }, resource_audit: { status: 'complete' } });
  assert.ok(!JSON.stringify(evidence).includes('opaque-fixture-inline-key'));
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
  git('add', 'bench');
  git('-c', 'user.name=Test', '-c', 'user.email=test@example.invalid', '-c', 'commit.gpgsign=false',
    'commit', '-qm', 'fixture');
  rmSync(old);
  const secrets = [
    'opaque-fixture-yaml-unquoted', 'opaque-fixture-json-value', 'opaque-fixture-env-value',
    'opaque-fixture-bearer-value', 'AKIA0000000000000001',
  ];
  const payload = [
    'api_key: ' + secrets[0], JSON.stringify({ api_key: secrets[1] }), 'KEY=' + secrets[2],
    'Authorization: Bearer ' + secrets[3], 'access=' + secrets[4],
  ].join('\n');
  writeFileSync(yaml, payload);
  const config = join(source, 'adapter.json');
  writeFileSync(config, JSON.stringify({ port: 1234, api_key: payload, nested: { [payload]: payload } }));
  const privatePath = join(source, secrets[1] + '.mjs');
  writeFileSync(privatePath, payload);
  const executable = join(source, 'hook.sh');
  writeFileSync(executable, payload);

  const archived = archiveEvidence({ operation: 'exec', status: 500, phase: payload, error: payload,
    services: { 'paperplanes-node': { pid: 5, stderr: payload }, [secrets[2]]: payload },
    injection: { stderr: payload, evidence: { [secrets[4]]: payload } }, report: payload });
  const provenance = await archiveInputs(out, {
    host: payload, options: { host: payload, key: payload }, density: { error: payload },
    fault_plan: [{ name: 'kill-node', hook: [executable, payload], hook_evidence: hookEvidence([executable, config, payload]) }],
    host_helper_sha256: payload, clone_hook_evidence: hookEvidence([executable, config, payload]),
  }, dir);
  for (const file of ['events.jsonl', 'host.jsonl']) {
    appendFileSync(join(out, file), JSON.stringify(archived) + '\n');
  }
  writeFileSync(join(out, 'report.json'), JSON.stringify(archived));
  await archiveLogs(out);

  assert.equal(provenance, 'dirty');
  const { harness } = JSON.parse(readFileSync(join(out, 'run-inputs.json')));
  assert.equal(harness.revision, git('rev-parse', 'HEAD'));
  assert.equal(harness.provenance, 'dirty');
  assert.ok(harness.changed_files.some((file) => file.path === 'bench/reliability/adapter.yaml' &&
    file.sha256 === createHash('sha256').update(payload).digest('hex')));
  assert.ok(harness.changed_files.some((file) => file.path === 'bench/reliability/old.mjs' && file.sha256 === null));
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
