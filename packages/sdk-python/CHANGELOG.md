# Changelog

## Unreleased

- Runtime handles from create and `exchange_access()` can reconnect after a same-ID restore to a higher generation on a customer-pinned HTTPS origin.
- Commands and uploads with uncertain results raise `OutcomeUnknownError` so the caller can check the sandbox before trying again.
- Runtime bindings can include the placement generation when the server provides it.
