import { version } from './version.js';
import { sandbox, type SandboxInfo } from './sandbox.js';
import { randomUUID } from 'node:crypto';
import { setTimeout as delay } from 'node:timers/promises';
import type { Response } from 'undici';
import { accountLocator, CreateHandle, CreateRecoveryError, createRefusals } from './create.js';
import { DpopKey } from './dpop.js';
import { decodeError, diagnostic, PaperplanesError, RefusedMoveError, safeErrorId, type ErrorDetail, type Redactions } from './errors.js';
import {
  MAX_RUNTIME_EXEC_BUDGET_MS, RuntimeSandbox, readCredential, validGeneration, validIdentifier, validSandboxId,
  type DataCredential, type RuntimeBinding, type RuntimePlacement,
} from './runtime.js';
import { Transport, canonicalOrigin, refuseBunCa, retryAfterMs, type CertificateAuthority } from './transport.js';
import type {
  CreateSandbox, CursorQuery, DataOperation, Page, Profile, RequestOptions,
  SandboxPatch, SandboxQuery, SandboxVersion,
} from './types.js';

export { CreateHandle, CreateRecoveryError, DpopKey, PaperplanesError, RuntimeSandbox };
export { OutcomeUnknownError } from './errors.js';
export type { CreateHandleState } from './create.js';
export type { RuntimeBinding, CertificateAuthority };
export type { ControlErrorCode, DataErrorCode, ErrorCode, ErrorDetail, ErrorDetails, TransportDiagnostic } from './errors.js';
export type * from './types.js';
export type { SandboxOptions, SandboxCreateOptions, SandboxConnectOptions, SandboxRunOptions, ConnectedSandbox } from './sandbox.js';
export interface Sandbox extends SandboxInfo {}
export const Sandbox = sandbox;

export interface PaperplanesClientOptions {
  apiKey: string;
  baseUrl?: string;
  /** Allow a loopback HTTP control endpoint in local tests. */
  allowInsecureLoopback?: boolean;
  ca?: CertificateAuthority;
  /** Exact customer-verified HTTPS origins. Required for direct data access. */
  runtimeOrigins?: Readonly<Record<string, { ca?: CertificateAuthority }>>;
  /** Total lifecycle request and polling budget in milliseconds. Defaults to five minutes. */
  timeoutMs?: number;
}

export interface CreateOptions extends RequestOptions {
  idempotencyKey?: string;
  /** Wait for room when the setup allows it. True allows up to five minutes. A number is a shorter wait in milliseconds. */
  waitForCapacity?: true | number;
  /** Supply the same key when replaying a data-bound create from another process. */
  key?: DpopKey;
}

export interface CreatedSandbox extends SandboxVersion {
  runtime?: RuntimeSandbox;
  /** The hosted API returned the existing named sandbox. */
  reused?: true;
}

export type PatchResult =
  | ({ state: 'applied' } & SandboxVersion)
  | { state: 'confirmed'; id: string };

type PendingOperation = {
  id: string;
  state: 'pending' | 'reconciling';
  /** A newer server state treated as unresolved by this client. */
  serverState?: string;
};
type SuccessfulOperation = { id: string; state: 'succeeded'; resource_id: string };
export type Operation = PendingOperation | SuccessfulOperation | { id: string; state: 'failed'; error: ErrorDetail };

interface PollOptions {
  wait?: number;
  target?: string;
  redactions?: Redactions;
  onFailure?: (code: ErrorDetail['code']) => void;
}

type ControlRequest = {
  method?: string;
  body?: string;
  headers?: Record<string, string>;
  key?: DpopKey;
  signal: AbortSignal;
  beforeSend?: () => void;
};

function validOperationState(value: unknown): value is string {
  return typeof value === 'string' && /^[a-z][a-z0-9_-]{0,63}$/i.test(value);
}

// Hosted v1 create POST responses that explicitly refuse the request.
const createPostRefusals = new Map<number, readonly string[]>([
  [400, ['invalid_request']],
  [401, ['invalid_api_key', 'invalid_dpop_proof', 'use_dpop_nonce']],
  [403, ['scope_required', 'policy_denied']],
  [404, ['not_found']],
  [409, ['create_no_effect', 'idempotency_conflict', 'sandbox_name_in_use', 'invalid_state']],
  [410, ['sandbox_gone']],
  [429, ['rate_limited', 'account_quota_exceeded']],
  [503, ['capacity_exhausted', 'no_eligible_host', 'host_unreachable']],
]);
const createOperationNoEffect: readonly string[] = [
  'create_no_effect', 'capacity_exhausted', 'account_quota_exceeded', 'invalid_request',
  'policy_denied', 'not_found', 'deadline_exceeded', 'internal_error', 'no_eligible_host', 'operation_cancelled',
];

