import { createHash, generateKeyPairSync, randomUUID, sign } from 'node:crypto';
import { setTimeout as sleep } from 'node:timers/promises';

const api = new URL('https://api.paperplanes.sh/v1/');
const hash = (value) => createHash('sha256').update(value).digest('base64url');
const encode = (value) => Buffer.from(JSON.stringify(value)).toString('base64url');
const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;

class HostedSandboxClient {
  #keys = generateKeyPairSync('ec', { namedCurve: 'prime256v1' });
  #jwk = this.#keys.publicKey.export({ format: 'jwk' });
  #apiKey;
  #origin;

  constructor(apiKey, expectedOrigin) {
    const url = new URL(expectedOrigin);
    if (url.protocol !== 'https:' || url.origin !== expectedOrigin) {
      throw new Error('Supply the exact HTTPS data origin from the Terraform output.');
    }
    if (!apiKey) throw new Error('Supply the Paperplanes API key on standard input.');
    this.#apiKey = apiKey;
    this.#origin = expectedOrigin;
  }

  #proof(method, url, token, nonce) {
    const header = { typ: 'dpop+jwt', alg: 'ES256', jwk: this.#jwk };
    const claims = {
      jti: randomUUID(), iat: Math.floor(Date.now() / 1000), htm: method,
      htu: url.origin + url.pathname,
      ...(token && { ath: hash(token) }),
      ...(nonce && { nonce }),
    };
    const input = encode(header) + '.' + encode(claims);
    const signature = sign('sha256', Buffer.from(input),
      { key: this.#keys.privateKey, dsaEncoding: 'ieee-p1363' });
    return input + '.' + signature.toString('base64url');
  }

  #control(path, options = {}) {
    const url = new URL(path, api);
    if (url.origin !== api.origin || !url.pathname.startsWith(api.pathname)) {
      throw new Error('The control-plane operation returned an unexpected URL.');
    }
    return this.#request(url, { ...options, authorization: 'Bearer ' + this.#apiKey });
  }

  async #request(url, { method = 'GET', authorization, headers = {}, body, proof = false, token } = {}) {
    let nonce;
    for (let attempt = 0; attempt < 2; attempt += 1) {
      const response = await fetch(url, {
        method, body, redirect: 'error', signal: AbortSignal.timeout(30_000),
        headers: { ...headers, Authorization: authorization,
          ...(proof && { DPoP: this.#proof(method, url, token, nonce) }) },
      });
      if (response.ok) return response;
      const replacementNonce = response.headers.get('DPoP-Nonce');
      if (proof && response.status === 401 && replacementNonce && attempt === 0) {
        await response.body?.cancel();
        nonce = replacementNonce;
        continue;
      }
      const detail = await response.json().catch(() => null);
      throw new Error(method + ' ' + url.pathname + ' returned ' + response.status +
        (typeof detail?.code === 'string' ? ' (' + detail.code + ')' : ''));
    }
  }

  async #wait(response, onOperation) {
    const location = response.headers.get('Location');
    let retry = response.headers.get('Retry-After');
    if (onOperation) onOperation(await response.json());
    else await response.body?.cancel();
    if (!location) throw new Error('The API omitted the operation location.');
    const deadline = Date.now() + 180_000;
    while (Date.now() < deadline) {
      await sleep(Math.min(10, Math.max(1, Number(retry) || 1)) * 1000);
      const poll = await this.#control(location);
      retry = poll.headers.get('Retry-After');
      const operation = await poll.json();
      onOperation?.(operation);
      if (operation.state === 'succeeded') return operation;
      if (operation.state === 'failed') throw new Error('Hosted sandbox operation failed.');
    }
    throw new Error('Operation still pending. Reconcile the original operation before retrying.');
  }

  async create(onCreated) {
    const { crv, kty, x, y } = this.#jwk;
    const key = randomUUID();
    const options = {
      method: 'POST', proof: true,
      headers: { 'Content-Type': 'application/json', 'Idempotency-Key': key },
      body: JSON.stringify({
        profile_id: 'agent', timeout_seconds: 600,
        access: { operations: ['exec', 'files:read', 'files:write'],
          key_thumbprint: hash(JSON.stringify({ crv, kty, x, y })) },
      }),
    };
    console.log('Create idempotency key:', key);
    let id;
    const rememberId = (candidate) => {
      if (typeof candidate !== 'string' || !uuid.test(candidate)) {
        throw new Error('The API omitted a valid sandbox ID.');
      }
      if (id && candidate !== id) throw new Error('The create returned a different sandbox ID.');
      if (!id) {
        id = candidate;
        onCreated(id);
      }
    };
    let response = await this.#control('sandboxes', options);
    if (response.status === 202) {
      await this.#wait(response, (operation) => {
        if ('resource_id' in operation || operation.state === 'succeeded') rememberId(operation.resource_id);
      });
      response = await this.#control('sandboxes', options);
    }
    if (response.status !== 201 && response.status !== 200) {
      throw new Error('Expected a ready sandbox after create.');
    }
    const sandbox = await response.json();
    rememberId(sandbox.id);
    if (sandbox.state !== 'running' || sandbox.data?.origin !== this.#origin ||
        sandbox.data.token_type !== 'DPoP' || !sandbox.data.access_token) {
      throw new Error('The create response did not bind the sandbox to the approved data origin.');
    }
    return sandbox;
  }

  data(sandbox, method, resource, type, body) {
    const url = new URL('/data/v1/sandboxes/' + sandbox.id + '/' + resource, this.#origin);
    const token = sandbox.data.access_token;
    return this.#request(url, {
      method, token, body, proof: true, authorization: 'DPoP ' + token,
      headers: type ? { 'Content-Type': type } : {},
    });
  }

  async delete(id) {
    const response = await this.#control('sandboxes/' + id, { method: 'DELETE' });
    if (response.status === 202) await this.#wait(response);
    else if (response.status !== 204) throw new Error('Sandbox deletion was not confirmed.');
  }
}

let key = '';
for await (const chunk of process.stdin.setEncoding('utf8')) key += chunk;
const [expectedOrigin, approval] = process.argv.slice(2);
if (approval !== '--delete-after-check') {
  throw new Error('Run with the expected data origin and --delete-after-check to approve deleting the test sandbox.');
}
const client = new HostedSandboxClient(key.trim(), expectedOrigin);
let id;
try {
  const sandbox = await client.create((created) => { id = created; });
  console.log('Sandbox ready:', id);
  const command = await client.data(sandbox, 'POST', 'exec', 'application/json',
    JSON.stringify({ argv: ['uname', '-a'], timeout_ms: 5000 }));
  const exec = await command.json();
  if (exec.exit_code !== 0) throw new Error('Guest command failed.');
  console.log(exec.stdout.trim());
  const file = 'files?path=' + encodeURIComponent('/tmp/paperplanes-hosted-check.txt');
  const contents = 'Paperplanes hosted file check\n';
  const uploaded = await client.data(sandbox, 'PUT', file, 'application/octet-stream', contents);
  await uploaded.body?.cancel();
  const downloaded = await client.data(sandbox, 'GET', file);
  if (await downloaded.text() !== contents) throw new Error('Guest file contents did not match.');
  console.log('Verified guest file round trip.');
} finally {
  if (id) {
    await client.delete(id);
    console.log('Deleted test sandbox:', id);
  }
}
