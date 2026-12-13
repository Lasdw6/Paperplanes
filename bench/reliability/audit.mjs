import { setTimeout as sleep } from 'node:timers/promises';
import { missingInventories, sandboxResources, untrackedFindings } from './results.mjs';

export async function confirmResourceAudit(initial, {
  ids, networks, owned, retirements, snapshot, sampleMs, graceMs, budgetMs, signal,
  now = () => performance.now(), wait = sleep,
}) {
  const incomplete = (reason, findings = []) => ({ status: 'incomplete', reason,
    possible_leaks: findings.map(({ description }) => description) });
  const initialMissing = missingInventories(initial);
  if (initialMissing.length) return incomplete(initialMissing.join(', '));

  const resources = (sample) => [...sandboxResources(sample, ids, networks, owned), ...untrackedFindings(sample)];
  const possible = resources(initial);
  if (!possible.length) return { status: 'complete', leaks: [] };

  const observedIds = new Set(possible.map(({ id }) => id));
  const pending = retirements.filter((vm) => observedIds.has(vm.id));
  const firstConfirmation = now() + sampleMs;
  const deadline = now() + budgetMs;
  while (now() < deadline) {
    const attempts = pending.map((vm) => vm.lastDeleteStarted);
    const confirmAt = attempts.reduce((at, started) => Math.max(at, (started ?? -Infinity) + graceMs), firstConfirmation);
    if (confirmAt >= deadline) break;
    if (now() < confirmAt || pending.some((vm) => vm.deleting)) {
      const delay = now() < confirmAt ? confirmAt - now() : sampleMs;
      await wait(Math.min(delay, deadline - now()), undefined, { signal });
      continue;
    }

    let observed;
    try {
      observed = await snapshot(deadline - now());
    } catch {
      signal?.throwIfAborted();
      return incomplete('confirmation snapshot unavailable', possible);
    }
    if (now() >= deadline) break;
    const missing = missingInventories(observed);
    if (missing.length) return incomplete(missing.join(', '), possible);
    if (pending.some((vm, index) => vm.lastDeleteStarted !== attempts[index])) continue;

    const confirmed = new Map(resources(observed).map((finding) => [finding.key, finding.description]));
    const leaks = [...new Set(possible.map(({ key }) => confirmed.get(key)).filter(Boolean))];
    return { status: 'complete', leaks };
  }
  return incomplete('retirement reconciliation deadline elapsed', possible);
}
