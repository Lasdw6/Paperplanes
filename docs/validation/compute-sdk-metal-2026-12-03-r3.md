# ComputeSDK validation on AWS bare metal, round 3

Both prereleases completed 100/100 concurrent Burst attempts on both
hosts. Each run began with 100 paused clones and adopted them all.
`alpha.6` regressed to medians of 2.129 s on m5n and
2.006 s on r7iz because the shipped warmup read the
Node binary in every clone. The warmup fix reduced the medians to
0.544 s on m5n and 0.553 s on r7iz.
Both missed the 0.500 s Burst target. The DAX totals exceeded the 80 s
m5n and 60 s r7iz targets. Keep Sync as the default. Async's effect
varied by host and release, with one official run per engine in each case.

[Warmup fix](https://github.com/Lasdw6/Paperplanes/pull/31)

## Release verification

The normal release workflow built and published both prereleases after
the prerequisite changes landed on main. GitHub CLI verified the SLSA
provenance of all five assets per release against the exact commit, tag
ref and release workflow, with self-hosted runners disallowed.
The four payloads matched the checksums and release metadata.
The installed Paperplanes binary on both hosts matched the corresponding
verified digest for each release.

[alpha.6 release](https://github.com/Lasdw6/Paperplanes/releases/tag/v0.1.0-alpha.6) ·
[alpha.6 attestation verification](compute-sdk-metal-2026-12-03-r3/raw/release-verification.json) ·
[alpha.7 release](https://github.com/Lasdw6/Paperplanes/releases/tag/v0.1.0-alpha.7) ·
[alpha.7 attestation verification](compute-sdk-metal-2026-12-03-r3/raw/alpha7-release-verification.json) ·
[Host, runner and installed binary details](compute-sdk-metal-2026-12-03-r3/raw/environment.json)

## Benchmark comparison

| Run | Runtime host | Burst success | Burst p50 | Burst p95 | Burst p99 | DAX Sync | DAX Async |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Baseline, alpha.3 | m5n.metal | 100/100 | 2.018 s | 4.428 s | 5.308 s | 214.740 s | — |
| Round 2, alpha.5 | m5n.metal | 100/100 | 0.848 s | 1.259 s | 1.261 s | 115.923 s | — |
| Round 2, alpha.5 | r7iz.metal-16xl | 100/100 | 0.799 s | 0.878 s | 0.891 s | 84.243 s | — |
| Round 3, alpha.6 | m5n.metal | 100/100 | 2.129 s | 2.309 s | 2.320 s | 120.292 s | 117.083 s |
| Round 3, alpha.6 | r7iz.metal-16xl | 100/100 | 2.006 s | 2.045 s | 2.048 s | 85.084 s | 84.011 s |
| Round 3 rerun, alpha.7 | m5n.metal | 100/100 | 0.544 s | 0.718 s | 0.720 s | 115.480 s | 123.856 s |
| Round 3 rerun, alpha.7 | r7iz.metal-16xl | 100/100 | 0.553 s | 0.580 s | 0.598 s | 84.995 s | 84.291 s |

Burst covers create through the first successful `node -v`. The table
uses ComputeSDK percentiles after trimming the fastest and slowest 5%.
The compressed raw Burst records include all 100 samples, untrimmed
percentiles, pool census, timing events and TCP counter deltas.
DAX is the total of the upstream guest workload, with create and destroy
outside that timer.

[Baseline](compute-sdk-metal-2026-12-02.md) · [Round 2](compute-sdk-metal-2026-12-03-r2.md)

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

## Burst critical path

Entries show p50 / p95 in milliseconds. Each row uses its own sample
distribution. Nested stages overlap. Warm lookup includes pool
adoption. Jailer spawn and snapshot restore ran during pool preparation,
before the timed requests. All four runs in the table served 100% of
creates from the pool, with 0% request-time restores. A pre-run census
queried the matching Firecracker sockets for the `Paused` state.
Every clone initialized on its first protocol 4 RPC, which reseeds
guest entropy, assigns its identity and synchronizes its clock.

| Phase | m5n.metal alpha.6 | r7iz.metal-16xl alpha.6 | m5n.metal alpha.7 | r7iz.metal-16xl alpha.7 |
| --- | ---: | ---: | ---: | ---: |
| HTTP create decode | 0.018 / 0.052 | 0.014 / 0.040 | 0.022 / 0.042 | 0.013 / 0.025 |
| Admission | 5.547 / 7.162 | 5.694 / 7.180 | 5.959 / 8.793 | 5.763 / 7.868 |
| Wait for SQLite writer | 2.071 / 3.278 | 2.104 / 3.366 | 1.966 / 3.416 | 2.055 / 3.373 |
| SQLite commit | 3.211 / 4.050 | 3.378 / 3.788 | 3.404 / 5.160 | 3.464 / 3.762 |
| Create node RPC | 1810.284 / 1963.340 | 1711.543 / 1742.975 | 178.656 / 289.573 | 73.634 / 90.045 |
| Jailer spawn during create | — | — | — | — |
| Warm lookup and adoption | 0.065 / 0.270 | 0.039 / 0.104 | 0.061 / 0.147 | 0.031 / 0.095 |
| Resume paused clone | 0.431 / 1.794 | 0.448 / 4.196 | 0.472 / 2.175 | 0.360 / 2.693 |
| Clone init | 12.572 / 17.368 | 7.860 / 13.454 | 11.581 / 14.684 | 7.451 / 11.609 |
| Post-init guest readiness | 1790.631 / 1929.412 | 1698.020 / 1724.861 | 158.055 / 275.312 | 61.387 / 78.652 |
| Configured warmup | — | — | 154.458 / 268.973 | 61.018 / 78.559 |
| Apply clone egress | — | — | 0.001 / 0.031 | 0.000 / 0.000 |
| API create response ready | 1821.486 / 1974.603 | 1723.277 / 1753.943 | 190.805 / 301.181 | 83.584 / 101.158 |
| First exec API | 29.736 / 145.012 | 10.098 / 16.896 | 117.285 / 195.489 | 8.047 / 9.717 |
| First exec guest child | 8.334 / 10.454 | 6.215 / 6.238 | 10.436 / 16.681 | 6.231 / 6.264 |
| Hand create body to HTTP | 0.039 / 0.069 | 0.029 / 0.042 | 0.049 / 0.159 | 0.029 / 0.115 |
| Hand exec body to HTTP | 0.036 / 0.067 | 0.025 / 0.038 | 0.041 / 0.084 | 0.022 / 0.032 |
| Runner create before socket send | 149.836 / 185.663 | 157.457 / 189.205 | 154.632 / 191.369 | 166.400 / 196.206 |
| Runner exec before socket send | 29.455 / 86.758 | 16.296 / 70.408 | 3.724 / 20.856 | 133.813 / 213.502 |
| Runner create response body read | 0.125 / 0.558 | 0.122 / 0.442 | 0.124 / 0.261 | 0.144 / 0.405 |
| Runner exec response body read | 0.095 / 0.217 | 0.092 / 0.195 | 0.103 / 0.183 | 0.084 / 0.169 |
| Runner elapsed outside both API handlers | 239.176 / 338.604 | 237.444 / 276.376 | 174.258 / 208.362 | 440.606 / 480.839 |

On `alpha.6`, post-init guest readiness took
1790.631 / 1929.412 ms on m5n and
1698.020 / 1724.861 ms on r7iz.
The Burst profile uses an empty egress allowlist and the egress apply path
returns immediately for it. The default warmup ran `node -v` followed
by a full read of the Node executable in every clone. Removing that read
on `alpha.7` brought median warmup to
154.5 ms on m5n and
61.0 ms on r7iz.
The sandbox sizes, runner software, and per-clone initialization stayed
the same. Custom warmup arrays still run after initialization with egress
blocked.

On `alpha.7`, 99 r7iz first execs opened a new connection with a resumed
TLS session. On m5n, 10 opened a new connection.
The runner's pre-send span includes socket assignment, connection setup
and scheduling. It was a larger contributor on r7iz, where the API
handled most first execs in about 8 ms. On m5n, clone warmup and time
inside the first exec API accounted for more of the median.
The proxy's timer begins when it receives the HTTP request, after the
TLS handshake.

### Effect of exec counter sampling

The `alpha.6` and initial `alpha.7` Burst runs sampled cgroup counters
on every exec. The final Burst rows use the same release and profile with
that sampling disabled, as in round 2, while retaining the HTTP,
admission, node and guest timing spans. The counter-enabled medians were
0.567 s on m5n and
0.544 s on r7iz.
The cgroup sampler reads per-VM counters and scans VMM threads before
and after each exec. DAX diagnostics retain that sampling.

[Counter-enabled m5n](compute-sdk-metal-2026-12-03-r3/raw/alpha7-m5n-burst.json.gz) · [Counter-enabled r7iz](compute-sdk-metal-2026-12-03-r3/raw/alpha7-r7iz-burst.json.gz)

### The 1.26-second cluster

In the original round 2 samples, 24 of 100 alpha.4 m5n attempts and
21 of 100 alpha.5 m5n attempts fell between 1.240 and 1.270 s.
The alpha.5 r7iz run had zero. The published round 2 aggregate spans
cannot link those slow attempts to a particular stage.

The same band contained 0
of the 400 round 3 attempts in the comparison table. The `alpha.6`
post-init warmup produced
a new, slower concentration on both hosts. On `alpha.7`, timing
shifted back toward the runner and private HTTPS path. The round 3 TCP
counters showed zero SYN retransmits and zero listen drops on both
sides of these bursts.

A separate replay of the original `alpha.5` release on m5n
completed 100/100 and reproduced a two-group distribution. There were
23 attempts above 1.1 s, with a gap from
0.970 to 1.194 s and only 2 attempts in the
old 1.240–1.270 s band. The slowest ten traced requests took
439.1 ms at the median from
API exec admission to guest RPC start, compared with
101.9 ms for the other 90.
The guest RPC itself was about 21 ms in both groups. The slow group
also waited about 94 ms longer for SQLite admission and 104 ms longer
in host admission. The largest difference was the pre-guest portion
of the first exec, after the API had admitted it. The `alpha.5` spans
cannot distinguish a delay opening the node socket from node scheduling
or VMM lookup.

[Round 2 m5n samples](compute-sdk-metal-2026-12-03-r2/raw/alpha5-m5n.json) ·
[Round 2 replay traces](compute-sdk-metal-2026-12-03-r3/raw/alpha5-m5n-burst-replay.json.gz)

## DAX by engine

The upstream run used one fresh 8 vCPU, 16 GiB RAM, 20 GiB disk
sandbox at concurrency one for each engine. Firecracker reported
the requested engine on the DAX root drive in every case. The Sync
run preceded Async on the same host. The cold DAX image used a single
writable ext4 root mounted with `relatime`. The warm overlay's
`noatime` setting did not apply to this image. The guest used
`mq-deadline` with 256 requests and writeback caching. The drive's
125 MiB/s bandwidth budget and 64 MiB one-time burst applied with both
engines.

| Host and release | Engine | Prepare | Cache clear | Bun download | Bun unpack | Clone | Install | Typecheck | Total |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| m5n.metal alpha.6 | Sync | 3.367 s | 0.075 s | 0.512 s | 0.771 s | 23.217 s | 28.925 s | 53.002 s | 120.292 s |
| m5n.metal alpha.6 | Async | 3.133 s | 0.075 s | 0.451 s | 0.779 s | 23.442 s | 28.004 s | 51.101 s | 117.083 s |
| r7iz.metal-16xl alpha.6 | Sync | 2.051 s | 0.054 s | 0.537 s | 0.625 s | 22.465 s | 26.549 s | 26.198 s | 85.084 s |
| r7iz.metal-16xl alpha.6 | Async | 1.915 s | 0.051 s | 0.239 s | 0.627 s | 22.604 s | 25.679 s | 26.077 s | 84.011 s |
| m5n.metal alpha.7 | Sync | 3.162 s | 0.071 s | 0.567 s | 0.751 s | 23.383 s | 29.131 s | 47.581 s | 115.480 s |
| m5n.metal alpha.7 | Async | 2.829 s | 0.074 s | 0.466 s | 0.762 s | 23.435 s | 37.641 s | 48.064 s | 123.856 s |
| r7iz.metal-16xl alpha.7 | Sync | 2.043 s | 0.056 s | 0.408 s | 0.623 s | 22.461 s | 25.980 s | 26.597 s | 84.995 s |
| r7iz.metal-16xl alpha.7 | Async | 1.905 s | 0.057 s | 0.268 s | 0.626 s | 22.479 s | 25.568 s | 26.542 s | 84.291 s |

### Per-phase resource counters

These are separate diagnostic sandboxes on `alpha.7`. Apt update
and install are combined under Prepare. Git init, fetch and checkout
are combined under Clone. The diagnostic disk walk runs separately.
The guest counters measure logical block completions and sectors.
Host I/O pressure counts cgroup stall time. Counter deltas may include
background writeback from earlier phases. The guest kernel does not expose
`/proc/pressure` on these images, so pressure comes from the host.

| Host | Engine | Phase | Guest s | CPU throttle ms | memory.high | Direct scan host / guest pages | Guest R/W ops | Guest R/W MiB | Host I/O stall ms |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| m5n.metal | Sync | Prepare | 3.049 | 0.00 | 0 | 0 / 0 | 7,491 | 28.3 / 27.3 | 153.14 |
| m5n.metal | Sync | Cache clear | 0.210 | 0.00 | 0 | 0 / 0 | 762 | 1.8 / 19.1 | 23.47 |
| m5n.metal | Sync | Bun download | 0.424 | 0.00 | 0 | 0 / 0 | 2,935 | 13.7 / 2.0 | 34.74 |
| m5n.metal | Sync | Bun unpack | 0.789 | 0.00 | 0 | 0 / 0 | 1,623 | 0.3 / 6.0 | 0.05 |
| m5n.metal | Sync | Clone | 23.330 | 0.00 | 0 | 0 / 0 | 56,034 | 10.4 / 241.3 | 156.89 |
| m5n.metal | Sync | Install | 29.025 | 0.00 | 0 | 0 / 0 | 319,611 | 145.7 / 2287.8 | 409.07 |
| m5n.metal | Sync | Typecheck | 51.056 | 3.58 | 0 | 0 / 134066 | 103,170 | 0.8 / 1348.9 | 19.61 |
| m5n.metal | Async | Prepare | 2.932 | 0.00 | 0 | 0 / 0 | 19,277 | 28.3 / 73.3 | 7.70 |
| m5n.metal | Async | Cache clear | 0.251 | 0.00 | 0 | 0 / 0 | 1,806 | 1.9 / 23.1 | 43.30 |
| m5n.metal | Async | Bun download | 0.344 | 0.00 | 0 | 0 / 0 | 3,962 | 13.7 / 8.0 | 0.00 |
| m5n.metal | Async | Bun unpack | 0.796 | 0.00 | 0 | 0 / 0 | 4,181 | 0.3 / 16.0 | 0.00 |
| m5n.metal | Async | Clone | 23.491 | 0.00 | 0 | 0 / 0 | 40,650 | 10.4 / 179.3 | 80.77 |
| m5n.metal | Async | Install | 27.924 | 0.00 | 0 | 0 / 0 | 304,257 | 145.7 / 2223.1 | 85.60 |
| m5n.metal | Async | Typecheck | 50.286 | 3.78 | 0 | 0 / 449734 | 113,533 | 31.2 / 1354.6 | 16.10 |
| r7iz.metal-16xl | Sync | Prepare | 2.061 | 0.00 | 0 | 0 / 0 | 10,723 | 28.3 / 39.0 | 86.89 |
| r7iz.metal-16xl | Sync | Cache clear | 0.240 | 0.00 | 0 | 0 / 0 | 1,334 | 1.9 / 21.3 | 86.73 |
| r7iz.metal-16xl | Sync | Bun download | 0.272 | 0.00 | 0 | 0 / 0 | 2,601 | 13.7 / 4.0 | 28.92 |
| r7iz.metal-16xl | Sync | Bun unpack | 0.641 | 0.00 | 0 | 0 / 0 | 2,133 | 0.3 / 8.0 | 0.09 |
| r7iz.metal-16xl | Sync | Clone | 22.519 | 0.00 | 0 | 0 / 0 | 60,861 | 10.4 / 261.3 | 231.03 |
| r7iz.metal-16xl | Sync | Install | 26.252 | 2.90 | 0 | 0 / 0 | 281,871 | 145.3 / 2272.7 | 707.94 |
| r7iz.metal-16xl | Sync | Typecheck | 27.141 | 0.00 | 0 | 0 / 152276 | 104,768 | 6.5 / 1282.6 | 18.05 |
| r7iz.metal-16xl | Async | Prepare | 1.905 | 0.00 | 0 | 0 / 0 | 3,720 | 28.3 / 11.0 | 0.53 |
| r7iz.metal-16xl | Async | Cache clear | 0.049 | 0.00 | 0 | 0 / 0 | 768 | 1.9 / 19.3 | 11.76 |
| r7iz.metal-16xl | Async | Bun download | 0.374 | 0.00 | 0 | 0 / 0 | 2,886 | 13.7 / 4.0 | 0.00 |
| r7iz.metal-16xl | Async | Bun unpack | 0.633 | 0.00 | 0 | 0 / 0 | 1,111 | 0.3 / 4.0 | 0.00 |
| r7iz.metal-16xl | Async | Clone | 22.397 | 0.00 | 0 | 0 / 0 | 62,595 | 10.4 / 267.3 | 117.29 |
| r7iz.metal-16xl | Async | Install | 26.155 | 0.72 | 0 | 0 / 0 | 275,361 | 145.2 / 2326.1 | 119.63 |
| r7iz.metal-16xl | Async | Typecheck | 27.037 | 0.58 | 0 | 0 / 326599 | 130,603 | 13.8 / 1312.0 | 14.97 |

### Where the DAX time goes

Git's r7iz Sync trace closed the index-write region at 0.477 s
and exited at 20.498 s. The disk walk took 25 ms. Checkout updates
the HEAD reflog after writing the index. Git looks up a committer
identity for the reflog and falls back to resolving the sandbox
hostname when it has no configured email. In a separate fresh DAX
sandbox, that identity lookup alone took 20.070 s and failed
to find an email for the hostname `paperplanes`. It took
7.8 ms with a command-local identity and 13.8 ms
with a resolvable loopback hostname. The official runs used the
unchanged upstream workload.

[Identity lookup control](compute-sdk-metal-2026-12-03-r3/raw/git-ident-control.json) ·
[Git HEAD update](https://github.com/git/git/blob/v2.39.5/builtin/checkout.c#L877-L888) ·
[Reflog identity](https://github.com/git/git/blob/v2.39.5/refs/files-backend.c#L1622-L1631) ·
[Git hostname fallback](https://github.com/git/git/blob/v2.39.5/ident.c#L93-L146)

Typecheck used 7.4–7.6 CPU cores on average.
All four diagnostics recorded zero host `memory.high` events during
typecheck, down from 2,982 and 2,878 in the round 2 m5n and r7iz
diagnostics. Guest direct reclaim remained variable. Dependency install
combined package downloads and filesystem writes, with low host I/O
stall time and negligible CPU throttling. Writeback shifted across phases between runs. On alpha.7, Async
cut the r7iz total by 0.704 s and raised the m5n total by 8.376 s.
The m5n difference was concentrated in dependency install.

## Raw measurements

| Host and release | Burst | DAX Sync | DAX Async |
| --- | --- | --- | --- |
| m5n.metal alpha.6 | [Burst iterations and spans](compute-sdk-metal-2026-12-03-r3/raw/m5n-burst.json.gz) | [Sync phases and counters](compute-sdk-metal-2026-12-03-r3/raw/m5n-dax-sync.json.gz) | [Async phases and counters](compute-sdk-metal-2026-12-03-r3/raw/m5n-dax-async.json.gz) |
| r7iz.metal-16xl alpha.6 | [Burst iterations and spans](compute-sdk-metal-2026-12-03-r3/raw/r7iz-burst.json.gz) | [Sync phases and counters](compute-sdk-metal-2026-12-03-r3/raw/r7iz-dax-sync.json.gz) | [Async phases and counters](compute-sdk-metal-2026-12-03-r3/raw/r7iz-dax-async.json.gz) |
| m5n.metal alpha.7 | [Burst iterations and spans](compute-sdk-metal-2026-12-03-r3/raw/alpha7-lite-m5n-burst.json.gz) | [Sync phases and counters](compute-sdk-metal-2026-12-03-r3/raw/alpha7-m5n-dax-sync.json.gz) | [Async phases and counters](compute-sdk-metal-2026-12-03-r3/raw/alpha7-m5n-dax-async.json.gz) |
| r7iz.metal-16xl alpha.7 | [Burst iterations and spans](compute-sdk-metal-2026-12-03-r3/raw/alpha7-lite-r7iz-burst.json.gz) | [Sync phases and counters](compute-sdk-metal-2026-12-03-r3/raw/alpha7-r7iz-dax-sync.json.gz) | [Async phases and counters](compute-sdk-metal-2026-12-03-r3/raw/alpha7-r7iz-dax-async.json.gz) |

## Reproduction

Use Ubuntu 24.04 on each bare-metal host in us-east-2c, with an encrypted
640 GiB gp3 sandbox volume at 6,000 IOPS and 500 MiB/s. Mount the volume
as XFS with reflink enabled. Give each metal host a separate same-zone
t3.medium runner and use certificate-verified private HTTPS. Follow
round 2's token and runner setup. Check out the release tag on the
runtime host and compare the installed binary SHA-256 with the release
audit. Repeat with `v0.1.0-alpha.7` and use suffix `-r3a7` and profile
`agent-dax-r3a7` for its DAX image. The rerun reused both host and runner
pairs after draining and resetting the dedicated runtime state.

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
`RUST_LOG=info,pp_create=debug,pp_exec=debug,pp_http=debug` on the node and server.
Add `pp_exec_stats=debug` for DAX counter sampling.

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

The before inventory at `2026-12-03T12:50:35Z` and final inventory
at `2026-12-03T13:46:07Z` showed zero active instances, EBS volumes,
ENIs, non-default VPCs, key pairs, launch templates and Elastic IPs in
us-east-1, us-east-2 and us-west-2. The benchmark tag queries also
returned zero subnets, gateways, route tables, security groups and rules,
ACLs, active Spot requests and fleets. Both owner-scoped pairs were
torn down after their measurements. EC2 recorded termination requests
at 13:17:54 UTC for r7iz and 13:25:08 UTC for m5n. Owner-scoped cleanup
finished at 13:26:41 UTC and 13:45:44 UTC, respectively. Both metal
instances received force termination retries while shutting down.

[Before inventory](compute-sdk-metal-2026-12-03-r3/raw/aws-before.json) | [Final inventory](compute-sdk-metal-2026-12-03-r3/raw/aws-after.json)
