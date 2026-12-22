import { defineProvider } from '@computesdk/provider';
import type { RunCommandOptions } from 'computesdk';
import { CreateHandle, PaperplanesClient, PaperplanesError, type DataOperation, type RuntimeSandbox } from './index.js';

export interface PaperplanesProviderConfig {
  client: PaperplanesClient;
  /** Customer-held client with sandboxes:delete when using a separate lifecycle key. */
  deleteClient?: PaperplanesClient;
  profileId: string;
  /** Map ComputeSDK template IDs to enrolled Paperplanes profiles. */
  profiles?: Readonly<Record<string, string>>;
  dataOperations?: readonly DataOperation[];
  region?: string;
  zone?: string;
  hostLabels?: Readonly<Record<string, string>>;
}

interface Instance {
  client: PaperplanesClient;
  id: string;
}

const createSignal = Symbol('Paperplanes create signal');
const defaultOperations = ['exec', 'files:read', 'files:write'] as const;
const instance = (client: PaperplanesClient, id: string) => ({ instance: { client, id }, instanceId: id });

function runtime({ client, id }: Instance): RuntimeSandbox {
  const connected = client.runtimeFor(id);
  if (!connected) throw new Error('Open the original Paperplanes runtime binding before accessing this sandbox');
  return connected;
}

function absolute(path: string): string {
  if (!path.startsWith('/')) throw new TypeError('Paperplanes guest file paths must be absolute');
  return path;
}

async function filesystemCommand(sandbox: Instance, argv: string[]): Promise<string> {
  const result = await runtime(sandbox).exec({ argv });
  if (result.exit_code !== 0) throw new Error('Paperplanes guest filesystem command failed');
  return result.stdout;
}

