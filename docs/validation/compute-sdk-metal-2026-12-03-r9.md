# ComputeSDK metal validation, round 9

Burst used an idle r7iz.metal-16xl (spot) and separate c7i.large (spot) in us-east-2b. AWS
reclaimed the Spot runner before DAX returned a result. The DAX and stress runs used a
replacement r7iz.metal-16xl (spot) and a separate c7i.large (on-demand) in us-east-2b. Round 9
used non-burstable runners. Round 7 used a t3.medium. The public installer supplied alpha.11.
The signed manifest covers all five release assets and the installed binary digests matched the
release. The build contains #52, #55, #62, #63, #64 and #66. The ComputeSDK checkout, guest
sizes, Sync engine, and production disk and network settings match the prior method. Exec
counter sampling stayed off. An idle node is the best case for burst credits.

[Method](../../bench/computesdk/README.md) · [Host and pins](compute-sdk-metal-2026-12-03-r9/raw/environment.json) · [Release provenance](compute-sdk-metal-2026-12-03-r9/raw/release-verification.json) · [Main CI](https://github.com/Lasdw6/Paperplanes/actions/runs/47292608743) · [Release workflow](https://github.com/Lasdw6/Paperplanes/actions/runs/47412665557)

| Run | Burst success | Burst p50 | Burst p95 | Burst p99 | DAX install | DAX typecheck | DAX total |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Round 7 | 100/100 | 0.576 s | 0.611 s | 0.613 s | 15.837 s | 26.801 s | 55.740 s |
| Round 9 | 100/100 | 0.356 s | 0.482 s | 0.492 s | 19.467 s | 27.584 s | 58.392 s |

The Burst pool contained 100 paused clones. Node logs matched 100 warm adoptions and 0 pool
misses to 100 traced creates. The proxy negotiated HTTP/2 for 100 traced successful creates
across 1 TLS connections. It observed 99 creates after the first request on those connections.

[Burst host setup](compute-sdk-metal-2026-12-03-r9/raw/burst-environment.json) · [Spot interruption record](compute-sdk-metal-2026-12-03-r9/raw/spot-interruption.json)

Burst p50 was 56 ms above the 300 ms target and 219 ms faster than round 7.

Runner create pre-send was 73.0 ms at p50 and 85.3 ms at p95.

The official 8 vCPU / 16 GiB / 20 GiB DAX Sync run completed all seven phases, including
typecheck.

DAX total increased 2.652 s (4.8%) from round 7. Install increased 3.630 s and typecheck
increased 0.783 s. Each round used one official DAX run.

[Burst result and timings](compute-sdk-metal-2026-12-03-r9/raw/burst.json) · [Pool at start](compute-sdk-metal-2026-12-03-r9/raw/burst-pool.json) · [DAX result and failure evidence](compute-sdk-metal-2026-12-03-r9/raw/dax.json)

## Warm clone stress

The same runner attempted 1024 creates in 16 waves at concurrency 64. Node spans confirmed 1024
warm adoptions. There were 0 create failures, 0 guest exec failures, and 0 cleanup failures.
Each wave waited for enough paused clones before issuing requests.

[Stress results and warm pool counts](compute-sdk-metal-2026-12-03-r9/raw/stress.json)

## Published ComputeSDK reference

The comparison rows use ComputeSDK’s November 27, 2026 published results. Providers used
different images, hardware, networks, and runner paths. Daytona may run DAX at 4 CPU / 8 GiB due
to plan limits. Modal’s 8 vCPU are 4 physical cores.

| Runtime | Burst p50 | Burst p95 | Burst p99 | Burst success | DAX total |
| --- | ---: | ---: | ---: | ---: | ---: |
| Paperplanes round 9 | 0.356 s | 0.482 s | 0.492 s | 100/100 | 58.392 s |
| Blaxel | 0.36 s | 0.40 s | 0.41 s | 100% | 60.21 s |
| Daytona | 0.56 s | 0.74 s | 0.77 s | 100% | 81.25 s |
| Modal | 0.64 s | 0.81 s | 0.86 s | 100% | 47.40 s |
| E2B | 1.11 s | 1.40 s | 1.53 s | 100% | 91.72 s |

[Published Burst](https://www.computesdk.com/benchmarks/sandboxes/burst-tti) · [Published DAX](https://www.computesdk.com/benchmarks/sandboxes/dax) · [Round 7](compute-sdk-metal-2026-12-03-r7.md)

## Teardown and spend

The final inventory at 2026-12-04T20:37:56Z found zero active instances, EBS volumes, ENIs, and
benchmark network or launch resources in us-east-1, us-east-2, and us-west-2. The run used 0.09
metal hours and 0.09 runner hours. The estimated spend was $0.55 for compute and gp3 before
other billing components. The total includes 0.18 metal hours across provisioning attempts.

[Before inventory](compute-sdk-metal-2026-12-03-r9/raw/aws-before.json) · [Final inventory](compute-sdk-metal-2026-12-03-r9/raw/aws-after.json) · [Estimated spend inputs](compute-sdk-metal-2026-12-03-r9/raw/estimated-spend.json)

EC2 rejected the initial runner request because its idempotency token exceeded 64 characters.
That allocation was released before measurement and is included in the estimate.

[Teardown after Spot Burst](compute-sdk-metal-2026-12-03-r9/raw/aws-after-burst-spot.json) · [Teardown after first Spot allocation](compute-sdk-metal-2026-12-03-r9/raw/aws-after-first-spot.json)
