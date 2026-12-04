import { randomUUID } from 'node:crypto';
import { setTimeout as delay } from 'node:timers/promises';
import type { Response } from 'undici';
import { DpopKey } from './dpop.js';
import { PaperplanesError, type ErrorDetail } from './errors.js';
import {
  RuntimeSandbox, readCredential, validIdentifier, validSandboxId, type DataCredential, type RuntimeBinding,
} from './runtime.js';
import { Transport, canonicalOrigin, retryAfterMs, type CertificateAuthority } from './transport.js';
import type {
  CreateSandbox, CursorQuery, DataOperation, Page, Profile, RequestOptions,
  Sandbox, SandboxPatch, SandboxQuery, SandboxVersion,
} from './types.js';

export { DpopKey, PaperplanesError, RuntimeSandbox };
export type { RuntimeBinding, CertificateAuthority };
export type { ControlErrorCode, DataErrorCode, ErrorCode, ErrorDetail, ErrorDetails } from './errors.js';
export type * from './types.js';

export interface PaperplanesClientOptions {
  apiKey: string;
  baseUrl?: string;
  ca?: CertificateAuthority;
  /** Exact customer-verified HTTPS origins. Required for direct data access. */
  runtimeOrigins?: Readonly<Record<string, { ca?: CertificateAuthority }>>;
  /** Total lifecycle request and polling budget in milliseconds. Defaults to five minutes. */
  timeoutMs?: number;
}

export interface CreateOptions extends RequestOptions {
  idempotencyKey?: string;
  /** Supply the same key when replaying a data-bound create from another process. */
  key?: DpopKey;
}

export interface CreatedSandbox extends SandboxVersion {
  runtime?: RuntimeSandbox;
}

export type PatchResult =
  | ({ state: 'applied' } & SandboxVersion)
  | { state: 'confirmed'; id: string };

type PendingOperation = { id: string; state: 'pending' | 'reconciling' };
type SuccessfulOperation = { id: string; state: 'succeeded'; resource_id: string };
export type Operation = PendingOperation | SuccessfulOperation | { id: string; state: 'failed'; error: ErrorDetail };

type ControlRequest = {
  method?: string;
  body?: string;
  headers?: Record<string, string>;
  key?: DpopKey;
  signal: AbortSignal;
};

export class PaperplanesClient {
  readonly #control: Transport;
  readonly #baseUrl: URL;
  readonly #apiKey: string;
  readonly #timeoutMs: number;
  readonly #allowedOrigins = new Map<string, { ca?: CertificateAuthority }>();
  readonly #data = new Map<string, Transport>();
  readonly #createKeys = new Map<string, DpopKey>();
  readonly #runtimes = new Map<string, RuntimeSandbox>();
  #closed = false;

