# Install Paperplanes on Ubuntu 24.04

Use an x86-64 Ubuntu 24.04 host with working <code>/dev/kvm</code>, outbound
internet access, and systemd. For a trial, use bare metal (for example, EC2
metal or a Hetzner dedicated server) or a supported EC2 instance with
`NestedVirtualization=enabled`. The [EC2 trial](validation/compute-sdk-ec2-nested-virt-2026-12-04.md)
ran on `c8i.4xlarge` with warm pools sized for host RAM. The installer checks
that it can create a KVM VM before making system changes.

## Check out and verify the release

Use one Bash session for the install and verification. Check out the installer
from the [runtime pre-release](https://github.com/Lasdw6/Paperplanes/releases/tag/v0.1.0-alpha.32)
and verify its checksum file. Obtain the expected SHA-256 for the alpha.32
`SHA256SUMS` independently before downloading the file.

~~~bash
sudo apt-get update
sudo apt-get install -y ca-certificates curl git jq openssl python3
git clone --branch v0.1.0-alpha.32 --depth 1 https://github.com/Lasdw6/Paperplanes.git
cd Paperplanes
read -r -p 'Expected alpha.32 SHA256SUMS SHA-256: ' checksums_sha256
checksums=$(mktemp)
curl -fsSL https://github.com/Lasdw6/Paperplanes/releases/download/v0.1.0-alpha.32/SHA256SUMS \
    -o "$checksums" &&
    printf '%s  %s\n' "$checksums_sha256" "$checksums" | sha256sum --check --strict
~~~

Continue only if the check prints `OK`. This release has nine assets:
`SHA256SUMS`, the seven files it covers, and
`paperplanes-datacenter-source.tar.gz`, which this guide doesn't use.
The seven files are `paperplanes`, `pp-guest`, `vmlinux`, `rootfs.ext4.zst`,
`guest-protocol`, `upgrade-compat.json`, and
`paperplanes-host-upgrade-linux-x86_64.tar.gz`.

## Create runtime tokens

Save each bearer value in the client or secret manager that will use it.
The local configuration contains only hashes.

~~~bash
umask 077
token_dir=$(mktemp -d)
read_token=$(openssl rand -hex 32)
operate_token=$(openssl rand -hex 32)
admin_token=$(openssl rand -hex 32)

hash_token() {
    printf '%s' "$1" | sha256sum | cut -d ' ' -f 1
}
printf '[{"scope":"read","sha256":"%s"},{"scope":"operate","sha256":"%s"},{"scope":"admin","sha256":"%s"}]\n' \
    "$(hash_token "$read_token")" "$(hash_token "$operate_token")" "$(hash_token "$admin_token")" \
    > "$token_dir/runtime-tokens.json"
~~~

| Scope | Access |
| --- | --- |
| <code>read</code> | Sandbox inventory, workload profiles, templates, and nodes |
| <code>operate</code> | Read access plus create, pause, resume, exec, and guest file reads and writes |
| <code>admin</code> | Operate access plus delete |

## Install and start the services

Mount a separate XFS filesystem with reflink enabled at <code>/var/lib/paperplanes-sandboxes</code>
and add its UUID to <code>/etc/fstab</code> so it mounts at boot. Use a root-owned
mount directory that only root can write. The filesystem must
allow device nodes inside Firecracker jails. Choose capacity for the sum
of the profiles' maximum disks, plus snapshots and the free-space reserve.
For ten default <code>agent</code> sandboxes, a 64 GiB volume leaves space
for the ten 4 GiB disks and snapshot tests. SQLite uses
<code>/var/lib/paperplanes/server</code> on a filesystem separate from the
sandbox mount. For a dedicated SQLite volume, mount ext4 at that path.

Use `lsblk -f` to identify the devices. Replace the placeholders below and
format only new, blank volumes. Existing ext4 sandbox filesystems use a copy
and preallocation for each sandbox disk.

**Sandbox volume (required).** Read the UUID directly from the device after
formatting. `lsblk -f` can show a blank UUID until udev catches up.

~~~bash
sudo apt-get install -y xfsprogs
sudo mkfs.xfs -m reflink=1 /dev/SANDBOX_DEVICE
sudo mkdir -p /var/lib/paperplanes-sandboxes
sudo blkid -s UUID -o value /dev/SANDBOX_DEVICE
~~~

Check that `blkid` printed a UUID. Substitute it for `<sandbox-uuid>` in
`/etc/fstab`. With `nofail`, the host can boot and accept SSH if the volume
is missing. The installer makes the node depend on the sandbox mount.

~~~fstab
UUID=<sandbox-uuid> /var/lib/paperplanes-sandboxes xfs defaults,nofail 0 0
~~~

~~~bash
sudo systemctl daemon-reload
sudo mount /var/lib/paperplanes-sandboxes
~~~

**Dedicated SQLite volume (optional).** Skip this section if SQLite will
use the host filesystem.

~~~bash
sudo mkfs.ext4 /dev/STATE_DEVICE
sudo mkdir -p /var/lib/paperplanes/server
sudo blkid -s UUID -o value /dev/STATE_DEVICE
~~~

Use the nonempty UUID from this device for `<state-uuid>` in a separate
`/etc/fstab` entry. The API verifies this mount and UUID before opening SQLite.

~~~fstab
UUID=<state-uuid> /var/lib/paperplanes/server ext4 defaults,nofail,errors=remount-ro 0 2
~~~

~~~bash
sudo systemctl daemon-reload
sudo mount /var/lib/paperplanes/server
~~~

**Install the runtime.** On a smaller host, [size the warm pool](#profiles-images-and-snapshots)
before the first install and append `--profiles-dir "$profiles_dir"` to the
command below.

Run the tagged installer with the same checksum pin. It checks its own
download of `SHA256SUMS` against the pin before verifying the prebuilt
binaries, guest kernel, root filesystem, and compatibility files.

~~~bash
sudo bash install/install.sh --release v0.1.0-alpha.32 \
    --release-checksums-sha256 "${checksums_sha256:?Verify SHA256SUMS first}" \
    --token-config "$token_dir/runtime-tokens.json"
~~~

After installation, [verify the services and run a sandbox](#verify-the-installation).
Use the [reboot preflight](reliability/README.md#reboot-preflight) to verify
the mounts and services after reboot.

### Source builds and release validation

To build from source instead, omit both release flags.
The installer installs the Ubuntu build and network tools it needs. It
fetches the checksum-pinned Rust bootstrap binary, installs the pinned
toolchain in a temporary directory, and uses the checked-in
<code>Cargo.lock</code> to build static <code>paperplanes</code> and
<code>pp-guest</code> binaries from the checkout. It verifies the upstream
Firecracker archive, including jailer, and the upstream CI guest kernel.
It builds an ext4 root filesystem from the pinned Debian Bookworm Slim OCI
image with <code>pp-guest</code> installed as PID 1 and the checksum-pinned
Node.js runtime available as <code>node</code>. The bundled image installs
<code>build-essential</code>, <code>ca-certificates</code>, <code>curl</code>,
<code>git</code>, <code>python3</code>, <code>python3-setuptools</code> and
<code>unzip</code> from the signed Debian repositories. Custom root
filesystems supply their own packages. The upstream downloads
and hashes are recorded in the [image manifest](../images/manifest.json).
Downloads and compilation use the locked, unprivileged
<code>paperplanes-build</code> account. The installer uses root to preserve
file ownership while assembling the ext4 image and to register the services.

Every release includes `SHA256SUMS`, which covers each artifact. Releases
through alpha.21 also have GitHub build attestations, which you can check with
<code>gh attestation verify FILE --repo Lasdw6/Paperplanes</code>. Starting
with alpha.23, releases are built from the tag on Depot and have no GitHub
attestation. Pin the digest of `SHA256SUMS` when you install them.

For release validation with a GitHub draft, download all staged assets
to a trusted local directory and compare `SHA256SUMS` with the checksums in the
build log before calculating its digest. Pass `--release-artifacts-dir DIRECTORY` and
`--release-checksums-sha256 DIGEST` with `--release vVERSION` to install those
exact files. See the [release reliability checklist](reliability/README.md).

### Runtime configuration

The runtime API binds to loopback port 8080. Systemd listens for the node
on <code>/run/paperplanes-node.sock</code> with mode <code>0660</code> and
group <code>paperplanes-node</code>. The API checks the socket's root UID
before sending the separate node credential. The non-Linux development
CLI offers <code>--fake</code> and an explicit <code>--dev-node</code> TCP
option for development peers.

Set a different fleet limit than the default 64 on a
fresh install with <code>--max-sandboxes</code>. To change it after install,
edit <code>MAX_SANDBOXES</code> in <code>/etc/paperplanes/server.env</code>
and restart <code>paperplanes-node</code> and <code>paperplanes-server</code>.
Before lowering the limit, reduce the number of Internet-enabled sandboxes to
fit. To supply a set of workload profiles at install, pass
<code>--profiles-dir</code>. The installed profiles are in
<code>/etc/paperplanes/profiles</code>.

Use <code>--sleep-enabled</code> to let the server put idle sandboxes to sleep.
It is off by default. See [Same-host sandbox sleep](sleep-wake.md).

Use <code>--sandbox-dir</code> for a different mount path.
<code>--memory-reserve-mib</code> and <code>--disk-reserve-mib</code> set
headroom and default to 2048 MiB and 1024 MiB. Admission reserves guest RAM
plus monitor overhead and budgets the sandbox's fixed-size disk. On a reflink
filesystem, the node clones the root filesystem and retains each running
sandbox's full disk budget for future writes. Keep other writes off the sandbox
filesystem so the node can enforce its reserve. The installer stages the base
image on the sandbox volume under a path containing its SHA-256 digest.
Upgrades publish a new immutable file and update the active asset link.
Existing base files remain available to snapshots that pin their digest.
To use reflinks for custom images, place their root filesystems in
<code>base-images</code> on that volume and link them from the node's assets
directory. A create
that would consume the headroom returns HTTP 409 <code>capacity_exceeded</code>
with scope <code>host</code> and the limiting resource's counts in MiB.

The node shares verified guest kernels from a cache on the sandbox volume.
Firecracker's jailer gives each process its own executable inode by copying
the Firecracker binary into each jail. With the default binary on the system
volume and jails on the sandbox volume, each executable copy crosses
filesystems. [Firecracker jailer staging](https://github.com/firecracker-microvm/firecracker/blob/v1.19.0/src/jailer/src/env.rs#L504-L553)

Each sandbox has a cgroup v2 CPU quota for its vCPUs plus a quarter of one
host core for the monitor and I/O work. Its memory limit includes monitor
overhead and a host-side drive cache allowance of one-quarter of guest memory,
bounded between 512 MiB and 4 GiB. Host admission reserves the full limit.
Each API and node process has 128 admission slots. Dispatch releases its
admission slot as soon as the request is handed to the guest transport. The
process has separate FIFO queues for buffered execs, buffered execs with an
explicit timeout of at most 5 seconds, and file operations. Their active limits
are 128, 32 and 128, with backlogs of 512, 256 and 256 respectively. A full queue returns HTTP 429
`guest_queue_full`. An admission wait of 15 seconds returns HTTP 503
`guest_queue_timeout`. Both responses include `Retry-After: 2` and apply
before dispatch. The `pp_guest_queue` logs record queue wait time, rejections,
backlog occupancy and active operations.

A sandbox can run four guest operations concurrently by default. Set
`PP_GUEST_MAX_CONCURRENT_OPERATIONS` to a value from 1 to 16 on both API and
node processes to override the default. Guest images that advertise protocol 5
or later have a combined active and pending limit of the effective concurrency
plus four. Older images and images without protocol metadata allow only one
active or pending operation per sandbox. Requests above the applicable limit
return HTTP 409 immediately.

Overlapping requests are unordered when clients submit them without awaiting
completion. Await a successful file write before starting an exec that uses
the file.

The node installs the host firewall before it signals readiness and prepares
isolated namespace, TAP, and firewall stacks in the background. By default,
the pool covers the largest burst that one
installed workload profile can admit, bounded by its <code>max_per_node</code>,
available host memory and disk, and 256 stacks. The node gives each sandbox a
stack with its own egress rules, destroys that stack on deletion, and refills
the pool in the background. Pass <code>--network-pool-size</code> to the
installer or node to request up to 1,024 idle stacks. The node clamps the
request to the host's CPU, memory, disk, file descriptor and network slot
budgets and to the largest eligible workload profile. Refills count slots
already in use and stop when live host headroom falls.
A value of 0 disables prebuilding. Use 0 for an existing installation when
running the metal validation script's zero-network-resources check.

The API runs up to 128 lifecycle workers at once. A create can wait for a
worker for up to 15 seconds across all reservation retries. The shared
per-server backlog is bounded by the configured sandbox cap. Each create
first takes a backlog slot, then joins the FIFO queue for a lifecycle worker.
Several workers can run concurrently. A full backlog returns 429 and an
expired worker wait returns 503. Both responses ask clients to wait at least
two seconds through `Retry-After: 2`. The runtime logs time holding the backlog
slot as `create_queue_wait_ms` and time awaiting a worker as
`create_worker_acquire_ms`.
The queue shares capacity across callers. Delete requests use a separate
16-worker lane. Pause, resume and delete return 503 with the same backoff
when their workers are busy. For hosted creates, the caller's remaining
operation budget includes worker wait time and governs provisioning after
the local queue accepts the request.

When the pool is empty, the node builds stacks on demand. The default setup
concurrency follows the CPUs available to the node, with a minimum of 8 and
a maximum of 32. Waiting on-demand setups receive permits in arrival order.
Pass <code>--network-setup-concurrency</code> to the installer or node to
override the default. The <code>network_pool_claim</code> phase measures egress
configuration on a pool hit. <code>netns_wait</code> and
<code>netns_tap_nft</code> measure on-demand setup.
The bundled guest signals readiness over vsock after it starts listening for
commands. Images without guest protocol metadata use the health probe for
compatibility.

Standalone v0 file uploads require a guest image that advertises protocol 6
or later. Uploads to older images return 501. The guest follows symlinks and
stages the replacement in the resolved file's directory, which must allow file
creation and replacement. It preserves an existing file's owner, group and
mode and creates new files with mode `0600` subject to the guest's umask.
Publication replaces the resolved directory entry. Other hard links and open
descriptors still point to the previous inode. If the connection drops after
publication, the caller may lose the response to a committed upload.

The bundled guest registers its current hostname at `127.0.1.1` in
`/etc/hosts` before it accepts commands, unless the image already maps that
name. It replaces the hosts file atomically and leaves any symlink target
intact. Cold boots use the kernel hostname
`paperplanes`. Protocol 4 warm clones replace the template entry with
`pp-` followed by the sandbox UUID without hyphens. A clone whose hosts file
cannot be updated fails initialization. Image-provided hosts entries are
preserved.

### Sandbox internet access

For a standalone Linux installation, set a profile's egress to
`{"mode":"internet","allowlist":[]}` and start new sandboxes from that profile.
Use a runtime and root filesystem with guest protocol 7 or later. The guest
configures Cloudflare's public resolvers at `1.1.1.1` and `1.0.0.1`. DNS works
over UDP and TCP. Names resolving to blocked addresses stay blocked. In
`deny_by_default`, the guest keeps the image's resolver configuration and the
runtime permits only explicitly allowed IPv4 TCP destinations and ports.
The bundled image's resolver file is empty by default.

Both modes filter out private, loopback, shared carrier, link-local, multicast
and reserved IPv4 ranges, the host, other sandbox interfaces, IPv6 and port 25.
Internet mode permits outbound IPv4 TCP and UDP to public addresses. The node
keeps at least 20% of the smaller of the host's conntrack capacity and the
64,512 NAT ports available for each protocol. It divides the remainder by
the configured maximum number of sandboxes and uses the resulting limit in
both NAT layers. The managed node reads the server's `MAX_SANDBOXES` setting.
If you run the node directly, set its `--max-sandboxes` to the server's limit.
The node enforces that number of concurrent Internet-enabled links.

The 4,096-connection ceiling limits how much state one sandbox can occupy on
a low-density host. Internet egress requires a share of at least 512
connections so that a 500-connection burst can fit. With at least 64,512 host
conntrack entries, the reserved budget supports at most 100 configured slots
for Internet egress. A 96-slot host gets 537 connections per sandbox, while
a 128-slot host gets 403 and cannot offer Internet egress. A smaller
`nf_conntrack_max` lowers the maximum further. Below the 512-connection floor,
the node keeps existing Internet links fenced and rejects new Internet
sandboxes as host capacity errors. Off-mode sandboxes and the API continue
operating. Restart after changing the configured sandbox count or host
conntrack limit so the node can read the new budget.

UDP flows to destination port 53 expire after five idle seconds in both NAT
layers. Other UDP and TCP keep the host kernel's timeouts. New traffic is
limited to 1,024 packets per second with a burst of 1,024. Firecracker caps both
directions at 100 Mbit/s and 12,500 frames/s per available host CPU, with a
100 ms refill interval. An eight-CPU host therefore allows each sandbox up to
800 Mbit/s and 100,000 frames/s in each direction. This leaves room for normal
downloads and Git clones while pacing sustained traffic from one sandbox.
Restored and warm sandboxes use the current host's limits. A service restart
that changes the connection cap briefly disconnects affected Internet links
and clears their old NAT state before reopening them. If your network
routes public addresses privately or forwards a public address to this host,
block those destinations at the network boundary before enabling Internet mode.
The guided AWS setup applies the appropriate VPC and public endpoint protections.

### Disk I/O

The node defaults to a sustained guest bandwidth budget of 500 MiB/s
across four concurrently disk-heavy sandboxes. Each gets 125 MiB/s at that
density. A sandbox starts with 3,072 MiB of refillable byte credits so short
installs and builds can use spare volume throughput. Idle credits replenish
at the sandbox's sustained rate. A completely drained bucket at 125 MiB/s
takes about 25 seconds to fill. The sustained rate ceilings, physical IOPS
limits and volume capacity bound long-running I/O.
Set
<code>PP_NODE_DISK_BANDWIDTH_MIB_PER_SEC</code>,
<code>PP_NODE_DISK_OPS_PER_SEC</code> and
<code>PP_NODE_DISK_ACTIVE_SANDBOXES</code> in a
<code>paperplanes-node.service</code> drop-in to match the volume's sustained
capacity and expected contention. The equivalent flags are
<code>--disk-bandwidth-mib-per-sec</code>, <code>--disk-ops-per-sec</code>
and <code>--disk-active-sandboxes</code>. Linux reports volume capacity
and activity, while provisioned bandwidth and IOPS come from the storage
configuration or a representative host measurement. Set an operation budget
explicitly to limit guest block requests. Guest block requests can be cached
or combined on the host, so the EBS provisioned IOPS alone do not determine
an appropriate guest limit.

The node applies cgroup v2 `io.max` to all VMMs on the sandbox block
device. Backlogged VM cgroups share the kernel's throttle queue. These
ceilings bound traffic across VMs. An account's share also depends on how
many VM slots it uses. The aggregate physical read and write ceilings each
default to the configured node bandwidth. Linux meters the two directions
separately.
On a volume with a combined throughput limit, set
`PP_NODE_DISK_READ_MIB_PER_SEC` and `PP_NODE_DISK_WRITE_MIB_PER_SEC`
(`--disk-read-mib-per-sec` and `--disk-write-mib-per-sec`) so their sum
fits the provisioned mixed throughput. Physical IOPS ceilings are unset by
default because usable IOPS depend on the volume and the workload's request
sizes. To limit small requests across the VMs, set
`PP_NODE_DISK_READ_IOPS` and `PP_NODE_DISK_WRITE_IOPS`
(`--disk-read-iops` and `--disk-write-iops`) from the volume's provisioned
IOPS and the observed read/write mix. When both directions share a provisioned
IOPS budget, choose ceilings whose sum leaves headroom for staging and snapshot
copies. Measure device operations on the host using `io.stat` for the VM
cgroups or the device's completed read and write counters. The physical
ceilings operate independently of the optional guest block operation budget.

Mount XFS or ext4 on a dedicated direct block device or a partition on it.
Node startup fails when it cannot resolve or configure the device, including
device mapper, LVM, RAID and loop-backed mounts. Keep filesystem journals and
data on the same volume.

Set `PP_NODE_DISK_BURST_CREDIT_MIB` (`--disk-burst-credit-mib`)
to change the node's default credit capacity. Zero gives new sandboxes a
small Firecracker pacing bucket. Set `PP_NODE_DISK_PEAK_MIB_PER_SEC`
(`--disk-peak-mib-per-sec`) to put a lower physical read and write ceiling
on each VM. By default each VM inherits the volume's ceilings.

The default divides the node budget by the lesser of the configured
density and the profile's <code>admission.max_per_node</code>. To enable
vCPU weighting, set <code>PP_NODE_DISK_MAX_WEIGHT_VCPUS</code> above its
default of one. In weighted mode, the node reserves the maximum weight
for every expected disk-heavy slot, using the node density for all profiles.
Each sandbox gets <code>min(vcpu, max_weight_vcpus) /
(node_density * max_weight_vcpus)</code> of the bandwidth and any
configured operation budget. At 500 MiB/s, density four, and a maximum
weight of eight, 1, 2, 4, and 8 vCPU sandboxes get up to 15.625, 31.25,
62.5, and 125 MiB/s respectively. Four sandboxes at the maximum weight
fit within the node's sustained bandwidth budget. The density used in
the calculation is capped by the node's 4,096 network slots.

A workload profile can set `resources.disk_io.bandwidth_mib_per_sec`,
`ops_per_sec`, or `burst_credit_mib` to override its sandbox budget.
Its `peak_mib_per_sec` can lower the physical ceiling within the node's
limits. Firecracker applies byte and operation budgets to reads and writes
together. It divides the sustained rate and operations between virtio
drives in a shared-root sandbox and puts the refillable byte credits on
the writable drive.

A node starts with an initial-credit allowance of its default credit size
times its expected active sandbox count. It replenishes that allowance at
one sandbox's default sustained share. A cold start or warm clone receives
up to its configured credit size from the allowance, and deleting a sandbox
doesn't return its grant. Under rapid creation, new sandboxes may get a
smaller credit capacity. They keep their sustained rate.

The default drive engine is <code>Sync</code>. To compare the preview
<code>Async</code> engine on a test node, set
<code>PP_NODE_DISK_IO_ENGINE=Async</code> in a node service drop-in and restart
the node. New writable drive attachments use it and fall back to Sync when
Firecracker cannot set up io_uring. The engine is retained in a saved VM
snapshot. Both engines use <code>Writeback</code> and honor guest flushes.
With an operation limit, the initial operation burst is one second's
allocation. A profile that sets only `burst_ops` uses its share of the node's
operation budget, with a fallback of 6,000 operations/s across the node.
An existing profile with an explicit `burst_mib` keeps its one-time byte
allowance and can opt into refillable credits with `burst_credit_mib`.
Manual snapshot restores use the current physical ceilings and retain saved
guest buckets when the launch allowance can cover their saved credit
capacity. Otherwise, they use the current pacing buckets. Warm clones
receive their own credit grant after the guest flushes its initialization
and warmup writes. Older agents that cannot flush after initialization use
pacing buckets. Physical ceilings apply throughout template preparation,
clone restore, and per-clone warmup.

### Profiles, images, and snapshots

The bundled `profiles/agent.json` uses snapshot-backed warm starts. By default,
the node prepares up to `start.pool_size` idle clones, subject to host capacity.
The bundled `agent` sets `start.pool_size` to 16 and leaves its sandbox count to the
server's hardware limits. If you lower `admission.max_per_node` below 16, lower
`start.pool_size` as well, or the server refuses to start.
If `start.pool_size` is omitted, it follows `admission.max_per_node`. Hardware-scaled
guided AWS setup sets `admission.max_per_node` to the pinned hardware count and
caps the idle pool at two. Each parked clone reserves CPU, memory and disk.
On a smaller host, leave room for the host reserve, VM overhead and active
workloads. Set `start.pool_size` to cap idle clones without lowering the
sandbox count limit. Choose a value from `0` through `admission.max_per_node`.
Use `0` to keep the template without an idle pool.

The 16 GiB `c8i.2xlarge` trial used two idle slots. To use that configuration,
run this from the tagged checkout **before the first install**. It creates a
directory containing only `agent.json` and preserves the bundled warmup.

~~~bash
profiles_dir=$(mktemp -d)
jq '.start.pool_size = 2' profiles/agent.json > "$profiles_dir/agent.json"
~~~

Append `--profiles-dir "$profiles_dir"` to the
[install command](#install-and-start-the-services). The installer reads
`*.json` from that directory instead of the bundled `profiles/` directory
and copies missing files into `/etc/paperplanes/profiles/`. It leaves existing
files in place.

Profile definitions are immutable once registered. For an installed definition,
keep the existing file and copy it to a new profile ID before changing fields.
Start both services with the new profile available and use its new ID in
create calls.
Plan a maintenance window and drain sandboxes using approved deletes before
restarting the node. Editing a registered definition under its old ID prevents
the API service from starting.

Set `resources.vcpu` to 1 or an even integer from 2 through 32. Paperplanes
caps a VM at 32 vCPUs. Firecracker applies the parity rule when SMT is enabled,
and Paperplanes applies it to every profile. A valid count must still fit
the host and profile [capacity limits](#configure-host-and-workload-capacity).
Create requests use the count from the installed profile selected by `profile_id`.

The server rejects invalid profile files at startup. For a previously
registered profile with an invalid vCPU count, new create requests return
HTTP 400 before reserving resources. Standalone v0 uses `bad_request`, and
the hosted management listener uses `invalid_request`. Move an invalid
profile file out of the configured directory before restarting. Install and
select a new profile ID with a valid count.

The node prepares each warm template in the background with egress blocked.
The guest bootstrap flushes the disk before the node captures the snapshot.
The API can be ready while `/v0/healthz` still reports `preparing` for `agent`
under `recovery.warm_pools`. During preparation, new sandboxes fall back to
a cold boot from the verified base image and run the same identity initialization
and warmup checks. Once the template is ready, the node can restore it even
when the idle pool is empty.

If the kernel or image file behind a template changes, or is only moved away and back, the
next create starts cold and the node builds the template again in the background.
`recovery.warm_pools` says `preparing` until that is done.

Saving a template writes all of the guest's memory. It gets twice the time that
takes at the disk's write limit, plus 10 seconds: at least 30 seconds and at most
five minutes. Without a configured limit the node counts with 125 MiB/s. If the
disk is slower than that, the type keeps starting cold, and `last_error` of the type
under `recovery.warm_pools` says so.

Warm profiles require a guest image that supports the clone bootstrap
protocol. Use trusted images without credentials or tenant data baked in.
Startup logs report preparation failures. Already registered profiles
retain their existing start mode on upgrade. Use a new profile ID to opt in.
The node checks the stored Firecracker version and CPU model before
restoring it into a separate jail with a fresh namespace and TAP device.
A current bundled warm image boots with a shared lower root drive and a
private upper drive. The host lower file is root-owned and mode
<code>0444</code>, and Firecracker exposes it read-only to each guest. The
init process mounts the guest root with OverlayFS. Each upper file lives
inside its own jail, has the workload's disk size, and holds the full disk
reservation until removal. Both drives receive a share of the workload's
disk I/O budget. The node verifies the SHA-256 from the base file bytes on
first use, opens the digest-named file without following symlinks, and pins
the verified inode. The snapshot records the digest and keeps a read-only
link to that inode. Restore requires the writable disk to match its recorded
size exactly. [Linux OverlayFS](https://docs.kernel.org/filesystems/overlayfs.html)

The clones share root-owned, read-only snapshot backing files. Firecracker
maps guest memory privately, so writes belong to the individual clone.
[Firecracker snapshot memory](https://github.com/firecracker-microvm/firecracker/blob/v1.19.0/docs/snapshotting/snapshot-support.md#overview)
Before serving commands, the clone reseeds its kernel RNG with 256 bits
from the host, synchronizes UTC over vsock, and sets a unique machine ID
and hostname. The bootstrap re-executes guest PID 1 and spawns a fresh guest
agent before acknowledging initialization. The node discards a clone if
initialization fails. Each clone uses a separate network namespace and a
unique host-side address. The guest-side address and MAC are local to
that namespace.

For a standalone <code>node -v</code> warmup, supported guest agents
prefetch the bundled Node binary into the private template's file cache.
Custom profiles can set <code>start.warmup</code> to an ordered array of
argument arrays. Every configured command, including <code>node -v</code>,
runs on each initialized clone while egress is blocked. Each command has
30 seconds and must exit successfully. The node then applies the
workload's egress rules.
It rebuilds templates when the node restarts or the image, kernel, or
workload definition changes. [Firecracker snapshot security](https://github.com/firecracker-microvm/firecracker/blob/v1.19.0/docs/snapshotting/snapshot-support.md#snapshot-security-and-uniqueness)

The node refills the idle pool in the background as host memory, disk, file
descriptors and network slots allow. Host capacity errors report the profile's
clone count limit as `warm profile slots`. Foreground operations can reclaim
idle clones under host capacity pressure.

If the node restarts, it discards running and starting VMs, cleans up their
resources and releases the slots. Completed snapshots persist.
The node checks the create deadline before a new boot, warm resume, or pool
adoption. Firecracker and guest RPCs, including readiness, clock sync and
warm initialization, use the remaining launch budget. On expiry the node
stops the VM before reclaiming its resources. The reservation remains in
SQLite until the node joins the create and confirms resource cleanup. The
server retries unacknowledged cleanup and reconciles node resources against
SQLite. Private admin restore and pause/resume have their own timeouts.
<code>ppr.ignore</code> is reserved for discovery and rejected on create.
For an upgrade from the loopback-based runtime, drain existing sandboxes
before running this installer and retain any snapshots you want to migrate.

## Upgrade a standalone runtime

A single-host trial has no spare for [Fleet upgrades](#upgrade-an-enrolled-host).
[Check out and verify the target release](#check-out-and-verify-the-release)
in a fresh directory. Keep the existing storage and tokens. Stop sending new
work to the host and choose one path before running the installer.

Starting with `v0.1.0-alpha.17`, the runtime refuses to start when two
profiles share an ID. Before upgrading a host with a custom profiles
directory, check for duplicates with
`jq -r .id "$profiles_dir"/*.json | sort | uniq -d`. Remove or rename
any duplicate it prints.

A release with another Firecracker version is not an upgrade. Install it on a fresh
server. It cannot take over running sandboxes, saved memory or snapshots. The live path
and the host upgrade from Pilot refuse it before they change anything.

Install `v0.1.0-alpha.32` on a fresh server. It uses Firecracker 1.19.0;
save any data you need from sandboxes on earlier alphas before retiring
their server. See the [open AWS checks](validation/v0.1.0-alpha.32.md).

- **Drain and reinstall** when upgrading from `v0.1.0-alpha.11` to
  `v0.1.0-alpha.27`. Alpha.11 lacks the live reattach manifest. Also drain
  for incompatible releases, hosted runtimes, or changes to units, host
  configuration, tokens, or profiles. For hosted runtimes, first
  [drain hosted admissions](hosted-runtime.md) with `PUT /hosted/v1/drain`.
  Let work finish, save any needed data, and delete active and retained
  sandboxes through the approved API. Confirm the inventory is empty and
  hosted leases have cleared, then stop the services.

  ~~~bash
  sudo systemctl stop paperplanes-server paperplanes-node.socket paperplanes-node
  ~~~

- **Live upgrade** a compatible standalone runtime with running sandboxes.
  Leave both services running and keep the guests on this host. Use the
  bundled image and pass only the two release flags. With active jails the
  installer selects the live path automatically. If compatibility checks
  fail, resolve the mismatch or use the drained procedure.

Set `target_release` to the compatible release tag matching your verified
checksum. Run this command for either path.

~~~bash
sudo bash install/install.sh --release "${target_release:?Set the verified release tag}" \
    --release-checksums-sha256 "${checksums_sha256:?Verify SHA256SUMS first}"
~~~

On a drained host the installer holds the node lock while it reclaims stale
staging files and stages the base image, then starts the services. It refuses
to proceed with a stopped node if jail directories remain. [Verify health and
inventory](#verify-the-installation) before reopening admissions. For a live
upgrade, confirm that the original sandbox IDs still respond.

To update an existing Pilot on the same host, use the [Pilot binary install
steps](https://github.com/Lasdw6/paperplanes-pilot/blob/main/docs/install.md#1-verify-and-install-the-pilot-binary)
with `version=v0.1.0-alpha.11`. Preserve the enrollment and journal. For hosted
installations, follow the [authority key and state upgrade instructions](https://github.com/Lasdw6/paperplanes-pilot/blob/main/docs/hosted-enrollment.md)
before restarting Pilot. Check `sudo -u pilot pilot check-config`, restart
`pilot.service`, and verify `sudo pilot status`.

### Live upgrade compatibility and recovery

For a live upgrade, both releases must publish matching, checksummed
`upgrade-compat.json` manifests for the guest protocol, kernel SHA-256,
Firecracker version, SQLite schema, and live reattach format. Use the
successor checkout and release artifacts. The installer checks the
staged executables and the running service before quiescing. It validates
the running sandbox catalog and fences API requests
while it restarts the daemon. Firecracker processes and their networks stay
up. API calls can fail briefly during the restart. The node must reattach
every surviving sandbox and the API must report healthy before the installer
reopens traffic. If a sandbox exits during the restart, the node reclaims
its resources, and the installer records it as dead in SQLite before
reopening traffic. If the catalog and node inventory disagree during
preflight, the installer stops the upgrade before restarting the node.
The warm and network pools wait for the fence to open.
The same-boot handoff protects the cohort across a node restart during
commit. Once the upgrade has finished, the node retires the handoff before
admitting new sandboxes or refilling its pools. Every same-boot node
startup uses the durable jail records and live cgroups to reattach
sandbox VMs, including sandboxes created after an upgrade. Startup stops
before cleanup if a populated cgroup cannot be verified. The node
preserves a verified survivor's TAP and firewall rules if the host veth
is already absent. Hosted workloads stop when their lease owner exits.
If the watchdog exits with the node, the next startup stops any remaining
VM with a verified hosted lease and preserves its disk.

Check the reattach protocol compiled into each verified bundle.

~~~sh
"$BUNDLE_DIR/paperplanes" version --upgrade-compat | jq -er '.node_protocol'
~~~

The live path replaces the runtime binary, release metadata, and bundled
guest image used by future sandboxes. It snapshots SQLite while the API
is stopped. A failed install restores the previous files and SQLite
database before restarting the prior runtime. The journal is
`/var/lib/paperplanes/node/upgrade-handoff.journal`. An interrupted recovery
keeps its backup in `/var/lib/paperplanes/node/upgrade-backup`. Run
`sudo bash install/install.sh --recover` from the installer checkout to
restore the prior runtime and SQLite state after an interrupted swap. The
recovery command also works after a host reboot and starts the prior runtime
with ordinary cold recovery in that case.

If the restored node still cannot reattach the guests, recovery preserves
their processes and enters degraded mode. The upgrade fence is removed and
authenticated sandbox list and detail requests remain available. Their
responses carry `X-Paperplanes-Upgrade-Recovery: degraded` and show the last
recorded state. Health reports `upgrade_recovery_degraded`. Sandbox
operations and background reconciliation are paused. The installer keeps
the backup. After fixing the underlying node problem, run
`sudo bash install/install.sh --recover` again to retry reattachment.
`--recover` exits with status 3 while the node remains degraded and with
status 0 only after recovery completes.

## Node capabilities

The privileged node uses systemd <code>NoNewPrivileges</code>,
<code>ProtectSystem=strict</code>, and <code>PrivateTmp</code>.
Its capability bounding set is limited to these operations.

| Capability | Required for |
| --- | --- |
| <code>CAP_CHOWN</code>, <code>CAP_DAC_OVERRIDE</code>, <code>CAP_FOWNER</code> | Stage and clean files owned by per-VM users and connect to their sockets |
| <code>CAP_KILL</code> | Terminate jailed VMs |
| <code>CAP_MKNOD</code> | Create KVM and TUN devices inside the jail |
| <code>CAP_NET_ADMIN</code> | Configure TAP, veth, routes, and nftables |
| <code>CAP_SETGID</code>, <code>CAP_SETUID</code> | Switch jailer to the sandbox's UID and GID |
| <code>CAP_SYS_ADMIN</code>, <code>CAP_SYS_CHROOT</code> | Create and enter network and mount namespaces and pivot into the jail |
| <code>CAP_SYS_PTRACE</code> | Open the verified running Firecracker process's network namespace across node restarts |

## Configure host and workload capacity

By default the node admits up to one committed guest vCPU per host logical CPU
and one MiB of commitment per usable host MiB. CPU uses the node's startup CPU
affinity and counts SMT threads. Memory counts guest RAM plus Firecracker and
drive-cache headroom for each VM, including prepared and parked VMs.

On a multi-node NUMA host, each new Firecracker VM is placed on one NUMA
node with enough CPU and memory headroom. Its jail cgroup confines the VMM
and vCPU threads to that node's CPUs and private guest memory allocations
to that node. The host and workload ratio ceilings also apply to each NUMA
node. The host memory reserve is divided in proportion to each eligible
node's RAM. Disk swap remains a shared host budget. A launch requires one
node that fits the full allocation. Single-node hosts use the host-wide
admission path. Multi-node placement requires cgroup v2 `cpuset`.
Admission samples local free pages and clean inactive file cache while
holding the admission lock and still checks host-wide memory and swap pressure.

Parked clones reserve capacity on their chosen node and retain it when
adopted. Any legacy VM still tracked without recorded placement has its
full commitment charged to every eligible NUMA node until it exits.
Shared pages in the immutable snapshot memory file may be cached on a
different node.

Set the host's integer ratios from 1 through 8 in a systemd drop-in. For example,
`sudo systemctl edit paperplanes-node` can install:

```ini
[Service]
Environment=PP_NODE_CPU_OVERSUBSCRIPTION=4
Environment=PP_NODE_MEMORY_OVERSUBSCRIPTION=2
```

The equivalent node flags are `--cpu-oversubscription` and
`--memory-oversubscription`. In a workload profile's `admission` object,
`cpu_oversubscription` and `memory_oversubscription` can set lower aggregate
ceilings for that profile on each host. Missing fields inherit the host
settings. The server's `MAX_SANDBOXES` in `/etc/paperplanes/server.env` and
the profile's `max_per_node` remain independent count limits. Drain the node
before restarting the node and server to apply policy changes.

The installed standalone node unit and the R1 host bootstrap set
`LimitNOFILE=65536`. At startup the node raises its soft descriptor limit to
the inherited hard limit and logs the effective limits, startup open count,
cleanup reserve, per-VM allowance and resulting `vm_ceiling` in the
`node file descriptor budget` event. Set the same systemd limit on older
drained nodes to increase the descriptor budget, then apply the service change.

```sh
sudo systemctl daemon-reload && sudo systemctl restart paperplanes-node
```

Memory ratios above 1 require encrypted disk swap on a dedicated host and a
Linux kernel with cgroup v2 swap accounting and memory PSI enabled
(`CONFIG_PSI`, available since Linux 4.20). Ubuntu 24.04 provides both.
The node requires at least 256 MiB and 10% of disk swap free at startup. The
effective commitment limit is the smaller of the ratio times usable RAM and
usable RAM plus disk swap after that reserve. Keep system services
within the configured memory reserve and leave swap enabled while VMs run.
Firecracker cgroups can swap up to their guest RAM allocation when the
effective profile ratio exceeds 1 and disk swap has that headroom at admission.
The node budgets all non-swappable
commitment against RAM. It rejects launches that lack available RAM or swap
headroom, or when 10-second full memory PSI reaches 1%. These controls cover
new admissions. Guest working sets can still grow concurrently, and heavy swap
can raise latency. Size the workload from measured sustained usage.

Warm clones share an immutable snapshot memory file. Firecracker maps the file
privately and allocates private pages on guest writes. The node still charges
the full commitment. Firecracker also supports guest-cooperative ballooning.
Free page reporting depends on guest support, and hinting is a developer-preview
feature. The capacity budget uses host-observed memory and disk swap.
[Firecracker v1.19.0 snapshot design](https://github.com/firecracker-microvm/firecracker/blob/v1.19.0/docs/snapshotting/snapshot-support.md)
· [Firecracker v1.19.0 balloon device](https://github.com/firecracker-microvm/firecracker/blob/v1.19.0/docs/ballooning.md)

The authenticated node diagnostics response includes logical CPUs, physical
RAM, committed vCPU and memory, effective host limits, remaining RAM and swap,
and memory pressure. The [density collector](../bench/density/README.md)
records these fields under `node_diagnostics.capacity`.
Multi-node hosts also report per-node limits and commitments in `numa_nodes`
and the placement of each VM, including parked clones, as `numa_node`.

## Verify the installation

Check both services and the authenticated inventory.

~~~bash
sudo systemctl is-active paperplanes-node paperplanes-server
api=http://127.0.0.1:8080/v0
curl -fsS --retry 10 --retry-connrefused "$api/healthz"
curl -fsS -H "Authorization: Bearer $read_token" "$api/nodes"
~~~

Use `recovery.degraded` in the API's health response for background recovery
alerts. HTTP 200 and `status: "ok"` still indicate the API is available during
retries. Runtime state storage failures still return HTTP 503. Both `/healthz`
and `/v0/healthz` on the API service report the same recovery details.

- `recovery.reconciliation` starts as `pending` and becomes `ok` after a
  successful sweep. A failed sweep reports `failing` with its consecutive
  failure count, error class and timestamp of the last successful sweep if
  available. The default alert threshold is three failed sweeps. Sweeps run
  about five seconds apart when no sweep is in progress.
- `recovery.warm_pools` reports the latest node inventory for each warm
  profile, keyed by profile ID. A profile starts as `preparing`, reports
  `ready` once the template is usable, and reports `failing` when template
  preparation or clone refill fails. Each profile has its own failure streak
  and defaults to three failures before degrading. The streak pauses during
  capacity-related refill deferrals. A successful check clears its streak and
  degradation.

Set `PP_API_RECONCILIATION_FAILURE_THRESHOLD` on `paperplanes-server` or
`PP_NODE_WARM_POOL_FAILURE_THRESHOLD` on `paperplanes-node` through a systemd
service drop-in to adjust the corresponding threshold. Each takes a positive
integer and is read at service start.

Both services log at `info` by default and leave out the timing of each
request. A hosted sandbox that fails to start logs a warning with the cause.
Set `RUST_LOG=info` in a service drop-in to add create and exec timings.

When reconciliation degrades, check
`journalctl -u paperplanes-server -u paperplanes-node` for inventory, cleanup,
or storage errors. A failed cleanup can keep sandbox capacity reserved until
the retry succeeds. For `warm_template` or `warm_refill`, check the node
journal for the affected profile and verify its guest assets and the node's
resource headroom. Recheck the API response after correcting the underlying
error to confirm the streak cleared.

Create an <code>agent</code> sandbox, run a command, and retrieve a file.

~~~bash
sandbox_id=$(
    curl -fsS -H "Authorization: Bearer $operate_token" \
        -H 'Content-Type: application/json' -d '{"profile_id":"agent"}' \
        "$api/sandboxes" | jq -er .id
)
sandbox="$api/sandboxes/$sandbox_id"

curl -fsS -H "Authorization: Bearer $operate_token" \
    -H 'Content-Type: application/json' -d '{"argv":["uname","-a"]}' "$sandbox/exec"

printf 'Paperplanes file check\n' | curl -fsS -X PUT \
    -H "Authorization: Bearer $operate_token" -H 'Content-Type: application/octet-stream' \
    --data-binary @- "$sandbox/files?path=/root/install-check"
curl -fsS -H "Authorization: Bearer $operate_token" "$sandbox/files?path=/root/install-check"
~~~

Verify the operate token receives HTTP 403 on delete, then delete the test
sandbox with the admin token.

~~~bash
status=$(
    curl -sS -o /dev/null -w '%{http_code}' -X DELETE \
        -H "Authorization: Bearer $operate_token" "$sandbox"
)
test "$status" = 403
curl -fsS -X DELETE -H "Authorization: Bearer $admin_token" "$sandbox"
~~~

If startup fails, inspect both service logs with <code>sudo journalctl -u
paperplanes-node -u paperplanes-server</code>.

## Connect to the Paperplanes console

The published `ppr` CLI from `@paperplanes/sdk` requires the hosted `/v1`
Control API. For a standalone installation, use the runtime's loopback
`/v0` HTTP API as shown in [Verify the installation](#verify-the-installation).

To connect this runtime to the Console, follow the
[Pilot install guide](https://github.com/Lasdw6/paperplanes-pilot/blob/main/docs/install.md)
on this host. Download the enrollment bundle
from **Settings → Self-hosted fleet**, and supply the separate
`operate` and `admin` bearer values at the setup prompts. Keep the runtime on
loopback. Pilot defaults to read-only access. To create sandboxes from Fleet,
grant `runtime.sandboxes.create`, select the `agent` profile, and set a
positive sandbox limit during setup. Enroll an approval passkey and check
`sudo pilot status` for console connectivity and runtime reachability.

## Troubleshoot guest out-of-memory kills

A guest out-of-memory (OOM) kill occurs when a workload exhausts usable memory inside the VM. The runtime exec response includes `guest_oom_kills` when the guest reports an increase during the command. Check that count alongside `exit_code` and output. A shell or task runner can return an ordinary nonzero exit after one of its child processes is killed. The count covers the whole guest during exec. Use the guest kernel log (`dmesg`) to identify the victim when available.

For large repositories running native TypeScript checks through Turbo, start with two concurrent tasks in a 16 GiB sandbox. For the pinned OpenCode workload, run this from the repository root.

~~~bash
bun turbo typecheck --concurrency=2
~~~

On c5d.metal, the default parallelism ran nine `tsgo` processes and reached 15.23 GiB of anonymous memory with zero swap before the guest killed one. At concurrency two, the same 16 GiB allocation completed four fresh-install cycles with zero guest OOM kills and typechecked in 44.9–45.6 seconds per cycle. If a workload needs higher parallelism, create it using a profile with more guest RAM (`resources.memory_mb`) and repeat the workload to validate its headroom. [Measured failure and workaround](https://github.com/Lasdw6/Paperplanes/issues/79#issuecomment-7447386330)

## Recovering SQLite state storage

The API reports HTTP 503 with code `storage_unavailable` after a fatal SQLite read or write error. Both health endpoints set `status` to `storage_unavailable`. Creates and lifecycle mutations are suspended. Exec and file operations continue for sandboxes whose metadata the runtime can still read and authorize. During the outage, the runtime checks node inventory before advertising local sandboxes as live.

The server retries SQLite every five seconds while the filesystem stays
writable. It reopens the database under the existing state lock, runs
`PRAGMA quick_check`, verifies a synchronous WAL commit, and reconciles missing
VMs before admitting creates again.

For a dedicated ext4 state volume configured by UUID in `/etc/fstab`, install
the current runtime and systemd configuration together. The API exits if it
loses the verified writable mount. The node keeps running. Systemd retries the
API with a five-second delay between failed starts. It can refresh udev for a
mapper that already reports the configured ext4 UUID. If ext4 has become
read-only, startup waits for the device to return, unmounts it normally, and
uses systemd's offline filesystem check before mounting it again. The API
runs `quick_check` and verifies a synchronous WAL commit before serving.

Check the mount, API logs, and kernel reports if retries continue.

~~~bash
sudo findmnt --mountpoint /var/lib/paperplanes/server -o SOURCE,UUID,FSTYPE,OPTIONS
sudo journalctl -b -u paperplanes-server -u var-lib-paperplanes-server.mount -u 'paperplanes-state-fsck@*'
sudo journalctl -k -b
~~~

A filesystem check that needs manual repair, a mismatched UUID, or a failed
SQLite integrity check keeps the API down. Stop `paperplanes-server` before
manual storage repair. Keep `paperplanes-node` running to preserve existing
VMs. Check the configured volume and SQLite integrity after repair, then start
`paperplanes-server`. For state placed on the host filesystem or a custom mount,
use the filesystem owner's recovery procedure if it needs an unmount or repair.

## Upgrade an enrolled host

Use Fleet for managed hosts with the current Pilot and the host operation
service enabled. A ready spare with matching profiles can take new work
during a runtime upgrade. On a single host, new admissions pause until the
operation completes or rolls back. Install both components from reviewed,
verified releases before enabling upgrades on an existing host. The installer
provides the host operation service, timer and executable. For an existing
managed runtime, an operator can install those files directly from the reviewed
checkout without restarting the runtime:

~~~bash
sudo install -m 0750 install/host-ops.py /usr/local/sbin/paperplanes-host-ops
sudo install -m 0644 install/{upgrade_compat,upgrade_node,release_statement}.py /usr/local/sbin/
sudo install -m 0644 install/paperplanes-host-ops.{service,timer} /etc/systemd/system/
sudo systemctl daemon-reload
~~~

Create `/etc/paperplanes-host-ops/releases.json` as root with mode `0600`.
Use the release tags and independently verified SHA-256 digests. For Pilot
pin the Linux archive. For the runtime pin the release's `SHA256SUMS` file.
The file maps each component and tag to its digest. Replace the runtime
placeholder with the independently verified digest before enabling host
operations. Use this release only on hosts with compatible Firecracker.

~~~json
{
  "pilot": { "v0.1.0-alpha.18": "51e11418fb3060d3ed7826b94d1b62c2de4ff3184302c8ef6fb1a81aeef8bd39" },
  "runtime": { "v0.1.0-alpha.32": "VERIFIED_RUNTIME_SHA256SUMS_SHA256" }
}
~~~

Run `sudo paperplanes-host-ops --enable`. New guided AWS setups enable the
executor as part of setup and can accept [signed release statements](host-release-signing.md).
The timer checks the local inbox and
Pilot reconnects with the operations capability. In **Fleet**, select the hosts,
enter the same release tags and digests, and approve the rollout. The console
waits for each host to finish before sending the command to the next. If a host
fails or rolls back, the rollout stops. Fleet shows progress and
`sudo journalctl -u paperplanes-host-ops.service` shows host-side details.

Runtime upgrades are for the managed hosted layout, with the bundled guest
image and the existing Firecracker, jailer, profiles and systemd units.
Choose releases that publish checksummed `guest-protocol` and
`upgrade-compat.json` matching the installed guest generation and kernel.
Route hosted admissions through the console and suspend any direct
local admissions while upgrading. Pilot restarts leave the runtime and its
sandboxes running.

Fleet host operations pause new admissions and wait for running sandboxes
and unresolved leases. A stopped hosted sandbox can carry its verified retained
disk through an upgrade when the runtime state schema and node protocol stay
compatible and both runtime builds support the durable retained-disk hold.
The executor from the installed runtime runs the upgrade, so an upgrade
starting from alpha.23 still uses alpha.23's drain requirements.

Both runtime binaries must report retained-hold protocol 2. The new node can
build and clean up warm templates while the hold protects retained archives.
Alpha.23 ignores the hold file and performs its normal warm-pool cleanup.
It cannot take part in a cutover that keeps retained disks. A binary reporting
protocol 1 can deny its own template cleanup during cutover, so the executor
also excludes it from retained-disk upgrades and held rollback.

A schema-changing upgrade waits until retained disks are released. A required
final backup that cannot finish can hold the disk indefinitely. Let the final
backup finish and enable disk release. If the old bucket is unavailable, point
backups at a working bucket and restart the runtime and node. The retained
disk can be captured again before it is released. If you delete the sandbox, its
disk is released, and the server keeps a copy until the last backup is stored.
[Give up that backup](state-backup.md#last-backups-that-are-not-stored-yet) if nobody
needs it. Disabling backups leaves any outstanding final backup
requirement in place. On a guided server provisioned through Pilot, disk
release is enabled only when setup receives
<code>PP_GUIDED_RELEASE_FINISHED_DISKS=1</code> or enrollment sets
<code>release_finished_disks</code> to true. A finished disk still blocks a
schema-changing upgrade when disk release is disabled.

Unidentified or uncertain disks also block. The protocol 2 deadline defaults
to two hours from the scheduled start or acceptance. Fleet reports blocker
counts at the deadline. The host operations journal records the archive paths
and lease details.
Runtime cutover causes a short service interruption. If verification fails,
the host attempts rollback before reopening admission. Recovery can require
a customer operator.

If Fleet reports **Needs operator recovery**, keep the host drained. The
operation journal and any backups are under `/var/lib/paperplanes-host-ops`.
Follow the [operator recovery steps](hosted-runtime.md#clear-a-recovery-required-operation)
before starting another rollout. For an orphaned retained-disk hold, the journal
prints the operation ID from <code>/etc/paperplanes/retained-cutover.json</code>.
Verify the retained archives and catalog, then move the active operation record
into its work directory. Keep the terminal status and work directory for
investigation. Run
<code>sudo paperplanes-host-ops --clear-retained-hold OPERATION</code> with
that ID before restarting the runtime.
Keep an operator Session Manager or SSH path available during the rollout.

## Enable Spot interruption handling

On a self-hosted EC2 Spot instance, enable the installed timer with
`sudo systemctl enable --now paperplanes-spot.timer`. It polls IMDSv2 every
five seconds. An interruption notice records the action in
`/run/paperplanes-spot-draining`. New sandboxes receive HTTP 409
`capacity_exceeded` with host resource `spot interruption`. Existing guests
can serve requests and checkpoint until EC2 interrupts the instance. The
marker persists until reboot or explicit operator removal. Inspect
`journalctl -u paperplanes-spot.service` for notice and cordon events.

The AWS hosted deployment enables the same timer when Spot interruption
logging is configured. Its hosted drain and CloudWatch reporting continue to
run alongside the local admission fence.

## Uninstall a host

Have a customer operator approve teardown. Stop sending new work to the host and
let running work finish. Delete retained sandboxes through their normal
approval flow. Move any protected sandboxes to safety before retiring the host.
Export any data and logs you need to retain.

In **Settings → Self-hosted fleet**, choose **Revoke** and approve with a
passkey registered for that Pilot. If setup stopped before registration,
follow [Pilot step 5](https://github.com/Lasdw6/paperplanes-pilot/blob/main/docs/install.md#5-revoke-an-incomplete-manual-enrollment).
Verify that the enrollment shows **Revoked** before removing certificates.
Revocation invalidates the active and staged renewal certificates and
disconnects the host. Rotating the Pilot certificate leaves the enrollment
active and does not satisfy `--enrollment-revoked`.

On the runtime host, run `sudo paperplanes-uninstall --approved --enrollment-revoked`.
If the installed release predates that command, run `sudo bash install/uninstall.sh
--approved --enrollment-revoked` from a trusted checkout of this repository.
The command refuses to proceed while sandbox jails exist. It also stops and names the
sandboxes if the [last backups](state-backup.md#last-backups-that-are-not-stored-yet)
of deleted sandboxes are not stored yet. Add `--discard-last-backups` to delete those.

Verify that `command -v pilot` and `command -v paperplanes` find no binary, that
`systemctl list-unit-files 'paperplanes-*' 'pilot.service'` shows no installed
units, and that `/etc/pilot`, `/var/lib/pilot`, `/etc/paperplanes` and
`/var/lib/paperplanes` are gone. The uninstaller removes managed data from the
sandbox filesystem. Independently managed mounts, shared packages and the
host's journal are owned by the operator. For a Terraform-managed AWS host,
complete the [AWS teardown and verification](aws-hosted.md#tear-down-and-verify).
