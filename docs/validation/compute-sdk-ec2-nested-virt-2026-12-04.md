# ComputeSDK nested-virt EC2 validation

**Verdict. Viable on c8i.4xlarge with warm pools sized for host RAM.**

The workload runs used a Spot c8i.4xlarge with nested virtualization enabled in us-east-2c.
The public installer supplied Paperplanes v0.1.0-alpha.11. The release manifest was
cryptographically verified in round 9, and the runtime digest was checked on this host.

A separate non-burstable c7i.large (spot) used private HTTPS with HTTP/2. The encrypted sandbox
volume was 100 GiB gp3 at 250 MiB/s and 6,000 IOPS. The runtime kept Sync and the default host
memory reserve, disk caps, and guest settings. Exec counter sampling was off. The replacement
used two stock pre-restored slots and eight Burst pre-restored slots. The profile and server
admission caps were 16 and 64, respectively.

[Host, runtime and benchmark pins](compute-sdk-ec2-nested-virt-2026-12-04/raw/environment.json) · [Alpha.11 provenance](compute-sdk-ec2-nested-virt-2026-12-04/raw/release-verification.json) · [ComputeSDK reproduction commands](../../bench/computesdk/README.md) · [Operator warm-pool settings](../install.md#profiles-images-and-snapshots)

The `m8i.2xlarge` was selected as the smallest m8i shape with eight vCPUs and enough RAM for the
unchanged DAX guest. Paperplanes reserves 21,632 MiB for that 16 GiB guest plus 2,048 MiB of
host headroom. EC2 advertises nested virtualization for smaller shapes too. The Ohio Spot quota
is 96 vCPUs.

[AWS nested virtualization](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/amazon-ec2-nested-virtualization.html) · [Paperplanes admission reserves](../../docs/install.md) · [Spot launch evidence](compute-sdk-ec2-nested-virt-2026-12-04/raw/spot-launch.json)

The first EC2 Fleet request returned capacity errors and allocated no instance. The direct
RunInstances path used the same nested CPU flag after scoped cleanup.

The first running host passed smoke checks. Its 31,552 MiB of Linux-visible RAM accommodated all
16 stock warm slots. Their 27,648 MiB in admission reservations plus the 2,048 MiB host reserve
left 1,856 MiB, short of the 2,816 MiB required for one Burst slot. The node reported zero of
eight requested Burst slots ready. The Burst gate timed out before workload measurement. A
same-size Spot replacement had no capacity in any Ohio zone. The c8i.4xlarge fallback has 16
vCPUs and 32 GiB. It is the smallest c8i shape with enough RAM for DAX.

[Initial pool counts and operator settings](compute-sdk-ec2-nested-virt-2026-12-04/raw/pool-sizing.json) · [Initial smoke checks](compute-sdk-ec2-nested-virt-2026-12-04/raw/uncalibrated-smoke.json) · [Initial host and release](compute-sdk-ec2-nested-virt-2026-12-04/raw/uncalibrated-environment.json) · [Initial teardown](compute-sdk-ec2-nested-virt-2026-12-04/raw/uncalibrated-aws-after.json)

## Boot and runtime checks

`/dev/kvm` returned KVM API version 12. The released runtime passed its API health, stock
sandbox creation, Linux guest exec, binary file round trip, pause, resume, and admin cleanup
checks. These checks reuse procedures from the repository’s host validator.

[Smoke check output](compute-sdk-ec2-nested-virt-2026-12-04/raw/smoke.json)

## Measured workloads

Burst used a cohort of 8 at matching concurrency, bounded by the observed paused pool. The
ComputeSDK runner and the OpenCode workload were pinned as in round 9. DAX used one official
cold 8-vCPU / 16-GiB / 20-GiB Sync attempt. Round 9 used 100-way Burst on r7iz, so cohort size
differs. An idle node gives burst credits the most favorable conditions.

| Host | Burst success | Burst p50 | Burst p95 | DAX install | DAX typecheck | DAX total |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| c8i.4xlarge | 8/8 | 0.339 s | 0.353 s | 21.817 s | 36.743 s | 73.429 s |
| r7iz metal, round 9 | 100/100 | 0.356 s | 0.482 s | 19.467 s | 27.584 s | 58.392 s |

The nested host adopted 8/8 traced creates from the warm pool. The proxy saw 1 TLS connection
for the successful creates. HTTP/2 was negotiated for all eight, with 7 creates reusing that
connection.

Nested DAX finished all seven phases and took 15.037 s (25.8%) longer than r7iz metal. Typecheck
changed by +9.159 s and install by +2.350 s. The host CPU, storage configuration and
virtualization differ across these single official runs.

[Burst timings](compute-sdk-ec2-nested-virt-2026-12-04/raw/burst.json) · [DAX result](compute-sdk-ec2-nested-virt-2026-12-04/raw/dax.json) · [Paused pool](compute-sdk-ec2-nested-virt-2026-12-04/raw/burst-pool.json)

## Small-tier density

The short sweep used the 2-vCPU / 2-GiB / 4-GiB small workload and the calibrated density
criteria from harness commit `1536e214bcde34e26f9110a06fcfb80bfc82208e`. It used the standard 20
creates, five full baseline holds, 90-second minimum trial holds with at least four cycles, and
counts concentrated near expected saturation. A boundary required two passing and two degraded
outcomes. The candidate counts were 2, 4, 6, 8, 10 and 12, with adjacent counts checked as
needed. This limited sweep measures an initial capacity boundary.

[Pinned density methodology](https://github.com/Lasdw6/Paperplanes/blob/1536e214bcde34e26f9110a06fcfb80bfc82208e/bench/density/README.md)

The single-VM workload cycle was 21.785 s at p50. The small-tier criterion allows up to 15%
workload-cycle regression. Create latency degrades when its p50 increase exceeds the larger of
10% or 25 ms and its p95 increase exceeds the larger of 20% or 20 ms. Host pressure counters
identify possible limiters.

| Trial | VMs | Create p50 (ms) | Create p95 (ms) | Cycle p50 | Result |
| --- | ---: | ---: | ---: | ---: | --- |
| Baseline | 1 | 119.4 | 126.9 | 21.785 s | Pass |
| density-4-attempt-1 | 4 | 160.3 | 172.9 | 21.786 s | create p50/p95 regression |
| density-4-attempt-2 | 4 | 149.6 | 159.3 | 21.780 s | create p50/p95 regression |
| density-3-attempt-1 | 3 | 145.2 | 149.1 | 21.783 s | Pass |
| density-3-attempt-2 | 3 | 147.8 | 151.6 | 21.777 s | Pass |

The nested host passed at 3 VMs and degraded at 4. Both four-VM trials crossed the create p50
and p95 thresholds while workload cycle time stayed near baseline.

- The first four-VM hold measured 33.4% host CPU, 18.2 MiB/s device traffic and 0.19% I/O full
  PSI at p95.
- The second four-VM hold measured 34.0% host CPU, 19.8 MiB/s device traffic and 0.64% I/O full
  PSI at p95.

The host telemetry did not establish a binding resource.

[Density trial and boundary summaries](compute-sdk-ec2-nested-virt-2026-12-04/raw/density.json.gz)

## Price and deployment

Rates include host compute and the sandbox gp3 volume, divided by the passing VM count at full
occupancy. The comparison normalizes the three rows to the same cost components. Spot uses the
time-weighted 30-day Ohio median. Benchmark runner charges are included in run spend.

The tested host's On-Demand list price is $0.74968/hour and its 30-day median Spot rate is
$0.21840/hour. The sandbox gp3 volume adds $0.03836/hour.

| Host | Small knee | On-demand USD/VM-hour | Spot USD/VM-hour |
| --- | ---: | ---: | ---: |
| c8i.4xlarge | 3 | 0.26268 | 0.08559 |
| r7iz.metal-16xl | 16 | 0.37895 | 0.10913 |
| m7i.metal-24xl | 60 | 0.08249 | 0.02297 |

The r7iz small result reached its stock profile cap. The m7i sweep used a 128-sandbox operator
cap. The metal sweeps used longer holds and burstable runners. The m7i comparison uses its
density measurements.

The c8i has a lower hourly host cost. The m7i metal host delivered the lowest per-VM price at
the measured occupancies on both purchase models above.

The public runtime passed with the existing profile settings. The plan’s EC2 nested-virt
option needs a supported instance type and `CpuOptions.NestedVirtualization=enabled` at launch.
The deployment should size host memory for guest reservations, budget warm pools across all
profiles on the host, and surface Spot allocation failures. The deployment can set pool sizes
through the existing profile settings. Automatic cross-profile pool budgeting would cover
different host sizes without per-shape settings.

The hosted Terraform path currently validates metal instance types and pins AWS provider 6.25.0.
For the EC2 nested-virt plan option, permit supported virtualized shapes, update the AWS
provider to a version with the nested CPU setting (6.33.0 or later), and set it explicitly for
those launches. Validate hosted enrollment and endpoint checks with the compatible hosted
runtime release. The alpha.11 measurements here exercise the standalone runtime API.

[Hosted setup](../aws-hosted.md) · [Terraform instance validation](../../deploy/terraform/aws/variables.tf) · [AWS provider support](https://github.com/hashicorp/terraform-provider-aws/releases/tag/v6.33.0)

[AWS rate inputs](compute-sdk-ec2-nested-virt-2026-12-04/raw/price-snapshot.json) · [Metal density report](density-2026-12-03.md) · [Round 9 metal report](compute-sdk-metal-2026-12-03-r9.md)

## Budget and teardown

This validation used 1.13 instance-hours, zero bare-metal hours, and an estimated $0.20 for
compute, gp3 and public IPv4. That is within the $15 and four-instance-hour caps. All launched
instances had terminate-on-shutdown. The initial m8i pair had 105-minute timers. The c8i pair
had 95-minute timers.

[AWS public IPv4 rates](https://aws.amazon.com/vpc/pricing/)

The final `baselayer` inventory at 2026-12-04T21:37:36Z found zero active instances, EBS
volumes, ENIs and benchmark networking or launch resources in us-east-1, us-east-2, and
us-west-2. A separate audit found zero live resources with the benchmark tag in all enabled EC2
regions.

[Final AWS inventory](compute-sdk-ec2-nested-virt-2026-12-04/raw/aws-after.json) · [All enabled regions audit](compute-sdk-ec2-nested-virt-2026-12-04/raw/all-regions-tag-audit.json) · [Instance time and estimated spend](compute-sdk-ec2-nested-virt-2026-12-04/raw/estimated-spend.json)
