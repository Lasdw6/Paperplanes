# Shared-root security rechecks

The initial check compared `abaf9b8` with `a807d79` on a Spot
`c7i.metal-24xl` with 96 vCPUs. The follow-up compared `a807d79` with
`a5beece` on a Spot `c5n.metal` with 72 vCPUs across 36 physical cores.
Each comparison ran both source builds on the same Ubuntu 24.04 host.
Before installation, the XFS volumes each had 627.41 GiB free and the
hosts had 185.14 and 185.51 GiB available RAM. The volumes used 6,000
IOPS and 500 MiB/s provisioned throughput.

The loopback client created 100 sandboxes concurrently through the public
API and timed through the first successful `node -v`. Each build ran
three repetitions per host-cache state with admission limits of 100 and a
network setup limit of eight. Cold repetitions dropped the Linux page
cache before the burst. Both builds primed one warm snapshot before
measurement. On the follow-up host, the two unprimed smoke tests took
23.461 and 23.080 seconds through the first exec. Their warm lookup phases,
including image verification and template construction, took 22.959 and
22.602 seconds. The [original shared-root comparison](10-shared-root.md)
covers N=10, 50 and 100 for the performance change against main.

## End-to-end time through first exec

Cells show p50 / p95 / p99 in seconds and successes / attempts.

| Run | N | Host cache | Before | After |
|---|---:|---|---:|---:|
| Initial | 100 | cold | 2.186 / 2.833 / 2.995 (300/300) | 2.031 / 2.884 / 3.105 (300/300) |
| Initial | 100 | warm | 2.320 / 2.756 / 2.959 (300/300) | 2.321 / 2.748 / 2.833 (300/300) |
| Follow-up | 100 | cold | 2.056 / 3.799 / 4.059 (300/300) | 2.119 / 3.695 / 3.916 (300/300) |
| Follow-up | 100 | warm | 2.176 / 3.701 / 3.938 (300/300) | 2.174 / 3.751 / 4.035 (300/300) |

All attempts succeeded. The security rechecks recorded mixed p50 and p95
changes.

## Host reads during first exec

Values show medians of repetition-level read MiB and time-weighted I/O wait
percentage. The exec window includes samples with at least 20 concurrent
first execs. Overlapping create I/O contributes to these host readings.

| Run | N | Host cache | Before MiB / wait % | After MiB / wait % |
|---|---:|---|---:|---:|
| Initial | 100 | cold | 42.9 / 7.9 | 42.7 / 6.8 |
| Initial | 100 | warm | 0.4 / 0.7 | 0.3 / 0.7 |
| Follow-up | 100 | cold | 43.0 / 7.3 | 43.7 / 8.9 |
| Follow-up | 100 | warm | 0.0 / 0.7 | 0.0 / 0.7 |

## Follow-up phase p50 in milliseconds

| Phase | Cold before | Cold after | Warm before | Warm after |
|---|---:|---:|---:|---:|
| admit | 462.594 | 396.635 | 555.884 | 553.422 |
| node_rpc | 0.797 | 0.781 | 0.826 | 0.831 |
| disk_stage | 20.494 | 20.136 | 19.976 | 19.462 |
| netns_wait | 536.064 | 541.357 | 341.037 | 355.159 |
| netns_tap_nft | 204.513 | 196.056 | 197.683 | 203.348 |
| jailer_spawn | 44.421 | 44.469 | 43.923 | 43.814 |
| snapshot_load | 7.783 | 8.010 | 6.155 | 6.293 |
| guest_ready | 9.332 | 8.947 | 8.511 | 8.060 |
| critical_path | 1562.116 | 1584.759 | 1668.548 | 1661.571 |
| exec_admit | 69.323 | 49.190 | 118.413 | 103.913 |
| vsock_connect | 0.273 | 0.254 | 0.255 | 0.250 |
| rpc_total | 365.497 | 363.159 | 358.373 | 358.388 |
| exec_exited | 358.467 | 356.974 | 352.331 | 352.591 |
| client_after_create | 447.844 | 418.985 | 481.764 | 470.072 |

The [attempt data](11-runtime-security-samples.jsonl) contains 2,400
sanitized rows and retains both sides for each run. The
[host timeline](11-runtime-security-host.jsonl) carries the same run and
revision labels. The [methodology](README.md) describes percentile
calculation and phase reconciliation.

## Physical lifecycle checks

- A gateway timeout during the first warm template build held the
  reservation until the node acknowledged cleanup. Available capacity
  moved from one to zero to one.
- A forced namespace deletion failure left the temporary template and
  its reservation under the same ID. Removing the fault let reconciliation
  reap the template and return capacity. Reconciliation also removed a
  separate orphan VM and an untracked jail.
- A registered create held in networking past its deadline never started
  a VM. In a separate check, a real VM booted an init that withheld
  readiness. Its VMM process was observed gone 100.411 ms after expiry.
  The host had zero remaining jails, cgroups, namespaces, veth links,
  TAPs, nftables tables or VMM processes. The replacement VM's TAP was
  verified through netlink before its deletion.
- An expired request left the pre-provisioned paused VM available. The next
  valid request adopted its jail and namespace. Deleting that sandbox
  removed its resources.
- The systemd watchdog brought the API back after the validator was
  killed during the isolated phase. It owns the stop and restart with
  a 45-second service lifetime. [systemd service settings](https://www.freedesktop.org/software/systemd/man/255/systemd.service.html)

The [physical test script](11-runtime-security-metal.py) is for a
disposable, dedicated host. Run it as root from the setup directory with
the installed source under `instrumented/` and a scoped admin token in
`admin-token`. Start with an empty node and installed `agent`,
`agent-warm`, and `agent-warm-failure` profiles. Both warm profiles use
`start.mode = warm` with no pool. Run the `--dedicated-metal lifecycle`
mode for the fault checks and `--dedicated-metal pool` for pool and
watchdog checks.

## Installer validator

The installed runtime passed the full scoped-token validator on the
follow-up host. Ten concurrent creates succeeded and the eleventh hit the
server cap. The isolated raw restore rejected a CPU mismatch, preserved
the private disk and restored the guest clock within 31.837 ms. The
restore operations had a separate cleanup budget inside the watchdog
window.

The filler hit ENOSPC on its 4 GiB logical disk after 99.59 seconds. The
host volume still had free space. A peer exec took 8.38 ms and SQLite
inventory took 0.83 ms during the fill and 1.29 ms after it. A node
SIGKILL during create cleaned up and admitted a replacement in 3.60
seconds.

An earlier source install stopped at a missing Linux import. The repeated
Spot requests initially ran out of capacity. The follow-up host was
placed by a one-instance, capacity-optimized Spot Fleet. The physical
test rerun used netlink to inspect the TAP inside the actual VMM network
namespace. The validator rerun checked the logical cap and remaining host
space on XFS. [EC2 instant Fleet configuration](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/instant-fleet.html)
