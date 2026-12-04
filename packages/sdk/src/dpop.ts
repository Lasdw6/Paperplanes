import { createHash, createPrivateKey, createPublicKey, randomUUID, webcrypto } from 'node:crypto';

const algorithm = { name: 'ECDSA', namedCurve: 'P-256' };

export function sha256(value: string): string {
  return createHash('sha256').update(value).digest('base64url');
}

function encode(value: object): string {
  return Buffer.from(JSON.stringify(value)).toString('base64url');
}

/** A P-256 binding backed by a non-extractable signer by default. */
export class DpopKey {
  readonly #key: webcrypto.CryptoKey;
  readonly #jwk: { crv: string; kty: string; x: string; y: string };
  readonly #thumbprint: string;

  private constructor(key: webcrypto.CryptoKey, { crv, kty, x, y }: webcrypto.JsonWebKey) {
    if (kty !== 'EC' || crv !== 'P-256' || !x || !y) throw new TypeError('DPoP requires a P-256 private key');
    this.#key = key;
    // RFC 7638 requires lexicographic member order.
    this.#jwk = { crv, kty, x, y };
    this.#thumbprint = sha256(JSON.stringify(this.#jwk));
  }

  get thumbprint(): string {
    return this.#thumbprint;
  }

  static async generate({ extractable = false } = {}): Promise<DpopKey> {
    const { privateKey, publicKey } = await webcrypto.subtle.generateKey(algorithm, extractable, ['sign', 'verify']);
    return new DpopKey(privateKey, await webcrypto.subtle.exportKey('jwk', publicKey));
  }

  static async fromPkcs8(pem: string, { extractable = false } = {}): Promise<DpopKey> {
    const key = createPrivateKey(pem);
    const jwk = createPublicKey(key).export({ format: 'jwk' });
    const der = key.export({ format: 'der', type: 'pkcs8' });
    try {
      return new DpopKey(await webcrypto.subtle.importKey('pkcs8', der, algorithm, extractable, ['sign']), jwk);
    } finally {
      der.fill(0);
    }
  }

  async exportPkcs8(): Promise<string> {
    if (!this.#key.extractable) throw new TypeError('DPoP key was created without export enabled');
    const der = Buffer.from(await webcrypto.subtle.exportKey('pkcs8', this.#key));
    try {
      return `-----BEGIN PRIVATE KEY-----\n${der.toString('base64').match(/.{1,64}/g)?.join('\n')}\n-----END PRIVATE KEY-----\n`;
    } finally {
      der.fill(0);
    }
  }

  async proof(method: string, htu: string, token?: string, nonce?: string): Promise<string> {
    const header = encode({ typ: 'dpop+jwt', alg: 'ES256', jwk: this.#jwk });
    const payload = encode({
      jti: randomUUID(),
      htm: method,
      htu,
      iat: Math.floor(Date.now() / 1000),
      ...(token !== undefined ? { ath: sha256(token) } : {}),
      ...(nonce !== undefined ? { nonce } : {}),
    });
    const content = `${header}.${payload}`;
    const signature = await webcrypto.subtle.sign({ name: 'ECDSA', hash: 'SHA-256' }, this.#key, Buffer.from(content));
    return `${content}.${Buffer.from(signature).toString('base64url')}`;
  }
}
