# Runtime architecture

## Server and node

The server owns the HTTP API, scheduling, and SQLite state. The node owns
the microVMs. The same <code>paperplanes</code> binary provides both roles.
The server uses TCP port 8080 by default. The node uses a systemd-activated
Unix socket. The server verifies <code>SO_PEERCRED</code> on new connections
before sending the node credential. Each client has its own bounded pool.
Before reusing an idle connection, the server checks its peer credentials and
that the socket path still identifies the same endpoint. The node validates that credential and
<code>node_protocol_version</code> on each request. Both processes serve
<code>/healthz</code> and <code>/v0/healthz</code>.

Each installation has one local account scope and one server per SQLite
state file. Queries and composite foreign keys enforce the account scope.
A file lock guards exclusive server ownership. The state file lives on a
local filesystem. SQLite uses write-ahead logging so a read-only connection
can serve sandbox lookups while the writer commits. `synchronous=FULL`
flushes committed reservations and readiness updates to durable storage.
One writer collects create reservations and readiness updates for up to
3 ms per batch, with at most 128 writes in a transaction. An immediate
transaction uses SQLite as the authority for both capacity limits and
idempotency. Each later claim sees preceding writes in the batch. Pending
and ready sandboxes both count against capacity until cleanup succeeds.

The server starts the VM only after the reservation batch commits. It
returns HTTP 201 only after a second batch commits readiness. The writer
reports a failed transaction to each caller in the batch. A crash before
reservation commit leaves no VM to recover. A crash after reservation
commit leaves a pending row until reconciliation confirms node cleanup.
The API records publication immediately before handing off the 201 response.
Until then, the sandbox stays out of inventory and counts against capacity.
After an interrupted request, maintenance reclaims unpublished creates.
A keyed create gets 60 seconds from readiness for a retry to recover its ID
and publish it. Once reclamation starts, the server retains the reservation
until node cleanup succeeds. A retry after publication can recover the ID if
the response was lost during delivery.

A rejected create returns HTTP 409 and <code>capacity_exceeded</code> with <code>scope</code>,
<code>limit</code>, and <code>current</code> in the error details. The fleet limit uses
<code>server</code>. A workload's <code>admission.max_per_node</code> uses
<code>profile</code> and counts that profile on the selected node. The node
also reserves the profile's memory and disk against per-host headroom.
A rejection at that layer has scope <code>host</code> and includes
<code>resource</code> when the node identifies the binding limit. Common values
include <code>memory</code>, <code>disk</code>, <code>file descriptors</code>,
<code>network slots</code>, and <code>warm profile slots</code>.

Within the local account, idempotency keys replay published create responses
for 24 hours, including
after deletion. Admission reclaims an expired key when reusing it. The
server sweeps expired keys once a minute while running.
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
The guest agent runs commands as root inside the VM. When the guest reports
an increase in OOM kills during exec, the API includes `guest_oom_kills`
and the node logs the count with the command's exit code. A command wrapper
can return an ordinary exit code even when an OOM kill ended one of its
children. The count is an untrusted, guest-wide observation and can include
background processes. The field is omitted when no increase was observed
or the count is unavailable or invalid. Enable `pp_exec_stats=debug` on the
node for detailed host counters and guest reclaim and major fault deltas.

To run a first command without waiting for a create response, send
`POST /v0/sandboxes/create-and-exec` with `sandbox` and `exec` request
objects. The response is HTTP 201 once the sandbox is durable and includes
its ID when exec returns an error. The result has an `exec.status`
of `completed`, `failed`, or `replay`. A completed command can exit
nonzero. Idempotency applies to the sandbox's profile and labels. A replay
returns the original sandbox and skips command execution. An interrupted
call or an exec transport error can leave the initial command outcome unknown.
The runtime keeps
sandbox state and the idempotency key, while command output is returned
to the original caller.

## HTTP latency diagnostics

