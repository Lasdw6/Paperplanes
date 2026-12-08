# E2B and Daytona managed-cloud measurements

| Measurement | E2B | Daytona |
| --- | --- | --- |
| Sandbox size | 2 vCPU / 2 GiB | 2 vCPU / 4 GiB / 8 GiB disk. Hold used 1 vCPU / 1 GiB / 3 GiB disk |
| Reported sandbox placement | Region undisclosed | Shared US region (`us`) |
| Burst through first command, p50 / p95 / p99 | 3.329 / 3.419 / 3.419 s (10/10) | 0.182 / 0.249 / 0.249 s (2/2) |
| Three serial creates through first command | 1.526, 1.467, 2.037 s (3/3) | 0.225, 0.200, 0.198 s (3/3) |
| Warm `true` exec, p50 / p95 / p99 | 91.3 / 96.0 / 97.8 ms (200/200) | 30.7 / 34.7 / 35.8 ms (200/200) |
| File write + read, 1 MiB / 50 MiB | 1.318 / 12.372 s | 0.217 / 0.771 s |
| Lifecycle and file persistence | Pause 0.319 s, resume + first exec 0.492 s. File survived | Stop 11.174 s, start + exec 29.176 s. File survived. Snapshot 26.959 s, restore + verification 48.087 s |
| Default idle behavior and lifetime limit | Five-minute wall-clock lease. The sandbox was gone after the one-hour lease expired | Auto-stop starts after 15 minutes idle. No default wall TTL. A configured two-minute TTL deleted the sandbox |
| 30-minute hold at 10 sandboxes | 10/10 workers, 3,602/3,602 cycles, zero throttling observed | 10/10 workers, 3,599/3,599 cycles, zero throttling observed |
| Published-rate estimate for the measured run | $0.74 | Approximately $0.39 from observed windows |
| Actual provider charges | Unavailable with supplied access | Unavailable with supplied access |

Measured December 8, 2026 UTC from a dedicated EC2 `c7i.large` in `us-east-2a` (Ohio) on Node 24.23.0. The harness called the managed public endpoints using `e2b@2.55.0` and `@daytonaio/sdk@0.240.0`. E2B used the existing `ppr-scry-compiler-x86-64` template and exposed no placement field in the SDK or the REST sandbox detail. Daytona's sandbox response returned `us`, and its shared-region API identifies that as a logical US region. [Harness](../../../bench/computesdk/managed.mjs) · [Daytona regions](https://www.daytona.io/docs/regions/) · [Placement and runner evidence](raw/measured/verification.json)

## Workloads and limits

