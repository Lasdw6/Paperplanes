import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { delimiter, join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { createHash, randomUUID } from 'node:crypto';

test('a terminal state checkpoints the live window and stops retrying the lost host', {
  skip: process.platform === 'win32', timeout: 30_000,
}, async (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'paperplanes-soak-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const out = join(dir, 'soak');
  const stateFile = join(dir, 'host-state.json');
  const liveFile = join(dir, 'live');
  const density = join(dir, 'density.json');
  const profile = JSON.parse(readFileSync(new URL('../../profiles/agent.json', import.meta.url), 'utf8'));
  const metadata = { host: 'fake-host', services: {}, profile };
  writeFileSync(density, JSON.stringify({ tier: 'agent', completed_at: true, knee: { last_pass: 1 }, host: metadata }));
  writeFileSync(join(dir, 'sudo'), `#!/usr/bin/env node
const fs = require('node:fs');
if (process.argv.at(-1) === 'metadata') console.log(${JSON.stringify(JSON.stringify(metadata))});
else if (fs.existsSync(${JSON.stringify(stateFile)})) process.exit(1);
else {
  const cgroups = fs.existsSync(${JSON.stringify(liveFile)}) ? { [fs.readFileSync(${JSON.stringify(liveFile)}, 'utf8')]: [{}] } : {};
  console.log(JSON.stringify({ boot_id: 'fake-boot', unix_ms: Date.now(), services: {}, jails: {}, cgroups,
    node_diagnostics: { instances: Object.keys(cgroups).map(id => ({ sandbox_id: id, instance_id: id })) }, sqlite: { active: {} } }));
}
`, { mode: 0o755 });

  const canary = randomUUID();
  let creates = 0;
  let deletes = 0;
  const api = createServer(async (request, response) => {
    const reply = (status, data) => response.writeHead(status, { 'Content-Type': 'application/json' }).end(JSON.stringify(data));
    const body = [];
    for await (const chunk of request) body.push(chunk);
    if (request.method === 'GET') return reply(200, { items: [] });
    if (request.method === 'DELETE') {
      deletes++;
      rmSync(liveFile, { force: true });
      return reply(204);
    }
    const data = JSON.parse(Buffer.concat(body));
    if (request.url.endsWith('/exec')) {
      const marker = createHash('sha256').update(data.argv[4]).digest('hex');
      return reply(200, { exit_code: 0, stdout: marker + '  ' + data.argv[5] });
    }
    if (++creates === 1) {
      writeFileSync(liveFile, canary);
      return reply(201, { id: canary, state: 'running', labels: data.labels });
    }
    if (creates === 2) return reply(500, { error: { code: 'runtime_error' } });
    if (creates === 3) {
      const observed = { run_id: data.labels['bench.reliability.run'], cause: 'spot-reclaim',
        interrupted_unix_ms: Date.now() - 20, notice_status: 'observed' };
      writeFileSync(stateFile + '.tmp', JSON.stringify(observed));
      renameSync(stateFile + '.tmp', stateFile);
      return request.socket.destroy();
    }
  });
  api.listen(0, '127.0.0.1');
  t.after(() => { api.closeAllConnections(); api.close(); });
  await once(api, 'listening');
  const run = spawn(process.execPath, [fileURLToPath(new URL('./run.mjs', import.meta.url)), '--local',
    '--host-script', '/fake/host.py', '--density', density, '--seconds', '60', '--out', out,
    '--host-state', stateFile, '--approve-delete-created'], { env: { ...process.env,
    PATH: [dir, process.env.PATH].join(delimiter), PP_BENCH_URL: `http://127.0.0.1:${api.address().port}`,
    PP_BENCH_OPERATE_TOKEN: 'unused-fixture', PP_BENCH_ADMIN_TOKEN: 'unused-fixture',
  } });
  t.after(() => run.kill());
  let stderr = '';
  run.stderr.setEncoding('utf8').on('data', (chunk) => { stderr += chunk; });
  run.stdout.resume();
  const [code] = await once(run, 'close');
  assert.equal(code, 1, stderr);
  assert.equal(stderr, '');
  assert.equal(deletes, 1);
  const report = JSON.parse(readFileSync(join(out, 'report.json'), 'utf8'));
  assert.equal(report.gate.status, 'interrupted');
  assert.equal(report.cleanup_error, undefined);
  assert.equal(report.final_checkpoint, undefined);
  assert.equal(report.slis.all.create.failed, 1);
  const [interruption] = report.host_interruptions;
  assert.equal(interruption.cause, 'spot-reclaim');
  assert.equal(interruption.notice_status, 'observed');
  assert.equal(report.measured_ms, interruption.started_unix_ms - report.started_unix_ms);
  assert.ok(interruption.affected_operations.create >= 1);
  assert.match(readFileSync(join(out, 'summary.md'), 'utf8'), /Host interruptions \(1\)/);
});
