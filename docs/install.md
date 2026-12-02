# Install Paperplanes on Ubuntu 24.04

Use an x86-64 Ubuntu 24.04 host with working <code>/dev/kvm</code>, outbound
internet access, and systemd. AWS bare metal and Hetzner dedicated servers
provide KVM. The installer checks that it can create a KVM VM before making
system changes.

## Get the source

~~~bash
sudo apt-get update
sudo apt-get install -y ca-certificates git openssl
git clone https://github.com/Lasdw6/Paperplanes.git
cd Paperplanes
~~~

For a pinned deployment, check out the intended Git tag or commit before
running the installer. During review, the Phase 1 installer is on the
<code>phase1/firecracker</code> branch.

## Create runtime tokens

Run these commands in a Bash session you can use for the verification below.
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
and add its UUID to <code>/etc/fstab</code> so it mounts at boot. Use a
root-owned mount directory that only root can write. The filesystem must
allow device nodes inside Firecracker jails. Choose capacity for the sum
of the profiles' maximum disks, plus snapshots and the free-space reserve.
For ten default <code>agent</code> sandboxes, a 64 GiB volume leaves space
for the ten 4 GiB disks and snapshot tests. SQLite stays under
<code>/var/lib/paperplanes/server</code> on a separate filesystem.

For a new, blank volume, identify its device with <code>lsblk -f</code>,
then substitute its actual device path for <code>/dev/DEVICE</code> below.
Existing ext4 filesystems use a copy and preallocation for each sandbox disk.

~~~bash
sudo apt-get install -y xfsprogs
sudo mkfs.xfs -m reflink=1 /dev/DEVICE
sudo mkdir -p /var/lib/paperplanes-sandboxes
disk_uuid=$(sudo blkid -s UUID -o value /dev/DEVICE)
printf 'UUID=%s /var/lib/paperplanes-sandboxes xfs defaults 0 0\n' "$disk_uuid" | sudo tee -a /etc/fstab
sudo mount /var/lib/paperplanes-sandboxes
~~~

~~~bash
sudo bash install/install.sh --token-config "$token_dir/runtime-tokens.json"
~~~

The installer installs the Ubuntu build and network tools it needs. It
fetches the checksum-pinned Rust bootstrap binary, installs the pinned
toolchain in a temporary directory, and uses the checked-in
<code>Cargo.lock</code> to build static <code>paperplanes</code> and
<code>pp-guest</code> binaries from the checkout. It verifies the upstream
Firecracker archive, including jailer, and the upstream CI guest kernel.
It builds an ext4 root filesystem from the pinned Debian Bookworm Slim OCI
image with <code>pp-guest</code> installed as PID 1 and the checksum-pinned
Node.js runtime available as <code>node</code>. The upstream downloads
and hashes are recorded in the [image manifest](../images/manifest.json).
Downloads and compilation use the locked, unprivileged
<code>paperplanes-build</code> account. The installer uses root to preserve
file ownership while assembling the ext4 image and to register the services.

For a published tag, check out the tag and add <code>--release vVERSION</code>
to install the prebuilt binaries, kernel, and root filesystem. The installer
verifies their SHA-256 checksums. The release workflow attests each artifact
and the checksum file. You can verify a downloaded artifact with
<code>gh attestation verify FILE --repo Lasdw6/Paperplanes</code>.

The runtime API binds to loopback port 8080. Systemd listens for the node
on <code>/run/paperplanes-node.sock</code> with mode <code>0660</code> and
group <code>paperplanes-node</code>. The API checks the socket's root UID
before sending the separate node credential. The non-Linux development
CLI offers <code>--fake</code> and an explicit <code>--dev-node</code> TCP
option for development peers.

Set a different fleet limit than the default 64 on a
fresh install with <code>--max-sandboxes</code>. To change it after install,
edit <code>MAX_SANDBOXES</code> in <code>/etc/paperplanes/server.env</code>
and restart <code>paperplanes-server</code>. To supply a set of workload
profiles at install, pass <code>--profiles-dir</code>. The installed profiles
are in <code>/etc/paperplanes/profiles</code>.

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
Each sandbox has a cgroup v2 CPU quota matching its vCPUs and a memory limit
that includes monitor overhead and 512 MiB for host-side disk writeback.
The block device limits bandwidth to 40 MiB/s so writes stay within that
budget. Each VM accepts one in-flight guest request.
Memory overcommit defaults to <code>1.0</code> on fresh installs and
upgrades. Enable it with <code>--memory-overcommit-ratio</code> at install,
or set <code>MEMORY_OVERCOMMIT_RATIO</code> in
<code>/etc/paperplanes/node.env</code> and restart the drained node.
The configured ratio multiplies physical RAM minus the host reserve for
reservation accounting. When enabled, admission also requires room for the
incoming VM's full budget above the larger of the reserve and 5% of physical
RAM. Linux memory PSI blocks new creates at 10% partial or 1% full stalls
over the previous 10 seconds. An unavailable or unreadable PSI file fails
admission. At a memory or PSI watermark the node returns HTTP 409 and
existing guests continue. The node does not evict running guests.

