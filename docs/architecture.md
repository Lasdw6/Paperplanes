# Runtime architecture

## Server and node

The server owns the HTTP API, scheduling decisions, and SQLite state. The node
owns local VM lifecycle operations through a VMM driver. The same
<code>paperplanes</code> binary provides both roles. Phase 0 runs an embedded
<code>FakeVmm</code> inside the server and registers it as <code>local-fake</code>.
The standalone node serves process health.

The default catalog has one template per workload profile. A profile's ID
identifies its persisted definition and template. Use a new ID to change a
registered definition. Catalog reads return metadata. Profile files declare
resources, guest boot settings, warm starts, lifecycle, admission limits,
readiness checks, and host egress policy. Phase 0 persists these policies
for use by a future node driver. Both health paths (<code>/healthz</code> and <code>/v0/healthz</code>)
report that the process is serving HTTP.

Phase 0 uses one local account scope per installation and one server process
per SQLite state file. The store enforces account scope in its queries and
composite foreign keys. A local file lock guards exclusive server ownership. On restart, the
server reconstructs active fake VMs from SQLite. Deleted rows retain their
idempotency keys so retries return the original creation response.

The local operator provides the runtime bearer token through a file. The
runtime protects sandboxes marked <code>ppr.ignore</code> from mutations and guest
operations. On the console path, Pilot verifies a human's signed approval
before calling delete. Direct runtime clients are administered by the operator.

## Control and data paths

A self-hosted runtime can operate independently. An optional Pilot instance
opens an outbound authenticated connection to the Paperplanes console and
calls the local runtime API when authorized. Guest traffic stays between the
client, the per-host forwarder, and the guest.

Clients will connect to guests through a per-host forwarder. The forwarder
will run in a separate process from the node daemon so rolling daemon upgrades
can preserve established connections. Host networking will deny outbound
guest traffic by default and enforce the workload profile's allowlist.

## VMM and snapshots

The Linux driver will use unmodified upstream Firecracker builds pinned by
version, download URL, and SHA-256. The first deployment target is x86-64 Linux
with KVM. Node protocol and snapshot format versions are independent of HTTP API
versioning.

A snapshot records its format version, VMM identity, VMM build version, and
CPU model. For Firecracker the VMM build version is the pinned Firecracker
version. Placement must check these fields against the destination before
restore. Cross-host and cross-version restore require explicit compatibility
evidence.

## Static binary

On x86-64 Linux, install a musl C toolchain (for example, <code>musl-tools</code>
on Debian or Ubuntu), then build the static runtime:

~~~sh
rustup target add x86_64-unknown-linux-musl
CC_x86_64_unknown_linux_musl=musl-gcc cargo build --locked --release -p paperplanes --target x86_64-unknown-linux-musl
~~~
