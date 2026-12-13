import { matchesReplay } from './replay.mjs';

const hex = (value, length) => typeof value === 'string' && value.length === length && /^[0-9a-f]+$/.test(value);
const httpsLink = (value) => {
  try {
    const url = new URL(value);
    return url.protocol === 'https:' && !url.username && !url.password;
  } catch {
    return false;
  }
};

const leaseWindowMs = 24 * 3_600_000;
const versionPattern = /^v\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/;
const runIdPattern = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;

export function verifiedLeases(lease, runtimeVersion, replayed) {
  const start = replayed?.start?.time_ms;
  const duration = replayed?.duration;
  if (!runtimeVersion || lease?.runtime_version !== runtimeVersion || !Number.isSafeInteger(start) ||
      !Number.isSafeInteger(duration) || duration <= 0) return false;
  const { started_unix_ms: began, finished_unix_ms: ended } = lease;
  if (!Number.isSafeInteger(began) || !Number.isSafeInteger(ended) ||
      began < start - leaseWindowMs || ended > start + duration + leaseWindowMs || began >= ended) return false;
  if (!runIdPattern.test(lease.run_id) || !Number.isSafeInteger(lease.trials) || lease.trials <= 0 || lease.error ||
      lease.attempts !== lease.trials || lease.success !== lease.trials ||
      !Array.isArray(lease.results) || lease.results.length !== lease.trials ||
      new Set(lease.results.map((trial) => trial.sandbox_id)).size !== lease.trials) return false;
  return lease.results.every((trial) => trial.outcome === 'ok' && !trial.cleanup_error &&
    trial.cleanup_acknowledged === true && typeof trial.sandbox_id === 'string' && trial.sandbox_id.length > 0 &&
    [trial.original_revision, trial.extended_revision, trial.original_expires_ms, trial.extension_acknowledged_ms,
      trial.extended_expires_ms, trial.running_observed_ms, trial.expired_observed_ms].every(Number.isSafeInteger) &&
    trial.original_revision >= 0 && trial.extended_revision === trial.original_revision + 1 &&
    trial.extension_acknowledged_ms >= began && trial.expired_observed_ms <= ended &&
    trial.extension_acknowledged_ms < trial.original_expires_ms &&
    trial.original_expires_ms < trial.running_observed_ms && trial.running_observed_ms < trial.extended_expires_ms &&
    trial.expired_observed_ms >= trial.extended_expires_ms);
}

export function publicationChecks(replayed, report, lease, metadata) {
  const observed = replayed?.start;
  const measured = replayed?.runtime;
  const runtime = metadata.runtime;
  const pilot = metadata.pilot;
  return {
    archive: Boolean(replayed?.duration),
    replay: Boolean(replayed && matchesReplay(replayed, report)),
    leases: verifiedLeases(lease, runtime?.version, replayed),
    artifacts: Boolean([runtime, pilot].every((item) => versionPattern.test(item?.version) && hex(item.commit, 40) &&
      hex(item.binary_sha256, 64) && hex(item.artifact_sha256, 64)) &&
      runtime.version === measured?.tested.version && runtime.commit === measured.tested.commit &&
      runtime.binary_sha256 === measured.tested.binary_sha256 &&
      measured.baseline.binary_sha256 === report.host?.services?.['paperplanes-server']?.sha256 &&
      runtime.artifact_sha256 === runtime.binary_sha256 && pilot.binary_sha256 === observed?.pilot_sha256 &&
      hex(runtime.guest_image_sha256, 64) && httpsLink(metadata.evidence?.soak) && httpsLink(metadata.evidence?.lease)),
  };
}