The sandbox cgroup subtree has an aggregate hard limit when memory
overcommit is enabled. It leaves the same 5% or configured reserve outside
the sandbox limit and maintains each VM's existing soft and hard limits.
A guest that faults more memory after admission can hit reclaim and,
at the limit, Linux can OOM-kill a process in the sandbox subtree.
The runtime does not target the API, node, or other host services.
Plan for guest failure if several tenants hit their limits simultaneously.
Firecracker ballooning and free-page reporting are follow-up work.

CPU admission counts configured vCPUs across all VMs, including paused
pool members and VMs still starting. The budget is online physical cores
times <code>--vcpu-overcommit-factor</code>, rounded down, with a default
of <code>4.0</code>. Set <code>VCPU_OVERCOMMIT_FACTOR</code> in the same
environment file to change it. On a 192 GiB, 36-core host dedicated to
short-lived headless workloads, start with memory ratio <code>1.5</code>
and vCPU factor <code>6.0</code> to reserve up to 100 profiles at 2 vCPU
and 2 GiB, subject to runtime pressure and the other limits. Leave memory
overcommit disabled for guests that routinely use their full allocation.

The node flag <code>--network-setup-concurrency</code> limits concurrent
namespace, TAP, and firewall setup. The default is 16 concurrent setups.
Waiting setups receive permits in arrival order. The node starts with a pool
of 16 unassigned stacks and refills it in the background. Change the target
with <code>--network-pool-size</code> at install, or set
<code>NETWORK_POOL_SIZE</code> in <code>/etc/paperplanes/node.env</code>
before restarting the drained node. Set it to zero to disable pre-creation.
Set <code>NETWORK_SETUP_CONCURRENCY</code> in the same file to change
the setup limit. At pool exhaustion the node creates stacks on demand.

Each stack starts with deny-by-default egress. The node installs the
profile allowlist before starting a guest. Released stacks are destroyed,
including their namespaces, TAPs, veths, firewall tables and transit-address
conntrack entries. A slot becomes available for a newly created stack only
after successful cleanup.
The bundled guest signals readiness over vsock after it starts listening for
commands. Images without guest protocol metadata use the health probe for
compatibility.

Profile definitions are immutable once registered. Before the first install,
set any custom admission limits or start mode in a profile directory and pass
<code>--profiles-dir</code>. For an installed definition, keep the existing
file and copy it to a new profile ID before changing fields. Start both
services with the new profile available and use its new ID in create calls.
Plan a maintenance window and drain sandboxes using approved deletes before
restarting the node. Editing a registered definition under its old ID prevents
the API service from starting.

For a snapshot-backed workload profile, use <code>{"mode":"warm"}</code>
in its <code>start</code> field and use the bundled guest image. The first
create boots one private template through
guest readiness with egress blocked, flushes its disk, and captures the
template. The node checks the stored Firecracker version and CPU model before
restoring it into a separate jail with a fresh namespace and TAP device.
A current bundled warm image boots with a shared lower root drive and a
private upper drive. The host lower file is root-owned and mode
<code>0444</code>, and Firecracker exposes it read-only to each guest. The
init process mounts the guest root with OverlayFS. Each upper file lives
inside its own jail, has the workload's disk size, and holds the full disk
reservation until removal. The writable drive keeps the 40 MiB/s
writeback limit. The node verifies the SHA-256 from the base file bytes on
first use, opens the digest-named file without following symlinks, and pins
the verified inode. The snapshot records the digest and keeps a read-only
link to that inode. Restore requires the writable disk to match its recorded
size exactly. [Linux OverlayFS](https://docs.kernel.org/filesystems/overlayfs.html)

The clones share root-owned, read-only snapshot backing files. Firecracker
maps guest memory privately, so writes belong to the individual clone.
[Firecracker snapshot memory](https://github.com/firecracker-microvm/firecracker/blob/v1.14.1/docs/snapshotting/snapshot-support.md#overview)
Before serving commands, the clone synchronizes UTC over vsock, receives a
new <code>/etc/machine-id</code>, updates its persistent and running hostname,
and reseeds its kernel RNG with 256 bits from the host. Templates contain
the bundled guest agent and the files baked into the image. The node rebuilds
the template after a node restart or an image, kernel, or workload definition
change. [Firecracker snapshot security](https://github.com/firecracker-microvm/firecracker/blob/v1.14.1/docs/snapshotting/snapshot-support.md#snapshot-security-and-uniqueness)

Set <code>"pool_size": 2</code> in that same <code>start</code> object to
provision two paused clones when the node starts. Idle clones count against
host resource admission. After the initial pool is consumed, creates restore
from the cached template. A capacity error during pool preparation leaves
the clones prepared so far available.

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

For any upgrade or reinstall, drain the node using approved sandbox deletes
and stop the API, node, and node socket before running the installer.
Upgrade both services together for the private node protocol v1.

~~~bash
sudo systemctl stop paperplanes-server paperplanes-node.socket paperplanes-node
~~~

The installer uses the node's lock while it stages the base image. It
refuses to stage an image while the node can admit sandboxes or when jail
directories remain on the sandbox volume. It also reclaims stale installer
staging files under that lock and starts the services after installation.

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

## Verify the installation

Check both services and the authenticated inventory.

~~~bash
sudo systemctl is-active paperplanes-node paperplanes-server
api=http://127.0.0.1:8080/v0
curl -fsS --retry 10 --retry-connrefused "$api/healthz"
curl -fsS -H "Authorization: Bearer $read_token" "$api/nodes"
~~~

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
