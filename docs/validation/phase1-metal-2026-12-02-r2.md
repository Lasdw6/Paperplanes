# Phase 1 bare-metal validation · 2026-12-02 · round 2

One fresh Ubuntu 24.04 Spot <code>c7i.metal-24xl</code> in
<code>us-east-2</code>, with Firecracker v1.14.1, Intel Xeon Platinum 8488C,
and Linux <code>7.0.0-1018-aws</code>. The host used a separate 80 GiB gp3
ext4 filesystem for sandbox disks. Both volumes were encrypted and set to
delete on instance termination. The final runtime was built on the host from
the public checkout at <code>315ddbff053e702c521a965a3f10a060fd302f02</code>.

## Time to first exec

Times are UTC. The fresh install followed the [Ubuntu install guide](../install.md)
with its default fleet cap. It used the public source checkout and compiled
the binaries on the host. The final source rebuild reused the same test host.

| Phase | Start and end | Elapsed |
| --- | --- | ---: |
| EC2 provisioning to cloud-init completion | 06:28:55 to 06:29:25 | 30 s |
| Operator delay to first SSH preflight | 06:29:25 to 06:30:05.071 | 40.1 s |
| Install clone dependencies and check out source | 06:30:05.071 to 06:30:21.444 | 16.4 s |
| Generate tokens, format and mount sandbox volume | 06:30:21.444 to 06:30:24.664 | 3.2 s |
| Run installer | 06:30:24.665 to 06:31:28.256 | 63.6 s |
| Health and inventory to first exec | 06:31:28.273 to 06:31:29.363 | 1.09 s |
| Launch to first documented exec | 06:28:55 to 06:31:29.363 | 2 min 34.36 s |
| Updated installer through first documented exec | 06:41:14.955 to 06:42:12.797 | 57.84 s |

Cargo reported 39.66 s for the fresh build and 40.69 s for the final
rebuild. [Round 1](phase1-metal-2026-12-02.md) reported at most 1 min 07 s
for its initial binary-bundle exec and at most 12 min 40 s to the successful
documented source run, which included earlier attempts.

## Runtime results

| Operation | Round 1 | Round 2 final runtime |
| --- | ---: | ---: |
| Cold create p50 / p95, ten VMs | 4,975.70 / 9,017.73 ms | 5,939.38 / 6,980.85 ms |
| <code>uname -a</code> p50 / p95, ten VMs | 6.03 / 6.28 ms | 6.13 / 9.42 ms |
| Pause / resume | 4.63 / 6.65 ms | 10.31 / 11.56 ms |
| Clock skew after resume / snapshot restore | 0.284 / 0.667 ms | 0.347 / 0.654 ms |
| Blocked TCP egress | 3,003.17 ms | 3,004.26 ms |
| Allowlisted TCP egress | 10.03 ms | 10.03 ms |

All ten VM boots and binary file round trips passed. The server rejected the
eleventh concurrent create with the fleet cap. An oversized profile returned
HTTP 409 <code>capacity_exceeded</code> with scope <code>host</code>, and
create rejected the discovery label <code>ppr.ignore</code>. Read and operate
tokens enforced their scopes. Full snapshot restore preserved the copied disk,
and a CPU mismatch was rejected. The single-slot profile rejected a second VM.
The original create result replayed after deletion.

The Unix socket was mode <code>0660</code>, owned by root and the dedicated
<code>paperplanes-node</code> group. An unprivileged account could not open it.
The host ran the socket regression against a local fixture with the wrong UID.
The fixture received zero bytes. A separate Unix socket fixture provided part
of a guest reply over successive reads. The 220 ms deadline included the
handshake and rejected the partial reply.

The agent profile's hard cgroup memory limit was 1,811,939,328 bytes. An
oversized allocation inside the guest was OOM-killed in 2,107.10 ms, with
1,034,678,272 bytes peak host cgroup memory recorded at the end of the CPU test.
One busy guest vCPU consumed 4,004.79 ms of cgroup CPU over 4,008.68 ms wall
time with a one-vCPU quota.

