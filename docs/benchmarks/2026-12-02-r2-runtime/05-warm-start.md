# Warm starts from a guest-ready template

## Initial experiment

Both modes were measured on the same `c7i.metal-24xl` with one source-built
runtime at `0bef91c`. The two workload profiles have identical resources and
guest assets. One profile starts cold and the other restores a snapshot
after preparing its private template. The operator followed the
[Ubuntu install guide](../../install.md).

This session used a separate 640 GiB gp3 XFS volume to allow for the
temporarily staged snapshot memory and disk for 100 simultaneous restores.
It kept 6,000 IOPS, 500 MiB/s throughput, and the profile and fleet limits
of 100. The cold-cache trials clear host caches while retaining the snapshot
artifact. The benchmark records the first warm create separately because it
includes building the template. The measured bursts restore on demand. A
separate three-request check exercises two pre-provisioned clones and one
on-demand restore.

Time to first successful command in seconds, with successful attempts in
parentheses.

Both modes' [per-attempt timings](05-warm-start-initial.jsonl) are available.

| N | Cache | Before p50 / p95 / p99 (pass) | After p50 / p95 / p99 (pass) |
|---:|---|---:|---:|
| 10 | cold | 1.517 / 1.527 / 2.316 (30/30) | 1.020 / 1.037 / 1.285 (30/30) |
| 10 | warm | 1.365 / 2.120 / 2.158 (30/30) | 0.814 / 0.884 / 0.884 (30/30) |
| 50 | cold | 2.007 / 3.621 / 4.435 (150/150) | 4.720 / 5.898 / 6.064 (150/150) |
| 50 | warm | 1.961 / 3.203 / 4.070 (150/150) | 4.470 / 5.704 / 5.840 (150/150) |
| 100 | cold | 4.506 / 5.813 / 6.062 (300/300) | 8.537 / 10.467 / 10.942 (237/300) |
| 100 | warm | 4.617 / 5.649 / 6.182 (300/300) | 7.475 / 9.711 / 9.937 (215/300) |

After, cold-cache N=100 phase percentiles in milliseconds.

| Phase | p50 | p95 | p99 | Samples |
|---|---:|---:|---:|---:|
| admit | 430.412 | 8371.660 | 9821.201 | 237 |
| cgroup | 0.041 | 3.244 | 13.411 | 237 |
| disk_stage | 27.670 | 144.919 | 168.190 | 237 |
| guest_ready | 1281.969 | 2986.774 | 3068.570 | 237 |
| host_admit | 5.878 | 167.308 | 214.414 | 237 |
| jailer_spawn | 42.791 | 103.621 | 108.046 | 237 |
| netns_tap_nft | 150.121 | 390.783 | 486.823 | 237 |
| snapshot_load | 29.868 | 58.359 | 69.994 | 237 |
| warm_lookup | 0.012 | 0.038 | 0.057 | 237 |

The first implementation used a separate memory backing inode per restore
and a three-second initialization deadline. At N=100, the node returned
HTTP 500 after initialization timed out. The functional run verified
distinct machine IDs, hostnames, boot IDs, kernel random streams, and
network namespaces. Clone file writes remained isolated. The maximum
observed clock skew was 128.925 ms.

## Read-only shared backing retest

Both modes used the same source-built runtime at `2fe7576`, based on main
`4ad07da`. This version shares root-owned read-only memory and VM-state
backing files, and allows the profile's readiness timeout for the clone
handshake. Both profiles use the same one-vCPU, 1 GiB RAM, and 4 GiB disk
settings. The only profile difference is start mode. As in the first run,
the fleet and profile limits were 100. The spot host had 183.11 GiB of
available memory and 626.13 GiB of free space on its 640 GiB XFS sandbox
volume before measured bursts. See the [common methodology](README.md).

Both modes' [per-attempt timings](05-warm-start.jsonl) are available. Time to
first successful command is in seconds. The warm template was initialized
before the measured bursts. A separate first warm create took 2.751 s
through `node -v`, including template creation.

| N | Cache | Before p50 / p95 / p99 (pass) | After p50 / p95 / p99 (pass) |
|---:|---|---:|---:|
| 10 | cold | 1.552 / 2.375 / 2.389 (30/30) | 1.065 / 1.081 / 1.082 (30/30) |
| 10 | warm | 1.345 / 2.179 / 2.180 (30/30) | 0.685 / 0.744 / 0.831 (30/30) |
| 50 | cold | 2.103 / 3.891 / 4.623 (150/150) | 2.106 / 2.631 / 2.648 (150/150) |
| 50 | warm | 2.023 / 3.523 / 3.898 (150/150) | 1.654 / 2.177 / 2.286 (150/150) |
| 100 | cold | 4.140 / 5.864 / 6.523 (300/300) | 4.477 / 5.274 / 5.405 (300/300) |
| 100 | warm | 3.933 / 5.663 / 6.424 (300/300) | 4.413 / 5.215 / 5.349 (300/300) |

Cold-cache N=100 phase times in milliseconds. Parentheses contain the
number of attempts that emitted that phase.

| Phase | Before p50 / p95 / p99 (samples) | After p50 / p95 / p99 (samples) |
|---|---:|---:|
| admit | 499.248 / 3825.099 / 4884.198 (300) | 932.662 / 2756.165 / 3537.392 (300) |
| cgroup | 0.023 / 0.415 / 8.743 (300) | 0.027 / 0.253 / 12.378 (300) |
| disk_stage | 17.320 / 139.909 / 156.654 (300) | 20.688 / 147.349 / 160.838 (300) |
| firecracker_boot | 17.498 / 33.661 / 49.749 (300) | Unavailable |
| guest_ready | 826.133 / 937.384 / 954.197 (300) | 72.482 / 132.430 / 144.024 (300) |
| host_admit | 4.328 / 28.071 / 47.025 (300) | 5.627 / 65.248 / 102.103 (300) |
| jailer_spawn | 29.084 / 86.960 / 105.726 (300) | 42.406 / 92.610 / 111.884 (300) |
| netns_tap_nft | 380.421 / 766.599 / 883.296 (300) | 420.161 / 851.830 / 980.660 (300) |
| snapshot_load | Unavailable | 3.972 / 7.551 / 11.685 (300) |
| warm_lookup | Unavailable | 0.010 / 0.023 / 0.039 (300) |

All 960 requests succeeded in each mode. Warm start lowered p50 and p95 at
N=10 in both cache conditions and at warm-cache N=50. Cold-cache N=50 p50
changed by 3 ms. At N=100 p95 fell by 590 ms with cold caches and 448 ms with
warm caches. P50 increased by 337 ms and 480 ms respectively. The stock
agent profile stays cold. Warm start is available by explicit workload
configuration, with the change held in draft under the round's merge gate.

The pool check completed three requests with two pre-provisioned clones
and one on-demand restore. The isolation check confirmed distinct network
namespaces, machine IDs, hostnames, boot IDs, random streams, and private
clone writes. Both VMMs used the same root-owned, mode-0444 backing inode.
Guest time samples fell within their host request and response timestamps.
A concurrent 4 GiB CoW sandbox reached its own disk limit in 102.413 s.
The sibling warm clone still executed Node, SQLite inventory responded, no
cgroup OOM occurred, and the sandbox volume kept at least 621.45 GiB free.
