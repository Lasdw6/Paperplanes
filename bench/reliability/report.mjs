import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { parseArgs } from 'node:util';
import { scenarios } from './results.mjs';

const { values: options } = parseArgs({ options: {
  version: { type: 'string' }, component: { type: 'string', default: 'runtime' },
  soak: { type: 'string' }, lease: { type: 'string' }, metadata: { type: 'string' },
  availability: { type: 'string' },
  'fault-retry': { type: 'string', multiple: true },
  'output-dir': { type: 'string', default: 'docs/reliability' }, help: { type: 'boolean' },
} });
const usage = 'node bench/reliability/report.mjs --version vX.Y.Z [--component runtime|pilot] ' +
  '--soak report.json --lease lease.json --metadata release.json [--availability fleet.json] ' +
  '[--fault-retry report.json] [--output-dir docs/reliability]';
if (options.help) {
  console.log(usage);
  process.exit(0);
}
if (!/^v\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(options.version) ||
    !['runtime', 'pilot'].includes(options.component) || !options.soak || !options.metadata) throw new Error(usage);

const read = (file) => JSON.parse(readFileSync(file, 'utf8'));
const soak = read(options.soak);
const lease = options.lease ? read(options.lease) : undefined;
const metadata = read(options.metadata);
const availability = options.availability ? read(options.availability) : undefined;
const repeats = (options['fault-retry'] ?? []).map(read);
const subject = metadata[options.component];
if (subject?.version !== options.version) throw new Error('Tested component version must match the report filename');
if (!soak.run_id || !Array.isArray(soak.faults) || !Number.isFinite(soak.measured_ms)) {
  throw new Error('Expected a reliability harness report.json');
}
if (lease && (!lease.run_id || !Array.isArray(lease.results))) throw new Error('Expected a hosted lease report');

const faultExpectations = {
  'kill-node': 'Reclaim lost guests and restore warm capacity',
  'kill-server': 'Keep existing guests and marker data across the crash',
  'kill-vmm': 'Lose only the selected guest and reclaim its resources',
  'restart-node': 'Reclaim old guests and restore warm capacity',
  'restart-server': 'Preserve existing guests and marker data',
  'restart-pilot': 'Replace Pilot and reconnect while existing guests serve locally',
  'pilot-loss': 'Confirm the gateway connection drops while local create and existing guest operations continue',
  'near-full-sandboxes': 'Reject new creates and preserve existing guest work below the disk reserve',
  'host-memory-pressure': 'Preserve existing guests below the memory reserve without a host OOM kill',
  'guest-oom': 'Kill the guest workload and keep the same guest serving',
  'clock-skew': 'Preserve guest work through host wall-clock skew and restore the clock',
  'crash-host': 'Start a new boot, verify fsynced disks offline, reclaim old guests, and recover',
  reboot: 'Verify the boot changed, reclaim old guests, and restore the warm pool',
  'full-sandboxes': 'Confirm ENOSPC, reject admission, and preserve existing guests',
  'full-state': 'Keep SQLite consistent and preserve existing guest work',
  'sqlite-read-only': 'Refuse writes safely and preserve existing guest work',
  'sqlite-fsync': 'Refuse writes safely and preserve existing guest work after a verified I/O fault',
  'runner-loss': 'Preserve work over the independent data path and restore runner access',
  'spot-notice': 'Observe the interruption notice and report drain behavior',
  upgrade: 'Exercise the published installer and verify service and catalog recovery',
};
const requiredFaults = ['kill-server', 'restart-server', 'restart-pilot', 'pilot-loss', 'near-full-sandboxes',
  'host-memory-pressure', 'guest-oom', 'clock-skew', 'crash-host'];
