# S3 state recovery after AWS bare-metal node loss

This benchmark exercises standalone sandbox backup at Paperplanes commit `c09c3028368884f33ef0784ff1101f66d0fcaa41`. It uses the S3 state backup implementation merged in [#153](https://github.com/Lasdw6/Paperplanes/pull/153) and the standalone API client and snapshot polling from the node-loss gate merged in [#154](https://github.com/Lasdw6/Paperplanes/pull/154).

The benchmark ran December 9–10, 2026 Toronto time. The [results](results.md) cover three repetitions for each payload, 27 timed manual exports, and 18 verified recoveries across the scheduled and on-stop policies.

## Fixture

- `m5zn.metal` hosts in `us-east-2b` using Ubuntu 24.04 AMI `ami-05ae021d2a6f8d5a2`. The initial source and the warm replacement were On-Demand. The harness can launch a one-time Spot source of the same type and AZ when an On-Demand allocation fails. Each host had an encrypted 80 GiB gp3 root volume and an encrypted 200 GiB gp3 sandbox volume formatted as reflink-enabled XFS and provisioned at 6,000 IOPS and 500 MiB/s. The source and replacement had the same runtime and guest image. The replacement started with its own catalog.
- A fresh private S3 Standard bucket in `us-east-2` used SSE-S3. The benchmark used a fresh prefix for each payload, repetition, and phase. The first export in each prefix started with an empty chunk namespace. The EC2 instance profile gave the hosts access to this bucket.
- The `pprplanes` login had expired when the operator checked its quota. All provisioning and fault injection used the authenticated `baselayer` profile in account `848125593986`. Its Ohio Standard quota was 96 vCPUs in each of the On-Demand and Spot pools.
- The victim used the `agent` guest with a 16 GiB writable disk and a one-guest warm pool. The neighboring load used the standard `agent` profile. The controller used independent SSH forwards to the hosts' loopback APIs from Ontario. Its measured latencies include that network path.
- Synthetic payloads were exactly 1 GiB and 10 GiB of guest-generated random bytes. The developer payload was the pinned Paperplanes checkout plus the Cargo target from the actual runtime build. The fixture supplied a seed archive in the immutable image and extracted its tree into the guest's writable workspace. The synthetic files were checked against SHA-256 digests and the developer tree was checked against per-file SHA-256 digests after restore.

## Measurements

**Export.** The harness measures wall time from a manual snapshot request until the API observes a committed manifest. It measures a full snapshot at the runtime's default 16 MiB/s cap and at 31 MiB/s. The latter stays below the host's one-sixteenth ceiling of 31.25 MiB/s. It also takes an incremental snapshot in the original 16 MiB/s prefix after writing and syncing a new 1 MiB file. Uploaded bytes come from the manifest. The reported upload rate includes capture, scanning, dedupe checks, upload, and commit.

**Co-located load.** One lane repeatedly creates and deletes an `agent` sandbox and the other runs `true` against an already-running neighbor at up to 10 requests per second. Each manual phase starts with a 60-second no-export baseline. Create latency ends at the create response. The delete between create samples keeps pressure stable and its failures count against the lane. The raw results retain per-request latency, timestamps relative to the window, and errors.

**RPO.** The scheduled phase sets `PP_BACKUP_INTERVAL_SECONDS=300` and leaves the guest running through the fault. The pinned commit leaves scheduling disabled unless configured. The controller appends numbered, fixed-width records to an otherwise separate file, syncs each append and records acknowledgements. The controller waits for a scheduled snapshot covering the prepared payload and varies the post-commit dwell between repetitions. The replacement uses the latest manifest it can discover after loss. Missing acknowledged records quantify the lost application writes for this workload. The snapshot is a point-in-time disk capture and S3 publication follows the export. The publication column counts missing records acknowledged after the committed manifest's S3 `LastModified` timestamp, which has one-second resolution.

The on-stop phase disables periodic scheduling, enables `PP_BACKUP_ON_STOP=true`, and deletes the victim after its final synced write. The controller waits for the resulting manifest to reach S3, then force-stops the host with a separate guest still running. This measures a stop whose export had time to finish. The delete acknowledgement can precede manifest publication.

**RTO.** The measured recovery path issues EC2 `TerminateInstances` with `Force=true` and `SkipOsShutdown=true`, observes the source API go away, then discovers and restores the snapshot on the already-running replacement. The raw data retains the AWS API acknowledgement, the source probe window, the restore API time, first successful guest exec, and full payload verification time. The next source boots separately after the replacement verifies its restored data. The initial force-stop attempt and fresh EC2 launch timings are recorded separately. [AWS EC2 termination methods](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/instance-terminate-methods.html)

**Cost.** The estimates use AWS's Ohio S3 Standard rates of $0.023/GiB-month for the first storage tier, $0.005 per 1,000 PUT-class requests, and $0.0004 per 1,000 GET-class requests. The upload count follows the 4 MiB content-addressed chunks plus the manifest and two coordination writes. Reads include a HEAD per referenced chunk and two coordination reads. Marginal retained bytes are newly uploaded chunks plus the manifest. The estimate excludes background health probes, measurement reads, retries, restore fetches, EC2, EBS, and any account-level discounts. Retaining earlier snapshots can keep deduplicated chunks alive. [AWS S3 pricing](https://aws.amazon.com/s3/pricing/)

## Reproduce

Run from the repository root with Python 3, AWS CLI v2, and OpenSSH. The work directory holds private fixture credentials and objects needed by the operator. The separate raw directory contains the publishable measurements.

```powershell
$ppNodeLoss = 'docs/benchmarks/2026-12-09-node-loss'
$ppFixture = Join-Path $env:TEMP 'paperplanes-node-loss'
python -m pip install boto3==1.44.22
aws sts get-caller-identity --profile baselayer
aws service-quotas get-service-quota --service-code ec2 --quota-code L-1216C47A --region us-east-2 --profile baselayer
python "$ppNodeLoss/aws_fixture.py" provision "$ppFixture"
python "$ppNodeLoss/measure.py" "$ppFixture" "$ppFixture/raw" --payloads 1g dev 10g --trials 1 --label=-warm --terminate-source --spot-fallback
python "$ppNodeLoss/aws_fixture.py" launch-parallel "$ppFixture"
```

Set the same two variables in separate terminals and start the remaining repetitions concurrently. Each uses its own source and warm On-Demand replacement. Both use the fixture bucket with independent prefixes.

```powershell
# Repetition 2
python "$ppNodeLoss/measure.py" "$ppFixture" "$ppFixture/raw" --payloads 1g dev 10g --trials 1 --start-trial 2 --label=-warm --terminate-source --resume --spot-fallback

# Repetition 3
python "$ppNodeLoss/measure.py" "$ppFixture/rep3" "$ppFixture/raw" --payloads 1g dev 10g --trials 1 --start-trial 3 --label=-warm --terminate-source --resume --spot-fallback
```

After both controllers finish, run teardown and regenerate the results.

```powershell
python "$ppNodeLoss/aws_fixture.py" delete "$ppFixture"
python "$ppNodeLoss/summarize.py" "$ppFixture/raw"
```

The provisioning script contains the EC2, S3 and IAM API requests, including the launch block-device mappings. The bootstrap script records the runtime build, shared guest image creation, and installer commands. The measurement script contains the guest commands, policies, rate caps, fault request, and timing boundaries. Each completed measurement is written before proceeding to the next phase.

The first provisioning attempt hit IAM instance-profile propagation and resumed with the profile ARN. The first cloud-init attempt saw two NVMe aliases for the same sandbox disk. Both hosts reran the corrected bootstrap against the same blank disks, and the initial launch evidence includes that commissioning delay. A cold-profile preflight included the fixture's immutable image in the writable image. The measured cohorts used a new profile ID for the shared-root path because the runtime requires stable definitions for profiles already recorded in its SQLite catalog.

The initial forced stop left the source in EC2's `stopping` state for over 15 minutes. A temporary credential expired inside the state waiter before the controller wrote the completed timing record. The CLI login remained active and the runner switched to refreshing credentials. The operator force-terminated that source and used Spot for the next source when AWS rejected fresh On-Demand launches at the 96-vCPU limit. The recovery sample was rerun with the existing warm replacement. The earlier successful manual exports remain in the dataset. EC2 also held quota for several terminated sources while they remained in `shutting-down`. Successor allocation timings include those wait and retry periods.

During the 1 GiB retry, a scheduled capture reported a node error while the guest continued serving exec requests. The next eligible capture committed and recovered successfully. During the third 10 GiB repetition, a Windows TCP timeout interrupted snapshot polling while EC2 still reported the source running. The repeated full export used a fresh prefix so it could not deduplicate against the partial upload. The raw evidence retains both observations.

## Caveats

- The benchmark measures standalone recovery in one region and one availability zone with spare, preconfigured replacement capacity. Operator discovery and restore are scripted. Application startup beyond the guest exec probe, failover routing, and rebuilding host configuration are outside the RTO.
- Guest disk state is crash-consistent at capture. Running processes and RAM are recreated. The marker workload deliberately syncs writes. Application durability still depends on flush and quiesce behavior.
- A 300-second trigger interval does not set a 300-second RPO bound. The latest recoverable snapshot depends on capture, queueing, and successful publication. On-stop results are conditional on the manifest committing before loss.
- Three repetitions per payload describe this setup. The pooled neighbor p99s are request-level observations from a light two-lane load and a controller outside the AWS region. The two parallel repetitions shared the same controller and used distinct source and replacement instances. The Windows runner's Python monotonic clock reported a 15.625 ms resolution.

## Publishable claims

- On AWS `m5zn.metal`, the 10 GiB full exports took 898.8–899.3 seconds at the 16 MiB/s cap and 599.7–608.4 seconds at the 31 MiB/s cap. The median effective upload rates were 11.50 and 17.11 MiB/s.
- Each synced 1 MiB change added 8 MiB to S3 across the nine incremental exports. The 10 GiB incremental exports still took 688.6–693.2 seconds because they scanned the allocated disk and checked chunk existence.
- All 18 restores verified payload integrity. First guest exec after the termination request took 125.0–130.0 seconds for 1 GiB, 116.8–119.2 seconds for the developer workspace, and 934.8–966.8 seconds for 10 GiB. Each restore used already-running replacement capacity.
- With the 300-second schedule, the last recovered acknowledged write in the 10 GiB trials was 900.8–1,016.6 seconds old at the fault. The scheduled attempts had to capture and upload before S3 could publish a recoverable manifest.
- All nine on-stop restores preserved every acknowledged test write after the corresponding manifest committed. For 10 GiB, publication followed the delete response by 895.7–901.8 seconds.

## AWS teardown

The [cleanup audit](aws-cleanup-audit.json) records 15 AWS API checks with zero remaining resources. The checks cover the tagged EC2 fixtures and active Spot requests, the named S3 bucket, and the named IAM role and instance profile. The last On-Demand replacement reached EC2's terminated state before the audit.
