import { execFile } from 'node:child_process';
import { createHash } from 'node:crypto';
import { createReadStream, createWriteStream, lstatSync, readFileSync, readlinkSync, realpathSync, renameSync, writeFileSync } from 'node:fs';
import { isAbsolute, join } from 'node:path';
import { pipeline } from 'node:stream/promises';
import { compose, Transform } from 'node:stream';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import { isDeepStrictEqual, promisify } from 'node:util';
import { createGunzip, createGzip } from 'node:zlib';
import { execPhases, requiredFaultChecks, scenarios } from './results.mjs';
import { publishedAtPattern, stagedBaselinePattern } from './runtime-releases.mjs';

const git = promisify(execFile);
const cwd = fileURLToPath(new URL('../../', import.meta.url));
const sha256 = (data) => createHash('sha256').update(data).digest('hex');
const digest = (data) => 'sha256:' + sha256(data);
const uuid = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const hex = /^(?:[0-9a-f]{40}|[0-9a-f]{64})$/;
const words = (text) => new Set(text.trim().split(/\s+/));

const finite = (value) => typeof value === 'number' && Number.isFinite(value) ? value : undefined;
const bool = (value) => typeof value === 'boolean' ? value : undefined;
const matches = (pattern) => (value) => typeof value === 'string' && pattern.test(value) ? value : undefined;
const oneOf = (values) => (value) => values.has(value) ? value : undefined;
const id = matches(uuid);
const hash = matches(/^[0-9a-f]{64}$/);
const networkName = matches(/^(?:pp-[0-9a-f]{32}|ppv[0-9a-f]{11})$/);
const version = matches(/^v?\d+\.\d+\.\d+(?:-(?:alpha|beta|rc)\.\d+)?$/);
const pilotVersion = matches(/^v\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/);
const object = (value) => value && typeof value === 'object' && !Array.isArray(value);
const fingerprint = (value) => digest(typeof value === 'string' ? value : JSON.stringify(value));
const array = (item) => (value) => Array.isArray(value)
  ? value.map((entry) => entry === null ? null : item(entry)).filter((entry) => entry !== undefined) : undefined;
const map = (key, item) => (value) => object(value)
  ? Object.fromEntries(Object.entries(value).filter(([name]) => key(name) !== undefined)
    .map(([name, entry]) => [name, entry === null ? null : item(entry)]).filter(([, entry]) => entry !== undefined))
  : undefined;
const fields = (names, type = finite) => Object.fromEntries([...words(names)].map((name) => [name, type]));
const schema = (definition) => (value) => {
  if (!object(value)) return;
  const output = {};
  const unknown = {};
  for (const [name, entry] of Object.entries(value)) {
    if (entry === undefined) continue;
    const project = Object.hasOwn(definition, name) && definition[name];
    const safe = project ? entry === null ? null : project(entry) : undefined;
    if (safe !== undefined) output[name] = safe;
    else Object.defineProperty(unknown, name, { value: entry, enumerable: true });
  }
  if (Object.keys(unknown).length) output.extra_sha256 = sha256(JSON.stringify(unknown));
  return output;
};

const hookErrorPattern = /(?:Device or resource busy|Permission denied|No such file or directory|Operation not permitted|Invalid argument|Input\/output error|Read-only file system|No space left on device|Invalid cross-device link|Connection refused|Connection reset by peer|Connection timed out|Exec format error)(?: \(os error \d{1,3}\))?/i;
const hookLocationPattern = /(?:crates\/pp-vmm\/src\/firecracker\/(?:warm\/metal_tests|host)\.rs|bench\/reliability\/(?:clone-init|hooks)\.py):\d{1,6}:\d{1,4}\b/;
const hookTestPattern = /^\s*(?:running \d{1,4} tests?|test result: (?:ok|FAILED)\.)/;

function redactedHookText(value) {
  if (typeof value !== 'string') return;
  // Keep recognized diagnostics and source locations. Free-form hook text can
  // carry credentials in formats that string replacement cannot recognize.
  return value.slice(-4096).split(/\r?\n/).filter((line) => line.trim()).slice(-24).map((line) =>
    [line.match(hookLocationPattern)?.[0], line.match(hookErrorPattern)?.[0], line.match(hookTestPattern)?.[0]?.trim()]
      .filter(Boolean).join(' ') || '[redacted]').join('\n');
}

const hookExit = (value) => Number.isSafeInteger(value) && value >= 0 && value <= 255 ? value : undefined;
const hookSignal = oneOf(words('SIGINT SIGTERM SIGKILL SIGHUP SIGPIPE SIGABRT SIGSEGV'));
const hookFailure = schema({ exit_code: hookExit, signal: hookSignal,
  stdout: redactedHookText, stderr: redactedHookText });

export function archivedHookFailure(error) {
  return hookFailure({ exit_code: hookExit(error.code), signal: hookSignal(error.signal),
    stdout: error.stdout, stderr: error.stderr });
}

