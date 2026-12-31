import { appendFileSync, mkdirSync, writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { setTimeout as wait } from 'node:timers/promises';

import { command, destroy, failure, liveConfig, reject, sameBoot, setupGuest, sweep, waitForEmpty } from './run.mjs';
import { percentiles } from './summary.mjs';
import { paperplanes, releaseClient } from './paperplanes.mjs';
import { collectStarts, sleepRefusals, verifyStartJournal } from './evidence.mjs';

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
    const value = await work();
    return { ok: true, ms: performance.now() - start, value, startedAt, finishedAt: Date.now() };
  } catch (error) {
    return { ok: false, ms: performance.now() - start, error: failure(error), startedAt, finishedAt: Date.now() };
  }
}

async function cohort(adapter, config, count, sleep, live, ids, write) {
  const record = { kind: 'density', count, mode: sleep ? 'sleep-on' : 'sleep-off', created: [], active: [], idle: [], load: [] };
  const guests = [];
  const directory = '/var/tmp/ppbench';
  const socket = directory + '/memory.sock';
  try {
    record.created = await Promise.all(Array.from({ length: count }, (_, index) => {
      return timed(async () => {
        const deadline = AbortSignal.timeout(120_000);
        const box = await adapter.create('density-' + count + '-' + (index + 1), deadline);
        const sample = { group: 'density-' + count, index: index + 1 };
        live.set(box.id, sample);
        ids.set(box.id, sample);
        const version = await command(box, ['node', '-v'], 15_000, deadline);
        if (!/^v\d+\.\d+\.\d+$/.test(version)) reject('density_node_version_unexpected');
        guests[index] = { box, index: index + 1 };
      });
    }));
    const refusals = record.created.filter(result => !result.ok);
    if (refusals.length) {
      if (refusals.every(result => result.error.code === 'capacity_exceeded')) reject('density_capacity_limit');
      reject('density_startup_incomplete');
    }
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
    record.active = await Promise.all(guests.map(({ box, main }) =>
      timed(async () => JSON.parse(await command(box, ['node', main, 'clock'])))));
    const load = await loading;
    record.load = load.map((result, index) => {
      if (result.status !== 'fulfilled') return { ok: false, error: failure(result.reason) };
      const value = result.value;
      const fraction = value.cpuMs / (2 * value.wallMs);
      const observed = record.active[index].value;
      const overlap = Number.isFinite(observed) && value.startedAt <= observed && observed <= value.finishedAt;
      return { ...value, fraction, overlap, ok: overlap && fraction >= 0.15 && fraction <= 0.25 };
    });

    const memory = await Promise.allSettled(guests.map(async guest =>
      JSON.parse(await command(guest.box, ['node', guest.main, 'memory-start', socket]))));
    if (memory.some(result => result.status !== 'fulfilled' ||
        !/^[a-f0-9]{64}$/.test(result.value.nonce) || result.value.sequence !== 1)) reject('density_memory_setup_failed');
    const baseline = await Promise.all(guests.map(({ box }) => box.power()));
    if (baseline.some(power => power.state !== 'awake')) reject('density_left_awake_state_early');
    record.schedulerBeforeIdle = (await adapter.health()).idleSleep;
    await wait(quietMs);
    const parked = await Promise.all(guests.map(({ box }) => box.power()));
    record.powerBefore = baseline;
    record.powerAfterIdle = parked;
    record.schedulerAfterIdle = (await adapter.health()).idleSleep;
    if (parked.some((power, index) => !sameBoot(baseline[index], power) ||
        !['awake', 'falling_asleep', 'asleep'].includes(power.state))) {
      reject('density_sleep_evidence_incomplete');
    }
    record.idle = await Promise.all(guests.map(({ box, main }, index) => timed(async () => {
      const next = JSON.parse(await command(box, ['node', main, 'memory-read', socket], 25_000, AbortSignal.timeout(40_000)));
      if (next.nonce !== memory[index].value.nonce || next.sequence !== 2) reject('density_memory_lost');
    })));
    const awake = await Promise.all(guests.map(({ box }) => box.power()));
    record.powerAfterProbe = awake;
    if (awake.some((power, index) => power.state !== 'awake' || !sameBoot(baseline[index], power))) {
      reject('density_wake_state_mismatch');
    }
    if (record.active.some(result => !result.ok) || record.idle.some(result => !result.ok) ||
        record.load.some(result => !result.overlap || result.fraction > 0.25)) reject('density_load_or_probe_incomplete');
    if (!sleep && parked.some(power => power.state !== 'awake')) reject('density_wrong_sleep_policy');
    if (sleep && parked.some(power => power.state !== 'asleep' || power.snapshotBytes <= 0)) {
      reject('density_sleep_capacity_limit');
    }
    if (record.load.some(result => result.fraction < 0.15)) reject('density_cpu_delivery_limit');
  } catch (error) {
    record.error = failure(error);
  } finally {
    for (const id of live.keys()) await destroy(adapter, id, live, write);
  }
  record.measured = !record.error ||
    ['density_capacity_limit', 'density_cpu_delivery_limit', 'density_sleep_capacity_limit'].includes(record.error.code);
  record.sleepRefusals = sleepRefusals(record.schedulerBeforeIdle, record.schedulerAfterIdle);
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
  const config = liveConfig(['paperplanes', 'standard', 'warm', run, output], mode);
  const adapter = await paperplanes(config);
  const out = resolve(config.output);
  mkdirSync(out, { mode: 0o700 });
  const raw = resolve(out, 'raw.jsonl');
  writeFileSync(raw, '', { flag: 'wx', mode: 0o600 });
  const write = row => appendFileSync(raw, JSON.stringify(row) + '\n');
  const live = new Map();
  const ids = new Map();
  const startedAt = new Date().toISOString();
  const rows = [];
  let interrupted = false;
  let zero = false;
  let incomplete = false;
  for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) process.on(signal, () => { interrupted = true; });
  try {
    write({ kind: 'density-config', deployment: 'public Terraform module, not guided setup',
      client: releaseClient, mode, run, host: config.host, region: config.region, zone: config.zone,
      profile: adapter.profile, vcpus: config.vcpus, memoryMiB: config.memoryMiB, imageFingerprints: config.imageFingerprints,
      planned: counts[config.host], quietMs, scheduledAt: startedAt, rehearsal: config.rehearsal });
    const health = await adapter.health();
    write({ kind: 'preflight-health', ...health });
    if (health.sleep !== 'ready') reject('runtime_health_preflight_failed');
    await verifyStartJournal(config.createLog).catch(() => reject('startup_journal_preflight_failed'));
    async function check(count) {
      await waitForEmpty(adapter);
      const row = await cohort(adapter, config, count, mode === 'sleep-on', live, ids, write);
      const baseline = rows[0];
      row.passes = !row.error && (!baseline || ['create', 'active', 'idle'].every(metric =>
        row.stats[metric].max <= threshold(baseline.stats[metric].max)));
      write(row);
      rows.push(row);
      if (live.size) reject('density_cleanup_pending');
      if (!row.measured) reject('density_cohort_incomplete');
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
    incomplete = true;
    write({ kind: 'density-error', error: failure(error) });
    process.exitCode = 1;
  } finally {
    zero = await sweep(adapter, config, live, write);
    try {
      if (await collectStarts(config.createLog, startedAt, ids, write)) {
        incomplete = true;
        write({ kind: 'density-error', error: { code: 'incomplete_startup_evidence' } });
      }
    } catch (error) {
      incomplete = true;
      write({ kind: 'density-error', error: { ...failure(error), code: 'startup_evidence_collection_failed' } });
    }
    await adapter.close();
    const ranked = rows.toSorted((left, right) => left.count - right.count);
    const firstFailure = ranked.find(row => !row.passes);
    const result = {
      mode, host: config.host, counts: rows.map(row => ({
        count: row.count, passes: row.passes, stats: row.stats, error: row.error, sleepRefusals: row.sleepRefusals,
      })),
      densityLabel: 'highest tested count that passed this short check',
      highestPassingMeasuredCount: ranked.filter(row => row.passes).at(-1)?.count ?? null,
      firstFailingMeasuredCount: firstFailure?.count ?? null,
      sandboxCleanupVerified: zero, interrupted, completed: !interrupted && !incomplete && Boolean(rows[0]?.passes),
    };
    writeFileSync(resolve(out, 'summary.json'), JSON.stringify(result, null, 2) + '\n', { mode: 0o600 });
    if (!zero || !result.completed) process.exitCode = 1;
  }
}

main().catch(error => {
  const userMessage = /^(Usage:|Set |Density )/.test(error.message ?? '');
  console.error(userMessage ? error.message : failure(error));
  process.exitCode = 1;
});
