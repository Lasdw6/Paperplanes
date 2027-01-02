import './node-version.js';
import { DecoratorHandler, Pool, fetch, type Dispatcher, type RequestInit, type Response } from 'undici';
import type { ConnectionOptions } from 'node:tls';
import { decodeError, diagnostic, PaperplanesError, RequestNotSentError, type Plane, type Redactions } from './errors.js';

export type CertificateAuthority = ConnectionOptions['ca'];

export function canonicalOrigin(value: string, plane: Plane, allowInsecureLoopback = false): string {
  let url: URL;
  try {
    url = new URL(value);
  } catch {
    throw new TypeError('Expected an HTTPS origin');
  }
  const loopback = ['localhost', '127.0.0.1', '[::1]'].includes(url.hostname);
  const allowed = url.protocol === 'https:' || (plane === 'control' && allowInsecureLoopback === true && url.protocol === 'http:' && loopback);
  const exactOrigin = value === url.origin || value === url.origin + '/';
  const enrolledOrigin = plane === 'data' && /^https:\/\/(?:[a-z0-9.-]+|\[[0-9a-f:.]+\])(?::[0-9]{1,5})?\/?$/.test(value);
  if (!allowed || url.username || url.password || (!exactOrigin && !enrolledOrigin)) {
    throw new TypeError('Expected an HTTPS origin');
  }
  return url.origin;
}

/**
 * The listed origin that allows `origin`. A server that starts for peaks has the main server's address with `extra.` in
 * front, so listing `https://host` also allows exactly `https://extra.host` on the same port, with the same CA.
 */
export function pinFor(origin: string, pins: Iterable<string>): string | undefined {
  const listed = [...pins];
  if (listed.includes(origin)) return origin;
  return listed.find(pin => dnsOrigin.test(pin) && origin === pin.replace('https://', 'https://extra.'));
}

// No IP address, no localhost, and no second `extra.` in front.
const dnsOrigin = /^https:\/\/(?!extra\.)(?:[a-z0-9-]+\.)+(?!localhost(?::|$))[a-z][a-z0-9-]*(?::[0-9]+)?$/;

export function retryAfterMs(response: Response): number | undefined {
  const value = response.headers.get('retry-after');
  return value && /^\d+$/.test(value) ? Math.min(Number(value) * 1000, 2_147_483_647) : undefined;
}

function replayableBody(body: RequestInit['body']): Buffer | Blob | undefined {
  if (typeof body === 'string' || body instanceof URLSearchParams) return Buffer.from(String(body));
  if (body instanceof Blob) return body;
  if (ArrayBuffer.isView(body)) {
    return Buffer.from(new Uint8Array(body.buffer, body.byteOffset, body.byteLength));
  }
  if (body instanceof ArrayBuffer) return Buffer.from(new Uint8Array(body));
}

/** Bun adds a custom CA to the public ones instead of trusting only it. */
export function refuseBunCa(ca?: CertificateAuthority): void {
  if (process.versions.bun && ca !== undefined) {
    throw new TypeError('A custom CA is not supported under Bun because Bun would also trust public CAs. Use Node.js 22.19 or newer');
  }
}

export class Transport {
  readonly #pool?: Pool;
  readonly #active = new Set<Promise<void>>();
  #closed = false;

