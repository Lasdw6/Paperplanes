# Changelog

## Unreleased

- `ppr run` waits up to 45 seconds for its final delete, so a server that is saving the sandbox's files can still finish it.
- A listed runtime address `https://host` also allows `https://extra.host`, the address of an extra server. Any other address still needs its own entry.
- `sleep()` and `wake()` on sandbox and runtime handles, and `ppr sleep` and `ppr wake`. Both are safe to repeat and need a server on 0.1.0-alpha.28 or later.
- Runtime handles from create and `exchangeAccess()` can reconnect after a same-ID restore to a higher generation on a customer-pinned HTTPS origin.
- Commands and uploads with uncertain results raise `OutcomeUnknownError` so the caller can check the sandbox before trying again.
- Runtime bindings can include the placement generation when the server provides it.
