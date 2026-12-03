# ComputeSDK validation on AWS bare metal, round 2

Paperplanes completed all 100 concurrent Burst attempts on both hosts with
the final `v0.1.0-alpha.5` release. The baseline host's median fell
from 2.018 s to 0.848 s. DAX completed all seven phases in
115.923 s on the baseline host and 84.243 s on newer metal.
The newer host met the DAX target of 100 s. The baseline host exceeded it.

## Benchmark results

| Run | Release | Burst success | Burst p50 | Burst p95 | Burst p99 | DAX total |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| Baseline m5n.metal | alpha.3 | 100/100 | 2.018 s | 4.428 s | 5.308 s | 214.740 s |
| Initial m5n.metal | alpha.4 | 100/100 | 0.803 s | 1.261 s | 1.263 s | 300.050 s timeout |
| A · m5n.metal | alpha.5 | 100/100 | 0.848 s | 1.259 s | 1.261 s | 115.923 s |
| B · r7iz.metal-16xl | alpha.5 | 100/100 | 0.799 s | 0.878 s | 0.891 s | 84.243 s |

Burst times cover create through the first successful `node -v`.
ComputeSDK trims the fastest and slowest 5% before computing the published
percentiles. Across the full sample, nearest-rank p95 and p99 were
1.261 s / 1.265 s on A and 0.891 s / 0.901 s on B. Both final runs used 100
iterations and concurrency 100. DAX used one iteration at concurrency one.
Its total includes the in-sandbox workload and command overhead. Sandbox
create and destroy are timed separately by the runner. Typecheck accounted
for 23.882 s of B's 31.680 s advantage over A.

[Baseline](compute-sdk-metal-2026-12-02.md) ·
[Initial alpha.4 results](compute-sdk-metal-2026-12-03-r2/raw/alpha4-m5n.json) ·
[Run A results](compute-sdk-metal-2026-12-03-r2/raw/alpha5-m5n.json) ·
[Run B results](compute-sdk-metal-2026-12-03-r2/raw/alpha5-r7iz.json)

### Published ComputeSDK reference

Selected November 27, 2026 results from ComputeSDK's weekly runs, as
recorded in the baseline. Paperplanes used a separate measurement with a
same-zone runner. Providers use their own resources, images and runner
paths. The table compares the published workload metrics across those
environments.

| Runtime | Burst p50 | Burst p95 | Burst p99 | Burst success | DAX total |
| --- | ---: | ---: | ---: | ---: | ---: |
| Paperplanes baseline | 2.018 s | 4.428 s | 5.308 s | 100% | 214.740 s |
| Blaxel | 0.36 s | 0.40 s | 0.41 s | 100% | 60.21 s |
| Daytona | 0.56 s | 0.74 s | 0.77 s | 100% | 81.25 s |
| Modal | 0.64 s | 0.81 s | 0.86 s | 100% | 47.40 s |
| E2B | 1.11 s | 1.40 s | 1.53 s | 100% | 91.72 s |

