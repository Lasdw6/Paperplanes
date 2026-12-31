import { readFileSync } from 'node:fs';
import { CreateRecoveryError, DpopKey, PaperplanesClient, PaperplanesError } from './index.js';
import type {
  DataOperation, ExecResult, PaperplanesClientOptions, PatchResult, RequestOptions, RuntimeBinding, RuntimeSandbox,
  SleepResult, WakeResult,
} from './index.js';
import type { Sandbox as SandboxResource } from './types.js';
import { canonicalOrigin } from './transport.js';

export type SandboxInfo = SandboxResource;
export const operations = ['exec', 'files:read', 'files:write'] as const;
export const maxFileBytes = 1024 * 1024;

export interface SandboxOptions extends Omit<PaperplanesClientOptions, 'apiKey'> {
  apiKey?: string;
  deleteKey?: string;
}

export interface SandboxCreateOptions extends SandboxOptions, RequestOptions {
  profileId?: string;
  timeoutSeconds?: number;
  waitForCapacity?: true | number;
  name?: string;
  ifExists?: 'return';
  key?: DpopKey;
  operations?: readonly DataOperation[];
}

export type SandboxConnectOptions = SandboxOptions & RequestOptions & {
  operations?: readonly DataOperation[];
} & ({ binding: RuntimeBinding; key?: never } | { binding?: never; key: DpopKey });

export interface SandboxRunOptions extends RequestOptions {
  cwd?: string;
  env?: Readonly<Record<string, string>>;
  timeoutMs?: number;
}

export function guestArgv(cmd: string, args: readonly string[], { cwd, env }: SandboxRunOptions): string[] {
  if (!cmd) throw new TypeError('A guest command is required');
  const assignments = Object.entries(env ?? {}).map(([name, value]) => {
    if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(name)) throw new TypeError('Invalid guest environment variable name');
    return name + '=' + value;
  });
  if (cwd === undefined && !assignments.length) return [cmd, ...args];

  // POSIX cd treats hyphens and CDPATH specially. Prefix every relative path
  // so it is interpreted literally. All caller values travel as arguments.
  if (cwd === '') throw new TypeError('The guest working directory must not be empty');
  const dir = cwd === undefined || cwd.startsWith('/') ? cwd : './' + cwd;
  const exec = ['/bin/sh', '-c', 'case "$1" in -*) "$@";; *) exec "$@";; esac', 'ppr', cmd, ...args];
  return [
    '/bin/sh', '-c', 'if [ -n "$1" ]; then cd "$1" || exit; fi; shift; exec "$@"', 'ppr', dir ?? '',
    ...(assignments.length ? ['env', ...assignments, ...exec] : exec),
  ];
}

export async function extendLease(
  client: PaperplanesClient, id: string, seconds: number, options?: RequestOptions,
): Promise<PatchResult> {
  if (!Number.isSafeInteger(seconds) || seconds < 1) throw new TypeError('Extension must be positive whole seconds');
  const { sandbox, etag } = await client.getSandbox(id, options);
  const expires = new Date(Date.parse(sandbox.expires_at) + seconds * 1000);
  if (!Number.isFinite(expires.valueOf())) throw new TypeError('Cannot calculate the extended lease expiry');
  return client.patchSandbox(id, { expires_at: expires.toISOString() }, { ...options, etag });
}

export class ConnectedSandbox {
  constructor(
    readonly id: string,
    private readonly runtime: RuntimeSandbox,
    private readonly control: PaperplanesClient,
    private readonly deletion?: () => PaperplanesClient,
  ) {}

  run(cmd: string, args: readonly string[] = [], options: SandboxRunOptions = {}): Promise<ExecResult> {
    const { timeoutMs, signal } = options;
    if (timeoutMs !== undefined && (!Number.isSafeInteger(timeoutMs) || timeoutMs < 1 || timeoutMs > 300_000)) {
      throw new TypeError('Guest timeout must be between 1 and 300000 milliseconds');
    }
    return this.runtime.exec({ argv: guestArgv(cmd, args, options), timeout_ms: timeoutMs }, { signal });
  }

  readFile(path: string, options?: RequestOptions): Promise<Buffer> {
    return this.runtime.downloadFile(path, options);
  }

  writeFile(path: string, data: Uint8Array, options?: RequestOptions): Promise<void> {
    if (data.byteLength > maxFileBytes) throw new TypeError('File exceeds the 1 MiB transfer limit');
    return this.runtime.uploadFile(path, data, options);
  }

  /** Save the sandbox's memory and stop using CPU and memory. Safe to repeat. */
  sleep(options?: RequestOptions): Promise<SleepResult> {
    return this.runtime.sleep(options);
  }

  /** Wake the sandbox and wait until it is ready. Safe to repeat. Any other request wakes it too. */
  wake(options?: RequestOptions): Promise<WakeResult> {
    return this.runtime.wake(options);
  }

  extend(seconds: number, options?: RequestOptions): Promise<PatchResult> {
    return extendLease(this.control, this.id, seconds, options);
  }

