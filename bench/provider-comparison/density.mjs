import { appendFileSync, mkdirSync, writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { setTimeout as wait } from 'node:timers/promises';

import { command, destroy, failure, liveConfig, reject, setupGuest, sweep, waitForEmpty } from './run.mjs';
import { percentiles } from './summary.mjs';

const counts = {
  'c8i.2xlarge': [1, 2, 3, 4, 5, 6, 7],
  'c8i.8xlarge': [1, 4, 8, 12, 16, 20, 24, 28, 32],
  'c7i.metal-24xl': [1, 8, 16, 24, 32, 40, 48, 56, 64, 72, 80, 88, 96],
};
const quietMs = 75_000;
const threshold = baseline => Math.max(baseline * 1.25, baseline + 50);

function collect(rows) {
  const values = rows.filter(result => result.ok).map(result => result.ms);
  return { ...percentiles(values), max: values.length ? Math.max(...values) : null, failed: rows.length - values.length };
}

async function timed(work) {
  const startedAt = Date.now();
  const start = performance.now();
  try {
    await work();
    return { ok: true, ms: performance.now() - start, startedAt, finishedAt: Date.now() };
  } catch (error) {
    return { ok: false, ms: performance.now() - start, error: failure(error), startedAt, finishedAt: Date.now() };
  }
}

async function cohort(adapter, config, count, sleep, live, write) {
  const record = { kind: 'density', count, mode: sleep ? 'sleep-on' : 'sleep-off', created: [], active: [], idle: [], load: [] };
  const guests = [];
  const directory = '/var/tmp/ppbench';
  const socket = directory + '/memory.sock';
  try {
    record.created = await Promise.all(Array.from({ length: count }, (_, index) => {
      return timed(async () => {
        const deadline = AbortSignal.timeout(120_000);
        const box = await adapter.create('density-' + count + '-' + (index + 1), deadline);
        live.set(box.id, { group: 'density-' + count, index: index + 1 });
        const version = await command(box, ['node', '-v'], 15_000, deadline);
        if (!/^v\d+\.\d+\.\d+$/.test(version) || box.region !== config.region) reject('density_placement_or_version');
        guests[index] = { box, index: index + 1 };
      });
    }));
    if (record.created.some(result => !result.ok)) reject('density_admission_failed');
    // Finish setup before starting the CPU round. Keep tracked IDs if any setup fails.
    const setups = await Promise.allSettled(guests.map(async guest => {
      const details = { metrics: {} };
      guest.main = await setupGuest(guest.box, details, config, directory);
      return details.guest;
    }));
    record.guests = setups.map(result => result.status === 'fulfilled' ? result.value : failure(result.reason));
    if (setups.some(result => result.status === 'rejected')) reject('density_guest_setup_failed');

    // A 40%-of-one-vCPU duty cycle is 20% of each two-vCPU guest.
    const loading = Promise.allSettled(guests.map(async guest =>
      JSON.parse(await command(guest.box, ['node', guest.main, 'duty-cycle'], 25_000))));
    await wait(4000);
    record.active = await Promise.all(guests.map(({ box }) =>
      timed(async () => { await command(box, ['node', '-v']); })));
    const load = await loading;
    record.load = load.map((result, index) => {
      if (result.status !== 'fulfilled') return { ok: false, error: failure(result.reason) };
      const value = result.value;
      const fraction = value.cpuMs / (2 * value.wallMs);
      const overlap = value.startedAt <= record.active[index].startedAt && value.finishedAt >= record.active[index].finishedAt;
      return { ...value, fraction, overlap, ok: overlap && fraction >= 0.15 && fraction <= 0.25 };
    });

    const memory = await Promise.allSettled(guests.map(async guest =>
      JSON.parse(await command(guest.box, ['node', guest.main, 'memory-start', socket]))));
    if (memory.some(result => result.status !== 'fulfilled' ||
        !/^[a-f0-9]{64}$/.test(result.value.nonce) || result.value.sequence !== 1)) reject('density_memory_setup_failed');
    const baseline = await adapter.counters();
    await wait(quietMs);
    const parked = await adapter.counters();
    if (parked.epoch !== baseline.epoch || parked.wakes !== baseline.wakes ||
        parked.sleeps - baseline.sleeps !== (sleep ? count : 0)) reject('density_sleep_state_mismatch');
    record.idle = await Promise.all(guests.map(({ box, main }, index) => timed(async () => {
      const next = JSON.parse(await command(box, ['node', main, 'memory-read', socket], 25_000, AbortSignal.timeout(40_000)));
      if (next.nonce !== memory[index].value.nonce || next.sequence !== 2) reject('density_memory_lost');
    })));
    const awake = await adapter.counters();
    record.power = {
      slept: parked.sleeps - baseline.sleeps,
      woke: awake.wakes - baseline.wakes,
      refusals: parked.refusals,
      sameEpoch: awake.epoch === baseline.epoch,
    };
    if (!record.power.sameEpoch || record.power.woke !== (sleep ? count : 0) || awake.sleeps !== parked.sleeps) {
      reject('density_wake_state_mismatch');
    }
    if (record.active.some(result => !result.ok) || record.idle.some(result => !result.ok) ||
        record.load.some(result => !result.ok)) reject('density_load_or_probe_failed');
  } catch (error) {
    record.error = failure(error);
  } finally {
    for (const id of live.keys()) await destroy(adapter, id, live, write);
  }
  record.stats = { create: collect(record.created), active: collect(record.active), idle: collect(record.idle) };
  return record;
}

async function main() {
  const [mode, run, output] = process.argv.slice(2);
  if (mode === '--dry') {
    console.log(JSON.stringify({ counts, quietMs, dutyCycle: 0.20, threshold: '25% and 50 ms' }));
    return;
  }
  if (!['sleep-on', 'sleep-off'].includes(mode)) throw new Error('Usage: node density.mjs sleep-on|sleep-off ppbench-<run> <output>');
  const config = liveConfig(['paperplanes', 'standard', 'warm', run, output], true);
  // Import only after argument validation to keep dry mode off the provider.
  const { paperplanes } = await import('./paperplanes.mjs');
  const adapter = paperplanes(config);
  const out = resolve(config.output);
  mkdirSync(out, { mode: 0o700 });
  const raw = resolve(out, 'raw.jsonl');
  writeFileSync(raw, '', { flag: 'wx', mode: 0o600 });
  const write = row => appendFileSync(raw, JSON.stringify(row) + '\n');
  const live = new Map();
  const rows = [];
  let interrupted = false;
  let zero = false;
  for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) process.on(signal, () => { interrupted = true; });
  try {
    write({ kind: 'density-config', mode, run, host: config.host, region: config.region, zone: config.zone,
      profile: adapter.profile, vcpus: config.vcpus, memoryMiB: config.memoryMiB, imageFingerprints: config.imageFingerprints,
      planned: counts[config.host], quietMs, scheduledAt: new Date().toISOString() });
    async function check(count) {
      await waitForEmpty(adapter);
      const row = await cohort(adapter, config, count, mode === 'sleep-on', live, write);
      const baseline = rows[0];
      row.passes = !row.error && (!baseline || ['create', 'active', 'idle'].every(metric =>
        row.stats[metric].max <= threshold(baseline.stats[metric].max)));
      write(row);
      rows.push(row);
      if (live.size) reject('density_cleanup_pending');
      return row.passes;
    }

    let passing = 0;
    let failing;
    for (const count of counts[config.host]) {
      if (interrupted) break;
      if (!(await check(count))) {
        failing = count;
        break;
      }
      passing = count;
    }
    // Refine the first passing/failing interval without repeating or discarding probes.
    while (!interrupted && passing > 0 && failing - passing > 1) {
      const count = Math.floor((passing + failing) / 2);
      if (await check(count)) passing = count;
      else failing = count;
    }
  } catch (error) {
    write({ kind: 'density-error', error: failure(error) });
    process.exitCode = 1;
  } finally {
    zero = await sweep(adapter, config, live, write);
    await adapter.close();
    const ranked = rows.toSorted((left, right) => left.count - right.count);
    const firstFailure = ranked.find(row => !row.passes);
    const result = {
      mode, host: config.host, counts: rows.map(row => ({
        count: row.count, passes: row.passes, stats: row.stats, error: row.error,
      })),
      highestPassingMeasuredCount: ranked.filter(row => row.passes).at(-1)?.count ?? null,
      firstFailingMeasuredCount: firstFailure?.count ?? null,
      sandboxCleanupVerified: zero, interrupted,
    };
    writeFileSync(resolve(out, 'summary.json'), JSON.stringify(result, null, 2) + '\n', { mode: 0o600 });
    if (!zero || interrupted || !rows[0]?.passes) process.exitCode = 1;
  }
}

main().catch(error => {
  console.error(error.message?.startsWith('Usage:') || error.message?.startsWith('Set ') ? error.message : failure(error));
  process.exitCode = 1;
});
