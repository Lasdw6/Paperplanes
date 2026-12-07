# ComputeSDK comparison with Paperplanes alpha.12

December 7, 2026. The Paperplanes results use the attested alpha.12 draft. Burst and r7iz DAX ran on December 6 UTC. The standard m5n DAX series ran December 6–7 UTC. Both ComputeSDK leaderboards and their provider detail pages showed December 4, 2026 as the latest published managed-provider run when checked on December 7. [Paperplanes release provenance](../2026-12-06/raw/alpha12-numa/release-provenance.json) · [ComputeSDK Burst leaderboard](https://www.computesdk.com/benchmarks/sandboxes/burst-tti) · [ComputeSDK DAX leaderboard](https://www.computesdk.com/benchmarks/sandboxes/dax)

## Burst and DAX results

| Runtime | Burst p50 (s) | Burst p95 (s) | Burst p99 (s) | Burst success | DAX p50 (s) | DAX success |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Paperplanes alpha.12 draft · r7iz.metal-16xl | 0.30143 | 0.42542 | 0.43689 | 100% (100/100) | 54.293 | 100% (1/1) |
| Paperplanes alpha.12 draft · m5n.metal | 0.44793 | 0.58055 | 0.58336 | 100% (100/100) | 77.402 | 99% (99/100) |
| Agent37 | 5.95 | 9.44 | 9.99 | 100% | 125.83 | 100% (1/1) |
| Archil | 0.72 | 0.80 | 0.80 | 100% | 43.40 | 100% (1/1) |
| Arker | 0.26 | 0.27 | 0.27 | 100% | 50.88 | 100% (1/1) |
| Beam | 0.65 | 3.59 | 3.97 | 100% | 59.69 | 100% (1/1) |
| Blaxel | 0.366 | 0.411 | 0.415 | 100% | — | 0% (0/1) |
| Boat | 5.01 | 6.09 | 6.18 | 100% | 119.11 | 100% (1/1) |
| Briq | 5.53 | 6.77 | 6.92 | 100% | 60.20 | 100% (1/1) |
| Buddy | 0.85 | 1.08 | 1.10 | 100% | 52.76 | 100% (1/1) |
| Cloudflare | 0.69 | 0.88 | 0.96 | 100% | 96.39 | 100% (1/1) |
| CodeSandbox | 10.40 | 17.77 | 19.49 | 100% | — | 0% (0/1) |
| CreateOS | — | — | — | 0% | 61.52 | 100% (1/1) |
| Daytona | 1.35 | 1.68 | 1.68 | 100% | 42.56 | 100% (1/1) |
| E2B | 1.17 | 1.51 | 1.72 | 100% | 77.42 | 100% (1/1) |
| Freestyle | 1.14 | 1.28 | 1.30 | 100% | 112.21 | 100% (1/1) |
| Google Cloud Run | 2.49 | 4.05 | 4.19 | 100% | — | 0% (0/1) |
| Gravixlayer | 12.61 | 13.57 | 13.64 | 100% | — | 0% (0/1) |
| Groundbox | 3.55 | 15.87 | 15.88 | 96% | 89.14 | 100% (1/1) |
| Isorun | 0.11 | 0.12 | 0.12 | 100% | 36.59 | 100% (1/1) |
| Kosa8 | 1.54 | 1.95 | 2.17 | 100% | — | 0% (0/1) |
| Luxor | 0.88 | 0.99 | 1.07 | 100% | 66.32 | 100% (1/1) |
| Microsandbox | 8.17 | 10.08 | 10.14 | 100% | 53.32 | 100% (1/1) |
| Miosa | — | — | — | 0% | — | 0% (0/1) |
| Modal | 0.656 | 0.975 | 0.982 | 100% | 48.22 | 100% (1/1) |
| Mosaic | 2.47 | 3.72 | 3.76 | 100% | 59.94 | 100% (1/1) |
| Namespace | — | — | — | — | 72.63 | 100% (1/1) |
| Novita | 1.59 | 2.17 | 2.22 | 100% | 59.58 | 100% (1/1) |
| Orble | 1.56 | 1.64 | 1.66 | 100% | 60.03 | 100% (1/1) |
| Pethost | 2.07 | 2.41 | 2.41 | 100% | 111.00 | 100% (1/1) |
| Promigence | 0.11 | 0.17 | 0.20 | 100% | 38.23 | 100% (1/1) |
| Sail | 2.44 | 2.68 | 2.83 | 100% | 57.43 | 100% (1/1) |
| Sandbox0 | — | — | — | 0% | — | 0% (0/1) |
| SFCompute | 0.36 | 0.53 | 0.55 | 100% | 39.88 | 100% (1/1) |
| Styne | 0.40 | 19.28 | 19.29 | 100% | 40.67 | 100% (1/1) |
| Superserve | 0.51 | 0.57 | 0.69 | 100% | 55.92 | 100% (1/1) |
| Tangle | 2.31 | 2.94 | 2.96 | 100% | — | 0% (0/1) |
| Tensorlake | 0.96 | 1.03 | 1.11 | 100% | — | — |
| Uno | — | — | — | — | 46.85 | 100% (1/1) |
| Upstash | 1.75 | 3.53 | 3.58 | 100% | 52.79 | 100% (1/1) |
| Vercel | 0.47 | 0.60 | 0.73 | 100% | 116.24 | 100% (1/1) |

Dashes indicate unavailable timings or results. A recorded 0% success rate means every attempt in that run failed. ComputeSDK listed Boxd, Docker, exe.dev, Heaven, Kubi, Maritime, Railway, Render, Run Cloud, and Sprites without a result on either leaderboard in this snapshot. [December 4 Burst run](https://platform.computesdk.com/r/2ada3651-3f12-4f3b-a425-12e7188604cf) · [December 4 DAX run](https://platform.computesdk.com/r/d0b1ef2a-1e6b-44d5-9bc6-9a820dd8278a)

Managed timings use the leaderboard's published precision, with millisecond values from the Blaxel and Modal Burst details. Blaxel completed six of seven DAX phases and failed typecheck. Tensorlake had a Burst result and its DAX detail page shows it as untested in the December 4 run. [Blaxel Burst](https://www.computesdk.com/benchmarks/sandboxes/burst-tti/blaxel) · [Blaxel DAX](https://www.computesdk.com/benchmarks/sandboxes/dax/blaxel) · [Modal Burst](https://www.computesdk.com/benchmarks/sandboxes/burst-tti/modal) · [Modal DAX](https://www.computesdk.com/benchmarks/sandboxes/dax/modal) · [Daytona Burst](https://www.computesdk.com/benchmarks/sandboxes/burst-tti/daytona) · [Daytona DAX](https://www.computesdk.com/benchmarks/sandboxes/dax/daytona) · [E2B Burst](https://www.computesdk.com/benchmarks/sandboxes/burst-tti/e2b) · [E2B DAX](https://www.computesdk.com/benchmarks/sandboxes/dax/e2b) · [Tensorlake DAX](https://www.computesdk.com/benchmarks/sandboxes/dax/tensorlake)

The standard m5n DAX profile uses **8 vCPU and 16 GiB**. Its successful times had a p90 of **79.347 s** and a maximum of **80.383 s**. In the one failed attempt, the guest kernel recorded a guest-wide OOM kill of `tsgo` during typecheck while the host still had memory headroom. The earlier alpha.12 16 GiB series completed 96/100. Its four failures had the same typecheck SIGKILL symptom, and the cause of each remains unverified. [m5n 16 GiB raw attempts](../2026-12-06/raw/m5n-memory-evidence/dax-16g.json) · [Captured failure](../2026-12-06/raw/m5n-memory-evidence/dax-16g-failures.json) · [Earlier 16 GiB raw attempts](../2026-12-06/raw/alpha12-numa/m5n-dax.json)

**Separate m5n memory control (8 vCPU / 24 GiB).** The control ran second on the same host and completed **100/100** with a **76.520 s p50**. It used the same workload with extra guest memory. [24 GiB raw attempts](../2026-12-06/raw/m5n-memory-evidence/dax-24g.json) · [Memory evidence and run order](../2026-12-06/computesdk-m5n-memory-evidence.md#method)

## Self-hosted AWS density and compute cost

The table divides the recorded Ohio Linux On-Demand EC2 host rate by the observed passing count at full occupancy. The resulting USD per occupied VM-hour excludes storage, networking, the runner, and operator costs. The older density cost report includes storage and runner estimates for its configurations and shows Savings Plans and Spot rates. [December 3 EC2 prices](../../../bench/density/aws-us-east-2.json) · [December 4 c5d price snapshot](../../validation/density-2026-12-03/raw/nvme-price-snapshot.json) · [Density cost report](../2026-12-05/density-cost.md)

| EC2 host and build | Measured density workload | Passing VMs per host | EC2 compute USD per occupied VM-hour | Evidence |
| --- | --- | ---: | ---: | --- |
| m7i.metal-24xl · alpha.12 draft | Light, 1 vCPU / 128 MiB | 592 | $0.00817 | [First hold](../2026-12-06-alpha12-minimum-density/raw/light-r1-592/report.json.gz) · [Second hold](../2026-12-06-alpha12-minimum-density/raw/light-r2-592/report.json.gz) |
| m7i.metal-24xl · alpha.10 | Idle, 2 vCPU / 2 GiB | 50 | $0.09677 | [Raw hold](../../validation/density-2026-12-03/raw/m7i-idle.json.gz) |
| m7i.metal-24xl · alpha.10 | Small, 2 vCPU / 2 GiB | 60 | $0.08064 | [Raw hold](../../validation/density-2026-12-03/raw/m7i-small.json.gz) |
| m7i.metal-24xl · alpha.10 | Large, 8 vCPU / 16 GiB | 2 | $2.41920 | [Raw hold](../../validation/density-2026-12-03/raw/m7i-large.json.gz) |
| r7iz.metal-16xl · alpha.10 | Idle, 2 vCPU / 2 GiB | 16 | $0.37200 | [Raw hold](../../validation/density-2026-12-03/raw/r7iz-idle.json.gz) |
| r7iz.metal-16xl · alpha.10 | Small, 2 vCPU / 2 GiB | 16 | $0.37200 | [Raw hold](../../validation/density-2026-12-03/raw/r7iz-small.json.gz) |
| r7iz.metal-16xl · alpha.10 | Large, 8 vCPU / 16 GiB | 1 | $5.95200 | [Raw hold](../../validation/density-2026-12-03/raw/r7iz-large.json.gz) |
| c5d.metal · alpha.10 | Idle, 2 vCPU / 2 GiB | 60 | $0.07680 | [Raw hold](../../validation/density-2026-12-03/raw/nvme-idle.json.gz) |
| c5d.metal · alpha.10 | Small, 2 vCPU / 2 GiB | 47 | $0.09804 | [Raw hold](../../validation/density-2026-12-03/raw/nvme-small.json.gz) |
| c5d.metal · alpha.10 | Large, 8 vCPU / 16 GiB | 2 | $2.30400 | [Raw hold](../../validation/density-2026-12-03/raw/nvme-large.json.gz) |
| m5n.metal · alpha.12 draft | Sustained density unmeasured in these runs | — | — | [Burst and serial DAX methods](../2026-12-06/computesdk-numa-alpha12.md#method-and-placement) |

On m7i, 592 light guests passed both five-minute holds. At 593, one hold passed and one attempt hit the host memory reservation while a parked clone occupied the last slot. The alpha.10 trials used a different grading method and guest profiles. The r7iz idle and small counts reached the configured profile cap. The alpha.12 Burst runs on m5n and r7iz measure launch latency from a warm pool. [Alpha.12 density method and evidence](../2026-12-06-alpha12-minimum-density/README.md) · [Alpha.10 density method and evidence](../../validation/density-2026-12-03.md) · [m5n Burst raw run](../2026-12-06/raw/alpha12-numa/m5n-burst.json) · [r7iz Burst raw run](../2026-12-06/raw/alpha12-numa/r7iz-burst.json)

## Managed sandbox list prices

These public USD usage rates were checked December 7, 2026. They bill sandbox resources under each service's rules. The EC2 estimates above allocate a whole host's compute cost over measured occupied slots. Managed bills can also include plan fees, storage, or transfer. GB and GiB below follow each provider's published units.

| Managed service | List USD per vCPU-hour | List USD per memory hour | Billing basis and source |
| --- | ---: | ---: | --- |
| Beam Performance | $0.05000 | $0.01000/GiB | Running sandbox. [Beam pricing](https://www.beam.cloud/pricing) |
| Blaxel | — | $0.04140/GB | Allocated RAM meters active compute. CPU scales automatically. [Blaxel pricing](https://blaxel.ai/pricing) |
| Cloudflare Containers | $0.07200 | $0.00900/GiB | Workers Paid overage. CPU uses active time and memory uses provisioned capacity. [Cloudflare pricing](https://developers.cloudflare.com/containers/platform/pricing/) |
| Daytona | $0.05040 | $0.01620/GiB | Reserved resources while running. [Daytona pricing](https://www.daytona.io/pricing) · [Billing](https://www.daytona.io/docs/billing) |
| E2B | $0.05040 | $0.01620/GiB | Configured resources during sandbox runtime. [E2B pricing](https://e2b.dev/pricing) |
| Isorun | $0.02500 | $0.01500/GiB | Running sandbox resources. [Isorun pricing](https://docs.isorun.ai/getting-started/pricing) |
| Modal Sandboxes, non-preemptible | $0.070956 | $0.024012/GiB | Greater of requested or used resources. Modal lists CPU by physical core, equivalent to two vCPUs. [Modal pricing](https://modal.com/pricing) · [Sandbox billing](https://modal.com/docs/guide/sandbox-resources) |
| Tensorlake Usage Credits | $0.07000 | $0.01500/GB | Active CPU with a 20% allocation floor, and allocated RAM. [Tensorlake pricing](https://www.tensorlake.ai/pricing) |
| Vercel Pro, iad1 | $0.12800 | $0.02120/GB | Active CPU and provisioned memory. [Vercel pricing](https://vercel.com/docs/sandbox/pricing) |

## Method and comparability

- **Burst TTI** measures sandbox creation through the first successful guest command in a single batch of 100 concurrent attempts. Paperplanes used pre-existing paused clones with 2 vCPU, 2 GiB RAM, and 4 GiB disk. CPU oversubscription was 4× on r7iz and 3× on m5n, with memory at 1×. The Paperplanes rows use the harness's median and trimmed p95 and p99. ComputeSDK's managed Burst benchmark uses each adapter's sandbox options. The reported latency includes the path from the runner to the provider. [Paperplanes Burst and configuration](../2026-12-06/computesdk-numa-alpha12.md#burst-at-100-concurrent-attempts) · [Paperplanes summary method](../2026-12-06/computesdk-numa-alpha12.md#method-and-placement) · [Managed Burst harness](https://github.com/computesdk/benchmarks/blob/3192e199fec79302dc61b723e7a9d62232991b13/benchmarks/sandbox/tti.bench.ts)
- **DAX** runs a pinned OpenCode clone, dependency install, and typecheck cycle in a fresh sandbox. The nominal managed target is 8 vCPU and 16 GiB, with provider-specific sizing and burst limits. The standard Paperplanes guests used 8 vCPU, 16 GiB RAM, and a 20 GiB disk. The r7iz and managed DAX rows each describe one scheduled attempt per runtime. The headline m5n DAX row summarizes 100 serial attempts. Its median uses successful totals and its success rate uses all attempts. An observed 1/1 is a single completion. [Managed DAX methodology](https://www.computesdk.com/benchmarks/sandboxes/dax#methodology) · [Provider-specific sizing](https://github.com/computesdk/benchmarks/blob/3192e199fec79302dc61b723e7a9d62232991b13/benchmarks/sandbox/dax.bench.ts) · [r7iz raw DAX](../2026-12-06/raw/alpha12-numa/r7iz-dax.json) · [m5n DAX method](../2026-12-06/computesdk-m5n-memory-evidence.md#method)
- **Runner and infrastructure.** Paperplanes ran on dedicated EC2 metal hosts from separate, same-AZ c7i.large runners over private HTTPS with HTTP/2. The m5n runner was Spot and the r7iz runner was On-Demand. ComputeSDK used GitHub Actions and its provider adapters for managed runs. Hardware, network path, warm state and resource allocation can affect these timings. [m5n runner environment](../2026-12-06/raw/m5n-memory-evidence/environment.json) · [r7iz runner environment](../2026-12-06/raw/alpha12-numa/r7iz-environment.json) · [ComputeSDK workflow](https://github.com/computesdk/benchmarks/blob/3192e199fec79302dc61b723e7a9d62232991b13/.github/workflows/sandbox-dax-benchmarks.yml)
- **Tensorlake BYOC density.** Tensorlake advertises up to 1,000 sandboxes, depending on workload, on an `i7i.metal-24xl` with 96 vCPUs and 768 GiB of RAM. That is twice the nominal memory of the 96-vCPU, 384 GiB `m7i.metal-24xl` used for the Paperplanes minimum-size run. Tensorlake leaves guest sizing, activity and hold criteria unspecified in its example. Paperplanes' healthy count requires workload checks, no OOM events, and passing memory and I/O pressure criteria over five minutes. [Tensorlake BYOC announcement](https://www.tensorlake.ai/blog/introducing-tensorlake-byoc) · [AWS M7i specifications](https://aws.amazon.com/ec2/instance-types/m7i/) · [Paperplanes density evidence](../2026-12-06-alpha12-minimum-density/README.md#method)
