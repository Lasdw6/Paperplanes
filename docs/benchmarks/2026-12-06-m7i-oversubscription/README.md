# Minimum-size and oversubscription benchmarks on m7i.metal-24xl

The December 6, 2026 UTC run uses an On-Demand m7i.metal-24xl in us-east-2c
and a separate same-zone Spot t3.medium runner through private HTTPS. The
96-vCPU Standard Spot quota had 16 vCPUs in use by another run. The
96-vCPU i7i.metal-24xl could not fit in the remaining quota.

The node reports 96 logical CPUs and 386,535 MiB of physical memory.
The test host uses encrypted 4 TiB gp3 sandbox storage at 6,000 IOPS and
500 MiB/s, a separate encrypted 768 GiB gp3 swap device, and a 2 GiB host
memory reserve. The server and each benchmark profile admit up to 1,024
sandboxes, subject to the resource budgets. The trials use a 256-stack
configured network prewarm limit and 32 parked warm clones for the
selected profile. Each policy uses a fresh benchmark SQLite database on
the dedicated host, after checking that the previous one has no live guests.

The runtime was installed from the public alpha.11 release, then updated with
locally built artifacts following the release workflow. The candidate source
commit `0458890d987928d4b663e1aeb8382cb7043a294a` combines the merged host policy,
the [earlier launch-path head](https://github.com/Lasdw6/Paperplanes/commit/058fd539c6f7c55982a28228be0df98c0976c0ec),
and the [swap recheck](https://github.com/Lasdw6/Paperplanes/pull/99).
The measured binary SHA-256 is
`f6b3e151966e0832681770f73912d4b529f9cb5a89d4e431493f4b1c991b90e7`.
The harness uses the source merged in [PR #96](https://github.com/Lasdw6/Paperplanes/pull/96).

## Minimum guest viability

Each profile uses the stock warm agent image, 1 vCPU and a 4 GiB disk.
At each memory size, 20 single-guest creates passed. The first five included
a 20-second hold with at least four health execs, a binary file write/read
round trip and guest OOM checks. Two subsequent two-guest holds passed at
each size with the same checks. Both operator ratios were set to 8× for
these trials. The two-guest counts measure viability.

| Guest RAM | Singles passed | Two-guest holds passed | Single-guest create p50 / p95 | Single-guest exec p50 / p95 |
| --- | ---: | ---: | ---: | ---: |
| [128 MiB](raw/viability-128/report.json) | 20/20 | 2/2 | 169.23 / 173.90 ms | 6.53 / 8.00 ms |
| [256 MiB](raw/viability-256/report.json) | 20/20 | 2/2 | 53.36 / 57.22 ms | 6.50 / 8.11 ms |
| [512 MiB](raw/viability-512/report.json) | 20/20 | 2/2 | 53.41 / 58.01 ms | 6.56 / 7.63 ms |

128 MiB is the smallest tested guest size that passed. At that allocation,
the median stock `node -v` warmup took 127.8 ms. The medians for the other
sizes were 12.4 ms each. Each median uses the 20 node-side
`pp_create.clone_warmup` events, one per single-guest create.
[128 MiB samples](raw/viability-128/node-warmup.json)
· [256 MiB samples](raw/viability-256/node-warmup.json)
· [512 MiB samples](raw/viability-512/node-warmup.json)

At the report root, `operator_capacity.committed_memory_mib` records 24,832 MiB
across 32 parked clones in the first 128 MiB host sample. Admission charges
776 MiB per clone, comprising 128 MiB of guest RAM, 128 MiB plus 8 MiB for
monitor overhead, and 512 MiB for the drive cache allowance. In the second
two-guest hold, measured `memory_footprint.cgroup_increment_mib` was 64.16 MiB
for the cohort, with median VM RSS of 85.51 MiB.
[128 MiB report](raw/viability-128/report.json)

Sandbox UUIDs in the published reports are replaced by truncated SHA-256
labels with a `vm-` prefix. The reports use the host model and availability
zone as the host label.

The standing and 2 vCPU / 2 GiB sweeps are in progress.

## Admission ceilings on the measured host

The node has 384,487 MiB after its 2,048 MiB reserve. At 8×, the reported
total commitment limit is 1,092,274 MiB, including disk swap minus its
reserve. Each guest can back only its own RAM with swap. The monitor and
drive-cache allowances still consume the physical budget.
[First host sample](raw/viability-128/report.json)

| Guest RAM | Total commitment per VM | Non-swappable commitment per VM | One-guest-per-vCPU bounds at 1× / 2× / 4× | 8× upper bound on m7i |
| --- | ---: | ---: | ---: | ---: |
| 128 MiB | 776 MiB | 648 MiB | 96 / 192 / 384 | 593 |
| 256 MiB | 912 MiB | 656 MiB | 96 / 192 / 384 | 586 |
| 512 MiB | 1,184 MiB | 672 MiB | 96 / 192 / 384 | 572 |

The last column divides usable physical memory by the non-swappable
commitment because each result lies below the 768-vCPU bound at 8×. These
budgets include parked clones, and disk, network, descriptor and live
pressure checks can lower the count available for running guests. The
512 MiB cache floor leaves room for buffered writes and writeback. These
health and light probes do little sustained writing, and shrinking that
allowance would require validation with a write-heavy cohort.
[Nominal m7i and i7i admission ceilings](../2026-12-05/oversubscription.md#minimum-size-admission-ceilings)

## Tensorlake comparison

Tensorlake's BYOC announcement gives up to 1,000 sandboxes on i7i.metal-24xl
and describes the ceiling as workload-dependent. The published example
leaves guest sizing, activity and CPU and memory oversubscription ratios
unspecified. A matched density comparison requires those parameters on
the same host type. The [pricing comparison](../2026-12-05/oversubscription.md)
uses explicit compute and memory allocations.
[Tensorlake BYOC announcement](https://www.tensorlake.ai/blog/introducing-tensorlake-byoc)