  constructor(readonly origin: string, readonly plane: Plane, ca?: CertificateAuthority, headersTimeout?: number) {
    // Bun replaces undici with a version whose Pool cannot send requests. Use Bun's own fetch there.
    if (process.versions.bun) {
      refuseBunCa(ca);
      return;
    }
    this.#pool = new Pool(origin, {
      connections: 32,
      pipelining: 1,
      allowH2: true,
      headersTimeout,
      connect: { ca, rejectUnauthorized: true },
    });
  }

  async send(url: URL, init: RequestInit): Promise<Response> {
    if (url.origin !== this.origin || url.username || url.password) {
      throw new TypeError('Request URL is outside the configured origin');
    }
    let started = false;
    const track = this.#pool && this.plane === 'data' && (init.method === 'POST' || init.method === 'PUT')
      ? () => { started = true; } : undefined;
    try {
      // Manual mode lets callers distinguish redirects from ambiguous transport failures.
      const response = await (this.#pool ? this.#fetch(this.#pool, url, init, track) : this.#bunFetch(url, init));
      if (response.status >= 300 && response.status < 400) {
        await response.body?.cancel();
        throw this.invalid('Unexpected redirect', response.status);
      }
      return response;
    } catch (cause) {
      if (!init.signal?.aborted && cause instanceof PaperplanesError) throw cause;
      const transport = init.signal?.aborted ? diagnostic(init.signal.reason) : diagnostic(cause);
      // Bun has no dispatch callback. Treat only concrete socket refusal or certificate failure as pre-send.
      const bunConnectFailure = !this.#pool && (transport === 'tls' ||
        (typeof cause === 'object' && cause !== null && 'code' in cause && cause.code === 'ConnectionRefused'));
      const Failure = (track && !started) || bunConnectFailure ? RequestNotSentError : PaperplanesError;
      throw new Failure('transport_error', 'Paperplanes request failed', { plane: this.plane, transport });
    }
  }

  #fetch(pool: Pool, url: URL, init: RequestInit, started?: () => void): Promise<Response> {
    const body = replayableBody(init.body);
    // Undici calls onRequestStart before writing HTTP bytes. Keep the observation across its retries.
    const dispatcher = body === undefined && !started ? pool : pool.compose(dispatch => (request, handler) => {
      if (started) {
        const tracked: Dispatcher.DispatchHandler = new DecoratorHandler(handler);
        const start = tracked.onRequestStart?.bind(tracked);
        if (start) {
          tracked.onRequestStart = (controller, context) => {
            started();
            start(controller, context);
          };
          handler = tracked;
        } else {
          started();
        }
      }
      // The dispatcher accepts Blob at runtime. Its options type omits Blob.
      return dispatch(body === undefined ? request : { ...request, body } as Dispatcher.DispatchOptions, handler);
    });
    return fetch(url, { ...init, dispatcher, redirect: 'manual' });
  }

  async #bunFetch(url: URL, init: RequestInit): Promise<Response> {
    // Bun reuses pooled connections across different TLS settings, so a request could skip certificate checks.
    // A new connection per request keeps them. Bun's five-minute idle limit is shorter than the longest guest
    // command, so it is off. Callers bound requests with signals.
    if (this.#closed) throw new Error('The client is closed');
    const cancelled = new AbortController();
    const signal = init.signal ? AbortSignal.any([init.signal, cancelled.signal]) : cancelled.signal;
    const options = { ...init, signal, redirect: 'manual', tls: { rejectUnauthorized: true }, keepalive: false, timeout: false };
    // Like Undici's Pool, close() waits until each response body is read, cancelled, or aborted.
    let settle!: () => void;
    const active = new Promise<void>(resolve => { settle = resolve; });
    const done = () => { this.#active.delete(active); settle(); };
    this.#active.add(active);
    try {
      const response = await globalThis.fetch(url, options as unknown as globalThis.RequestInit);
      if (!response.body) { done(); return response as unknown as Response; }
      const reader = response.body.getReader();
      if (init.signal?.aborted) done();
      else init.signal?.addEventListener('abort', done, { once: true });
      const finish = () => { init.signal?.removeEventListener('abort', done); done(); };
      const body = new ReadableStream<Uint8Array>({
        async pull(controller) {
          try {
            const chunk = await reader.read();
            if (!chunk.done) return controller.enqueue(chunk.value);
            controller.close();
          } catch (error) { controller.error(error); }
          finish();
        },
        async cancel(reason) {
          // Bun leaves the connection open after a cancel, which can keep the process running.
          try { await reader.cancel(reason); } finally { cancelled.abort(); finish(); }
        },
      });
      const { status, statusText, headers } = response;
      return new globalThis.Response(body, { status, statusText, headers }) as unknown as Response;
    } catch (error) {
      done();
      throw error;
    }
  }

  invalid(message: string, status?: number): PaperplanesError {
    return new PaperplanesError('unexpected_response', message, { plane: this.plane, status });
  }

  async json<T>(response: Response): Promise<T> {
    try {
      return await response.json() as T;
    } catch (cause) {
      if (cause instanceof SyntaxError) throw this.invalid('Expected a JSON response', response.status);
      throw new PaperplanesError('transport_error', 'Paperplanes request failed', {
        plane: this.plane, status: response.status, transport: diagnostic(cause), retryAfterMs: retryAfterMs(response),
      });
    }
  }

  async error(response: Response, redactions?: Redactions): Promise<PaperplanesError> {
    let body: { error?: unknown } | null = null;
    try {
      body = await this.json<{ error?: unknown }>(response);
    } catch (error) {
      if (error instanceof PaperplanesError && error.code === 'transport_error') return error;
    }
    const detail = decodeError(this.plane, this.plane === 'control' ? body?.error : body, redactions);
    return new PaperplanesError(detail.code, detail.message, {
      plane: this.plane,
      status: response.status,
      requestId: detail.request_id,
      details: detail.details,
      retryAfterMs: retryAfterMs(response),
    });
  }

  async close(): Promise<void> {
    if (this.#pool) return this.#pool.close();
    this.#closed = true;
    await Promise.all(this.#active);
  }
}
