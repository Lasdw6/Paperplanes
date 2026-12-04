import { addAbortListener } from 'node:events';
import type { Response } from 'undici';
import { DpopKey } from './dpop.js';
import { Transport } from './transport.js';
import type { ExecRequest, ExecResult, RequestOptions } from './types.js';

export interface RuntimeBinding {
  id: string;
  origin: string;
  grantId: string;
  key: DpopKey;
}

export interface DataCredential {
  token_type: 'DPoP';
  access_token: string;
  expires_at: string;
}

// Keep the guest timeouts in sync with pp-guest's exec_timeout.
const DEFAULT_GUEST_EXEC_MS = 30_000;
const MAX_GUEST_EXEC_MS = 300_000;
const RENEWAL_BUDGET_MS = 30_000;
const RESPONSE_BUDGET_MS = 30_000;
export const MAX_RUNTIME_EXEC_BUDGET_MS = MAX_GUEST_EXEC_MS + RENEWAL_BUDGET_MS + RESPONSE_BUDGET_MS;

type Token = { value: string; expires: number; renewAt: number };

export function validSandboxId(id: string): boolean {
  return /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.test(id);
}

export function validIdentifier(id: string): boolean {
  return /^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}$/.test(id);
}

export function readCredential(credential: DataCredential, id: string, key: DpopKey, transport: Transport) {
  try {
    const parts = credential.access_token.split('.');
    if (credential.token_type !== 'DPoP' || parts.length !== 3 ||
        !parts.every(part => /^[A-Za-z0-9_-]+$/.test(part))) throw new Error();
    // The runtime verifies the signature. Read claims here to check the destination binding
    // and recover the grant identifier needed for token-free local renewal.
    const claims = JSON.parse(Buffer.from(parts[1], 'base64url').toString());
    const expires = Date.parse(credential.expires_at);
    if (claims.cnf?.jkt !== key.thumbprint || claims.sub !== id ||
        typeof claims.grant_id !== 'string' || !validIdentifier(claims.grant_id) ||
        !Number.isSafeInteger(claims.exp) || claims.exp * 1000 !== expires) throw new Error();
    const renewAt = expires - Math.min(30_000, Math.max(0, (expires - Date.now()) / 10));
    return { grantId: claims.grant_id as string, token: { value: credential.access_token, expires, renewAt } };
  } catch {
    throw transport.invalid('Credential does not match the sandbox, expiry, or client key');
  }
}

export class RuntimeSandbox {
  readonly #binding: RuntimeBinding;
  readonly #transport: Transport;
  #token?: Token;
  #renewing?: Promise<Token>;

  /** @internal Obtain a handle through PaperplanesClient. */
  constructor(binding: RuntimeBinding, transport: Transport, token?: Token) {
    this.#binding = { ...binding };
    this.#transport = transport;
    this.#token = token;
  }

  get id(): string {
    return this.#binding.id;
  }

  get origin(): string {
    return this.#binding.origin;
  }

