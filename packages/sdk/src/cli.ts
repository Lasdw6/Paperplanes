#!/usr/bin/env node
import { randomUUID } from 'node:crypto';
import { lstat, open, readFile, rename, rm, writeFile } from 'node:fs/promises';
import { dirname, join } from 'node:path';
import { stdin, stdout, stderr } from 'node:process';
import { createInterface } from 'node:readline';
import { createSecureContext } from 'node:tls';
import { Writable } from 'node:stream';
import { parseArgs } from 'node:util';
import {
  CreateHandle, CreateRecoveryError, DpopKey, PaperplanesClient, PaperplanesError,
  type ExecResult, type RuntimeBinding, type SandboxVersion,
} from './index.js';
import { accountLocator } from './create.js';
import { CliError, State, Store, type PendingCreate, type Pins } from './cli-store.js';
import { ConnectedSandbox, extendLease, guestArgv, maxFileBytes, operations, pinInstruction, pinOrigin } from './sandbox.js';
import { validSandboxId } from './runtime.js';
import { canonicalOrigin } from './transport.js';
import { version } from './version.js';

const defaultUrl = 'https://api.paperplanes.sh/v1';
const help = `ppr [--json] <command>

  login [--key-stdin] [--delete] [--base-url URL]
  logout
  whoami
  version
  pin <origin> [--ca FILE] [--replace]
  profiles [--limit N] [--cursor CURSOR]
  create --profile ID [--lease DURATION]
  create --resume | --forget
  list | ls [--limit N] [--cursor CURSOR]
  get | info <id>
  extend <id> <duration>
  rm <id...>
  exec <id> [--cwd DIR] [--env K=V]... [--timeout DURATION] -- <cmd...>
  run --profile ID [--lease DURATION] [--cwd DIR] [--env K=V]... [--timeout DURATION] [--keep] -- <cmd...>
  cp <src> <dst>  (a guest path is <id>:/absolute/path)

Durations use ms, s, m or h, for example 30s. Whole seconds are required for leases.`;
const createFlags = { profile: { type: 'string' }, lease: { type: 'string' } } as const;
const execFlags = {
  cwd: { type: 'string' }, env: { type: 'string', multiple: true }, timeout: { type: 'string' },
} as const;
const pageFlags = { limit: { type: 'string' }, cursor: { type: 'string' } } as const;

const boundary = process.argv.indexOf('--', 2);
const args = process.argv.slice(2, boundary < 0 ? undefined : boundary);
const guest = boundary < 0 ? [] : process.argv.slice(boundary + 1);
const json = args.includes('--json');
const leadingJson = args[0] === '--json' ? args.shift() : undefined;
const command = args.shift() ?? 'help';
const store = new Store();
const clients: PaperplanesClient[] = [];
const interrupt = new AbortController();
const signal = interrupt.signal;
const abort = () => interrupt.abort();
process.on('SIGINT', abort);

function parse<T extends NonNullable<Parameters<typeof parseArgs>[0]>['options']>(
  options: T, minimum = 0, maximum = minimum,
) {
  let parsed;
  try {
    parsed = parseArgs({ args, allowPositionals: true, options: { ...options, json: { type: 'boolean' } } });
  } catch {
    throw new CliError('Invalid options for ' + command + '. See ppr help.');
  }
  if (parsed.positionals.length < minimum || parsed.positionals.length > maximum ||
      (boundary >= 0 && command !== 'exec' && command !== 'run')) {
    throw new CliError('Invalid arguments for ' + command + '. See ppr help.');
  }
  return {
    values: parsed.values as {
      [K in keyof T]?: T[K] extends { multiple: true } ? string[] :
        T[K] extends { type: 'boolean' } ? boolean : string;
    },
    positionals: parsed.positionals,
  };
}

function output(value: unknown, plain?: string): void {
  stdout.write((json ? JSON.stringify(value) : plain ?? JSON.stringify(value, null, 2)) + '\n');
}

