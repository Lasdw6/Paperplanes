# Copy-on-write root disks

Both variants used the second `c7i.metal-24xl` host, its reflink-enabled
XFS volume, and the same guest image. The before binary was the
instrumented runtime at `d492e24`, built on the host. The CoW runtime was
built from `6c263db` in an isolated WSL Debian target with the same pinned
Rust version, locked dependencies, and static musl target. Its installed
binary checksum was verified before measurement. See the [methodology](README.md).

The installer places the immutable agent root filesystem on the sandbox
filesystem. A clone shares the immutable extents and retains its full 4 GiB
write budget in admission until deletion. Ext4 retains physical
preallocation. The SQLite database uses a separate filesystem.

Time to first successful command in seconds, with successful attempts in
parentheses.

| N | Cache | Before p50 / p95 / p99 (pass) | After p50 / p95 / p99 (pass) |
|---:|---|---:|---:|
| 10 | cold | 4.660 / 5.046 / 5.443 (30/30) | 1.647 / 2.476 / 2.477 (30/30) |
| 10 | warm | 4.228 / 4.367 / 4.589 (30/30) | 1.411 / 2.225 / 2.257 (30/30) |
| 50 | cold | 15.964 / 21.166 / 22.021 (150/150) | 2.178 / 3.935 / 4.971 (150/150) |
| 50 | warm | 14.321 / 20.574 / 21.162 (150/150) | 2.005 / 3.288 / 4.154 (150/150) |
| 100 | cold | 24.028 / 40.896 / 42.420 (300/300) | 4.242 / 5.894 / 6.693 (300/300) |
| 100 | warm | 29.696 / 40.093 / 41.360 (300/300) | 3.887 / 6.116 / 7.688 (300/300) |

After, cold-cache N=100 phase percentiles in milliseconds.

| Phase | p50 | p95 | p99 | Samples |
|---|---:|---:|---:|---:|
| admit | 512.496 | 3833.639 | 5056.868 | 300 |
| cgroup | 0.021 | 2.874 | 10.434 | 300 |
| disk_stage | 16.563 | 123.634 | 156.379 | 300 |
| firecracker_boot | 18.250 | 24.640 | 29.256 | 300 |
| guest_ready | 825.865 | 959.065 | 991.293 | 300 |
| host_admit | 4.153 | 38.541 | 78.521 | 300 |
| jailer_spawn | 42.532 | 86.931 | 105.160 | 300 |
| netns_tap_nft | 353.171 | 681.368 | 832.669 | 300 |

Both p50 and p95 fell at every tested concurrency and cache condition,
with every attempt succeeding. Cold-cache N=100 disk staging fell from
21.939 seconds p95 to 124 milliseconds p95.
