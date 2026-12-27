import { addAbortListener } from 'node:events';
import { setTimeout as delay } from 'node:timers/promises';
import type { Response } from 'undici';
import { diagnostic, OutcomeUnknownError, PaperplanesError } from './errors.js';
import { DpopKey } from './dpop.js';
import { Transport } from './transport.js';
import type { ExecRequest, ExecResult, RequestOptions } from './types.js';

export interface RuntimeBinding {
  id: string;
  origin: string;
  grantId: string;
  key: DpopKey;
  /** Placement generation, when known. Legacy bindings refer to generation 1. */
  generation?: number;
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
const GUEST_QUEUE_RETRIES = 3;
export const MAX_RUNTIME_EXEC_BUDGET_MS = MAX_GUEST_EXEC_MS + RENEWAL_BUDGET_MS + RESPONSE_BUDGET_MS;

type Token = { value: string; expires: number; renewAt: number };

export function validSandboxId(id: unknown): id is string {
  return typeof id === 'string' && /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.test(id);
}

export function validIdentifier(id: unknown): id is string {
  return typeof id === 'string' && /^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}$/.test(id);
}

export function validGeneration(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value > 0;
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
    const generation: unknown = claims.generation;
    if (claims.cnf?.jkt !== key.thumbprint || claims.sub !== id ||
        !validIdentifier(claims.grant_id) || ('generation' in claims && !validGeneration(generation)) ||
        !Number.isSafeInteger(claims.exp) || claims.exp * 1000 !== expires) throw new Error();
    const renewAt = expires - Math.min(30_000, Math.max(0, (expires - Date.now()) / 10));
    return { grantId: claims.grant_id, generation: generation as number | undefined, token: { value: credential.access_token, expires, renewAt } };
  } catch {
    throw transport.invalid('Credential does not match the sandbox, expiry, or client key');
  }
}

export interface RuntimePlacement {
  binding: RuntimeBinding;
  transport: Transport;
  token?: Token;
}

type Placement = RuntimePlacement & { renewing?: Promise<Token> };
type Refresh = (binding: RuntimeBinding, signal: AbortSignal) => Promise<RuntimePlacement | undefined>;
type RefreshAttempt = { placement: Placement; promise: Promise<boolean>; settled: boolean };

async function waitFor<T>(work: Promise<T>, signal?: AbortSignal): Promise<T> {
  if (!signal) return work;
  let listener: ReturnType<typeof addAbortListener> | undefined;
  try {
    const aborted = new Promise<never>((_, reject) => {
      listener = addAbortListener(signal, () => reject(signal.reason));
    });
    return await Promise.race([work, aborted]);
  } finally {
    listener?.[Symbol.dispose]();
  }
}

function canReconnect(error: PaperplanesError): boolean {
  return error.code === 'sandbox_moved' || error.options.status === 404 || error.options.status === 410
    || (error.code === 'transport_error' && error.options.transport !== 'aborted');
}

export class RuntimeSandbox {
  #placement: Placement;
  readonly #refreshPlacement?: Refresh;
  #refresh?: RefreshAttempt;

  /** @internal Obtain a handle through PaperplanesClient. */
  constructor(binding: RuntimeBinding, transport: Transport, token?: Token, refresh?: Refresh) {
    this.#placement = { binding: { ...binding }, transport, token };
    this.#refreshPlacement = refresh;
  }

  get id(): string {
    return this.#placement.binding.id;
  }

  get origin(): string {
    return this.#placement.binding.origin;
  }

  /** Persist these fields securely to reopen this binding locally in another process. */
  getBinding(): RuntimeBinding {
    return { ...this.#placement.binding };
  }

  exec(request: ExecRequest, options?: RequestOptions): Promise<ExecResult> {
    const requested = request.timeout_ms;
    const guestTimeoutMs = requested !== undefined && Number.isInteger(requested) && requested > 0
      ? Math.min(requested, MAX_GUEST_EXEC_MS) : DEFAULT_GUEST_EXEC_MS;
    return this.#request('POST', 'exec', undefined, JSON.stringify(request), 'application/json',
      (response, transport) => transport.json<ExecResult>(response), options, guestTimeoutMs);
  }

