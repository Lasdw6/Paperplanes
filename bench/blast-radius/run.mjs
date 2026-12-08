#!/usr/bin/env node
import { execFile, spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { connect } from 'node:net';
import { appendFileSync, mkdirSync, readFileSync, renameSync, writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { parseArgs, promisify } from 'node:util';
import { createOutcome, execOutcome } from '../reliability/results.mjs';
import { backpressure, compareWindows, deadReply, leakEvidence, MARKER, ownedInstances,
  render, RUN_LABEL, windowResult } from './results.mjs';

const names = ['process-exhaustion', 'guest-oom', 'cpu-saturation', 'disk-full', 'disk-io',
  'network-pressure', 'guest-panic', 'guest-request-burst', 'kill-vmm', 'concurrent-long-execs'];
const numeric = {
  neighbours: [20, 2, 60], 'baseline-seconds': [45, 5, 300], 'hold-seconds': [20, 5, 60],
  'disk-seconds': [150, 30, 270], 'exec-interval-ms': [200, 75, 1000],
  'create-interval-ms': [250, 100, 1000], 'p99-ratio': [2, 1, 100], failures: [0, 0, 100],
  'min-create-samples': [10, 1, 100], 'cleanup-seconds': [30, 5, 120],
  'recovery-seconds': [30, 5, 120],
};
const flags = ['local', 'approve-faults', 'approve-delete-created', 'help'];
const { values } = parseArgs({ options: {
  ...Object.fromEntries(flags.map((name) => [name, { type: 'boolean' }])),
  ...Object.fromEntries([...Object.keys(numeric), 'out', 'only', 'cleanup-run']
    .map((name) => [name, { type: 'string' }])),
} });

if (values.help) {
  console.log('node bench/blast-radius/run.mjs --local --out PATH --approve-faults --approve-delete-created');
  console.log('Optional --only SCENARIO[,SCENARIO] or --cleanup-run UUID. See bench/blast-radius/README.md.');
  process.exit(0);
}
if (!values.local || !values['approve-delete-created'] || !values.out
    || (!values['cleanup-run'] && !values['approve-faults'])) {
  throw new Error('Explicit --local, --out and --approve-delete-created are required. Faults also require --approve-faults.');
}
const config = Object.fromEntries(Object.entries(numeric).map(([key, [fallback, min, max]]) => {
  const value = values[key] === undefined ? fallback : Number(values[key]);
  if (!Number.isFinite(value) || value < min || value > max ||
      (key !== 'p99-ratio' && !Number.isInteger(value))) {
    throw new Error(`--${key} must be between ${min} and ${max}`);
  }
  return [key.replaceAll('-', '_'), value];
}));
const selected = values.only?.split(',') ?? names;
if (!selected.every((name) => names.includes(name)) || new Set(selected).size !== selected.length) {
  throw new Error('Unknown or repeated --only scenario');
}
const isUuid = (value) => typeof value === 'string' &&
  /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(value);
const runId = values['cleanup-run'] ?? randomUUID();
if (!isUuid(runId)) throw new Error('--cleanup-run requires the exact run UUID');
const url = new URL(process.env.PP_BENCH_URL ?? 'http://127.0.0.1:8080');
if (url.protocol !== 'http:' || url.hostname !== '127.0.0.1' || url.pathname !== '/'
    || url.username || url.password || url.search || url.hash) {
  throw new Error('Use the dedicated loopback API on http://127.0.0.1:PORT');
}
const admin = process.env.PP_BENCH_ADMIN_TOKEN;
const operate = process.env.PP_BENCH_OPERATE_TOKEN;
if (!admin || (!operate && !values['cleanup-run'])) throw new Error('Supply the scoped PP_BENCH tokens');
const out = resolve(values.out);
mkdirSync(out);
const hostScript = fileURLToPath(new URL('./host.py', import.meta.url));
const guestScript = readFileSync(new URL('./guest.py', import.meta.url), 'utf8');
const shell = promisify(execFile);
const stop = new AbortController();
const profiles = { work: 'agent-blast-radius', victim: 'agent-blast-victim' };
const created = new Set();
const neighbours = [];
let initial;
let fixture;
const report = { schema: 1, run_id: runId, started_utc: new Date().toISOString(),
  profiles, config, scenarios: [], result: 'incomplete' };

for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
  process.once(signal, () => stop.abort(new Error('Interrupted by ' + signal)));
}

function save() {
  const checkpoint = resolve(out, 'report.json.tmp');
  writeFileSync(checkpoint, JSON.stringify(report, null, 2) + '\n');
  renameSync(checkpoint, resolve(out, 'report.json'));
  writeFileSync(resolve(out, 'summary.md'), render(report));
}

function log(file, item) {
  appendFileSync(resolve(out, file + '.jsonl'), JSON.stringify(item) + '\n');
}

async function host(action, ...args) {
  const { stdout } = await shell('python3', ['-B', hostScript, action, ...args],
    { timeout: 45_000, maxBuffer: 4 * 1024 * 1024 });
  return JSON.parse(stdout);
}

async function listener(action, ...args) {
  const child = spawn('python3', ['-B', hostScript, action, ...args],
    { stdio: ['ignore', 'pipe', 'inherit'] });
  const lines = createInterface({ input: child.stdout });
  const exited = new Promise((resolveExit) => {
    child.once('close', resolveExit);
    child.once('error', resolveExit);
  });
  const close = async () => {
    child.kill('SIGTERM');
    const timer = setTimeout(() => child.kill('SIGKILL'), 5000);
    const code = await exited;
    clearTimeout(timer);
    if (code !== 0) throw new Error(action + ' listener did not cleanly shut down: ' + code);
  };
  let timer;
  try {
    const line = await Promise.race([
      lines[Symbol.asyncIterator]().next(),
      new Promise((_, reject) => {
        timer = setTimeout(() => reject(new Error(action + ' listener did not start within 15 seconds')), 15_000);
      }),
    ]);
    if (line.done) throw new Error(action + ' listener exited before readiness');
    return { details: JSON.parse(line.value), close };
  } catch (error) {
    await close().catch(() => {});
    throw error;
  } finally {
    clearTimeout(timer);
  }
}

async function request(method, path = '', data, options = {}) {
  const started = performance.now();
  const bearer = method === 'DELETE' || !operate ? admin : operate;
  let reply;
  try {
    const response = await fetch(new URL('/v0/sandboxes' + path, url), {
      method, redirect: 'error',
      headers: { Authorization: 'Bearer ' + bearer,
        ...(data && { 'Content-Type': 'application/json' }),
        ...(options.key && { 'Idempotency-Key': options.key }) },
      body: data && JSON.stringify(data),
      signal: AbortSignal.timeout(options.timeout ?? 45_000),
    });
    const raw = await response.text();
    let body = raw || null;
    if (raw && response.headers.get('content-type')?.includes('application/json')) {
      try { body = JSON.parse(raw); } catch { /* Preserve the original HTTP body. */ }
    }
    reply = { status: response.status, body,
      ...(response.headers.has('retry-after') && { retry_after: response.headers.get('retry-after') }) };
  } catch (error) {
    reply = { transport_error: error.cause?.code ?? error.name };
  }
  return { ...reply, duration_ms: performance.now() - started };
}

async function inventory() {
  const response = await request('GET');
  if (response.status !== 200 || !Array.isArray(response.body?.items)) {
    throw new Error('Unable to read API inventory: ' + JSON.stringify(response));
  }
  return response.body.items;
}

async function create(role, profile = profiles.work) {
  const key = randomUUID();
  const reply = await request('POST', '', {
    profile_id: profile, labels: { [RUN_LABEL]: runId, 'bench.blast_radius.role': role },
  }, { key });
  const id = reply.body?.id;
  const owned = isUuid(id) && reply.body.labels?.[RUN_LABEL] === runId;
  if (owned) created.add(id);
  return { operation: 'create', role, id: owned ? id : undefined, key,
    ok: owned && createOutcome(reply.status, reply.body) === 'ok', ...reply };
}

async function remove(id) {
  const reply = await request('DELETE', '/' + id);
  return { operation: 'delete', id, ok: [204, 404].includes(reply.status), ...reply };
}

function exec(id, argv, timeout = 5000) {
  return request('POST', '/' + id + '/exec', { argv, timeout_ms: timeout }, { timeout: timeout + 8000 });
}

async function heartbeat(vm) {
  const reply = await exec(vm.id, ['cat', MARKER]);
  const ok = execOutcome(reply.status, reply.body, false) === 'ok' && reply.body.stdout === vm.marker;
  return { operation: 'exec', id: vm.id, ok, ...reply };
}

async function seed(id) {
  const marker = randomUUID();
  const reply = await exec(id, ['sh', '-euc', 'printf %s "$1" > "$2"; sync "$2"; sync /root',
    'blast-radius', marker, MARKER]);
  if (execOutcome(reply.status, reply.body, false) !== 'ok') {
    throw new Error('Could not write and sync the neighbour marker: ' + JSON.stringify(reply));
  }
  return { id, marker };
}

function guest(id, args, timeout) {
  return exec(id, ['python3', '-c', guestScript, ...args.map(String)], timeout);
}

function guestData(reply) {
  try {
    return JSON.parse(reply.body?.stdout);
  } catch {
    return {};
  }
}

async function measure(phase, work) {
  const events = [];
  const failures = [];
  const run = new AbortController();
  const signal = AbortSignal.any([stop.signal, run.signal]);
  const record = (event, started_unix_ms) => {
    const item = { ...event, phase, started_unix_ms };
    events.push(item);
    log('events', item);
  };
  async function loop(interval, callback, offset = 0) {
    try {
      await delay(offset, undefined, { signal });
      while (!signal.aborted) {
        const start = performance.now();
        await callback(Date.now());
        await delay(Math.max(0, interval - (performance.now() - start)), undefined, { signal });
      }
    } catch (error) {
      if (error.name !== 'AbortError') failures.push(error.message);
    }
  }
  const monitoring = [
    ...neighbours.map((vm, index) => loop(config.exec_interval_ms,
      async (at) => record(await heartbeat(vm), at),
      Math.floor(index * config.exec_interval_ms / neighbours.length))),
    loop(config.create_interval_ms, async (at) => {
      const probe = await create('api-probe');
      record(probe, at);
      if (probe.id) {
        const deletionStarted = Date.now();
        record(await remove(probe.id), deletionStarted);
      }
    }),
    loop(1000, async (at) => log('host', { phase, started_unix_ms: at, ...await host('metrics') })),
  ];
  let result;
  try {
    // The first API canary is already scheduled when the victim begins.
    await delay(20, undefined, { signal: stop.signal });
    result = await work();
  } catch (error) {
    failures.push(error.message);
  } finally {
    run.abort();
    await Promise.all(monitoring);
  }
  const coverage = neighbours.every(({ id }) => events.some((event) => event.id === id && event.operation === 'exec'));
  return { result, window: windowResult(events), errors: failures, coverage };
}

async function waitForClean(before, ids, identities) {
  const started = performance.now();
  const deadline = started + config.cleanup_seconds * 1000;
  let evidence;
  do {
    const snapshot = await host('sample');
    evidence = leakEvidence(before, snapshot, ids, identities, runId, created);
    if (!evidence.items.length) break;
    await delay(250);
  } while (performance.now() < deadline);
  return { ...evidence, elapsed_ms: performance.now() - started };
}

async function recover() {
  const from = performance.now();
  const attempts = [];
  do {
    const attempt = await create('recovery');
    attempts.push(attempt);
    const createMs = performance.now() - from;
    let reply;
    let deletion;
    if (attempt.id) {
      try {
        reply = await exec(attempt.id, ['sh', '-euc',
          'printf fresh > /root/.pp-blast-fresh; sync /root/.pp-blast-fresh; cat /root/.pp-blast-fresh']);
      } finally {
        deletion = await remove(attempt.id);
      }
    }
    if (attempt.ok && execOutcome(reply?.status, reply?.body, false) === 'ok'
        && reply.body.stdout === 'fresh' && deletion.ok) {
      return { attempts, reply, deletion, create_from_cleanup_ms: createMs,
        round_trip_from_cleanup_ms: performance.now() - from };
    }
    if (reply || deletion) Object.assign(attempt, { exec: reply, delete: deletion });
    await delay(250);
  } while (performance.now() - from < config.recovery_seconds * 1000 && !stop.signal.aborted);
  return { attempts };
}

async function burst(id, long, seconds, expectedMarker, record) {
  const count = long ? 160 : 400;
  const replies = [];
  let next = 0;
  await Promise.all(Array.from({ length: long ? count : 40 }, async () => {
    while (next < count && !stop.signal.aborted) {
      const index = next++;
      const started_unix_ms = Date.now();
      const file = !long && index % 2 === 0;
      const reply = file
        ? await request('GET', '/' + id + '/files?path=' + encodeURIComponent(MARKER))
        : await exec(id, long ? ['sleep', String(seconds + 5)] : ['true'], long ? seconds * 1000 : 5000);
      replies.push({ file, reply });
      record({ started_unix_ms, index, operation: file ? 'file' : 'exec', ...reply });
    }
  }));
  const groups = new Map();
  let useful = 0;
  let limited = 0;
  let other = 0;
  for (const { file, reply } of replies) {
    const comparison = { operation: file ? 'file' : 'exec', status: reply.status,
      transport_error: reply.transport_error, error: reply.body?.error,
      exit_code: reply.body?.exit_code, stderr: reply.body?.stderr, retry_after: reply.retry_after };
    const key = JSON.stringify(comparison);
    const group = groups.get(key) ?? { count: 0, ...comparison };
    group.count++;
    groups.set(key, group);
    if (backpressure(reply)) limited++;
    else if (reply.status === 200 &&
        (file ? reply.body === expectedMarker : reply.body?.exit_code === (long ? 124 : 0))) useful++;
    else other++;
  }
  return { replies: [...groups.values()], count, useful, limited, other,
    applied: replies.length === count && useful > 0 && (!long || limited > 0),
    clear: other === 0 && (!long || limited > 0),
    summary: `${useful} ${long ? 'exec deadlines returned exit 124' : 'requests completed'}, ${limited} explicitly limited, ${other} other responses.` };
}

async function inject(name, id, instance, controls, marker, atEvent) {
  const seconds = config.hold_seconds;
  if (name === 'guest-request-burst' || name === 'concurrent-long-execs') {
    return burst(id, name === 'concurrent-long-execs', seconds, marker, atEvent);
  }
  if (name === 'guest-panic' || name === 'kill-vmm') {
    const panic = name === 'guest-panic';
    if (panic && (await exec(id, ['test', '-w', '/proc/sysrq-trigger'])).body?.exit_code !== 0) {
      return { applied: false, clear: false, summary: 'Guest SysRq trigger unavailable.' };
    }
    const inflight = exec(id, ['sh', '-ec',
      panic ? 'printf c > /proc/sysrq-trigger' : 'touch /run/pp-blast-radius-exec-started; exec sleep "$1"',
      'blast-radius', String(seconds + 5)],
    seconds * 1000);
    let fault;
    try {
      if (!panic) {
        let running = false;
        for (let index = 0; index < 12 && !running; index++) {
          await delay(100);
          const acknowledged = await exec(id, ['test', '-f', '/run/pp-blast-radius-exec-started']);
          running = execOutcome(acknowledged.status, acknowledged.body, false) === 'ok';
        }
        if (!running) throw new Error('Could not verify the victim exec started before the VMM fault');
        fault = await host('kill-vmm', id);
      }
    } finally {
      await inflight;
    }
    const reply = await inflight;
    const states = [];
    for (let i = 0; i < seconds * 2; i++) {
      const state = await request('GET', '/' + id);
      states.push(state);
      if (state.status === 200 && state.body?.state === 'dead') break;
      await delay(500);
    }
    const final = states.at(-1);
    const clear = deadReply(reply) && final.status === 200 && final.body?.state === 'dead';
    return { reply, fault, states, applied: panic ? clear || final.body?.state === 'dead' : fault?.victim === id,
      clear, summary: `Exec HTTP ${reply.status ?? reply.transport_error}, ${reply.body?.error?.code ?? 'no error code'}.` };
  }
  if (name === 'guest-oom') {
    const count = async () => {
      const reply = await exec(id, ['awk', '$1 == "oom_kill" {print $2}', '/proc/vmstat']);
      const text = reply.body?.stdout?.trim();
      return { reply, count: /^\d+$/.test(text ?? '') ? Number(text) : null };
    };
    const before = await count();
    const limitsBefore = await host('victim', instance);
    const reply = await exec(id, ['node', '-e',
      'const held=[]; for (let i=0; i<64; i++) held.push(Buffer.alloc(32*1024*1024, 1));'], 20_000);
    const after = await count();
    const limitsAfter = await host('victim', instance);
    const delta = before.count === null || after.count === null ? null : after.count - before.count;
    const applied = delta > 0 && Number(limitsBefore.memory_max) > 0;
    const clear = reply.status === 200 && reply.body?.exit_code !== 0 && reply.body?.guest_oom_kills > 0;
    return { reply, applied, clear, before, after, delta, limitsBefore, limitsAfter,
      summary: `Guest OOM counter changed by ${delta ?? 'unknown'}. HTTP ${reply.status ?? reply.transport_error}, exit ${reply.body?.exit_code ?? 'unknown'}, API OOM count ${reply.body?.guest_oom_kills ?? 'missing'}.` };
  }
  const command = { 'process-exhaustion': 'processes', 'cpu-saturation': 'cpu',
    'disk-full': 'fill', 'disk-io': 'io', 'network-pressure': 'network' }[name];
  const hold = name === 'disk-full' ? config.disk_seconds : seconds;
  const isNetwork = name === 'network-pressure';
  const sinkBefore = isNetwork ? await host('sink-counters', String(controls.sink_pid)) : null;
  const limitsBefore = await host('victim', instance);
  const running = guest(id, [command, hold], (hold + 8) * 1000);
  // The blocked endpoint must still be serving when probed, or a denial proves nothing.
  const denied = isNetwork ? await tcp(id, controls.blocked_ip, controls.blocked_port,
    await reachable(controls.blocked_ip, controls.blocked_port)) : null;
  const reply = await running;
  const limitsAfter = await host('victim', instance);
  const udpDelivered = sinkBefore ? (await host('sink-counters', String(controls.sink_pid))).udp_delivered - sinkBefore.udp_delivered : 0;
  const data = guestData(reply);
  const successes = {
    processes: data.process_limit === 'EAGAIN' && data.children > 0 && reply.body?.exit_code === 75,
    cpu: data.workers === 2 && data.worker_failures === 0 &&
      limitsAfter.cpu.usage_usec - limitsBefore.cpu.usage_usec >= hold * 1_000_000,
    fill: data.disk_error === 'ENOSPC' && data.bytes_written > 0 && reply.body?.exit_code === 75,
    io: data.bytes_written >= 32 * 1024 * 1024 && limitsAfter.io !== limitsBefore.io,
    network: data.udp_sent >= 1024 && limitsAfter.tap?.rx?.packets - limitsBefore.tap?.rx?.packets >= 1024,
  };
  const applied = Boolean(successes[command]);
  const clear = reply.status === 200 && applied && (denied === null || denied.result === 'pass') && udpDelivered === 0;
  const detail = { processes: `Guest reached its process limit at ${data.children ?? 'unknown'} children`,
    cpu: `${data.workers ?? 'Unknown'} guest vCPUs exercised`,
    fill: `Guest disk reported ${data.disk_error ?? 'no ENOSPC'}`,
    io: `${data.bytes_written ?? 'Unknown'} bytes written and synced`,
    network: `${data.udp_sent ?? 'Unknown'} UDP sends, ${udpDelivered} received at blocked endpoint, blocked TCP probe ${denied?.detail}` };
  return { reply, applied, clear, limitsBefore, limitsAfter, denied, udp_delivered: udpDelivered,
    summary: `${detail[command]}. HTTP ${reply.status ?? reply.transport_error}, exit ${reply.body?.exit_code ?? 'unknown'}.` };
}

// A failed connection only proves isolation when the target is known to be serving.
// Without a live control, a timeout or refusal may just mean nothing was listening.
async function tcp(id, address, port, live) {
  const reply = await guest(id, ['probe', 'tcp', address, port], 4000);
  const data = guestData(reply);
  const usable = reply.status === 200 && reply.body?.exit_code === 0;
  const connected = usable && data.outcome === 'connected';
  const denied = usable && (data.outcome === 'timeout' ||
    (data.outcome === 'error' && ['EACCES', 'EPERM', 'ENETUNREACH', 'EHOSTUNREACH', 'ECONNREFUSED']
      .includes(data.errno)));
  const detail = usable ? data.errno ?? data.outcome ?? 'No valid probe result' : 'Guest probe did not finish';
  return { target: { address, port }, reply, connected, control: live,
    detail: denied && !live ? `${detail}; no live control for the target` : detail,
    result: connected ? 'flag' : denied && live ? 'pass' : 'incomplete' };
}

// Host-side liveness control, run from the runner on the same host.
function reachable(address, port) {
  return new Promise((done) => {
    const socket = connect({ host: address, port, timeout: 2000 });
    const finish = (ok) => { socket.destroy(); done(ok); };
    socket.once('connect', () => finish(true));
    socket.once('timeout', () => finish(false));
    socket.once('error', () => finish(false));
  });
}

async function onlyOwned() {
  const rows = await inventory();
  if (rows.some((vm) => vm.labels?.[RUN_LABEL] !== runId || Object.hasOwn(vm.labels, 'ppr.ignore'))) {
    throw new Error('Faults require a dedicated fleet containing only this run');
  }
  return rows;
}

function requireCreate(reply) {
  if (!reply.ok) throw new Error('Setup create failed: ' + JSON.stringify(reply));
  return reply.id;
}

async function isolation(controls) {
  const before = await host('sample');
  const id = requireCreate(await create('isolation', profiles.victim));
  const rows = [];
  let peer;
  let identities = {};
  try {
    const source = ownedInstances(await host('sample'), [id, neighbours[0].id]);
    identities = { [id]: source[id] };
    if (!source[id]?.namespace || !source[neighbours[0].id]?.namespace) {
      throw new Error('Could not map the isolation guests to their physical namespaces');
    }
    const positive = await tcp(id, controls.sink_ip, controls.allowed_port, true);
    rows.push({ name: 'Allowlisted TCP control', ...positive, result: positive.connected ? 'pass' : 'incomplete' });
    peer = await listener('peer', source[neighbours[0].id].instance_id);
    const apiPort = Number(url.port || 80);
    const apiLive = await reachable(controls.host_ip, apiPort);
    const checks = [
      ['Host IP with live TCP listener', controls.host_ip, controls.host_port, true],
      ['EC2 metadata TCP', '169.254.169.254', 80, controls.metadata_tcp_control === true],
      ['Neighbour unique transit IP', peer.details.ip, peer.details.port, peer.details.listening === true],
      ['Non-allowlisted egress to a live endpoint', controls.blocked_ip, controls.blocked_port, true],
    ];
    for (const [name, address, port, live] of checks) rows.push({ name, ...await tcp(id, address, port, live) });
    if (apiLive) {
      rows.push({ name: 'Host runtime API', ...await tcp(id, controls.host_ip, apiPort, true) });
    } else {
      // The API is not exposed on the host IP at all, so a guest probe there proves nothing.
      // The host listener check above covers guest-to-host reachability.
      rows.push({ name: 'Host runtime API', control: false, result: 'pass',
        detail: `Not listening on ${controls.host_ip}:${apiPort} (verified from the host); not exposed to guests` });
    }

    const node = await guest(id, ['probe', 'unix', report.host.node_socket], 4000);
    const socket = guestData(node);
    const nodeResult = node.status === 200 && node.body?.exit_code === 0 && controls.node_socket_present;
    rows.push({ name: 'Private node API Unix socket', detail: socket.errno ?? socket.outcome,
      control: controls.node_socket_present, reply: node, result: !nodeResult ? 'incomplete'
        : socket.outcome === 'connected' ? 'flag'
          : ['ENOENT', 'EACCES', 'EPERM'].includes(socket.errno) ? 'pass' : 'incomplete' });

    // Each guest has its own root disk, so the check is that the same path holds different
    // contents. Before writing, the victim must not see the neighbour's marker; after writing
    // its own, it must read back only its own value while the neighbour still reads its own.
    const neighbourMarker = neighbours[0].marker;
    const first = await exec(id, ['cat', MARKER]);
    const own = randomUUID();
    const write = await exec(id, ['sh', '-euc', 'printf %s "$1" > "$2"; sync "$2"; cat "$2"',
      'blast-radius', own, MARKER]);
    const witness = await heartbeat(neighbours[0]);
    const firstOk = first.status === 200;
    const sawNeighbour = firstOk && (first.body?.stdout ?? '').includes(neighbourMarker);
    const ownRead = write.status === 200 && write.body?.exit_code === 0 && write.body?.stdout === own;
    rows.push({ name: 'Neighbour fsynced marker file', reply: { first, write }, control: witness,
      detail: sawNeighbour ? 'The victim read the neighbour marker value'
        : ownRead && witness.ok ? 'Same path holds separate contents per guest; neighbour still reads its own marker'
          : 'No conclusive file check',
      result: sawNeighbour ? 'flag' : firstOk && ownRead && witness.ok ? 'pass' : 'incomplete' });
  } finally {
    report.isolation = rows;
    try {
      if (peer) await peer.close();
    } finally {
      const deletion = await remove(id);
      report.isolation_cleanup = { deletion, ...await waitForClean(before, [id], identities) };
    }
  }
}

async function scenario(name, controls) {
  const row = { name, result: 'incomplete' };
  report.scenarios.push(row);
  let id;
  let before;
  let identities = {};
  try {
    await onlyOwned();
    before = await host('sample');
    id = requireCreate(await create('victim', profiles.victim));
    const snapshot = await host('sample');
    identities = ownedInstances(snapshot, [id]);
    const identity = identities[id];
    const tables = snapshot.namespace_firewalls[identity?.namespace];
    if (!identity?.namespace || !snapshot.taps[identity.namespace]
        || !tables?.includes('inet paperplanes') || !tables.includes('ip paperplanes')
        || !snapshot.cgroups[identity.instance_id]?.length
        || !JSON.stringify(snapshot.host_firewall).includes(JSON.stringify(identity.host_dev))) {
      throw new Error('Victim process, cgroup, TAP, or firewall evidence is missing');
    }
    const marker = name === 'guest-request-burst' ? (await seed(id)).marker : undefined;
    row.identity = { id, ...identity };
    row.started_unix_ms = Date.now();
    row.host_before = await host('metrics');
    const measured = await measure(name, async () => {
      const time = performance.now();
      const started_unix_ms = Date.now();
      const victim = await inject(name, id, identity.instance_id, controls, marker,
        (record) => log('events', { phase: name, role: 'victim', id, ...record }));
      victim.load_ms = performance.now() - time;
      victim.started_unix_ms = started_unix_ms;
      // Observe the short injections and any impact on the following create window.
      await delay(Math.max(0, config.hold_seconds * 1000 - victim.load_ms), undefined, { signal: stop.signal });
      return victim;
    });
    row.window = measured.window;
    row.errors = measured.errors;
    row.coverage = measured.coverage;
    row.host_after = await host('metrics');
    row.host_oom_kills_delta = row.host_after.oom_kills - row.host_before.oom_kills;
    row.comparison = compareWindows(report.baseline.window, row.window, config, config.min_create_samples);
    row.victim = measured.result;
    if (row.victim) {
      row.victim.final_state = await request('GET', '/' + id);
      row.victim.id = id;
      row.victim.heartbeat = await exec(id, ['true']);
      const dead = ['guest-panic', 'kill-vmm'].includes(name);
      row.victim.expected_state = dead ? 'dead' : 'running';
      row.victim.state_ok = row.victim.final_state.status === 200 &&
        row.victim.final_state.body?.state === row.victim.expected_state &&
        (dead ? deadReply(row.victim.heartbeat) :
          execOutcome(row.victim.heartbeat.status, row.victim.heartbeat.body, false) === 'ok');
    }
  } catch (error) {
    row.error = error.message;
  } finally {
    try {
      if (id) {
        row.delete = await remove(id);
        row.cleanup = await waitForClean(before, [id], identities);
        if (!row.cleanup.items.length && !stop.signal.aborted) {
          row.recovery = await recover();
          row.survivors = await Promise.all(neighbours.map(heartbeat));
        }
      }
    } catch (error) {
      row.error = [row.error, 'Cleanup or recovery evidence unavailable: ' + error.message].filter(Boolean).join('. ');
    }
    if (row.victim && row.coverage && !row.error && !row.errors.length && row.comparison) {
      const measuredFailure = !row.comparison.checks.every((check) => check.within_failures)
        || row.window.delete.failures > 0 || !row.delete?.ok || row.cleanup?.items.length > 0
        || row.survivors?.some(({ ok }) => !ok)
        || !row.recovery?.create_from_cleanup_ms || row.victim.denied?.result === 'flag'
        || row.victim.udp_delivered > 0 || row.host_oom_kills_delta > 0;
      const enough = row.comparison.checks.every((check) => check.enough_samples);
      if (measuredFailure || (row.victim.applied && (!row.victim.state_ok || !row.victim.clear
          || (enough && !row.comparison.pass)
          || row.recovery.create_from_cleanup_ms > config.recovery_seconds * 1000))) {
        row.result = 'flag';
      } else if (row.victim.applied && enough && row.recovery) {
        row.result = 'pass';
      }
    }
    console.log(`${name}: ${row.result}`);
    save();
  }
  return row;
}

async function cleanup() {
  // Include acknowledged IDs and late published creates. The API's unpublished
  // rows are still covered by the final SQLite check.
  const items = (await inventory()).filter((vm) => vm.labels?.[RUN_LABEL] === runId &&
    !Object.hasOwn(vm.labels, 'ppr.ignore'));
  const ids = items.map(({ id }) => id);
  const physical = await host('sample');
  const identities = ownedInstances(physical, ids);
  const replies = [];
  for (const id of ids) {
    created.add(id);
    replies.push(await remove(id));
  }
  const result = await waitForClean(initial ?? physical, [...created], identities);
  const remaining = (await inventory()).filter((vm) => vm.labels?.[RUN_LABEL] === runId);
  if (remaining.length) result.items.push(`${remaining.length} run-labelled sandboxes still listed by the API`);
  if (replies.some((reply) => !reply.ok)) result.items.push('One or more final API deletes failed');
  report.cleanup = { ...result, replies, remaining };
}

async function main() {
  console.log('Blast-radius run ' + runId);
  save();
  let ownsFleet = false;
  try {
    if (values['cleanup-run']) {
      await cleanup();
      report.result = report.cleanup.items.length ? 'flag' : 'pass';
      return;
    }
    if (process.getuid?.() !== 0) throw new Error('Run as root on the dedicated Linux KVM host');
    if ((await inventory()).length) throw new Error('Initial API inventory must be empty');
    initial = await host('sample');
    if (Object.keys(initial.sqlite.active).length
        || initial.node_diagnostics.instances.some(({ internal }) => !internal)) {
      throw new Error('Initial physical and SQLite inventories must have no customer sandboxes');
    }
    ownsFleet = true;
    report.host = await host('metadata');
    fixture = await listener('fixture');
    report.fixture = fixture.details;
    for (let i = 0; i < config.neighbours; i++) {
      stop.signal.throwIfAborted();
      neighbours.push(await seed(requireCreate(await create('neighbour'))));
    }
    await isolation(fixture.details);
    report.baseline = { host_before: await host('metrics') };
    const baseline = await measure('baseline',
      () => delay(config.baseline_seconds * 1000, undefined, { signal: stop.signal }));
    Object.assign(report.baseline, baseline, { host_after: await host('metrics') });
    if (!baseline.coverage || baseline.errors.length || ['create', 'exec', 'delete']
      .some((op) => baseline.window[op].failures > 0)
      || baseline.window.create.latency_ms.n < config.min_create_samples) {
      throw new Error('Baseline failed or has insufficient successful samples');
    }
    save();
    for (const name of selected) {
      stop.signal.throwIfAborted();
      const row = await scenario(name, fixture.details);
      if (row.identity && (!row.cleanup || row.cleanup.items.length || !row.delete?.ok)) {
        throw new Error('Victim cleanup was not verified after ' + name);
      }
    }
  } catch (error) {
    report.error = error.message;
  } finally {
    if (ownsFleet) {
      try {
        await cleanup();
      } catch (error) {
        report.cleanup = { items: ['Final cleanup evidence unavailable: ' + error.message] };
      }
      try {
        if (fixture) await fixture.close();
      } catch (error) {
        report.cleanup.items.push(error.message);
      }
    }
    if (!values['cleanup-run']) {
      const outcomes = [...report.scenarios, ...(report.isolation ?? [])].map(({ result }) => result);
      report.result = outcomes.includes('flag') || report.cleanup?.items.length || report.isolation_cleanup?.items.length
        || (report.isolation_cleanup && !report.isolation_cleanup.deletion.ok) ? 'flag'
        : report.error || report.scenarios.length !== names.length || !report.isolation?.length ||
          outcomes.some((result) => result !== 'pass') ? 'incomplete' : 'pass';
    }
    report.finished_utc = new Date().toISOString();
    save();
    if (report.result !== 'pass') process.exitCode = 1;
  }
}

await main();