const definePaperplanes = defineProvider<Instance, PaperplanesProviderConfig>({
  name: 'paperplanes',
  methods: {
    instances: {
      create: async (config, options) => {
        const signal = (options as { [createSignal]?: AbortSignal } | undefined)?.[createSignal];
        signal?.throwIfAborted();
        if (options?.image !== undefined) {
          throw new Error('Map the requested ComputeSDK image to an enrolled Paperplanes profile using templateId');
        }
        if (options?.paperplanesCreate !== undefined) {
          if (!(options.paperplanesCreate instanceof CreateHandle)) throw new TypeError('Expected a Paperplanes create handle');
          const { sandbox } = await config.client.resumeCreate(options.paperplanesCreate, { signal });
          return instance(config.client, sandbox.id);
        }
        if (options?.snapshotId !== undefined || options?.envs !== undefined ||
            options?.volumes?.length || options?.directory !== undefined) {
          throw new Error('Paperplanes create does not support snapshot restore, launch environment, directory, or volume options');
        }
        const template = options?.templateId;
        const profile = template === undefined ? config.profileId : config.profiles?.[template];
        if (!profile || typeof profile !== 'string') {
          throw new Error('Map the requested ComputeSDK template to an enrolled Paperplanes profile');
        }
        const timeout = options?.timeout;
        if (timeout !== undefined && (!Number.isSafeInteger(timeout) || timeout <= 0)) {
          throw new RangeError('ComputeSDK timeout must be a positive duration in milliseconds');
        }
        const { region, zone, hostLabels } = config;
        const { sandbox } = await config.client.createSandbox({
          profile_id: profile,
          ...(timeout !== undefined ? { timeout_seconds: Math.ceil(timeout / 1000) } : {}),
          ...(options?.metadata !== undefined ? { metadata: options.metadata } : {}),
          ...(region || zone !== undefined || hostLabels !== undefined
            ? { placement: { region: region || undefined, zone, host_labels: hostLabels } }
            : {}),
          access: { operations: config.dataOperations ?? defaultOperations },
        }, { signal });
        return instance(config.client, sandbox.id);
      },
      getById: async ({ client }, id) => {
        try {
          await client.getSandbox(id);
          return instance(client, id);
        } catch (error) {
          if (error instanceof PaperplanesError && error.code === 'not_found') return null;
          throw error;
        }
      },
      list: async ({ client }) => {
        const instances: ReturnType<typeof instance>[] = [];
        let cursor: string | undefined;
        do {
          const page = await client.listSandboxes({ limit: 100, cursor });
          instances.push(...page.items.map(({ id }) => instance(client, id)));
          cursor = page.next_cursor ?? undefined;
        } while (cursor !== undefined);
        return instances;
      },
      destroy: async ({ client, deleteClient }, id) => {
        await (deleteClient ?? client).deleteSandbox(id);
      },
      getInfo: async ({ client, id }) => {
        const { sandbox } = await client.getSandbox(id);
        const createdAt = new Date(sandbox.created_at);
        return {
          id,
          provider: 'paperplanes',
          status: sandbox.state === 'running' ? 'running' : 'stopped',
          createdAt,
          timeout: Date.parse(sandbox.expires_at) - createdAt.getTime(),
          metadata: sandbox.metadata,
        };
      },
      extendLifetime: async ({ client, id }, ms) => {
        if (!Number.isSafeInteger(ms) || ms <= 0) throw new RangeError('Lease extension must be positive');
        const { sandbox, etag } = await client.getSandbox(id);
        const expiry = Date.now() + ms;
        if (expiry > Date.parse(sandbox.expires_at)) {
          await client.patchSandbox(id, { expires_at: new Date(expiry).toISOString() }, { etag });
        }
      },
      getUrl: async () => {
        throw new Error('Paperplanes does not support port URLs or previews');
      },
      runCommand: async (sandbox, command, options?: RunCommandOptions) => {
        if (options?.background || options?.onStdout || options?.onStderr) {
          throw new Error('Paperplanes supports bounded commands with output returned on completion');
        }
        const { cwd, env, timeout } = options ?? {};
        const argv = cwd === undefined
          ? ['/bin/sh', '-c', command]
          : ['/bin/sh', '-c', 'cd -- "$1" && exec /bin/sh -c "$2"', 'paperplanes', cwd, command];
        if (env) {
          const assignments = Object.entries(env).map(([name, value]) => {
            if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(name)) throw new TypeError('Invalid guest environment variable name');
            return `${name}=${value}`;
          });
          argv.unshift('/usr/bin/env', '--', ...assignments);
        }
        const start = performance.now();
        const result = await runtime(sandbox).exec({ argv, timeout_ms: timeout });
        return { exitCode: result.exit_code, stdout: result.stdout, stderr: result.stderr, durationMs: performance.now() - start };
      },
      filesystem: {
        readFile: async (sandbox, path) => (await runtime(sandbox).downloadFile(absolute(path))).toString('utf8'),
        writeFile: async (sandbox, path, content) => runtime(sandbox).uploadFile(absolute(path), Buffer.from(content)),
        mkdir: async (sandbox, path) => { await filesystemCommand(sandbox, ['/bin/mkdir', '-p', '--', absolute(path)]); },
        remove: async (sandbox, path) => { await filesystemCommand(sandbox, ['/bin/rm', '-rf', '--', absolute(path)]); },
        exists: async (sandbox, path) => {
          const result = await runtime(sandbox).exec({ argv: ['/usr/bin/test', '-e', absolute(path)] });
          if (result.exit_code !== 0 && result.exit_code !== 1) throw new Error('Paperplanes could not check the guest file');
          return result.exit_code === 0;
        },
        readdir: async (sandbox, path) => {
          // The trailing slash requires a directory and resolves a starting symlink.
          const directory = absolute(path);
          const target = directory.endsWith('/') ? directory : directory + '/';
          // Two NULs cannot appear in a sequence of non-empty name and type pairs.
          // A clipped response therefore cannot look like a complete listing.
          const output = await filesystemCommand(sandbox, [
            '/bin/sh', '-c',
            '/usr/bin/find "$1" -mindepth 1 -maxdepth 1 -printf \'%f\\0%y\\0\' && printf \'\\000\\000\'',
            'paperplanes', target,
          ]);
          if (!output.endsWith('\0\0')) throw new Error('Paperplanes directory listing is incomplete');
          const records = output.slice(0, -2);
          if (!records) return [];
          const entries = records.split('\0');
          if (entries.pop() !== '' || entries.length % 2 !== 0) {
            throw new Error('Paperplanes directory listing is incomplete');
          }
          const files = [];
          for (let i = 0; i < entries.length; i += 2) {
            files.push({ name: entries[i], type: entries[i + 1] === 'd' ? 'directory' as const : 'file' as const });
          }
          return files;
        },
      },
    },
  },
});

export function paperplanes(config: PaperplanesProviderConfig): ReturnType<typeof definePaperplanes> {
  const provider = definePaperplanes(config);
  const create = provider.instances.create.bind(provider.instances);
  // ComputeSDK races its public signal against create and can discard the
  // recovery handle. Let the SDK own cancellation while retaining provider wrapping.
  provider.instances.create = async options => {
    if (!options?.signal) return create(options);
    const { signal, ...request } = options;
    signal.throwIfAborted();
    const forwarded = { ...request, [createSignal]: signal };
    return create(forwarded);
  };
  return provider;
}