const scenario = oneOf(new Set(Object.keys(scenarios)));
const operation = oneOf(words('create exec pause resume upload download delete survival host-interruption host-sample recovery-probe runner-transport fault soak clone-init'));
const role = oneOf(words('ci agent parked pairing recovery-probe'));
const service = oneOf(words('paperplanes-node paperplanes-server pilot'));
const scope = oneOf(words('host tenant node account global missing runtime'));
const outcome = oneOf(words('start inject injection-result platform-return generation-captured generation-observed audit-samples runtime-build node-probe-before node-probe-after diagnostics finish ok failed retry-failed retried absent capacity timeout retired planned-loss death reconciled replayed pass fail incomplete interrupted'));
const phase = oneOf(new Set([...execPhases, 'probe-cleanup', 'probe-reconcile']));
const status = oneOf(words('pass fail incomplete interrupted flagged not-run complete recovered did-not-recover unobserved'));
const cause = oneOf(words('reboot crash-host backstop-termination spot-reclaim host-terminated host-stopped'));
const provenance = oneOf(words('clean dirty unavailable'));
const resources = oneOf(new Set(['disk', 'memory', 'sandbox', 'spot interruption']));
const checkNames = new Set([...Object.keys(scenarios).flatMap((name) => requiredFaultChecks(name)),
  ...requiredFaultChecks('restart-node', true),
  'pre-fault sandbox cohort complete',
  'fault execution and observation', 'recovery probe execution', 'adapter observed the fault window',
  'VMM cohort available', 'VMM victim available',
  'injector restoration reported', 'post-hook writable state mount', 'post-hook SQLite quick_check', 'post-hook API health']);
const reasons = new Set(['no eligible probes', 'capacity rejected every eligible probe', 'fewer than three consecutive successful probes',
  'no configured admission slot beyond the workload target', 'replacement generation unobserved', 'host lost',
  'fault execution or observation incomplete', 'soak ended before reconciliation grace elapsed',
  'retirement reconciliation deadline elapsed', 'unattributed network resources', 'SQLite inventory unavailable',
  'node diagnostics unavailable', 'host resource inventory unavailable', 'mount identity unavailable',
  'confirmation snapshot unavailable', 'initial audit snapshot unavailable', 'new residuals in confirmation snapshot',
  'missing node credit diagnostics']);
const gateNames = new Set([...Object.keys(scenarios), 'clean harness provenance', 'current evidence archive',
  'deployed host helper digest', 'verified hook fingerprints', 'completed run and cleanup', 'uninterrupted soak',
  'accounted SLI observations', 'create success', 'exec success', 'capacity headroom', '100 sandbox-hours', 'sandbox survival',
  '1000 successful creates', '2000 execs', '24 hours of soak', 'upload', 'download', 'delete', 'pause', 'resume',
  'create latency p50', 'create latency p99', 'create latency p999', 'final resource checkpoint', 'final resource leaks',
  'clone-init validation', 'three simultaneous workload roles', 'run, cleanup, telemetry or clone-init validation',
  'verified runtime build', 'qualified in-region runner']);
const knownFinding = /^(?:SQLite active|node slot and disk grant|jailer directory|cgroup|VMM|jailer mount|veth\/slot|TAP\/network namespace|unacknowledged create|pending reservation|untracked cgroups|untracked jails|untracked mounts) ([0-9a-f-]+)$/;
const finding = (value) => typeof value === 'string' &&
  (reasons.has(value) || checkNames.has(value) || uuid.test(knownFinding.exec(value)?.[1] ?? ''))
  ? value : fingerprint(value);
const reason = (value) => oneOf(reasons)(value) ?? fingerprint(value);

const apiError = schema({
  code: oneOf(words('capacity_exceeded storage_unavailable runtime_error conflict unauthorized forbidden not_found sandbox_dead ' +
    'ECONNRESET ECONNREFUSED ETIMEDOUT EPIPE AbortError TimeoutError')),
  message: fingerprint, stderr: fingerprint, signal: oneOf(words('SIGTERM SIGKILL SIGINT SIGHUP')),
  details: schema({ scope, resource: resources }),
});
const error = (value) => object(value) ? apiError(value) : fingerprint(value);
const apiEvent = schema({
  ...fields('evidence_format time_ms elapsed_ms duration_ms started_ms fault status exit_code elapsed_start_ms elapsed_end_ms ' +
    'started_unix_ms recovered_unix_ms observed_unix_ms last_host_sample_unix_ms pid unix_ms observed_elapsed_ms'),
  ...fields('id key attempt_id old_boot_id new_boot_id', id), terminal: bool, operation, role,
  name: scenario, phase, cause, service, state: oneOf(words('paused running')), outcome: (value) => outcome(value) ?? cause(value),
  notice_status: oneOf(words('observed not-observed unknown')),
  proxy_upstream_unavailable: bool,
  ...fields('marker_expected_sha256 marker_observed_sha256', hash), stderr: fingerprint, error,
});

const rss = schema(fields('VmRSS RssAnon RssFile'));
const processSample = schema({ ...fields('pid fds start_ticks'), ready: bool, rss_kib: rss, file_id: hash });
const serviceMetadata = schema({ pid: finite, sha256: hash, binary_sha256: hash, flags: fingerprint, command: fingerprint,
  path: fingerprint, version });
