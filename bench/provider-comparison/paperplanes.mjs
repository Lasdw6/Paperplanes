import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

export const releaseClient = 'Paperplanes v0.1.0-alpha.27 clients/node';
const clientDigest = '9b0bd69f9669ea2d5ecc56d691f5011f3c53d4e6652f9602cb554a1dd2be3442';
const sandboxId = /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/;

function required(name) {
  const value = process.env[name];
  if (!value) throw new Error('Set ' + name);
  return value;
}

export async function loadReleaseClient(directory) {
  const file = resolve(directory, 'index.js');
  const digest = createHash('sha256').update(readFileSync(file)).digest('hex');
  if (digest !== clientDigest) throw new Error('Expected the released alpha.27 Node client');
  return import(pathToFileURL(file).href);
}

export async function paperplanes(config) {
  const origin = new URL(required('PAPERPLANES_RUNTIME_ORIGIN'));
  const transportAllowed = config.rehearsal
    ? origin.protocol === 'http:' && origin.hostname === '127.0.0.1'
    : origin.protocol === 'https:';
  if (!transportAllowed || origin.username || origin.password || origin.pathname !== '/' ||
      origin.search || origin.hash || ['paperplanes.sh', 'api.paperplanes.sh', 'console.paperplanes.sh'].includes(origin.hostname)) {
    throw new Error('Use the disposable Terraform host’s private HTTPS origin');
  }
  const operate = required('PAPERPLANES_OPERATE_TOKEN');
  const admin = required('PAPERPLANES_ADMIN_TOKEN');
  const profile = config.profile;
  if (process.env.BENCH_PROFILE && process.env.BENCH_PROFILE !== profile) {
    throw new Error('BENCH_PROFILE differs from the requested benchmark variant');
  }
  const { PaperplanesHttpClient } = await loadReleaseClient(required('BENCH_RUNTIME_CLIENT'));
  const client = new PaperplanesHttpClient(origin);
  const sandboxes = '/v0/sandboxes';

  async function request(method, path, options = {}) {
    const { body, type, idempotencyKey, signal = AbortSignal.timeout(30_000) } = options;
    const response = await client.request(path, {
      method, body, signal,
      headers: {
        Authorization: 'Bearer ' + (method === 'DELETE' ? admin : operate),
        ...(type ? { 'Content-Type': type } : {}),
        ...(idempotencyKey ? { 'Idempotency-Key': idempotencyKey } : {}),
      },
    });
    if (response.ok) return response;
    if (method === 'DELETE' && response.status === 404) {
      await response.body?.cancel();
      return response;
    }
    const error = await response.json().catch(() => null);
    throw Object.assign(new Error('Standalone runtime request failed'), {
      status: response.status,
      code: error?.error?.code,
      capacity: error?.error?.details,
    });
  }

  async function json(method, path, payload, options) {
    const requestOptions = payload === undefined ? options : {
      ...options, body: JSON.stringify(payload), type: 'application/json',
    };
    return (await request(method, path, requestOptions)).json();
  }

  return {
    profile,
    async create(sample, signal) {
      const sandbox = await json('POST', sandboxes, {
        profile_id: profile,
        labels: { ppbench: config.run, sample },
      }, { signal, idempotencyKey: config.run + '-' + sample });
      if (!sandboxId.test(sandbox.id)) throw new Error('Runtime returned an invalid sandbox ID');
      const path = sandboxes + '/' + sandbox.id;
      const file = guestPath => path + '/files?' + new URLSearchParams({ path: guestPath });
      const powerState = value => ({
        state: value.power, boot: value.boot, generation: value.generation,
        snapshotBytes: value.snapshot_bytes, pauseMs: value.pause_ms,
      });
      return {
        id: sandbox.id,
        run: (argv, timeoutMs, signal) =>
          json('POST', path + '/exec', { argv, timeout_ms: timeoutMs }, { signal }),
        async write(guestPath, bytes) {
          const response = await request('PUT', file(guestPath), { body: bytes, type: 'application/octet-stream' });
          await response.body?.cancel();
        },
        async read(guestPath) {
          return Buffer.from(await (await request('GET', file(guestPath))).arrayBuffer());
        },
        async sleep() {
          return powerState(await json('POST', path + '/sleep', undefined, { signal: AbortSignal.timeout(70_000) }));
        },
        async power() {
          return powerState(await json('GET', path + '/power'));
        },
      };
    },
    async list() {
      const { items } = await json('GET', sandboxes);
      return items.filter(box => box.state === 'running' || box.state === 'paused')
        .map(box => ({ id: box.id, metadata: box.labels }));
    },
    async destroy(id) {
      if (!sandboxId.test(id)) throw new Error('Refusing to delete an invalid sandbox ID');
      const response = await request('DELETE', sandboxes + '/' + id);
      await response.body?.cancel();
    },
    async health() {
      const { recovery } = await json('GET', '/v0/healthz');
      return {
        sleep: recovery.idle_sleep?.status ?? null,
        idleSleep: recovery.idle_sleep ?? null,
        warm: recovery.warm_pools?.[profile]?.status ?? null,
        reconciliation: recovery.reconciliation?.status ?? null,
      };
    },
    close: () => client.close(),
  };
}
