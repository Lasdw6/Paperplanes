import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { pathToFileURL } from 'node:url';
import { checkNodeLogging, evidenceConfig, evidenceTask, incompleteDax } from './evidence.ts';
import { paperplanesParticipant } from './paperplanes.ts';

const complete = ['prepare', 'cache_clear', 'bun_download', 'bun_unpack', 'clone', 'install', 'typecheck']
  .map((phase) => `BENCH_PHASE\t${phase}\t1\n`).join('') + 'BENCH_DONE\tcommit\n';

test('DAX completeness follows phase markers and explicit failures', () => {
  assert.equal(incompleteDax(complete, ''), false);
  assert.equal(incompleteDax(complete.replace('BENCH_PHASE\tinstall\t1\n', ''), ''), true);
  assert.equal(incompleteDax(complete.replace('BENCH_DONE\tcommit\n', ''), ''), true);
  assert.equal(incompleteDax(complete + 'BENCH_FAIL\ttypecheck\n', ''), true);
  assert.equal(incompleteDax(complete, 'BENCH_ERROR\ttypecheck\n'), true);
});

async function fixture(t, options = {}) {
  const directory = await mkdtemp(join(tmpdir(), 'pp-bench-evidence-'));
  const evidenceDir = join(directory, 'evidence');
  const collector = join(directory, 'collector.sh');
  const marker = join(directory, 'host.json');
  await writeFile(collector, `#!/bin/sh
if [ "$1" = --check-log ]; then
  printf '%s\\n' '{"rust_log":"info,pp_exec_stats=warn","pp_exec_stats":"warn"}'
  exit
fi
${options.hang ? 'exec sleep 60' : `printf '%s\\n' '{"memory.events":"oom_kill 1","memory.peak":"512"}' | tee "${marker}"`}
`, { mode: 0o700 });
  const id = randomUUID();
  let dmesgCalls = 0;
  let creates = 0;
  let deletes = 0;
  let serverError;
  const evidenceFile = join(evidenceDir, id + '.json');
  const server = createServer(async (req, res) => {
    const respond = (reply) => res.writeHead(200, { 'Content-Type': 'application/json' }).end(JSON.stringify(reply));
    try {
      const chunks = [];
      for await (const chunk of req) chunks.push(chunk);
      if (req.method === 'POST' && req.url === '/v0/sandboxes') {
        creates++;
        await readFile(join(evidenceDir, 'environment.json'), 'utf8');
        return respond({ id });
      }
      if (req.method === 'POST' && req.url.endsWith('/exec')) {
        const body = JSON.parse(Buffer.concat(chunks).toString());
        if (body.argv[0] === 'dmesg') {
          dmesgCalls++;
          if (options.hang) return;
          return respond({ exit_code: 0, stdout: 'Out of memory: killed process', stderr: '' });
        }
        return respond({ exit_code: 0, stdout: options.stdout ?? complete, stderr: '', guest_oom_kills: options.oom });
      }
      if (req.method === 'DELETE') {
        deletes++;
        assert.equal(dmesgCalls, options.capture ? 1 : 0);
        if (options.capture) {
          const payload = JSON.parse(await readFile(evidenceFile, 'utf8'));
          assert.equal(payload.guest_oom_kills, options.oom ?? null);
          if (options.hang) {
            assert.ok(payload.guest_dmesg.error);
            assert.ok(payload.host_cgroup.error);
          } else {
            const host = JSON.parse(await readFile(marker, 'utf8'));
            assert.equal(payload.host_cgroup['memory.peak'], host['memory.peak']);
            assert.match(payload.guest_dmesg.stdout, /killed process/);
            assert.equal(payload.guest_exit_code, 0);
          }
        }
        return res.writeHead(options.deleteAlwaysFails || (options.retry && deletes === 1) ? 503 : 204).end();
      }
      res.writeHead(404).end();
    } catch (error) {
      serverError = error;
      res.writeHead(500).end();
    }
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  process.env.PP_BENCH_URL = `http://127.0.0.1:${server.address().port}`;
  process.env.PP_BENCH_OPERATE_TOKEN = 'fixture-operate';
  process.env.PP_BENCH_ADMIN_TOKEN = 'fixture-admin';
  process.env.PP_BENCH_HOST_COLLECTOR = collector;
  process.env.PP_BENCH_EVIDENCE_DIR = evidenceDir;
  t.after(async () => {
    server.closeAllConnections();
    server.close();
    await rm(directory, { recursive: true, force: true });
  });

  return { id, directory, evidenceDir, counts: () => ({ creates, deletes }), async run() {
    const data = {};
    const workload = evidenceTask('dax', async () => {
      const sandbox = await paperplanesParticipant.createCompute().sandbox.create();
      try {
        const result = await sandbox.runCommand('benchmark workload');
        assert.equal(result.exitCode, options.capture ? 1 : 0);
        if (options.oom) assert.match(result.stderr, /reported 2 OOM kills/);
      } finally {
        await sandbox.destroy();
      }
    });
    await workload({ measure: (fields) => Object.assign(data, fields) });
    if (serverError) throw serverError;
    assert.equal(deletes, options.retry ? 2 : 1);
    return data;
  } };
}

test('an ordinary successful DAX attempt records null and skips collection', async (t) => {
  const rig = await fixture(t);
  assert.deepEqual(await rig.run(), { guest_oom_kills: null });
});

test('live logging preflight records the accepted snapshot and rejects off', async (t) => {
  const rig = await fixture(t);
  await checkNodeLogging();
  const snapshot = JSON.parse(await readFile(join(rig.evidenceDir, 'environment.json'), 'utf8'));
  assert.equal(snapshot.pp_exec_stats, 'warn');
  await setLiveLogging({ rust_log: 'pp_exec_stats=off', pp_exec_stats: 'warn' });
  await assert.rejects(checkNodeLogging(), /live node/);
  await setLiveLogging({ rust_log: 'pp_exec_stats=warn,pp_exec_stats=debug', pp_exec_stats: 'warn' });
  await assert.rejects(checkNodeLogging(), /does not match/);
  await setLiveLogging({ rust_log: 'pp_exec_stats=warn,pp_exec_stats=debug', pp_exec_stats: 'debug' });
  await checkNodeLogging();
  assert.equal(JSON.parse(await readFile(join(rig.evidenceDir, 'environment.json'), 'utf8')).pp_exec_stats, 'debug');
});

function setLiveLogging(values) {
  return writeFile(process.env.PP_BENCH_HOST_COLLECTOR, `#!/bin/sh\nprintf '%s\\n' '${JSON.stringify(values)}'\n`, { mode: 0o700 });
}

test('the participant rejects unwrapped tasks and denies a bad live setup before create', async (t) => {
  const rig = await fixture(t);
  assert.throws(() => paperplanesParticipant.createCompute(), /benchmark entrypoint/);
  await setLiveLogging({ rust_log: 'pp_exec_stats=off', pp_exec_stats: 'warn' });
  await assert.rejects(rig.run(), /live node/);
  assert.deepEqual(rig.counts(), { creates: 0, deletes: 0 });
});

test('OOM with exit zero fails, captures before retrying deletion, and reaches latest.json', async (t) => {
  const rig = await fixture(t, { capture: true, oom: 2, retry: true });
  const data = await rig.run();
  const file = pathToFileURL(join(rig.directory, 'latest.json'));
  const config = evidenceConfig({
    onComplete: () => writeFile(file, JSON.stringify({ results: [{ provider: 'paperplanes', iterations: [{ error: 'OOM' }, {}] }] })),
  }, file);
  await config.onComplete({
    participants: [{ participant: 'paperplanes', records: [{ taskIndex: 4 }, { taskIndex: 3, data }] }],
  });
  const latest = JSON.parse(await readFile(file, 'utf8'));
  assert.deepEqual(latest.results[0].iterations.map((row) => row.guest_oom_kills), [2, null]);
});

test('failed output still deletes the sandbox after bounded guest and host capture timeouts', { timeout: 8_000 }, async (t) => {
  const rig = await fixture(t, { capture: true, stdout: 'incomplete', hang: true });
  assert.deepEqual(await rig.run(), { guest_oom_kills: null });
});

test('the final DELETE failure reports the sandbox ID after three attempts', async (t) => {
  const rig = await fixture(t, { deleteAlwaysFails: true });
  const log = t.mock.method(console, 'error', () => {});
  await assert.rejects(rig.run(), /HTTP 503/);
  assert.deepEqual(rig.counts(), { creates: 1, deletes: 3 });
  assert.equal(log.mock.calls.length, 1);
  assert.equal(log.mock.calls[0].arguments[0], `Paperplanes could not delete sandbox ${rig.id} after three attempts:`);
});