const pilotBuild = schema({ version: pilotVersion, commit: matches(/^[0-9a-f]{40}$/), binary_sha256: hash, artifact_sha256: hash });
const runtimeProcess = schema({ pid: finite, file_id: hash, binary_sha256: hash, state_schema: finite,
  node_protocol: matches(/^[0-9A-Za-z.-]{1,64}$/) });
const runtimeBuild = schema({ version: (value) => value === 'source' ? value : pilotVersion(value), services: map(service, runtimeProcess) });
const ec2Placement = schema({
  instance_id: matches(/^i-(?:[0-9a-f]{8}|[0-9a-f]{17})$/),
  vpc_id: matches(/^vpc-(?:[0-9a-f]{8}|[0-9a-f]{17})$/),
  region: matches(/^[a-z]{2}(?:-[a-z0-9]+)+-\d+$/),
  availability_zone: matches(/^[a-z]{2}(?:-[a-z0-9]+)+-\d+[a-z]$/),
});
const runnerNetwork = schema({ kind: oneOf(words('ec2-private')), runner: ec2Placement, fixture: ec2Placement,
  endpoint_sha256: hash, tcp_rtt_ms: array(finite) });
const releaseBuild = schema({ version: pilotVersion, commit: matches(/^[0-9a-f]{40}$/), binary_sha256: hash,
  node_protocol: matches(/^[0-9A-Za-z.-]{1,64}$/), state_schema: finite,
  compatibility: schema({ guest_protocol: matches(/^\d+$/), kernel_sha256: hash,
    firecracker_version: matches(/^v?\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/) }) });
const credits = schema(fields('available_mib capacity_mib granted_mib refill_mib_per_second'));
const creditCheck = schema({ ...fields('lower_mib upper_mib granted_mib'), ok: bool, restarted: bool, current: credits, reason });
const net = schema({ namespace: networkName, host_dev: networkName, instance_id: id, sandbox_id: id,
  slot: finite, guest_ip: fingerprint, host_ip: fingerprint });
const instance = schema({ sandbox_id: id, instance_id: id, internal: bool, slot_reserved: bool, disk_credit_mib: finite });
const node = schema({ instances: array(instance), launch_credits: credits,
  network_ownership: schema({ active: array(net), prepared: array(net) }) });
const sqliteRow = schema({ ready: bool, state: oneOf(words('running paused dead stopping starting')), created_at_ms: finite,
  labels: schema({ 'bench.reliability.run': id, 'bench.reliability.role': role }) });
const quickCheck = array((value) => value === 'ok' ? value : fingerprint(value));
const sqlite = schema({ active: map(id, sqliteRow), tombstones: finite, quick_check: quickCheck, error: fingerprint });
const jail = schema({ network: net, slot: finite, recorded_disk_limit: finite });
const disk = schema({ ...fields('available_bytes free_inodes'), device: fingerprint, read_only: bool,
  diskstats: array(finite) });
const mountState = schema({ uuid: id, source: fingerprint, options: fingerprint, writable: bool,
  fstype: oneOf(words('ext4 xfs btrfs tmpfs')) });
const mountRow = schema({ pid: finite, instance_id: id, root: fingerprint, mount_point: fingerprint });
const mount = (value) => Array.isArray(value) ? mountRow({
  pid: value[0], root: value[1], mount_point: value[2],
}) : mountRow(value);
const numeric = (value) => typeof value === 'string' && /^\s*\d{1,12}\s*$/.test(value) ? Number(value) : finite(value);
const pressure = schema(fields('some full'));
const hostRow = schema({
  ...fields('sample_id observed_elapsed_ms runner_unix_ms unix_ms elapsed_ms fault diagnostic_monotonic_ms audit_started_ms'), boot_id: id,
  ...fields('mock_victim slow_missing', id), checked: bool,
  services: map(service, processSample), jails: map(id, jail), cgroups: map(id, array(processSample)),
  sqlite, node_diagnostics: node, mounts: array(mount), host_veths: array(networkName), netns: array(networkName),
  taps: map(networkName, bool), state_mount: mountState, sandbox_fs: disk, state_fs: disk,
  memory_kib: schema(fields('MemTotal MemAvailable SwapFree')), oom_kills: schema(fields('oom_kill')),
  psi_us: schema({ cpu: pressure, memory: pressure, io: pressure }), file_nr: array(numeric),
  conntrack: schema(fields('count max', numeric)),
});
export function archiveHost(sample) {
  const projected = hostRow(sample);
  if (!projected) return;
  // A field rejected by an inventory schema cannot stand for an empty inventory.
  const counts = (source) => source && typeof source === 'object' ? Object.keys(source).length : null;
  projected.inventory_valid = [
    [sample.cgroups, projected.cgroups], [sample.jails, projected.jails],
    [sample.sqlite?.active, projected.sqlite?.active], [sample.host_veths, projected.host_veths],
    [sample.netns, projected.netns], [sample.mounts, projected.mounts],
  ].every(([source, encoded]) => counts(source) === counts(encoded)) &&
    (projected.node_diagnostics?.instances?.every((entry) => entry?.instance_id && entry.sandbox_id) ?? true);
  return projected;
}

const metadata = schema({ host: fingerprint, kernel: fingerprint, profile: fingerprint, mount: fingerprint,
  helper_sha256: hash, pilot_sha256: hash, services: map(service, serviceMetadata) });

