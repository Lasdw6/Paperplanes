import { Headers, Pool, fetch } from 'undici';

function replayableBody(body) {
  if (typeof body === 'string' || body instanceof URLSearchParams) return Buffer.from(String(body));
  if (body instanceof Blob) return body;
  if (ArrayBuffer.isView(body)) {
    return Buffer.from(new Uint8Array(body.buffer, body.byteOffset, body.byteLength));
  }
  if (body instanceof ArrayBuffer) return Buffer.from(new Uint8Array(body));
}

export class PaperplanesHttpClient {
  #origin;
  #pool;
  #maxRequests;

  constructor(baseUrl, { connections = 128, maxRequests = 256, onGoaway } = {}) {
    const url = new URL(baseUrl);
    const loopback = ['localhost', '127.0.0.1', '[::1]'].includes(url.hostname);
    if (url.protocol !== 'https:' && !(url.protocol === 'http:' && loopback)) {
      throw new TypeError('Use HTTPS or a loopback tunnel for the runtime API');
    }
    if (url.username || url.password) {
      throw new TypeError('Pass runtime credentials in the Authorization header');
    }
    if (!Number.isSafeInteger(connections) || connections < 1) {
      throw new RangeError('connections must be a positive integer');
    }
    if (!Number.isSafeInteger(maxRequests) || maxRequests < 1) {
      throw new RangeError('maxRequests must be a positive integer');
    }
    this.#origin = url.origin;
    this.#maxRequests = maxRequests;
    this.#pool = new Pool(this.#origin, {
      connections,
      pipelining: 1,
      keepAliveTimeout: 30_000,
      keepAliveMaxTimeout: 60_000,
      allowH2: true,
      connect: { preferH2: true },
    });
    if (onGoaway) {
      this.#pool.on('disconnect', (_origin, _targets, error) => {
        const code = /^HTTP\/2: "GOAWAY" frame received with code (\d+)$/.exec(error?.message)?.[1];
        if (code !== undefined) onGoaway(Number(code));
      });
    }
  }

  async request(path, options) {
    const url = new URL(path, this.#origin);
    if (`${url.protocol}//${url.host}` !== this.#origin) {
      throw new TypeError('Request URL must use the runtime API origin');
    }
    const headers = new Headers(options?.headers);
    if (headers.has('host')) {
      throw new TypeError('The runtime API origin determines the Host header');
    }
    const init = { ...options, headers };
    const body = replayableBody(init.body);
    const dispatcher = this.#pool.compose((dispatch) => (request, handler) => {
      if (this.#pool.stats.size >= this.#maxRequests) {
        throw new Error('Paperplanes HTTP request limit reached');
      }
      // Fetch serializes bodies as async iterables. Give Undici the same bytes
      // so its HTTP/2 dispatcher can replay only streams the peer refused.
      // Undici 8.14.1 bounds retries for queued requests when GOAWAY repeats.
      return dispatch(body === undefined ? request : { ...request, body }, handler);
    });
    return fetch(url, { ...init, dispatcher, redirect: 'error' });
  }

  close() {
    return this.#pool.close();
  }
}
