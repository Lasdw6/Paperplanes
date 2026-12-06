import { AsyncLocalStorage } from 'node:async_hooks';
import { execFile } from 'node:child_process';
import { mkdir, readFile, rename, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { promisify } from 'node:util';
import type { BaseParticipant, BenchmarkConfig, BenchmarkRunOutcome, BenchmarkTask } from '@benchsdk/runner';

type Mode = 'dax' | 'burst';
export const taskEvidence = new AsyncLocalStorage<{ mode: Mode; guestOomKills?: number }>();
export const evidenceDirectory = () => process.env.PP_BENCH_EVIDENCE_DIR ?? 'results/paperplanes-evidence';
const runCollector = promisify(execFile);
const phases = ['prepare', 'cache_clear', 'bun_download', 'bun_unpack', 'clone', 'install', 'typecheck'];
let loggingPreflight: { key: string; result: Promise<void> } | undefined;

export function requireTaskEvidence() {
  const evidence = taskEvidence.getStore();
  if (!evidence) throw new Error('Use a paperplanes-dax or paperplanes-tti benchmark entrypoint for Paperplanes evidence');
  return evidence;
}

export function incompleteDax(stdout: string, stderr: string) {
  const lines = stdout.split('\n');
  return !lines.some((line) => line.startsWith('BENCH_DONE\t'))
    || lines.some((line) => line.startsWith('BENCH_FAIL\t'))
    || stderr.split('\n').some((line) => line.startsWith('BENCH_ERROR\t'))
    || !phases.every((phase) => lines.some((line) => line.startsWith(`BENCH_PHASE\t${phase}\t`)));
}

export async function collectHost(argument: string) {
  const collector = process.env.PP_BENCH_HOST_COLLECTOR;
  if (!collector) throw new Error('Set PP_BENCH_HOST_COLLECTOR before running the benchmark');
  const { stdout } = await runCollector(collector, [argument], {
    timeout: 4_000,
    killSignal: 'SIGKILL',
    maxBuffer: 64 * 1024,
  });
  return JSON.parse(stdout) as Record<string, unknown>;
}

export async function checkNodeLogging() {
  const environment = await collectHost('--check-log');
  if (typeof environment.rust_log !== 'string') throw new Error('The live node RUST_LOG was unavailable');
  const levels = environment.rust_log.split(',')
    .flatMap((directive) => {
      const match = /^\s*pp_exec_stats\s*=(.*)$/.exec(directive);
      return match ? [match[1].trim().toLowerCase()] : [];
    });
  const effective = levels.at(-1);
  const enabled = ['warn', 'info', 'debug', 'trace'];
  if (!effective || levels.includes('off') || !enabled.includes(effective)) {
    throw new Error('The live node must enable pp_exec_stats at warn or a more verbose level');
  }
  if (effective !== environment.pp_exec_stats) {
    throw new Error('The reported pp_exec_stats level does not match the live node RUST_LOG');
  }
  const directory = evidenceDirectory();
  await mkdir(directory, { recursive: true, mode: 0o700 });
  await writeFile(join(directory, 'environment.json'), JSON.stringify(environment, null, 2) + '\n', { mode: 0o600 });
}

export function preflightNodeLogging() {
  const key = JSON.stringify([process.env.PP_BENCH_URL, process.env.PP_BENCH_HOST_COLLECTOR, evidenceDirectory()]);
  if (loggingPreflight?.key === key) return loggingPreflight.result;
  const result = checkNodeLogging();
  loggingPreflight = { key, result };
  return result;
}

export function evidenceTask<T extends BaseParticipant>(mode: Mode, task: BenchmarkTask<T>): BenchmarkTask<T> {
  return (ctx) => {
    const evidence: { mode: Mode; guestOomKills?: number } = { mode };
    return taskEvidence.run(evidence, async () => {
      try {
        return await task(ctx);
      } finally {
        ctx.measure({ guest_oom_kills: evidence.guestOomKills ?? null });
      }
    });
  };
}

interface LegacyResult {
  provider: string;
  iterations: Record<string, unknown>[];
}

async function annotateLatest(file: URL, outcome: BenchmarkRunOutcome) {
  const records = outcome.participants.find(({ participant }) => participant === 'paperplanes')?.records;
  if (!records) return;
  const payload = JSON.parse(await readFile(file, 'utf8')) as { results: LegacyResult[] };
  const result = payload.results.find(({ provider }) => provider === 'paperplanes');
  if (!result || result.iterations.length !== records.length) {
    throw new Error('Cannot match Paperplanes evidence to the legacy result rows');
  }
  const ordered = [...records].sort((a, b) => a.taskIndex - b.taskIndex);
  for (const [index, iteration] of result.iterations.entries()) {
    iteration.guest_oom_kills = ordered[index].data?.guest_oom_kills ?? null;
  }
  const scratch = new URL(file.href + '.evidence.tmp');
  await writeFile(scratch, JSON.stringify(payload, null, 2) + '\n');
  await rename(scratch, file);
}

export function evidenceConfig<T extends BaseParticipant>(config: BenchmarkConfig<T>, file: URL): BenchmarkConfig<T> {
  return {
    ...config,
    onComplete: async (outcome) => {
      await config.onComplete?.(outcome);
      await annotateLatest(file, outcome);
    },
  };
}
