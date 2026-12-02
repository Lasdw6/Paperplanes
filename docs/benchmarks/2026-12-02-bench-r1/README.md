# Public sandbox benchmarks, round 1

On December 2, 2026, a separate Ubuntu 24.04 `t3.medium` runner reached the
released Paperplanes API over certificate-verified private HTTPS. EC2
Fleet placed a single capacity-optimized Spot `c5n.metal` host in
`us-east-2a`, and the on-demand runner launched in the same zone. The
runtime host had 72 vCPUs, 193,029 MiB of physical
memory visible to Linux and a 640 GiB gp3 XFS reflink volume configured for
6,000 IOPS and 500 MiB/s. The runner used the operate bearer for create
and exec and the admin bearer for cleanup.

The runtime came from the `v0.1.0-alpha.2` release at
`a0d70dce6b37721b3651fa7749dae3e12d45fcb0`. The public installer
downloaded and verified the release assets. Both benchmarks bypassed the
console and Pilot. [Release](https://github.com/Lasdw6/Paperplanes/releases/tag/v0.1.0-alpha.2) · [Installed binary verification](raw/release-verification.json) · [Self-hosting metrics](self-hosting.md)

## ComputeSDK Burst TTI

The runner used Node 24.23.0, pnpm 10.33.0 and ComputeSDK provider
framework 2.1.31 from the pinned upstream lockfile. The benchmark revision
was `5cf32d05b39e97a15072cf1b546dba7117d84a85`. The registry added
the Paperplanes adapter. The upstream task and timer ran unmodified with
100 iterations, concurrency 100 and `--no-ingest`. Each attempt timed
create through a successful `node -v`. Delete time was outside TTI.
[Reproduction](../../../bench/computesdk/README.md) · [Upstream task](https://github.com/computesdk/benchmarks/blob/5cf32d05b39e97a15072cf1b546dba7117d84a85/benchmarks/sandbox/tti.bench.ts)

The fresh install registered `agent-burst` alongside `agent` with
100 profile slots and a 100-sandbox fleet limit. The initial burst used
the 2 vCPU and 2 GiB fallback class, 4 GiB disk and the released Debian
Bookworm Slim image with Node 24.23.0. Start mode was cold, launch
concurrency kept the shipped setting, and guest egress was denied. The
published configurations use provider-specific resources and images.
The published workflow specifies a Namespace runner profile and leaves
the client region undisclosed. [Published leaderboard, November 27, 2026](https://www.computesdk.com/benchmarks/sandboxes/burst-tti) · [Public workflow](https://github.com/computesdk/benchmarks/blob/5cf32d05b39e97a15072cf1b546dba7117d84a85/.github/workflows/sandbox-tti-benchmarks.yml)

| Source | Runtime | p50 | p95 | p99 | Success |
| --- | --- | ---: | ---: | ---: | ---: |
| Measured December 2 | Paperplanes, 2 vCPU / 2 GiB | 2.742 s | 3.949 s | 3.962 s | 67/100 |
| Measured December 2 | Paperplanes, 2 vCPU / 4 GiB | 2.533 s | 2.616 s | 2.626 s | 38/100 |
| Measured December 2 | Paperplanes, 8 vCPU / 16 GiB | 2.637 s | 2.859 s | 2.859 s | 10/100 |
| Published November 27 | Blaxel | 0.36 s | 0.40 s | 0.41 s | 100% |
| Published November 27 | Daytona | 0.56 s | 0.74 s | 0.77 s | 100% |
| Published November 27 | Modal | 0.64 s | 0.81 s | 0.86 s | 100% |
| Published November 27 | E2B | 1.11 s | 1.40 s | 1.53 s | 100% |

These measurements come from independent runs. The pinned registry
requests 8 vCPU and 16 GiB for Daytona and E2B. Daytona requests 20 GiB
disk and E2B names the `base-8cpu-16gb` template. Blaxel's ComputeSDK
adapter documents 4 GiB RAM and maps that allocation to two vCPUs.
Blaxel uses a RAM-backed writable filesystem. The registry uses Modal's
default resource request of 0.125 physical cores and 128 MiB with elastic
bursting. The released Paperplanes profiles use integral vCPUs and a
fixed memory limit. [Provider registry](https://github.com/computesdk/benchmarks/blob/5cf32d05b39e97a15072cf1b546dba7117d84a85/benchmarks/sandbox/providers.ts) · [Daytona settings](https://github.com/computesdk/benchmarks/blob/5cf32d05b39e97a15072cf1b546dba7117d84a85/benchmarks/sandbox/daytona-options.ts) · [Blaxel adapter](https://github.com/computesdk/computesdk/blob/8eba10b689b081edcd67bb4c50343856c5e23dea/packages/blaxel/src/index.ts) · [Blaxel filesystem](https://blaxel.ai/platform/sandbox-filesystem) · [Modal resources](https://modal.com/docs/guide/sandbox-resources)

All 33 failed attempts got HTTP 409 during create. The server journal
recorded 100 attempts reaching the runtime's host-admission check, with
67 reaching disk staging and first exec. The 100 profile and fleet slots
still leave the independent host resource check in effect. The adapter
captured the HTTP status only.
The host's visible 193,029 MiB minus the 2,048 MiB reserve permits at
most 67 simultaneous 2 GiB VMs at 2,816 MiB reserved per VM. This agrees
with the phase counts and the 409s. The host page caches were left in
their normal state.
[Unmodified harness results](raw/burst-tti.json) · [Sanitized runtime phases](raw/runtime-phases.jsonl) · [Phase summaries and HTTP status counts](raw/burst-diagnostics.json)

The 4 GiB and 16 GiB runs used the same host, client, image, start mode
and 100-attempt harness with new immutable profile IDs. The 4 GiB run
used a 4 GiB disk budget and the 16 GiB run a 20 GiB budget. Their guest memory
reservations were 4,992 MiB and 18,048 MiB, for ceilings of 38 and 10
simultaneous VMs. Each remaining create returned HTTP 409. The
latency percentiles describe the successful attempts at each size.
[4 GiB harness results](raw/burst-tti-4g.json) · [16 GiB harness results](raw/burst-tti-16g.json)

### Where the time went

The following phase medians and p95s cover the 67 successful requests.
Each percentile describes its own distribution.

| Rank | Runtime phase | p50 | p95 |
| ---: | --- | ---: | ---: |
| 1 | Guest readiness after Firecracker boot | 1,063.6 ms | 1,137.8 ms |
| 2 | Guest command child runtime | 540.9 ms | 1,048.2 ms |
| 3 | Server create admission | 334.2 ms | 645.6 ms |
| 4 | Wait for network namespace setup permit | 333.2 ms | 863.5 ms |
| 5 | Network namespace, TAP and nftables setup | 194.0 ms | 325.1 ms |

The first command read a median 19.66 MiB from the guest disk. The
child-runtime journal entry combines command work and any I/O wait.

## ComputeSDK DAX

The upstream DAX harness ran at concurrency 1 with no platform or
provider credentials. The dedicated headless guest used 8 vCPUs, 16 GiB
memory and a 20 GiB disk. The released Debian image was cloned and given
static entries and IPv4 egress rules for the public dependency endpoints.
OpenCode was pinned upstream to `08fb47373509ba64b13441061314eeacf4264f51`
with Bun 1.3.14.

| Run | Reported total | Prepare | Clone | Install | Typecheck | Phases |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Final network-enabled profile | 213.176 s | 49.907 s | 24.584 s | 65.266 s | 51.067 s | 7/7 |

The stock deny-egress attempt was interrupted by a runtime restart and
returned HTTP 502. The first network-enabled attempt reached install
and failed to fetch a GitHub tarball. The next attempt resolved that
dependency and failed to fetch a SolidJS pre-release package. New
immutable profiles supplied the additional public endpoints for each
retry. [Sanitized DAX results](raw/dax.json)

## Harbor Terminal-Bench

Harbor 0.27.0 was pinned to
`a24266b4c248cfe73c33f9d30aa939e087e54131`. The two Terminal-Bench 2.0
tasks came from `69671fbaac6d67a7ef0dfec016cc38a64ef7a77c`. The runner
used the oracle agent with concurrency 2 and no model key. Each task
booted from an ext4 image built from its upstream Dockerfile with the
released Paperplanes guest init. Both headless profiles used 1 vCPU,
2 GiB memory and 10 GiB disk, matching the pinned tasks' resource
settings. The adapter uploaded solutions and verifiers, executed them,
downloaded artifacts and destroyed its sandboxes. [Reproduction](../../../bench/harbor/README.md) · [Sanitized trials](raw/harbor.json)

| Task | Runtime provision | Harbor environment setup | Test wall | Total trial | Reward |
| --- | ---: | ---: | ---: | ---: | ---: |
| `cancel-async-tasks` | 1.129 s | 1.300 s | 22.693 s | 24.331 s | 1.0 |
| `log-summary-date-ranges` | 1.112 s | 1.229 s | 7.555 s | 21.313 s | 1.0 |

Both final trials passed without exceptions. Harbor's verifier interval
includes dependency installation, task tests and artifact download.
Earlier retries recorded two startup-related oracle exceptions when
log directories were absent, two zero rewards when the UV release
redirect was unresolved, and one zero reward because the exported
guest lacked `/dev/fd` for Bash process substitution. The final adapter
initializes the directories and aliases. The task profile generator
includes the UV release endpoint.
