# ComputeSDK sandbox benchmark comparison

For the December 7 update with alpha.12 results, see the [current ComputeSDK comparison](../2026-12-07/comparison.md).

ComputeSDK published the managed-provider results below for its December 4, 2026 runs. The Paperplanes rows come from public-release installs on dedicated AWS hosts. They include r7iz round 9 and the December 6 m5n repeat. The older m5n round 4 run used alpha.8 and a burstable runner. [ComputeSDK Burst TTI](https://www.computesdk.com/benchmarks/sandboxes/burst-tti) · [ComputeSDK DAX](https://www.computesdk.com/benchmarks/sandboxes/dax) · [Paperplanes round 9](../../validation/compute-sdk-metal-2026-12-03-r9.md) · [Paperplanes m5n repeat](../2026-12-06/computesdk-m5n.md) · [Paperplanes round 4](../../validation/compute-sdk-metal-2026-12-03-r4.md)

| Runtime | Burst p50 | Burst p95 | Burst p99 | Burst success | DAX total | DAX success |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| Paperplanes r7iz.metal-16xl, alpha.11 | 0.356 s | 0.482 s | 0.492 s | 100% | 58.392 s | 7/7 phases |
| Paperplanes m5n.metal, alpha.11 | 0.490 s | 0.615 s | 0.627 s | 100% | 90.271 s | 7/7 phases |
| Paperplanes m5n.metal, alpha.8 | 0.433 s | 0.488 s | 0.524 s | 100% | 96.364 s | 7/7 phases |
| Daytona | 1.35 s | 1.68 s | 1.68 s | 100% | 42.56 s | 7/7 phases |
| E2B | 1.17 s | 1.51 s | 1.72 s | 100% | 77.42 s | 7/7 phases |
| Modal | 0.66 s | 0.97 s | 0.98 s | 100% | 48.22 s | 7/7 phases |
| Blaxel | 0.37 s | 0.41 s | 0.415 s | 100% | — | 6/7 phases, typecheck failed |

Each Burst row represents 100 successful attempts out of 100. The Burst leaderboard rounds to two decimals. Blaxel's detailed December 4 result gives its p99 as 415 ms. [ComputeSDK Burst TTI](https://www.computesdk.com/benchmarks/sandboxes/burst-tti) · [Blaxel Burst detail](https://www.computesdk.com/benchmarks/sandboxes/burst-tti/blaxel)

Round 9's Burst median was lower than all four published medians. Blaxel's p95 and p99 were lower than round 9's. Round 9 DAX finished faster than E2B and slower than Daytona and Modal in these runs. Blaxel's December 4 result has no successful DAX total. [Blaxel December 4 DAX result](https://www.computesdk.com/benchmarks/sandboxes/dax/blaxel)

The stock alpha.11 m5n repeat took 90.271 s, compared with 58.392 s on r7iz in round 9 and 42.56–77.42 s for Daytona, Modal, and E2B in ComputeSDK's December 4 runs. [Paperplanes m5n repeat](../2026-12-06/computesdk-m5n.md) · [Paperplanes round 9](../../validation/compute-sdk-metal-2026-12-03-r9.md) · [ComputeSDK DAX](https://www.computesdk.com/benchmarks/sandboxes/dax)

## Method and comparability

- **Burst TTI** measures elapsed time from starting a sandbox create to the first successful guest command. The ComputeSDK harness issues 100 attempts concurrently. Paperplanes round 9 used a 2 vCPU / 2 GiB / 4 GiB warm profile with 100 pre-existing paused clones. The dedicated Spot host was idle at the start. The Spot c7i.large runner reached it over private, same-zone HTTPS with HTTP/2. ComputeSDK runs its managed-provider benchmarks from GitHub Actions using each provider's adapter and its own path to that provider. [Burst methodology](https://www.computesdk.com/benchmarks/sandboxes/burst-tti#methodology) · [Round 9 environment](../../validation/compute-sdk-metal-2026-12-03-r9/raw/burst-environment.json)
- **DAX** measures the seven-phase OpenCode workload in a fresh guest. Success requires all seven phases, including typecheck. ComputeSDK schedules one attempt per provider per run. Paperplanes round 9 ran one attempt in an 8 vCPU / 16 GiB / 20 GiB cold profile using a separate on-demand c7i.large runner and a Spot host in us-east-2b. The December 6 repeat used the same cold profile on an on-demand m5n.metal host with two Intel Xeon Platinum 8259CL sockets and a separate Spot c7i.large runner in us-east-2a. Both runs used encrypted gp3 configured for 500 MiB/s and 6,000 IOPS. The Paperplanes guest starts from a released image with system packages and includes a pinned network allowlist for the workload. Provider images, physical CPUs, storage, networking, and runner paths differ. Daytona may run at 4 vCPU / 8 GiB under its plan limits. Modal counts two vCPU per physical core. [DAX methodology](https://www.computesdk.com/benchmarks/sandboxes/dax#methodology) · [Paperplanes reproduction steps](../../../bench/computesdk/README.md) · [Round 9 environment](../../validation/compute-sdk-metal-2026-12-03-r9/raw/environment.json) · [December 6 m5n environment](../2026-12-06/raw/environment.json) · [Modal allocation](https://www.computesdk.com/benchmarks/sandboxes/dax/modal)

For the measured concurrency limits and estimated AWS costs, see [density and cost per VM-hour](density-cost.md).

The [alpha.12 draft NUMA rerun](../2026-12-06/computesdk-numa-alpha12.md) reports the later 100-attempt m5n DAX series and the r7iz regression check.
