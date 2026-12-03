# ComputeSDK validation on AWS bare metal, round 3

**Status: waiting for AWS sign-in.** GitHub published and attested
`v0.1.0-alpha.6`. The `baselayer` AWS session expired before provisioning,
so the round 3 measurements are pending.

## Release verification

The standard tag-triggered release workflow built commit
`4cdff820b08ab21b36fd0a651d5eb0cad2107bdf` after PRs #26, #27 and #28
merged. GitHub CLI verified the SLSA provenance of all five public
assets against that commit, the exact tag ref and the release workflow,
with self-hosted builders disallowed. The four payload digests matched
`SHA256SUMS` and the release asset metadata. The compressed root filesystem
was streamed through the verifier.

[Release](https://github.com/Lasdw6/Paperplanes/releases/tag/v0.1.0-alpha.6) ·
[Workflow run](https://github.com/Lasdw6/Paperplanes/actions/runs/47052178130) ·
[Verified asset digests and provenance](compute-sdk-metal-2026-12-03-r3/raw/release-verification.json)

## Benchmark comparison

| Run | Runtime host | Burst success | Burst p50 | Burst p95 | Burst p99 | DAX Sync | DAX Async |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Baseline, alpha.3 | m5n.metal | 100/100 | 2.018 s | 4.428 s | 5.308 s | 214.740 s | — |
| Round 2, alpha.5 | m5n.metal | 100/100 | 0.848 s | 1.259 s | 1.261 s | 115.923 s | — |
| Round 2, alpha.5 | r7iz.metal-16xl | 100/100 | 0.799 s | 0.878 s | 0.891 s | 84.243 s | — |
| Round 3, alpha.6 | m5n.metal | Pending | — | — | — | — | — |
| Round 3, alpha.6 | r7iz.metal-16xl | Pending | — | — | — | — | — |

Burst covers sandbox create and the first successful `node -v`. The
table uses ComputeSDK percentiles computed after trimming 5% from each
tail. The round 3 acceptance criteria are 100/100 and a Burst median
below 0.5 s on each host, with DAX below 80 s on m5n and 60 s on r7iz.

[Baseline](compute-sdk-metal-2026-12-02.md) ·
[Round 2 and its raw results](compute-sdk-metal-2026-12-03-r2.md)

### Round 2 Burst tail

The round 2 raw samples include 21 of 100 final m5n attempts in the
1.240–1.270 s range. The initial alpha.4 m5n run had 24 of 100 in the
same range. The final r7iz run had zero. The published round 2 timings
give aggregate server spans. Assigning the delay to a specific phase
requires per-sandbox correlation with runner and proxy timing.

[Initial m5n samples](compute-sdk-metal-2026-12-03-r2/raw/alpha4-m5n.json) ·
[Final m5n samples](compute-sdk-metal-2026-12-03-r2/raw/alpha5-m5n.json) ·
[Final r7iz samples](compute-sdk-metal-2026-12-03-r2/raw/alpha5-r7iz.json)

### Published ComputeSDK reference

These selected results are from the November 27, 2026 weekly run.
Providers used different images, hardware, networking and runner paths.
Paperplanes uses a dedicated same-zone runner and a separate private
HTTPS endpoint. Daytona may run DAX at 4 CPU and 8 GiB because of plan
limits. Its published environment describes host CPU and memory rather
than confirming the sandbox allocation. Modal's published DAX environment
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

## Reproduction

Use Ubuntu 24.04 on each bare-metal host in us-east-2c, with an encrypted
640 GiB gp3 sandbox volume at 6,000 IOPS and 500 MiB/s. Mount the volume
as XFS with reflink enabled. Give each metal host a separate same-zone
t3.medium runner and use certificate-verified private HTTPS. Follow
round 2's token and runner setup. Check out the release tag on the
runtime host and compare the installed binary SHA-256 with the release
audit.

```sh
mkdir bench-profiles
cp profiles/*.json bench-profiles/
jq '.id="agent-burst" | .resources.vcpu=2 | .resources.memory_mb=2048 |
    .admission.max_per_node=100' profiles/agent.json > bench-profiles/agent-burst.json
sudo bash install/install.sh --release v0.1.0-alpha.6 \
  --token-config "$token_dir/runtime-tokens.json" \
  --profiles-dir "$PWD/bench-profiles" --max-sandboxes 100
```

Use Node 24.23.0, pnpm 10.33.0 and ComputeSDK commit
`5cf32d05b39e97a15072cf1b546dba7117d84a85`. Before Burst, confirm
100 paused Burst clones and zero active sandboxes. Enable
`RUST_LOG=info,pp_create=debug,pp_exec=debug,pp_http=debug,pp_exec_stats=debug`
on the node and server.

```sh
# Runner
PP_BENCH_PROFILE=agent-burst PP_BENCH_TRACE_HTTP=1 \
  pnpm exec tsx packages/benchsdk-runner/dist/bin.js run \
  benchmarks/sandbox/tti.bench.ts --provider paperplanes \
  --iterations 100 --concurrency 100 --no-ingest

# Runtime host, after Burst cleanup
sudo bash bench/computesdk/prepare-dax-profile.sh -r3
sudo systemctl restart paperplanes-node paperplanes-server

# Runner, once per active engine
PP_BENCH_PROFILE=agent-dax-r3 pnpm exec tsx packages/benchsdk-runner/dist/bin.js run \
  benchmarks/sandbox/dax.bench.ts --provider paperplanes \
  --iterations 1 --concurrency 1 --no-ingest
```

Run Sync first. For Async, set `PP_NODE_DISK_IO_ENGINE=Async` on the node,
restart the node and server, and confirm the effective engine on each
attached drive before interpreting the comparison. Both runs use a
fresh 8 vCPU, 16 GiB RAM, 20 GiB disk guest, Bun 1.3.14 and OpenCode
commit `08fb47373509ba64b13441061314eeacf4264f51`. Preserve each
`latest.json` before rerunning the harness.

Join Burst traces by sandbox ID and report p50 and p95 for HTTP
decode, admission, node RPC, jailer, warm lookup and adoption, clone
initialization, first exec and response. Count request-time
`snapshot_load` separately from adoption. Pool preparation runs before
the benchmark. Use separate fresh diagnostic guests for DAX and run
the seven pinned phases as separate execs. Collect guest direct
reclaim, block and Ethernet deltas, and host CPU throttling,
`memory.high`, direct reclaim and I/O pressure for each phase.

[Public install guide](../install.md) ·
[ComputeSDK harness guide](../../bench/computesdk/README.md) ·
[Pinned DAX script](https://github.com/computesdk/benchmarks/blob/5cf32d05b39e97a15072cf1b546dba7117d84a85/benchmarks/scripts/dax-benchmark.sh)

## AWS teardown

The initial STS request failed because the `baselayer` session expired.
This attempt reached neither provisioning nor teardown. Regional
inventory in us-east-1, us-east-2 and us-west-2 is pending.
