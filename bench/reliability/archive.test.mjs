import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { archiveInputs, hookEvidence, redactEvidence } from './archive.mjs';

function fixture(t) {
  const dir = mkdtempSync(join(tmpdir(), 'paperplanes-archive-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

test('the hook input digest tracks public configuration and excludes credential values', (t) => {
  const dir = fixture(t);
  const program = join(dir, 'hook');
  const config = join(dir, 'config.json');
  writeFileSync(program, 'fixture executable');
  const digest = (port, token) => {
    writeFileSync(config, JSON.stringify({ port, token, verify: ['--token', token] }));
    return hookEvidence([program, config, token]);
  };
  const first = digest(1234, 'first fixture credential');
  assert.match(first.executable_sha256, /^[a-f0-9]{64}$/);
  assert.deepEqual(first, digest(1234, 'second fixture credential'));
  assert.notEqual(first.redacted_inputs_sha256, digest(1235, 'first fixture credential').redacted_inputs_sha256);
  hookEvidence([program, '--token=fixture-cli-token', '--password', 'fixture-cli-password']);
  assert.equal(redactEvidence('detail fixture-cli-token and fixture-cli-password'), 'detail [redacted] and [redacted]');
  assert.equal(redactEvidence('detail first fixture credential'), 'detail [redacted]');
  assert.deepEqual(redactEvidence({ headers: { Authorization: 'arbitrary credential' }, detail: 'Bearer test-credential' }),
    { headers: { Authorization: '[redacted]' }, detail: 'Bearer [redacted]' });
  assert.equal(redactEvidence('-----BEGIN PRIVATE KEY-----\nfixture-key\n-----END PRIVATE KEY-----'),
    '[redacted private key]');
});

test('a dirty harness archive contains its source patch with credentials redacted',
  { skip: process.platform === 'win32' }, async (t) => {
    const dir = fixture(t);
    const source = join(dir, 'bench', 'reliability');
    mkdirSync(source, { recursive: true });
    const out = join(dir, 'output');
    mkdirSync(out);
    const git = (...args) => execFileSync('git', args, { cwd: dir }).toString().trim();
    const runner = join(source, 'run.mjs');
    writeFileSync(runner, 'export const count = 1;\n');
    git('init', '-q');
    git('add', 'bench');
    git('-c', 'user.name=Test', '-c', 'user.email=test@example.invalid', '-c', 'commit.gpgsign=false',
      'commit', '-qm', 'fixture');
    writeFileSync(runner, 'export const count = 2;\nconst token = "fixture-source-secret";\n');
    const env = join(source, '.env');
    writeFileSync(env, 'CLOUD_API_KEY=fixture-unquoted-key\n');
    git('add', 'bench/reliability/.env');
    writeFileSync(join(source, 'new.mjs'), 'export const enabled = true;\n');
    await archiveInputs(out, {}, dir);
    const { harness } = JSON.parse(readFileSync(join(out, 'run-inputs.json')));
    assert.equal(harness.revision, git('rev-parse', 'HEAD'));
    assert.equal(harness.dirty, true);
    assert.match(harness.patch_sha256, /^[a-f0-9]{64}$/);
    const patch = readFileSync(join(out, harness.patch), 'utf8');
    assert.match(patch, /\+export const count = 2/);
    assert.match(patch, /\+export const enabled = true/);
    assert.match(patch, /\+const token = "\[redacted\]"/);
    assert.match(patch, /\+CLOUD_API_KEY=\[redacted\]/);
    assert.ok(!patch.includes('fixture-source-secret'));
    assert.ok(!patch.includes('fixture-unquoted-key'));
  });
