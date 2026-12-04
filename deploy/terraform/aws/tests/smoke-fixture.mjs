import assert from 'node:assert/strict';
import { createHash, createPublicKey, verify } from 'node:crypto';

const hash = (value) => createHash('sha256').update(value).digest('base64url');
const id = 'c7503192-8eca-4c98-8ff1-df4ea70d0954';
let uploaded;
let createdKey;
let deleted = false;

globalThis.fetch = async (url, options) => {
  if (options.method === 'DELETE') {
    assert.equal(url.href, 'https://api.paperplanes.sh/v1/sandboxes/' + id);
    assert.equal(options.headers.Authorization, 'Bearer fixture-key');
    deleted = true;
    return new Response(null, { status: 204 });
  }
  const [header, payload, sig] = options.headers.DPoP.split('.');
  const protectedHeader = JSON.parse(Buffer.from(header, 'base64url'));
  const claims = JSON.parse(Buffer.from(payload, 'base64url'));
  assert.equal(protectedHeader.typ, 'dpop+jwt');
  assert.equal(claims.htm, options.method);
  assert.equal(claims.htu, url.origin + url.pathname);
  const { crv, kty, x, y } = protectedHeader.jwk;
  const key = createPublicKey({ key: protectedHeader.jwk, format: 'jwk' });
  assert(verify('sha256', Buffer.from(header + '.' + payload),
    { key, dsaEncoding: 'ieee-p1363' }, Buffer.from(sig, 'base64url')));
  const thumbprint = hash(JSON.stringify({ crv, kty, x, y }));
  if (url.hostname === 'api.paperplanes.sh') {
    assert.equal(url.href, 'https://api.paperplanes.sh/v1/sandboxes');
    assert.equal(options.headers.Authorization, 'Bearer fixture-key');
    assert.deepEqual(JSON.parse(options.body).access, {
      operations: ['exec', 'files:read', 'files:write'], key_thumbprint: thumbprint,
    });
    createdKey = thumbprint;
    return Response.json({
      id, state: 'running',
      data: { origin: 'https://runtime.example.com', token_type: 'DPoP', access_token: 'fixture-data-token' },
    }, { status: 201 });
  }
  assert.equal(thumbprint, createdKey);
  assert.equal(options.headers.Authorization, 'DPoP fixture-data-token');
  assert.equal(claims.ath, hash('fixture-data-token'));
  assert.equal(url.origin, 'https://runtime.example.com');
  assert(url.pathname.startsWith('/data/v1/sandboxes/' + id + '/'));
  if (url.pathname.endsWith('/exec')) return Response.json({ exit_code: 0, stdout: 'fixture Linux' });
  assert.equal(url.searchParams.get('path'), '/tmp/paperplanes-hosted-check.txt');
  if (options.method === 'PUT') {
    uploaded = options.body;
    return new Response(null, { status: 204 });
  }
  return new Response(uploaded);
};
process.on('beforeExit', () => assert(deleted, 'The smoke sandbox was not deleted.'));