function errorOutput(error: unknown, details: Record<string, unknown> = {}): number {
  const api = error instanceof PaperplanesError;
  const code = api ? error.code : error instanceof CliError || error instanceof TypeError ? 'usage' : 'local_error';
  const message = error instanceof Error ? error.message : 'Command failed';
  const diagnostics = api ? {
    plane: error.options.plane, status: error.options.status, requestId: error.options.requestId,
    operationId: error.options.operationId, transport: error.options.transport, sandboxId: error.options.resourceId,
  } : {};
  const recovery = error instanceof CreateRecoveryError ? {
    recovery: { command: 'ppr create --resume', operationId: error.handle.operationId },
  } : {};
  stderr.write(json
    ? JSON.stringify({ error: { code, message, ...diagnostics, ...recovery, ...details } }) + '\n'
    : 'ppr: ' + message + (details.sandboxId || diagnostics.sandboxId ?
      ' (sandbox ' + (details.sandboxId ?? diagnostics.sandboxId) + ')' : '') +
      (error instanceof CreateRecoveryError ? '\nResume the same create with ppr create --resume.' : '') + '\n');
  return code === 'usage' ? 2 : 3;
}

function id(value: string): string {
  if (!validSandboxId(value)) throw new CliError('Expected a sandbox UUID');
  return value;
}

function duration(value: string, factor: number, max = Number.MAX_SAFE_INTEGER): number {
  const found = /^(\d+)(ms|s|m|h)$/.exec(value);
  if (!found) throw new CliError('Expected a duration such as 30s or 2m');
  const scale = { ms: 1, s: 1000, m: 60_000, h: 3_600_000 };
  const time = Number(found[1]) * scale[found[2] as keyof typeof scale] / factor;
  if (!Number.isSafeInteger(time) || time < 1 || time > max) throw new CliError('Duration is outside the supported range');
  return time;
}

function baseUrl(value?: string): string {
  const base = (value ?? process.env.PAPERPLANES_BASE_URL ?? store.config().baseUrl ?? defaultUrl).replace(/\/$/, '');
  if (!base.endsWith('/v1')) throw new CliError('Control API URL must end in /v1');
  return canonicalOrigin(base.slice(0, -3), 'control', process.env.PAPERPLANES_ALLOW_INSECURE_LOOPBACK === '1') + '/v1';
}

function pins(): Pins {
  const origin = process.env.PAPERPLANES_RUNTIME_ORIGIN;
  // A CLI pin with a CA owns its TLS settings. The environment can select an
  // additional origin, or supply a CA for an origin without a stored pin.
  const configured = store.config().pins;
  if (!origin) return configured;
  const canonical = pinOrigin(origin);
  return { [canonical]: {}, ...configured };
}

function apiKey(deletion = false): string {
  const config = store.config();
  const key = process.env.PAPERPLANES_API_KEY ?? config.apiKey;
  const selected = deletion ? process.env.PAPERPLANES_DELETE_KEY ?? config.deleteKey ?? key : key;
  if (!selected) throw new CliError('Run ppr login or set PAPERPLANES_API_KEY');
  const account = key && accountLocator(key);
  const selectedAccount = accountLocator(selected);
  if (deletion && account && selectedAccount && account !== selectedAccount) {
    throw new CliError('The delete key belongs to a different Paperplanes account');
  }
  return selected;
}

function state(deletion = false): State {
  return new State(baseUrl(), apiKey(deletion));
}

function client(deletion = false): PaperplanesClient {
  const client = new PaperplanesClient({
    apiKey: apiKey(deletion), baseUrl: baseUrl(), runtimeOrigins: pins(),
    allowInsecureLoopback: process.env.PAPERPLANES_ALLOW_INSECURE_LOOPBACK === '1',
  });
  clients.push(client);
  return client;
}

async function prompt(question: string, hidden = false): Promise<string> {
  stderr.write(question);
  const silent = new Writable({ write(_chunk, _encoding, done) { done(); } });
  const reader = createInterface({ input: stdin, output: hidden ? silent : stderr, terminal: true });
  return new Promise<string>((resolve, reject) => {
    reader.on('SIGINT', () => { abort(); reader.close(); });
    reader.once('close', () => reject(new CliError('Input was cancelled')));
    reader.once('line', line => { resolve(line); reader.close(); });
  }).finally(() => { if (hidden) stderr.write('\n'); });
}