  /** Persist these fields securely to reopen this binding locally in another process. */
  getBinding(): RuntimeBinding {
    return { ...this.#binding };
  }

  exec(request: ExecRequest, options?: RequestOptions): Promise<ExecResult> {
    const requested = request.timeout_ms;
    const guestTimeoutMs = requested !== undefined && Number.isInteger(requested) && requested > 0
      ? Math.min(requested, MAX_GUEST_EXEC_MS) : DEFAULT_GUEST_EXEC_MS;
    return this.#request('POST', 'exec', undefined, JSON.stringify(request), 'application/json', options, guestTimeoutMs)
      .then(response => this.#transport.json<ExecResult>(response));
  }

  async uploadFile(path: string, contents: Uint8Array, options?: RequestOptions): Promise<void> {
    const response = await this.#request('PUT', 'files', path, Buffer.from(contents), 'application/octet-stream', options);
    await response.body?.cancel();
  }

  async downloadFile(path: string, options?: RequestOptions): Promise<Buffer> {
    const response = await this.#request('GET', 'files', path, undefined, undefined, options);
    return Buffer.from(await response.arrayBuffer());
  }

  async renew(options?: RequestOptions): Promise<void> {
    await this.#renew(options?.signal);
  }

  #url(route: string): URL {
    return new URL(`/data/v1/sandboxes/${this.id}/${route}`, this.origin);
  }

  async #renew(signal?: AbortSignal): Promise<Token> {
    signal?.throwIfAborted();
    const renewal = this.#renewing ??= this.#renewOnce().finally(() => { this.#renewing = undefined; });
    if (!signal) return renewal;
    let listener: ReturnType<typeof addAbortListener> | undefined;
    try {
      const aborted = new Promise<never>((_, reject) => {
        listener = addAbortListener(signal, () => reject(signal.reason));
      });
      return await Promise.race([renewal, aborted]);
    } finally {
      listener?.[Symbol.dispose]();
    }
  }

  async #renewOnce(): Promise<Token> {
    const signal = AbortSignal.timeout(RENEWAL_BUDGET_MS);
    const body = JSON.stringify({ grant_id: this.#binding.grantId });
    const challenge = await this.#transport.send(this.#url('session-challenges'), {
      method: 'POST', headers: { 'Content-Type': 'application/json' }, body, signal,
    });
    if (!challenge.ok) throw await this.#transport.error(challenge);
    const { nonce, expires_at } = await this.#transport.json<{ nonce: string; expires_at: string }>(challenge);
    const expiry = Date.parse(expires_at);
    if (!nonce || challenge.headers.get('dpop-nonce') !== nonce || !Number.isFinite(expiry) || expiry <= Date.now()) {
      throw this.#transport.invalid('Invalid runtime session challenge');
    }
    const url = this.#url('sessions');
    const response = await this.#transport.send(url, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', DPoP: await this.#binding.key.proof('POST', this.origin + url.pathname, undefined, nonce) },
      body,
      signal,
    });
    if (!response.ok) throw await this.#transport.error(response);
    const { grantId, token } = readCredential(
      await this.#transport.json<DataCredential>(response), this.id, this.#binding.key, this.#transport,
    );
    if (grantId !== this.#binding.grantId || token.expires <= Date.now()) {
      throw this.#transport.invalid('Runtime returned an invalid continuation credential');
    }
    this.#token = token;
    return token;
  }

  async #request(
    method: string, route: string, path: string | undefined, body: string | Buffer | undefined,
    contentType: string | undefined, options?: RequestOptions, guestTimeoutMs = 0,
  ): Promise<Response> {
    const deadline = AbortSignal.timeout(guestTimeoutMs + RENEWAL_BUDGET_MS + RESPONSE_BUDGET_MS);
    const signal = options?.signal ? AbortSignal.any([deadline, options.signal]) : deadline;
    signal.throwIfAborted();
    const now = Date.now();
    const token = this.#token && now < this.#token.renewAt && now + guestTimeoutMs <= this.#token.expires
      ? this.#token : await this.#renew(signal);
    const url = this.#url(route);
    if (path !== undefined) url.searchParams.set('path', path);
    let nonce: string | undefined;
    for (;;) {
      const response = await this.#transport.send(url, {
        method, body, signal,
        headers: {
          Authorization: `DPoP ${token.value}`,
          DPoP: await this.#binding.key.proof(method, this.origin + url.pathname, token.value, nonce),
          ...(contentType ? { 'Content-Type': contentType } : {}),
        },
      });
      if (response.ok) return response;
      const error = await this.#transport.error(response, [token.value]);
      const challenge = response.headers.get('dpop-nonce');
      if (response.status !== 401 || error.code !== 'use_dpop_nonce' || !challenge || nonce !== undefined) throw error;
      nonce = challenge;
    }
  }
}
