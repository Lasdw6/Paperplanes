# Shared read-only root on warm starts

One Ubuntu 24.04 Spot `c7i.metal-24xl` ran three source builds and the
loopback public API client. Main was `efc60e2`, warm
cap 8 with the original rootfs was `c2e4fb7`, and warm
cap 8 with a shared lower and private upper was `7cb7b5a`.
The host had 96 vCPUs, 185.04 GiB available RAM, and 627.41 GiB free
on a 640 GiB gp3 XFS sandbox volume provisioned at 6,000 IOPS and 500 MiB/s
before installation. The workload settings were 1 vCPU, 1 GiB RAM, and
4 GiB disk, with fleet and workload limits of 100. Both warm modes built
one template before measured attempts. The Ubuntu installer used each
revision's matching guest agent. Both warm runs explicitly passed a
network cap of 8. The proposed node uses that cap by default. The tested
warm workload was opt-in. See the [methodology](README.md).

The [per-attempt data](10-shared-root-samples.jsonl) cover 2,880 requests.
The [host timeline](10-shared-root-host.jsonl) records read bytes, CPU
accounting, runnable tasks, and concurrency. Both use relative timings and
carry no sandbox IDs or addresses.

## End-to-end time to `node -v`

Results pool three repetitions per cell. Times are p50 / p95 / p99 in
seconds, with successes and attempts in parentheses.

| N | Host cache | Main | Warm cap 8, private root | Warm cap 8, shared base |
|---:|---|---:|---:|---:|
| 10 | cold | 1.580 / 2.417 / 2.481 (30/30) | 1.036 / 1.067 / 1.068 (30/30) | 0.996 / 1.004 / 1.004 (30/30) |
| 10 | warm | 1.362 / 1.436 / 2.169 (30/30) | 0.650 / 0.722 / 0.722 (30/30) | 0.512 / 0.600 / 0.601 (30/30) |
| 50 | cold | 2.176 / 3.844 / 4.931 (150/150) | 2.027 / 2.337 / 2.345 (150/150) | 1.206 / 1.424 / 1.484 (150/150) |
| 50 | warm | 1.916 / 3.755 / 4.562 (150/150) | 2.157 / 2.430 / 2.432 (150/150) | 1.401 / 1.467 / 1.470 (150/150) |
| 100 | cold | 3.928 / 6.009 / 6.857 (300/300) | 5.226 / 6.031 / 6.066 (300/300) | 2.075 / 2.902 / 3.039 (300/300) |
| 100 | warm | 4.006 / 5.640 / 6.803 (300/300) | 5.865 / 6.117 / 6.149 (300/300) | 2.324 / 2.785 / 2.924 (300/300) |

The shared-base change met both latency targets without reducing success in
6/6 cells against main and 6/6 cells against the original
warm-cap-8 configuration.

## Host reads during first exec

Each sample below had at least one fifth of the requested concurrency in
first exec at its midpoint. Values are medians of repetition-level sums for
read MiB and time-weighted percentages for I/O wait. Read totals include
any overlapping create I/O.

| N | Host cache | Main MiB / wait % | Private root MiB / wait % | Shared base MiB / wait % |
|---:|---|---:|---:|---:|
| 10 | cold | 183.0 / 4.0 | 233.8 / 5.4 | 41.8 / 7.1 |
| 10 | warm | 198.7 / 4.3 | 206.9 / 4.4 | 0.0 / 0.1 |
| 50 | cold | 807.4 / 7.6 | 1042.6 / 21.4 | 43.1 / 5.0 |
| 50 | warm | 665.8 / 8.6 | 1031.0 / 24.5 | 0.0 / 0.4 |
| 100 | cold | 1796.2 / 19.8 | 2069.7 / 35.9 | 43.4 / 5.3 |
| 100 | warm | 1686.6 / 20.4 | 2040.7 / 35.4 | 0.3 / 0.6 |

## Phase p50 at N=100

| Phase | Main cold | Private cold | Shared cold | Main warm | Private warm | Shared warm |
|---|---:|---:|---:|---:|---:|---:|---:|
| mutate_wait | 0.055 | 0.057 | 0.055 | 0.060 | 0.058 | 0.057 |
| admit | 408.639 | 369.259 | 375.841 | 609.683 | 581.440 | 570.559 |
| node_rpc | 0.452 | 0.518 | 0.501 | 0.539 | 0.597 | 0.645 |
| host_admit | 4.379 | 5.035 | 4.971 | 4.519 | 4.999 | 5.006 |
| disk_stage | 16.233 | 21.122 | 20.389 | 17.245 | 19.699 | 19.669 |
| cgroup | 0.023 | 0.047 | 0.045 | 0.021 | 0.042 | 0.040 |
| netns_wait | — | 392.747 | 375.139 | — | 172.709 | 206.035 |
| netns_tap_nft | 368.183 | 156.761 | 152.168 | 327.670 | 154.359 | 153.022 |
| jailer_spawn | 42.385 | 43.108 | 42.962 | 24.231 | 42.674 | 42.643 |
| firecracker_boot | 18.150 | — | — | 15.776 | — | — |
| snapshot_load | — | 6.562 | 6.934 | — | 6.629 | 6.766 |
| guest_ready | 809.951 | 69.263 | 7.358 | 838.809 | 14.623 | 6.978 |
| critical_path | 2042.738 | 1511.760 | 1507.118 | 2177.182 | 1718.935 | 1702.929 |
| exec_admit | 29.978 | 126.107 | 177.770 | 11.815 | 260.359 | 241.390 |
| exec_node_dispatch | 3.602 | 0.590 | 0.579 | 3.400 | 0.554 | 0.516 |
| vsock_connect | 0.206 | 0.228 | 0.222 | 0.184 | 0.226 | 0.223 |
| rpc_total | 1092.590 | 3265.265 | 346.517 | 1064.393 | 3651.262 | 337.509 |
| exec_received | 0.126 | 0.133 | 0.133 | 0.127 | 0.132 | 0.125 |
| exec_spawned | 78.344 | 45.174 | 4.781 | 70.390 | 256.158 | 3.085 |
| exec_exited | 1062.421 | 3018.951 | 340.351 | 1019.335 | 3385.869 | 333.309 |
| client_after_create | 1218.465 | 3427.565 | 535.811 | 1109.971 | 3788.079 | 582.046 |

All phase times are milliseconds.

## Isolation

The base file's mode was 0444, its owner was root, and the installer,
snapshot, and three VM jails shared the same inode. The snapshot record
pinned the digest. Guest tests read the lower block device as read-only,
the upper as writable, and the mounted root as OverlayFS. The three upper
files had separate inodes and owners and a 4 GiB length. The prior base
retained its inode, checksum, owner, and mode across installation.

A file written in one clone was visible there and absent from both its
sibling and the clone created later. The filler hit ENOSPC on its own
4 GiB upper after 108.337 s. Siblings
executed Node, SQLite inventory remained responsive, and the host retained
at least 622.05 GiB free. The fill
reported 0 cgroup OOMs. Clones had distinct machine IDs,
hostnames, boot IDs, random streams, and namespace inodes. Guest time
samples fell within their host request and response brackets. The replay
check returned 32 replies for one VM and
replayed the same response after deletion.
