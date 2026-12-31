import assert from 'node:assert/strict';
import { mkdtempSync, rmdirSync, unlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';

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
