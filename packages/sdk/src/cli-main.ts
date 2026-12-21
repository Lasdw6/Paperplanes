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
import { CliError, State, Store, isActive, pendingId, type CleanupRecord, type PendingCreate, type Pins } from './cli-store.js';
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
  create --pending | --resume [id] | --forget [id]
  list | ls [--limit N] [--cursor CURSOR]
  get | info <id>
  extend <id> <duration>
  rm <id...>
  cleanup [--apply | --forget] [id]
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
  const code = api ? error.code === 'create_checkpoint_failed' ? 'local_error' : error.code : error instanceof CliError || error instanceof TypeError ? 'usage' : 'local_error';
  const message = error instanceof Error ? error.message : 'Command failed';
  const diagnostics = api ? {
    plane: error.options.plane, status: error.options.status, requestId: error.options.requestId,
    operationId: error.options.operationId, transport: error.options.transport, sandboxId: error.options.resourceId,
  } : {};
  const recovery = error instanceof CreateRecoveryError ? {
    recovery: { command: command === 'cleanup' || (command === 'run' && !args.includes('--keep'))
      ? 'ppr cleanup --apply' : 'ppr create --resume', id: pendingId(error.handle),
      operationId: error.handle.operationId },
  } : {};
  stderr.write(json
    ? JSON.stringify({ error: { code, message, ...diagnostics, ...recovery, ...details } }) + '\n'
    : 'ppr: ' + message + (details.sandboxId || diagnostics.sandboxId ?
      ' (sandbox ' + (details.sandboxId ?? diagnostics.sandboxId) + ')' : '') +
      (recovery.recovery ? '\nRecover with ' + recovery.recovery.command + ' ' + recovery.recovery.id + '.' : '') +
      (details.cleanupCommand ? '\nRetry with ' + details.cleanupCommand + '.' : '') + '\n');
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

function canonicalBaseUrl(value: string, allowLoopback = process.env.PAPERPLANES_ALLOW_INSECURE_LOOPBACK === '1'): string {
  const base = value.replace(/\/$/, '');
  if (!base.endsWith('/v1')) throw new CliError('Control API URL must end in /v1');
  return canonicalOrigin(base.slice(0, -3), 'control', allowLoopback) + '/v1';
}

function effectiveBaseUrl(saved?: string, explicit?: string): string {
  return canonicalBaseUrl(explicit ?? process.env.PAPERPLANES_BASE_URL ?? saved ?? defaultUrl);
}

function pins(): Pins {
  const origin = process.env.PAPERPLANES_RUNTIME_ORIGIN;
  // A saved pin keeps its TLS settings when the environment selects that origin.
  const configured = store.config().pins;
  return origin ? { [pinOrigin(origin)]: {}, ...configured } : configured;
}

function sameAccount(first: string, second: string): boolean {
  return (accountLocator(first) ?? first) === (accountLocator(second) ?? second);
}

function credentials() {
  const config = store.config();
  const endpoint = effectiveBaseUrl(config.baseUrl);
  const savedEndpoint = canonicalBaseUrl(config.baseUrl ?? defaultUrl, true);
  const matches = savedEndpoint === endpoint;
  const envKey = process.env.PAPERPLANES_API_KEY;
  const envDeleteKey = process.env.PAPERPLANES_DELETE_KEY;
  const savedKey = matches ? config.apiKey : undefined;
  const workKey = envKey ?? savedKey;
  const savedDeleteKey = matches && config.deleteKey && (!workKey || sameAccount(workKey, config.deleteKey))
    ? config.deleteKey : undefined;
  return { endpoint, workKey, envKey, envDeleteKey, savedDeleteKey };
}

function session(deletion = false, selected = credentials()) {
  const { endpoint, workKey, envDeleteKey, savedDeleteKey } = selected;
  const key = deletion ? envDeleteKey ?? savedDeleteKey ?? workKey : workKey;
  if (!key) throw new CliError('Run ppr login or supply credentials explicitly for this control endpoint');
  if (deletion && workKey && !sameAccount(workKey, key)) {
    throw new CliError('The delete key belongs to a different Paperplanes account');
  }
  return { endpoint, key };
}

