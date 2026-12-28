# Changelog

## Unreleased

- Restore the gateway address on wake for sandboxes with internet access or an
  egress allowlist. A missing network probe reply logs a warning and preserves
  restored memory.
- Interrupted sleep readiness checks and lost capture replies return retryable
  SleepBusy conflicts after the node confirms the guest can stay awake. These
  cases previously surfaced as driver errors.
