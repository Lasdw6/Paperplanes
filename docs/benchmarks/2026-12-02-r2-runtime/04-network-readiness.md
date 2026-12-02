# Network setup and guest notification

Network setup overlaps disk staging and batches namespace-local commands.
Each VM has a fresh namespace, TAP device, and firewall rules. The bundled
guest signals readiness over vsock after binding its command listener.
The host waits for that connection or process exit.

The before binary is `4ad07da` and the after binary is `6defc40`. Both
were built on the same `c7i.metal-24xl` with the pinned Rust toolchain,
locked dependencies, and the static musl target. The host uses the same
XFS volume and bundled guest image for both revisions. The drive limiter
uses the 40 MiB/s setting from main. Profiles and fleet limits were 100.
Before the measured bursts the host had 182.56 GiB RAM and 501.72 GiB
of available sandbox disk. See the [methodology](README.md).

Time to first successful command in seconds, with successful attempts in
parentheses.

Both revisions' [per-attempt timings](04-network-readiness.jsonl) are available.

| N | Cache | Before p50 / p95 / p99 (pass) | After p50 / p95 / p99 (pass) |
|---:|---|---:|---:|
| 10 | cold | 1.649 / 2.479 / 2.493 (30/30) | 1.539 / 2.306 / 2.320 (30/30) |
| 10 | warm | 1.421 / 2.184 / 2.199 (30/30) | 1.386 / 2.106 / 2.199 (30/30) |
| 50 | cold | 2.221 / 4.010 / 5.064 (150/150) | 2.033 / 3.531 / 4.463 (150/150) |
| 50 | warm | 1.988 / 3.054 / 3.815 (150/150) | 1.918 / 3.338 / 3.913 (150/150) |
| 100 | cold | 4.107 / 5.884 / 7.081 (300/300) | 4.489 / 5.789 / 6.219 (300/300) |
| 100 | warm | 3.894 / 5.590 / 6.624 (300/300) | 4.438 / 5.631 / 5.973 (300/300) |

After, cold-cache N=100 phase percentiles in milliseconds.

| Phase | p50 | p95 | p99 | Samples |
|---|---:|---:|---:|---:|
| admit | 1176.362 | 3789.723 | 4879.269 | 300 |
| cgroup | 0.026 | 3.718 | 10.994 | 300 |
| disk_stage | 19.055 | 119.868 | 154.718 | 300 |
| firecracker_boot | 18.940 | 43.316 | 49.675 | 300 |
| guest_ready | 831.132 | 989.218 | 1010.971 | 300 |
| host_admit | 4.439 | 35.563 | 49.914 | 300 |
| jailer_spawn | 42.327 | 92.516 | 106.576 | 300 |
| netns_tap_nft | 102.746 | 262.517 | 325.903 | 300 |

Every request succeeded. Both p50 and p95 fell at N=10 in both cache
conditions and at N=50 with a cold cache. The N=100 median rose in all
three repetitions for both cache conditions. At cold-cache N=100, network
setup p95 fell from 721.917 ms to 262.517 ms and end-to-end p95 fell
slightly, while end-to-end p50 increased by 382 ms. The branch remains
a draft under the p50 and p95 gate for the 100-create burst.