const offline = schema(fields('attempts success failed success_rate sentinels verified_sentinels'));
const probeSummary = schema({ ...fields('create_attempts capacity_rejections verified_round_trips'),
  capacity_by_scope: map(scope, finite), ok: bool });
const resourceAudit = schema({ status, reason, leaks: array(finding), possible_leaks: array(finding),
  unattributed_network: array(schema({ kind: oneOf(words('netns veth')), name: networkName })) });
const recovery = schema({ status, reason, ...fields('round_trip_ms completed_elapsed_ms'),
  proof: schema({ ...fields('origin eligible_from_ms until'), events: array(archiveEvent) }) });
const generation = schema({ ...fields('old_pid new_pid before_elapsed_ms after_elapsed_ms observed_elapsed_ms observed_unix_ms'), service, ready: bool });
const disks = array(schema({ id, ...fields('before_runtime_start fsck_ok', bool),
  ...fields('journal_replay_exit fsck_exit'), sha256: hash, error: fingerprint }));
const upgradeInstances = map(id, schema({ instance_id: id, ...fields('pid start_ticks') }));
const upgradeAttempt = schema({
  ...fields('started_ms finished_ms started_monotonic_ms finished_monotonic_ms exit_code'),
  ...fields('injected timed_out', bool), restored_version: version, restored_sha256: hash,
  output: fingerprint, instances: upgradeInstances, guest_boot_ids: map(id, id),
  handoff: schema({ state: oneOf(words('committed rolled_back')), operation_id: id, acknowledged_survivors: array(id) }),
});
const storageObservation = schema(fields('time_ms available_bytes'));
const storageTopUp = schema(fields('before_sample before_bytes allocated_bytes after_bytes'));
const injection = schema({
  ...fields('active_from_ms active_to_ms restored_unix_ms dispatch_ms reported_ms node_ready_ms reset_scheduled_unix_ms ' +
    'platform_return_unix_ms runtime_guard_released_unix_ms pid old_pid exit_code response_status reported_oom_kills ' +
    'oom_kill_delta host_oom_kill_delta allocated_bytes observed_offset_ms restored_offset_ms polls'),
  ...fields('applied restored nearly_full enospc read_only sqlite_io_error pressure_observed heartbeat_ok ' +
    'control_plane_disconnected control_plane_reconnected notice_observed installed stock_installer rollback_verified', bool),
  ...fields('available_bytes max_available_bytes reserve_bytes near_full_start_sample target_bytes ' +
    'min_available_bytes before_available_bytes initial_allocated_bytes memory_oom_kills_before memory_start_sample'),
  near_full_samples: array(storageObservation), top_ups: array(storageTopUp),
  memory_samples: array(schema(fields('time_ms available_bytes oom_kills'))),
  memory_adjustments: array(schema({ ...fields('before_sample before_bytes bytes after_bytes'),
    action: oneOf(words('top-up release')) })),
  ...fields('victim old_boot_id new_boot_id sandbox_id instance_id', id),
  ...fields('before_sha256 after_sha256 candidate_sha256 installer_sha256 checksums_sha256', hash),
  ...fields('before_version after_version candidate_version', version),
  ...fields('details observation_error apply_error restore_error output stderr', fingerprint),
  service, disks, dispatched: array(id), active_sandboxes: array(schema({ id, state: oneOf(words('running paused')) })),
  instances_before: upgradeInstances, instances_after: upgradeInstances, rollback: upgradeAttempt, forward: upgradeAttempt,
  guest_boot_ids_before: map(id, id), guest_boot_ids_after: map(id, id),
  upgrade_probes: map(id, array(schema({ ...fields('requested_ms completed_ms'), boot_id: id }))),
  independent_probe: schema({ ...fields('status exit_code started_ms finished_ms'), sandbox_id: id, sha256: hash, route: fingerprint }),
});
const cohortEntry = schema({ id, instance_id: id, role, sha256: hash });
const diagnosticEntry = schema({ at_ms: finite, message_sha256: hash,
  kind: oneOf(words('sqlite-io-error storage-unavailable filesystem-read-only filesystem-journal-aborted block-io-error ' +
    'upstream-connection-refused upstream-timeout upstream-connection-closed service-stopped service-started other')) });
const faultDiagnostics = schema({ sources: array(schema({
  source: oneOf(words('paperplanes-server paperplanes-node pilot kernel proxy')), available: bool,
  entries: array(diagnosticEntry),
})), error: fingerprint });
const observationEvent = schema({
  ...fields('time_ms elapsed_ms observed_elapsed_ms fault sample_id warm_sample_id final_sample_id initial_sample_id ' +
    'confirmation_sample_id before_sample_id measured_ms pid unix_ms status duration_ms exit_code ' +
    'runtime_requested_elapsed_ms runtime_observed_elapsed_ms'),
  ...fields('run_failed run_incomplete terminal', bool),
  operation, outcome, name: scenario, service, boot_id: id, run_id: id, id, injection, diagnostics: faultDiagnostics,
  cohort: array(cohortEntry), ...fields('fleet ids', array(id)),
  runtime_sha256: hash, runtime_build: runtimeBuild, pilot_sha256: hash, pilot_version: pilotVersion,
  pilot_build: pilotBuild, host_helper_sha256: hash, runner_network: runnerNetwork, hook_failure: hookFailure,
});

