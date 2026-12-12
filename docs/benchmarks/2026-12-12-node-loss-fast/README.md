# S3 state recovery after AWS bare-metal node loss

The rerun exercises the standalone runtime at `577ac6e18f12f926130e196aee01518ac4df73d3`. PR #160 adds an incremental export path that uses changed extents and a parallel restore path with a default target of 64 MiB/s. The comparison uses the December 9 AWS benchmark as the baseline. [Results](results.md) · [December 9 benchmark](../2026-12-09-node-loss/README.md) · [Raw measurements](raw/) · [AWS cleanup audit](aws-cleanup-audit.json) · [PR #160](https://github.com/Lasdw6/Paperplanes/pull/160)

## Fixture and measurements

- The source and warm replacement used `m5zn.metal` in `us-east-2b`, the original Ubuntu 24.04 AMI, and separate 200 GiB gp3 sandbox volumes provisioned at 6,000 IOPS and 500 MiB/s with reflink-enabled XFS. Both ran the same pinned build and guest image. Each replacement had its own catalog and used On-Demand capacity. The runner used same-type one-time Spot sources when On-Demand capacity was unavailable. Each trial used isolated prefixes in a new private SSE-S3 bucket in Ohio. Fixture resources were scoped by a unique tag and bucket and IAM names.
- The shared-root `agent` victim had a 16 GiB writable disk and a one-guest warm pool. The controller ran through SSH forwards to the loopback APIs. Payloads were a guest-generated 10 GiB random file and a developer workspace seeded from the pinned repository checkout and its actual Cargo build target. The synthetic payload was verified by SHA-256 and the workspace by per-file SHA-256 after each restore.
- At the 16 MiB/s export target, each manual trial starts with a fresh prefix and a full export. The next export follows the original synced write of a new 1 MiB random file. The third follows synced overwrites of approximately 5% of the seeded payload. The synthetic workload overwrites the beginning of the random file. The developer workload overwrites bytes in the largest files under `target`. Export timing starts with manual capture and ends when the controller observes a committed manifest. The raw measurements record uploaded bytes from snapshot metadata, including affected filesystem chunks.
- Scheduled recovery uses the default 300-second interval. The controller appends and syncs numbered nine-byte records, waits for a committed capture covering the seeded payload, then dwells for 0, 60, or 120 seconds in repetitions 1, 2, and 3. It requests EC2 termination with `Force=true` and `SkipOsShutdown=true`. It observes the source API going down, then restores the latest discoverable capture from S3 on the already-running replacement. The recovery point is the last restored acknowledged record. The reported RTO ends at the first successful guest exec.
- Each load measurement uses one lane that repeatedly creates and deletes `agent` sandboxes and one lane that runs `true` up to 10 times per second on an existing sandbox. The controller also measures 60-second idle windows on the source and replacement. The restore load window starts at the restore request and ends at the first successful guest exec. Create latency ends at the create response. Each delete must also succeed for that sample to count as a success.

## Local performance comparison

The December 12 WSL2 and loopback MinIO experiment measured a 1 GiB random file. Its 16 MiB/s full export took 83.44 s before and 83.65 s after PR #160. The 1 MiB overwrite export went from 68.13 s to 1.67 s, the 32 MiB overwrite from 67.85 s to 2.91 s, and restore request through first guest exec from 75.32 s to 23.21 s. The AWS runs showed the same pattern, with full-export medians changing by less than 1% and 1 MiB incremental medians falling to 1.14 s for the developer workspace and 1.20 s for 10 GiB. The AWS restore request to first exec column uses the same timing endpoints as the local restore interval. The AWS trial uses S3, new-file writes for the 1 MiB change, larger overwrite volumes, a rate-limited exec lane, and an SSH path from the controller. [Local methodology and raw data](../2026-12-12-state-backup/README.md)

