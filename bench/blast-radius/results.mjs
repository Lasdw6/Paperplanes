import { latency, leftovers, untrackedResources } from '../reliability/results.mjs';

export const RUN_LABEL = 'bench.reliability.run';
export const MARKER = '/root/.pp-blast-radius-marker';

export function windowResult(events) {
  const result = {};
  for (const operation of ['exec', 'create', 'delete']) {
    const attempts = events.filter((event) => event.operation === operation);
    const passed = attempts.filter(({ ok }) => ok);
    result[operation] = { attempts: attempts.length, failures: attempts.length - passed.length,
      latency_ms: latency(passed.map(({ duration_ms }) => duration_ms)) };
  }
  return result;
}

export function compareWindows(baseline, measured, budgets, coverage) {
  const checks = ['exec', 'create'].map((operation) => {
    const before = baseline[operation];
    const after = measured[operation];
    const ratio = before.latency_ms.p99 > 0 && after.latency_ms.p99 !== null
      ? after.latency_ms.p99 / before.latency_ms.p99 : null;
    return { operation, ratio,
      enough_samples: before.latency_ms.n >= (operation === 'create' ? coverage : 1)
        && after.latency_ms.n >= (operation === 'create' ? coverage : 1),
      within_latency: ratio !== null && ratio <= budgets.p99_ratio,
      within_failures: after.failures <= budgets.failures };
  });
  return { checks, pass: checks.every(({ enough_samples, within_latency, within_failures }) =>
    enough_samples && within_latency && within_failures) && measured.delete.failures === 0 };
}

export function backpressure(reply) {
  const { code, message } = reply.body?.error ?? {};
  return typeof message === 'string' && message.trim().length > 0 && (
    (reply.status === 409 && code === 'conflict' && message === 'sandbox guest operation limit reached')
    || (reply.status === 429 && code === 'guest_queue_full')
    || (reply.status === 503 && code === 'guest_queue_timeout'));
}

export function deadReply(reply) {
  return reply.status === 410 && reply.body?.error?.code === 'sandbox_dead'
    && Boolean(reply.body.error.message?.trim());
}

export function ownedInstances(sample, ids) {
  const mapped = {};
  for (const entry of sample.node_diagnostics.instances) {
    if (entry.internal || !ids.includes(entry.sandbox_id)) continue;
    mapped[entry.sandbox_id] = {
      ...sample.jails[entry.instance_id]?.network, instance_id: entry.instance_id,
    };
  }
  return mapped;
}

export function leakEvidence(before, after, ids, identities, runId, known = new Set(ids)) {
  const items = leftovers(after, ids, identities, { runId, known });
  items.push(...untrackedResources(before, after));
  const hostFirewall = JSON.stringify(after.host_firewall);
  for (const [id, identity] of Object.entries(identities)) {
    const { instance_id: instance, namespace, host_dev: dev, table } = identity;
    if (namespace && after.taps[namespace]) items.push('TAP ' + id);
    if (namespace && after.namespace_firewalls[namespace]?.length) items.push('namespace nftables ' + id);
    if (dev && hostFirewall.includes(JSON.stringify(dev))) items.push('host nftables set element ' + id);
    if (table && after.host_firewall_tables?.includes(table)) items.push('host nftables table ' + id);
    for (const path of after.retained_paths ?? []) {
      if (path.includes(instance) || path.includes(id)) items.push('sandbox disk path ' + path);
    }
    const processes = Object.entries(after.vm_processes).filter(([, value]) =>
      value.cgroup.includes(instance) || value.args.some((arg) => arg.includes(instance)));
    for (const [pid] of processes) items.push('surviving jailer or Firecracker PID ' + pid);
  }
  if (after.sqlite.quick_check?.join() !== 'ok') items.push('SQLite quick_check failed');
  if (after.boot_id !== before.boot_id) items.push('host rebooted');
  for (const [name, service] of Object.entries(before.services)) {
    if (!service?.pid || service.pid !== after.services[name]?.pid) items.push(name + ' PID changed');
  }
  return { items: [...new Set(items)], sandbox_delta_bytes:
    before.sandbox_fs.available_bytes - after.sandbox_fs.available_bytes };
}

export function render(report) {
  const fmt = (number, digits = 2) => number == null ? '—' : number.toFixed(digits);
  const clean = (value) => String(value ?? '—').replace(/\|/g, '\\|').replace(/\r?\n/g, ' ');
  const rows = report.scenarios.map((row) => {
    const checks = row.comparison?.checks ?? [];
    const failures = row.window?.exec.failures;
    const createFailures = row.window?.create.failures;
    const neighbours = row.window
      ? `${failures} exec and ${createFailures} create failures. p99 ${fmt(checks[0]?.ratio)}× exec / ${fmt(checks[1]?.ratio)}× create.`
      : 'No complete measurement';
    const state = row.victim?.final_state;
    const victim = [row.victim?.summary ?? row.error];
    if (state) victim.push(`Final state ${state.body?.state ?? 'unavailable'} (HTTP ${state.status ?? 'unavailable'}).`);
    return `| ${clean(row.name)} | ${clean(victim.filter(Boolean).join(' ') || null)} | ${neighbours} | ${row.result} |`;
  });
  const baseline = report.baseline?.window;
  return [
    '# Paperplanes blast-radius test',
    '',
    '| Scenario | What happened to the victim | Effect on neighbours and new creates | Result |',
    '| --- | --- | --- | --- |',
    ...rows,
    '',
    `Overall result **${report.result}**.`,
    `Run \`${report.run_id}\` started ${report.started_utc} on ${clean(report.host?.host)}.`,
    `The budget was ${report.config.failures} failures per operation and p99 within ${report.config.p99_ratio}× baseline.`,
    ...(baseline ? [
      '',
      '| Baseline operation | Attempts | Failures | p50 (ms) | p99 (ms) |',
      '| --- | ---: | ---: | ---: | ---: |',
      ...['exec', 'create'].map((op) => {
        const row = baseline[op];
        return `| ${op} | ${row.attempts} | ${row.failures} | ${fmt(row.latency_ms.p50)} | ${fmt(row.latency_ms.p99)} |`;
      }),
    ] : []),
    ...(report.isolation ? [
      '',
      '## Isolation probes',
      '',
      '| Probe | Observed | Result |',
      '| --- | --- | --- |',
      ...report.isolation.map(({ name, detail, result }) => `| ${clean(name)} | ${clean(detail)} | ${result} |`),
    ] : []),
    '',
    '## Cleanup and fresh work',
    '',
    '| Scenario | Host leftovers | Time from clean host to successful create (ms) |',
    '| --- | --- | ---: |',
    ...report.scenarios.map((row) =>
      `| ${row.name} | ${clean(row.cleanup?.items.join(', ') || (row.cleanup ? 'None' : 'Unavailable'))} | ${fmt(row.recovery?.create_from_cleanup_ms)} |`),
    '',
    `Final host cleanup ${report.cleanup?.items.join(', ') || (report.cleanup ? 'found no leftovers.' : 'was not verified.')}`,
    ...(report.error ? ['', `Runner error ${clean(report.error)}`] : []),
    '',
  ].join('\n');
}
