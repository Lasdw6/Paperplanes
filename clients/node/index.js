import { Pool, fetch } from 'undici';

export class PaperplanesHttpClient {
  #origin;
  #pool;

  constructor(baseUrl, { connections = 128 } = {}) {
    const url = new URL(baseUrl);
    const loopback = ['localhost', '127.0.0.1', '[::1]'].includes(url.hostname);
    if (url.protocol !== 'https:' && !(url.protocol === 'http:' && loopback)) {
      throw new TypeError('Use HTTPS or a loopback tunnel for the runtime API');
    }
    if (!Number.isSafeInteger(connections) || connections < 1) {
      throw new RangeError('connections must be a positive integer');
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
  }

  async request(path, options) {
    const url = new URL(path, this.#origin);
    if (url.origin !== this.#origin) {
      throw new TypeError('Request URL must use the runtime API origin');
    }
    return fetch(url, { ...options, dispatcher: this.#pool, redirect: 'error' });
  }

  close() {
    return this.#pool.close();
  }
}