function state(deletion = false): State {
  const { endpoint, key } = session(deletion);
  return new State(endpoint, key);
}

function openClient({ endpoint, key }: ReturnType<typeof session>): PaperplanesClient {
  const client = new PaperplanesClient({
    apiKey: key, baseUrl: endpoint, runtimeOrigins: pins(),
    allowInsecureLoopback: process.env.PAPERPLANES_ALLOW_INSECURE_LOOPBACK === '1',
  });
  clients.push(client);
  return client;
}

function client(): PaperplanesClient {
  return openClient(session());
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
  const auth = session();
  const saved = new State(auth.endpoint, auth.key).binding(id(sandboxId));
  if (saved.baseUrl !== auth.endpoint + '/') throw new CliError('This binding belongs to a different control API');
  await requirePin(saved.origin);
  const control = openClient(auth);
  const binding: RuntimeBinding = {
    id: saved.id, grantId: saved.grantId, origin: saved.origin, key: await DpopKey.fromPkcs8(saved.pem),
  };
  return new ConnectedSandbox(saved.id, control.openRuntime(binding), control);
}

async function create(
  values: { profile?: string; lease?: string },
  { resumeId, requestSignal = signal, auth = session(), cleanup = false, execOnly = false,
    recoverCleanup = false }: { resumeId?: string; requestSignal?: AbortSignal; auth?: ReturnType<typeof session>;
    cleanup?: boolean; execOnly?: boolean; recoverCleanup?: boolean } = {},
): Promise<{ version: SandboxVersion; connection: ConnectedSandbox; createId: string }> {
  if (!Object.keys(pins()).length && !resumeId) {
    throw new CliError('Pin your enrolled HTTPS runtime first with ppr pin <origin>');
  }
  let control = openClient(auth);
  const local = new State(auth.endpoint, auth.key);
  let record: PendingCreate;
  let handle: CreateHandle;
  if (resumeId) {
    record = local.claim(resumeId);
    if (record.cleanupPid && !recoverCleanup) {
      throw new CliError('The pending create belongs to run. Use ppr cleanup --apply ' + resumeId + ' to recover it.');
    }
    handle = new CreateHandle({ ...record, key: await DpopKey.fromPkcs8(record.pem) });
  } else {
    const profile = values.profile ?? process.env.PAPERPLANES_PROFILE;
    if (!profile) throw new CliError('Set --profile or PAPERPLANES_PROFILE to an installed profile');
    const lease = values.lease === undefined ? undefined : duration(values.lease, 1000);
    const key = await DpopKey.generate({ extractable: true });
    handle = await control.prepareCreate({
      profile_id: profile, timeout_seconds: lease, access: { operations: execOnly ? ['exec'] : operations },
    }, { key });
    const { key: _, ...state } = handle.snapshot();
    record = { ...state, schemaVersion: 1, pem: await key.exportPkcs8(), ownerPid: process.pid, ownerSince: Date.now(),
      ...(cleanup ? { cleanupPid: process.pid } : {}) };
    local.begin(record);
  }

  const createId = pendingId(record);
  const remember = (next: CreateHandle) => {
    const { key: _, ...snapshot } = next.snapshot();
    record = { ...record, ...snapshot };
    handle = next;
    local.remember(record);
  };

  const dispatch = async () => {
    try {
      return await control.resumeCreate(handle, { signal: requestSignal, onProgress: remember });
    } catch (error) {
      if (error instanceof CreateRecoveryError) {
        if (createHadNoEffect(error, resumeId !== undefined)) {
          local.forget(createId);
          throw new PaperplanesError(error.code, error.message, error.options);
        }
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
    control = openClient(auth);
    created = await dispatch();
  }
  const runtime = created.runtime!;
  const { id: sandboxId, origin, grantId } = runtime.getBinding();
  try {
    local.finish(record, { schemaVersion: 1, id: sandboxId, origin, grantId, baseUrl: handle.baseUrl, pem: record.pem });
  } catch {
    throw new CreateRecoveryError(handle, new PaperplanesError(
      'create_checkpoint_failed', 'Could not save the runtime binding', { plane: 'control', resourceId: sandboxId },
    ));
  }
  return {
    version: { sandbox: created.sandbox, etag: created.etag },
    createId,
    connection: new ConnectedSandbox(sandboxId, runtime, control),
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
    await (await connected(target.id)).writeFile(target.path, data, { signal });
    size = data.byteLength;
  } else {
    const info = await lstat(dst).catch((error: NodeJS.ErrnoException) => {
      if (error.code !== 'ENOENT') throw error;
    });
    if (info && !info.isFile()) throw new CliError('Local destination must be a regular file');
    const data = await (await connected(source!.id)).readFile(source!.path, { signal });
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

function createHadNoEffect(error: CreateRecoveryError, resumed: boolean): boolean {
  if (error.resourceId) return false;
  if (error.code === 'create_no_effect') return true;
  // Invalid input is rejected before reservation on a fresh create. Authorization and
  // policy failures can also occur after reservation when reissuing access.
  return !resumed && !error.handle.operationId && error.options.status === 400 &&
    error.code === 'invalid_request';
}

function pendingInfo(record: PendingCreate) {
  return {
    id: pendingId(record), profile: record.request.profile_id, sandboxId: record.resourceId,
    operationId: record.operationId, cleanup: Boolean(record.cleanupPid),
    active: isActive(record.ownerPid ?? record.cleanupPid, record.ownerSince),
  };
}

function select<T>(items: readonly T[], selected: string | undefined, idOf: (item: T) => string, hint: string): T | undefined {
  if (selected) {
    const item = items.find(candidate => idOf(candidate) === selected);
    if (!item) throw new CliError('No recovery record with that ID. See ' + hint + '.');
    return item;
  }
  if (items.length > 1) throw new CliError('Supply a recovery ID from ' + hint + '.');
  return items[0];
}

function forgotten(value: boolean): void {
  const warning = value ? 'Recovery record forgotten. A sandbox may still exist until its lease expires.' : undefined;
  output({ forgotten: value, warning }, warning ?? 'No recovery record to forget');
}

async function deleteConfirmed(
  control: PaperplanesClient, local: State, endpoint: string, sandboxId: string, signal: AbortSignal, createId?: string,
): Promise<void> {
  // A 404 can hide an out-of-scope resource. Only a successful delete proves
  // that the server has confirmed removal with these credentials.
  await control.deleteSandbox(sandboxId, { signal });
  local.confirmDeleted(sandboxId, endpoint + '/', createId);
}

async function cleanupRuns({ apply, forget }: { apply?: boolean; forget?: boolean }, id?: string): Promise<number> {
  const selected = credentials();
  const auth = session(false, selected);
  const local = new State(auth.endpoint, auth.key);
  const pending = local.pendingRecords().filter(record => record.cleanupPid);
  const recordedIds = new Set(pending.map(record => record.resourceId));
  const targets: { id: string; pending?: PendingCreate; ready?: CleanupRecord }[] = [
    ...pending.map(record => ({ id: pendingId(record), pending: record })),
    ...local.cleanupRecords().filter(record => !recordedIds.has(record.sandboxId))
      .map(ready => ({ id: ready.recordId ?? ready.sandboxId, ready })),
  ];
  if (!apply && !forget) {
    const items = id ? [select(targets, id, target => target.id, 'ppr cleanup')!] : targets;
    output({ items: items.map(target => target.pending
      ? pendingInfo(target.pending)
      : { id: target.id, sandboxId: target.ready!.sandboxId, active: isActive(target.ready!.ownerPid, target.ready!.ownerSince) }) });
    return 0;
  }

  const target = select(targets, id, item => item.id, 'ppr cleanup');
  if (!target) {
    if (forget) forgotten(false);
    else output({ deleted: [] });
    return 0;
  }
  if (forget) {
    if (target.pending) forgotten(local.forget(target.id, true));
    else {
      local.forgetCleanup(target.ready!);
      forgotten(true);
    }
    return 0;
  }

  const control = openClient(session(true, selected));
  let sandboxId: string | undefined;
  try {
    if (target.pending) {
      const pendingRun = local.claim(target.id);
      sandboxId = pendingRun.resourceId;
      if (!sandboxId && !pendingRun.operationId) {
        throw new CliError('No operation ID was received. Cleanup cannot confirm a sandbox. Use ppr cleanup --forget ' + target.id +
          ' to discard this record. A sandbox may still exist until its lease expires.');
      }
      if (!sandboxId && pendingRun.operationId) {
        const op = await openClient(auth).getOperation(pendingRun.operationId, { signal });
        if (op.state === 'succeeded') {
          sandboxId = op.resource_id;
          local.remember({ ...pendingRun, resourceId: sandboxId });
        } else if (op.state === 'failed' && !pendingRun.capacityReleased) {
          // The hosted create dispatcher only marks an operation failed after
          // the runtime rejected it or acknowledged release of its reservation.
          local.forget(target.id);
        } else {
          throw new CliError('The run has no confirmed sandbox. Inspect it with ppr cleanup or forget it explicitly.');
        }
      }
    } else {
      const ready = target.ready!;
      if (isActive(ready.ownerPid, ready.ownerSince)) throw new CliError('That run is still active');
      sandboxId = ready.sandboxId;
    }
    if (sandboxId) await deleteConfirmed(control, local, auth.endpoint, sandboxId, signal, target.ready ? target.ready.recordId : target.id);
  } catch (error) {
    return errorOutput(error, { sandboxId });
  }
  output({ deleted: sandboxId ? [sandboxId] : [] });
  return 0;
}

function ambiguousCreate(error: CreateRecoveryError): boolean {
  if (error.resourceId || error.handle.snapshot().capacityReleased) return false;
  if (error.code === 'transport_error') return true;
  return (error.options.status ?? 0) >= 500 &&
    ['deadline_exceeded', 'internal_error', 'service_unavailable', 'unexpected_response'].includes(error.code);
}

async function run(values: { profile?: string; lease?: string; cwd?: string; env?: string[]; timeout?: string; keep?: boolean }) {
  const options = runOptions(values);
  const selected = credentials();
  const auth = session(false, selected);
  const local = new State(auth.endpoint, auth.key);
  const deletion = values.keep ? undefined : openClient(session(true, selected));
  let sandboxId: string | undefined;
  let createId: string | undefined;
  let result: ExecResult | undefined;
  let failure: unknown;
  try {
    const created = await create(values, { auth, cleanup: !values.keep, execOnly: true });
    sandboxId = created.version.sandbox.id;
    createId = created.createId;
    signal.throwIfAborted();
    result = await created.connection.run(guest[0], guest.slice(1), options);
  } catch (error) {
    failure = error;
    if (error instanceof CreateRecoveryError) {
      sandboxId = error.resourceId;
      createId = pendingId(error.handle);
      if (deletion && ambiguousCreate(error)) {
        try {
          sandboxId = (await create({}, { resumeId: createId, auth, recoverCleanup: true,
            requestSignal: AbortSignal.timeout(30_000) })).version.sandbox.id;
        } catch (reconcileError) {
          failure = reconcileError;
          if (reconcileError instanceof CreateRecoveryError) sandboxId = reconcileError.resourceId;
        }
      }
    }
  }

  let cleanupError: unknown;
  if (deletion && sandboxId) {
    try {
      await deleteConfirmed(deletion, local, auth.endpoint, sandboxId, AbortSignal.timeout(30_000), createId);
      if (failure instanceof CreateRecoveryError) failure = new PaperplanesError(failure.code, failure.message, failure.options);
    } catch (error) {
      cleanupError = error;
      errorOutput(error, { sandboxId, cleanupFailed: true, cleanupCommand: 'ppr cleanup --apply ' + (createId ?? sandboxId) });
    }
  } else if (values.keep && sandboxId && !json) {
    stderr.write('ppr: kept sandbox ' + sandboxId + '\n');
  }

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
      const key = await readKey(Boolean(values['key-stdin']), Boolean(values.delete));
      let endpoint: string | undefined;
      store.update(config => {
        endpoint = effectiveBaseUrl(config.baseUrl, values['base-url']);
        if (endpoint !== canonicalBaseUrl(config.baseUrl ?? defaultUrl, true)) {
          delete config.apiKey;
          delete config.deleteKey;
        }
        config.baseUrl = endpoint;
        if (values.delete) {
          if (config.apiKey && !sameAccount(config.apiKey, key)) {
            throw new CliError('The delete key belongs to a different Paperplanes account');
          }
          config.deleteKey = key;
        } else {
          if (config.deleteKey && !sameAccount(config.deleteKey, key)) delete config.deleteKey;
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
      const { endpoint, workKey, envKey, envDeleteKey, savedDeleteKey } = credentials();
      const keySource = envKey !== undefined ? 'environment' : workKey ? 'config' : null;
      const deleteKeySource = envDeleteKey !== undefined ? 'environment' : savedDeleteKey ? 'config' : null;
      output({ baseUrl: endpoint, keySource, deleteKeySource, runtimeOrigins: Object.keys(pins()) });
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
      output(result);
      break;
    }
    case 'extend': {
      const { positionals } = parse({}, 2);
      output(await extendLease(client(), id(positionals[0]), duration(positionals[1], 1000), { signal }));
      break;
    }
    case 'create': {
      const { values, positionals } = parse({
        ...createFlags, pending: { type: 'boolean' }, resume: { type: 'boolean' }, forget: { type: 'boolean' },
      }, 0, 1);
      const modes = [values.pending, values.resume, values.forget].filter(Boolean).length;
      if (modes > 1 || (modes && (values.profile || values.lease)) ||
          (positionals.length && !values.resume && !values.forget)) {
        throw new CliError('Use ppr create --pending, --resume [id], or --forget [id] without create options');
      }
      if (modes) {
        const local = state();
        const records = local.pendingRecords();
        if (values.pending) output({ items: records.map(pendingInfo) });
        else {
          const selected = select(records, positionals[0], pendingId, 'ppr create --pending');
          if (values.forget) forgotten(selected ? local.forget(pendingId(selected), true) : false);
          else {
            if (!selected) throw new CliError('There is no pending create to resume');
            if (selected.cleanupPid) {
              throw new CliError('Use ppr cleanup --apply ' + pendingId(selected) + ' to recover that run.');
            }
            output((await create({}, { resumeId: pendingId(selected) })).version);
          }
        }
      } else {
        output((await create(values)).version);
      }
      break;
    }
    case 'rm': {
      const { positionals } = parse({}, 1, Infinity);
      const ids = [...new Set(positionals.map(id))];
      const auth = session(true);
      const control = openClient(auth);
      const local = new State(auth.endpoint, auth.key);
      let failed = false;
      const deleted: string[] = [];
      for (const sandboxId of ids) {
        try {
          await deleteConfirmed(control, local, auth.endpoint, sandboxId, signal);
          deleted.push(sandboxId);
        } catch (error) {
          errorOutput(error, { sandboxId });
          failed = true;
        }
      }
      output({ deleted }, deleted.join('\n'));
      return failed ? 3 : 0;
    }
    case 'cleanup': {
      const { values, positionals } = parse({ apply: { type: 'boolean' }, forget: { type: 'boolean' } }, 0, 1);
      if (values.apply && values.forget) throw new CliError('Use either --apply or --forget');
      return cleanupRuns(values, positionals[0]);
    }
    case 'exec': {
      const { values, positionals } = parse(execFlags, 1);
      const options = runOptions(values);
      return execOutput(await (await connected(positionals[0])).run(guest[0], guest.slice(1), options));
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
