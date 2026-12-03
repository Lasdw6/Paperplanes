# ComputeSDK metal validation, round 7

One idle r7iz.metal-16xl and one separate t3.medium runner ran in us-east-2c. An idle node is
the best case for burst credits. The public installer supplied alpha.10, and the installed
runtime digest matched the five-asset provenance audit. The pinned ComputeSDK/OpenCode
workload and cold 8-vCPU / 16-GiB / 20-GiB guest match round 6. Sync, the 3 GiB credit
capacity, the 125 MiB/s sustained share, and the 500 MiB/s node cap in each direction used
production defaults. IOPS caps were unset.

| Run | Success | Burst p50 | Burst p95 | Burst p99 | DAX install | DAX typecheck | DAX total |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Burst | 100/100 | 0.576 s | 0.611 s | 0.613 s | — | — | — |
| Official DAX Sync | 7/7 phases | — | — | — | 15.837 s | 26.801 s | 55.740 s |
| Back-to-back DAX Sync | 7/7 phases | — | — | — | 15.705 s | 26.272 s | 53.944 s |

Burst adopted 100/100 paused clones with exec sampling off. The round 5 Burst p50 was 0.323 s.
The round 6 DAX took 68.423 s, with a 29.374 s install. The runner invoked the second DAX
0.007 s after the first command returned, with the node still running. Each fresh sandbox
received 3,072 MiB at launch. Their grants were 67.0 s apart, longer than the 24.6 s needed to
replenish one full grant.

[Burst attempts and spans](compute-sdk-metal-2026-12-03-r7/raw/burst.json.gz) · [DAX results and launch grants](compute-sdk-metal-2026-12-03-r7/raw/dax-pair.json.gz) · [Host and pins](compute-sdk-metal-2026-12-03-r7/raw/environment.json) · [Release provenance](compute-sdk-metal-2026-12-03-r7/raw/release-verification.json) · [Main CI](https://github.com/Lasdw6/Paperplanes/actions/runs/47198402594) · [Release workflow](https://github.com/Lasdw6/Paperplanes/actions/runs/47198901029)

## DAX diagnostics

| Install guest writes | Stored credits before → after | Refill-adjusted estimate | Typecheck direct / kswapd scans | Guest OOM kills | Typecheck exit |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 209.3 MiB/s | 2,805.9 → 2,095.7 MiB | 3,072.0 → 2,773.7 MiB | 4,548 / 210,283 | 0 | 0 |

Firecracker snapshots taken in host RAM bracketed install. The stored balance is the
serialized byte budget. The refill-adjusted estimate adds time since the last update and
clamps at the bucket capacity. The snapshot pauses are outside the diagnostic install timer.
The node sampled exec counters with `pp_exec_stats=debug`.

An initial diagnostic snapshot charged its output pages to the VMM cgroup and triggered a
VMM-cgroup OOM on the host. The completed diagnostic preallocated the snapshot buffer from the
host observer outside the VMM cgroup. Both instruments ran only during diagnostics.

During install, the host node cgroup averaged 7.3 MiB/s reads and 190.6 MiB/s writes on the
sandbox device. The highest sampled one-second rates were 58.0 and 529.8 MiB/s. The kernel
allows temporary bursts around the physical ceiling. Node I/O PSI increased 2920.7 ms (some)
and 2920.7 ms (full). The kernel block-throttle probe queued 1,665 of 12,425 block I/O
submissions to the sandbox device over the diagnostic install bracket.

[Credit snapshots, io.stat, PSI, reclaim and OOM evidence](compute-sdk-metal-2026-12-03-r7/raw/dax-diagnostic.json.gz) · [Firecracker token-bucket persistence](https://github.com/firecracker-microvm/firecracker/blob/v1.14.1/src/vmm/src/rate_limiter/persist.rs) · [Linux cgroup I/O counters](https://docs.kernel.org/admin-guide/cgroup-v2.html#io-interface-files)

## Published ComputeSDK reference

The other provider rows use ComputeSDK's November 27, 2026 results. Providers used different
images, hardware, networks and runner paths. Daytona may run DAX at 4 CPU / 8 GiB due to plan
limits. Modal's 8 vCPU are 4 physical cores.

| Runtime | Burst p50 | Burst p95 | Burst p99 | Burst success | DAX total |
| --- | ---: | ---: | ---: | ---: | ---: |
| Paperplanes, r7iz round 7 | 0.576 s | 0.611 s | 0.613 s | 100/100 | 55.740 s |
| Blaxel | 0.36 s | 0.40 s | 0.41 s | 100% | 60.21 s |
| Daytona | 0.56 s | 0.74 s | 0.77 s | 100% | 81.25 s |
| Modal | 0.64 s | 0.81 s | 0.86 s | 100% | 47.40 s |
| E2B | 1.11 s | 1.40 s | 1.53 s | 100% | 91.72 s |

[Published Burst](https://www.computesdk.com/benchmarks/sandboxes/burst-tti) · [Published DAX](https://www.computesdk.com/benchmarks/sandboxes/dax) · [Prior method](compute-sdk-metal-2026-12-03-r6.md)

## Teardown

The final inventory at 2026-12-03T21:06:05Z found zero active instances, volumes, and ENIs in
us-east-1, us-east-2, and us-west-2.

[Before inventory](compute-sdk-metal-2026-12-03-r7/raw/aws-before.json) · [Final inventory](compute-sdk-metal-2026-12-03-r7/raw/aws-after.json)