const runtimeHash = soak.host?.services?.['paperplanes-server']?.sha256;
const byFault = new Map();
const runIds = new Set();
for (const report of [soak, ...repeats]) {
  if (!report.run_id || runIds.has(report.run_id) || !Array.isArray(report.faults) ||
      (report !== soak && (!runtimeHash || report.host?.services?.['paperplanes-server']?.sha256 !== runtimeHash ||
        report.host?.host !== soak.host?.host || report.host?.kernel !== soak.host?.kernel))) {
    throw new Error('Fault repeats must be distinct runs on the same host and runtime build');
  }
  runIds.add(report.run_id);
  for (const fault of report.faults) {
    if (!Object.hasOwn(scenarios, fault.name)) throw new Error('Unknown scenario: ' + fault.name);
    const runs = byFault.get(fault.name) ?? [];
    runs.push({ ...fault, retry_run_id: report === soak ? undefined : report.run_id });
    byFault.set(fault.name, runs);
  }
}

const text = (value) => value == null ? '—' : String(value).replace(/[\r\n]+/g, ' ')
  .replace(/[&<>]/g, (char) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;' })[char])
  .replace(/[|[\]`*_]/g, '\\$&');
const number = (value, digits = 2) => Number.isFinite(value) ? value.toFixed(digits) : '—';
const pct = (value) => Number.isFinite(value) ? number(value * 100, 3) + '%' : '—';
const ms = (value) => Number.isFinite(value) ? number(value, 1) + ' ms' : '—';
const hours = (value) => Number.isFinite(value) ? number(value / 3_600_000) + ' h' : '—';
const when = (value) => Number.isFinite(value) ? new Date(value).toISOString() : '—';
const table = (header, rows) => [header, header.map(() => '---'), ...rows]
  .map((row) => '| ' + row.join(' | ') + ' |').join('\n');
const metric = (result) => result?.attempts ? result.success + '/' + result.attempts + ' (' + pct(result.success_rate) + ')' : '—';
const latency = (result) => result?.n ? [result.p50, result.p95, result.p99].map(ms).join(' / ') + ' (n=' + result.n + ')' : '—';
const link = (label, value) => {
  if (!value) return '—';
  const url = new URL(value);
  if (url.protocol !== 'https:' || url.username || url.password || /[()<>\s]/.test(url.href)) {
    throw new Error('Evidence links must be HTTPS URLs without credentials');
  }
  return '[' + text(label) + '](' + url.href + ')';
};
const hex = (value, length) => typeof value === 'string' && value.length === length && /^[0-9a-f]+$/.test(value);

function monthlyAvailability(evidence) {
  if (!evidence) {
    return '**Monthly fleet SLI unmeasured.** The soak harness exercises one host. Its request SLIs and fault results below are single-host evidence.';
  }
  const period = /^(20\d{2})-(0[1-9]|1[0-2])$/.exec(evidence.month);
  const { hosts, good_minutes: good, failed_minutes: failed, unobserved_minutes: unobserved } = evidence;
  if (!period || !Array.isArray(hosts) || hosts.length < 2 ||
      hosts.some((host) => typeof host?.id !== 'string' || !host.id || typeof host.zone !== 'string' || !host.zone ||
        host.purchase_option !== 'on-demand') ||
      new Set(hosts.map((host) => host.id)).size !== hosts.length ||
      new Set(hosts.map((host) => host.zone)).size < 2) {
    throw new Error('Monthly availability evidence requires distinct On-Demand hosts in at least two zones');
  }
  const minutes = new Date(Date.UTC(Number(period[1]), Number(period[2]), 0)).getUTCDate() * 1440;
  if (![good, failed, unobserved].every((value) => Number.isSafeInteger(value) && value >= 0) ||
      good + failed + unobserved !== minutes) {
    throw new Error('Monthly availability counts must account for every scheduled minute');
  }
  if (!evidence.evidence_url) throw new Error('Monthly availability evidence requires a link to the probe record');
  const budget = minutes / 1000;
  const outcome = failed + unobserved <= budget ? 'met' : 'missed';
  return table(['UTC month', 'Availability', 'Good / scheduled', 'Failed', 'Unobserved', 'Budget (min)', 'Target'], [[
    period[0], pct(good / minutes), good + '/' + minutes, failed, unobserved, number(budget), outcome,
  ]]) + '\n\n' + link('Monthly fleet probe evidence', evidence.evidence_url);
}

const matchingRelease = [metadata.runtime, metadata.pilot].every((item) =>
  item?.version && hex(item.commit, 40) && hex(item.binary_sha256, 64) && hex(item.artifact_sha256, 64)) &&
  hex(runtimeHash, 64) && metadata.runtime.binary_sha256 === runtimeHash &&
  metadata.runtime.artifact_sha256 === runtimeHash &&
  hex(metadata.runtime.guest_image_sha256, 64);
const allFaultsObserved = requiredFaults.every((name) => byFault.get(name)?.some((fault) =>
  ['pass', 'fail'].includes(fault.status) && fault.checks?.some((check) => check.name === 'fault applied' && check.passed)));
const fullCoverage = soak.measured_ms >= 21_600_000 && allFaultsObserved && lease?.attempts > 0 &&
  !lease.results.some((trial) => trial.cleanup_error) && !soak.error && !soak.cleanup_error &&
  Array.isArray(soak.final_leaks) && matchingRelease && metadata.evidence?.soak && metadata.evidence?.lease;
const failedLease = !lease || lease.success !== lease.trials;
const accepted = fullCoverage && ((soak.gate?.status === 'pass' && !failedLease) || Boolean(metadata.owner_decision));
const results = [soak.slis?.steady, soak.slis?.all];
const row = (name, format) => [name, ...results.map((result) => format(result ?? {}))];
const slis = table(['SLI', 'Steady state', 'All windows'], [
  row('Create success, all attempts', ({ create }) => create?.attempts
    ? metric({ ...create, success_rate: create.gross_success_rate }) : '—'),
  row('Create success, excluding capacity rejections', ({ create }) => create?.attempts
    ? metric({ ...create, attempts: create.attempts - create.capacity }) : '—'),
  row('Create capacity rejection', ({ create }) => create?.attempts
    ? create.capacity + '/' + create.attempts + ' (' + pct(create.capacity_rate) + ')' : '—'),
  row('Create latency p50 / p95 / p99', ({ create }) => latency(create?.latency_ms)),
  row('Create latency p99.9', ({ create }) => ms(create?.latency_ms?.p999)),
  row('Exec success', ({ exec }) => metric(exec)),
  row('Exec latency p50 / p95 / p99', ({ exec }) => latency(exec?.latency_ms)),
  row('Expected customer deadlines', ({ exec }) => text(exec?.customer_timeouts)),
  row('Upload acknowledgement', ({ file_transfer }) => metric(file_transfer?.upload)),
  row('Download and byte validation', ({ file_transfer }) => metric(file_transfer?.download)),
  row('Delete acknowledgement', ({ delete: result }) => metric(result)),
  row('Delete already absent', ({ delete: result }) => text(result?.already_absent)),
  row('Sandbox-hours', ({ survival }) => number(survival?.sandbox_hours, 3)),
  row('Unexpected deaths', ({ survival }) => text(survival?.unexpected_deaths)),
  row('Unexpected deaths per 1,000 sandbox-hours', ({ survival }) => number(survival?.deaths_per_1000_hours, 3)),
  row('95% upper rate with zero observed deaths', ({ survival }) => number(survival?.zero_death_95pct_upper_per_1000_hours, 3)),
  row('Planned guest losses', ({ survival }) => text(survival?.planned_deaths)),
]) + '\n\n' + [
  '- Hosted lease extension through both cutoff checks ' + metric(lease) +
    (lease ? ' across ' + lease.results.length + '/' + lease.trials + ' planned trials. Lease run ' + text(lease.run_id) + '.' : '.'),
  '- Existing guest operations during confirmed Pilot gateway loss ' +
    ((byFault.get('pilot-loss') ?? []).map(({ offline_sli: sli }) => sli?.attempts
      ? metric(sli) + ', ' + sli.verified_sentinels + '/' + sli.sentinels + ' sentinels verified' : '—').join(' · ') || '—') + '.',
].join('\n');

const fields = {
  title: (options.component === 'pilot' ? 'Pilot' : 'Runtime') + ' ' + options.version + ' reliability report',
  eligibility: `<!-- paperplanes-reliability ${options.component} ${options.version} ${accepted ? 'accepted' : 'pending'} -->\n\n` +
    (matchingRelease ? `<!-- tested-artifact ${subject.commit} ${subject.artifact_sha256} -->\n\n` : '') +
    'Soak gate **' + text(soak.gate?.status ?? 'incomplete') + '**. Release evidence **' + (accepted ? 'accepted' : 'pending') + '**.',
  availability: monthlyAvailability(availability),
  environment: table(['Field', 'Observed'], [
    ['Runtime version and commit', text(metadata.runtime?.version) + ' · ' + text(metadata.runtime?.commit)],
    ['Installed runtime SHA-256', text(runtimeHash)],
    ['Runtime release binary SHA-256', text(metadata.runtime?.artifact_sha256)],
    ['Guest image SHA-256', text(metadata.runtime?.guest_image_sha256)],
    ['Pilot version and commit', text(metadata.pilot?.version) + ' · ' + text(metadata.pilot?.commit)],
    ['Installed Pilot SHA-256', text(metadata.pilot?.binary_sha256)],
    ['Pilot release archive SHA-256', text(metadata.pilot?.artifact_sha256)],
    ['Host and runner', text(metadata.host) + ' · ' + text(metadata.runner)],
    ['Host kernel and Firecracker', text(soak.host?.kernel) + ' · ' + text(metadata.firecracker)],
    ['Sandbox volume', text(soak.host?.mount)],
    ['Workload profile and load', text(soak.host?.profile?.id) + ' · ' + text(soak.target) + ' concurrent lanes'],
    ['Density knee and load fraction', text(soak.knee?.last_pass) + ' last pass · ' + pct(soak.fraction_actual)],
    ['Run and start time (UTC)', text(soak.run_id) + ' · ' + when(soak.started_unix_ms)],
    ['Requested and measured duration', hours(soak.duration_ms) + ' / ' + hours(soak.measured_ms)],
  ]),
  slis,
  faults: table(['Fault', 'Expected behavior', 'Outcome', 'Recovery / budget', 'Failed checks', 'Issue'],
    [...new Set([...requiredFaults, ...byFault.keys()])].flatMap((name) => {
      const runs = byFault.get(name) ?? [{}];
      return runs.map((fault) => [text(name), faultExpectations[name], text(fault.status ?? 'unmeasured') +
        (fault.retry_run_id ? ' · repeat ' + text(fault.retry_run_id) : ''),
        ms(fault.recovery_ms) + ' / ' + scenarios[name].max_ms / 1000 + ' s',
        text(fault.checks?.filter((check) => !check.passed).map((check) => check.name).join(', ') || null),
        link('Issue', metadata.issues?.[name])]);
    })),
  disposition: [
    '- Evidence ' + Object.entries(metadata.evidence ?? {}).map(([label, url]) => link(label, url)).join(' · '),
    '- Final resource findings ' + text(soak.final_leaks?.join(', ') || (soak.final_leaks ? 'none' : 'unmeasured')),
    '- Failed checks ' + text(soak.gate?.failed?.join(', ') || 'none recorded'),
    '- Missing evidence ' + text(soak.gate?.insufficient?.filter((item) => !soak.gate.failed?.includes(item)).join(', ') || 'none recorded'),
    '- Run and cleanup errors ' + text([soak.error, soak.cleanup_error, lease?.error].filter(Boolean).join(', ') || 'none recorded'),
    '- Spend ' + (Number.isFinite(metadata.spend_usd) ? '$' + number(metadata.spend_usd) + ' ' + text(metadata.spend_basis) : 'unmeasured'),
    '- Owner decision ' + link('Approval and rationale', metadata.owner_decision),
    ...(metadata.notes ?? []).map((note) => '- ' + text(note)),
  ].join('\n'),
};
const template = readFileSync(new URL('../../docs/reliability/template.md', import.meta.url), 'utf8');
mkdirSync(options['output-dir'], { recursive: true });
const output = join(options['output-dir'], options.version + '.md');
writeFileSync(output, template.replace(/\{\{(\w+)\}\}/g, (_, key) => fields[key]), { flag: 'wx' });
console.log(output);