export function archiveEvent(row) {
  const observation = ['soak', 'clone-init'].includes(row.operation) ||
    row.operation === 'fault' && (row.hook_failure || ['inject', 'injection-result', 'platform-return', 'generation-observed',
      'audit-samples', 'runtime-build', 'node-probe-before', 'node-probe-after', 'diagnostics'].includes(row.outcome));
  return observation ? observationEvent(row) : apiEvent(row);
}

const auditCheck = (value) => Array.isArray(value) ? array(finding)(value) : resourceAudit(value);
const checkSchemas = {
  'pre-fault sandboxes survived': array(id),
  'pre-fault sandbox processes and guests preserved': array(schema({ id, boot_id: id,
    ...fields('pid start_ticks command_gap_ms rollback_command_gap_ms forward_command_gap_ms') })),
  'service process replaced': generation, 'three fresh create and exec round trips': recovery,
  'no fault resource leaks': auditCheck, 'launch disk credit balance': creditCheck, 'SQLite quick_check': quickCheck,
  'surviving sentinels preserved': array(id), 'selected VMM gone': id, 'no unexpected non-victim deaths': array(id),
  'VMM cohort available': oneOf(new Set(['VMM loss requires a seeded victim and a separate agent or parked sentinel'])),
  'VMM victim available': id,
  'same writable state filesystem recovered': schema({ before: mountState, after: mountState }),
  'post-hook writable state mount': mountState,
  'post-hook SQLite quick_check': quickCheck, 'post-hook API health': finite,
  'offline disk integrity before node cleanup': array(schema({ id, sha256: hash })),
  'pre-fault sandbox VMMs gone': array(schema({ sandbox_id: id, present: bool })), 'warm pool repopulated': id,
  'runner lost transport during partition': array(archiveEvent),
  'independent data-plane probe remained available': schema({ expected_sha256: hash }),
  'guest OOM killed the workload and spared the sandbox': injection,
  'host memory was pressured without an OOM kill': injection, 'host skew was observed and the clock restored': injection,
  'create behavior during confirmed storage fault': schema({ ...fields('attempts committed rejected'), ok: bool }),
  'existing agent sandboxes served while controller was unreachable': offline,
  'existing guest work served throughout the held fault': offline,
  'local data plane available during injected interval': probeSummary,
  'new creates receive the Spot drain reason': array(archiveEvent),
  'existing guest service or verified state-mount outage': schema({ api_offline: bool, guest_exec: archiveEvent }),
};
const faultCheck = (value) => schema({ name: oneOf(checkNames), passed: bool,
  evidence: Object.hasOwn(checkSchemas, value?.name) ? checkSchemas[value.name] : fingerprint })(value);
const fault = schema({
  ...fields('index at hold start end elapsed_start_ms elapsed_end_ms sli_end_elapsed_ms admission_pause_elapsed_ms ' +
    'admission_pause_unix_ms injection_unix_ms generation_observed_unix_ms recovery_ms'),
  name: scenario, status, preserves_node: bool, checks: array(faultCheck), recovery, probes: probeSummary, probes_during: probeSummary,
  generation, generation_before: schema({ service, ...fields('pid unix_ms elapsed_ms') }), injection, offline_sli: offline, resource_audit: resourceAudit, leaks: array(finding),
  sentinel_heartbeats: array(archiveEvent), storage_admissions: array(archiveEvent),
  interval_continuity: schema({ sentinels: array(id), events: array(archiveEvent) }),
  boot_transition: schema({ old_boot_id: id, new_boot_id: id }),
  ...fields('before fleet_before_injection pendingRetirementAtStart vmm_targets unexpected_deaths', array(id)),
  reboot_timing: schema(fields('reset_unix_ms platform_return_unix_ms platform_ms end_to_end_ms')),
  state_mount_outages: array(schema({ unix_ms: finite, mount: mountState })),
  storage_proxy_samples: array(schema({ unix_ms: finite, unavailable: bool })),
});

const latency = schema(fields('n p50 p95 p99 p999'));
const outcomes = fields('attempts success failed success_rate');
const sli = schema({
  create: schema({ ...outcomes, ...fields('capacity gross_success_rate capacity_rate'), latency_ms: latency,
    capacity_by_scope: map(scope, finite) }),
  exec: schema({ ...outcomes, customer_timeouts: finite, latency_ms: latency }),
  file_transfer: schema({ ...outcomes, upload: schema(outcomes), download: schema(outcomes) }),
  delete: schema({ ...outcomes, already_absent: finite }), pause: schema(outcomes), resume: schema(outcomes),
  survival: schema(fields('unexpected_deaths planned_deaths sandbox_hours deaths_per_1000_hours zero_death_95pct_upper_per_1000_hours')),
});
const trend = schema(fields('unix_ms node_rss_kib node_fds server_rss_kib server_fds vmm_fds vmm_rss_kib netns ' +
  'conntrack sandbox_free_bytes state_free_bytes', numeric));
