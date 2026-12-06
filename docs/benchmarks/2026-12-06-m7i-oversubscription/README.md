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
the median stock `node -v` warmup took 127.8 ms, compared with 12.4 ms at
256 MiB. The node recorded 776 MiB of commitment per 128 MiB guest.
Sandbox and host identifiers in the published reports are replaced with
stable labels.

The standing and 2 vCPU / 2 GiB sweeps are in progress.
