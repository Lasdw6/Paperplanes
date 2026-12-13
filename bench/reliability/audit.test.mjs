import assert from 'node:assert/strict';
import test from 'node:test';
import { confirmResourceAudit, observeReconciliation } from './audit.mjs';

const id = 'sandbox';
const active = { [id]: { labels: { 'bench.reliability.run': 'run' }, ready: true } };
const sample = (sqlite = { active }) => ({
  sqlite, node_diagnostics: { instances: [] }, cgroups: {}, jails: {}, mounts: [], host_veths: [], netns: [],
});

function audit(initial, options = {}) {
  return confirmResourceAudit(initial, {
    ids: new Set([id]), networks: {}, owned: { runId: 'run', known: new Set([id]) },
    retirements: [], graceMs: 30_000, sampleMs: 5_000, budgetMs: 60_000,
    ...options,
  });
}

test('a wait stopped by the soak deadline cannot count as the full reconciliation grace', async () => {
  let clock = 25_000;
  const now = () => clock;
  assert.equal(await observeReconciliation(async (at) => { clock = Math.min(at, 40_000); }, 30_000, now), false);
  assert.equal(await observeReconciliation(async (at) => { clock = at; }, 30_000, now), true);
});

test('active and prepared networks are accounted for, but an unknown retired netns and veth leave the audit incomplete', async () => {
  let clock = 0;
  const initial = { ...sample({ active: {} }), netns: ['pp-live', 'pp-ready', 'pp-orphan'],
    host_veths: ['ppvlive', 'ppvready', 'ppvorphan'],
    node_diagnostics: { instances: [], network_ownership: {
      active: [{ namespace: 'pp-live', host_dev: 'ppvlive' }],
      prepared: [{ namespace: 'pp-ready', host_dev: 'ppvready' }],
    } },
  };
  const result = await audit(initial, {
    ids: new Set(), now: () => clock, wait: async (delay) => { clock += delay; }, snapshot: async () => initial,
  });
  assert.equal(result.status, 'incomplete');
  assert.deepEqual(result.unattributed_network, [{ kind: 'netns', name: 'pp-orphan' }, { kind: 'veth', name: 'ppvorphan' }]);
  const owned = { ...initial, netns: initial.netns.slice(0, 2), host_veths: initial.host_veths.slice(0, 2) };
  clock = 0;
  assert.deepEqual(await audit(owned, {
    now: () => clock, wait: async (delay) => { clock += delay; }, snapshot: async () => owned,
  }), { status: 'complete', leaks: [] });
});

test('confirmation observes the grace of a retry that starts after a 25-second DELETE timeout', async () => {
  const vm = { id, lastDeleteStarted: 0, deleting: true };
  let clock = 0;
  const result = await audit(sample(), {
    retirements: [vm], now: () => clock,
    wait: async (delay) => {
      clock += delay;
      if (clock >= 27_000) vm.lastDeleteStarted = 27_000;
      if (clock >= 49_000) vm.deleting = false;
    },
    snapshot: async () => {
      assert.equal(clock, 57_000);
      assert.equal(vm.deleting, false);
      return sample({ active: {} });
    },
  });
  assert.deepEqual(result, { status: 'complete', leaks: [] });
});

test('a retry whose grace exceeds the audit deadline leaves the audit incomplete', async () => {
  let clock = 0;
  const vm = { id, lastDeleteStarted: 0, deleting: true };
  const result = await audit(sample(), {
    retirements: [vm], now: () => clock,
    wait: async (delay) => {
      clock += delay;
      vm.lastDeleteStarted = clock >= 55_000 ? 55_000 : clock >= 27_000 ? 27_000 : 0;
    },
    snapshot: async () => assert.fail('snapshot taken during an unconfirmed DELETE'),
  });
  assert.deepEqual(result, {
    status: 'incomplete', reason: 'retirement reconciliation deadline elapsed', possible_leaks: ['SQLite active ' + id],
  });
});

test('a locked SQLite confirmation keeps the leak finding unresolved', async () => {
  let clock = 0;
  const result = await audit(sample(), {
    now: () => clock, wait: async (delay) => { clock += delay; },
    snapshot: async () => sample({ error: 'database is locked' }),
  });
  assert.deepEqual(result, {
    status: 'incomplete', reason: 'SQLite inventory unavailable', possible_leaks: ['SQLite active ' + id],
  });
});

test('a missing node inventory cannot clear a leak finding', async () => {
  let clock = 0;
  const result = await audit(sample(), {
    now: () => clock, wait: async (delay) => { clock += delay; },
    snapshot: async () => ({ ...sample({ active: {} }), node_diagnostics: null }),
  });
  assert.equal(result.status, 'incomplete');
  assert.equal(result.reason, 'node diagnostics unavailable');
});

test('a reservation remains the same resource when it changes readiness', async () => {
  let clock = 0;
  const initial = sample({ active: { [id]: { ...active[id], ready: false } } });
  const result = await audit(initial, {
    ids: new Set(), owned: { runId: 'run', known: new Set() },
    now: () => clock, wait: async (delay) => { clock += delay; }, snapshot: async () => sample(),
  });
  assert.deepEqual(result, { status: 'complete', leaks: ['unacknowledged create ' + id] });
});

test('a new orphan in the confirmation snapshot leaves the audit incomplete', async () => {
  for (const first of [sample(), sample({ active: {} })]) {
    let clock = 0;
    const result = await audit(first, {
      now: () => clock, wait: async (delay) => { clock += delay; },
      snapshot: async () => ({ ...sample({ active: {} }), jails: { 'new-orphan': {} } }),
    });
    assert.deepEqual(result, { status: 'incomplete', reason: 'new residuals in confirmation snapshot',
      possible_leaks: ['untracked jails new-orphan'] });
  }
});
