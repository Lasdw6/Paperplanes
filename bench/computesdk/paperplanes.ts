import { defineProvider } from '@computesdk/provider';
import type { RunCommandOptions } from 'computesdk';

interface Config {
  baseUrl: string;
  operateToken: string;
  adminToken: string;
  profileId: string;
}

interface Sandbox {
  config: Config;
  id: string;
}

async function request(config: Config, method: string, path: string, body?: object) {
  const token = method === 'DELETE' ? config.adminToken : config.operateToken;
  const response = await fetch(new URL(`/v0/sandboxes${path}`, config.baseUrl), {
    method,
    headers: {
      Authorization: `Bearer ${token}`,
      ...(body ? { 'Content-Type': 'application/json' } : {}),
    },
    body: body ? JSON.stringify(body) : undefined,
    redirect: 'error',
  });
  return response;
}

function requireSuccess(response: Response, operation: string) {
  if (!response.ok) {
    throw new Error(`Paperplanes ${operation} returned HTTP ${response.status}`);
  }
}

const provider = defineProvider<Sandbox, Config>({
  name: 'paperplanes',
  methods: {
    instances: {
      create: async (config) => {
        const response = await request(config, 'POST', '', { profile_id: config.profileId });
        requireSuccess(response, 'create');
        const { id } = await response.json();
        return { instance: { config, id }, instanceId: id };
      },
      getById: async (config, id) => {
        const response = await request(config, 'GET', `/${encodeURIComponent(id)}`);
        if (response.status === 404) return null;
        requireSuccess(response, 'get');
        await response.json();
        return { instance: { config, id }, instanceId: id };
      },
      list: async (config) => {
        const response = await request(config, 'GET', '');
        requireSuccess(response, 'list');
        const { items }: { items: { id: string }[] } = await response.json();
        return items.map(({ id }) => ({ instance: { config, id }, instanceId: id }));
      },
      destroy: async (config, id) => {
        const response = await request(config, 'DELETE', `/${encodeURIComponent(id)}`);
        if (response.status !== 404) requireSuccess(response, 'destroy');
      },
      runCommand: async ({ config, id }, command, options?: RunCommandOptions) => {
        const { cwd, env, timeout } = options ?? {};
        const argv = cwd
          ? ['/bin/sh', '-c', 'cd -- "$1" && exec /bin/sh -c "$2"', 'paperplanes', cwd, command]
          : ['/bin/sh', '-c', command];
        if (env) argv.unshift('/usr/bin/env', '--', ...Object.entries(env).map(([key, value]) => `${key}=${value}`));
        const response = await request(config, 'POST', `/${encodeURIComponent(id)}/exec`, {
          argv,
          timeout_ms: timeout,
        });
        requireSuccess(response, 'exec');
        const { exit_code, stdout, stderr } = await response.json();
        return { exitCode: exit_code, stdout, stderr };
      },
    },
  },
});

export const paperplanesParticipant = {
  name: 'paperplanes',
  requiredEnvVars: ['PP_BENCH_URL', 'PP_BENCH_OPERATE_TOKEN', 'PP_BENCH_ADMIN_TOKEN'],
  createCompute: () => {
    const url = new URL(process.env.PP_BENCH_URL!);
    if (url.protocol !== 'https:' && !(url.protocol === 'http:' && ['localhost', '127.0.0.1', '[::1]'].includes(url.hostname))) {
      throw new Error('Use HTTPS or a loopback tunnel for the runtime API');
    }
    return provider({
      baseUrl: url.origin,
      operateToken: process.env.PP_BENCH_OPERATE_TOKEN!,
      adminToken: process.env.PP_BENCH_ADMIN_TOKEN!,
      profileId: process.env.PP_BENCH_PROFILE ?? 'agent',
    });
  },
};
