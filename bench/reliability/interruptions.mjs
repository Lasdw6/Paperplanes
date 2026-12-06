import { readFileSync } from 'node:fs';

const terminalCauses = new Set(['spot-reclaim', 'backstop-termination', 'host-terminated', 'host-stopped']);
const noticeStatuses = new Set(['observed', 'not-observed', 'unknown']);

export function readHostState(path, { runId, startedUnixMs, now }) {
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
  return { cause, terminal: true, started_unix_ms: interrupted_unix_ms, observed_unix_ms: now,
    elapsed_start_ms: interrupted_unix_ms - startedUnixMs, notice_status };
}

export function rebootInterruption(fault, runStartedUnixMs) {
  if (!fault.firstNewBoot || !['reboot', 'crash-host'].includes(fault.name)) return;
  const observed = fault.firstNewBoot.received_unix_ms;
  const start = fault.injection?.reset_scheduled_unix_ms ?? fault.lastOldBootUnixMs ?? fault.start;
  const end = Math.max(observed, fault.injection?.host_ready_unix_ms ?? observed);
  const started = Math.max(fault.start, Math.min(start, observed));
  return { cause: fault.name, terminal: false, started_unix_ms: started, recovered_unix_ms: end,
    elapsed_start_ms: started - runStartedUnixMs, elapsed_end_ms: end - runStartedUnixMs,
    fault: fault.index, old_boot_id: fault.oldBoot, new_boot_id: fault.firstNewBoot.boot_id };
}

export function hostInterruptionFor(event, interruptions) {
  const end = event.elapsed_ms + (event.duration_ms ?? 0);
  const terminal = interruptions.find((item) => item.terminal);
  if (terminal && (event.elapsed_ms >= terminal.elapsed_start_ms ||
      (event.outcome === 'failed' && end >= terminal.elapsed_start_ms))) return terminal;
  if (event.outcome !== 'failed') return;
  return interruptions.find((item) => !item.terminal && item.elapsed_start_ms < item.elapsed_end_ms &&
    end >= item.elapsed_start_ms && event.elapsed_ms < item.elapsed_end_ms);
}
