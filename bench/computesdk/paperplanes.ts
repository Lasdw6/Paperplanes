import { AsyncLocalStorage } from 'node:async_hooks';
import { channel } from 'node:diagnostics_channel';
import { defineProvider } from '@computesdk/provider';
import { PaperplanesHttpClient } from '@paperplanes/http-client';
import type { InstanceInfo, RunCommandOptions } from 'computesdk';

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

async function request(config: Config, method: string, path: string, body?: object, trace?: HttpTrace) {
  const token = method === 'DELETE' ? config.adminToken : config.operateToken;
  const send = () => config.client.request(`/v0/sandboxes${path}`, {
    method,
    headers: {
      Authorization: `Bearer ${token}`,
      ...(body ? { 'Content-Type': 'application/json' } : {}),
    },
    body: body ? JSON.stringify(body) : undefined,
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

const provider = defineProvider<Sandbox, Config>({
  name: 'paperplanes',
  methods: {
    instances: {
      create: async (config) => {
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
        const response = await request(config, 'DELETE', `/${encodeURIComponent(id)}`);
        if (response.status !== 404) await requireSuccess(response, 'destroy');
        await response.body?.cancel();
      },
      runCommand: async (sandbox, command, options?: RunCommandOptions) => {
        const started = performance.now();
        const { config, id, createTrace } = sandbox;
        delete sandbox.createTrace;
        const execTrace: HttpTrace | undefined = createTrace ? { startMs: started } : undefined;
        const { cwd, env, timeout } = options ?? {};
        const argv = cwd
          ? ['/bin/sh', '-c', 'cd -- "$1" && exec /bin/sh -c "$2"', 'paperplanes', cwd, command]
          : ['/bin/sh', '-c', command];
        if (env) argv.unshift('/usr/bin/env', '--', ...Object.entries(env).map(([key, value]) => `${key}=${value}`));
        const response = await request(config, 'POST', `/${encodeURIComponent(id)}/exec`, {
          argv,
          timeout_ms: timeout,
        }, execTrace);
        await requireSuccess(response, 'exec');
        const { exit_code, stdout, stderr } = await response.json() as {
          exit_code: number;
          stdout: string;
          stderr: string;
        };
        const completed = performance.now();
        if (execTrace) {
          execTrace.bodyMs = completed;
          console.error(JSON.stringify({ event: 'paperplanes_burst_http', id, create: createTrace, exec: execTrace }));
        }
        return { exitCode: exit_code, stdout, stderr, durationMs: completed - started };
      },
    },
  },
});

// ComputeSDK calls createCompute for each iteration in the same runner.
let httpClient: { url: string; client: PaperplanesHttpClient } | undefined;

export const paperplanesParticipant = {
  name: 'paperplanes',
  requiredEnvVars: ['PP_BENCH_URL', 'PP_BENCH_OPERATE_TOKEN', 'PP_BENCH_ADMIN_TOKEN'],
  createCompute: () => {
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