  constructor(options: PaperplanesClientOptions) {
    if (!options.apiKey || !/^[!-~]+$/.test(options.apiKey)) throw new TypeError('An account API key is required');
    const base = (options.baseUrl ?? 'https://api.paperplanes.sh/v1').replace(/\/$/, '');
    if (!base.endsWith('/v1')) throw new TypeError('The hosted API base URL must end in /v1');
    const origin = canonicalOrigin(base.slice(0, -3), 'control');
    this.#baseUrl = new URL('/v1/', origin);
    for (const [value, settings] of Object.entries(options.runtimeOrigins ?? {})) {
      const runtimeOrigin = canonicalOrigin(value, 'data');
      if (runtimeOrigin === origin) throw new TypeError('The runtime and control API require separate origins');
      this.#allowedOrigins.set(runtimeOrigin, { ...settings });
    }
    this.#timeoutMs = options.timeoutMs ?? 300_000;
    if (!Number.isSafeInteger(this.#timeoutMs) || this.#timeoutMs < 1 || this.#timeoutMs > 2_147_483_647) {
      throw new RangeError('timeoutMs must be between 1 and 2147483647');
    }
    this.#apiKey = options.apiKey;
    this.#control = new Transport(origin, 'control', options.ca);
  }

  async createSandbox(input: CreateSandbox, options: CreateOptions = {}): Promise<CreatedSandbox> {
    const idempotencyKey = options.idempotencyKey ?? randomUUID();
    if (!/^[!-~]{1,128}$/.test(idempotencyKey)) throw new TypeError('Invalid idempotency key');
    if (input.access && !this.#allowedOrigins.size) throw new TypeError('Pin a runtime origin before requesting data access');
    const key = input.access ? this.#createKey(options) : undefined;
    const body = JSON.stringify({ ...input, access: input.access && { ...input.access, key_thumbprint: key!.thumbprint } });
    const request: ControlRequest = {
      method: 'POST', body, headers: { 'Idempotency-Key': idempotencyKey }, key, signal: this.#signal(options),
    };
    let response = await this.#sendCreate(request);
    let operation: SuccessfulOperation | undefined;
    if (response.status === 202) {
      operation = await this.#poll(response, request.signal);
      response = await this.#sendCreate(request);
    }
    const { sandbox: value, etag } = await this.#version<Sandbox & { data?: DataCredential & { origin: string } }>(response, 201);
    const { data, ...sandbox } = value;
    if (!validSandboxId(sandbox.id) || (operation && operation.resource_id !== sandbox.id)) {
      throw this.#control.invalid('Create returned an unexpected resource ID');
    }
    const runtime = key && data ? this.#connect(sandbox.id, data, key, sandbox.data_origin) : undefined;
    if (key && !runtime) throw this.#control.invalid('Create omitted the requested runtime credential');
    return { sandbox, etag, ...(runtime ? { runtime } : {}) };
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
    this.#runtimes.delete(id);
  }

  async exchangeAccess(
    id: string, key: DpopKey, operations: readonly DataOperation[], options?: RequestOptions,
  ): Promise<RuntimeSandbox> {
    if (!this.#allowedOrigins.size) throw new TypeError('Pin a runtime origin before requesting data access');
    const response = await this.#send(`${this.#sandboxPath(id)}/access-tokens`, {
      method: 'POST', key, body: JSON.stringify({ operations }), signal: this.#signal(options),
    });
    await this.#expect(response, 200);
    return this.#connect(id, await this.#control.json<DataCredential & { origin: string }>(response), key);
  }

  /** Reopen an existing binding without sending a control-plane request. */
  openRuntime(binding: RuntimeBinding): RuntimeSandbox {
    this.#sandboxPath(binding.id);
    if (!validIdentifier(binding.grantId)) throw new TypeError('Invalid continuation grant ID');
    const transport = this.#runtimeTransport(binding.origin);
    const origin = binding.origin.replace(/\/$/, '');
    const runtime = new RuntimeSandbox({ ...binding, origin }, transport);
    const previous = this.#runtimes.get(binding.id)?.getBinding();
    if (previous && (previous.key.thumbprint !== binding.key.thumbprint ||
        previous.origin !== origin || previous.grantId !== binding.grantId)) {
      throw new TypeError('The sandbox already has a different runtime binding');
    }
    this.#runtimes.set(binding.id, runtime);
    return runtime;
  }

  runtimeFor(id: string): RuntimeSandbox | undefined {
    return this.#runtimes.get(id);
  }

  async close(): Promise<void> {
    this.#closed = true;
    await Promise.all([this.#control.close(), ...[...this.#data.values()].map(transport => transport.close())]);
  }

  #createKey({ idempotencyKey, key }: CreateOptions): DpopKey {
    if (idempotencyKey === undefined) return key ?? DpopKey.generate();
    const previous = this.#createKeys.get(idempotencyKey);
    if (previous && key && previous.thumbprint !== key.thumbprint) throw new TypeError('Create replay requires the original client key');
    const selected = previous ?? key ?? DpopKey.generate();
    this.#createKeys.set(idempotencyKey, selected);
    return selected;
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

  async #version<T extends Sandbox>(response: Response, expected: number): Promise<{ sandbox: T; etag: string }> {
    await this.#expect(response, expected);
    const etag = response.headers.get('etag');
    if (!etag || !/^"[1-9][0-9]*"$/.test(etag)) {
      await response.body?.cancel();
      throw this.#control.invalid('Response is missing a strong sandbox ETag', response.status);
    }
    return { sandbox: await this.#control.json<T>(response), etag };
  }

  async #expect(response: Response, status: number): Promise<void> {
    if (response.status === status) return;
    if (!response.ok) throw await this.#control.error(response);
    await response.body?.cancel();
    throw this.#control.invalid(`Expected HTTP ${status}`, response.status);
  }

  async #sendCreate(request: ControlRequest): Promise<Response> {
    try {
      return await this.#send('sandboxes', request);
    } catch (error) {
      if (!(error instanceof PaperplanesError) || error.code !== 'transport_error') throw error;
      return this.#send('sandboxes', request);
    }
  }

  async #send(path: string, { method = 'GET', body, headers, key, signal }: ControlRequest): Promise<Response> {
    if (this.#closed) throw new Error('Paperplanes client is closed');
    const url = new URL(path, this.#baseUrl);
    const send = (nonce?: string) => this.#control.send(url, {
      method, body, signal,
      headers: {
        ...headers,
        Authorization: `Bearer ${this.#apiKey}`,
        ...(body === undefined ? {} : { 'Content-Type': 'application/json' }),
        ...(key ? { DPoP: key.proof(method, url.origin + url.pathname, undefined, nonce) } : {}),
      },
    });
    const response = await send();
    const nonce = response.headers.get('dpop-nonce');
    if (response.status !== 401 || !key || !nonce) return response;
    const error = await this.#control.error(response);
    if (error.code !== 'use_dpop_nonce') throw error;
    return send(nonce);
  }

