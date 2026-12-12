# Local S3 state backup performance

The December 12, 2026 benchmark ran on Debian WSL2 with KVM, an Intel Core
i7-12700H, 20 visible CPUs, and 7.6 GiB of Linux memory. The runtime used
Firecracker 1.14.1, MinIO RELEASE.2025-04-22T22-12-26Z over loopback, and a
40 GiB reflink-enabled XFS sandbox volume backed by an NBD file on WSL's
ext4 volume. The guest used the shared-root `agent` profile with a 4 GiB
writable disk, 512 MiB of RAM, and a one-guest warm pool. Both runs used
Rust 1.100.0 with the dev profile at optimization level 1 and debug info
disabled.

## Measurement

- Both versions used a fresh catalog and S3 bucket, a 16 MiB/s export
  target, a 500 MiB/s configured disk budget, and manual snapshots only.
  The baseline at `bdb5d5a` inherited the export cap on restore. The
  updated build used the new default 64 MiB/s restore target.
- The victim wrote and synced 1 GiB of random data. Two subsequent
  exports followed synced 1 MiB and 32 MiB overwrites at the start of the
  same file. Export time runs from requesting the capture through
  observing its committed manifest. Uploaded bytes include chunks that
  contain guest filesystem metadata or journal writes.
- The driver measured restore from the request through the first
  successful guest exec. Effective throughput divides the 1 GiB payload
  by that interval. The driver then compared the full payload's SHA-256
  to the digest from the source. Restore ran on the same already-running
  node with a fresh sandbox ID.
- One lane created and deleted a sandbox repeatedly. A second lane ran
  `true` continuously on an existing sandbox. Each run measured these
  lanes in a 30-second idle window and again throughout the restore
  request and first exec. Create latency ends at the create response.

## Results

| Measurement | Baseline | Updated |
| --- | ---: | ---: |
| Initial export | 83.44 s | 83.65 s |
| Export after 1 MiB overwrite | 68.13 s | 1.67 s |
| Export after 32 MiB overwrite | 67.85 s | 2.91 s |
| Restore through first exec | 75.32 s | 23.21 s |
| Effective restore throughput | 13.60 MiB/s | 44.11 MiB/s |

The baseline uploaded 24 MiB after the small overwrite and 40 MiB after
the large one. The updated run uploaded 20 MiB and 36 MiB, respectively.
Host extent changes and guest filesystem writes determine the affected
4 MiB chunks. The initial exports each uploaded 1,076 MiB.

| Co-located operation | Baseline idle p99 | Baseline restore p99 | Updated idle p99 | Updated restore p99 |
| --- | ---: | ---: | ---: | ---: |
| Create | 271.2 ms | 309.9 ms | 322.8 ms | 404.6 ms |
| Exec | 12.4 ms | 11.5 ms | 10.1 ms | 31.9 ms |

Both restored payloads matched their source digests. The create and exec
lanes recorded zero errors. There were 220 create and 12,076 exec samples
in the baseline restore window and 62 create and 3,649 exec samples in the
updated restore window. The faster restore raised the observed p99s
relative to its idle window. These are single runs on a shared workstation
with local storage and an unrestricted exec lane.
[Baseline measurements](before.json) · [Updated measurements](after.json)

## Reproduce

Start a disposable standalone node with a reflink XFS sandbox volume, the
shared-root guest profile, and an empty MinIO bucket or prefix. Configure
`PP_BACKUP_MIB_PER_SECOND=16`, `PP_BACKUP_INTERVAL_SECONDS=0`,
`PP_BACKUP_ON_PAUSE=false`, and `PP_BACKUP_ON_STOP=false`. Supply the
node's admin token through `PP_BACKUP_BENCH_SOURCE_TOKEN`. From the
updated checkout, run the driver once against each runtime and add
`--assert-incremental` for the updated runtime.

```sh
python3 -B bench/reliability/state-backup-performance.py \
  --url http://127.0.0.1:19030 --out backup-performance.json
```

The `baselayer` AWS session had expired. This run used local fixtures and
created no AWS resources. The December 9 AWS benchmark remains the
reference for bare-metal node loss and the developer workload.
[AWS node-loss benchmark](../2026-12-09-node-loss/README.md)
