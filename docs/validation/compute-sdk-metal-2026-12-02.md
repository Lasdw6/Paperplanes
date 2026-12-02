# ComputeSDK validation on AWS bare metal

Paperplanes completed all 100 attempts in a single concurrent Burst TTI
run. DAX completed all seven phases in one attempt, matching the pinned
ComputeSDK weekly workflow. One DAX observation supports a duration
measurement and carries no claim about variance or tail latency.

## Results

| Benchmark | Iterations / concurrency | Success | p50 | p95 | p99 | Observed duration |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Burst TTI | 100 / 100 | 100/100 | 2.018 s | 4.428 s | 5.308 s | 5.455 s batch |
| DAX build | 1 / 1 | 1/1, 7/7 phases | — | — | — | 214.740 s |

Burst measures the time from create through the first successful `node -v`. Cleanup
is outside TTI. The pinned ComputeSDK harness trims the fastest and
slowest 5% before computing the reported percentiles. The raw JSON
retains all 100 samples. Across the full sample, p50 is 2.018 s and the
nearest-rank p95 and p99 are 5.308 s and 5.350 s. The runtime phase trace records
all 100 samples. Warm lookup, guest readiness and first exec child runtime
were 0.040, 8.297 and 16.059 ms at p50. Phase medians summarize independent
distributions.

