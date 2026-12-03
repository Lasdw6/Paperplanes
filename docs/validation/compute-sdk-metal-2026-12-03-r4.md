# ComputeSDK validation on AWS bare metal, round 4

- **m5n.metal** completed 100/100 Burst attempts with a 0.433 s p50. DAX took 96.364 s
  with the default Sync budget and 98.644 s with node-wide vCPU weighting.
- **r7iz.metal-16xl** completed 100/100 Burst attempts with a 0.268 s p50. DAX took 69.892
  s with the default Sync budget and 74.759 s with node-wide vCPU weighting.

## Release verification

Main CI passed on the merges for the guest hostname fix (#32), the pooled Node client
(#33), and the optional vCPU-weighted disk budgets (#34). The docs-only #30 merge had
exposed a fixture race. A legacy browser profile could win the last server slot and then
fail to launch. PR #39 now races two launchable profiles and checks the final inventory.
The fix passed 100 isolated repetitions, all runtime API tests and main CI before tagging.

The normal Release workflow published `v0.1.0-alpha.8` from
`41e80ee8a773cf4b77f31179dbb1731f4f91579d`. GitHub CLI verified all five SLSA attestations
for the exact tag, commit and release workflow with self-hosted runners disallowed. The
manifest and release digests matched all four payloads. All installed runtime binaries
matched the verified release digest.

[Capacity test fix](https://github.com/Lasdw6/Paperplanes/pull/39) · [Main CI](https://github.com/Lasdw6/Paperplanes/actions/runs/47131716491) · [alpha.8 release](https://github.com/Lasdw6/Paperplanes/releases/tag/v0.1.0-alpha.8) · [Asset verification](compute-sdk-metal-2026-12-03-r4/raw/release-verification.json) · [Host and runner details](compute-sdk-metal-2026-12-03-r4/raw/environment.json)

## Comparison

| Run | Runtime host | Burst success | Burst p50 | Burst p95 | Burst p99 | DAX Sync default | DAX Sync weighted |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Baseline, alpha.3 | m5n.metal | 100/100 | 2.018 s | 4.428 s | 5.308 s | 214.740 s | — |
| Round 2, alpha.5 | m5n.metal | 100/100 | 0.848 s | 1.259 s | 1.261 s | 115.923 s | — |
| Round 2, alpha.5 | r7iz.metal-16xl | 100/100 | 0.799 s | 0.878 s | 0.891 s | 84.243 s | — |
| Round 3, alpha.6 | m5n.metal | 100/100 | 2.129 s | 2.309 s | 2.320 s | 120.292 s | — |
| Round 3, alpha.6 | r7iz.metal-16xl | 100/100 | 2.006 s | 2.045 s | 2.048 s | 85.084 s | — |
| Round 3 rerun, alpha.7 | m5n.metal | 100/100 | 0.544 s | 0.718 s | 0.720 s | 115.480 s | — |
| Round 3 rerun, alpha.7 | r7iz.metal-16xl | 100/100 | 0.553 s | 0.580 s | 0.598 s | 84.995 s | — |
| Round 4, alpha.8 | m5n.metal | 100/100 | 0.433 s | 0.488 s | 0.524 s | 96.364 s | 98.644 s |
| Round 4, alpha.8 | r7iz.metal-16xl | 100/100 | 0.268 s | 0.330 s | 0.332 s | 69.892 s | 74.759 s |

Burst measures create through the first successful `node -v`. ComputeSDK trims the fastest
and slowest 5% for its reported percentiles. The raw archives retain all 100 attempts and
untrimmed percentiles. DAX totals exclude sandbox create and destroy. Each DAX setting was
measured once per host, on a fresh guest.

Round 4 used the pooled Node client and enabled HTTP/2 on the private NGINX listener, with
keepalive to the runtime API. Round 3 used the same private TLS topology with HTTP/1.1.
The across-round Burst comparison includes the change in transport.

The first Burst pass sampled exec counters because `pp_exec=debug` matched the
`pp_exec_stats` target. The headline Burst runs used fresh pairs of the same host and
runner types with `pp_exec_stats=off`. Both corrected Burst journals recorded zero exec
counter samples. All four official DAX runs came from the initial pairs.

The archived round 3 alpha.7 Burst traces labeled as sampling disabled each contain 100
host cgroup counter samples. The round 3 to round 4 Burst comparison incorporates the
instrumentation change as well as the runtime and transport changes.

[Round 3 m5n traces](compute-sdk-metal-2026-12-03-r3/raw/alpha7-lite-m5n-burst.json.gz) · [Round 3 r7iz traces](compute-sdk-metal-2026-12-03-r3/raw/alpha7-lite-r7iz-burst.json.gz)

[Baseline](compute-sdk-metal-2026-12-02.md) · [Round 2](compute-sdk-metal-2026-12-03-r2.md) · [Round 3](compute-sdk-metal-2026-12-03-r3.md)

### Published ComputeSDK reference

These selected results are from the November 27, 2026 weekly run.
Providers used different images, hardware, networking and runner paths.
Paperplanes uses a dedicated same-zone runner and a separate private
HTTPS endpoint. Daytona may run DAX at 4 CPU and 8 GiB because of plan
limits. Its published environment reports host CPU and memory. The sandbox
allocation for that result is uncertain. Modal's published DAX environment
reports eight logical CPUs, equivalent to four physical cores under
ComputeSDK's sizing convention.

| Runtime | Burst p50 | Burst p95 | Burst p99 | Burst success | DAX total |
| --- | ---: | ---: | ---: | ---: | ---: |
| Blaxel | 0.36 s | 0.40 s | 0.41 s | 100% | 60.21 s |
| Daytona | 0.56 s | 0.74 s | 0.77 s | 100% | 81.25 s |
| Modal | 0.64 s | 0.81 s | 0.86 s | 100% | 47.40 s |
| E2B | 1.11 s | 1.40 s | 1.53 s | 100% | 91.72 s |

[ComputeSDK Burst TTI](https://www.computesdk.com/benchmarks/sandboxes/burst-tti) ·
[ComputeSDK DAX](https://www.computesdk.com/benchmarks/sandboxes/dax) ·
[Daytona DAX environment](https://www.computesdk.com/benchmarks/sandboxes/dax/daytona) ·
[Modal DAX environment](https://www.computesdk.com/benchmarks/sandboxes/dax/modal)

## Burst transport and request spans

| Runtime host | Paused pool | Adopted / restored in request | Frontend ALPN | TLS connections | TLS connections shared by create and exec | Upstream sockets | Reused upstream requests |
| --- | ---: | ---: | --- | ---: | ---: | ---: | ---: |
| m5n.metal | 100 | 100 / 0 | h2 (200) | 1 | 1 | 100 | 100/200 |
| r7iz.metal-16xl | 100 | 100 / 0 | h2 (200) | 1 | 1 | 100 | 100/200 |

The runner used the released Node client pool. The proxy recorded the negotiated TLS
protocol for each request and forwarded both operations over HTTP/1.1 upstream. Reuse
counts cover the 200 successful create and first-exec requests per host. An upstream
request counted as reused when Paperplanes recorded an ordinal greater than one on the
same socket.

Spans report p50 / p95 in milliseconds across all attempts. Nested spans overlap. The
runner pre-send span starts at the adapter invocation and ends at Undici's `sendHeaders`
event.

| Span | m5n.metal | r7iz.metal-16xl |
| --- | ---: | ---: |
| Runner create pre-send | 41.34 / 43.67 | 37.90 / 40.35 |
| Runner exec pre-send | 0.25 / 0.41 | 0.26 / 0.39 |
| Create HTTP decode | 1.87 / 4.00 | 0.54 / 1.06 |
| Admission | 8.54 / 9.88 | 5.04 / 8.87 |
| Admission commit | 3.46 / 3.67 | 1.38 / 1.59 |
| Node create RPC | 276.58 / 321.31 | 141.30 / 193.64 |
| Node worker wait | 0.26 / 0.61 | 0.26 / 1.96 |
| Jailer | — | — |
| Warm lookup | 0.26 / 1.35 | 0.09 / 0.89 |
| Adopt paused clone | 0.00 / 0.00 | 0.00 / 0.00 |
| Clone init | 20.98 / 26.91 | 19.09 / 26.58 |
| Clone warmup | 225.23 / 272.99 | 105.81 / 144.50 |
| API create response ready | 306.06 / 353.03 | 155.32 / 209.32 |
| Exec HTTP decode | 0.03 / 0.24 | 0.02 / 0.10 |
| Exec Node RPC to headers | 20.50 / 46.39 | 17.14 / 26.11 |
| Exec VSock RPC | 12.95 / 22.74 | 11.24 / 15.01 |
| Exec child runtime | 10.41 / 12.53 | 6.24 / 10.48 |
| API exec response ready | 21.10 / 46.66 | 17.66 / 26.75 |
| Runner create send to headers | 324.25 / 399.79 | 178.41 / 240.91 |
| Runner exec send to headers | 38.61 / 60.23 | 28.66 / 44.17 |
| Runner exec response read | 0.18 / 0.32 | 0.15 / 0.28 |

The pool census recorded paused Firecracker VMs before the run. A pool adoption records
that an existing VM was claimed. The zero-duration adoption event is a marker. Warm lookup
and clone initialization have separate timers. Jailer setup ran during pool preparation.

- m5n.metal had 0/100 full TTI samples in the 1.24 to 1.27 s round 2 band. Its slowest
  untrimmed TTI was 0.528 s.
- r7iz.metal-16xl had 0/100 full TTI samples in the 1.24 to 1.27 s round 2 band. Its
  slowest untrimmed TTI was 0.336 s.

The table compares the ten slowest m5n samples by joined create and first-exec interval
with the other ninety. Clone warmup accounts for most of the measured create path on both
hosts and is the largest measured difference between the m5n cohorts.

| m5n span, p50 in ms | Faster 90 | Slowest 10 |
| --- | ---: | ---: |
| Runner create pre-send | 41.4 | 41.0 |
| Clone warmup | 200.2 | 267.0 |
| Exec Node RPC to headers | 20.1 | 20.6 |
| Exec Node guest operation | 14.8 | 12.6 |
| Exec VSock RPC | 14.1 | 12.3 |
| Exec child runtime | 10.4 | 8.3 |

For the faster and slower cohorts, respectively, the median guest-operation time outside
the VSock RPC was 0.2 and 0.3 ms. The median API-to-Node RPC remainder after its Node
worker wait and guest operation was 5.1 and 8.0 ms. These spans measure the intervals at
the request level.

## DAX with default and weighted Sync

Both settings used a cold sandbox with 8 vCPU, 16 GiB RAM and 20 GiB disk. The default
budget was 500 MiB/s per node at a density of four. The second run enabled the documented
opt-in operator setting `PP_NODE_DISK_MAX_WEIGHT_VCPUS=8` on the entire node, followed by
a service restart. The profile stayed the same. Both configurations give this 8-vCPU
sandbox the same nominal bandwidth share. Firecracker drive attachments confirmed Sync on
each diagnostic guest.

[Disk budget configuration](../install.md)

| Official phase | m5n default | m5n weighted | r7iz default | r7iz weighted |
| --- | ---: | ---: | ---: | ---: |
| Prepare | 3.066 s | 3.007 s | 2.069 s | 2.081 s |
| Cache clear | 0.201 s | 0.050 s | 0.053 s | 0.028 s |
| Bun download | 0.527 s | 0.378 s | 0.491 s | 0.414 s |
| Bun unpack | 0.776 s | 0.756 s | 0.624 s | 0.625 s |
| Git clone | 3.654 s | 3.332 s | 2.728 s | 2.392 s |
| Dependency install | 30.051 s | 30.137 s | 30.376 s | 35.622 s |
| Typecheck | 48.293 s | 50.920 s | 27.086 s | 26.279 s |
| Total | 96.364 s | 98.644 s | 69.892 s | 74.759 s |

Separate diagnostic guests split Git initialization, fetch and checkout. The probes used
the sandbox's unconfigured Git identity and captured the guest hostname lookup. The
timings below are diagnostic exec wall times.

| Runtime and budget | Git identity / hostname exec | Git lookup only | Fetch | Checkout | Official clone reduction from round 3 default Sync |
| --- | ---: | ---: | ---: | ---: | ---: |
| m5n.metal, default | 0.030 s | 2.2 ms (exit 128) | 2.721 s | 0.696 s | 19.729 s |
| m5n.metal, weighted | 0.032 s | 3.0 ms (exit 128) | 2.494 s | 0.697 s | 20.051 s |
| r7iz.metal-16xl, default | 0.019 s | 1.4 ms (exit 128) | 1.986 s | 0.486 s | 19.733 s |
| r7iz.metal-16xl, weighted | 0.018 s | 1.5 ms (exit 128) | 1.959 s | 0.494 s | 20.069 s |

The comparison below uses the default Sync runs for the round 2 targets.

| Runtime host | Burst target | DAX target |
| --- | --- | --- |
| m5n.metal | 0.500 s p50 (met) | 80 s (missed) |
| r7iz.metal-16xl | 0.500 s p50 (met) | 60 s (missed) |

Round 3 measured a 20.070 s identity lookup while Git was resolving the sandbox hostname.
The alpha.8 diagnostics resolved the hostname locally via 127.0.1.1. The strict Git
identity probe returned immediately with an unconfigured email, while the benchmark
checkout completed. The raw diagnostics include Git Trace2, phase-local reclaim,
throttling and I/O counters, effective drive limits and mount flags.

[Round 3 hostname control](compute-sdk-metal-2026-12-03-r3/raw/git-ident-control.json)

The separate diagnostics recorded these typecheck counters. One run per configuration
gives an observed delta only.

| Runtime and budget | Typecheck diagnostic exit | Guest direct reclaim (pages) | Host direct reclaim (pages) | Host memory.high events | Host CPU throttled (ms) | Host I/O stall (ms) | Guest block writes (MiB) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| m5n.metal, default | 0 | 631681 | 0 | 0 | 1.6 | 22.6 | 1302.4 |
| m5n.metal, weighted | 0 | 0 | 0 | 0 | 3.7 | 33.3 | 1440.5 |
| r7iz.metal-16xl, default | 1 | unavailable | 0 | 0 | 0.0 | 22.0 | 1300.6 |
| r7iz.metal-16xl, weighted | 0 | 241683 | 0 | 0 | 0.0 | 16.3 | 1328.7 |

The standalone diagnostic failed in r7iz.metal-16xl default typecheck. Its compiler
received SIGKILL. Host cgroup counters recorded no VMM memory-limit events during the
failed phase. Every official DAX run completed seven phases. The raw diagnostic records
preserve the failed phase and its available counters.

Both settings applied 125 MiB/s sustained per sandbox and a 64 MiB one-time burst. The
operator setting changes the allocation to smaller guests. This 8-vCPU workload exercises
the same limit in both runs.

## Raw results

| Runtime host | Burst timings and reuse | DAX default Sync | DAX weighted Sync |
| --- | --- | --- | --- |
| m5n.metal | [100 attempts and spans](compute-sdk-metal-2026-12-03-r4/raw/m5n-burst.json.gz) | [Official phases and diagnostics](compute-sdk-metal-2026-12-03-r4/raw/m5n-dax-default.json.gz) | [Official phases and diagnostics](compute-sdk-metal-2026-12-03-r4/raw/m5n-dax-weighted.json.gz) |
| r7iz.metal-16xl | [100 attempts and spans](compute-sdk-metal-2026-12-03-r4/raw/r7iz-burst.json.gz) | [Official phases and diagnostics](compute-sdk-metal-2026-12-03-r4/raw/r7iz-dax-default.json.gz) | [Official phases and diagnostics](compute-sdk-metal-2026-12-03-r4/raw/r7iz-dax-weighted.json.gz) |

## Method and reproduction

Each Ubuntu 24.04 bare-metal host ran Firecracker on an encrypted 640 GiB gp3 XFS volume
with reflinks, 6,000 provisioned IOPS and 500 MiB/s provisioned throughput. Each used its
own t3.medium runner in the same Availability Zone in us-east-2. The m5n host used Spot
capacity and the r7iz host used on-demand capacity. The runner connected through the
host's private HTTPS endpoint and trusted the endpoint certificate. The public installer
supplied the runtime, guest and kernel from the verified alpha.8 release.

```sh
mkdir bench-profiles
cp profiles/*.json bench-profiles/
jq '.id="agent-burst" | .resources.vcpu=2 | .resources.memory_mb=2048 |
    .admission.max_per_node=100' profiles/agent.json > bench-profiles/agent-burst.json
sudo bash install/install.sh --release v0.1.0-alpha.8 \
  --token-config "$token_dir/runtime-tokens.json" \
  --profiles-dir "$PWD/bench-profiles" --max-sandboxes 100
```

Configure NGINX with `listen 8443 ssl http2` on the private TLS endpoint. Set
`proxy_http_version 1.1` and clear the forwarded `Connection` header. Use `keepalive 128`
for the upstream pool and `proxy_read_timeout 615s` for DAX. Pin ComputeSDK to
`5cf32d05b39e97a15072cf1b546dba7117d84a85` and use the released
`bench/computesdk/paperplanes.ts` adapter and `clients/node` package with Node 24.23.0 and
pnpm 10.33.0. Point `PP_BENCH_URL` at that endpoint and set `NODE_EXTRA_CA_CERTS` to the
trusted certificate. Set `PP_BENCH_OPERATE_TOKEN` and `PP_BENCH_ADMIN_TOKEN` from the
scoped tokens used by the installer.

The Burst profile uses 2 vCPU, 2 GiB RAM and 4 GiB disk. Before the run, verify 100 paused
clones and zero active sandboxes. Set
`RUST_LOG=info,pp_create=debug,pp_exec=debug,pp_http=debug,pp_exec_stats=off` on the node
and API server for Burst. The explicit `off` overrides the `pp_exec` prefix. Check that
the journal contains zero exec counter samples. Use `pp_exec_stats=debug` on the node for
DAX diagnostics.

```sh
# Runner
PP_BENCH_PROFILE=agent-burst PP_BENCH_TRACE_HTTP=1 \
  pnpm exec tsx packages/benchsdk-runner/dist/bin.js run \
  benchmarks/sandbox/tti.bench.ts --provider paperplanes \
  --iterations 100 --concurrency 100 --no-ingest

# Runtime host after Burst cleanup
sudo bash bench/computesdk/prepare-dax-profile.sh -r4
sudo systemctl restart paperplanes-node paperplanes-server

# Runner, first with the default disk budget
PP_BENCH_PROFILE=agent-dax-r4 \
  pnpm exec tsx packages/benchsdk-runner/dist/bin.js run \
  benchmarks/sandbox/dax.bench.ts --provider paperplanes \
  --iterations 1 --concurrency 1 --no-ingest

# Runtime host for the second Sync run
printf '[Service]\nEnvironment=PP_NODE_DISK_MAX_WEIGHT_VCPUS=8\n' | \
  sudo tee /etc/systemd/system/paperplanes-node.service.d/disk-weight.conf
sudo systemctl daemon-reload
sudo systemctl restart paperplanes-node paperplanes-server
```

Repeat the same runner command after enabling vCPU weighting. Save each upstream result
before the next run. DAX uses Bun 1.3.14 and OpenCode commit
`08fb47373509ba64b13441061314eeacf4264f51`. Separate diagnostic runs use the pinned DAX
phase commands and collect guest and host counters plus a Git identity lookup. The
official guest command stays unchanged.

[Public install guide](../install.md) · [ComputeSDK harness guide](../../bench/computesdk/README.md) ·
[Pinned DAX script](https://github.com/computesdk/benchmarks/blob/5cf32d05b39e97a15072cf1b546dba7117d84a85/benchmarks/scripts/dax-benchmark.sh)

## AWS teardown

The preflight at `2026-12-03T14:44:51Z` and the final inventory at `2026-12-03T15:58:04Z`
both found zero active instances, EBS volumes and ENIs in us-east-1, us-east-2 and
us-west-2. The inventory between Burst passes also returned zero. All four owner-tagged
host/runner pairs and their dependent resources were removed. The inventories also found
zero non-default VPCs, key pairs, launch templates and Elastic IPs, and zero
benchmark-tagged subnets, gateways, route tables, security groups and rules, ACLs, active
Spot requests and fleets.

[Before inventory](compute-sdk-metal-2026-12-03-r4/raw/aws-before.json) · [Between passes](compute-sdk-metal-2026-12-03-r4/raw/aws-between.json) · [Final inventory](compute-sdk-metal-2026-12-03-r4/raw/aws-after.json)
