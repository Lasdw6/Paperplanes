import { execFile } from 'node:child_process';
import { createHash } from 'node:crypto';
import { createReadStream, createWriteStream, lstatSync, readFileSync, readlinkSync, renameSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { pipeline } from 'node:stream/promises';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { createGzip } from 'node:zlib';
import { scenarios } from './results.mjs';

const git = promisify(execFile);
const cwd = fileURLToPath(new URL('../../', import.meta.url));
const sha256 = (data) => createHash('sha256').update(data).digest('hex');
const digest = (data) => 'sha256:' + sha256(data);
const uuid = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const hex = /^(?:[0-9a-f]{40}|[0-9a-f]{64})$/;
const words = (text) => new Set(text.trim().split(/\s+/));

const numbers = words('evidence_format time_ms elapsed_ms duration_ms started_ms fault status exit_code index start end pid fds ' +
  'old_pid new_pid requested unix_ms runner_unix_ms measured_ms started_unix_ms elapsed_start_ms elapsed_end_ms ' +
  'sli_end_elapsed_ms completed_elapsed_ms admission_pause_unix_ms admission_pause_elapsed_ms injection_unix_ms ' +
  'generation_observed_unix_ms dispatch_ms reported_ms node_ready_ms audit_started_ms reset_scheduled_unix_ms ' +
  'last_host_sample_unix_ms interrupted_unix_ms recovered_unix_ms observed_unix_ms restored_unix_ms elapsed_end_ms recovery_ms ' +
  'active_from_ms active_to_ms finished_ms reset_unix_ms platform_return_unix_ms platform_ms end_to_end_ms round_trip_ms ' +
  'seconds hold at max_ms interval_ms admission_limit target last_pass fraction_requested fraction_actual maximum_sandbox_hours ' +
  'steady_all_roles_ms telemetry_errors free_sandbox_bytes_delta sandbox_hours planned_deaths unexpected_deaths ' +
  'deaths_per_1000_hours zero_death_95pct_upper_per_1000_hours attempts success capacity already_absent failed success_rate ' +
  'gross_success_rate capacity_rate customer_timeouts n p50 p95 p99 p999 create_attempts capacity_rejections verified_round_trips ' +
  'sentinels verified_sentinels tombstones created_at_ms diagnostic_monotonic_ms available_bytes free_inodes ' +
  'available_mib capacity_mib granted_mib refill_mib_per_second lower_mib upper_mib slot disk_credit_mib');
const booleans = words('passed retry ready terminal release local applied restored interrupted slot_reserved losesFleet preserve ' +
  'storage available held pilot hook internal writable read_only restarted ok before_runtime_start fsck_ok ' +
  'control_plane_disconnected control_plane_reconnected nearly_full enospc sqlite_io_error stock_installer installed ' +
  'refused_under_load pressure_observed heartbeat_ok notice_observed checked run_incomplete');
const tokens = words('operation outcome status phase role name cause notice_status mode code scope resource state provenance kind ' +
  'quick_check reason failed insufficient');
const identities = words('id run_id key attempt_id instance_id sandbox_id pairing boot_id old_boot_id new_boot_id victim ' +
  'before pendingRetirementAtStart fleet_before_injection vmm_targets dispatched mock_victim slow_missing uuid');
const hashes = words('sha256 helper_sha256 host_helper_sha256 marker_expected_sha256 marker_observed_sha256 ' +
  'executable_sha256 redacted_inputs_sha256 patch_sha256 binary_sha256 revision');
const structures = words('host services baseline warmed final_checkpoint slis all steady gate releaseGate recovery_probes ' +
  'faults checks evidence recovery injection probes probes_during reboot_timing resource_audit type ' +
  'host_interruptions host_trends affected_operations package_guard after before results value clone_init file_transfer ' +
  'create exec upload download delete survival latency_ms capacity_by_scope current final_credits launch_credits sqlite ' +
  'active labels state_mount state_fs sandbox_fs node_diagnostics instances jails cgroups mounts netns host_veths taps ' +
  'network network_ownership prepared details diskstats rss_kib independent_probe disks offline_sli ' +
  'knee options density fault_plan hook_evidence clone_hook_evidence raw_evidence unattributed_network');
const diagnostics = words('error stderr message host_state_error cleanup_error archive_error observation_error apply_error ' +
  'restore_error stdout command storage_dir density_report kernel profile flags device source options_text');
const operations = words('create exec pause resume upload download delete survival host-interruption host-sample recovery-probe ' +
  'runner-transport fault');
const services = words('paperplanes-node paperplanes-server pilot');
const scopes = words('host tenant node account global missing runtime');
const labels = new Set(['bench.reliability.run', 'bench.reliability.role']);
const counts = words('VmRSS RssAnon RssFile capacity_rejections input_count');
const allowed = new Set([...Object.keys(scenarios), ...operations, ...services, ...scopes, ...words(
  'start inject ok failed retry-failed retried absent capacity timeout retired planned-loss death reconciled replayed ' +
  'did-not-recover recovered unobserved pass fail complete incomplete flagged interrupted running paused ci agent parked pairing ' +
  'probe-cleanup probe-reconcile fsync-marker heartbeat fixture install test customer-timeout stock local release clean dirty ' +
  'unavailable backstop-termination spot-reclaim host-terminated host-stopped observed not-observed unknown disk netns veth ' +
  'capacity_exceeded storage_unavailable ECONNRESET ECONNREFUSED ETIMEDOUT EPIPE AbortError TimeoutError')]);
for (const token of [
  'fault applied', 'service process replaced', 'three fresh create and exec round trips', 'recovery probe execution',
  'injector restored the faulted path', 'adapter observed the fault window', 'create behavior during confirmed storage fault',
  'existing guest exec during storage fault', 'storage impairment confirmed', 'controller connection loss confirmed',
  'controller connection restored', 'Pilot service process replaced', 'existing agent sandboxes served while controller was unreachable',
  'local data plane available during injected interval', 'guest OOM killed the workload and spared the sandbox',
  'host was pressured without an OOM kill', 'host memory was pressured without an OOM kill',
  'host skew was observed and the clock restored', 'existing guest work served throughout the held fault',
  'runner lost transport during partition', 'independent data-plane probe remained available',
  'consumer observed the interruption notice', 'new creates receive the Spot drain reason', 'next version installed under load',
  'host boot ID changed', 'offline disk integrity before node cleanup', 'no fault resource leaks',
  'same writable state filesystem recovered', 'pre-fault sandbox VMMs gone', 'warm pool repopulated', 'selected VMM gone',
  'surviving sentinels preserved', 'launch disk credit balance', 'SQLite quick_check', 'fault execution and observation',
  'injector restoration reported', 'post-hook writable state mount', 'post-hook SQLite quick_check', 'post-hook API health',
  'no eligible probes', 'capacity rejected every eligible probe', 'fewer than three consecutive successful probes',
  'no configured admission slot beyond the workload target', 'replacement generation unobserved',
  'host lost', 'fault execution or observation incomplete', 'soak ended before reconciliation grace elapsed',
  'retirement reconciliation deadline elapsed', 'unattributed network resources', 'SQLite inventory unavailable',
  'node diagnostics unavailable', 'host resource inventory unavailable', 'confirmation snapshot unavailable',
  'initial audit snapshot unavailable', 'spot interruption', 'clean harness provenance', 'create success', 'exec success',
  'capacity headroom', '100 sandbox-hours', 'sandbox survival', '1000 successful creates', '2000 execs', '24 hours of soak',
  'create latency p50', 'create latency p99', 'create latency p999', 'final resource checkpoint', 'final resource leaks',
  'clone-init validation', 'three simultaneous workload roles', 'uninterrupted soak', 'run, cleanup, telemetry or clone-init validation',
]) allowed.add(token);

const finding = /^(?:SQLite active|node slot and disk grant|jailer directory|cgroup|VMM|jailer mount|veth\/slot|TAP\/network namespace|unacknowledged create|pending reservation|untracked cgroups|untracked jails) ([0-9a-f-]+)$/;
const networkName = /^(?:pp-[0-9a-f]{32}|ppv[0-9a-f]{11})$/;
const publicFiles = new Set(['run-inputs.json', 'events.jsonl.gz', 'host.jsonl.gz']);

function project(value, field) {
  if (value === null) return null;
  if (Array.isArray(value)) return value.map((item) => project(item, field)).filter((item) => item !== undefined);
  if (typeof value === 'number') return Number.isFinite(value) ? value : undefined;
  if (typeof value === 'boolean') return value;
  if (typeof value === 'string') {
    if ((tokens.has(field) && allowed.has(value)) || (identities.has(field) && uuid.test(value)) ||
        (hashes.has(field) && hex.test(value)) || (['name', 'host_dev', 'namespace', 'netns', 'host_veths'].includes(field) && networkName.test(value)) ||
        (['inputs', 'events', 'host'].includes(field) && publicFiles.has(value)) ||
        (['leaks', 'final_leaks', 'possible_leaks'].includes(field) &&
          (allowed.has(value) || uuid.test(finding.exec(value)?.[1] ?? '')))) return value;
    return digest(value);
  }
  if (value && typeof value === 'object') {
    const entries = [];
    for (const [key, child] of Object.entries(value)) {
      const dynamic = (['active', 'jails', 'cgroups'].includes(field) && uuid.test(key)) ||
        (field === 'taps' && networkName.test(key)) || (field === 'services' && services.has(key)) ||
        (field === 'affected_operations' && operations.has(key)) || (field === 'capacity_by_scope' && scopes.has(key)) ||
        (field === 'labels' && labels.has(key));
      if (dynamic || numbers.has(key) || booleans.has(key) || tokens.has(key) || identities.has(key) || hashes.has(key) ||
          structures.has(key) || diagnostics.has(key) || counts.has(key) ||
          ['leaks', 'final_leaks', 'possible_leaks', 'namespace', 'host_dev', 'inputs', 'events', 'kind'].includes(key)) {
        entries.push([key, project(child, key)]);
      }
    }
    return Object.fromEntries(entries);
  }
}

// Strings outside the typed schema are either discarded (unknown fields) or stored only as digests.
export function archiveEvidence(value) {
  return project(value, 'root');
}

function readInputFile(path, limit) {
  try {
    const info = lstatSync(path);
    if (info.isFile() && info.size <= limit) return readFileSync(path);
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
  for (const key of ['checksums_sha256', 'installer_sha256']) {
    if (typeof config[key] === 'string' && /^[0-9a-f]{64}$/.test(config[key])) settings[key] = config[key];
  }
  if (typeof config.release === 'string' && /^v?\d+\.\d+\.\d+(-[a-z]+\.\d+)?$/.test(config.release)) {
    settings.release = config.release;
  }
  return settings;
}

export function hookEvidence([executable, ...args]) {
  const publicInputs = args.map((arg) => {
    if (modes.has(arg)) return arg;
    const contents = arg.endsWith('.json') && readInputFile(arg, 1024 * 1024);
    if (contents) {
      try {
        return publicHookSettings(JSON.parse(contents));
      } catch {
        return null;
      }
    }
    const script = /\.(?:mjs|js|py|sh)$/.test(arg) && readInputFile(arg, 1024 * 1024);
    return script ? { script_sha256: sha256(script) } : null;
  });
  const program = readInputFile(executable, 32 * 1024 * 1024);
  return { executable_sha256: program ? sha256(program) : null,
    redacted_inputs_sha256: sha256(JSON.stringify(publicInputs)), input_count: args.length };
}

async function contentDigest(path) {
  try {
    const info = lstatSync(path);
    if (info.isSymbolicLink()) return sha256(readlinkSync(path, { encoding: 'buffer' }));
    if (!info.isFile()) return null;
    const hash = createHash('sha256');
    for await (const chunk of createReadStream(path)) hash.update(chunk);
    return hash.digest('hex');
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
  const { stdout: tracked } = await runGit(['ls-tree', '-rz', '--name-only', 'HEAD']);
  const publicPaths = new Set(tracked.split('\0'));
  const changed_files = await Promise.all(changes.map(async (entry) => {
    const path = entry.slice(3);
    return { ...(publicPaths.has(path) ? { path } : { path_sha256: sha256(path) }),
      sha256: await contentDigest(join(sourceDirectory, path)) };
  }));
  return { provenance: 'dirty', revision, changed_files };
}

export async function archiveInputs(out, inputs, sourceDirectory = cwd) {
  const harness = await harnessProvenance(sourceDirectory);
  writeFileSync(join(out, 'run-inputs.json'),
    JSON.stringify({ ...archiveEvidence(inputs), provenance: harness.provenance, harness, node_version: process.version }, null, 2) + '\n',
    { mode: 0o600 });
  writeFileSync(join(out, 'events.jsonl'), '', { mode: 0o600 });
  writeFileSync(join(out, 'host.jsonl'), '', { mode: 0o600 });
  return harness.provenance;
}

export async function archiveLogs(out) {
  for (const file of ['events.jsonl', 'host.jsonl']) {
    const path = join(out, file);
    const target = path + '.gz';
    const temporary = target + '.tmp';
    await pipeline(createReadStream(path), createGzip(), createWriteStream(temporary, { mode: 0o600 }));
    renameSync(temporary, target);
  }
}
