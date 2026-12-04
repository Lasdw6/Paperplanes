import { Pool, fetch, type RequestInit, type Response } from 'undici';
import type { ConnectionOptions } from 'node:tls';
import { CONTROL_ERROR_CODES, DATA_ERROR_CODES, PaperplanesError, type ErrorCode, type ErrorDetail } from './errors.js';

export type CertificateAuthority = ConnectionOptions['ca'];
type Plane = 'control' | 'data';

export function canonicalOrigin(value: string, plane: Plane): string {
  const url = new URL(value);
  const loopback = ['localhost', '127.0.0.1', '[::1]'].includes(url.hostname);
  const allowed = url.protocol === 'https:' || (plane === 'control' && url.protocol === 'http:' && loopback);
  const exactOrigin = value === url.origin || value === url.origin + '/';
  const enrolledOrigin = plane === 'data' && /^https:\/\/[a-z0-9.-]+(?::[0-9]{1,5})?\/?$/.test(value);
  if (!allowed || url.username || url.password || (!exactOrigin && !enrolledOrigin)) {
    throw new TypeError('Expected an HTTPS origin or a loopback HTTP control endpoint');
  }
  return url.origin;
}

export function retryAfterMs(response: Response): number | undefined {
  const value = response.headers.get('retry-after');
  return value && /^\d+$/.test(value) ? Math.min(Number(value) * 1000, 2_147_483_647) : undefined;
}

export class Transport {
  readonly #pool: Pool;

  constructor(readonly origin: string, readonly plane: Plane, ca?: CertificateAuthority) {
    this.#pool = new Pool(origin, {
      connections: 32,
      pipelining: 1,
      allowH2: true,
      connect: { ca },
    });
  }

  async send(url: URL, init: RequestInit): Promise<Response> {
    if (url.origin !== this.origin || url.username || url.password) {
      throw new TypeError('Request URL is outside the configured origin');
    }
    try {
      // Manual mode lets callers distinguish redirects from ambiguous transport failures.
      const response = await fetch(url, { ...init, dispatcher: this.#pool, redirect: 'manual' });
      if (response.status >= 300 && response.status < 400) {
        await response.body?.cancel();
        throw this.invalid('Unexpected redirect', response.status);
      }
      return response;
    } catch (cause) {
      init.signal?.throwIfAborted();
      if (cause instanceof PaperplanesError) throw cause;
      throw new PaperplanesError('transport_error', 'Paperplanes request failed', { plane: this.plane, cause });
    }
  }

  invalid(message: string, status?: number): PaperplanesError {
    return new PaperplanesError('unexpected_response', message, { plane: this.plane, status });
  }

  async json<T>(response: Response): Promise<T> {
    try {
      return await response.json() as T;
    } catch {
      throw this.invalid('Expected a JSON response', response.status);
    }
  }

  async error(response: Response): Promise<PaperplanesError> {
    const body = await response.json().catch(() => null) as { error?: Partial<ErrorDetail> } | Partial<ErrorDetail> | null;
    const detail = this.plane === 'control' ? (body as { error?: Partial<ErrorDetail> } | null)?.error : body as Partial<ErrorDetail> | null;
    const codes: readonly string[] = this.plane === 'control' ? CONTROL_ERROR_CODES : DATA_ERROR_CODES;
    const known = typeof detail?.code === 'string' && codes.includes(detail.code);
    return new PaperplanesError(
      known ? detail.code as ErrorCode : 'unexpected_response',
      known && typeof detail.message === 'string' ? detail.message : `Unexpected HTTP response (${response.status})`,
      {
        plane: this.plane,
        status: response.status,
        requestId: detail?.request_id,
        details: detail?.details,
        retryAfterMs: retryAfterMs(response),
      },
    );
  }

  close(): Promise<void> {
    return this.#pool.close();
  }
}
