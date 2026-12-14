import { createHash } from 'node:crypto';
import { createReadStream, existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { parseArgs } from 'node:util';
import { createGunzip } from 'node:zlib';
import { describeRunnerNetwork } from '../density/runner-network.mjs';
import { hostInterruptionFor } from './interruptions.mjs';
import { readVerifiedArchive } from './archive.mjs';
import { publicationChecks } from './publication.mjs';
import { replaySoak } from './replay.mjs';
import { measuredRuntimeAttempt } from './runtime-evidence.mjs';
import { attemptFault, evidenceFormat, latency as percentiles, nodeContinuityCheck, recoveryProbeRole, scenarios, verifiedExec } from './results.mjs';

const { values: options } = parseArgs({ options: {
  version: { type: 'string' }, component: { type: 'string', default: 'runtime' },
  soak: { type: 'string' }, lease: { type: 'string' }, metadata: { type: 'string' },
  availability: { type: 'string' }, 'exec-events': { type: 'string' },
  'fault-retry': { type: 'string', multiple: true },
  'interrupted-soak': { type: 'string', multiple: true },
  'output-dir': { type: 'string', default: 'docs/reliability' },
  'pilot-output-dir': { type: 'string' }, help: { type: 'boolean' },
} });
const usage = 'node bench/reliability/report.mjs --version vX.Y.Z [--component runtime|pilot] ' +
  '--soak report.json --lease lease.json --metadata release.json [--availability fleet.json] ' +
  '[--exec-events events.jsonl[.gz]] [--fault-retry report.json] [--interrupted-soak report.json] ' +
  '[--output-dir docs/reliability] [--pilot-output-dir pilot/docs/reliability]';
if (options.help) {
  console.log(usage);
  process.exit(0);
}
const versionPattern = /^v\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/;
if (!versionPattern.test(options.version) || !['runtime', 'pilot'].includes(options.component) ||
    !options.soak || !options.metadata || (options['pilot-output-dir'] && options.component !== 'runtime')) {
  throw new Error(usage);
}

const read = (file) => JSON.parse(readFileSync(file, 'utf8'));
const claimedSoak = read(options.soak);
const leaseBytes = options.lease ? readFileSync(options.lease) : undefined;
const leaseReport = leaseBytes ? JSON.parse(leaseBytes.toString('utf8')) : undefined;
const releaseMetadata = read(options.metadata);
if (!claimedSoak.run_id || !Array.isArray(claimedSoak.faults) || !Number.isFinite(claimedSoak.measured_ms)) {
  throw new Error('Expected a reliability harness report.json');
}
if (leaseReport && (!leaseReport.run_id || !Array.isArray(leaseReport.results))) throw new Error('Expected a hosted lease report');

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

function upgradeTiming(fault) {
  const guests = fault.checks?.find(({ name, passed }) => name === nodeContinuityCheck && passed)?.evidence;
  return ['rollback', 'forward'].flatMap((phase) => {
    const attempt = fault.injection?.[phase];
    if (!Number.isFinite(attempt?.started_monotonic_ms) || !Number.isFinite(attempt.finished_monotonic_ms)) return [];
    const time = attempt.finished_monotonic_ms - attempt.started_monotonic_ms;
    const gaps = Array.isArray(guests) ? guests.map((guest) => guest[phase + '_command_gap_ms']) : [];
    return [[phase, ms(time), gaps.length ? ms(Math.max(...gaps)) : '—']];
  });
}

async function* readExecEvents(file) {
  const source = createReadStream(file);
  const input = file.endsWith('.gz') ? source.pipe(createGunzip()) : source;
  if (input !== source) source.on('error', (error) => input.destroy(error));
  for await (const line of createInterface({ input, crlfDelay: Infinity })) {
    if (line) yield JSON.parse(line);
  }
}

async function execTail(events, runtime) {
  const limit = 'Exec timing covers the full request, including guest command wall time. ' +
    'These measurements cannot separate command wall time from runner, runtime, transport, or guest-agent overhead.';
  if (!events) return limit;
  if (!Number.isFinite(soak.duration_ms)) throw new Error('Exec event analysis requires the soak duration');
  const all = [];
  const steady = [];
  for await (const event of events) {
    if (event.operation !== 'exec' || event.role === recoveryProbeRole || !['ok', 'timeout'].includes(event.outcome) ||
        (soak.evidence_format === evidenceFormat && !verifiedExec(event, soak.evidence_format)) ||
        !Number.isFinite(event.duration_ms) || !Number.isFinite(event.elapsed_ms) ||
        event.elapsed_ms < 0 || event.elapsed_ms >= soak.duration_ms ||
        hostInterruptionFor(event, soak.host_interruptions ?? [])) continue;
    const sample = { duration_ms: event.duration_ms, phase: event.phase };
    all.push(sample);
    const fault = soak.evidence_format === evidenceFormat ? attemptFault(event, soak.faults) : event.fault;
    if (fault === undefined && measuredRuntimeAttempt(event, runtime)) steady.push(sample);
  }
  const rows = [];
  for (const [window, events] of [['steady', steady], ['all', all]]) {
    const actual = percentiles(events.map((event) => event.duration_ms));
    const expected = soak.slis?.[window]?.exec?.latency_ms;
    if (!expected || ['n', 'p50', 'p95', 'p99'].some((key) => actual[key] !== expected[key])) {
      throw new Error('Exec events do not match the ' + window + ' soak latency summary');
    }
    for (const rank of ['p95', 'p99']) {
      const threshold = actual[rank];
      if (threshold === null) continue;
      const phases = new Map();
      let count = 0;
      for (const event of events) {
        if (event.duration_ms < threshold) continue;
        const phase = event.phase ?? 'unknown';
        phases.set(phase, (phases.get(phase) ?? 0) + 1);
        count++;
      }
      const counts = [...phases].sort((a, b) => b[1] - a[1]);
      rows.push([window === 'steady' ? 'Steady state' : 'All windows', rank, ms(threshold), count,
        counts.map(([phase, n]) => text(phase) + ' ' + n).join(', ')]);
    }
  }
  if (!rows.length) return limit;
  const phaseLatency = (select) => latency(percentiles(steady.filter(select).map((event) => event.duration_ms)));
  return [limit, table(['Window', 'Rank', 'Request latency', 'At or above rank', 'Workload phases'], rows),
    metadata.exec_workload ? text(metadata.exec_workload) : null,
    'Steady-state request p50 / p95 / p99 for the `test` phase were ' +
    phaseLatency((event) => event.phase === 'test') + '. Across all other phases they were ' +
    phaseLatency((event) => event.phase !== 'test') + '. The `heartbeat` probe measured ' +
    phaseLatency((event) => event.phase === 'heartbeat') + '.',
  ].filter(Boolean).join('\n\n');
}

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

function verifiedMeasurements(replayed, manifest) {
  const densityHost = manifest.density?.host;
  const fingerprint = (value) => typeof value === 'string' && /^sha256:[a-f0-9]{64}$/.test(value) ? value : undefined;
  const knee = manifest.density?.knee?.last_pass;
  const fraction = manifest.options?.fraction;
  const validKnee = Number.isSafeInteger(knee) && knee >= 1 && knee <= 16;
  const target = validKnee && Number.isFinite(fraction) && fraction > 0 && fraction <= 1
    ? Math.max(1, Math.floor(knee * fraction)) : undefined;
  return {
    run_id: manifest.run_id,
    evidence_format: manifest.evidence_format,
    provenance: manifest.provenance,
    revision: manifest.harness.revision,
    hooks_verified: replayed.proof.hooksVerified,
    started_unix_ms: replayed.start.time_ms,
    duration_ms: replayed.duration,
    measured_ms: replayed.duration,
    host: {
      kernel: fingerprint(densityHost?.kernel),
      mount: fingerprint(densityHost?.mount),
      profile: { id: manifest.density?.tier === 'agent' ? 'agent' : undefined },
      services: { 'paperplanes-server': { sha256: replayed.runtime.tested.binary_sha256 } },
    },
    knee: validKnee ? { last_pass: knee } : undefined,
    knee_policy: manifest.density?.knee_policy,
    runner_network: replayed.runnerNetwork,
    target,
    fraction_actual: target === undefined ? undefined : target / knee,
    slis: replayed.slis,
    faults: replayed.faults,
    gate: replayed.gate,
    final_leaks: replayed.finalLeaks,
    host_interruptions: replayed.hostInterruptions,
  };
}

const bundle = await readVerifiedArchive(dirname(options.soak), claimedSoak);
let replayed;
if (bundle) {
  try {
    replayed = replaySoak(bundle);
  } catch {
    // Malformed archived observations are unavailable as evidence.
  }
}
const checks = publicationChecks(replayed, claimedSoak, leaseReport, releaseMetadata);
const accepted = Object.values(checks).every(Boolean);
const observedPilot = replayed?.pilotBuild;
const pilotBuild = accepted && observedPilot && ['version', 'commit', 'artifact_sha256', 'binary_sha256']
  .every((field) => observedPilot[field] === releaseMetadata.pilot[field]) ? observedPilot : undefined;
if (accepted && (options['fault-retry']?.length || options['interrupted-soak']?.length)) {
  throw new Error('Accepted reports require supplemental runs to be published separately with verified evidence');
}

const soak = accepted ? verifiedMeasurements(replayed, bundle.manifest) : claimedSoak;
const metadata = accepted ? {
  runtime: releaseMetadata.runtime,
  pilot: releaseMetadata.pilot,
  evidence: { soak: releaseMetadata.evidence.soak, lease: releaseMetadata.evidence.lease },
} : releaseMetadata;
const lease = accepted ? {
  run_id: leaseReport.run_id, attempts: leaseReport.trials, trials: leaseReport.trials,
  success: leaseReport.trials, success_rate: 1, results: leaseReport.results,
} : leaseReport;
const availability = !accepted && options.availability ? read(options.availability) : undefined;
const repeats = (options['fault-retry'] ?? []).map(read);
const interruptedSoaks = (options['interrupted-soak'] ?? []).map(read);
const shownGate = claimedSoak.gate?.status === 'pass' && !checks.replay
  ? replayed?.gate?.status === 'flagged' ? 'flagged' : 'incomplete'
  : soak.gate?.status;
const runtimeHash = soak.host?.services?.['paperplanes-server']?.sha256;
const byFault = new Map();
const requiredFaults = ['kill-server', 'restart-server', 'restart-pilot', 'pilot-loss', 'near-full-sandboxes',
  'host-memory-pressure', 'guest-oom', 'clock-skew', 'crash-host'];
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
const splitRebootTiming = [...byFault.values()].some((runs) => runs.some((fault) => fault.reboot_timing));
for (const report of interruptedSoaks) {
  if (!report.run_id || runIds.has(report.run_id) || !Number.isFinite(report.measured_ms) ||
      !report.host_interruptions?.some((item) => item.terminal) || !runtimeHash ||
      report.host?.services?.['paperplanes-server']?.sha256 !== runtimeHash) {
    throw new Error('Interrupted soaks must be distinct runs with verified host loss on the same runtime build');
  }
  runIds.add(report.run_id);
}

const matchingRelease = [metadata.runtime, metadata.pilot].every((item) =>
  item?.version && hex(item.commit, 40) && hex(item.binary_sha256, 64) && hex(item.artifact_sha256, 64)) &&
  hex(runtimeHash, 64) && metadata.runtime.binary_sha256 === runtimeHash &&
  metadata.runtime.artifact_sha256 === runtimeHash &&
  hex(metadata.runtime.guest_image_sha256, 64);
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
  row('Exec request latency p50 / p95 / p99', ({ exec }) => latency(exec?.latency_ms)),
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

const interruptionReports = [soak, ...repeats, ...interruptedSoaks].filter((report) => report.host_interruptions);
const interruptionRows = interruptionReports.flatMap((report) => (report.host_interruptions ?? []).map((item) => [
  text(report.run_id), text(item.cause), when(item.started_unix_ms),
  item.terminal ? 'Run ended at ' + hours(report.measured_ms) : when(item.recovered_unix_ms),
  when(item.last_host_sample_unix_ms), text(item.notice_status),
  text(Object.entries(item.affected_operations ?? {}).map(([op, count]) => op + ' ' + count).join(', ') || '0'),
]));

const fields = {
  availability: monthlyAvailability(availability),
  environment: table(['Field', 'Value'], [
    ['Runtime version and commit' + (accepted ? '' : ' (declared)'), text(metadata.runtime?.version) + ' · ' + text(metadata.runtime?.commit)],
    ['Installed runtime SHA-256' + (accepted ? '' : ' (reported)'), text(runtimeHash)],
    ['Runtime release binary SHA-256' + (accepted ? '' : ' (declared)'), text(metadata.runtime?.artifact_sha256)],
    ...(accepted && replayed.runtime.successorAt ? [
      ['Upgrade source', replayed.runtime.stagedBaseline ?
        'staged draft ' + text(replayed.runtime.baseline.version) + ' (no published compatible predecessor)' :
        'published release ' + text(replayed.runtime.baseline.version)],
      ['Upgrade source commit', text(replayed.runtime.baseline.commit)],
      ['Upgrade source binary SHA-256', text(replayed.runtime.baseline.binary_sha256)],
      ['Measured duration on the successor', hours(replayed.runtime.measuredMs)],
    ] : []),
    ['Guest image SHA-256 (declared)', text(metadata.runtime?.guest_image_sha256)],
    ['Pilot version and commit' + (pilotBuild ? '' : ' (declared)'),
      text(pilotBuild?.version ?? metadata.pilot?.version) + ' · ' + text(pilotBuild?.commit ?? metadata.pilot?.commit)],
    ['Installed Pilot SHA-256' + (accepted ? '' : ' (declared)'),
      text(accepted ? replayed.start.pilot_sha256 : metadata.pilot?.binary_sha256)],
    ['Pilot release archive SHA-256' + (pilotBuild ? '' : ' (declared)'),
      text(pilotBuild?.artifact_sha256 ?? metadata.pilot?.artifact_sha256)],
    ...(accepted ? [
      ['Runner harness commit', text(soak.revision)],
      ['Host kernel fingerprint', text(soak.host?.kernel)],
      ['Sandbox volume fingerprint', text(soak.host?.mount)],
    ] : [
      ['Host and runner', text(metadata.host) + ' · ' + text(metadata.runner)],
      ['Host kernel and Firecracker', text(soak.host?.kernel) + ' · ' + text(metadata.firecracker)],
      ['Sandbox volume', text(soak.host?.mount)],
    ]),
    ['Workload profile and load', text(soak.host?.profile?.id) + ' · ' + text(soak.target) + ' concurrent lanes'],
    ['Density knee and load fraction', text(soak.knee?.last_pass) + ' last pass · ' + pct(soak.fraction_actual)],
    ...(soak.knee_policy === 'steady-state' ? [
      ['Density knee criteria', 'Health, exec, fixture setup, and workload cycle'],
    ] : []),
    ...[['density', 'Release density network'], ['start', 'Soak network at start'], ['finish', 'Soak network at finish']]
      .flatMap(([phase, label]) => {
        const description = describeRunnerNetwork(soak.runner_network?.[phase]);
        return description ? [[label, description]] : [];
      }),
    ['Run and start time (UTC)', text(soak.run_id) + ' · ' + when(soak.started_unix_ms)],
    ['Requested and measured duration', hours(soak.duration_ms) + ' / ' + hours(soak.measured_ms)],
  ]),
  slis,
  exec_tail: await execTail(accepted ? bundle.events :
    options['exec-events'] ? readExecEvents(options['exec-events']) : undefined, accepted ? replayed.runtime : undefined),
  host_interruptions: interruptionReports.length ? '## Host interruptions (' + interruptionRows.length + ')\n\n' +
    'The single-host soak reports these observations separately from its data-plane SLIs. ' +
    'A terminal interruption ends the measured window. Reboot recovery is tracked in the fault matrix.\n' +
    (interruptionRows.length ? '\n' + table(['Run', 'Cause', 'Started (UTC)', 'Returned (UTC) or run disposition',
      'Last live host sample (UTC)', 'Notice', 'Affected observations'], interruptionRows) + '\n' : '') : '',
  faults: table(['Fault', 'Expected behavior', 'Outcome',
    ...(splitRebootTiming ? ['Runtime recovery / budget', 'Platform return', 'End to end'] : ['Recovery / budget']),
    'Failed checks', 'Failure issue'],
    [...new Set([...requiredFaults, ...byFault.keys()])].flatMap((name) => {
      const runs = byFault.get(name) ?? [{}];
      return runs.map((fault) => [text(name), fault.preserves_node ? 'Preserve VM processes and guest boots across node recovery' :
        faultExpectations[name], text(fault.status ?? 'unmeasured') +
        (fault.retry_run_id ? ' · repeat ' + text(fault.retry_run_id) : ''),
        (fault.recovery && fault.recovery.status !== 'recovered' ? text(fault.recovery.status.replaceAll('-', ' '))
          : ms(fault.recovery_ms)) + ' / ' + scenarios[name].max_ms / 1000 + ' s',
        ...(splitRebootTiming ? [ms(fault.reboot_timing?.platform_ms), ms(fault.reboot_timing?.end_to_end_ms)] : []),
        text(fault.checks?.filter((check) => !check.passed).map((check) => check.name).join(', ') || null),
        link('Issue', fault.status === 'fail' ? metadata.issues?.[name] : undefined)]);
    })) + (byFault.get('upgrade') ?? []).map((fault) => {
      const rows = upgradeTiming(fault);
      return rows.length ? '\n\n' + table(['Upgrade transition', 'Installer wall time', 'Largest guest command gap'], rows) : '';
    }).join(''),
  disposition: [
    ...(accepted ? [
      '- **SHA-256 of local evidence used for verification**',
      ...bundle.files.map(({ name, sha256 }) => `  - \`${name}\` \`${sha256}\``),
      `  - Hosted lease report \`${createHash('sha256').update(leaseBytes).digest('hex')}\``,
    ] : []),
    ...(soak.provenance && soak.provenance !== 'clean'
      ? ['- Release evidence is ineligible because a run has dirty or unavailable harness provenance.'] : []),
    ...(soak.evidence_format === evidenceFormat && soak.hooks_verified !== true
      ? ['- Release evidence is ineligible because a hook fingerprint is unverified.'] : []),
    '- Declared evidence links ' + Object.entries(metadata.evidence ?? {}).map(([label, url]) => link(label, url)).join(' · '),
    ...Object.entries(metadata.follow_ups ?? {}).map(([label, url]) => '- Follow-up ' + link(label, url)),
    '- Final resource findings ' + text(soak.final_leaks?.join(', ') || (soak.final_leaks ? 'none' : 'unmeasured')),
    '- Failed checks ' + text(soak.gate?.failed?.join(', ') || 'none recorded'),
    '- Missing evidence ' + text(soak.gate?.insufficient?.filter((item) => !soak.gate.failed?.includes(item)).join(', ') || 'none recorded'),
    '- Run and cleanup errors ' + text([soak.error, soak.cleanup_error, lease?.error].filter(Boolean).join(', ') || 'none recorded'),
    ...(soak.host_state_error ? ['- Host state error ' + text(soak.host_state_error)] : []),
    '- Spend ' + (Number.isFinite(metadata.spend_usd) ? '$' + number(metadata.spend_usd) + ' ' + text(metadata.spend_basis) : 'unmeasured'),
    '- Owner decision ' + link('Approval and rationale', metadata.owner_decision),
    ...(metadata.notes ?? []).map((note) => '- ' + text(note)),
  ].join('\n'),
};
const template = readFileSync(new URL('../../docs/reliability/template.md', import.meta.url), 'utf8');
const reportTemplate = fields.host_interruptions ? template : template.replace('{{host_interruptions}}\n', '');

function render(component, version, directory) {
  const subject = metadata[component];
  if (!versionPattern.test(version) || subject?.version !== version) {
    throw new Error('Tested component version must match the report filename');
  }
  const componentAccepted = component === 'runtime' ? accepted : Boolean(pilotBuild);
  const testedArtifact = component === 'pilot' ? pilotBuild : matchingRelease && subject;
  const reportFields = {
    ...fields,
    title: (component === 'pilot' ? 'Pilot' : 'Runtime') + ' ' + version + ' reliability report',
    eligibility: `<!-- paperplanes-reliability ${component} ${version} ${componentAccepted ? 'accepted' : 'pending'} -->\n\n` +
      (testedArtifact ? `<!-- tested-artifact ${testedArtifact.commit} ${testedArtifact.artifact_sha256} -->\n\n` : '') +
      'Soak gate **' + text(shownGate ?? 'incomplete') + '**. Release evidence **' + (componentAccepted ? 'accepted' : 'pending') + '**.',
  };
  return { path: join(directory, version + '.md'), body: reportTemplate.replace(/\{\{(\w+)\}\}/g, (_, key) => reportFields[key]) };
}

const outputs = [render(options.component, options.version, options['output-dir'])];
if (options['pilot-output-dir']) outputs.push(render('pilot', metadata.pilot?.version, options['pilot-output-dir']));
if (new Set(outputs.map((output) => resolve(output.path))).size !== outputs.length ||
    outputs.some((output) => existsSync(output.path))) {
  throw new Error('Report output filenames must be distinct and must not already exist');
}
for (const output of outputs) mkdirSync(dirname(output.path), { recursive: true });
for (const output of outputs) {
  writeFileSync(output.path, output.body, { flag: 'wx' });
  console.log(output.path);
}