The API uses HTTP/1.1 keep-alive and accepts cleartext HTTP/2 prior
knowledge on the loopback listener for a TLS proxy. It sets
`TCP_NODELAY` on accepted TCP sockets. Keep TLS termination on the
proxy and allow persistent connections on both legs. For example, Caddy
can multiplex upstream requests with
`reverse_proxy h2c://127.0.0.1:8080`.
[Reverse proxy transport options](https://caddyserver.com/docs/caddyfile/directives/reverse_proxy)

Node workloads can install the client from this checkout and keep one
instance per runtime origin. The pool opens connections on demand, prefers
TLS HTTP/2 via ALPN, and allows up to 128 connections for HTTP/1.1 by
default. A client accepts up to 256 active and queued requests by default.
Set `maxRequests` to size that limit for the caller. Idle HTTP/2 sessions
and HTTP/1.1 connections expire after 30 seconds. An HTTP/1.1 server can
advertise a different idle timeout, bounded by 60 seconds.

```sh
npm install --install-links /path/to/paperplanes-runtime/clients/node
```

```js
import { PaperplanesHttpClient } from '@paperplanes/http-client';

const client = new PaperplanesHttpClient(runtimeUrl);
try {
  const response = await client.request('/v0/sandboxes', {
    headers: { Authorization: `Bearer ${token}` },
  });
  const body = await response.json();
  if (!response.ok) throw new Error(`Paperplanes returned HTTP ${response.status}`);
  console.log(body);
} finally {
  await client.close();
}
```

Reuse the client across requests and consume or cancel each response body.
Clients should expect occasional graceful HTTP/2 rotation when a proxy
reaches its request or connection age limit.
On HTTP/2 GOAWAY the Node client and hosted Node SDK let accepted streams
drain and use a fresh connection for requests the peer refused. A request
with a replayable body can be sent again when its stream ID is above the
peer's last-stream ID. A lost response at or below that ID leaves the
operation outcome unknown. Use the create API's documented idempotency
semantics to recover a create. Treat a lost exec result as ambiguous.
[RFC 9113 §6.8](https://www.rfc-editor.org/rfc/rfc9113.html#section-6.8)

For NGINX 1.25.1 and later, use `http2 on` on the TLS virtual host.
For a production starting point on recent NGINX, keep bounded frontend
limits such as `keepalive_requests 1000`, `keepalive_time 1h`, and
`keepalive_timeout 75s`. Tune against per-connection memory and TLS
handshake rates. NGINX releases per-connection allocations when it
closes the connection, so very high request limits belong on the
[dedicated density proxy](../bench/density/README.md#proxy-transport).
Keep session resumption enabled for new connections and leave the proxy's
idle timeout long enough for reuse. The NGINX defaults enable TLS session
tickets and keep idle HTTP connections open for 75 seconds. Its Linux
listen backlog defaults to 511, and the Paperplanes loopback TCP listener
requests 128 through Mio. The Round 3 counters recorded zero listen
overflows, listen drops, and SYN retransmits. The r7iz proxy recorded
resumption for 99 new exec connections, so TLS resumption was already working.
Use a dedicated shared session cache for each TLS trust boundary so NGINX can
rotate ticket keys automatically. Keep TLS early data disabled because the
runtime serves requests that change state.
[NGINX HTTP/2](https://nginx.org/en/docs/http/ngx_http_v2_module.html#http2) ·
[NGINX request and age limits](https://nginx.org/en/docs/http/ngx_http_core_module.html#keepalive_requests) ·
[NGINX keep-alive and listen options](https://nginx.org/en/docs/http/ngx_http_core_module.html#keepalive_timeout) ·
[NGINX TLS sessions](https://nginx.org/en/docs/http/ngx_http_ssl_module.html#ssl_session_cache) ·
[Mio TCP backlog](https://github.com/tokio-rs/mio/blob/v1.2.5/src/net/tcp/listener.rs#L85-L94)

Create and exec responses carry `Server-Timing` with API processing
time in milliseconds and `X-Paperplanes-Sandbox-Id` for joining proxy
logs. An exec emits one length-delimited JSON result after the guest
command completes. Keep the proxy's response buffering disabled if it
would otherwise hold the completed body.

For a metal rerun, enable `RUST_LOG=info,pp_http=debug,pp_reservations=debug`
on the API and keep the normal `pp_create` and `pp_exec` logs on both
processes. Keep the client and runner configuration fixed. Join create and
first exec by sandbox ID before computing percentiles.

| Where | Measure |
| --- | --- |
| Client to TLS edge | Log the front connection ID, new or reused connection, TLS handshake time and negotiated ALPN at the proxy. A proxy that reports handshake time on every request should be counted once per connection. With HAProxy, `%Th` measures handshake time, `%TR` measures request receive time, and `%Tr` and `%Ta` measure upstream response headers and the full active request. [HAProxy log fields](https://www.haproxy.com/documentation/haproxy-configuration-manual/new//2-8r1/) |
| TLS edge to API | Capture upstream connect and response times separately. `pp_http` logs `protocol`, `connection_id` and `request_number` for the server-side leg. |
| Create response | `pp_http` logs request decode, serialization, response readiness and the time until Hyper polls the body. `pp_create` logs admission and readiness waits and commits. |
| First exec | Compare create body handoff with exec request arrival by subtracting `response_ready_us` from the exec response-ready timestamp. `request_decode_us` separates request decoding from handler work. The gap includes transport and client scheduling. `pp_exec` logs API worker and lookup time, node response headers and body decode, node worker and guest RPC time, and the existing vsock and guest phases. |
| Exec response delivery | Compare the API's body handoff timestamp with the proxy's response completion on the same host. The handoff measures when the HTTP stack reads the frame. Proxy completion and the client timer cover subsequent delivery. |

Proxy timings are needed for the external TLS leg because the runtime
sees the upstream connection. Separate phase medians are useful for
comparison, while a residual such as client scheduling must be computed
from paired requests. The round 2 raw results contain aggregate phase
summaries and client iteration times, so they cannot partition the
267 ms m5n and 375 ms r7iz differences between the reported medians.
[Round 2 metal results](validation/compute-sdk-metal-2026-12-03-r2.md)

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

The node syncs each VM record before starting the jailer. On restart it
cleans up stale cgroups, network namespaces, TAPs, veth links, nftables tables,
and jail directories before serving creates. It removes independent cgroups
and jails with up to eight workers. Once the host firewall is installed, it
can build a network stack and boot a verified image on demand while the pools
refill in the background. A base image is hashed on its first use in each node
process. Subsequent launches reuse the verified inode while its identity and
contents metadata match.

The API opens its state database and checks the node protocol before serving.
The background reconciler runs up to eight cleanup requests at a time and keeps
each reservation charged until the node confirms cleanup. The installed API
service allows up to 15 seconds for in-flight requests to drain on stop.
Completed snapshots remain in the sandbox filesystem. Before
isolating its raw restore, the metal validator delegates the API stop and
bounded restart to a systemd watchdog. Installer assets and SQLite
live under <code>/var/lib/paperplanes</code>.

## Control and data paths

A self-hosted runtime operates independently. An optional Pilot instance
opens an outbound authenticated connection to the Paperplanes console and
calls the local API when authorized. Guest traffic stays between the node
and guest. A future host-local forwarder can expose guest services directly
to authorized clients.
