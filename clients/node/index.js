import { Headers, Pool, fetch } from 'undici';

export class PaperplanesHttpClient {
  #origin;
  #pool;
  #dispatcher;

  constructor(baseUrl, { connections = 128, maxRequests = 256 } = {}) {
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
    this.#pool = new Pool(this.#origin, {
      connections,
      pipelining: 1,
      keepAliveTimeout: 30_000,
      keepAliveMaxTimeout: 60_000,
      allowH2: true,
      connect: { preferH2: true },
    });
    this.#dispatcher = this.#pool.compose((dispatch) => (request, handler) => {
      if (this.#pool.stats.size >= maxRequests) {
        throw new Error('Paperplanes HTTP request limit reached');
      }
      return dispatch(request, handler);
    });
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
    return fetch(url, { ...options, headers, dispatcher: this.#dispatcher, redirect: 'error' });
  }

  close() {
    return this.#pool.close();
  }
}