The disk-fill workload hit guest ENOSPC on its preallocated 4 GiB image
after 108.32 s. Another VM executed in 4.26 ms during the fill and passed
a binary file round trip afterward. SQLite inventory responded in 0.95 ms
during the fill and 0.70 ms afterward. The VM image and SQLite filesystem
had distinct devices. Setting each of the configured memory and disk
reserves higher than available resources produced HTTP 409
<code>capacity_exceeded</code> with scope <code>host</code>.

With one VM's guest exec blocked on a 90-second sleep, a second VM executed
in 3.45 ms. Concurrent exec on the blocked VM returned HTTP 409, and admin
deleted it in 191.52 ms. The pending call ended when the VM died.

After the jailer created its cgroup during a new create, the harness sent
SIGKILL to the node. Systemd restarted it, the SQL reservation cleared, and
a new VM was created and deleted within 3.43 s of the original create.
The checks found zero orphaned jailer or Firecracker processes, cgroups,
jails, snapshots, namespaces, TAP/veth links, or nftables tables.

The live node reported <code>NoNewPrivileges=yes</code>,
<code>ProtectSystem=strict</code>, <code>PrivateTmp=yes</code>, and the
[documented capability set](../install.md). The release workflow was added
without publishing a tag or release.

## Operator steps and corrections

1. Provisioned one Spot node, two gp3 volumes and a disposable VPC. The
   instance used termination on shutdown and cloud-init scheduled
   <code>shutdown -h +240</code>. SSH ingress was limited to the workstation.
2. Checked cloud-init and KVM, installed clone prerequisites, checked out
   the review branch, and generated scoped tokens. Formatted the new sandbox
   volume, added its UUID to fstab, and mounted it before running the installer.
   The documented smoke test completed a create, exec, binary-safe file path,
   and scoped deletion.
3. The suite used the documented fleet-limit configuration to reduce the
   cap to ten and installed two validation workload profiles. The first
   disk-fill attempt hit a Firecracker host cgroup OOM because dirty writeback
   pages charged to the VM exceeded its overhead budget. The runtime now
   reserves 512 MiB for writeback, uses a reclaim threshold below the hard
   ceiling, and limits block bandwidth to 40 MiB/s.
4. A same-host retry initially replayed prior idempotency keys as designed.
   The suite now generates a new key prefix for each run. The installer also
   removed a Rustup home-directory warning from the unprivileged build path.
   A source rebuild and explicit service restart applied the updated runtime.
5. Ran the synthetic socket tests from source on the metal host. The
   isolated VMM test build exposed a feature-dependent socket conversion.
   The final build uses the standard owned file descriptor conversion, and
   both socket regressions passed.

Formatting, Clippy with warnings denied, and the locked Rust workspace tests
passed on Windows and WSL Debian. GitHub Actions passed both Rust and
static-musl checks on the metal-tested code.

## AWS teardown

All calls used the <code>baselayer</code> profile in <code>us-east-2</code>.
Termination was requested at 06:45:16 UTC and confirmed at 06:52:24 UTC.
During the EC2 shutdown delay, a force-termination retry was issued, the
one-time Spot request was canceled, and the validation key pair was deleted.
Both delete-on-termination volumes were removed. The disposable security group,
subnet, gateway, and VPC were deleted.

EC2 describe calls returned zero resources tagged
<code>project=paperplanes-test</code> for instances, volumes, interfaces,
key pairs, security groups and rules, subnets, gateways, route tables, network
ACLs, VPCs, Spot requests, owned snapshots, and owned AMIs. The EC2 and regional
tag indexes temporarily retained entries. Direct lookup confirmed those
resources had been deleted before their retained tags were cleared.

Final verification at 06:53:59 UTC returned zero
<code>project=paperplanes-test</code> and <code>owner=codex-phase1-fix</code>
entries in the EC2 tag index and zero project-tag matches in the regional
resource tag inventory. Total teardown and verification took 8 min 43 s.