- Burst starts every create together and times through the first successful `node -v`, excluding deletion. The serial samples use fresh sandboxes. Warm exec uses 200 sequential calls to `true` on one sandbox. Percentiles use nearest rank across successful samples, with failures retained in the denominator. At these burst counts, p95 and p99 are both the maximum observed success. [Paperplanes comparison](../2026-12-07/comparison.md) · [Pinned ComputeSDK Burst workload](https://github.com/computesdk/benchmarks/blob/5cf32d05b39e97a15072cf1b546dba7117d84a85/benchmarks/sandbox/tti.bench.ts)
- E2B's published Hobby concurrency is 10. All ten create calls succeeded in the burst, with the SDK creates finishing 0.713–0.835 s after dispatch despite the documented default creation rate of one per second. This tests short-burst admission. The harness counts throttling reported by the SDKs. E2B's SDK can retry HTTP 429 internally. Daytona's organization API returned 10 vCPU, 10 GiB RAM, and 30 GiB disk in `us`. That allows two `daytona-medium` sandboxes or ten `daytona-small` with clean quota. [E2B limits](https://e2b.dev/docs/billing) · [Daytona limits](https://www.daytona.io/docs/limits) · [Daytona snapshots](https://www.daytona.io/docs/snapshots)
- Both file sizes were sent and read back through the SDK file API once per provider. Payloads were random bytes and matched their original SHA-256 digests. E2B write/read times were 0.611/0.706 s at 1 MiB and 3.519/8.853 s at 50 MiB. Daytona write/read times were 0.102/0.115 s and 0.438/0.333 s, respectively. [E2B samples](raw/measured/e2b.json) · [Daytona samples](raw/measured/daytona.json)
- The hold reuses two 12-million-iteration PBKDF2 workers and the offline npm install fixture from the Paperplanes small density tier. Each completed cycle also issues `true`. The harness uses the sandbox image's npm, clears its cache between cycles, schedules each worker on a minimum five-second cadence, and lets its last cycle finish. Guest Node was v20.9.0 on E2B and v24.22.1 on Daytona. The managed runs expose API-level latency and errors. The original density sweep also used host and guest pressure telemetry. [Small density workload](../../../bench/density/workloads.mjs) · [Density methodology](../../../bench/density/README.md)

ComputeSDK's December 4 comparison published Burst p50s of 1.17 s for E2B and 1.35 s for Daytona. Paperplanes alpha.12 published 0.301 s on r7iz and 0.448 s on m5n at 100-way concurrency from a same-AZ runner over private HTTPS. This run used smaller cohorts, public endpoints, provider SDKs, and different images. Those differences limit the conclusions that can be drawn from the timings. [December 7 comparison](../2026-12-07/comparison.md)

## Provider behavior

Daytona returned HTTP 422 from pause on the tested container, consistent with its pause support for VMs. A separate retry stopped in 11.174 s and started through the next successful exec in 29.176 s. The marker survived. The second stop completed, creating a cold snapshot took 26.959 s, and restoring through the read and first exec took 48.087 s. The restored marker matched. [Daytona sandbox lifecycle](https://www.daytona.io/docs/sandboxes/) · [Snapshot documentation](https://www.daytona.io/docs/snapshots/) · [Lifecycle retry](raw/measured/daytona-lifecycle.json)

E2B accepted a preflight timeout above 24 hours and clamped the reported lease to 3,600 seconds. The first terminal status check returned `SandboxNotFoundError` about 5 s after the one-hour deadline. The next exec returned `SandboxNotRunningError`. With Daytona's two-minute wall TTL, both the status check and the next exec returned HTTP 404 about 15 s after the deadline. [E2B lifecycle](https://e2b.dev/docs/sandbox) · [Daytona wall-clock TTL](https://www.daytona.io/docs/sandboxes/#wall-clock-ttl) · [Daytona hold and expiry](raw/measured/daytona-hold.json)

The first Daytona burst returned one success and one HTTP 400 memory-quota error while a preflight sandbox still occupied quota. A later snapshot timeout left the main sandbox in `snapshotting`, and several delete operations remained in `destroying`. With 8 GiB still reserved, the first small-sandbox hold admitted seven workers and returned three HTTP 400 disk-quota errors. That hold stopped after 35 s. The snapshot was initially deleted and quota released before the 10-sandbox rerun. The snapshot later appeared as `active` and was deleted again during final verification. The final burst ran after the idle-stop probe released its quota. [First Daytona run](raw/measured/daytona.json) · [Daytona hold rerun](raw/measured/daytona-hold.json) · [Clean Daytona burst](raw/measured/daytona-burst.json) · [Cleanup verification](raw/measured/verification.json)

The Daytona default-idle probe still reported `stopping` 116 s after the nominal 15-minute deadline. Its next exec surfaced HTTP 502 after 322.4 s. Delete and forced stop returned HTTP 409 while the transition was pending. The provider accepted a one-minute TTL during cleanup. The sandbox reached `destroying` and released its quota about nine minutes after the nominal idle deadline. [Daytona hold and expiry](raw/measured/daytona-hold.json) · [Recovery evidence](raw/measured/verification.json)

E2B ran for 1804.4 s and Daytona ran for 1804.1 s, including the last in-flight cycle. E2B's median PBKDF2, offline npm, and trivial exec phases took 3.55 s, 0.70 s, and 92.1 ms. Daytona's took 3.45 s, 0.68 s, and 43.3 ms. The full holds logged 0 E2B phase failures and 0 Daytona phase failures. [E2B hold](raw/measured/e2b.json) · [Daytona hold](raw/measured/daytona-hold.json)

## Bounded failure controls

Each provider had one test sandbox and one separate sandbox receiving 15 serial `true` calls before and during each control. The memory control attempted a fixed 256 MiB allocation under a 128 MiB per-process address-space limit. E2B returned `CommandExitError` with exit 1 and Python `MemoryError`. Daytona's exec response returned exit 1 and the same Python error. The process control started 16 non-recursive children with a two-second lifetime and finished with exit 0. Both test sandboxes accepted another exec. These results cover a process-scoped allocation failure and bounded fan-out. Guest-wide OOM, sandbox-wide process exhaustion, and physical co-location were unverified. [E2B outcomes](raw/measured/e2b.json) · [Daytona outcomes](raw/measured/daytona.json)

| Neighbor exec p50 (ms) | Before | During allocation failure | During 16-child batch |
| --- | ---: | ---: | ---: |
| E2B | 92.7 | 91.7 | 91.5 |
| Daytona | 90.9 | 85.3 | 84.3 |

## Cost and cleanup

At published rates a running 2 vCPU / 2 GiB E2B sandbox costs **$0.13320/h**. Daytona costs **$0.165924/h** for 2 vCPU / 4 GiB / 8 GiB disk and **$0.06660/h** for 1 vCPU / 1 GiB / 3 GiB disk using its advertised first 5 GiB free storage allowance. The 30-minute hold itself models to **$0.666** on E2B and **$0.333** on Daytona at ten occupied slots. The earlier Paperplanes small-density m7i result was **$0.08064 per occupied 2 vCPU / 2 GiB VM-hour** at its measured 60-slot capacity, including the overhead described in that report. Daytona's hold used a smaller flavor. [E2B pricing](https://e2b.dev/pricing) · [Daytona pricing](https://www.daytona.io/pricing) · [Paperplanes density cost](../2026-12-05/density-cost.md)

The full measured-window model uses SDK create/delete observations and the observed runtime deadlines. It omits preflight, transitions outside the measured windows, snapshot storage, credits, taxes, and the separate EC2 runner. Daytona's authenticated usage overview returned current resource quota and allocations. Runtime billing during Daytona transitions without a confirmed end timestamp is unquantified. Both billing consoles required an interactive sign-in, so no measured-run billing record or credit debit was available with the supplied keys. [E2B billing](https://e2b.dev/docs/billing) · [Daytona billing](https://www.daytona.io/docs/billing/) · [Billing evidence](raw/measured/verification.json)

Two final list passes found zero benchmark sandboxes on either provider and confirmed both benchmark snapshot names were absent. EC2 reported the runner terminated, with zero benchmark root volumes, network interfaces, or security groups remaining. [Cleanup verification](raw/measured/verification.json)