The updated local restore p99 rose from 322.8 to 404.6 ms for create and from 10.1 to 31.9 ms for exec relative to the local idle window. For the AWS 10 GiB trials, create p99 was 1,563 ms at replacement idle and 578 ms during restore. Exec p99 was 468 ms in both windows. Every idle create above 750 ms started within the first 5.1 seconds of its window. The local and AWS measurements use different machines, network paths, and exec cadence. [AWS latency table](results.md#co-located-create-and-exec-latency) · [Local latency table](../2026-12-12-state-backup/README.md#results)

## Caveats

- The developer fixture changes with the build revision. The rerun seeded 3,654 files. Apparent workspace size varied by 4 KiB between some independently seeded guests. Each recovered workspace was checked against its own source's checksums and size.
- The 300-second interval is the minimum time between scheduled attempts. Queueing, export, and S3 publication affect the age of recoverable state. A scheduled capture can occur during seeding. The controller waits for a capture after the first marker acknowledgement to qualify for the fault. The same dwell after the first eligible publication can land on a different snapshot generation when a later capture finishes sooner.
- RTO includes scripted source-loss detection and S3 discovery. The result applies to warm replacement capacity in the same availability zone with the necessary runtime and guest already installed. Application startup and routing changes lie outside the measured path.
- The Windows controller includes outbound network and SSH tunnel latency and has a 15.625 ms monotonic clock resolution. Co-located p99s describe the observed request samples from the light two-lane workload. Only 8–9 create and 18–20 exec samples completed across each payload's three 1 MiB export windows. The December 9 AWS report recorded source-side export traffic. The December 12 local experiment sampled a restore against MinIO with an unrestricted exec lane.

## Publishable claims

- At the same 16 MiB/s export target, the median 10 GiB full export took 896.94 s, compared with 899.16 s on December 9. The median 1 MiB incremental export fell from 689.26 s to 1.20 s across three trials per version. The new path exported a 512 MiB overwrite in 45.78–45.86 s and uploaded 528 MiB in each trial.
- For the developer workspace, the median full export took 88.94 s, compared with 88.34 s on December 9. The median 1 MiB incremental export fell from 68.30 s to 1.14 s. A 5% overwrite exported in 5.08–5.34 s.
- All three 10 GiB restores verified the full payload after abrupt source termination. Median time to first guest exec fell from 951.28 s to 233.53 s using a warm replacement. Time from the restore request to first exec fell from 923.55 s to 205.72 s.
- In the three 10 GiB trials with the 300-second schedule, the last recovered acknowledged write was 12.73–133.93 seconds old at the fault, compared with 900.82–1,016.62 seconds on December 9. The rerun lost 0–270 bytes of acknowledged marker writes across its three tested dwell intervals.
- Median time to first guest exec for the developer workspace fell from 117.05 s to 49.50 s. Observed median RPO was 154.57 s on December 9 and 156.33 s in the rerun.
- The 10 GiB full-export lane recorded create p50/p99 of 203/593 ms and exec p50/p99 of 157/516 ms. During restore the replacement recorded 203/578 ms for create and 140/468 ms for exec. The 10 GiB full exports recorded one exec-lane error. All restore load windows completed without lane errors.

## Reproduce

Use Python 3, `boto3==1.44.22`, AWS CLI v2, OpenSSH, and an authenticated `baselayer` profile in Ohio. Run from the repository root. The fixture work path must be new and private because it holds the SSH key and runtime credentials. Publish only raw measurements and the completed audit.

```powershell
$ppBench = 'docs/benchmarks/2026-12-12-node-loss-fast'
$ppFixture = Join-Path $env:TEMP ('paperplanes-fast-' + [guid]::NewGuid().ToString('N'))
python -B "$ppBench/fixture.py" provision $ppFixture
python -B "$ppBench/fixture.py" measure $ppFixture (Join-Path $ppFixture 'raw') --payloads dev 10g --terminate-source --spot-fallback --churn-percent 5 --restore-load --scheduled-only --default-export-rate-only
python -B "$ppBench/fixture.py" delete $ppFixture
python -X utf8 -B "$ppBench/summarize.py" (Join-Path $ppFixture 'raw')
```

The runner also supports splitting repetitions across a second tagged source and replacement with `fixture.py launch-parallel`. Use `--start-trial`, `--trials 1`, and `--resume` to run separate repetitions. The secondary work path is `$ppFixture/rep3`. Both lanes can write to the same raw directory if they use different trial numbers. Teardown from the primary work path covers both lanes through the shared fixture tag.

## AWS teardown

All 15 scoped AWS checks returned zero resources after the last source and replacement reached `terminated`. The checks cover EC2 instances, active Spot requests, EBS volumes, networking, the fixture key pair, the S3 bucket, and the IAM role and instance profile. EC2 held launch quota while some instances were in `shutting-down`, which delayed replacement source allocation. Allocation and decommissioning occurred outside the measured RTO. [Cleanup audit](aws-cleanup-audit.json) · [Allocation records](raw/aws-cohort-allocations.json)