export class PaperplanesClient {
  readonly #control: Transport;
  readonly #baseUrl: URL;
  readonly #apiKey: string;
  readonly #accountLocator?: string;
  readonly #timeoutMs: number;
  readonly #allowedOrigins = new Map<string, { ca?: CertificateAuthority }>();
  readonly #data = new Map<string, Transport>();
  readonly #createAttempts = new Map<string, { preparedAt: number; key?: Promise<DpopKey> }>();
  readonly #bindings = new Map<string, { binding: RuntimeBinding }>();
  readonly #runtimes = new Map<string, RuntimeSandbox>();
  #closed = false;
  readonly #lookupAbort = new AbortController();

  constructor(options: PaperplanesClientOptions) {
    if (!options.apiKey || !/^[!-~]+$/.test(options.apiKey)) throw new TypeError('An account API key is required');
    const base = (options.baseUrl ?? 'https://api.paperplanes.sh/v1').replace(/\/$/, '');
    if (!base.endsWith('/v1')) throw new TypeError('The hosted API base URL must end in /v1');
    const origin = canonicalOrigin(base.slice(0, -3), 'control', options.allowInsecureLoopback);
    this.#baseUrl = new URL('/v1/', origin);
    for (const [value, settings] of Object.entries(options.runtimeOrigins ?? {})) {
      const runtimeOrigin = canonicalOrigin(value, 'data');
      if (runtimeOrigin === origin) throw new TypeError('The runtime and control API require separate origins');
      refuseBunCa(settings.ca);
      this.#allowedOrigins.set(runtimeOrigin, { ...settings });
    }
    this.#timeoutMs = options.timeoutMs ?? 300_000;
    if (!Number.isSafeInteger(this.#timeoutMs) || this.#timeoutMs < 1 || this.#timeoutMs > 2_147_483_647) {
      throw new RangeError('timeoutMs must be between 1 and 2147483647');
    }
    this.#apiKey = options.apiKey;
    this.#accountLocator = accountLocator(this.#apiKey);
    this.#control = new Transport(origin, 'control', options.ca);
  }

  async createSandbox(input: CreateSandbox, options: CreateOptions = {}): Promise<CreatedSandbox> {
    return this.resumeCreate(await this.prepareCreate(input, options), options);
  }

  /** Prepare an immutable request and client binding before any network traffic. */
  async prepareCreate(input: CreateSandbox, options: Omit<CreateOptions, 'signal'> = {}): Promise<CreateHandle> {
    const idempotencyKey = options.idempotencyKey ?? randomUUID();
    const requestedWait = options.waitForCapacity;
    if (requestedWait !== undefined && requestedWait !== true &&
        (!Number.isSafeInteger(requestedWait) || requestedWait < 1 || requestedWait > 300_000)) {
      throw new RangeError('waitForCapacity must be true or between 1 and 300000 milliseconds');
    }
    const capacityWaitMs = requestedWait === undefined ? undefined
      : Math.min(requestedWait === true ? 300_000 : requestedWait, this.#timeoutMs);
    this.#validateCreate(idempotencyKey, input);
    if (!this.#accountLocator) throw new TypeError('Create requires an account API key with an account locator');
    // Capture caller-owned metadata and operations before generating the signer.
    const request = JSON.parse(JSON.stringify(input)) as CreateSandbox;
    const attempt = this.#createAttempts.get(idempotencyKey) ?? { preparedAt: Date.now() };
    if (options.idempotencyKey !== undefined) this.#createAttempts.set(idempotencyKey, attempt);
    let key: DpopKey | undefined;
    if (request.access) {
      attempt.key ??= options.key ? Promise.resolve(options.key) : DpopKey.generate();
      key = await attempt.key;
      if (options.key && key.thumbprint !== options.key.thumbprint) {
        throw new TypeError('Create replay requires the original client key');
      }
    }
    return new CreateHandle({
      baseUrl: this.#baseUrl.href, accountLocator: this.#accountLocator, preparedAt: attempt.preparedAt,
      idempotencyKey, request, key, capacityWaitMs,
    });
  }

  /** Retry an existing logical create with its original request and proof binding. */
  async resumeCreate(handle: CreateHandle, options?: RequestOptions): Promise<CreatedSandbox> {
    if (!(handle instanceof CreateHandle) || handle.baseUrl !== this.#baseUrl.href) {
      throw new TypeError('The create handle belongs to a different control endpoint');
    }
    const { request: input, idempotencyKey, key, operationId, capacityReleased, capacityWaitMs } = handle.snapshot();
    const knownOperation = capacityReleased === true ? undefined : operationId;
    const signal = this.#signal(options);
    const redactions = [this.#apiKey, idempotencyKey];
    let recovery = handle;
    let resourceId: string | undefined;
    let firstPost = false;
    let noEffect = false;
    try {
      this.#assertReplay(handle);
      this.#validateCreate(idempotencyKey, input);
      if (input.access && !key) throw this.#control.invalid('Create recovery requires the original DPoP key');
      const { ifExists, ...fields } = input;
      const body = JSON.stringify({ ...fields, if_exists: ifExists,
        access: input.access && { ...input.access, key_thumbprint: key!.thumbprint } });
      const request: ControlRequest = {
        method: 'POST', body, headers: { 'Idempotency-Key': idempotencyKey }, key, signal,
        beforeSend: () => this.#assertReplay(handle),
      };
      const poll = (id: string, wait = 0) => this.#pollOperation(id, signal, {
        wait, redactions, target: resourceId,
        onFailure: code => {
          noEffect = createOperationNoEffect.includes(code);
          if (code === 'capacity_exhausted' && capacityWaitMs === undefined) {
            recovery = new CreateHandle({ ...recovery.snapshot(), capacityReleased: true });
          }
        },
      });
      if (knownOperation) resourceId = (await poll(knownOperation)).resource_id;
      firstPost = !knownOperation;
      let response = await this.#sendCreate(request, handle, () => { firstPost = false; });
      if (response.status === 202) {
        firstPost = false;
        const pending = await this.#pending(response);
        if (knownOperation && knownOperation !== pending) {
          throw this.#control.invalid('Create replay changed the operation ID', 202);
        }
        recovery = new CreateHandle({ ...handle.snapshot(), operationId: pending, capacityReleased: undefined });
        resourceId = (await poll(pending, retryAfterMs(response) ?? 1000)).resource_id;
        response = await this.#sendCreate(request, handle);
      }
      const reused = input.ifExists === 'return' && response.status === 200;
      const { sandbox: value, etag } = await this.#version<Sandbox & { data?: DataCredential & { origin: string } }>(
        response, reused ? 200 : 201, redactions,
      );
      const { data, ...sandbox } = value;
      if (!validSandboxId(sandbox.id) || (resourceId && resourceId !== sandbox.id)) {
        throw this.#control.invalid('Create returned an unexpected resource ID');
      }
      resourceId = sandbox.id;
      const runtime = key && data && input.access
        ? this.#connect(sandbox.id, data, key, input.access.operations, sandbox.data_origin) : undefined;
      if (key && !runtime && !reused) throw this.#control.invalid('Create omitted the requested runtime credential');
      return { sandbox, etag, ...(runtime ? { runtime } : {}), ...(reused ? { reused: true as const } : {}) };
    } catch (error) {
      const failure = error instanceof PaperplanesError ? error : new PaperplanesError(
        'transport_error', 'Paperplanes could not confirm the create outcome',
        { plane: 'control', transport: diagnostic(signal.aborted ? signal.reason : error) },
      );
      const operationId = recovery.operationId;
      const failed = new CreateRecoveryError(recovery, new PaperplanesError(failure.code, failure.message, {
        ...failure.options,
        operationId: failure.options.operationId ?? (safeErrorId(operationId, 'op', redactions) ? operationId : undefined),
        resourceId,
      }));
      if (noEffect || (firstPost && failure.code === 'create_no_effect' && failure.options.status === 409)) {
        createRefusals.set(failed, 'no_effect');
      } else if (firstPost && createPostRefusals.get(failure.options.status ?? 0)?.includes(failure.code)) {
        createRefusals.set(failed, 'post_refused');
      }
      throw failed;
    }
  }

  async getSandbox(id: string, options?: RequestOptions): Promise<SandboxVersion> {
    return this.#version(await this.#send(this.#sandboxPath(id), { signal: this.#signal(options) }), 200);
  }

  listSandboxes(query: SandboxQuery = {}, options?: RequestOptions): Promise<Page<Sandbox>> {
    return this.#list('sandboxes', query, options);
  }

  listProfiles(query: CursorQuery = {}, options?: RequestOptions): Promise<Page<Profile>> {
    return this.#list('profiles', query, options);
  }

  async getOperation(id: string, options?: RequestOptions): Promise<Operation> {
    return this.#operation(await this.#send(this.#operationPath(id), { signal: this.#signal(options) }), id);
  }

  /** Cancel an operation that is still waiting for capacity. Already dispatched operations must be reconciled. */
  async cancelCapacityWait(id: string, options?: RequestOptions): Promise<void> {
    await this.#expect(await this.#send(this.#operationPath(id), {
      method: 'DELETE', signal: this.#signal(options),
    }), 204);
  }

  async patchSandbox(id: string, patch: SandboxPatch, options: RequestOptions & { etag: string }): Promise<PatchResult> {
    if (!/^"[1-9][0-9]*"$/.test(options.etag)) throw new TypeError('A strong sandbox ETag is required');
    const signal = this.#signal(options);
    const response = await this.#send(this.#sandboxPath(id), {
      method: 'PATCH', body: JSON.stringify(patch), headers: { 'If-Match': options.etag }, signal,
    });
    if (response.status === 202) {
      await this.#poll(response, signal, id);
      return { state: 'confirmed', id };
    }
    return { state: 'applied', ...await this.#version(response, 200) };
  }

  async deleteSandbox(id: string, options?: RequestOptions): Promise<void> {
    const signal = this.#signal(options);
    const response = await this.#send(this.#sandboxPath(id), { method: 'DELETE', signal });
    if (response.status === 202) await this.#poll(response, signal, id);
    else await this.#expect(response, 204);
    this.#bindings.delete(id);
    this.#runtimes.delete(id);
  }

  async exchangeAccess(
    id: string, key: DpopKey, operations: readonly DataOperation[], options?: RequestOptions,
  ): Promise<RuntimeSandbox> {
    if (!this.#allowedOrigins.size) throw new TypeError('Pin a runtime origin before requesting data access');
    const scopes = [...operations];
    const credential = await this.#exchange(id, key, scopes, this.#signal(options));
    return this.#connect(id, credential, key, scopes);
  }

  async #exchange(id: string, key: DpopKey, operations: readonly DataOperation[], signal: AbortSignal) {
    const response = await this.#send(`${this.#sandboxPath(id)}/access-tokens`, {
      method: 'POST', key, body: JSON.stringify({ operations }), signal,
    });
    await this.#expect(response, 200);
    return this.#control.json<DataCredential & { origin: string }>(response);
  }

  /** Reopen an existing binding without sending a control-plane request. */
  openRuntime(binding: RuntimeBinding): RuntimeSandbox {
    this.#sandboxPath(binding.id);
    if (!validIdentifier(binding.grantId)) throw new TypeError('Invalid continuation grant ID');
    if (binding.generation !== undefined && !validGeneration(binding.generation)) throw new TypeError('Invalid placement generation');
    const transport = this.#runtimeTransport(binding.origin);
    const origin = binding.origin.replace(/\/$/, '');
    const entry = this.#bindings.get(binding.id);
    const previous = entry?.binding;
    if (previous && (previous.key.thumbprint !== binding.key.thumbprint ||
        previous.origin !== origin || previous.grantId !== binding.grantId ||
        (binding.generation !== undefined && previous.generation !== undefined && previous.generation !== binding.generation))) {
      throw new TypeError('The sandbox already has a different runtime binding');
    }
    const generation = previous?.generation ?? binding.generation;
    const current = { ...binding, origin, ...(generation === undefined ? {} : { generation }) };
    const registered = entry ?? { binding: current };
    registered.binding = current;
    const runtime = new RuntimeSandbox(current, transport, undefined, undefined, this.#rememberGeneration(registered));
    this.#bindings.set(binding.id, registered);
    this.#runtimes.set(binding.id, runtime);
    return runtime;
  }

  runtimeFor(id: string): RuntimeSandbox | undefined {
    return this.#runtimes.get(id);
  }

  async close(): Promise<void> {
    this.#closed = true;
    this.#lookupAbort.abort();
    await Promise.all([this.#control.close(), ...[...this.#data.values()].map(transport => transport.close())]);
  }

  #validateCreate(idempotencyKey: string, input: CreateSandbox): void {
    if (!/^[!-~]{1,128}$/.test(idempotencyKey)) throw new TypeError('Invalid idempotency key');
    if ('vcpu' in input || 'vcpu_count' in input || 'resources' in input) {
      throw new TypeError('Select vCPUs with profile_id');
    }
    if (input.name !== undefined && (typeof input.name !== 'string' || !/^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$/.test(input.name))) {
      throw new TypeError('Invalid sandbox name');
    }
    if (input.ifExists !== undefined && (input.ifExists !== 'return' || input.name === undefined)) {
      throw new TypeError('ifExists must be return and requires a sandbox name');
    }
    if (input.access && !this.#allowedOrigins.size) throw new TypeError('Pin a runtime origin before requesting data access');
  }

  #assertReplay(handle: CreateHandle): void {
    if (!this.#accountLocator || this.#accountLocator !== handle.accountLocator) {
      throw new PaperplanesError('create_account_mismatch',
        'This create handle belongs to a different or unknown account. Look up the operation or sandbox with the original account',
        { plane: 'control' });
    }
    const now = Date.now();
    if (!Number.isSafeInteger(handle.preparedAt) || handle.preparedAt > now || now >= handle.replayDeadline) {
      throw new PaperplanesError('create_replay_expired',
        'The guaranteed create replay window is unavailable. Look up the operation or sandbox instead of creating again',
        { plane: 'control' });
    }
  }

  #signal(options?: RequestOptions): AbortSignal {
    const timeout = AbortSignal.timeout(this.#timeoutMs);
    return options?.signal ? AbortSignal.any([timeout, options.signal]) : timeout;
  }

  #sandboxPath(id: string): string {
    if (!validSandboxId(id)) throw new TypeError('Invalid sandbox ID');
    return `sandboxes/${id}`;
  }

  #operationPath(id: string): string {
    if (!validIdentifier(id)) throw this.#control.invalid('Invalid operation ID');
    return `operations/${id}`;
  }

  async #list<T>(route: string, query: CursorQuery, options?: RequestOptions): Promise<Page<T>> {
    const params = new URLSearchParams();
    for (const [key, value] of Object.entries(query)) {
      if (value !== undefined) params.set(key, String(value));
    }
    const response = await this.#send(`${route}?${params}`, { signal: this.#signal(options) });
    await this.#expect(response, 200);
    return this.#control.json<Page<T>>(response);
  }

  async #version<T extends Sandbox>(response: Response, expected: number, redactions?: Redactions): Promise<{ sandbox: T; etag: string }> {
    await this.#expect(response, expected, redactions);
    const etag = response.headers.get('etag');
    if (!etag || !/^"[1-9][0-9]*"$/.test(etag)) {
      await response.body?.cancel();
      throw this.#control.invalid('Response is missing a strong sandbox ETag', response.status);
    }
    return { sandbox: await this.#control.json<T>(response), etag };
  }

  async #expect(response: Response, status: number, redactions: Redactions = [this.#apiKey]): Promise<void> {
    if (response.status === status) return;
    if (!response.ok) throw await this.#control.error(response, redactions);
    await response.body?.cancel();
    throw this.#control.invalid(`Expected HTTP ${status}`, response.status);
  }

  async #sendCreate(request: ControlRequest, handle: CreateHandle, onReplay?: () => void): Promise<Response> {
    const send = () => {
      this.#assertReplay(handle);
      const replaySignal = AbortSignal.timeout(Math.max(0, handle.replayDeadline - Date.now()));
      const { capacityWaitMs } = handle.snapshot();
      const path = capacityWaitMs === undefined ? 'sandboxes' : 'sandboxes?wait_for_capacity=' + capacityWaitMs;
      return this.#send(path, { ...request, signal: AbortSignal.any([request.signal, replaySignal]) });
    };
    try {
      return await send();
    } catch (error) {
      this.#assertReplay(handle);
      if (!(error instanceof PaperplanesError) || error.options.transport !== 'connection' || request.signal.aborted) throw error;
      onReplay?.();
      return send();
    }
  }

  async #send(path: string, { method = 'GET', body, headers, key, signal, beforeSend }: ControlRequest): Promise<Response> {
    if (this.#closed) throw new Error('Paperplanes client is closed');
    const url = new URL(path, this.#baseUrl);
    const send = async (nonce?: string) => {
      const proof = key ? await key.proof(method, url.origin + url.pathname, undefined, nonce) : undefined;
      beforeSend?.();
      return this.#control.send(url, {
        method, body, signal,
        headers: {
          ...headers,
          'User-Agent': `paperplanes-sdk/${version}`,
          Authorization: `Bearer ${this.#apiKey}`,
          ...(body === undefined ? {} : { 'Content-Type': 'application/json' }),
          ...(proof ? { DPoP: proof } : {}),
        },
      });
    };
    const response = await send();
    const nonce = response.headers.get('dpop-nonce');
    if (response.status !== 401 || !key || !nonce) return response;
    const error = await this.#control.error(response, [this.#apiKey, headers?.['Idempotency-Key']]);
    if (error.code !== 'use_dpop_nonce') throw error;
    return send(nonce);
  }

  async #operation(response: Response, id: string, redactions: Redactions = [this.#apiKey]): Promise<Operation> {
    await this.#expect(response, 200, redactions);
    const operation = await this.#control.json<{ id: string; state: unknown; error?: unknown; resource_id?: unknown }>(response);
    if (operation?.id !== id) throw this.#control.invalid('Unexpected operation response');
    switch (operation.state) {
      case 'failed':
        return { id, state: 'failed', error: decodeError('control', operation.error, redactions) };
      case 'pending':
      case 'reconciling':
        return { id, state: operation.state };
      case 'succeeded':
        if (validSandboxId(operation.resource_id)) return { id, state: 'succeeded', resource_id: operation.resource_id };
        break;
      default: {
        const state: unknown = operation.state;
        if (validOperationState(state)) {
          const safe = !/pp_(?:live|test)_/i.test(state) &&
            !redactions.some(secret => secret && state.toLowerCase().includes(secret.toLowerCase()));
          return { id, state: 'reconciling', ...(safe ? { serverState: state } : {}) };
        }
      }
    }
    throw this.#control.invalid('Unexpected operation response');
  }

  async #pending(response: Response): Promise<string> {
    const pending = await this.#control.json<PendingOperation>(response);
    const path = this.#operationPath(pending?.id);
    if (response.headers.get('location') !== `/v1/${path}` ||
        !validOperationState(pending.state) || ['succeeded', 'failed'].includes(pending.state)) {
      throw this.#control.invalid('Unexpected pending operation response', 202);
    }
    return pending.id;
  }

  async #poll(response: Response, signal: AbortSignal, target: string): Promise<SuccessfulOperation> {
    return this.#pollOperation(await this.#pending(response), signal, { wait: retryAfterMs(response) ?? 1000, target });
  }

  async #pollOperation(
    id: string, signal: AbortSignal, { wait = 0, target, redactions = [this.#apiKey], onFailure }: PollOptions,
  ): Promise<SuccessfulOperation> {
    const path = this.#operationPath(id);
    for (;;) {
      if (wait) await delay(wait, undefined, { signal });
      const response = await this.#send(path, { signal });
      const operation = await this.#operation(response, id, redactions);
      if (operation.state === 'failed') {
        const { code, message, request_id, details } = operation.error;
        onFailure?.(code);
        throw new PaperplanesError(code, message, {
          plane: 'control', requestId: request_id, details,
          operationId: safeErrorId(id, 'op', redactions) ? id : undefined,
        });
      }
      if (operation.state === 'succeeded') {
        if (target && operation.resource_id !== target) {
          throw this.#control.invalid('Operation succeeded for an unexpected sandbox');
        }
        return operation;
      }
      wait = retryAfterMs(response) ?? 1000;
    }
  }

  #runtimeTransport(value: string): Transport {
    if (this.#closed) throw new Error('Paperplanes client is closed');
    const origin = canonicalOrigin(value, 'data');
    const settings = this.#allowedOrigins.get(origin);
    if (!settings) {
      const safeOrigin = origin.toLowerCase().includes(this.#apiKey.toLowerCase()) ? undefined : origin;
      throw new RefusedMoveError('unexpected_response',
        safeOrigin
          ? `Pin the customer-verified runtime origin ${safeOrigin} in runtimeOrigins`
          : 'Pin the customer-verified HTTPS origin in runtimeOrigins',
        { plane: 'control', runtimeOrigin: safeOrigin });
    }
    let transport = this.#data.get(origin);
    if (!transport) {
      transport = new Transport(origin, 'data', settings.ca, MAX_RUNTIME_EXEC_BUDGET_MS);
      this.#data.set(origin, transport);
    }
    return transport;
  }

  #placement(
    id: string, credential: DataCredential & { origin: string }, key: DpopKey, expectedOrigin?: string,
  ): RuntimePlacement {
    try {
      canonicalOrigin(credential.origin, 'data');
    } catch {
      throw this.#control.invalid('Credential lacks a valid HTTPS runtime origin');
    }
    const { grantId, generation, token } = readCredential(credential, id, key, this.#control);
    const transport = this.#runtimeTransport(credential.origin);
    // Use the enrolled origin verbatim in DPoP, even when TLS normalizes the authority.
    const origin = credential.origin;
    if (expectedOrigin && origin !== expectedOrigin) {
      throw this.#control.invalid('Credential changed the sandbox runtime origin');
    }
    const prior = this.#bindings.get(id)?.binding;
    if (prior) {
      if (prior.key.thumbprint !== key.thumbprint) {
        throw new RefusedMoveError('unexpected_response', 'Credential changed the sandbox client key', { plane: 'control' });
      }
      const changed = prior.origin !== origin || prior.grantId !== grantId;
      const previousGeneration = prior.generation;
      const nextGeneration = generation ?? 1;
      if ((previousGeneration !== undefined && nextGeneration < previousGeneration) ||
          (changed && (previousGeneration === undefined || nextGeneration <= previousGeneration))) {
        throw new RefusedMoveError('unexpected_response',
          'A changed runtime origin or grant requires a known, higher placement generation', { plane: 'control' });
      }
    }
    const knownGeneration = generation ?? prior?.generation;
    const binding = { id, origin, grantId, key, ...(knownGeneration === undefined ? {} : { generation: knownGeneration }) };
    return { binding, transport, token };
  }

  #connect(
    id: string, credential: DataCredential & { origin: string }, key: DpopKey,
    operations: readonly DataOperation[], expectedOrigin?: string,
  ): RuntimeSandbox {
    const placement = this.#placement(id, credential, key, expectedOrigin);
    const { binding, transport, token } = placement;
    const scopes = [...operations];
    const entry = this.#bindings.get(id) ?? { binding };
    entry.binding = binding;
    const runtime = new RuntimeSandbox(binding, transport, token, async (failed, signal) => {
      if (this.#bindings.get(id) !== entry) return;
      const data = await this.#exchange(id, key, scopes, this.#signal({ signal: AbortSignal.any([signal, this.#lookupAbort.signal]) }));
      if (this.#bindings.get(id) !== entry) return;
      const next = this.#placement(id, data, key);
      if (!next.token || next.token.expires <= Date.now()) {
        throw this.#control.invalid('Access exchange returned an expired runtime credential');
      }
      if ((next.binding.generation ?? 1) <= (failed.generation ?? 1) &&
          next.binding.origin === failed.origin && next.binding.grantId === failed.grantId) return false;
      entry.binding = next.binding;
      return next;
    }, this.#rememberGeneration(entry));
    this.#bindings.set(id, entry);
    this.#runtimes.set(id, runtime);
    return runtime;
  }

  #rememberGeneration(entry: { binding: RuntimeBinding }) {
    return (binding: RuntimeBinding, generation: number) => {
      const current = entry.binding;
      if (this.#bindings.get(binding.id) !== entry || current.origin !== binding.origin ||
          current.grantId !== binding.grantId || current.key.thumbprint !== binding.key.thumbprint) return;
      if (current.generation !== undefined && current.generation !== generation) {
        throw this.#control.invalid('Runtime returned a different placement generation');
      }
      entry.binding = { ...current, generation };
    };
  }
}
