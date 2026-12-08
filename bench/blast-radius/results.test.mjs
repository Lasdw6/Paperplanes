import assert from 'node:assert/strict';
import test from 'node:test';
import { backpressure, compareWindows, deadReply, leakEvidence, ownedInstances,
  render, windowResult } from './results.mjs';

const event = (operation, duration_ms, ok = true) => ({ operation, duration_ms, ok });
const budget = { failures: 0, p99_ratio: 2 };

test('failed requests stay in the failure budget and leave the latency percentiles', () => {
  const baseline = windowResult([event('exec', 2), event('create', 4), event('delete', 1)]);
  const underLoad = windowResult([event('exec', 3), event('exec', 999, false), event('create', 7)]);
  assert.equal(underLoad.exec.failures, 1);
  assert.equal(underLoad.exec.latency_ms.p99, 3);
  assert.equal(compareWindows(baseline, underLoad, budget, 1).pass, false);
  assert.equal(compareWindows(baseline, underLoad, { ...budget, failures: 1 }, 1).pass, true);
  assert.equal(compareWindows(baseline, underLoad, { ...budget, failures: 1, p99_ratio: 1.6 }, 1).pass, false);
});

test('insufficient observations or a failed canary delete prevent a pass', () => {
  const baseline = windowResult([event('exec', 2), event('create', 3)]);
  assert.equal(compareWindows(baseline, windowResult([]), budget, 1).pass, false);
  assert.equal(compareWindows(baseline, baseline, budget, 2).pass, false);
  assert.equal(compareWindows(baseline, windowResult([
    event('exec', 2), event('create', 3), event('delete', 1, false),
  ]), budget, 1).pass, false);
});

test('only documented overload and VM-death responses count as clear', () => {
  const reply = (status, code, message) => ({ status, body: { error: { code, message } } });
  assert(backpressure(reply(409, 'conflict', 'sandbox guest operation limit reached')));
  assert(backpressure(reply(429, 'guest_queue_full', 'guest operation queue is full')));
  assert(backpressure(reply(503, 'guest_queue_timeout', 'guest operation worker wait expired')));
  assert(!backpressure(reply(409, 'capacity_exceeded', 'sandbox capacity reached')));
  assert(!backpressure(reply(500, 'internal', 'internal server error')));
  assert(deadReply(reply(410, 'sandbox_dead', 'sandbox VM exited')));
  assert(!deadReply(reply(410, 'sandbox_dead', '')));
});

function snapshot() {
  return {
    boot_id: 'boot', services: { node: { pid: 1 }, server: { pid: 2 } },
    sqlite: { active: {}, quick_check: ['ok'] }, node_diagnostics: { instances: [] },
    jails: {}, cgroups: {}, netns: [], taps: {}, namespace_firewalls: {}, mounts: [],
    host_veths: [], host_firewall: [], vm_processes: {}, sandbox_fs: { available_bytes: 10_000 },
  };
}

test('maps the API victim to its physical instance and detects residuals by identity', () => {
  const before = snapshot();
  const live = snapshot();
  const identity = { namespace: 'pp-uuid', host_dev: 'ppv000abc', namespace_ip: '198.18.0.2' };
  live.node_diagnostics.instances = [
    { sandbox_id: 'victim', instance_id: 'physical', internal: false },
    { sandbox_id: 'pool', instance_id: 'warm', internal: true },
  ];
  live.jails.physical = { network: identity };
  const mapped = ownedInstances(live, ['victim', 'pool']);
  assert.deepEqual(mapped, { victim: { ...identity, instance_id: 'physical' } });

  const after = snapshot();
  after.sqlite.active.survivor = { labels: { 'bench.reliability.run': 'run' } };
  assert.deepEqual(leakEvidence(before, after, ['victim'], mapped, 'run',
    new Set(['victim', 'survivor'])).items, []);
  after.sqlite.active.unacknowledged = { labels: { 'bench.reliability.run': 'run' } };
  after.jails.physical = {};
  after.cgroups.physical = [{ pid: 40 }];
  after.taps['pp-uuid'] = true;
  after.namespace_firewalls['pp-uuid'] = ['inet paperplanes'];
  after.netns.push('pp-uuid');
  after.host_firewall.push({ elem: { val: 'ppv000abc' } });
  after.vm_processes[40] = { cgroup: '/paperplanes-vms/physical', args: [] };
  after.services.node.pid = 4;
  assert.deepEqual(leakEvidence(before, after, ['victim'], mapped, 'run',
    new Set(['victim', 'survivor'])).items, [
    'jailer directory victim', 'cgroup victim', 'VMM victim', 'TAP/network namespace victim',
    'pending reservation unacknowledged', 'TAP victim', 'namespace nftables victim',
    'host nftables set element victim', 'surviving jailer or Firecracker PID 40', 'node PID changed',
  ]);
});

test('report keeps an unmeasured scenario and a failed isolation check visible', () => {
  const markdown = render({ run_id: 'test', started_utc: '2026-12-08', config: budget,
    result: 'flag', scenarios: [{ name: 'guest-panic', error: 'setup failed', result: 'incomplete' }],
    isolation: [{ name: 'Host', detail: 'Connected', result: 'flag' }] });
  assert.match(markdown, /guest-panic \| setup failed \| No complete measurement \| incomplete/);
  assert.match(markdown, /Host \| Connected \| flag/);
  assert.match(markdown, /Final host cleanup was not verified/);
});
