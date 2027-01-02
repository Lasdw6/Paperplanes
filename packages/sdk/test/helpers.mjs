import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash, createPublicKey, generateKeyPairSync, randomUUID, sign, verify } from 'node:crypto';
import { once } from 'node:events';
import { createServer } from 'node:http';
import { createServer as createTlsServer } from 'node:https';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

export const digest = value => createHash('sha256').update(value).digest('base64url');
export const fixture = JSON.parse(await readFile(new URL('./fixtures/control.json', import.meta.url), 'utf8'));

export function keyPair() {
  return generateKeyPairSync('ec', { namedCurve: 'prime256v1' });
}

export function jwt(key, header, payload) {
  const encoded = [header, payload].map(value => Buffer.from(JSON.stringify(value)).toString('base64url')).join('.');
  return `${encoded}.${sign('sha256', Buffer.from(encoded), { key, dsaEncoding: 'ieee-p1363' }).toString('base64url')}`;
}

export function credential(key, header, claims, lifetime = 100) {
  const now = Math.floor(Date.now() / 1000);
  const exp = now + lifetime;
  return {
    token_type: 'DPoP',
    access_token: jwt(key, header, { iat: now, nbf: now, exp, jti: randomUUID(), ...claims }),
    expires_at: new Date(exp * 1000).toISOString(),
  };
}

export function proof(request, url, seen, token, nonce) {
  const [header, payload, signature] = request.headers.dpop.split('.');
  const { alg, typ, jwk } = JSON.parse(Buffer.from(header, 'base64url'));
  const { jti, htu, htm, ath, iat, nonce: actualNonce } = JSON.parse(Buffer.from(payload, 'base64url'));
  assert.equal(alg, 'ES256');
  assert.equal(typ, 'dpop+jwt');
  assert.deepEqual(Object.keys(jwk).sort(), ['crv', 'kty', 'x', 'y']);
  assert(verify('sha256', Buffer.from(`${header}.${payload}`), {
    key: createPublicKey({ key: jwk, format: 'jwk' }), dsaEncoding: 'ieee-p1363',
  }, Buffer.from(signature, 'base64url')));
  assert.equal(htm, request.method);
  assert.equal(htu, url);
  assert.equal(ath, token === undefined ? undefined : digest(token));
  assert.equal(actualNonce, nonce);
  assert(Math.abs(iat - Date.now() / 1000) < 10);
  assert(!seen.has(jti));
  seen.add(jti);
  const { crv, kty, x, y } = jwk;
  return digest(JSON.stringify({ crv, kty, x, y }));
}

export async function jsonBody(request) {
  return JSON.parse((await bytes(request)).toString());
}

export async function bytes(request) {
  const chunks = [];
  for await (const chunk of request) chunks.push(chunk);
  return Buffer.concat(chunks);
}

export function json(response, status, value, headers) {
  response.writeHead(status, { 'Content-Type': 'application/json', ...headers }).end(JSON.stringify(value));
}

export async function listen(t, handler, tls) {
  const server = tls ? createTlsServer(tls) : createServer();
  let assertion;
  server.on('request', (request, response) => {
    Promise.resolve().then(() => handler(request, response)).catch(error => {
      assertion ??= error;
      response.destroy();
    });
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const close = async () => {
    if (server.listening) {
      server.close();
      server.closeAllConnections();
      await once(server, 'close');
    }
    if (assertion) throw assertion;
  };
  t.after(close);
  return { url: `${tls ? 'https' : 'http'}://127.0.0.1:${server.address().port}`, close };
}

export async function tlsFixture(t) {
  const dir = await mkdtemp(join(tmpdir(), 'paperplanes-sdk-tls-'));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const keyPath = join(dir, 'key.pem');
  const certPath = join(dir, 'cert.pem');
  execFileSync(process.env.OPENSSL ?? 'openssl', [
    'req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256', '-nodes',
    '-keyout', keyPath, '-out', certPath, '-days', '1',
    '-subj', '/CN=127.0.0.1', '-addext', 'subjectAltName=IP:127.0.0.1,DNS:extra.runtime.example.com',
  ], { stdio: 'ignore' });
  const [key, cert] = await Promise.all([readFile(keyPath), readFile(certPath)]);
  return { key, cert };
}

export const accountKey = (label, account = 'account-123') => `pp_live_${account}.${label}.fixture-secret`;