  uploadFile(path: string, contents: Uint8Array, options?: RequestOptions): Promise<void> {
    return this.#request('PUT', 'files', path, Buffer.from(contents), 'application/octet-stream',
      async response => { await response.body?.cancel(); }, options);
  }

  downloadFile(path: string, options?: RequestOptions): Promise<Buffer> {
    return this.#request('GET', 'files', path, undefined, undefined,
      async response => Buffer.from(await response.arrayBuffer()), options);
  }

  async renew(options?: RequestOptions): Promise<void> {
    const deadline = AbortSignal.timeout(RENEWAL_BUDGET_MS);
    const signal = options?.signal ? AbortSignal.any([deadline, options.signal]) : deadline;
    const placement = this.#placement;
    const seen = this.#refresh?.settled ? this.#refresh : undefined;
    try {
      await this.#renew(placement, signal);
    } catch (error) {
      if (!(error instanceof PaperplanesError) || !await this.#reconnect(placement, seen, error, signal)) throw error;
    }
  }

  #url(binding: RuntimeBinding, route: string): URL {
    return new URL(`/data/v1/sandboxes/${binding.id}/${route}`, binding.origin);
  }

  async #renew(placement: Placement, signal: AbortSignal): Promise<Token> {
    signal.throwIfAborted();
    const renewal = placement.renewing ??= this.#renewOnce(placement).finally(() => { placement.renewing = undefined; });
    return waitFor(renewal, signal);
  }

  async #renewOnce(placement: Placement): Promise<Token> {
    const { binding, transport } = placement;
    const signal = AbortSignal.timeout(RENEWAL_BUDGET_MS);
    const body = JSON.stringify({ grant_id: binding.grantId });
    const challenge = await transport.send(this.#url(binding, 'session-challenges'), {
      method: 'POST', headers: { 'Content-Type': 'application/json' }, body, signal,
    });
    if (!challenge.ok) throw await transport.error(challenge);
    const { nonce, expires_at } = await transport.json<{ nonce: string; expires_at: string }>(challenge);
    const expiry = Date.parse(expires_at);
    if (!nonce || challenge.headers.get('dpop-nonce') !== nonce || !Number.isFinite(expiry) || expiry <= Date.now()) {
      throw transport.invalid('Invalid runtime session challenge');
    }
    const url = this.#url(binding, 'sessions');
    const response = await transport.send(url, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', DPoP: await binding.key.proof('POST', binding.origin + url.pathname, undefined, nonce) },
      body,
      signal,
    });
    if (!response.ok) throw await transport.error(response);
    const { grantId, generation, token } = readCredential(
      await transport.json<DataCredential>(response), binding.id, binding.key, transport,
    );
    if (grantId !== binding.grantId || (binding.generation !== undefined && (generation ?? 1) !== binding.generation) || token.expires <= Date.now()) {
      throw transport.invalid('Runtime returned an invalid continuation credential');
    }
    placement.token = token;
    return token;
  }

  async #reconnect(placement: Placement, seen: RefreshAttempt | undefined, failure: PaperplanesError,
                   signal: AbortSignal): Promise<boolean> {
    if (!this.#refreshPlacement || !canReconnect(failure) || signal.aborted) return false;
    if (this.#placement !== placement) return true;
    // Reuse a lookup that began after this operation started, even if it has already settled.
    let attempt = this.#refresh;
    if (attempt?.placement !== placement || (attempt.settled && attempt === seen)) {
      const promise = this.#refreshPlacement(placement.binding, AbortSignal.timeout(RENEWAL_BUDGET_MS)).then(next => {
        if (next) this.#placement = next;
        return next !== undefined;
      }).finally(() => { created.settled = true; });
      const created = { placement, promise, settled: false };
      this.#refresh = attempt = created;
    }
    try {
      return await waitFor(attempt.promise, signal);
    } catch (error) {
      // A failed lookup must not replace a definitive runtime 404/410 with a control outage.
      if (error instanceof PaperplanesError && error.options.plane === 'control' &&
          (error.code !== 'unexpected_response' || (error.options.status ?? 0) >= 400) &&
          (failure.options.status === 404 || (failure.options.status === 410 && failure.code !== 'sandbox_moved'))) {
        return false;
      }
      throw error;
    }
  }

  async #request<T>(
    method: 'GET' | 'POST' | 'PUT', route: string, path: string | undefined, body: string | Buffer | undefined,
    contentType: string | undefined, consume: (response: Response, transport: Transport) => Promise<T>,
    options?: RequestOptions, guestTimeoutMs = 0,
  ): Promise<T> {
    const budget = guestTimeoutMs + RENEWAL_BUDGET_MS + RESPONSE_BUDGET_MS;
    const expires = performance.now() + budget;
    const deadline = AbortSignal.timeout(budget);
    const signal = options?.signal ? AbortSignal.any([deadline, options.signal]) : deadline;
    const seen = this.#refresh?.settled ? this.#refresh : undefined;
    const mutation = method === 'GET' ? undefined : method === 'POST' ? 'exec' : 'uploadFile';
    let nonce: string | undefined;
    let retries = 0;
    let refreshed = false;
    let placement = this.#placement;
    for (;;) {
      signal.throwIfAborted();
      const { binding, transport } = placement;
      let sent = false;
      let status: number | undefined;
      try {
        const now = Date.now();
        const token = placement.token && now < placement.token.renewAt && now + guestTimeoutMs <= placement.token.expires
          ? placement.token : await this.#renew(placement, signal);
        const url = this.#url(binding, route);
        if (path !== undefined) url.searchParams.set('path', path);
        const proof = await binding.key.proof(method, binding.origin + url.pathname, token.value, nonce);
        signal.throwIfAborted();
        sent = true;
        const response = await transport.send(url, {
          method, body, signal,
          headers: {
            Authorization: `DPoP ${token.value}`,
            DPoP: proof,
            ...(contentType ? { 'Content-Type': contentType } : {}),
          },
        });
        status = response.status;
        if (response.ok) return await consume(response, transport);
        const error = await transport.error(response, [token.value]);
        const wait = error.options.retryAfterMs;
        const queueRejection = (status === 429 && error.code === 'guest_queue_full')
          || (status === 503 && error.code === 'guest_queue_timeout');
        if (queueRejection && wait !== undefined && retries < GUEST_QUEUE_RETRIES && performance.now() + wait < expires) {
          retries++;
          sent = false;
          await delay(wait, undefined, { signal });
          nonce = undefined;
          continue;
        }
        const challenge = response.headers.get('dpop-nonce');
        if (status !== 401 || error.code !== 'use_dpop_nonce' || !challenge || nonce !== undefined) throw error;
        nonce = challenge;
      } catch (cause) {
        if (!(cause instanceof PaperplanesError) && !(sent && status !== undefined)) throw cause;
        const error = cause instanceof PaperplanesError ? cause : new PaperplanesError(
          'transport_error', 'Paperplanes request failed', { plane: 'data', status, transport: diagnostic(cause) },
        );
        const uncertain = mutation && sent && error.code === 'transport_error' && error.options.transport !== 'tls';
        let moved: boolean;
        try {
          moved = !refreshed && await this.#reconnect(placement, seen, error, signal);
        } catch (lookupError) {
          if (uncertain) throw new OutcomeUnknownError(mutation, error, lookupError instanceof PaperplanesError ? lookupError : undefined);
          throw lookupError;
        }
        // Only the protocol's authenticated 410 proves the old runtime rejected a mutation before dispatch.
        const rejectedBeforeDispatch = error.options.status === 410 && error.code === 'sandbox_moved';
        if (uncertain || (moved && mutation && sent && !rejectedBeforeDispatch)) {
          throw new OutcomeUnknownError(mutation, error);
        }
        if (!moved) throw error;
        refreshed = true;
        placement = this.#placement;
        nonce = undefined;
      }
    }
  }
}