const hostInterruption = schema({ ...fields('started_unix_ms recovered_unix_ms elapsed_start_ms elapsed_end_ms ' +
  'observed_unix_ms last_host_sample_unix_ms fault'), cause, terminal: bool, old_boot_id: id, new_boot_id: id,
  notice_status: oneOf(words('observed not-observed unknown')), affected_operations: map(operation, finite) });
const packageCheck = schema({ held_since_unix_seconds: finite, error });
const packages = schema({ runner: packageCheck, fixture: packageCheck });
const knee = schema({ last_pass: finite, lower_bound: bool, first_fail: finite, bracketed: bool });
const archiveNames = { inputs: 'run-inputs.json', events: 'events.jsonl.gz', host: 'host.jsonl.gz' };
const evidenceFiles = schema({ ...Object.fromEntries(Object.entries(archiveNames).map(([kind, name]) =>
  [kind, oneOf(new Set([name]))])), ...fields('inputs_sha256 events_sha256 host_sha256', hash) });
export const archiveReport = schema({
  ...fields('evidence_format fraction_requested fraction_actual target duration_ms maximum_sandbox_hours steady_all_roles_ms ' +
    'measured_ms started_unix_ms telemetry_errors last_host_sample_unix_ms free_sandbox_bytes_delta'),
  run_id: id, pairing: id, provenance, revision: matches(hex), hooks_verified: bool, run_incomplete: bool,
  host: metadata, knee, density_report: fingerprint, roles: array(array(role)), raw_evidence: evidenceFiles,
  runner_network: schema({ density: runnerNetwork, start: runnerNetwork, finish: runnerNetwork }),
  ...fields('baseline warmed final_checkpoint', archiveHost), final_leaks: array(finding), final_credits: creditCheck,
  ...fields('error cleanup_error host_state_error archive_error', error),
  package_guard: schema({ before: packages, after: packages }),
  clone_init: schema({ status, evidence: schema({ passed: bool }) }),
  recovery_probes: schema({ ...fields('interval_ms admission_limit'), slot_reserved: bool }),
  faults: array(fault), host_interruptions: array(hostInterruption),
  host_trends: array(schema({ ...fields('customers vms samples'), first: trend, last: trend })),
  slis: schema({ steady: sli, all: sli }),
  gate: schema({ status, mode: oneOf(words('release local')), failed: array(oneOf(gateNames)), insufficient: array(oneOf(gateNames)) }),
  gate_evidence: schema({ revision: matches(hex), helperSha256: hash, cloneStatus: status,
    ...fields('format roleOverlapMs'),
    ...fields('hooksVerified archived completed runFailed finalVerified interrupted runtimeBuildVerified upgradeRequired runnerNetworkVerified', bool) }),
});

const upgradeCredentialPath = oneOf(words('/etc/paperplanes-bench/credentials/operate /etc/paperplanes-bench/credentials/operate.token'));
const hookManifest = schema({ ...fields('executable_sha256 redacted_inputs_sha256', hash), input_count: finite, verified: bool,
  operate_token_file: upgradeCredentialPath });
export const verifiedHookManifest = (value) => value?.verified === true &&
  (value.operate_token_file === undefined || upgradeCredentialPath(value.operate_token_file) !== undefined) &&
  isDeepStrictEqual(value, hookManifest(value));
const manifest = schema({ run_id: id, evidence_format: finite, replay_version: finite, host_helper_sha256: hash,
  clone_hook_evidence: hookManifest, pilot_build: pilotBuild,
  runtime_releases: schema({ releases: array(schema({ version: pilotVersion, draft: bool,
    published_at: matches(publishedAtPattern) })), candidate: releaseBuild,
    predecessors: array(releaseBuild), staged_baseline: releaseBuild }),
  options: schema({ ...fields('seconds fraction probe-interval-ms clone-at max-command-gap-ms', numeric), release: bool, local: bool,
    'staged-runtime-baseline': matches(stagedBaselinePattern) }),
  density: schema({ host: metadata, knee, hold_ms: finite, tier: oneOf(words('agent')), completed_at: fingerprint, runner_network: runnerNetwork,
    knee_policy: oneOf(words('steady-state')) }),
  fault_plan: array(schema({ name: scenario, ...fields('index at hold'), hook_evidence: hookManifest })),
});

function readInputFile(path, limit) {
  try {
    const resolved = realpathSync(path);
    const info = lstatSync(resolved);
    if (info.isFile() && info.size <= limit) return readFileSync(resolved);
  } catch {
    // A hook can refer to a file on another host.
  }
}

const modes = words('window runner spot upgrade crash');
export function publicHookSettings(config) {
  const settings = {};
  if (!config || typeof config !== 'object' || Array.isArray(config)) return settings;
  // Explicit order makes the digest independent of JSON key order.
  for (const key of ['port', 'timeout_seconds', 'hold_seconds', 'expected_status']) {
    if (Number.isSafeInteger(config[key]) && config[key] >= 0) settings[key] = config[key];
  }
  if (Number.isSafeInteger(config.api_port) && config.api_port >= 1 && config.api_port <= 65535) {
    settings.api_port = config.api_port;
  }
  for (const key of ['checksums_sha256', 'installer_sha256']) {
    if (typeof config[key] === 'string' && /^[0-9a-f]{64}$/.test(config[key])) settings[key] = config[key];
  }
  if (typeof config.release === 'string' && /^v?\d+\.\d+\.\d+(-[a-z]+\.\d+)?$/.test(config.release)) {
    settings.release = config.release;
  }
  return settings;
}