[ComputeSDK Burst TTI](https://www.computesdk.com/benchmarks/sandboxes/burst-tti) ·
[ComputeSDK DAX](https://www.computesdk.com/benchmarks/sandboxes/dax)

## Burst critical path

Each cell shows phase p50 / p95 in milliseconds. Phase distributions
are independent, and several phases nest within another span.

| Phase | Baseline alpha.3 | Initial alpha.4 | A alpha.5 | B alpha.5 |
| --- | ---: | ---: | ---: | ---: |
| API create critical path | 1652.125 / 4994.282 | 603.181 / 706.016 | 581.314 / 692.562 | 423.544 / 516.993 |
| Admission total | 536.683 / 1026.646 | 125.257 / 224.887 | 116.507 / 210.345 | 117.198 / 223.361 |
| Prepare reservation | — | 0.001 / 0.003 | 0.001 / 0.002 | 0.001 / 0.001 |
| Wait for SQLite writer | — | 122.143 / 221.528 | 113.427 / 207.185 | 114.157 / 220.348 |
| Reserve sandbox | — | 3.194 / 3.514 | 3.125 / 3.299 | 3.123 / 3.378 |
| Commit reservation | — | 3.130 / 3.423 | 3.072 / 3.220 | 3.084 / 3.340 |
| Host admission | 4.867 / 7.143 | 90.565 / 195.113 | 90.602 / 203.793 | 46.912 / 114.633 |
| Stage disk | 19.730 / 24.535 | 17.969 / 21.591 | 17.684 / 25.135 | 9.191 / 10.255 |
| Network namespace wait | 281.413 / 2455.520 | — | — | — |
| Create network and firewall | 206.722 / 1114.093 | — | — | — |
| Claim prepared network | — | 0.000 / 0.000 | 0.000 / 0.000 | 0.000 / 0.000 |
| Spawn jailer | 44.544 / 103.678 | 25.898 / 110.728 | 26.175 / 105.678 | 21.809 / 43.943 |
| Restore snapshot | 16.612 / 149.839 | 5.619 / 40.202 | 5.504 / 49.219 | 3.715 / 7.936 |
| Guest readiness | 8.297 / 34.139 | 60.298 / 202.322 | 59.023 / 207.565 | 29.297 / 116.111 |
| First exec admission | 176.024 / 472.009 | 0.623 / 1.034 | 0.116 / 0.802 | 0.063 / 0.855 |
| First exec lookup | — | 0.591 / 0.980 | 0.048 / 0.770 | 0.032 / 0.823 |
| First exec child | 16.059 / 25.553 | 14.545 / 16.868 | 12.578 / 16.641 | 8.303 / 10.382 |

All 100 creates on each final host claimed prebuilt networks. Admission
still queues on the SQLite writer, with a commit near 3 ms at the median.
Host admission, jailer spawn and guest readiness contribute to the
remaining create time. The first exec spends little time on admission
after the reader split. The benchmark also includes connection,
request scheduling and exec outside the API create span. The idempotency
read sub-phase requires an idempotency key, which the adapter omits.

## DAX phase results

| Run | Prepare | Cache clear | Bun download | Bun unpack | Clone | Install | Typecheck | Total |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Baseline alpha.3 m5n | 47.632 s | 0.546 s | 0.770 s | 0.719 s | 24.538 s | 70.286 s | 53.155 s | 214.740 s |
| Initial alpha.4 m5n, timeout | 4.311 s | 0.680 s | 2.700 s | 0.756 s | 36.171 s | 229.899 s | — | 300.050 s |
| A · alpha.5 m5n | 3.024 s | 0.074 s | 0.532 s | 0.765 s | 23.264 s | 28.498 s | 50.106 s | 115.923 s |
| B · alpha.5 r7iz | 2.049 s | 0.034 s | 0.448 s | 0.623 s | 22.473 s | 25.716 s | 26.224 s | 84.243 s |

The alpha.4 image reduced preparation from 47.632 s to 4.311 s.
Dependency installation grew to 229.899 s, and the run reached the 300 s
runtime exec limit during typecheck. A second cold sandbox reproduced the
install slowdown in 216 s against almost exactly 1,500 completed guest
block operations per second. Fetch and checkout also reached that
operation rate. Host cgroup I/O pressure was 1.07 s during the 216 s install
and memory.high recorded zero events. PR #24 made the operation bucket
opt-in. The new release retains the 125 MiB/s sustained bandwidth and
64 MiB one-time burst. The first CI attempt failed the server-cap test.
Both checks passed on rerun. Both final diagnostics verified the active
Firecracker bandwidth bucket and the absence of an operation bucket.

[Regression fix](https://github.com/Lasdw6/Paperplanes/pull/24) ·
[alpha.4 release](https://github.com/Lasdw6/Paperplanes/releases/tag/v0.1.0-alpha.4) ·
[alpha.5 release](https://github.com/Lasdw6/Paperplanes/releases/tag/v0.1.0-alpha.5)

### Per-phase diagnostic counters

The published runs execute the complete upstream script once. These
counters come from separate fresh sandboxes that execute each workload
step in order in the same guest. The runtime records VM-wide guest block
and Ethernet deltas and host cgroup counters. Guest block rates count
logical completions. Host caching, coalescing and filesystem metadata
change the operations that reach EBS.

| Run | Phase | Guest elapsed (s) | Guest block ops/s | Guest writes (MiB) | Guest RX (MiB) | VM CPU (s) | CPU throttled (s) | memory.high events | Host I/O pressure (s) |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| alpha.4 m5n | install | 216.00 | 1500 | 2361.5 | 757.9 | 85.42 | 0.033 | 0 | 1.072 |
| alpha.4 m5n | typecheck | 49.78 | 1495 | 721.2 | 0.0 | 348.74 | 0.621 | 2600 | 0.024 |
| alpha.5 m5n | install | 28.53 | 10377 | 2264.1 | 755.7 | 62.30 | 0.072 | 0 | 0.431 |
| alpha.5 m5n | typecheck | 50.80 | 2059 | 1330.8 | 0.0 | 385.09 | 1.072 | 2982 | 0.023 |
| alpha.5 r7iz | install | 26.07 | 10801 | 2299.5 | 761.4 | 32.08 | 0.062 | 0 | 0.762 |
| alpha.5 r7iz | typecheck | 25.57 | 4563 | 1261.9 | 0.0 | 192.37 | 0.518 | 2878 | 0.013 |

- **Install.** Removing the operation cap dropped the comparable
  official m5n install from 229.899 s to 28.498 s.
  The final diagnostic installs moved 755.68
  and 761.44 MiB over the network while
  writing 2264.13 and
  2299.45 MiB to guest block devices.
  CPU averaged 2.18 and 1.23 VM
  cores out of eight. Both installs averaged more than 10,000 guest block
  operations/s and recorded zero memory.high events. Low CPU throttling and
  guest reclaim support package transfer and filesystem work as the main
  remaining costs. The samples measure their combined effect.
- **Typecheck.** The final diagnostic averaged 7.58
  VM cores on A and 7.52 on B. Egress was negligible
  and CPU throttle time was small relative to the phase. Both guest
  reclaim and host memory.high counters rose. Typecheck stayed CPU-heavy
  and also experienced memory pressure. A scanned 256,711 pages in direct
  reclaim, compared with 544 on B. The fraction of wall time attributable
  to reclaim remains unresolved.
- **Preparation and remainder.** The image already includes the declared
  build tools. The upstream script still refreshes APT indexes. DAX total
  also includes cleanup and command overhead outside the seven timers.
  The raw harness output retains the upstream disk size fields, including
  values of `3` that the parser emits for some larger sizes. The I/O
  analysis uses guest byte and block counters.

### Clone throughput

The diagnostic splits the pinned shallow fetch from checkout and the
disk-usage walk. Fetch throughput uses actual Ethernet RX bytes divided
by fetch elapsed time, including Git packet negotiation and pack handling.
The control downloaded the same Bun archive to `/dev/null` in the guest
and on the host, via their respective public delivery paths.

| Run | Fetch RX bytes | Pack bytes | Fetch time (s) | Fetch RX (MiB/s) | Checkout and disk usage (s) | Guest control (MiB/s) | Host control (MiB/s) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| alpha.4 m5n | 82,657,296 | 79,688,658 | 15.98 | 4.93 | 20.81 | 29.4 | 168.5 |
| alpha.5 m5n | 82,636,605 | 79,674,733 | 2.73 | 28.91 | 20.76 | 139.2 | 108.5 |
| alpha.5 r7iz | 82,943,514 | 79,674,733 | 2.06 | 38.40 | 20.52 | 110.4 | 83.9 |

The approximately 352 MB from the baseline describes the checkout footprint.
The shallow fetch here received roughly 83 MB. Checkout generated negligible
Ethernet traffic. The fetch measurements
include guest disk and Git costs, and the control endpoints can resolve to
different edge IPs. The raw diagnostic records guest and host CPU flags,
link MTUs and available TAP, veth and uplink offload settings.

## Method and reproduction

| Run | Runtime host | vCPUs | Visible memory (MiB) | CPU | Market |
| --- | --- | ---: | ---: | --- | --- |
| A | m5n.metal | 96 | 386557 | Intel(R) Xeon(R) Platinum 8259CL CPU @ 2.50GHz | Spot |
| B | r7iz.metal-16xl | 64 | 515572 | Intel(R) Xeon(R) Gold 6455B | On-demand |

Both Ubuntu 24.04 runtime hosts used encrypted 640 GiB gp3 at 6,000 IOPS
and 500 MiB/s, mounted as XFS with reflink enabled. Each host had a
separate on-demand t3.medium in us-east-2c using certificate-verified
private HTTPS. B used newer CPUs and a different host CPU and memory
configuration. The comparison reports these host configurations as tested.

Check out the public tag, prepare the Burst profile from the released
agent profile, and install via the public installer with
`--release v0.1.0-alpha.5`. The runtime binary on each host matched the
published digest. GitHub verified SLSA provenance for all five assets
from the normal release workflow at commit
`86a18c90ebc30972e4892824636f12d333e08d89`.

Burst used 2 vCPUs, 2 GiB RAM, 4 GiB disk, the shipped warm profile and
network pool, deny-by-default egress, and 100 profile and fleet slots.
The separate DAX profile used 8 vCPUs, 16 GiB RAM and 20 GiB disk, with a
cold image derived from the released agent root filesystem. The helper
pinned IPv4 download endpoints and configured guest egress for them.

Prepare the profile directory on the runtime host with the token hashes
described by the public install guide.

```sh
mkdir bench-profiles
cp profiles/*.json bench-profiles/
jq '.id="agent-burst" | .resources.vcpu=2 | .resources.memory_mb=2048 |
    .admission.max_per_node=100' profiles/agent.json > bench-profiles/agent-burst.json
sudo bash install/install.sh --release v0.1.0-alpha.5 \
  --token-config "$token_dir/runtime-tokens.json" \
  --profiles-dir "$PWD/bench-profiles" --max-sandboxes 100
```

[Public install guide](../install.md)

Use Node 24.23.0, pnpm 10.33.0 and ComputeSDK commit
`5cf32d05b39e97a15072cf1b546dba7117d84a85`. Follow the harness guide
for the frozen install, adapter registration, and TLS environment. Run the
weekly commands with ingestion disabled.

```sh
PP_BENCH_PROFILE=agent-burst pnpm exec tsx packages/benchsdk-runner/dist/bin.js run \
  benchmarks/sandbox/tti.bench.ts --provider paperplanes \
  --iterations 100 --concurrency 100 --no-ingest

# On the runtime host, after Burst cleanup.
sudo bash bench/computesdk/prepare-dax-profile.sh -r2
sudo systemctl restart paperplanes-node paperplanes-server

# On the runner.
PP_BENCH_PROFILE=agent-dax-r2 pnpm exec tsx packages/benchsdk-runner/dist/bin.js run \
  benchmarks/sandbox/dax.bench.ts --provider paperplanes \
  --iterations 1 --concurrency 1 --no-ingest
```

Both runs used pinned Bun 1.3.14 and OpenCode commit
`08fb47373509ba64b13441061314eeacf4264f51`. Before the DAX run the
node enabled `RUST_LOG=info,pp_exec_stats=debug` to collect runtime
counters. Inventory was empty between workloads and after diagnostics.

[Harness guide](../../bench/computesdk/README.md) ·
[Release verification](compute-sdk-metal-2026-12-03-r2/raw/release-verification.json) ·
[ComputeSDK Burst workflow](https://github.com/computesdk/benchmarks/blob/5cf32d05b39e97a15072cf1b546dba7117d84a85/.github/workflows/sandbox-tti-benchmarks.yml) ·
[ComputeSDK DAX workflow](https://github.com/computesdk/benchmarks/blob/5cf32d05b39e97a15072cf1b546dba7117d84a85/.github/workflows/sandbox-dax-benchmarks.yml)

## AWS teardown

Every AWS CLI call used the `baselayer` profile. The resources carried
the benchmark tag and a run owner tag. EC2 held the original m5n host
in shutdown after termination was requested, so the final A launch
waited for Spot quota while the newer host ran on-demand. EC2 recorded
termination requests at 04:37:50 UTC for the initial pair, 04:48:39 UTC
for the newer pair, and 05:07:07 UTC for the final m5n pair on December 3.

At `2026-12-03T05:28:00Z` the account-wide inventory showed zero active
instances, non-default VPCs, key pairs, launch templates, Elastic IPs and
EBS volumes in us-east-1, us-east-2 and us-west-2. The owner-scoped checks
also showed zero benchmark subnets, internet gateways, route tables,
security groups and rules, network interfaces and ACLs, active Spot
requests and fleets.

[Before inventory](compute-sdk-metal-2026-12-03-r2/raw/aws-before.json) ·
[Owner teardown and final inventory](compute-sdk-metal-2026-12-03-r2/raw/aws-after.json)
