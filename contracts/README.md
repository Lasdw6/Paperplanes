# Contracts

- The [runtime HTTP API v0](runtime-api/v0/openapi.yaml) uses the /v0 path prefix.
- The [hosted runtime extension](runtime-api/hosted-v1/README.md) defines the proposed private management and direct data authorization contracts.
- The [hosted elastic server contract](runtime-api/hosted-elastic-v1/README.md) defines closing, emptying and retiring one server.
- The [workload profile v0 schema](profile/v0/profile.schema.json) uses schema_version v0.

Changes within v0 must be additive and preserve existing semantics. Clients
should tolerate unknown response fields and handle unfamiliar error codes
generically. Removing fields or operations, requiring new inputs, or changing
existing semantics requires v1. Pilot pins the runtime API contract it uses.

The node protocol and snapshot format each carry their own version, starting at
v0. Before rolling upgrades, runtime components must negotiate a shared node
protocol version. Snapshot restore must check the snapshot format, VMM version,
and CPU compatibility.

Regenerate the checked-in contracts from the workspace root:

~~~sh
cargo run --quiet -p pp-api --example export_openapi
cargo run --quiet -p pp-profile --example export_schema
~~~

Each export writes the contract it owns. Workspace tests check both files for
drift and run the sandbox lifecycle over HTTP.
