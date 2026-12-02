# Boot disk bandwidth burst

Firecracker receives a one-time 32 MiB disk budget during boot. Guest
readiness resets the drive rate limiter to 40 MiB/s before the first
command. The cgroup still budgets 512 MiB for host writeback.

The before and after revisions are `6c263db` and `3b27756`. Both binaries
were built from source in isolated WSL Debian targets with pinned Rust,
locked dependencies, and static musl. They were installed and measured
on the same host and guest image as the [CoW comparison](02-copy-on-write.md).

Time to first successful command in seconds, with successful attempts in
parentheses.

Both revisions' [per-attempt timings](03-disk-boot-burst.jsonl) are available.

| N | Cache | Before p50 / p95 / p99 (pass) | After p50 / p95 / p99 (pass) |
|---:|---|---:|---:|
| 10 | cold | 1.647 / 2.476 / 2.477 (30/30) | 1.649 / 1.662 / 2.483 (30/30) |
| 10 | warm | 1.411 / 2.225 / 2.257 (30/30) | 1.455 / 1.479 / 2.226 (30/30) |
| 50 | cold | 2.178 / 3.935 / 4.971 (150/150) | 2.229 / 3.177 / 3.895 (150/150) |
| 50 | warm | 2.005 / 3.288 / 4.154 (150/150) | 1.988 / 3.315 / 3.790 (150/150) |
| 100 | cold | 4.242 / 5.894 / 6.693 (300/300) | 4.207 / 5.969 / 7.227 (300/300) |
| 100 | warm | 3.887 / 6.116 / 7.688 (300/300) | 3.686 / 5.686 / 6.918 (300/300) |

After, cold-cache N=100 phase percentiles in milliseconds.

| Phase | p50 | p95 | p99 | Samples |
|---|---:|---:|---:|---:|
| admit | 494.862 | 4232.818 | 5679.052 | 300 |
| cgroup | 0.021 | 1.445 | 8.374 | 300 |
| disk_stage | 16.650 | 124.298 | 154.672 | 300 |
| firecracker_boot | 17.852 | 25.125 | 44.803 | 300 |
| guest_ready | 811.330 | 943.373 | 970.375 | 300 |
| host_admit | 4.200 | 33.064 | 61.897 | 300 |
| jailer_spawn | 42.390 | 93.707 | 107.926 | 300 |
| netns_tap_nft | 323.527 | 682.818 | 893.769 | 300 |

Warm-cache N=100 improved both whole-request percentiles. The other five
comparisons had mixed p50 and p95 results. Every attempt succeeded on both
revisions.