async function readKey(fromStdin: boolean, deleteKey: boolean): Promise<string> {
  const variable = deleteKey ? process.env.PAPERPLANES_DELETE_KEY : process.env.PAPERPLANES_API_KEY;
  let key = variable;
  if (fromStdin) {
    let size = 0;
    const chunks: Buffer[] = [];
    for await (const chunk of stdin) {
      size += chunk.length;
      if (size > 8192) throw new CliError('API key input is too long');
      chunks.push(chunk);
    }
    key = Buffer.concat(chunks).toString('utf8').trim();
  } else if (!key && stdin.isTTY && stderr.isTTY) {
    key = await prompt('Paperplanes API key: ', true);
  }
  if (!key || !/^[!-~]+$/.test(key)) throw new CliError('Supply an API key through --key-stdin or the environment');
  return key;
}

function storePin(origin: string, ca: string | undefined, replace: boolean): void {
  store.update(config => {
    const prior = config.pins[origin];
    if (prior && prior.ca !== ca && !replace) {
      throw new CliError('This origin already has a different pin. Review it, then run ppr pin with --replace.');
    }
    if (!prior || prior.ca !== ca) config.pins[origin] = { ...prior, ca };
  });
}

async function requirePin(rawOrigin: string): Promise<void> {
  const origin = pinOrigin(rawOrigin);
  if (Object.hasOwn(pins(), origin)) return;
  if (!json && stdin.isTTY && stderr.isTTY) {
    const answer = await prompt('Runtime origin ' + origin +
      ' is unpinned. Verify it against your enrollment. Trust it with system CAs? [y/N] ');
    if (/^y(?:es)?$/i.test(answer)) {
      storePin(origin, undefined, false);
      return;
    }
  }
  throw new CliError(pinInstruction(origin));
}

async function connected(sandboxId: string): Promise<ConnectedSandbox> {
  const saved = state().binding(id(sandboxId));
  if (saved.baseUrl !== baseUrl() + '/') throw new CliError('This binding belongs to a different control API');
  await requirePin(saved.origin);
  const control = client();
  const binding: RuntimeBinding = {
    id: saved.id, grantId: saved.grantId, origin: saved.origin, key: await DpopKey.fromPkcs8(saved.pem),
  };
  return new ConnectedSandbox(saved.id, control.openRuntime(binding), control, () => client(true));
}

async function useBinding<T>(sandboxId: string, action: (sandbox: ConnectedSandbox) => Promise<T>): Promise<T> {
  try {
    return await action(await connected(sandboxId));
  } catch (error) {
    if (error instanceof PaperplanesError && error.code === 'lease_expired') {
      state().removeBinding(sandboxId, baseUrl() + '/');
    }
    throw error;
  }
}

async function create(
  values: { profile?: string; lease?: string }, resume = false, requestSignal: AbortSignal = signal,
): Promise<{ version: SandboxVersion; connection: ConnectedSandbox }> {
  if (!Object.keys(pins()).length && !resume) {
    throw new CliError('Pin your enrolled HTTPS runtime first with ppr pin <origin>');
  }
  let control = client();
  const local = state();
  let record = local.pending();
  let handle: CreateHandle;
  if (resume) {
    if (!record) throw new CliError('There is no pending create to resume');
    handle = new CreateHandle({ ...record, key: await DpopKey.fromPkcs8(record.pem) });
  } else {
    if (record) throw new CliError('A create is already pending. Run ppr create --resume.');
    const profile = values.profile ?? process.env.PAPERPLANES_PROFILE;
    if (!profile) throw new CliError('Set --profile or PAPERPLANES_PROFILE to an installed profile');
    const lease = values.lease === undefined ? undefined : duration(values.lease, 1000);
    const key = await DpopKey.generate({ extractable: true });
    handle = await control.prepareCreate({
      profile_id: profile, timeout_seconds: lease, access: { operations },
    }, { key });
    const { key: _, ...state } = handle.snapshot();
    record = { ...state, schemaVersion: 1, pem: await key.exportPkcs8() };
    local.begin(record);
  }

  const dispatch = async () => {
    try {
      return await control.resumeCreate(handle, { signal: requestSignal });
    } catch (error) {
      if (error instanceof CreateRecoveryError) {
        const { key: _, ...state } = error.handle.snapshot();
        record = { ...record!, ...state };
        handle = error.handle;
        local.remember(record);
      }
      throw error;
    }
  };

  let created;
  try {
    created = await dispatch();
  } catch (error) {
    if (!(error instanceof CreateRecoveryError) || !error.options.runtimeOrigin) throw error;
    const origin = error.options.runtimeOrigin;
    try {
      await requirePin(origin);
    } catch (confirmationError) {
      throw new CreateRecoveryError(handle, new PaperplanesError(
        error.code, (confirmationError as Error).message, error.options,
      ));
    }
    control = client();
    created = await dispatch();
  }
  const runtime = created.runtime!;
  const { id: sandboxId, origin, grantId } = runtime.getBinding();
  local.finish(record, { schemaVersion: 1, id: sandboxId, origin, grantId, baseUrl: handle.baseUrl, pem: record.pem });
  return {
    version: { sandbox: created.sandbox, etag: created.etag },
    connection: new ConnectedSandbox(sandboxId, runtime, control, () => client(true)),
  };
}

