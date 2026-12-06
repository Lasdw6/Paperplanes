# ComputeSDK metal validation with NUMA placement

On December 6, 2026, we tested the attested `v0.1.0-alpha.12` draft at `f3eca4e`. 96/100 m5n DAX attempts succeeded in under 100 s. Both hosts completed 100/100 Burst creates with a p50 under 1 s. Alpha.11 is the public pre-NUMA baseline. Alpha.12 also includes the file-descriptor budget, guest operation queue, and launch asset cache changes. [Build provenance](raw/alpha12-numa/release-provenance.json) · [Release workflow](https://github.com/Lasdw6/Paperplanes/actions/runs/47678632317) · [Alpha.11 m5n](computesdk-m5n.md) · [Alpha.11 r7iz round 9](../../validation/compute-sdk-metal-2026-12-03-r9.md)

## DAX

| Host and build | Success | p50 | p90 | p99 | Max | Under 100 s |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| m5n.metal, alpha.12 draft | 96/100 | 77.726 s | 79.039 s | 81.512 s | 81.512 s | 96/100 |
| r7iz.metal-16xl, alpha.12 draft | 1/1 | 54.293 s | — | — | 54.293 s | 1/1 |

The alpha.11 m5n baseline was one 90.271 s result. The two manual single-socket controls on alpha.11 took 80.791 s and 79.941 s, with a mean of 80.366 s. The alpha.12 m5n median changed by **-12.546 s (-13.9%)** from the stock baseline, and **92/100** attempts finished successfully below 80 s. Median typecheck on alpha.12 took 42.490 s, compared with 50.629 s on the stock baseline. The manual control used one hardware thread per core. The runtime uses both hardware threads from each eligible core on the selected node. [All m5n attempts](raw/alpha12-numa/m5n-dax.json) · [Manual control records](raw/numa-controls.json)

The r7iz alpha.11 round 9 DAX run took 58.392 s. The alpha.12 result changed by **-4.099 s (-7.0%)**. Each r7iz build has one measured DAX attempt. [Alpha.12 r7iz result](raw/alpha12-numa/r7iz-dax.json) · [Alpha.11 r7iz result](../../validation/compute-sdk-metal-2026-12-03-r9/raw/dax.json)

### m5n typecheck failures

| Attempt | Time to failure | Completed phases | Recorded symptom |
| ---: | ---: | ---: | --- |
| 7 | 108.159 s | 6/7 | `tsgo --noEmit` received `SIGKILL` |
| 45 | 199.564 s | 6/7 | `tsgo --noEmit` received `SIGKILL` |
| 72 | 71.928 s | 6/7 | `tsgo --noEmit` received `SIGKILL` |
| 100 | 136.019 s | 6/7 | `tsgo --noEmit` received `SIGKILL` |

In every failure, the guest shell returned exit 1 after the native TypeScript child in `opencode:typecheck` received `SIGKILL`. Each failure occurred before the 300 s runtime exec deadline and the 600 s harness deadline. The structured guest response and phase diagnostics also weigh against Firecracker itself being killed. Guest memory pressure is a plausible explanation. The source of each signal remains unresolved. The m5n logging override set `pp_exec_stats=off`, which suppressed #86's warning along with detailed counters. The alpha.12 adapter passed through stdout, stderr, and exit code, and dropped the API's `guest_oom_kills` field. Per-attempt guest dmesg and host cgroup memory events were unavailable after teardown. [Retained failure evidence](raw/alpha12-numa/m5n-dax-failure-evidence.json) · [Guest OOM logging](https://github.com/Lasdw6/Paperplanes/pull/86) · [Alpha.12 adapter](https://github.com/Lasdw6/Paperplanes/blob/f3eca4e9b96bc891e76f8ec2780eec2e48d3e1f9/bench/computesdk/paperplanes.ts)

Alpha.11's official m5n workload passed 1/1. The extra counter run and four placement trials also passed, for six observed successes across the earlier measurements. Both releases ran the pinned upstream `bun typecheck`, which invokes `bun turbo typecheck`, at 8 vCPU and 16 GiB RAM. Both guests reported 16,401,376 KiB of total memory. The two-task cap from #90 applies to the separate density harness. The 96/100 result establishes an intermittent failure at this sizing. The six earlier successes leave whether it is new to alpha.12 unresolved. [Alpha.11 counter run](raw/dax-counter-control.json) · [Density-only cap](https://github.com/Lasdw6/Paperplanes/pull/90) · [Pinned DAX command](https://github.com/computesdk/benchmarks/blob/5cf32d05b39e97a15072cf1b546dba7117d84a85/benchmarks/scripts/dax-benchmark.sh)

NUMA placement restricts host CPU and memory locality and leaves the guest's configured RAM unchanged. The sampled node started with about 187 GiB available, and the VM cgroup recorded the intended CPU and memory masks. There are no node pressure samples for the four specific failures, so this run cannot isolate a locality contribution. The 100-attempt m5n series finished before #119 merged. #119 closes this gap: the harness now refuses to start when the live node disables `pp_exec_stats` warnings, records `guest_oom_kills` for every attempt, counts any guest OOM kill as a failure, and saves guest dmesg and host cgroup memory events before it deletes a failed sandbox. The next m5n series will run with that capture. If those confirm guest OOM, validate a separately labeled 24 GiB profile with 100/100 successes while preserving the upstream command. If host node pressure or a host cgroup limit is implicated, reproduce it with equivalent placement controls before changing admission. The current evidence supports speed for completed runs and a 96% success rate at 16 GiB. [NUMA samples](raw/alpha12-numa/m5n-dax-cpuset-samples.json) · [Node capacity at setup](raw/alpha12-numa/m5n-environment.json)

## Burst at 100 concurrent attempts

| Host and build | Success | p50 | p95 | p99 |
| --- | ---: | ---: | ---: | ---: |
| m5n.metal, alpha.11 | 100/100 | 0.490 s | 0.615 s | 0.627 s |
| m5n.metal, alpha.12 draft | 100/100 | 0.448 s | 0.581 s | 0.583 s |
| r7iz.metal-16xl, alpha.11 round 9 | 100/100 | 0.356 s | 0.482 s | 0.492 s |
| r7iz.metal-16xl, alpha.12 draft | 100/100 | 0.301 s | 0.425 s | 0.437 s |

The r7iz p50 changed by -0.055 s (-15.4%), p95 by -0.057 s (-11.8%), and p99 by -0.055 s (-11.2%). Round 9 Burst used a Spot runner. The alpha.12 r7iz run shared the on-demand runner with DAX. The alpha.12 Burst startup required explicit CPU oversubscription of 3× on m5n and 4× on r7iz to admit 200 configured vCPUs under the new runtime's budget. Memory stayed at 1×. [m5n Burst](raw/alpha12-numa/m5n-burst.json) · [m5n preflight pool](raw/alpha12-numa/m5n-burst-pool.json) · [r7iz Burst](raw/alpha12-numa/r7iz-burst.json) · [r7iz preflight pool](raw/alpha12-numa/r7iz-burst-pool.json)

## Method and placement

- The m5n run used on-demand metal and a Spot c7i.large runner in us-east-2a. The r7iz run used on-demand metal and c7i.large in us-east-2b after AWS declined the initial Spot request for insufficient capacity. Round 9 used Spot metal in the same zone. Each pair used private HTTPS with HTTP/2, Ubuntu 24.04, and an encrypted 640 GiB gp3 sandbox volume provisioned for 6,000 IOPS and 500 MiB/s. The disk engine was Sync. We installed the staged files through the documented draft release path after verifying the checksum manifest and build attestations against the source commit. [m5n environment](raw/alpha12-numa/m5n-environment.json) · [r7iz environment](raw/alpha12-numa/r7iz-environment.json) · [Install guide](../../install.md)
- ComputeSDK ran 100 fresh m5n sandboxes sequentially and one fresh r7iz sandbox. Each DAX guest had 8 vCPU, 16 GiB RAM, and a 20 GiB disk. Success requires all seven phases and no harness error. DAX p50 is the median of all successful totals, and p90 and p99 use nearest rank with no trimming. The maximum includes the slowest successful attempt, and the success and threshold denominators include all requested attempts. Burst uses the harness's published median and trimmed p95 and p99, with 100 pre-existing paused clones per host and the 2 vCPU / 2 GiB / 4 GiB profile. [Harness reproduction](../../../bench/computesdk/README.md) · [Pinned ComputeSDK statistics](https://github.com/computesdk/benchmarks/blob/5cf32d05b39e97a15072cf1b546dba7117d84a85/benchmarks/src/util/stats.ts)
- The m5n exposed two 48-logical-CPU NUMA nodes. The runtime selected a node automatically and verified the effective CPU and memory masks before guest boot. The r7iz exposed a single NUMA node and used the single-node admission path. The r7iz harness used the evidence adapter from #119 at the commit recorded in the environment. The live preflight verified guest OOM warnings with detailed counters off. Both r7iz runs recorded a null guest OOM count, meaning the runtime supplied no count. The runtime and runner HTTP client stayed pinned to alpha.12. The release comparison measures the combined effect of alpha.12 changes and run-to-run variation. [m5n active cgroup samples](raw/alpha12-numa/m5n-dax-cpuset-samples.json) · [r7iz environment](raw/alpha12-numa/r7iz-environment.json) · [Harness evidence PR](https://github.com/Lasdw6/Paperplanes/pull/119)

## Estimated cost and teardown

| Allocation | Estimated DAX window | Per DAX attempt in that window | Estimated full round |
| --- | ---: | ---: | ---: |
| m5n.metal 100-attempt series | $13.40 | $0.134 | $14.25 |
| r7iz.metal-16xl regression | $0.101 | $0.101 | $0.76 |
| **Total** | | | **$15.00** |

At the same measured m5n hourly rate, the alpha.11 90.271 s workload equates to **$0.147** in infrastructure time. The alpha.12 median equates to **$0.127**. The m5n full round is **$0.142** per scheduled DAX attempt when including setup, Burst, and teardown overhead. We used December 6 Ohio on-demand rates and time-weighted Spot history for each actual zone. Compute is metered through the termination request. Storage and public IPv4 are conservatively metered from launch until the verified empty inventory, with 730-hour month proration for gp3. Estimates exclude taxes and any internet data-transfer charges. [Price inputs](raw/alpha12-numa/pricing-rates.json) · [Cost calculation](raw/alpha12-numa/round-costs.json) · [AWS EBS pricing](https://aws.amazon.com/ebs/pricing/) · [AWS public IPv4 pricing](https://aws.amazon.com/vpc/pricing/)

The m5n DAX window cost **$0.140 per successful attempt**, including the recorded failures in the cost numerator. The total rounds the sum of the unrounded allocation estimates.

Scoped EC2 describes verified zero live instances, volumes, interfaces, Spot requests, keys, or tagged network resources. The rejected r7iz Spot allocation did not launch instances, and its temporary network was deleted before the on-demand retry. The account-wide metal slot was empty at the final check. [m5n teardown](raw/alpha12-numa/m5n-teardown.json) · [r7iz Spot cleanup](raw/alpha12-numa/r7iz-spot-unavailable-teardown.json) · [r7iz teardown](raw/alpha12-numa/r7iz-teardown.json) · [Self-hosting timings](self-hosting.md#alpha12-draft-rerun)
