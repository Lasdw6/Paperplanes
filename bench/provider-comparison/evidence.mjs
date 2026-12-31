import { execFile } from 'node:child_process';
import { cpus } from 'node:os';
import { monitorEventLoopDelay } from 'node:perf_hooks';
import { promisify } from 'node:util';

import { percentiles } from './summary.mjs';

const exec = promisify(execFile);
const journalSandbox = /\bsandbox=(?:")?([a-f0-9-]{36})/;
const journalPhase = /\bphase=(?:")?([a-z_]+)/;

export function observedStarts(log) {
  const events = new Map();
  const plain = log.replace(/\x1b\[[0-9;]*m/g, '');
  for (const line of plain.split('\n')) {
    const id = journalSandbox.exec(line)?.[1];
    const phase = journalPhase.exec(line)?.[1];
    if (!id || !phase) continue;
    if (phase === 'warm_cold_fallback' || phase === 'firecracker_boot') {
      events.set(id, 'cold');
    } else if (['warm_pool_adopt', 'warm_resume', 'clone_initialize'].includes(phase) && events.get(id) !== 'cold') {
      events.set(id, 'warm');
    }
  }
  return events;
}

export async function collectStarts(observer, since, ids, write) {
  const { stdout } = await exec(observer, [since], { maxBuffer: 32 * 1024 * 1024, timeout: 30_000 });
  const events = observedStarts(stdout);
  let missing = 0;
  for (const [id, location] of ids) {
    const observed = events.get(id) ?? 'unknown';
    if (observed === 'unknown') missing++;
    write({ kind: 'observed-start', ...location, observed });
  }
  return missing;
}

export async function verifyStartJournal(observer) {
  const since = new Date(Date.now() - 3_600_000).toISOString();
  const { stdout } = await exec(observer, [since], { maxBuffer: 32 * 1024 * 1024, timeout: 30_000 });
  if (!stdout.trim() || stdout.trim() === '-- No entries --') {
    throw new Error('Runtime journal returned no entries');
  }
}

export function sleepRefusals(before, after) {
  return Object.fromEntries(Object.entries(after?.refusals ?? {})
    .map(([reason, total]) => [reason, total - (before?.refusals?.[reason] ?? 0)])
    .filter(([, count]) => count > 0));
}

function cpuTotals() {
  return cpus().reduce((totals, cpu) => ({
    idle: totals.idle + cpu.times.idle,
    all: totals.all + Object.values(cpu.times).reduce((sum, tick) => sum + tick, 0),
  }), { idle: 0, all: 0 });
}

export async function instrumentBurst(count, work) {
  const cpu = process.cpuUsage();
  const system = cpuTotals();
  const delay = monitorEventLoopDelay({ resolution: 10 });
  delay.enable();
  const loop = performance.eventLoopUtilization();
  const dispatchStarted = performance.now();
  const noOps = Array.from({ length: count }, () => {
    const scheduled = performance.now();
    return new Promise(resolve => setImmediate(() => resolve(performance.now() - scheduled)));
  });
  try {
    await work();
    const wallMs = performance.now() - dispatchStarted;
    const overhead = await Promise.all(noOps);
    const nodeCpu = process.cpuUsage(cpu);
    const after = cpuTotals();
    const all = after.all - system.all;
    return {
      wallMs,
      client: {
        userMs: nodeCpu.user / 1000, systemMs: nodeCpu.system / 1000,
        hostCpuBusyFraction: all > 0 ? 1 - (after.idle - system.idle) / all : null,
        eventLoopBusyFraction: performance.eventLoopUtilization(loop).utilization,
        eventLoopDelayP99Ms: delay.count > 0 ? delay.percentile(99) / 1e6 : null,
        noOpCount: count, noOpLatencyMs: percentiles(overhead),
      },
    };
  } finally {
    delay.disable();
  }
}
