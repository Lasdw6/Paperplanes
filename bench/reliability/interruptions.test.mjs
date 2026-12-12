import assert from 'node:assert/strict';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { readHostState, rebootTiming } from './interruptions.mjs';

test('slow platform return is retained separately from runtime and end-to-end recovery', () => {
  assert.deepEqual(rebootTiming(1000, 841_000, 10_000), {
    reset_unix_ms: 1000, platform_return_unix_ms: 841_000, platform_ms: 840_000, end_to_end_ms: 850_000,
  });
  assert.equal(rebootTiming(1000, null).platform_ms, null);
  assert.equal(rebootTiming(1000, 841_000).end_to_end_ms, null);
});

test('host state requires a valid loss claim newer than the latest successful sample', (t) => {
  const directory = mkdtempSync(join(tmpdir(), 'paperplanes-host-state-'));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const path = join(directory, 'state.json');
  const options = { runId: 'test-run', startedUnixMs: 1_000, lastHostReceived: 1_500, now: 2_000 };
  const valid = { run_id: 'test-run', cause: 'spot-reclaim', interrupted_unix_ms: 1_750 };
  assert.equal(readHostState(path, options), undefined);
  assert.throws(() => readHostState(directory, options), /Could not read host state/);
  writeFileSync(path, '{');
  assert.throws(() => readHostState(path, options), /must be a JSON object/);
  for (const state of [null, [], {}, { ...valid, run_id: 'another-run' }, { ...valid, cause: 'spot-notice' },
    { ...valid, notice_status: 'unknown-status' }, ...[999, 2_001, 1_750.5, '1750', null].map((time) =>
      ({ ...valid, interrupted_unix_ms: time }))]) {
    writeFileSync(path, JSON.stringify(state));
    assert.throws(() => readHostState(path, options), /requires the current run ID/);
  }
  for (const time of [1_499, 1_500]) {
    writeFileSync(path, JSON.stringify({ ...valid, interrupted_unix_ms: time }));
    assert.throws(() => readHostState(path, options), /at or before the last successful host sample at 1500/);
  }
  for (const [index, cause] of ['spot-reclaim', 'backstop-termination', 'host-terminated', 'host-stopped'].entries()) {
    const notice = [undefined, 'observed', 'not-observed', 'unknown'][index];
    writeFileSync(path, JSON.stringify({ ...valid, cause, notice_status: notice }));
    assert.deepEqual(readHostState(path, options), { cause, terminal: true, started_unix_ms: 1_750,
      observed_unix_ms: 2_000, elapsed_start_ms: 750, last_host_sample_unix_ms: 1_500,
      notice_status: notice ?? 'unknown' });
  }
  assert.throws(() => readHostState(path, { ...options, lastHostReceived: undefined }), /requires a successful host sample/);
  assert.throws(() => readHostState(path, { ...options, lastHostReceived: 1_800 }),
    /claimed loss at 1750 is at or before the last successful host sample at 1800/);
});