  async #operation(response: Response, id: string): Promise<Operation> {
    await this.#expect(response, 200);
    const operation = await this.#control.json<Operation>(response);
    if (operation.id !== id || !['pending', 'reconciling', 'succeeded', 'failed'].includes(operation.state)) {
      throw this.#control.invalid('Unexpected operation response');
    }
    return operation;
  }

  async #poll(response: Response, signal: AbortSignal, target?: string): Promise<SuccessfulOperation> {
    const pending = await this.#control.json<PendingOperation>(response);
    const path = this.#operationPath(pending.id);
    const location = response.headers.get('location');
    if (location !== `/v1/${path}` || !['pending', 'reconciling'].includes(pending.state)) {
      throw this.#control.invalid('Unexpected pending operation response', 202);
    }
    for (;;) {
      await delay(retryAfterMs(response) ?? 1000, undefined, { signal });
      response = await this.#send(path, { signal });
      const operation = await this.#operation(response, pending.id);
      if (operation.state === 'failed') {
        const { code, message, request_id, details } = operation.error;
        throw new PaperplanesError(code, message, { plane: 'control', requestId: request_id, details, operationId: pending.id });
      }
      if (operation.state === 'succeeded') {
        if (!validSandboxId(operation.resource_id) || (target && operation.resource_id !== target)) {
          throw this.#control.invalid('Operation succeeded for an unexpected sandbox');
        }
        return operation;
      }
    }
  }

  #runtimeTransport(value: string): Transport {
    if (this.#closed) throw new Error('Paperplanes client is closed');
    const origin = canonicalOrigin(value, 'data');
    const settings = this.#allowedOrigins.get(origin);
    if (!settings) throw this.#control.invalid('Runtime origin is outside the customer-pinned origins');
    let transport = this.#data.get(origin);
    if (!transport) {
      transport = new Transport(origin, 'data', settings.ca);
      this.#data.set(origin, transport);
    }
    return transport;
  }

  #connect(id: string, credential: DataCredential & { origin: string }, key: DpopKey, expectedOrigin?: string): RuntimeSandbox {
    const transport = this.#runtimeTransport(credential.origin);
    const prior = this.#runtimes.get(id)?.getBinding();
    // The runtime compares htu with its enrolled origin verbatim, including an
    // explicit default port. URL normalizes the authority for the TLS connection.
    const origin = credential.origin;
    if ((expectedOrigin && origin !== expectedOrigin) || (prior && prior.origin !== origin)) {
      throw this.#control.invalid('Credential changed the sandbox runtime origin');
    }
    const { grantId, token } = readCredential(credential, id, key, this.#control);
    if (prior && (prior.grantId !== grantId || prior.key.thumbprint !== key.thumbprint)) {
      throw this.#control.invalid('Credential changed the sandbox client binding');
    }
    const runtime = new RuntimeSandbox({ id, origin, grantId, key }, transport, token);
    this.#runtimes.set(id, runtime);
    return runtime;
  }
}
