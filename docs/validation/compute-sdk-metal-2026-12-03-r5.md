# ComputeSDK validation on AWS bare metal, round 5

| Host | Burst success | Burst p50 | Burst p95 | Burst p99 | DAX total | DAX install |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| r7iz.metal-16xl | 100/100 | 0.323 s | 0.375 s | 0.378 s | 78.784 s | 39.436 s |

Round 4 Burst p50 was 0.268 s and default Sync DAX was 69.892 s. Round 5 Burst p50 changed
by +55.16 ms (+20.6%), and DAX took 8.892 s longer. Median runner create pre-send time rose
from 37.9 to 74.7 ms. API create-ready rose from 155.3 to 159.1 ms. The pool held 100 paused
clones before the burst. All 100 requests adopted a clone over one HTTP/2 connection, and
the journal recorded zero exec counter samples.

[Burst attempts and spans](compute-sdk-metal-2026-12-03-r5/raw/r7iz-burst.json.gz) · [Official DAX and diagnostic phases](compute-sdk-metal-2026-12-03-r5/raw/r7iz-dax-sync.json.gz) · [Round 4](compute-sdk-metal-2026-12-03-r4.md)

## Cold dependency install control

| Location | Install time | Receive bytes/s | Guest write MiB/s |
| --- | ---: | ---: | ---: |
| Bare-metal host | 10.897 s | 75,142,417 | — |
| Separate t3.medium runner | 39.665 s | 20,635,541 | — |
| 8-vCPU sandbox | 40.325 s | 19,780,518 | 88.1 |

The slow install also occurred on the unsandboxed runner. The sandbox and runner
received roughly 20 MB/s and finished within 0.66 s of each other. The metal host
used the same registry, received roughly 75 MB/s and finished in 10.897 s.
The controls show environment-dependent install throughput. They leave the
relative contributions of network, CPU and storage unresolved.

Each run used the pinned OpenCode commit `08fb47373509`, Bun 1.3.14 and Node 24.23.0. Fresh
checkouts and empty Bun caches preceded each serial install. The timer includes the pinned
`bun install` and lockfile diff. The bare-metal control used the host's default uplink and
sandbox XFS volume. The runner used its default network and root disk. Native receive rates
use interface counters. The sandbox rates use the guest exec counters. One observation per
location combines network, CPU and storage effects.

[Install controls with lockfile and Bun digests](compute-sdk-metal-2026-12-03-r5/raw/install-controls.json) · [Pinned DAX workload](https://github.com/computesdk/benchmarks/blob/5cf32d05b39e97a15072cf1b546dba7117d84a85/benchmarks/scripts/dax-benchmark.sh)

## Guest reclaim during typecheck

| Diagnostic | pgscan_direct | pgscan_kswapd | Guest OOM kills |
| --- | ---: | ---: | ---: |
| Round 4 m5n default | 631,681 | 222,045 | 0 |
| Round 4 r7iz weighted | 241,683 | 323,975 | 0 |
| Round 5 r7iz default | 3,363,272 | 6,261,409 | 1 |

The separate DAX diagnostic ran with `pp_exec_stats=debug` and recorded 1 guest OOM kill.
The guest kernel killed `tsgo` during typecheck. The diagnostic typecheck exited 1 after
76.511 s, and the guest `oom_kill` delta was 1. The official typecheck completed in 26.958
s. The guest reported 64 MiB dirty background, 192 MiB dirty limit and watermark scale 50.
Round 4 r7iz default lost its typecheck post-sample after a compiler SIGKILL, so the table
uses the completed weighted diagnostic. The two r7iz diagnostics applied the same 125 MiB/s
default-equivalent drive budget to the tested 8-vCPU guest.

## Release and environment

`v0.1.0-alpha.9` was published through the normal release workflow from green main at
`d52d644d087b`. The five provenance attestations and asset digests were verified, and the
installed runtime matched the release. The r7iz host and its separate t3.medium runner ran
in us-east-2c. The official DAX run used default Sync with 8 vCPU, 16 GiB RAM and 20 GiB
disk.

[Release](https://github.com/Lasdw6/Paperplanes/releases/tag/v0.1.0-alpha.9) · [Provenance and main CI](compute-sdk-metal-2026-12-03-r5/raw/release-verification.json) · [Host and runner details](compute-sdk-metal-2026-12-03-r5/raw/environment.json)

The final inventory at `2026-12-03T17:22:34Z` found zero active instances, EBS volumes and
ENIs in us-east-1, us-east-2 and us-west-2. Both benchmark instances and their tagged
resources were removed.

[Before inventory](compute-sdk-metal-2026-12-03-r5/raw/aws-before.json) · [Final inventory](compute-sdk-metal-2026-12-03-r5/raw/aws-after.json)