function runOptions(values: { cwd?: string; env?: string[]; timeout?: string }) {
  if (!guest.length) throw new CliError('Supply the guest command after --');
  const env = Object.fromEntries((values.env ?? []).map(pair => {
    const split = pair.indexOf('=');
    if (split < 1) throw new CliError('Guest environment entries must be K=V');
    return [pair.slice(0, split), pair.slice(split + 1)];
  }));
  const options = { cwd: values.cwd, env, timeoutMs: values.timeout ? duration(values.timeout, 1, 300_000) : undefined, signal };
  guestArgv(guest[0], guest.slice(1), options);
  return options;
}

function execOutput(result: ExecResult, sandboxId?: string): number {
  if (!Number.isInteger(result.exit_code) || result.exit_code < 0 || result.exit_code > 255 ||
      typeof result.stdout !== 'string' || typeof result.stderr !== 'string') {
    throw new PaperplanesError('unexpected_response', 'Runtime returned an invalid guest result', { plane: 'data' });
  }
  if (json) output({
    ...(sandboxId ? { sandboxId } : {}), exit_code: result.exit_code, stdout: result.stdout, stderr: result.stderr,
    ...(typeof result.guest_oom_kills === 'number' ? { guest_oom_kills: result.guest_oom_kills } : {}),
  });
  else {
    stdout.write(result.stdout);
    stderr.write(result.stderr);
  }
  return result.exit_code;
}

function remote(value: string): { id: string; path: string } | undefined {
  const split = value.indexOf(':');
  if (split < 0 || !validSandboxId(value.slice(0, split))) return;
  const path = value.slice(split + 1);
  if (!path.startsWith('/') || path.endsWith('/')) throw new CliError('Guest path must be an absolute single-file path');
  return { id: value.slice(0, split), path };
}

async function copy(src: string, dst: string): Promise<void> {
  const source = remote(src);
  const target = remote(dst);
  if (Boolean(source) === Boolean(target)) throw new CliError('Exactly one path must use <id>:/absolute/path');
  let size: number;
  if (target) {
    if (!(await lstat(src)).isFile()) throw new CliError('Local source must be a regular file');
    const file = await open(src, 'r');
    let data: Buffer;
    try {
      const info = await file.stat();
      if (!info.isFile()) throw new CliError('Local source must be a regular file');
      if (info.size > maxFileBytes) throw new CliError('File exceeds the 1 MiB transfer limit');
      const buffer = Buffer.alloc(maxFileBytes + 1);
      let size = 0;
      while (size < buffer.byteLength) {
        const { bytesRead } = await file.read(buffer, size, buffer.byteLength - size);
        if (bytesRead === 0) break;
        size += bytesRead;
      }
      if (size > maxFileBytes) throw new CliError('File exceeds the 1 MiB transfer limit');
      data = buffer.subarray(0, size);
    } finally {
      await file.close();
    }
    await useBinding(target.id, sandbox => sandbox.writeFile(target.path, data, { signal }));
    size = data.byteLength;
  } else {
    const info = await lstat(dst).catch((error: NodeJS.ErrnoException) => {
      if (error.code !== 'ENOENT') throw error;
    });
    if (info && !info.isFile()) throw new CliError('Local destination must be a regular file');
    const data = await useBinding(source!.id, sandbox => sandbox.readFile(source!.path, { signal }));
    if (data.byteLength > maxFileBytes) throw new CliError('File exceeds the 1 MiB transfer limit');
    const temporary = join(dirname(dst), '.ppr-' + randomUUID());
    try {
      await writeFile(temporary, data, { mode: 0o600, flag: 'wx' });
      await rename(temporary, dst);
    } finally {
      await rm(temporary, { force: true });
    }
    size = data.byteLength;
  }
  output({ bytes: size }, 'Copied ' + size + ' bytes');
}

