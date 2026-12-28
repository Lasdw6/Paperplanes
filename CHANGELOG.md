# Changelog

## Unreleased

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
