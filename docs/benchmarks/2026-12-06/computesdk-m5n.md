# ComputeSDK on m5n.metal, December 6, 2026

The public alpha.11 release completed **100/100 Burst attempts** and all seven phases of the standalone DAX workload. DAX took **90.271 s**, 10.271 s above the 80 s target. The 100-attempt DAX series was held back after the standalone run missed its time target. [Self-hosting time](self-hosting.md) · [Paperplanes and ComputeSDK comparison](../2026-12-05/computesdk.md)

| Run | Result | Burst p50 | Burst p95 | Burst p99 | DAX total |
| --- | --- | ---: | ---: | ---: | ---: |
| m5n.metal, released alpha.11 | 100/100 Burst, one 7/7 DAX | 0.490 s | 0.615 s | 0.627 s | 90.271 s |
| r7iz.metal-16xl, round 9 alpha.11 | 100/100 Burst, one 7/7 DAX | 0.356 s | 0.482 s | 0.492 s | 58.392 s |

The same on-demand m5n host ran both workloads in `us-east-2a`, with a separate non-burstable Spot c7i.large runner and private HTTP/2 over TLS. Round 9 used the same runner type, with on-demand pricing for DAX. Both used the same public alpha.11 release, ComputeSDK harness revision, Sync disk engine and 640 GiB encrypted gp3 volume provisioned for 6,000 IOPS and 500 MiB/s. Exec counter sampling stayed off for the tabled runs. [Round 9](../../validation/compute-sdk-metal-2026-12-03-r9.md) · [Harness reproduction](../../../bench/computesdk/README.md) · [m5n environment](raw/environment.json) · [Release provenance](raw/release-verification.json)

Burst used 100 concurrent creates with a 2 vCPU / 2 GiB / 4 GiB warm profile. The host began with 100 paused clones. All 100 creates adopted a paused clone and all first commands succeeded. One HTTP/2 TLS connection carried the 100 creates. DAX used a fresh 8 vCPU / 16 GiB / 20 GiB cold guest for the pinned OpenCode clone, install and typecheck workload. The harness reported seven completed phases. [Burst results](raw/burst.json) · [Warm pool at start](raw/burst-pool.json) · [Official DAX run](raw/dax-single.json)

## Where DAX spent its time

| Run | Clone | Install | Typecheck | Total |
| --- | ---: | ---: | ---: | ---: |
| m5n, stock measurement | 2.855 s | 23.190 s | 50.629 s | 90.271 s |
| m5n, counters enabled | 2.844 s | 22.191 s | 49.497 s | 89.944 s |
| r7iz, round 9 | 2.010 s | 19.467 s | 27.584 s | 58.392 s |

Typecheck accounted for 23.045 s of the 31.879 s gap between the two stock results. The m5n diagnostic repeated the same job and finished within 0.327 s of the original total. It recorded about 456.5 vCPU-seconds, 1.15 ms of host CPU throttling, 1.95 s of cgroup I/O stall, and zero host memory limit events or direct-reclaim scans across the sandbox command. The guest recorded 38,727 directly scanned pages. These are whole-command counters. They leave the effects of processor generation and cross-socket placement on the typecheck phase unresolved. The m5n had two NUMA nodes and Intel Xeon Platinum 8259CL CPUs. [Counter-enabled DAX](raw/dax-counter-control.json) · [Counter values](raw/dax-counters.json) · [AWS instance specifications](https://docs.aws.amazon.com/ec2/latest/instancetypes/gp.html)
