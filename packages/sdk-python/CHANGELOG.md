# Changelog

## Unreleased

- A listed runtime address `https://host` also allows `https://extra.host`, the address of an extra server. Any other address still needs its own entry.
- `https://host`, `https://host/` and `https://host:443` count as the same runtime address.
- `sleep()` and `wake()` on `Sandbox` and `RuntimeSandbox`. Both are safe to repeat and need a server on 0.1.0-alpha.28 or later.
- Runtime handles from create and `exchange_access()` can reconnect after a same-ID restore to a higher generation on a customer-pinned HTTPS origin.
- Commands and uploads with uncertain results raise `OutcomeUnknownError` so the caller can check the sandbox before trying again.
- Runtime bindings can include the placement generation when the server provides it.