  async kill(options?: RequestOptions): Promise<void> {
    const client = this.deletion?.();
    try {
      await (client ?? this.control).deleteSandbox(this.id, options);
    } finally {
      await client?.close();
    }
  }

  close(): Promise<void> {
    return this.control.close();
  }

  getBinding(): RuntimeBinding {
    return this.runtime.getBinding();
  }
}

function credentials(options: SandboxOptions) {
  const { apiKey, deleteKey, runtimeOrigins, ...rest } = options;
  const origin = process.env.PAPERPLANES_RUNTIME_ORIGIN;
  const caFile = process.env.PAPERPLANES_RUNTIME_CA_FILE;
  const clientOptions: PaperplanesClientOptions = {
    ...rest,
    baseUrl: options.baseUrl ?? process.env.PAPERPLANES_BASE_URL,
    apiKey: apiKey ?? process.env.PAPERPLANES_API_KEY ?? '',
    runtimeOrigins: runtimeOrigins ?? (origin ? { [origin]: { ca: caFile ? readFileSync(caFile) : undefined } } : {}),
  };
  const deletionKey = deleteKey ?? process.env.PAPERPLANES_DELETE_KEY;
  return {
    client: new PaperplanesClient(clientOptions),
    deletion: deletionKey ? () => new PaperplanesClient({ ...clientOptions, apiKey: deletionKey }) : undefined,
    pins: Object.keys(clientOptions.runtimeOrigins ?? {}).map(value => canonicalOrigin(value, 'data')),
  };
}

export function pinOrigin(rawOrigin: string): string {
  const origin = canonicalOrigin(rawOrigin, 'data');
  if (!/^https:\/\/(?:[a-z0-9.-]+|\[[0-9a-f:.]+\])(?::[0-9]+)?$/.test(origin)) {
    throw new TypeError('Expected an HTTPS DNS or IP origin');
  }
  return origin;
}

export function pinInstruction(rawOrigin: string): string {
  const origin = pinOrigin(rawOrigin);
  return 'Runtime origin ' + JSON.stringify(origin) + ' needs a customer-verified pin. Run ppr pin ' +
    JSON.stringify(origin) + ' or pass the origin in runtimeOrigins.';
}

function pinError(error: unknown): unknown {
  if (!(error instanceof PaperplanesError) || !error.options.runtimeOrigin) return error;
  const failure = new PaperplanesError(error.code, pinInstruction(error.options.runtimeOrigin), error.options);
  return error instanceof CreateRecoveryError ? new CreateRecoveryError(error.handle, failure) : failure;
}

export const sandbox = {
  async create(options: SandboxCreateOptions = {}): Promise<ConnectedSandbox> {
    const { profileId = process.env.PAPERPLANES_PROFILE, timeoutSeconds, waitForCapacity, name, ifExists,
      operations: allowed = operations, key, signal } = options;
    if (!profileId) throw new TypeError('Set profileId or PAPERPLANES_PROFILE to an installed profile');
    const { client, deletion, pins } = credentials(options);
    try {
      if (!pins.length) throw new TypeError('Set PAPERPLANES_RUNTIME_ORIGIN or runtimeOrigins to your enrolled HTTPS origin');
      const result = await client.createSandbox({
        profile_id: profileId, timeout_seconds: timeoutSeconds, name, ifExists, access: { operations: allowed },
      }, { key, signal, waitForCapacity });
      if (!result.runtime) throw new PaperplanesError('policy_denied', 'Use the original sandbox key to connect to this sandbox',
        { plane: 'control', resourceId: result.sandbox.id });
      return new ConnectedSandbox(result.sandbox.id, result.runtime, client, deletion);
    } catch (error) {
      await client.close();
      throw pinError(error);
    }
  },

  async connect(id: string, options: SandboxConnectOptions): Promise<ConnectedSandbox> {
    if (!options?.binding && !options?.key) {
      throw new TypeError('Connect requires the original sandbox binding or DPoP key');
    }
    const { client, deletion, pins } = credentials(options);
    const { binding, key, operations: allowed = operations, signal } = options;
    try {
      if (binding && binding.id !== id) throw new TypeError('The supplied binding belongs to a different sandbox');
      // With an explicit pin, key-only reconnect uses the exchange endpoint and
      // does not require the account key to also have sandboxes:read.
      const origin = binding?.origin ?? (pins.length ? undefined : (await client.getSandbox(id, { signal })).sandbox.data_origin);
      if (origin && !pins.includes(canonicalOrigin(origin, 'data'))) {
        throw new PaperplanesError('unexpected_response', pinInstruction(origin), { plane: 'control' });
      }
      const runtime = binding ? client.openRuntime(binding) : await client.exchangeAccess(id, key!, allowed, { signal });
      return new ConnectedSandbox(id, runtime, client, deletion);
    } catch (error) {
      await client.close();
      throw pinError(error);
    }
  },
};
