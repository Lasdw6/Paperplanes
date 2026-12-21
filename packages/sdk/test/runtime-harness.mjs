import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { request } from 'node:http';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { jwt, keyPair, listen, tlsFixture } from './helpers.mjs';

async function reservePorts() {
  const servers = [createServer(), createServer(), createServer()];
  await Promise.all(servers.map(server => once(server.listen(0, '127.0.0.1'), 'listening')));
  const ports = servers.map(server => server.address().port);
  await Promise.all(servers.map(server => new Promise(resolve => server.close(resolve))));
  return ports;
}

export async function startRuntime(t, { binary, fake = true }) {
  const dir = await mkdtemp(join(tmpdir(), 'paperplanes-sdk-runtime-'));
  const tls = await tlsFixture(t);
  const root = keyPair();
  const signer = keyPair();
  const localSigner = keyPair();
  const [standalonePort, managementPort, dataPort] = await reservePorts();
  const data = await listen(t, (req, res) => new Promise((resolve, reject) => {
    assert(!req.headers.authorization?.startsWith('Bearer '), 'account key reached the runtime');
    const upstream = request({
      hostname: '127.0.0.1', port: dataPort, method: req.method, path: req.url, headers: req.headers,
    }, reply => {
      res.writeHead(reply.statusCode, reply.headers);
      reply.pipe(res);
      reply.once('end', resolve);
      reply.once('error', reject);
    });
    upstream.once('error', reject);
    req.pipe(upstream);
  }), tls);

  const enrollment = { account_id: 'sdk-test', host_id: 'local-host' };
  const rootId = 'test-trust-root';
  const signerId = 'test-bootstrap-signer';
  const issuer = 'https://sdk-control.example.invalid';
  const credentials = ['standalone', 'lifecycle', 'customer-delete', 'trust-admin', 'local-operator'];
  for (const token of credentials) {
    const hash = createHash('sha256').update(token).digest('hex');
    await writeFile(join(dir, token + '.json'), JSON.stringify([{ scope: 'admin', sha256: hash }]));
  }
  await writeFile(join(dir, 'session.pkcs8'), localSigner.privateKey.export({ format: 'der', type: 'pkcs8' }));
  const config = join(dir, 'hosted.json');
  await writeFile(config, JSON.stringify({
    management_bind: `127.0.0.1:${managementPort}`,
    data_bind: `127.0.0.1:${dataPort}`,
    enrollment: {
      ...enrollment, data_origin: data.url, trust_root_id: rootId,
      profiles: { agent: { revision: 'rev-1', lease: { default_seconds: 60, maximum_seconds: 300 } } },
    },
    bootstrap_issuer: issuer,
    root_public_jwk: root.publicKey.export({ format: 'jwk' }),
    session_issuer: data.url,
    session_kid: 'test-local-signer',
    session_key_file: 'session.pkcs8',
    lifecycle_token_file: 'lifecycle.json',
    customer_delete_token_file: 'customer-delete.json',
    trust_admin_token_file: 'trust-admin.json',
    local_operator_token_file: 'local-operator.json',
  }));
  const child = spawn(binary, [
    'server', ...(fake ? ['--fake'] : [
      '--profiles-dir', process.env.PP_SDK_PROFILES_DIR ?? '/etc/paperplanes/profiles',
      '--node-socket', process.env.PP_SDK_NODE_SOCKET ?? '/run/paperplanes-node.sock',
      '--node-token-file', process.env.PP_SDK_NODE_TOKEN_FILE ?? '/etc/paperplanes/node.token',
    ]),
    '--bind', `127.0.0.1:${standalonePort}`, '--database', join(dir, 'runtime.sqlite3'),
    '--token-file', join(dir, 'standalone.json'), '--hosted-config', config,
  ], { stdio: ['ignore', 'pipe', 'pipe'] });
  let logs = '';
  child.stdout.on('data', chunk => { logs += chunk; });
  child.stderr.on('data', chunk => { logs += chunk; });
  const stopped = once(child, 'close');
  // Stop the child before removing its SQLite files.
  t.after(async () => {
    child.kill();
    await stopped;
    await rm(dir, { recursive: true, force: true });
  });
  const health = `http://127.0.0.1:${standalonePort}/healthz`;
  let ready = false;
  for (let i = 0; i < 100 && child.exitCode === null; ++i) {
    try {
      const response = await fetch(health, { signal: AbortSignal.timeout(200) });
      await response.body?.cancel();
      if (response.ok) { ready = true; break; }
    } catch {
      // The listener may not have bound yet.
    }
    await delay(50);
  }
  assert(ready, logs);
  const runtime = async (path, method, token, body) => {
    const response = await fetch(`http://127.0.0.1:${managementPort}/hosted/v1/${path}`, {
      method, body: JSON.stringify(body), signal: AbortSignal.timeout(30_000),
      headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${token}` },
    });
    if (response.status === 404 && path === 'sandboxes/get') return null;
    assert.equal(response.status, 200, await (response.ok ? '' : response.text()));
    return response.json();
  };
  const signedSet = jwt(root.privateKey, { typ: 'pp-signers+jwt', alg: 'ES256', kid: rootId }, {
    account_id: enrollment.account_id, root_id: rootId, version: 1,
    signers: [{ kid: signerId, public_jwk: signer.publicKey.export({ format: 'jwk' }) }],
  });
  assert.equal((await runtime('signer-set', 'PUT', 'trust-admin', { ...enrollment, signed_set: signedSet })).version, 1);

  return { runtime, data, enrollment, issuer, signer, signerId, tls };
}
