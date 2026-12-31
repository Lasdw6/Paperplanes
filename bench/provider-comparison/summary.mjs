import { readFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';

const operations = [
  'create', 'firstCommand', 'inspect', 'upload', 'download', 'cpu', 'disk',
  'diskWrite', 'diskRead', 'memorySetup', 'sleepIdle', 'sleep', 'sleepCapture', 'wake',
];
const costCategories = [
  'sandboxHost', 'client', 'storage', 'network', 'controlPlane', 'setup',
  'operator', 'providerFees', 'tax',
];

export function percentiles(values) {
  const sorted = values.toSorted((a, b) => a - b);
  const rank = percentile => sorted[Math.ceil(sorted.length * percentile) - 1] ?? null;
  return { p50: rank(0.5), p95: rank(0.95), p99: rank(0.99) };
}

function stats(rows, getMetric) {
  const observed = rows.map(getMetric).filter(Boolean);
  const values = observed.filter(row => row.ok).map(row => row.ms);
  return {
    success: values.length, failures: observed.length - values.length,
    ...percentiles(values),
  };
}

function money(ledger, usableHours, usefulHours) {
  if (!ledger) return { status: 'awaiting-cost-ledger' };
  if (!['metered', 'estimated'].includes(ledger.basis) || !ledger.source || !ledger.allocation ||
      !costCategories.every(name => Number.isFinite(ledger.usd?.[name]) && ledger.usd[name] >= 0)) {
    throw new Error('Cost ledger must contain every USD category, a basis, sources and an allocation');
  }
  const totalUsd = costCategories.reduce((total, name) => total + ledger.usd[name], 0);
  return {
    status: ledger.basis, source: ledger.source, allocation: ledger.allocation, usd: ledger.usd,
    totalUsd,
    usdPerSandboxHour: usableHours > 0 ? totalUsd / usableHours : null,
    usdPerUsefulHour: usefulHours > 0 ? totalUsd / usefulHours : null,
  };
}

export function summarize(raw, ledger) {
  const events = readFileSync(raw, 'utf8').trim().split('\n').map(line => JSON.parse(line));
  const config = events.find(row => row.kind === 'config');
  if (!config) throw new Error('Benchmark configuration is missing');
  const samples = events.filter(row => row.kind === 'sample');
  const starts = new Map(events.filter(row => row.kind === 'observed-start')
    .map(row => [row.group + '-' + row.index, row.observed]));
  const unexpectedFailures = samples.filter(row => !row.ok &&
    !(row.group === 'burst' && ['capacity_exceeded', 'create_queue_full', 'create_queue_timeout']
      .includes(row.metrics.create?.error?.code))).length;
  const groups = Object.fromEntries(Object.entries(config.planned).map(([group, planned]) => {
    const rows = samples.filter(sample => sample.group === group);
    const ttiMetric = sample => ({ ok: sample.ttiMs !== undefined, ms: sample.ttiMs });
    const tti = stats(rows, ttiMetric);
    const metricsFor = selected => Object.fromEntries(operations.map(operation => [operation, stats(selected, sample => {
      if (operation === 'diskRead' && sample.disk) return { ok: true, ms: sample.disk.readMs };
      if (operation === 'diskWrite' && sample.disk) return { ok: true, ms: sample.disk.writeMs };
      return sample.metrics[operation];
    })]));
    const modes = ['warm', 'cold', 'unknown'];
    const samplesByStart = Object.fromEntries(modes.map(mode => [
      mode, rows.filter(row => (starts.get(row.group + '-' + row.index) ?? 'unknown') === mode),
    ]));
    const byObservedStart = Object.fromEntries(modes.map(mode => [mode, stats(samplesByStart[mode], ttiMetric)]));
    const metricsByObservedStart = Object.fromEntries(modes.map(mode => [mode, metricsFor(samplesByStart[mode])]));
    return [group, {
      planned, completed: rows.length, missing: planned - rows.length,
      passed: rows.filter(row => row.ok).length, failures: rows.filter(row => !row.ok).length,
      tti, byObservedStart, metrics: metricsFor(rows), metricsByObservedStart,
    }];
  }));
  const usefulHours = samples.reduce((sum, row) => sum + row.usefulMs, 0) / 3_600_000;
  const successfulBurstMs = events.filter(row => row.kind === 'delete' && row.ok)
    .reduce((total, row) => total + (row.usableBurstMs ?? 0), 0);
  const usableSandboxHours = (samples.reduce((sum, row) => sum + row.usableSandboxMs, 0) +
    successfulBurstMs) / 3_600_000;
  const lastCleanup = events.filter(row => row.kind === 'cleanup').at(-1);
  return {
    units: 'milliseconds',
    completed: Object.values(groups).every(group => group.missing === 0) &&
      !events.some(row => row.kind === 'run-error'),
    failures: samples.filter(row => !row.ok).length, unexpectedFailures,
    groups,
    burstWallMs: events.find(row => row.kind === 'burst')?.wallMs ?? null,
    burstClient: events.find(row => row.kind === 'burst')?.client ?? null,
    cleanupFailures: events.filter(row => row.kind === 'delete' && !row.ok).length,
    sandboxCleanupVerified: lastCleanup?.remaining === 0 && lastCleanup.tracked === 0,
    usefulHours, usableSandboxHours, cost: money(ledger, usableSandboxHours, usefulHours),
  };
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  const [, , raw, ledger] = process.argv;
  if (!raw) throw new Error('Usage: node summary.mjs <raw.jsonl> [cost-ledger.json]');
  console.log(JSON.stringify(summarize(raw, ledger ? JSON.parse(readFileSync(ledger, 'utf8')) : undefined), null, 2));
}
