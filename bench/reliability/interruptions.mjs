import { readFileSync } from 'node:fs';

const terminalCauses = new Set(['spot-reclaim', 'backstop-termination', 'host-terminated', 'host-stopped']);
const noticeStatuses = new Set(['observed', 'not-observed', 'unknown']);
export const platformReturnTimeoutMs = 30 * 60_000;

export function rebootTiming(resetAt, platformAt, recoveryMs = null) {
  const platform_ms = Number.isSafeInteger(platformAt) && platformAt >= resetAt ? platformAt - resetAt : null;
  return { reset_unix_ms: resetAt, platform_return_unix_ms: platform_ms === null ? null : platformAt,
    platform_ms, end_to_end_ms: platform_ms === null || recoveryMs === null ? null : platform_ms + recoveryMs };
}

export function readHostState(path, { runId, startedUnixMs, lastHostReceived, now }) {
  let source;
  try {
    source = readFileSync(path, 'utf8');
  } catch (error) {
    if (error.code === 'ENOENT') return;
    throw new Error('Could not read host state: ' + error.code);
  }
  let state;
  try {
    state = JSON.parse(source);
  } catch {
    throw new Error('Host state must be a JSON object');
  }
  const { run_id, cause, interrupted_unix_ms, notice_status = 'unknown' } = state ?? {};
  if (run_id !== runId || !terminalCauses.has(cause) || !noticeStatuses.has(notice_status) ||
      !Number.isSafeInteger(interrupted_unix_ms) || interrupted_unix_ms < startedUnixMs || interrupted_unix_ms > now) {
    throw new Error('Host state requires the current run ID, a terminal cause, a valid interruption time and notice status');
  }
  if (!Number.isSafeInteger(lastHostReceived)) throw new Error('Host state requires a successful host sample');
  if (interrupted_unix_ms <= lastHostReceived) {
    throw new Error(`Host state is inconsistent: claimed loss at ${interrupted_unix_ms} is at or before the last successful host sample at ${lastHostReceived}`);
  }
  return { cause, terminal: true, started_unix_ms: interrupted_unix_ms, observed_unix_ms: now,
    elapsed_start_ms: interrupted_unix_ms - startedUnixMs, last_host_sample_unix_ms: lastHostReceived, notice_status };
}

export function rebootInterruption(fault, runStartedUnixMs) {
  if (!fault.firstNewBoot || !['reboot', 'crash-host'].includes(fault.name)) return;
  const observed = fault.firstNewBoot.received_unix_ms;
  const start = fault.injection?.reset_scheduled_unix_ms ?? fault.lastOldBootUnixMs ?? fault.start;
  const end = fault.reboot_timing?.platform_return_unix_ms ?? observed;
  const started = Math.max(fault.start, Math.min(start, observed));
  return { cause: fault.name, terminal: false, started_unix_ms: started, recovered_unix_ms: end,
    elapsed_start_ms: started - runStartedUnixMs, elapsed_end_ms: end - runStartedUnixMs,
    last_host_sample_unix_ms: fault.lastOldBootUnixMs ?? null, fault: fault.index,
    old_boot_id: fault.oldBoot, new_boot_id: fault.firstNewBoot.boot_id };
}

export function hostInterruptionFor(event, interruptions) {
  const end = event.elapsed_ms + (event.duration_ms ?? 0);
  const terminal = interruptions.find((item) => item.terminal);
  if (terminal) {
    if (event.elapsed_ms >= terminal.elapsed_start_ms) return terminal;
    const lastLive = Number.isSafeInteger(terminal.last_host_sample_unix_ms)
      ? terminal.elapsed_start_ms - (terminal.started_unix_ms - terminal.last_host_sample_unix_ms)
      : terminal.elapsed_start_ms;
    // A response received before the cutoff is evidence of the data plane's behavior.
    if (event.outcome === 'failed' && end > lastLive && (!event.status || end >= terminal.elapsed_start_ms)) {
      return terminal;
    }
  }
  if (event.outcome !== 'failed') return;
  return interruptions.find((item) => !item.terminal && item.elapsed_start_ms < item.elapsed_end_ms &&
    end >= item.elapsed_start_ms && event.elapsed_ms < item.elapsed_end_ms);
}
