import { deepEqual, equal, ok } from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

test('runs all baseline trials and a confirmed cohort against the density stub', () => {
  const temporary = mkdtempSync(join(tmpdir(), 'density-stub-'));
  const out = join(temporary, 'run');
  try {
    const runner = fileURLToPath(new URL('./run.mjs', import.meta.url));
    execFileSync(process.execPath, [runner, 'agent', '--gate-sizing', '--dry-run', '--out', out],
      { timeout: 30_000 });
    const report = JSON.parse(readFileSync(join(out, 'report.json'), 'utf8'));
    equal(report.dry_run, true);
    equal(report.knee_policy, 'steady-state');
    equal(report.error, undefined);
    equal(report.cleanup_error, undefined);
    equal(report.baseline_trials.length, 20);
    equal(report.baseline_attempts.length, 21);
    const retried = report.baseline_attempts.filter(({ label }) => label.startsWith('baseline-10-'));
    deepEqual(retried.map(({ reasons }) => reasons), [['fixture failure'], []]);
    equal(report.baseline_trials[9].label, 'baseline-10-attempt-2');
    ok(Object.values(report.baseline).every(({ n }) => n === 20));
    equal(report.baseline.cycle.n, 20);
    deepEqual(report.steps.map(({ count, reasons }) => ({ count, reasons })), [
      { count: 2, reasons: [] }, { count: 2, reasons: [] },
    ]);
    equal(report.knee.last_pass, 2);
    equal(report.knee.passing_attempts, 2);
    ok(report.steps.every(({ create_concurrency }) => create_concurrency.n === 20));
  } finally {
    rmSync(temporary, { recursive: true, force: true });
  }
});
