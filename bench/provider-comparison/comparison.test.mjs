import assert from 'node:assert/strict';
import { mkdtempSync, rmdirSync, unlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';

import { observedStarts, instrumentBurst, sleepRefusals, verifyStartJournal } from './evidence.mjs';
import { authorizeDensityCell, sameBoot } from './run.mjs';
import { percentiles, summarize } from './summary.mjs';

const ledger = {
  basis: 'estimated',
  source: 'test',
  allocation: 'test',
  usd: {
    sandboxHost: 5, client: 1, storage: 2, network: 1, controlPlane: 1,
    setup: 1, operator: 0, providerFees: 0, tax: 0,
  },
};

function report(t, records, costs) {
  const dir = mkdtempSync(join(tmpdir(), 'ppbench-report-'));
  const raw = join(dir, 'raw.jsonl');
  t.after(() => {
    unlinkSync(raw);
    rmdirSync(dir);
  });
  const config = { kind: 'config', planned: { serial: 1, burst: 2, sleep: 1 } };
  writeFileSync(raw, [config, ...records].map(row => JSON.stringify(row)).join('\n'));
  return summarize(raw, costs);
}

test('nearest rank keeps the slow tail and handles empty rows', () => {
  assert.deepEqual(percentiles([3000, 2, 1]), { p50: 2, p95: 3000, p99: 3000 });
  assert.deepEqual(percentiles([]), { p50: null, p95: null, p99: null });
});

test('counts failed and missing requests independently of successful latency', t => {
  const records = [
    { kind: 'sample', group: 'burst', ok: true, ttiMs: 50, metrics: {}, usefulMs: 5, usableSandboxMs: 0 },
    { kind: 'sample', group: 'burst', ok: false, metrics: { create: { ok: false, ms: 23 } }, usefulMs: 0, usableSandboxMs: 0 },
  ];
  const result = report(t, records);
  assert.equal(result.completed, false);
  assert.equal(result.failures, 1);
  assert.equal(result.groups.burst.tti.failures, 1);
  assert.equal(result.groups.burst.tti.p99, 50);
  assert.equal(result.groups.burst.metrics.create.failures, 1);
  assert.equal(result.groups.sleep.missing, 1);
  assert.equal(result.cost.status, 'awaiting-cost-ledger');
  assert.equal(result.sandboxCleanupVerified, false);
});

test('attributes shared costs to measured useful and usable hours', t => {
  const records = [
    { kind: 'sample', group: 'serial', ok: true, ttiMs: 50, metrics: {}, usefulMs: 900_000, usableSandboxMs: 1_800_000 },
    { kind: 'delete', ok: true, usableBurstMs: 1_800_000 },
    { kind: 'cleanup', remaining: 0, tracked: 0 },
  ];
  const result = report(t, records, ledger);
  assert.equal(result.usefulHours, 0.25);
  assert.equal(result.usableSandboxHours, 1);
  assert.equal(result.cost.totalUsd, 11);
  assert.equal(result.cost.usdPerUsefulHour, 44);
  assert.equal(result.cost.usdPerSandboxHour, 11);
  assert.equal(result.sandboxCleanupVerified, true);
});

test('rejects an incomplete cost ledger', t => {
  const partial = { ...ledger, usd: { sandboxHost: 1 } };
  assert.throws(() => report(t, [], partial), /every USD category/);
});

test('classifies runtime phases and prefers proof of a cold fallback', () => {
  const pooled = '11111111-1111-1111-1111-111111111111';
  const disk = '22222222-2222-2222-2222-222222222222';
  const miss = '33333333-3333-3333-3333-333333333333';
  const lines = [
    'INFO pp_create: \x1b[3mphase\x1b[0m="warm_pool_adopt" \x1b[3msandbox\x1b[0m=' + pooled,
    'INFO pp_create: sandbox=' + disk + ' phase="warm_pool_adopt"',
    'INFO pp_create: sandbox=' + disk + ' phase="warm_cold_fallback"',
    'INFO pp_create: sandbox=' + miss + ' phase="warm_pool_miss"',
  ].join('\n');
  assert.deepEqual([...observedStarts(lines)], [[pooled, 'warm'], [disk, 'cold']]);
});

test('excludes cold fallbacks and unknown starts from warm operation percentiles', t => {
  const rows = [10, 90, 120].map((ms, index) => ({
    kind: 'sample', group: 'serial', index: index + 1, ok: true, ttiMs: ms,
    usefulMs: ms, usableSandboxMs: ms, metrics: { firstCommand: { ok: true, ms } },
  }));
  const result = report(t, [...rows,
    { kind: 'observed-start', group: 'serial', index: 1, observed: 'warm' },
    { kind: 'observed-start', group: 'serial', index: 2, observed: 'cold' },
  ]).groups.serial;
  assert.equal(result.byObservedStart.warm.p99, 10);
  assert.equal(result.metricsByObservedStart.cold.firstCommand.p99, 90);
  assert.equal(result.metricsByObservedStart.unknown.firstCommand.p99, 120);
});

test('reports only new automatic sleep refusals for the observed cohort', () => {
  assert.deepEqual(sleepRefusals({ refusals: { abort_too_slow: 2, busy: 1 } },
    { refusals: { abort_too_slow: 5, busy: 1 } }), { abort_too_slow: 3 });
});

test('rejects an unreadable startup journal before measurements', async () => {
  await assert.rejects(verifyStartJournal(process.execPath));
});

test('refuses an unsupported density cell before creating a sandbox', () => {
  const host = 'c8i.2xlarge';
  const receipt = { hostMinutes: { [host]: 79 }, unsupportedCells: {
    [host]: { 'density-sleep-on': 'not supported yet on this size' },
  } };
  assert.throws(() => authorizeDensityCell(receipt, host, 'sleep-on'), /not supported yet on this size/);
  assert.throws(() => authorizeDensityCell(receipt, 'c8i.8xlarge', 'sleep-off'), /reviewed workload receipt/);
  assert.doesNotThrow(() => authorizeDensityCell(receipt, host, 'sleep-off'));
});

test('records local no-op completions and CPU for a burst', async () => {
  const burst = await instrumentBurst(100, () => new Promise(resolve => setImmediate(resolve)));
  assert.equal(burst.client.noOpCount, 100);
  assert.ok(burst.client.noOpLatencyMs.p99 >= 0);
  assert.ok(burst.client.userMs >= 0);
});

test('requires identical numeric boot and placement generations for a resume', () => {
  assert.equal(sameBoot({ generation: 0, boot: 1 }, { generation: 0, boot: 1 }), true);
  assert.equal(sameBoot({ generation: 0, boot: 1 }, { generation: 0, boot: 2 }), false);
  assert.equal(sameBoot({}, {}), false);
});
