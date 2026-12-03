# Runtime architecture

## Server and node

The server owns the HTTP API, scheduling, and SQLite state. The node owns
the microVMs. The same <code>paperplanes</code> binary provides both roles.
The server uses TCP port 8080 by default. The node uses a systemd-activated
Unix socket. The server checks <code>SO_PEERCRED</code> before sending the
node credential. The node validates that credential and
<code>node_protocol_version</code> on each request. Both processes serve
<code>/healthz</code> and <code>/v0/healthz</code>.

Each installation has one local account scope and one server per SQLite
state file. Queries and composite foreign keys enforce the account scope.
A file lock guards exclusive server ownership. The state file lives on a
local filesystem. SQLite uses write-ahead logging so a read-only connection
can serve sandbox lookups while the writer commits. `synchronous=FULL`
flushes committed reservations and readiness updates to durable storage.
An immediate transaction checks both capacity limits and records the
reservation before the node boots a microVM. Pending and ready sandboxes
both count against capacity until cleanup succeeds. A rejected create returns
HTTP 409 and <code>capacity_exceeded</code> with <code>scope</code>,
<code>limit</code>, and <code>current</code> in the error details. The fleet limit uses
<code>server</code>. A workload's <code>admission.max_per_node</code> uses
<code>profile</code> and counts that profile on the selected node. The node
also reserves the profile's memory and disk against per-host headroom.
A rejection at that layer has scope <code>host</code>.

Idempotency keys replay committed create responses for 24 hours, including
after deletion. Admission reclaims an expired key when reusing it. The
server sweeps expired keys on startup and once a minute while running.
A failed boot releases its reservation after the node confirms cleanup. On
restart the server retries cleanup for incomplete reservations it owns.

The runtime token configuration holds SHA-256 digests of randomly generated
bearer tokens. Read scope serves inventory, operate scope allows sandbox
lifecycle and guest operations, and admin scope allows deletion. Pilot
verifies signed human approval before calling delete on the console path.
Direct runtime clients are administered by the local operator. The server
rejects the discovery label <code>ppr.ignore</code> on create.

## Images and guest operations

The installer verifies the upstream bundled Firecracker and jailer release
and the upstream CI guest kernel against [the image manifest](../images/manifest.json).
The root filesystem builder unpacks a digest-pinned Debian Bookworm Slim OCI
image and installs the static <code>pp-guest</code> binary as PID 1. The
result is an ext4 image. A local image can be passed with <code>--rootfs</code>
instead. For an alternate trusted OCI base, pass its digest to
<code>images/build-rootfs.sh</code> with the guest binary and output path.
Use the same Linux tools and guest binary when rebuilding.

Each sandbox has a private fixed-size ext4 root disk on a separate filesystem
from SQLite. The node copies the base image and preallocates all disk blocks.
The agent disk is 4 GiB. The node runs <code>resize2fs</code> before booting
profiles with larger disks. Snapshot and restore staging also reserve space.

The node runs one jailer-managed Firecracker process per VM under a dedicated
UID and GID from the range 200000–204095. Reserve that range for the node
on the host. Each jailer creates a cgroup v2 memory and CPU limit for its VM.
The guest agent uses a host-initiated vsock protocol with bounded messages.
Each operation has one deadline across the handshake, request, and reply.
The API and node each allow up to 128 active guest requests, with one per
VM. Requests above either limit receive an immediate busy response. The
public API carries UTF-8 exec output, replacing invalid bytes.
Raw binary file transfers use <code>application/octet-stream</code>.
The guest agent runs commands as root inside the VM.

## Network isolation

Every VM has a dedicated network namespace, TAP, and a routed veth pair.
The guest IPv4 address and MAC stay fixed on that VM's private link. Each veth pair has its
own transit address in the reserved <code>198.18.0.0/15</code> range. Avoid an
overlap with host routes. Namespace-local nftables chains and a shared host
table implement two stages of NAT. The host table matches each veth name
together with its transit IP. Namespace rules deny forwarding by default and accept
only explicitly allowed IPv4 addresses or CIDRs and TCP destination ports,
plus connection-tracked replies. Host rules deny guest traffic to local
services, other sandbox links, and link-local metadata services. IPv6
forwarding from VMs is denied. Host forwarding must be enabled and existing
host firewall policy can impose additional restrictions. Run one node per
host. The node and its network commands hold a host-wide lock. Startup can
reclaim resources once any surviving network commands release that lock.

The phase 1 allowlist uses addresses and ports. DNS-based policies and
hostname verification using TLS SNI are future work. Guest operations
travel through vsock and do not depend on guest egress. A per-host data
forwarder for client traffic is planned separately.

## Snapshots and recovery

The driver can take a full snapshot while a VM is paused. It preserves
the Firecracker state file, memory file, and a private root disk clone.
The disk is captured with the VM paused. A restored VM gets a fresh
namespace with the same guest-facing network identity. Snapshot metadata
records the snapshot format version, VMM, Firecracker version, and host CPU
model. The driver rejects mismatches before creating destination resources.

Restore leaves the destination paused. On resume, the node waits for the
guest agent via vsock and sends its current wall-clock time. The guest
agent steps <code>CLOCK_REALTIME</code>. Paused VM clock synchronization uses
the same path. Snapshot and restore are node operations in this phase.
The public runtime API exposes cold create, pause, and resume.

The node syncs each VM record before starting the jailer. On restart the node
terminates stale VM cgroups and removes their jail directories, network
namespaces, TAPs, veth links, and nftables tables. The server reconciles its
inventory and releases reservations after the node reports clean state.
Reconciliation runs in the background and continues past individual cleanup
failures. Completed snapshots remain in the sandbox filesystem. Before
isolating its raw restore, the metal validator delegates the API stop and
bounded restart to a systemd watchdog. Installer assets and SQLite
live under <code>/var/lib/paperplanes</code>.

## Control and data paths

A self-hosted runtime operates independently. An optional Pilot instance
opens an outbound authenticated connection to the Paperplanes console and
calls the local API when authorized. Guest traffic stays between the node
and guest. A future host-local forwarder can expose guest services directly
to authorized clients.