async function run(values: { profile?: string; lease?: string; cwd?: string; env?: string[]; timeout?: string; keep?: boolean }) {
  const options = runOptions(values);
  let sandboxId: string;
  let connection: ConnectedSandbox | undefined;
  let failure: unknown;
  let recovery: CreateHandle | undefined;
  try {
    ({ version: { sandbox: { id: sandboxId } }, connection } = await create(values));
  } catch (error) {
    if (values.keep || !(error instanceof CreateRecoveryError)) throw error;
    if (error.options.resourceId) {
      sandboxId = error.options.resourceId;
      recovery = error.handle;
      failure = error;
    } else {
      if (!signal.aborted) throw error;
      // Reconcile the same logical create using a fresh signal before deleting.
      ({ version: { sandbox: { id: sandboxId } }, connection } = await create({}, true, AbortSignal.timeout(30_000)));
    }
  }

  let result: ExecResult | undefined;
  let cleanupError: unknown;
  try {
    if (failure) throw failure;
    signal.throwIfAborted();
    result = await connection!.run(guest[0], guest.slice(1), options);
  } catch (error) {
    failure = error;
  } finally {
    if (values.keep) {
      if (!json) stderr.write('ppr: kept sandbox ' + sandboxId + '\n');
    } else {
      try {
        await client(true).deleteSandbox(sandboxId, { signal: AbortSignal.timeout(30_000) });
        state(true).removeBinding(sandboxId, baseUrl() + '/');
        if (recovery) {
          state().forget(recovery.idempotencyKey);
          if (failure instanceof CreateRecoveryError) {
            failure = new PaperplanesError(failure.code, failure.message, failure.options);
          }
        }
      } catch (error) {
        cleanupError = error;
      }
    }
  }
  if (cleanupError) errorOutput(cleanupError, { sandboxId, cleanupFailed: true });
  if (failure) return errorOutput(failure, { sandboxId });
  return execOutput(result!, sandboxId) || (cleanupError ? 3 : 0);
}

