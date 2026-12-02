# Sandbox create latency, round 2

The client runs on the runtime host and uses the public HTTP API over
loopback. Each worker submits one fresh sandbox create after a shared
barrier and immediately runs `node -v` through exec. A successful attempt
returns a Node.js version and exit status zero. Sandbox lifetimes overlap
through the end of each burst. The client then deletes its own sandboxes.

Each revision runs three cold-cache and three warm-cache bursts at each of
10, 50, and 100 concurrent creates. The
host syncs and drops page, dentry, and inode caches immediately before a
cold trial. Each warm trial follows its corresponding cold trial without
dropping caches. Both create fresh sandboxes. Each revision has 960 total
attempts. Tables pool attempts within each cache and concurrency pair and
report nearest-rank percentiles among successful attempts.

## Hosts and admission

Each session uses one Ubuntu 24.04 Spot `c7i.metal-24xl` in `us-east-2`.
The host has 96 vCPUs, Intel Xeon Platinum 8488C, approximately 188.5 GiB
RAM, and a separate, encrypted, 512 GiB gp3 XFS sandbox volume with reflink
enabled, 6,000 IOPS, and 500 MiB/s provisioned throughput. The benchmark
installs from the source checkout with the Ubuntu installer, pinned
Firecracker v1.14.1, Linux guest kernel 6.1.155, and Node.js v24.23.0.
The profile and fleet limits are both 100. The agent profile uses one vCPU,
1 GiB guest RAM, and a 4 GiB disk. At N=100 the reservation budget totals
168.75 GiB of RAM and 400 GiB of disk. Host reserves are 2 GiB RAM and 1 GiB
disk. Before the first measured burst, the initial host had 182.75 GiB of
available RAM and 501.92 GiB of available sandbox disk.

See the [Ubuntu install guide](../../install.md) and
[benchmark client](../../../bench/README.md).

## Instrumentation comparison

The original runtime is `9138999`. It uses a guest image with the pinned
Node.js binary so both sides can run the same command. The instrumented
runtime uses `d492e24`. The original and instrumented runs took place on
separate hosts of the same type with the same storage layout. The second
host used the newer bundled guest agent, with readiness notifications
disabled for the instrumented revision. The first instrumented smoke test
found that journald preserved terminal colors in phase log entries, then
the corrected client recovered all eight timing phases. This comparison
establishes a baseline for the next changes.

Time to first successful command in seconds, with successful attempts in parentheses.

Both revisions' [per-attempt timings](01-instrumentation.jsonl) are available. The original revision emits no phase logs.

| N | Cache | Before p50 / p95 / p99 (pass) | After p50 / p95 / p99 (pass) |
|---:|---|---:|---:|
| 10 | cold | 4.664 / 5.116 / 5.611 (30/30) | 4.660 / 5.046 / 5.443 (30/30) |
| 10 | warm | 3.958 / 4.933 / 5.138 (30/30) | 4.228 / 4.367 / 4.589 (30/30) |
| 50 | cold | 15.167 / 21.217 / 22.199 (150/150) | 15.964 / 21.166 / 22.021 (150/150) |
| 50 | warm | 15.326 / 20.055 / 20.905 (150/150) | 14.321 / 20.574 / 21.162 (150/150) |
| 100 | cold | 28.946 / 40.744 / 42.247 (300/300) | 24.028 / 40.896 / 42.420 (300/300) |
| 100 | warm | 23.290 / 40.348 / 41.272 (300/300) | 29.696 / 40.093 / 41.360 (300/300) |

After, cold-cache N=100 phase percentiles in milliseconds.

| Phase | p50 | p95 | p99 | Samples |
|---|---:|---:|---:|---:|
| admit | 478.911 | 37442.135 | 40811.577 | 300 |
| cgroup | 0.015 | 0.166 | 7.216 | 300 |
| disk_stage | 13335.459 | 21938.678 | 22195.239 | 300 |
| firecracker_boot | 12.872 | 22.409 | 26.798 | 300 |
| guest_ready | 734.404 | 788.131 | 804.601 | 300 |
| host_admit | 5.667 | 36.819 | 47.360 | 300 |
| jailer_spawn | 23.475 | 43.994 | 47.228 | 300 |
| netns_tap_nft | 206.694 | 490.472 | 620.454 | 300 |

At N=100 the two largest phases are disk staging and API admission. The
client supplies a distinct idempotency key per attempt. The server holds
one of 64 striped locks through each create, so requests with different
keys can queue behind the same lock. Admission captures that wait as
well as the SQLite reservation. The phase percentiles describe separate
sample distributions and do not add up to the whole-request percentiles.
