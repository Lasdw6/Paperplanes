# AWS oversubscription benchmark

The December 6 m7i run includes measured minimum-size standing density and an
idle and small trial matrix at 1×, 2×, 4× and 8× CPU and memory.
[Measured capacity, launch latency and compute costs](../2026-12-06-m7i-oversubscription/README.md)

## Historical comparison

The December 3–4, 2026 m7i.metal-24xl trial used 2 vCPU, 2 GiB sandboxes
and a 128-sandbox server and profile cap. It sustained 50 idle or 60 small
sandboxes before the first confirmed regression at 51 and 61 respectively.
The table prices AWS compute at the measured occupancy. Paperplanes fees
are excluded, along with storage, networking, credits and plan charges.
[Measured boundaries and AWS price snapshot](density-cost.md)

| Service and basis | Dollars per 2 vCPU, 2 GiB sandbox-hour |
| --- | ---: |
| Paperplanes BYOC on m7i, 50 idle, US East (Ohio) On-Demand | $0.09677 |
| Paperplanes BYOC on m7i, 60 small, US East (Ohio) On-Demand | $0.08064 |
| Paperplanes BYOC on m7i, 50 idle, US East (Ohio) historical Spot median | $0.02533 |
| Paperplanes BYOC on m7i, 60 small, US East (Ohio) historical Spot median | $0.02111 |
| E2B public CPU and memory rates | $0.13320 |
| Daytona public CPU and memory rates | $0.13320 |
| Modal active-resource rate for one physical core and 2 GiB | $0.18990 |

Provider prices checked December 5, 2026. E2B and Daytona use $0.0504 per
vCPU-hour and $0.0162 per GiB-hour. Modal uses $0.1419 per physical core-hour
and $0.024 per GiB-hour, and meters the greater of reserved and actual
resources. Idle Modal usage can therefore cost less than the example.
[E2B pricing](https://e2b.dev/pricing) · [Daytona pricing](https://www.daytona.io/pricing)
· [Modal Sandbox pricing](https://modal.com/products/sandboxes)

Tensorlake reports a workload-dependent ceiling of up to 1,000 sandboxes
on i7i.metal-24xl and quotes $10.87/hour for 96 vCPU and 768 GiB including
its fee. Its claim omits the benchmark guest size and workload mix. The
historical Paperplanes measurements above used 2 vCPU and 2 GiB per guest.
[Tensorlake BYOC announcement](https://www.tensorlake.ai/blog/introducing-tensorlake-byoc)

At 48 sandboxes, each sized at 2 vCPU and 2 GiB, total requested allocation
is 96 vCPU and 96 GiB. All historical m7i trials passed at that count.

| Service | Compute and memory for 48 concurrent sandboxes per hour |
| --- | ---: |
| Paperplanes BYOC, one m7i On-Demand host | $4.84 |
| E2B public usage rate | $6.39 |
| Daytona public usage rate | $6.39 |
| Modal at full stated CPU and memory use | $9.12 |

## Minimum-size admission ceilings

These are theoretical upper bounds for the proposed admission policy on a
96-logical-CPU host, assuming sufficiently high server and profile caps,
available descriptors, disk and swap, and healthy memory. Each guest uses a
whole vCPU. The instance sizes use nominal AWS memory and a 2 GiB host reserve.
Runtime-reported usable RAM is lower. Warm inventory and other workloads
consume their own share of capacity.
[AWS instance types](https://docs.aws.amazon.com/ec2/latest/instancetypes/ec2-instance-type-specifications.html)

| Guest RAM | Runtime commitment per VM | m7i RAM-only bound | i7i RAM-only bound | m7i with swap, 8× CPU | i7i with swap, 8× CPU |
| --- | ---: | ---: | ---: | ---: | ---: |
| 128 MiB | 776 MiB | 504 | 1,010 | 603 | 768 |
| 256 MiB | 912 MiB | 428 | 860 | 596 | 768 |
| 512 MiB | 1,184 MiB | 330 | 662 | 582 | 768 |

The CPU bounds at 1×, 2×, 4× and 8× are 96, 192, 384 and 768 one-vCPU VMs.
Only the guest RAM portion can count against disk swap. The m7i 8× bound
therefore follows its 648–672 MiB per-VM physical reservation. The i7i 8×
bound follows the CPU limit when swap covers the required guest pages.
The 512 MiB drive-cache allowance covers buffered writes and writeback near
full guest memory. Reducing it changes cgroup behavior under write load.
The 4 GiB logical writable disk per minimum-size guest adds a separate
storage ceiling. The 256-stack network pool is a prewarm limit. The node
allocates network slots on demand up to its 4,096-slot hard limit.

## Archived launch evidence

At m7i's first idle failure, one 51-VM trial regressed on exec alone and the
other regressed on create and exec. Both 61-VM small attempts regressed on
create. Host memory full PSI was zero at the recorded failures. Proxy
upstream headers tracked overall create delay. The archived density reports
contain per-VM client timings and phase-level host counters. They lack
per-request runtime stage timings for attributing the remaining delay.
[Idle and small raw reports](../../validation/density-2026-12-03.md#measured-knees)

An earlier 100-create comparison on c5n.metal recorded 355 ms median
namespace queueing and 203 ms namespace setup under warm host-cache
conditions. That build and workload differ from the density trial.
[Create phase measurements](../2026-12-02-r2-runtime/11-runtime-security.md#follow-up-phase-p50-in-milliseconds)
