# Sandbox type spec v2

The second spec adds how the sandboxes of a type sleep and wake. Everything else,
such as the endpoints, the canonical form and the approval for internet access,
is as in [the first version](../v1/README.md). A server accepts this spec if its
`capabilities` include `sandbox_type_sleep`. One type can have versions with either
spec.

`sleep` and `on_wake` are both required, so that a default cannot change what was
approved.

| `sleep` field | Values | Meaning |
| --- | --- | --- |
| `mode` | `never`, `fixed` | With `never`, no other field is allowed and `on_wake` must be null |
| `idle_seconds` | 60 to 86400 | Sleep after this long without activity |
| `keep_memory` | true, false | False saves only the disk, and every wake starts from it |
| `max_sleep_seconds` | 60 to 86400 | How long saved memory is kept |
| `allow_background` | true, false | Sleep although background work is running |
| `allow_connections` | true, false | Sleep although TCP connections are open |

`on_wake` is null, or a command with `argv`, `timeout_ms` (1 to 300000) and
`wait_ms` (0 to 10000). `argv` holds at most 64 arguments and 8 KiB in total. The
program name cannot be empty, start with `-` or contain `=`.

A spec outside these limits gets `type_invalid`. One that sleeps gets
`type_sleep_unavailable` from a server where sleep is off.

The settings replace those of the server's profile. A sandbox keeps the settings of
the type version that created it. A new version applies to new sandboxes only.
[Same-host sandbox sleep](../../../../docs/sleep-wake.md) describes what the settings
do.
