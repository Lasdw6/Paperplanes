# Create critical-path instrumentation

The before binary is `4ad07da` and the after binary is `30e06f6`. Both
source builds ran on one Ubuntu 24.04 Spot `c7i.metal-24xl` using the same
bundled agent image, HTTP client, disk settings, and admission limits.
The host recorded 182.57 GiB available RAM and 501.72 GiB free on the
512 GiB XFS sandbox volume before the trials. See the [burst methodology](README.md).

`mutate_wait` measures dispatch from the API lifecycle gate to its blocking
worker. `node_rpc` uses the Linux host monotonic clock to measure the interval
from API admission completion to the first node phase. `critical_path`
measures create time from the API lifecycle gate through the committed
reservation. The three metrics become available on the candidate.

Both revisions' [per-attempt timings](07-create-critical-path.jsonl) are available.
Time to the first successful command is in seconds.

| N | Cache | Before p50 / p95 / p99 (pass) | After p50 / p95 / p99 (pass) |
|---:|---|---:|---:|
| 10 | cold | 1.523 / 2.337 / 2.417 (30/30) | 1.677 / 1.695 / 2.510 (30/30) |
| 10 | warm | 1.382 / 2.182 / 2.224 (30/30) | 1.425 / 1.451 / 2.156 (30/30) |
| 50 | cold | 2.189 / 3.713 / 4.620 (150/150) | 2.128 / 3.989 / 4.209 (150/150) |
| 50 | warm | 1.968 / 3.009 / 4.426 (150/150) | 2.007 / 3.726 / 4.327 (150/150) |
| 100 | cold | 4.058 / 6.189 / 7.576 (300/300) | 3.925 / 6.107 / 7.372 (300/300) |
| 100 | warm | 3.948 / 5.608 / 6.590 (300/300) | 3.939 / 5.599 / 6.464 (300/300) |

Cold-cache N=100 phase times in milliseconds. Parentheses contain the
number of attempts that emitted that phase.

| Phase | Before p50 / p95 / p99 (samples) | After p50 / p95 / p99 (samples) |
|---|---:|---:|
| admit | 1230.702 / 4445.792 / 6032.388 (300) | 1254.172 / 4363.492 / 5789.493 (300) |
| cgroup | 0.018 / 2.720 / 16.185 (300) | 0.020 / 2.018 / 18.052 (300) |
| critical_path | Unavailable | 2365.995 / 5655.202 / 6915.863 (300) |
| disk_stage | 16.319 / 121.848 / 152.703 (300) | 16.966 / 133.680 / 154.851 (300) |
| firecracker_boot | 17.439 / 26.887 / 36.708 (300) | 17.607 / 32.082 / 44.741 (300) |
| guest_ready | 808.979 / 933.938 / 960.749 (300) | 813.953 / 915.744 / 929.616 (300) |
| host_admit | 4.115 / 28.404 / 43.174 (300) | 4.176 / 27.186 / 37.010 (300) |
| jailer_spawn | 42.218 / 86.536 / 104.461 (300) | 42.236 / 90.542 / 107.614 (300) |
| mutate_wait | Unavailable | 0.057 / 0.189 / 0.457 (300) |
| netns_tap_nft | 325.935 / 602.014 / 667.856 (300) | 316.914 / 708.207 / 802.475 (300) |
| node_rpc | Unavailable | 0.484 / 1.965 / 3.478 (300) |

All 960 requests succeeded on each revision. Both N=100 cache conditions
showed small p50 and p95 differences within the spread of the individual
bursts. Warm-cache N=50 p95 rose from 3.009 s to 3.726 s. Across individual
warm-cache N=50 repetitions, p95 ranged from 2.909 to 3.545 s on main and
3.348 to 3.869 s with timing. The smaller-run comparisons showed changes
in both directions. This measurement supports using the instrumentation
as a baseline without attributing a latency improvement to it.

At cold-cache N=100, the new timings captured 300 samples. Mutate dispatch
p95 was 0.189 ms and the API-to-node gap p95 was 1.965 ms. Median time from
the create response through a successful `node -v` response was 1.218 s
before and 1.108 s after, computed from paired client timestamps.