const publicCommandArguments = words('-n -B --no-block --user start stop restart reload suspend resume status ' +
  'true false paperplanes-server paperplanes-node pilot.service');
const commandKeys = { window: ['apply', 'restore'], runner: ['apply', 'restore'], spot: ['verify', 'restore'],
  upgrade: [], crash: [] };
export const stockAdapterConfigKeys = {
  window: ['apply', 'restore', 'verify'],
  runner: ['apply', 'restore', 'verify', 'host', 'host_script', 'marker_token_file', 'remote_script_sha256'],
  spot: ['verify', 'restore', 'port'],
  upgrade: ['installer', 'artifacts', 'release', 'installer_sha256', 'checksums_sha256', 'operate_token_file', 'api_port'],
  crash: ['host', 'host_script', 'disk_check', 'remote_script_sha256'],
};

function fileIdentity(path, limit) {
  if (typeof path !== 'string' || !isAbsolute(path)) return;
  const content = readInputFile(path, limit);
  if (content) return { path_sha256: sha256(path), content_sha256: sha256(content) };
}

function publicCommand(argv) {
  if (!Array.isArray(argv) || !argv.length) return;
  const executable = fileIdentity(argv[0], 32 * 1024 * 1024);
  if (!executable) return;
  const args = argv.slice(1).map((arg) => publicCommandArguments.has(arg) ? arg :
    typeof arg === 'string' && /\.(?:mjs|js|py|sh)$/.test(arg) ? fileIdentity(arg, 1024 * 1024) : undefined);
  if (args.every((arg) => arg !== undefined)) return { executable, args };
}

function adapterSettings(mode, config) {
  const settings = publicHookSettings(config);
  if (!object(config)) return { settings, verified: false };
  const commands = Object.fromEntries([...new Set([...commandKeys[mode], 'verify', 'restore', 'apply'])]
    .filter((key) => Object.hasOwn(config, key)).map((key) => [key, publicCommand(config[key]) ?? null]));
  const files = {};
  let verified = commandKeys[mode].every((key) => commands[key]) && Object.values(commands).every(Boolean);
  if (mode === 'upgrade') {
    files.installer = fileIdentity(config.installer, 1024 * 1024) ?? null;
    files.checksums = typeof config.artifacts === 'string'
      ? fileIdentity(join(config.artifacts, 'SHA256SUMS'), 1024 * 1024) ?? null : null;
    const credential = upgradeCredentialPath(config.operate_token_file);
    if (credential) settings.operate_token_file = credential;
    verified &&= Boolean(settings.release && files.installer?.content_sha256 === settings.installer_sha256 &&
      files.checksums?.content_sha256 === settings.checksums_sha256 && credential &&
      (config.api_port === undefined || settings.api_port !== undefined));
  }
  if (mode === 'runner' || mode === 'crash') {
    for (const name of mode === 'runner' ? ['host_script'] : ['host_script', 'disk_check']) {
      files[name] = fileIdentity(config[name], 1024 * 1024) ?? null;
    }
    // The same path can name different files on the runner and over SSH.
    // Require locally available sources and matching declared remote digests.
    const remote = config.remote_script_sha256;
    verified &&= typeof config.host === 'string' && /^[a-zA-Z0-9_.@:-]+$/.test(config.host) &&
      Object.entries(files).every(([name, file]) => file && file.content_sha256 === remote?.[name]);
    if (typeof config.host === 'string') files.route_sha256 = sha256(config.host);
  }
  verified &&= Object.keys(config).every((key) => stockAdapterConfigKeys[mode].includes(key));
  return { settings, commands, files, verified };
}

const stockAdapterHash = sha256(readFileSync(new URL('./hooks.py', import.meta.url)));

export function hookEvidence([executable, ...args]) {
  const maxConfigBytes = 1024 * 1024;
  const program = fileIdentity(executable, 32 * maxConfigBytes);
  const mode = args.at(-2);
  const configPath = args.at(-1);
  const stockScript = args.length === 3 ? fileIdentity(args[0], maxConfigBytes) : undefined;
  const stock = modes.has(mode) && ((args.length === 2 && program?.content_sha256 === stockAdapterHash) ||
    stockScript?.content_sha256 === stockAdapterHash);
  const inputs = (stock ? args.slice(0, -2) : args).map((arg) => fileIdentity(arg, maxConfigBytes) ?? null);
  let adapter;
  if (stock && typeof configPath === 'string' && isAbsolute(configPath)) {
    try {
      const contents = readInputFile(configPath, maxConfigBytes);
      adapter = adapterSettings(mode, contents && JSON.parse(contents));
    } catch {
      adapter = { verified: false };
    }
  }
  const verified = Boolean(program && inputs.every(Boolean) && (!stock || adapter?.verified === true));
  return { executable_sha256: program?.content_sha256 ?? null, verified,
    ...(verified && adapter?.settings.operate_token_file && { operate_token_file: adapter.settings.operate_token_file }),
    redacted_inputs_sha256: sha256(JSON.stringify({ program, mode: stock ? mode : undefined,
      inputs, adapter })), input_count: args.length };
}

