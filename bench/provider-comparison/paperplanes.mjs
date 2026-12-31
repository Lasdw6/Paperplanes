import { execFile } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { promisify } from 'node:util';

import { PaperplanesClient } from '@paperplanes/sdk';

const exec = promisify(execFile);
const operations = ['exec', 'files:read', 'files:write'];
const request = () => ({ signal: AbortSignal.timeout(30_000) });

function required(name) {
  const value = process.env[name];
  if (!value) throw new Error('Set ' + name);
  return value;
}

export function paperplanes(config) {
  const origin = required('PAPERPLANES_RUNTIME_ORIGIN');
  const baseUrl = required('PAPERPLANES_BASE_URL');
  if (new URL(baseUrl).hostname === 'api.paperplanes.sh') {
    throw new Error('Use the isolated benchmark control API');
  }
  const caPath = process.env.PAPERPLANES_RUNTIME_CA_FILE;
  const settings = {
    baseUrl,
    runtimeOrigins: { [origin]: caPath ? { ca: readFileSync(caPath) } : {} },
    timeoutMs: 120_000,
  };
  const profile = required('BENCH_PROFILE');
  const control = new PaperplanesClient({ ...settings, apiKey: required('PAPERPLANES_API_KEY') });
  const deletionKey = process.env.PAPERPLANES_DELETE_KEY;
  const cleanup = deletionKey ? new PaperplanesClient({ ...settings, apiKey: deletionKey }) : control;

  async function list() {
    const sandboxes = [];
    let cursor;
    do {
      const page = await cleanup.listSandboxes({ limit: 100, cursor }, request());
      sandboxes.push(...page.items);
      cursor = page.next_cursor ?? undefined;
    } while (cursor);
    return sandboxes.filter(sandbox => ['running', 'stopped'].includes(sandbox.state));
  }

  async function counters() {
    // Read-only host telemetry. Timed operations use the published SDK.
    const { stdout } = await exec(config.sleepObserver, [], { timeout: 8_000, maxBuffer: 64 * 1024 });
    const result = JSON.parse(stdout);
    if (result.status !== 'ready' ||
        !Number.isSafeInteger(result.sleeps) || !Number.isSafeInteger(result.wakes) ||
        !/^[a-f0-9]{32}$/.test(result.epoch ?? '')) {
      throw Object.assign(new Error('Sleep observer is unavailable'), { code: 'observer_unavailable' });
    }
    return { ...result, refusals: result.refusals ?? {} };
  }

  return {
    profile,
    async create(sample, signal) {
      const { sandbox, runtime } = await control.createSandbox({
        profile_id: profile,
        timeout_seconds: config.leaseSeconds,
        placement: { region: config.region, zone: config.zone },
        metadata: { ppbench: config.run, sample },
        access: { operations },
      }, { signal });
      return {
        id: sandbox.id,
        region: sandbox.region,
        run: (argv, timeoutMs, signal = request().signal) =>
          runtime.exec({ argv, timeout_ms: timeoutMs }, { signal }),
        write: (path, bytes) => runtime.uploadFile(path, bytes, request()),
        read: path => runtime.downloadFile(path, request()),
      };
    },
    list,
    destroy: id => cleanup.deleteSandbox(id, request()),
    counters,
    async close() {
      await control.close();
      if (cleanup !== control) await cleanup.close();
    },
  };
}
