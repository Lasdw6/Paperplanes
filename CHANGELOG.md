# Changelog

## Unreleased

## v0.1.0-alpha.25

- A sandbox restored from a backup can keep its ID. The runtime tracks sandbox
  generations and stops and fences the old copy before a replacement starts.

- Restore the gateway address on wake for sandboxes with internet access or an
  egress allowlist. A missing network probe reply logs a warning and preserves
  restored memory.
- Interrupted sleep readiness checks and lost capture replies return retryable
  SleepBusy conflicts after the node confirms the guest can stay awake. These
  cases previously surfaced as driver errors.
- Sleep on slow storage returns a retryable `lifecycle_busy` error that names
  the storage. It previously reported the sandbox as active.
- A failed wake never removes saved memory that can still be restored. A guest
  that does not confirm wake after three tries can start from its disk, under
  the usual memory-loss rules.