async function contentDigest(path) {
  try {
    const info = lstatSync(path);
    if (info.isSymbolicLink()) return sha256(readlinkSync(path, { encoding: 'buffer' }));
    if (!info.isFile()) return null;
    return await fileDigest(path);
  } catch (error) {
    if (error.code === 'ENOENT') return null;
    throw error;
  }
}

async function harnessProvenance(sourceDirectory) {
  const runGit = (args) => git('git', ['--no-optional-locks', ...args], {
    cwd: sourceDirectory, maxBuffer: 32 * 1024 * 1024,
  });
  const revision = await runGit(['rev-parse', 'HEAD']).then(({ stdout }) => stdout.trim(), () => null);
  if (!revision || !hex.test(revision)) return { provenance: 'unavailable', revision: null };
  const { stdout } = await runGit(['status', '--porcelain=v1', '-z', '--no-renames', '--untracked-files=all']);
  const changes = stdout.split('\0').filter(Boolean);
  if (!changes.length) return { provenance: 'clean', revision };
  const changed_files = await Promise.all(changes.map(async (entry) => {
    const path = entry.slice(3);
    return { path_sha256: sha256(path), sha256: await contentDigest(join(sourceDirectory, path)) };
  }));
  return { provenance: 'dirty', revision, changed_files };
}

export async function archiveInputs(out, inputs, sourceDirectory = cwd) {
  const harness = await harnessProvenance(sourceDirectory);
  writeFileSync(join(out, 'run-inputs.json'),
    JSON.stringify({ ...manifest(inputs), provenance: harness.provenance, harness, node_version: process.version }, null, 2) + '\n',
    { mode: 0o600 });
  writeFileSync(join(out, 'events.jsonl'), '', { mode: 0o600 });
  writeFileSync(join(out, 'host.jsonl'), '', { mode: 0o600 });
  return { provenance: harness.provenance, revision: harness.revision };
}

async function fileDigest(path) {
  const hash = createHash('sha256');
  for await (const chunk of createReadStream(path)) hash.update(chunk);
  return hash.digest('hex');
}

async function archiveRows(path, expected) {
  const checksum = createHash('sha256');
  const tap = new Transform({
    transform(chunk, _encoding, done) { checksum.update(chunk); done(null, chunk); },
  });
  const input = compose(createReadStream(path), tap, createGunzip());
  const rows = [];
  for await (const line of createInterface({ input, crlfDelay: Infinity })) {
    rows.push(JSON.parse(line));
  }
  if (checksum.digest('hex') !== expected) throw new Error('Observation stream digest mismatch');
  return rows;
}

export async function readVerifiedArchive(directory, report) {
  const evidence = report.raw_evidence;
  if (!evidence || !Object.entries(archiveNames).every(([kind, name]) =>
    evidence[kind] === name && hash(evidence[kind + '_sha256']) !== undefined)) return;
  try {
    const input = readFileSync(join(directory, archiveNames.inputs));
    if (sha256(input) !== evidence.inputs_sha256) return;
    const manifest = JSON.parse(input);
    if (!id(manifest.run_id) || manifest.run_id !== report.run_id || manifest.evidence_format !== report.evidence_format ||
        manifest.provenance !== 'clean' || manifest.harness?.provenance !== 'clean' ||
        manifest.harness.revision !== report.revision || manifest.host_helper_sha256 !== report.host?.helper_sha256 ||
        !verifiedHookManifest(manifest.clone_hook_evidence) || !Array.isArray(manifest.fault_plan) ||
        !manifest.fault_plan.every((fault) => !fault.hook_evidence || verifiedHookManifest(fault.hook_evidence))) return;
    const [events, host] = await Promise.all(['events', 'host'].map((kind) =>
      archiveRows(join(directory, archiveNames[kind]), evidence[kind + '_sha256'])));
    const boundary = events.filter(({ operation, outcome }) =>
      operation === 'soak' && (outcome === 'start' || outcome === 'finish'));
    if (boundary.length !== 2 || boundary[0].outcome !== 'start' || boundary[1].outcome !== 'finish' ||
        boundary.some((row) => row.run_id !== manifest.run_id)) return;
    const files = Object.entries(archiveNames).map(([kind, name]) => ({ name, sha256: evidence[kind + '_sha256'] }));
    return { manifest, events, host, files };
  } catch {
    return;
  }
}

export async function verifyArchive(directory, report) {
  return Boolean(await readVerifiedArchive(directory, report));
}

export async function archiveLogs(out) {
  for (const file of ['events.jsonl', 'host.jsonl']) {
    const path = join(out, file);
    const target = path + '.gz';
    const temporary = target + '.tmp';
    await pipeline(createReadStream(path), createGzip(), createWriteStream(temporary, { mode: 0o600 }));
    renameSync(temporary, target);
  }
  return Object.fromEntries((await Promise.all(Object.entries(archiveNames).map(async ([kind, name]) =>
    [[kind, name], [kind + '_sha256', await fileDigest(join(out, name))]]))).flat());
}
