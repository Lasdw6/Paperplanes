# ComputeSDK Burst TTI round 2

## A. Prepare the warm template at startup

The two runs used the same Ubuntu 24.04 Spot `c5n.metal` in `us-east-2a`,
with 72 vCPUs and 193,029 MiB of RAM visible to Linux. The independent
`t3.medium` runner in the same zone used certificate-verified private HTTPS.
Both runs used 2 vCPU, 2 GiB RAM and 4 GiB disk per headless agent sandbox,
with memory overcommit disabled (effective ratio 1.0), deny-by-default
egress, eight network setup permits and 100 profile and fleet slots.
The disk holding VM state was 640 GiB gp3 XFS with reflink, 6,000 IOPS
and 500 MiB/s throughput. The OS page cache was left in its normal state.

Before used the documented `v0.1.0-alpha.2` release and cold profile.
After used a documented source install from `b8113900cbf80ded656098c640f4885972a97846`
with its bundled warm profile and a fresh runtime inventory on the
same host. The installs used their respective bundled guests, both
with Debian Bookworm Slim and Node 24.23.0. Node and pnpm on the runner
used versions 24.23.0 and 10.33.0. The same local provider adapter and
pinned upstream ComputeSDK revision
`5cf32d05b39e97a15072cf1b546dba7117d84a85` ran without changes
to the task or timer. Each side ran N=10 first, then N=100. Each
attempt measured create through a successful `node -v`; cleanup
was outside the timer.

| N | Build | p50 | p95 | p99 | Success |
| ---: | --- | ---: | ---: | ---: | ---: |
| 10 | Released cold | 1.981 s | 2.007 s | 2.007 s | 10/10 |
| 10 | Eager warm | 0.261 s | 0.341 s | 0.341 s | 10/10 |
| 100 | Released cold | 2.927 s | 4.053 s | 4.067 s | 67/100 |
| 100 | Eager warm | 2.185 s | 2.295 s | 2.296 s | 67/100 |

Both latency percentiles improved at each concurrency and success held.
At N=100 both runs refused 33 creates with HTTP 409. The memory
reservation stays at 2,816 MiB per VM with 2,048 MiB reserved for the host.

| Phase (p50 / p95, ms) | N=10 before | N=10 after | N=100 before | N=100 after |
| --- | ---: | ---: | ---: | ---: |
| Guest readiness | 945.3 / 947.3 | 6.6 / 8.7 | 1,062.5 / 1,187.0 | 6.5 / 11.5 |
| Exec child runtime | 452.0 / 475.8 | 15.4 / 18.9 | 868.7 / 1,206.6 | 12.6 / 18.9 |
| Server admission | 56.6 / 92.9 | 64.4 / 107.8 | 357.1 / 678.6 | 340.4 / 653.5 |
| Network permit wait | 0.0 / 265.3 | 0.0 / 0.0 | 141.4 / 868.5 | 118.4 / 632.9 |
| Network setup | 290.1 / 333.7 | 35.2 / 67.5 | 167.9 / 425.5 | 160.9 / 383.8 |

At N=100 the median guest read fell from 19.66 MiB to 148 KiB.
The measured warm lookups took less than 0.1 ms at p95, including
the first request on the newly installed node. Individual stage
percentiles use successful requests and have independent distributions.

- N=10 harness output and runtime phases. [Before](raw/a-before-10.json) · [After](raw/a-after-10.json) · [Before phases](raw/a-before-10-phases.jsonl) · [After phases](raw/a-after-10-phases.jsonl)
- N=100 harness output and runtime phases. [Before](raw/a-before-100.json) · [After](raw/a-after-100.json) · [Before phases](raw/a-before-100-phases.jsonl) · [After phases](raw/a-after-100-phases.jsonl)
- [Phase summary](raw/a-phase-summary.json) · [Self-hosting](self-hosting.md)
