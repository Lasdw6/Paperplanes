import { AsyncLocalStorage } from 'node:async_hooks';
import { channel } from 'node:diagnostics_channel';
import { mkdir, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { defineProvider } from '@computesdk/provider';
import { PaperplanesHttpClient } from '@paperplanes/http-client';
import type { InstanceInfo, RunCommandOptions } from 'computesdk';
import { collectHost, evidenceDirectory, incompleteDax, preflightNodeLogging, requireTaskEvidence } from './evidence.ts';

interface Config {
  client: PaperplanesHttpClient;
  operateToken: string;
  adminToken: string;
  profileId: string;
}

interface Sandbox {
  config: Config;
  id: string;
  createTrace?: HttpTrace;
}

interface HttpTrace {
  startMs: number;
  sentMs?: number;
  headersMs?: number;
  bodyMs?: number;
}

interface ExecReply {
  exit_code: number;
  stdout: string;
  stderr: string;
  guest_oom_kills?: number;
}

interface Attempt {
  activeExecs: number;
  failed: boolean;
  guestExitCode?: number;
  guestOomKills?: number;
  capture?: Promise<void>;
}

const attempts = new Map<string, Attempt>();
const sandboxIdPattern = /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/;
const traceHttp = process.env.PP_BENCH_TRACE_HTTP === '1';
const httpTrace = new AsyncLocalStorage<HttpTrace>();
if (traceHttp) {
  const requests = new WeakMap<object, HttpTrace>();
  channel('undici:request:create').subscribe((message) => {
    const trace = httpTrace.getStore();
    if (trace) requests.set((message as { request: object }).request, trace);
  });
  channel('undici:client:sendHeaders').subscribe((message) => {
    const trace = requests.get((message as { request: object }).request);
    if (trace) trace.sentMs ??= performance.now();
  });
}

async function request(
  config: Config, method: string, path: string, body?: object, trace?: HttpTrace, signal?: AbortSignal,
) {
  const token = method === 'DELETE' ? config.adminToken : config.operateToken;
  const send = () => config.client.request(`/v0/sandboxes${path}`, {
    method,
    headers: {
      Authorization: `Bearer ${token}`,
      ...(body ? { 'Content-Type': 'application/json' } : {}),
    },
    body: body ? JSON.stringify(body) : undefined,
    signal,
  });
  if (!trace) return send();
  const response = await httpTrace.run(trace, send);
  trace.headersMs = performance.now();
  return response;
}

type Response = Awaited<ReturnType<PaperplanesHttpClient['request']>>;

async function requireSuccess(response: Response, operation: string) {
  if (!response.ok) {
    await response.body?.cancel();
    throw new Error(`Paperplanes ${operation} returned HTTP ${response.status}`);
  }
}

async function captureEvidence(config: Config, id: string, attempt: Attempt) {
  if (!sandboxIdPattern.test(id)) throw new Error('Invalid sandbox ID for evidence capture');
  const collectGuest = async () => {
    const response = await request(config, 'POST', `/${id}/exec`, {
      argv: ['dmesg'],
      timeout_ms: 2_000,
    }, undefined, AbortSignal.timeout(4_000));
    await requireSuccess(response, 'failure dmesg');
    const reply = await response.json() as ExecReply;
    return { exit_code: reply.exit_code, stdout: reply.stdout.slice(-32_768), stderr: reply.stderr.slice(-4_096) };
  };
  const [guest, host] = await Promise.allSettled([collectGuest(), collectHost(id)]);
  const result = (capture: PromiseSettledResult<unknown>) => capture.status === 'fulfilled'
    ? capture.value
    : { error: capture.reason instanceof Error ? capture.reason.message : String(capture.reason) };
  const directory = evidenceDirectory();
  await mkdir(directory, { recursive: true, mode: 0o700 });
  await writeFile(join(directory, `${id}.json`), JSON.stringify({
    captured_at: new Date().toISOString(),
    failed_exec: attempt.failed,
    unfinished_exec: attempt.activeExecs > 0,
    guest_exit_code: attempt.guestExitCode ?? null,
    guest_oom_kills: attempt.guestOomKills ?? null,
    guest_dmesg: result(guest),
    host_cgroup: result(host),
  }, null, 2) + '\n', { mode: 0o600 });
}

async function deleteSandbox(config: Config, id: string) {
  let failure: unknown;
  for (const backoff of [0, 100, 250]) {
    if (backoff) await delay(backoff);
    try {
      const response = await request(
        config, 'DELETE', `/${encodeURIComponent(id)}`, undefined, undefined, AbortSignal.timeout(2_500),
      );
      if (response.status !== 404) await requireSuccess(response, 'destroy');
      await response.body?.cancel();
      return;
    } catch (error) {
      failure = error;
    }
  }
  console.error(`Paperplanes could not delete sandbox ${id} after three attempts:`, failure);
  throw failure;
}

const provider = defineProvider<Sandbox, Config>({
  name: 'paperplanes',
  methods: {
    instances: {
      create: async (config) => {
        requireTaskEvidence();
        await preflightNodeLogging();
        const createTrace: HttpTrace | undefined = traceHttp ? { startMs: performance.now() } : undefined;
        const response = await request(config, 'POST', '', { profile_id: config.profileId }, createTrace);
        await requireSuccess(response, 'create');
        const { id } = await response.json() as { id: string };
        if (createTrace) createTrace.bodyMs = performance.now();
        return { instance: { config, id, ...(createTrace ? { createTrace } : {}) }, instanceId: id };
      },
      getById: async (config, id) => {
        const response = await request(config, 'GET', `/${encodeURIComponent(id)}`);
        if (response.status === 404) {
          await response.body?.cancel();
          return null;
        }
        await requireSuccess(response, 'get');
        await response.json();
        return { instance: { config, id }, instanceId: id };
      },
      list: async (config) => {
        const response = await request(config, 'GET', '');
        await requireSuccess(response, 'list');
        const { items } = await response.json() as { items: { id: string }[] };
        return items.map(({ id }) => ({ instance: { config, id }, instanceId: id }));
      },
      getInfo: async ({ config, id }): Promise<InstanceInfo> => {
        const response = await request(config, 'GET', `/${encodeURIComponent(id)}`);
        await requireSuccess(response, 'get');
        const { state, created_at_ms } = await response.json() as {
          state: 'running' | 'paused';
          created_at_ms: number;
        };
        return {
          id,
          provider: 'paperplanes',
          status: state === 'paused' ? 'stopped' : 'running',
          createdAt: new Date(created_at_ms),
          timeout: 30_000,
        };
      },
      getUrl: async () => {
        throw new Error('Paperplanes does not expose sandbox port URLs');
      },
      destroy: async (config, id) => {
        const attempt = attempts.get(id);
        if (attempt && (attempt.activeExecs || attempt.failed || attempt.guestOomKills)) {
          attempt.capture ??= captureEvidence(config, id, attempt).catch((error: unknown) => {
            console.error(`Paperplanes evidence capture failed for ${id}:`, error);
          });
          await attempt.capture;
        }
        attempts.delete(id);
        await deleteSandbox(config, id);
      },
      runCommand: async (sandbox, command, options?: RunCommandOptions) => {
        const evidence = requireTaskEvidence();
        const started = performance.now();
        const { config, id, createTrace } = sandbox;
        delete sandbox.createTrace;
        const execTrace: HttpTrace | undefined = createTrace ? { startMs: started } : undefined;
        const { cwd, env, timeout } = options ?? {};
        const argv = cwd
          ? ['/bin/sh', '-c', 'cd -- "$1" && exec /bin/sh -c "$2"', 'paperplanes', cwd, command]
          : ['/bin/sh', '-c', command];
        if (env) argv.unshift('/usr/bin/env', '--', ...Object.entries(env).map(([key, value]) => `${key}=${value}`));
        const attempt: Attempt = attempts.get(id) ?? { activeExecs: 0, failed: false };
        attempts.set(id, attempt);
        attempt.activeExecs++;
        try {
          const response = await request(config, 'POST', `/${encodeURIComponent(id)}/exec`, {
            argv, timeout_ms: timeout,
          }, execTrace);
          await requireSuccess(response, 'exec');
          const reply = await response.json() as ExecReply;
          const completed = performance.now();
          const oom = (reply.guest_oom_kills ?? 0) > 0;
          const incomplete = evidence.mode === 'dax' && incompleteDax(reply.stdout, reply.stderr);
          attempt.guestExitCode = reply.exit_code;
          attempt.failed ||= reply.exit_code !== 0 || oom || incomplete;
          if (reply.guest_oom_kills !== undefined) {
            attempt.guestOomKills = (attempt.guestOomKills ?? 0) + reply.guest_oom_kills;
            evidence.guestOomKills = (evidence.guestOomKills ?? 0) + reply.guest_oom_kills;
          }
          if (execTrace) {
            execTrace.bodyMs = completed;
            console.error(JSON.stringify({ event: 'paperplanes_burst_http', id, create: createTrace, exec: execTrace }));
          }
          const failure = oom ? `Paperplanes guest reported ${reply.guest_oom_kills} OOM kills`
            : incomplete ? 'Paperplanes DAX output is missing a complete phase trace' : '';
          return {
            exitCode: reply.exit_code || (failure ? 1 : 0),
            stdout: reply.stdout,
            stderr: failure ? `${reply.stderr}\n${failure}` : reply.stderr,
            durationMs: completed - started,
          };
        } catch (error) {
          attempt.failed = true;
          throw error;
        } finally {
          attempt.activeExecs--;
        }
      },
    },
  },
});

// ComputeSDK calls createCompute for each iteration in the same runner.
let httpClient: { url: string; client: PaperplanesHttpClient } | undefined;

export const paperplanesParticipant = {
  name: 'paperplanes',
  requiredEnvVars: ['PP_BENCH_URL', 'PP_BENCH_OPERATE_TOKEN', 'PP_BENCH_ADMIN_TOKEN', 'PP_BENCH_HOST_COLLECTOR'],
  createCompute: () => {
    requireTaskEvidence();
    const url = process.env.PP_BENCH_URL!;
    if (httpClient?.url !== url) {
      httpClient = { url, client: new PaperplanesHttpClient(url) };
    }
    return provider({
      client: httpClient.client,
      operateToken: process.env.PP_BENCH_OPERATE_TOKEN!,
      adminToken: process.env.PP_BENCH_ADMIN_TOKEN!,
      profileId: process.env.PP_BENCH_PROFILE ?? 'agent',
    });
  },
};