[Burst harness output](compute-sdk-metal-2026-12-02/raw/burst-100.json) ·
[Sanitized phase trace](compute-sdk-metal-2026-12-02/raw/burst-100-phases.jsonl) ·
[Phase summary](compute-sdk-metal-2026-12-02/raw/burst-100-phase-summary.json) ·
[ComputeSDK percentile code](https://github.com/computesdk/benchmarks/blob/5cf32d05b39e97a15072cf1b546dba7117d84a85/benchmarks/src/util/stats.ts)

DAX measures elapsed time for the in-sandbox script, including system
preparation, cache clearing, Bun download and unpack, OpenCode clone,
dependency installation, and typecheck. Sandbox create and destroy are
reported separately by the runner. The pinned workload used Bun 1.3.14
and OpenCode commit `08fb47373509ba64b13441061314eeacf4264f51`.

| Prepare | Cache clear | Bun download | Bun unpack | Clone | Install | Typecheck |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 47.632 s | 0.546 s | 0.770 s | 0.719 s | 24.538 s | 70.286 s | 53.155 s |

[DAX harness output](compute-sdk-metal-2026-12-02/raw/dax-1.json) ·
[Sanitized DAX runtime phases](compute-sdk-metal-2026-12-02/raw/dax-1-phases.jsonl)

### Published ComputeSDK reference

Selected November 27, 2026 results from ComputeSDK's published weekly
runs. Paperplanes was measured independently on December 2 with a
same-zone runner. Providers use their own resources, images and runner
paths. The table compares the published workload metrics across those
environments.

| Runtime | Burst p50 | Burst p95 | Burst p99 | Burst success | DAX total |
| --- | ---: | ---: | ---: | ---: | ---: |
| Paperplanes | 2.018 s | 4.428 s | 5.308 s | 100% | 214.740 s |
| Blaxel | 0.36 s | 0.40 s | 0.41 s | 100% | 60.21 s |
| Daytona | 0.56 s | 0.74 s | 0.77 s | 100% | 81.25 s |
| Modal | 0.64 s | 0.81 s | 0.86 s | 100% | 47.40 s |
| E2B | 1.11 s | 1.40 s | 1.53 s | 100% | 91.72 s |

[ComputeSDK Burst TTI](https://www.computesdk.com/benchmarks/sandboxes/burst-tti) ·
[ComputeSDK DAX](https://www.computesdk.com/benchmarks/sandboxes/dax)

## Method

- One Ubuntu 24.04 Spot `m5n.metal` in `us-east-2c` had 96 visible
  vCPUs and 386,557 MiB RAM. The sandbox state volume was 640 GiB gp3
  with XFS reflink, 6,000 IOPS and 500 MiB/s. A separate on-demand
  `t3.medium` runner in the same zone used certificate-verified private
  HTTPS directly to the runtime API.
- The [public installer](../install.md) installed release
  [`v0.1.0-alpha.3`](https://github.com/Lasdw6/Paperplanes/releases/tag/v0.1.0-alpha.3)
  using `--release v0.1.0-alpha.3`. This tag includes
  [PR #18](https://github.com/Lasdw6/Paperplanes/pull/18). The installed
  binary matched the release checksum and verified GitHub attestation.
  The 62-second install includes preparing the warm templates for the
  bundled agent and Burst profiles before the API listens.
- Burst used 2 vCPUs, 2 GiB RAM and 4 GiB disk per guest, with the
  released warm profile, deny-by-default egress, the shipped launch and
  network concurrency, and 100 profile and fleet slots. The 2,816 MiB
  per-VM memory reservation plus the 2,048 MiB host reserve fit all 100
  guests without memory overcommit. The earlier 193,029 MiB host
  [admitted 67 of 100](../benchmarks/2026-12-02-bench-r2/README.md).
  Both the host and the number of admitted guests changed between runs.
- DAX used 8 vCPUs, 16 GiB RAM and 20 GiB disk with a separate copy
  of the released Debian Bookworm Slim guest image. The documented
  helper added static IPv4 entries and egress rules for public package
  and source download endpoints. The runtime inventory was empty
  after Burst, before the successful DAX attempt, and after DAX.
- The runner used Node 24.23.0, pnpm 10.33.0 and a frozen install from
  ComputeSDK revision `5cf32d05b39e97a15072cf1b546dba7117d84a85`.
  The only upstream source additions were the Paperplanes adapter and
  its registration. The original workload and timers ran with the
  weekly iteration and concurrency settings. The workflow's dry-run
  option kept these independent results out of ComputeSDK's ingestion
  pipeline.

[Environment and release verification](compute-sdk-metal-2026-12-02/raw/environment.json) ·
[ComputeSDK Burst workflow](https://github.com/computesdk/benchmarks/blob/5cf32d05b39e97a15072cf1b546dba7117d84a85/.github/workflows/sandbox-tti-benchmarks.yml) ·
[ComputeSDK DAX workflow](https://github.com/computesdk/benchmarks/blob/5cf32d05b39e97a15072cf1b546dba7117d84a85/.github/workflows/sandbox-dax-benchmarks.yml)

### Reproduction

Follow the [ComputeSDK harness guide](../../bench/computesdk/README.md)
and substitute release `v0.1.0-alpha.3` for the runtime install. Before
installing, create the Burst profile from the tagged `agent.json` and
set the resources and slots listed above. Use the default launch
concurrency. On the runner with the documented adapter and TLS environment,
invoke the original benchmark commands.

```sh
PP_BENCH_PROFILE=agent-burst pnpm exec tsx packages/benchsdk-runner/dist/bin.js run \
  benchmarks/sandbox/tti.bench.ts --provider paperplanes \
  --iterations 100 --concurrency 100 --no-ingest
```

The initial DAX attempt returned HTTP 500 during create. The custom
image created by the helper lacked the guest metadata required by the
inherited warm profile. [PR #19](https://github.com/Lasdw6/Paperplanes/pull/19)
sets cold start for that image. The published helper at `c0913ecdf237d1beaeb1c2332165701481e12ff2`
registered a fresh profile on the same released installation.

[Initial failed run](compute-sdk-metal-2026-12-02/raw/dax-initial.json) ·
[Sanitized create phases](compute-sdk-metal-2026-12-02/raw/dax-initial-phases.jsonl)

```sh
# On the runtime host, in the v0.1.0-alpha.3 checkout
git fetch --depth 1 https://github.com/Lasdw6/Paperplanes.git c0913ecdf237d1beaeb1c2332165701481e12ff2
git show FETCH_HEAD:bench/computesdk/prepare-dax-profile.sh > prepare-dax-profile.sh
sudo bash prepare-dax-profile.sh -r2
sudo systemctl restart paperplanes-node paperplanes-server
```

```sh
# On the separate runner
PP_BENCH_PROFILE=agent-dax-r2 pnpm exec tsx packages/benchsdk-runner/dist/bin.js run \
  benchmarks/sandbox/dax.bench.ts --provider paperplanes \
  --iterations 1 --concurrency 1 --no-ingest
```

## AWS teardown

All AWS CLI calls used the `baselayer` profile. EC2 recorded the
termination request at `22:35:54 UTC`. The metal host required a
force-termination retry before its attached resources were released.
Final inventory at
`2026-12-02T22:54:34Z` showed zero active instances, non-default VPCs,
key pairs, launch templates, Elastic IPs and EBS volumes in
`us-east-1`, `us-east-2` and `us-west-2`. The regional checks
also found zero benchmark-owned subnets, security groups, route tables,
internet gateways, network interfaces, network ACLs, security group
rules, active Spot requests and active fleets.

[Before inventory](compute-sdk-metal-2026-12-02/raw/aws-before.json) ·
[Final inventory](compute-sdk-metal-2026-12-02/raw/aws-after.json)
