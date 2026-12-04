import {
  createHash, createPrivateKey, createPublicKey, generateKeyPairSync, randomUUID, sign,
  type KeyObject,
} from 'node:crypto';

export function sha256(value: string): string {
  return createHash('sha256').update(value).digest('base64url');
}

function encode(value: object): string {
  return Buffer.from(JSON.stringify(value)).toString('base64url');
}

/** One P-256 key binding. Treat an exported PKCS#8 key as a sandbox credential. */
export class DpopKey {
  readonly #key: KeyObject;
  readonly #jwk: { crv: string; kty: string; x: string; y: string };
  readonly thumbprint: string;

  private constructor(key: KeyObject) {
    const { crv, kty, x, y } = createPublicKey(key).export({ format: 'jwk' });
    if (key.type !== 'private' || kty !== 'EC' || crv !== 'P-256' || !x || !y) {
      throw new TypeError('DPoP requires a P-256 private key');
    }
    this.#key = key;
    // RFC 7638 requires lexicographic member order.
    this.#jwk = { crv, kty, x, y };
    this.thumbprint = sha256(JSON.stringify(this.#jwk));
  }

  static generate(): DpopKey {
    return new DpopKey(generateKeyPairSync('ec', { namedCurve: 'prime256v1' }).privateKey);
  }

  static fromPkcs8(pem: string): DpopKey {
    return new DpopKey(createPrivateKey(pem));
  }

  exportPkcs8(): string {
    return this.#key.export({ format: 'pem', type: 'pkcs8' }).toString();
  }

  proof(method: string, url: URL, token?: string, nonce?: string): string {
    const header = encode({ typ: 'dpop+jwt', alg: 'ES256', jwk: this.#jwk });
    const payload = encode({
      jti: randomUUID(),
      htm: method,
      htu: url.origin + url.pathname,
      iat: Math.floor(Date.now() / 1000),
      ...(token !== undefined ? { ath: sha256(token) } : {}),
      ...(nonce !== undefined ? { nonce } : {}),
    });
    const content = `${header}.${payload}`;
    const signature = sign('sha256', Buffer.from(content), { key: this.#key, dsaEncoding: 'ieee-p1363' });
    return `${content}.${signature.toString('base64url')}`;
  }
}