async function main(): Promise<number> {
  if (leadingJson && command === '--json') throw new CliError('Duplicate --json');
  switch (command) {
    case '--help':
    case 'help':
      parse({});
      output({ usage: help }, help);
      break;
    case 'version':
    case '--version':
      parse({});
      output({ version }, version);
      break;
    case 'login': {
      const { values } = parse({
        'key-stdin': { type: 'boolean' }, delete: { type: 'boolean' }, 'base-url': { type: 'string' },
      });
      const endpoint = baseUrl(values['base-url']);
      const key = await readKey(Boolean(values['key-stdin']), Boolean(values.delete));
      store.update(config => {
        if (values['base-url'] && endpoint !== baseUrl(config.baseUrl ?? defaultUrl)) {
          delete config.apiKey;
          delete config.deleteKey;
        }
        config.baseUrl = endpoint;
        if (values.delete) config.deleteKey = key;
        else {
          if (config.deleteKey && accountLocator(config.deleteKey) !== accountLocator(key)) delete config.deleteKey;
          config.apiKey = key;
        }
      });
      output({ configured: true, baseUrl: endpoint }, 'Credentials saved for ' + endpoint);
      break;
    }
    case 'logout':
      parse({});
      store.update(config => { delete config.apiKey; delete config.deleteKey; });
      output({ configured: Boolean(process.env.PAPERPLANES_API_KEY) }, 'Saved API keys removed');
      break;
    case 'whoami': {
      parse({});
      const config = store.config();
      const keySource = process.env.PAPERPLANES_API_KEY !== undefined ? 'environment' : config.apiKey ? 'config' : null;
      const deleteKeySource = process.env.PAPERPLANES_DELETE_KEY !== undefined ? 'environment' : config.deleteKey ? 'config' : null;
      output({ baseUrl: baseUrl(), keySource, deleteKeySource, runtimeOrigins: Object.keys(pins()) });
      break;
    }
    case 'pin': {
      const { values, positionals } = parse({ ca: { type: 'string' }, replace: { type: 'boolean' } }, 1);
      const origin = pinOrigin(positionals[0]);
      const ca = values.ca ? await readFile(values.ca, 'utf8') : undefined;
      if (ca !== undefined) {
        if (!ca.includes('-----BEGIN CERTIFICATE-----')) throw new CliError('CA file must contain PEM certificates');
        createSecureContext({ ca });
      }
      storePin(origin, ca, Boolean(values.replace));
      output({ origin, customCa: ca !== undefined }, 'Pinned ' + origin);
      break;
    }
    case 'profiles':
    case 'list':
    case 'ls': {
      const { values } = parse(pageFlags);
      const limit = values.limit === undefined ? undefined : Number(values.limit);
      if (limit !== undefined && (!/^\d+$/.test(values.limit!) || limit < 1 || limit > 100)) {
        throw new CliError('Limit must be between 1 and 100');
      }
      const control = client();
      const query = { limit, cursor: values.cursor };
      output(await (command === 'profiles' ? control.listProfiles(query, { signal }) : control.listSandboxes(query, { signal })));
      break;
    }
    case 'get':
    case 'info': {
      const { positionals } = parse({}, 1);
      const result = await client().getSandbox(id(positionals[0]), { signal });
      if (result.sandbox.state === 'expired') state().removeBinding(positionals[0], baseUrl() + '/');
      output(result);
      break;
    }
    case 'extend': {
      const { positionals } = parse({}, 2);
      output(await extendLease(client(), id(positionals[0]), duration(positionals[1], 1000), { signal }));
      break;
    }
    case 'create': {
      const { values } = parse({ ...createFlags, resume: { type: 'boolean' }, forget: { type: 'boolean' } });
      if ((values.resume || values.forget) && (values.profile || values.lease || (values.resume && values.forget))) {
        throw new CliError('Use --resume or --forget by itself');
      }
      if (values.forget) {
        const local = state();
        const pending = local.pending();
        if (pending) local.forget(pending.idempotencyKey);
        output({ forgotten: Boolean(pending) }, 'Pending create cleared');
      } else {
        output((await create(values, values.resume)).version);
      }
      break;
    }
    case 'rm': {
      const { positionals } = parse({}, 1, Infinity);
      const ids = [...new Set(positionals.map(id))];
      const control = client(true);
      let failed = false;
      const deleted: string[] = [];
      for (const sandboxId of ids) {
        try {
          await control.deleteSandbox(sandboxId, { signal });
          deleted.push(sandboxId);
          state(true).removeBinding(sandboxId, baseUrl() + '/');
        } catch (error) {
          errorOutput(error, { sandboxId });
          failed = true;
        }
      }
      output({ deleted }, deleted.join('\n'));
      return failed ? 3 : 0;
    }
    case 'exec': {
      const { values, positionals } = parse(execFlags, 1);
      const options = runOptions(values);
      return execOutput(await useBinding(positionals[0], sandbox => sandbox.run(guest[0], guest.slice(1), options)));
    }
    case 'run': {
      const { values } = parse({ ...createFlags, ...execFlags, keep: { type: 'boolean' } });
      return run(values);
    }
    case 'cp': {
      const { positionals } = parse({}, 2);
      try {
        await copy(positionals[0], positionals[1]);
      } catch (error) {
        if (error instanceof PaperplanesError && error.options.plane === 'data' && error.code === 'invalid_request') {
          throw new PaperplanesError(error.code,
            'Runtime refused the file transfer. Use an absolute regular-file path and a file no larger than 1 MiB.',
            error.options);
        }
        throw error;
      }
      break;
    }
    default:
      throw new CliError('Unknown command. See ppr help.');
  }
  return 0;
}

try {
  const status = await main();
  process.exitCode = signal.aborted ? 130 : status;
} catch (error) {
  const status = errorOutput(error);
  process.exitCode = signal.aborted ? 130 : status;
} finally {
  await Promise.all(clients.map(control => control.close()));
  process.off('SIGINT', abort);
}
