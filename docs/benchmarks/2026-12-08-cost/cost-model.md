# Paperplanes cost and deployment comparison

| Workload | VM-hours | E2B Pro | Daytona Team SMT | Daytona Team 1:1 | On-Demand | 1-year SP | 3-year SP | Spot |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Coding agents | 11,000 | $1,971.60 | $1,973.80 | $3,084.80 | $1,098.07 | $815.66 | $573.45 | $312.30 |
| CI bursts | 150,000 | $20,630.00 | $20,160.00 | $35,310.00 | $13,476.32 | $10,010.33 | $7,037.85 | $3,832.73 |
| RL / eval | 120,000 | $17,134.00 | $16,158.00 | $28,278.00 | $10,182.11 | $7,563.36 | $5,317.48 | $2,895.84 |
| Always-on | 14,400 | $2,068.08 | $2,070.96 | $3,525.36 | $3,593.69 | $2,669.42 | $1,876.76 | $1,022.06 |
| Small team | 600 | $229.92 | $250.00 | $290.64 | $598.95 | $444.90 | $312.79 | $170.34 |

Monthly USD for a 30-day model month. The last four columns are Paperplanes infrastructure on Ohio `m7i.metal-24xl`, including benchmark storage and runner overhead. The table assumes the peak host count scales down outside the scheduled workload windows. Always-on capacity stays up. SP means a No Upfront Compute Savings Plan with its unused commitment covered by other eligible work. Vendor BYOC pricing is [quote-only](#vendor-byoc-cost). [Managed rate card][managed-rates] · [AWS rates and overhead][aws-rates]

Scheduled On-Demand wins against all three managed columns for coding, CI and eval under these assumptions. Keeping the fleet warm around the clock reverses those On-Demand comparisons. Always-on uses 40% of one measured idle host's slots and needs the 3-year SP or Spot to beat E2B Pro and Daytona Team with SMT. Small-team On-Demand and both SP cases lose to both requested managed plans. Scheduled Spot undercuts those plans, while the lower managed entry tiers can cost less still.

## Model inputs

| Input | Value used | Source |
| --- | --- | --- |
| E2B running compute | $0.05040/vCPU-hour and $0.01620/GiB-hour, billed per second. Sandbox disk within the published allowance. | [Managed rate card][managed-rates] · [Raw E2B pricing][e2b-pricing-raw] |
| E2B Pro | $150/month includes 100 concurrent slots. Each $500/month pack adds 500 slots, to 1,100 maximum. Coding, always-on and small team need no packs. CI needs one and eval needs two. | [Managed cloud plan][e2b-cloud] · [Raw E2B billing][e2b-billing-raw] |
| Daytona running compute | v2 Linux Tier 1 On-Demand, Earth at 1.0×, $0.101/core-hour and $0.01620/GiB-hour. SMT maps 2 vCPU to one billed core. With 1:1 they map to two billed cores. Usage is held at guarantees and ephemeral SSD is free. | [Managed rate card][managed-rates] · [Raw v2 prices][daytona-pricing-raw] · [Raw v2 billing][daytona-billing-raw] · [Raw region table][daytona-regions-raw] |
| Daytona Team | $250/month, $100 of monthly eligible usage credits, 5,000 concurrent sandboxes. Credits offset usage only. | [Managed cloud plan][daytona-cloud] · [Raw v2 pricing][daytona-pricing-raw] · [Raw v2 billing][daytona-billing-raw] |
| Paperplanes benchmark host | `m7i.metal-24xl` compute per host-hour is $4.83840 On-Demand, $3.55470 with 1-year SP, $2.45378 with 3-year SP and $1.26670 at the observed Spot median. Add $0.15283 per host-hour for the gp3 volume and runner. At 60 occupied small-tier slots, the respective loaded rates per VM-hour are $0.08319, $0.06179, $0.04344 and $0.02366. | [AWS rates and overhead][aws-rates] · [m7i VM-hour rates][m7i-cost] |
| Measured density | Alpha.10 passed 60 small-tier VM slots and 50 idle VM slots on m7i. Both tiers used 2 vCPU / 2 GiB. The small-tier fixture combined CPU, npm and probes. The evidence is a single-host threshold under the documented configuration and latency limits. | [Measured density and binding limits][density] |

Coding uses the requested 2 vCPU / 4 GiB in the managed rows. Paperplanes sizing uses the 2 vCPU / 2 GiB small-tier result as a proxy because the matching 4 GiB workload was unmeasured. CI, always-on and small team had unspecified resources, so the model assumes 2 vCPU / 2 GiB for all three. Always-on uses the measured idle tier as a proxy for mostly idle sessions. Eval has the requested 2 vCPU / 2 GiB and uses the small-tier workload as a proxy for activity. Heavier guest CPU or I/O can lower usable density. [Density method and results][density]

Coding runs 10 hours on 22 days. CI runs 40 non-overlapping 15-minute cohorts on each of 30 days. Eval and small team run four hours on each of 30 days. Always-on runs 24 hours on each of 30 days. These schedules come from the workload brief, with a 30-day convention where day count was open. Always-on models 720 hours of aggregate occupancy per slot. E2B Pro caps a continuous session at 24 hours and Daytona Team at 48 hours, so a managed deployment needs session rotation or supported pause/resume. The model omits those transitions and any persistent storage charges. [E2B limits][e2b-cloud] · [Daytona limits][daytona-cloud]

Managed estimates exclude burst usage above Daytona guarantees, durable storage, network charges, tax and one-time credits. E2B Pro's published five creates per second is a separate quota from its concurrency packs. At that rate, submitting 500 or 1,000 creates takes about 100 or 200 seconds respectively, before sandbox readiness. Confirm start cadence and admission before budgeting for either batch. Daytona’s historical measured quota is from a different product/account and provides no v2 Team capacity validation. [E2B plan and rate limits][e2b-cloud] · [Daytona metering][daytona-billing-raw] · [Measured workloads and limits][measured-method]

## Whole hosts and paid hours

| Workload | Slots/host | Peak hosts | Scheduled h/host | Scheduled host-h | Warm host-h | Scheduled utilisation | Warm utilisation |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Coding agents | 60 | 1 | 220 | 220 | 720 | 83.3% | 25.5% |
| CI bursts | 60 | 9 | 300 | 2,700 | 6,480 | 92.6% | 38.6% |
| RL / eval | 60 | 17 | 120 | 2,040 | 12,240 | 98.0% | 16.3% |
| Always-on | 50 | 1 | 720 | 720 | 720 | 40.0% | 40.0% |
| Small team | 60 | 1 | 120 | 120 | 720 | 8.3% | 1.4% |

Peak hosts = ceil(peak sandboxes ÷ slots per host). Utilisation = occupied sandbox-hours ÷ (whole host-hours × slots per host). Even with scale-down, a host with a partially filled cohort is paid for in full. Host-hours measure elapsed provisioned capacity and can include partial hours. The scheduled case is an ideal floor that counts only workload windows, assumes fresh capacity is ready when needed, and prorates benchmark overhead. CI can use one contiguous ten-hour window or pay for gaps, prewarming and host startup around dispersed bursts. The warm case keeps the same peak fleet online all 720 hours. Neither case includes failover headroom, production control-plane or console charges, or operator time. [AWS cost assumptions][aws-rates] · [AWS overhead detail][aws-overhead]

| Workload | Warm On-Demand | Warm 1-year SP | Warm 3-year SP | Warm Spot | Scheduled, dedicated 1-year SP | Scheduled, dedicated 3-year SP |
| --- | --- | --- | --- | --- | --- | --- |
| Coding agents | $3,593.69 | $2,669.42 | $1,876.76 | $1,022.06 | $2,648.62 | $1,855.96 |
| CI bursts | $32,343.17 | $24,024.79 | $16,890.83 | $9,198.55 | $23,867.55 | $16,733.58 |
| RL / eval | $61,092.66 | $45,380.17 | $31,904.91 | $17,375.05 | $44,955.85 | $31,480.59 |
| Always-on | $3,593.69 | $2,669.42 | $1,876.76 | $1,022.06 | $2,669.42 | $1,876.76 |
| Small team | $3,593.69 | $2,669.42 | $1,876.76 | $1,022.06 | $2,644.46 | $1,851.80 |

The dedicated SP columns charge the peak-fleet Compute commitment over all 720 hours, keep gp3 provisioned all month at the source's hourly equivalent and turn runners off outside workload windows. An unused SP commitment is paid even when the instances are off. Without a dedicated SP, retaining the m7i gp3 volumes while scaling down adds about $56 for coding, $420 for CI and $1,135 for eval, using the same hourly storage allocation. Spot uses a historical median and excludes interruptions, replacements and lost work. [AWS Savings Plans and overhead][aws-overhead] · [Spot method][aws-rates] · [Observed Spot reclaim][alpha11-disposition]

**Density sensitivity.** If 4 GiB coding guests fit only 30 per host, two m7i hosts are required and the scheduled On-Demand estimate rises to $2,196.14, above E2B and Daytona with SMT. The 30-slot capacity is a sensitivity input. If the 20 always-on guests behave like the small fixture, one host still suffices at 60 slots and the invoice is unchanged, with utilisation falling to 33.3%. The script also supports the measured `c5d.metal` and `r7iz.metal-16xl` configurations. c5d trades lower Spot prices and included local NVMe for fewer small-workload slots and loss of local data if the instance stops or terminates. r7iz's published idle and small counts reached the stock profile limit. [Measured boundaries][density] · [Local NVMe persistence][nvme]

## Break-even utilisation

Each cell is **E2B Pro / Daytona Team SMT / Daytona Team 1:1** at the rates above. Paperplanes is cheaper above the threshold for the stated fixed fleet and paid window, and dearer below it, subject to the managed plan's credit floor. Compare with actual utilisation in [Whole hosts and paid hours](#whole-hosts-and-paid-hours). Hold the peak fleet and the purchased E2B pack tier fixed as average occupancy changes. Recompute if either changes. The SP thresholds below assume other usage covers unused commitments for scheduled rows. A customer buying a dedicated peak commitment instead can compare with the dedicated SP bill above.

| Workload | Schedule | On-Demand | 1-year SP | 3-year SP | Spot |
| --- | --- | --- | --- | --- | --- |
| Coding agents | Scheduled | 43.4% / 43.3% / 26.9% | 30.5% / 30.4% / 18.9% | 19.4% / 19.3% / 12.0% | 7.4% / 7.4% / 4.6% |
| Coding agents | Warm | 48.1% / 48.1% / 29.9% | 35.2% / 35.2% / 21.9% | 24.1% / 24.1% / 15.0% | 12.2% / 12.2% / 7.6% |
| CI bursts | Scheduled | 59.4% / 61.7% / 35.1% | 43.4% / 45.6% / 26.0% | 29.6% / 31.9% / 18.1% | 14.7% / 17.0% / 9.7% |
| CI bursts | Warm | 61.2% / 62.1% / 35.3% | 45.1% / 46.0% / 26.2% | 31.4% / 32.3% / 18.4% | 16.5% / 17.4% / 9.9% |
| RL / eval | Scheduled | 55.4% / 61.4% / 35.0% | 39.3% / 45.4% / 25.8% | 25.6% / 31.6% / 18.0% | 10.7% / 16.8% / 9.6% |
| RL / eval | Warm | 61.3% / 62.2% / 35.4% | 45.2% / 46.2% / 26.3% | 31.4% / 32.4% / 18.4% | 16.6% / 17.6% / 10.0% |
| Always-on | Scheduled | 71.8% / 71.7% / 40.8% | 52.5% / 52.5% / 29.9% | 36.0% / 36.0% / 20.5% | 18.2% / 18.2% / 10.3% |
| Always-on | Warm | 71.8% / 71.7% / 40.8% | 52.5% / 52.5% / 29.9% | 36.0% / 36.0% / 20.5% | 18.2% / 18.2% / 10.3% |
| Small team | Scheduled | 46.8% / 46.7% / 26.6% | 30.7% / 30.7% / 17.5% | 17.0% / 16.9% / 9.6% | 2.1% / 0.0% / 0.0% |
| Small team | Warm | 59.8% / 59.8% / 34.0% | 43.8% / 43.7% / 24.9% | 30.0% / 30.0% / 17.1% | 15.2% / 15.1% / 8.6% |

The model compares the fleet invoice with `E2B fee + rate × occupied VM-hours` or `Daytona fee + max(0, rate × occupied VM-hours − credit)`. Solve at equality and divide the resulting occupied VM-hours by total paid slot-hours. If the fleet invoice is below the managed base fee, Paperplanes already wins at 0% against that plan. For example, scheduled CI uses 92.6% of paid slots and crosses the Daytona SMT On-Demand threshold at 61.7%. With the fleet warm, planned CI utilisation is 38.6% and the threshold is 62.1%. The small team's 8.3% scheduled utilisation falls below all three On-Demand thresholds. At recurring list usage with no one-time credits, Daytona Starter with SMT would be $80.04 if the team fits its limits. E2B Hobby would be $79.92 if the team can rotate within its one-hour cap. [Managed rate card][managed-rates] · [E2B cloud limits][e2b-cloud] · [Daytona cloud limits][daytona-cloud]

## Vendor BYOC cost

| Offering | Vendor bill | Infrastructure paid by customer |
| --- | --- | --- |
| E2B Enterprise BYOC | **Not public: needs a quote.** The general $2,000/month Enterprise starting commitment covers a separate published offer. | Orchestrators, edge and monitoring services, registry, storage, networking and optional builders. Current onboarding docs show a default pool of 1–2 orchestrators on compatible versions, with shapes left to onboarding. The default pool is not a sizing result for these workloads. [BYOC terms][e2b-byoc] · [Raw architecture and pool][e2b-byoc-raw] |
| Daytona Enterprise BYOC | **Not public: needs a quote.** | KVM workload nodes, Kubernetes, a separate proxy node pool, and storage and networking as deployed. Public docs leave node sizes and required quantities open. [BYOC terms][daytona-byoc] · [Raw host requirements][daytona-byoc-raw] |

The following EC2-only reference applies to either vendor **if** its quoted placement used the same Ohio m7i host count and schedule as the Paperplanes model. These are conditional customer compute costs at $4.83840/host-hour. Actual vendor density, SKU, availability headroom, and schedules are unknown. Add the components in each vendor row and the quoted fees for a like-for-like total. [AWS On-Demand rate][aws-rates]

| Workload | Reference hosts | Scheduled EC2 compute | Warm EC2 compute |
| --- | --- | --- | --- |
| Coding agents | 1 | $1,064.45 | $3,483.65 |
| CI bursts | 9 | $13,063.68 | $31,352.83 |
| RL / eval | 17 | $9,870.34 | $59,222.02 |
| Always-on | 1 | $3,483.65 | $3,483.65 |
| Small team | 1 | $580.61 | $3,483.65 |

## Positioning by deployment option

### Managed cloud

| Paperplanes advantage | Why | Evidence |
| --- | --- | --- |
| Customer controls runtime placement | Run on the team's Linux/KVM hosts. With hosted enrollment the client connects directly to the customer's data endpoint for commands and files. Standalone operation also works through the local API. | [Runtime paths][data-paths] · [AWS hosted path][aws-hosted] |
| Lower benchmark infrastructure spend for dense, scheduled workloads | Coding, CI and eval have enough occupied slots in the modeled schedule to amortize the host before considering labor or production extras. | [Summary](#paperplanes-cost-and-deployment-comparison) · [Break-even](#break-even-utilisation) |
| Fast warm starts in the published comparison | Alpha.12 draft r7iz reported 0.30143 s p50 with 100/100 completions. ComputeSDK's E2B and Daytona rows reported 1.17 s and 1.35 s. The Paperplanes path used a same-AZ runner and pre-existing paused clones. | [Burst results][speed] · [Comparability][speed-method] |

| Where Paperplanes is behind | Why | What would close it |
| --- | --- | --- |
| Managed convenience and low utilisation | E2B and Daytona operate the shared fleet and meter running usage. Paperplanes customers own provisioning, patching, quotas, capacity scheduling, monitoring and on-call work. A mostly empty dedicated host costs more at On-Demand rates. [Cost model](#whole-hosts-and-paid-hours) | Managed compute for teams that want it, or validated smaller host shapes and a fleet scheduler that can scale into and out of demand. |
| DAX and some observed cloud API paths | Daytona finished DAX in 42.56 s on one attempt. Paperplanes r7iz took 54.293 s on one attempt and standard m5n took 77.402 s p50 over successful attempts, with 99/100 overall. In the separate Ohio public-endpoint study Daytona also had a 0.182 s p50 two-way burst and 30.7 ms warm exec p50. This uses a different network path, image and cohort size. [ComputeSDK results][speed] · [Ohio snapshot][measured] | Improve install, typecheck and guest memory behavior. Rerun the same current product, shapes, runner path and cohort sizes for each provider. |
| Published service terms and assurance | Daytona has a published legacy tier-based 99.95% uptime SLA and advertises custom Enterprise support SLAs for v2. E2B sets SLA and support terms in Enterprise agreements. Paperplanes has a conditional availability target and unmeasured monthly fleet availability. [Daytona terms][daytona-byoc] · [E2B terms][e2b-byoc] · [Paperplanes target][alpha11-availability] | Measure end-to-end monthly availability and publish tier, scope, response and credit terms backed by fleet operations. |

The Ohio study uses the requested [PR #140](https://github.com/Lasdw6/Paperplanes/pull/140) head. It was in review when this work started and merged during the analysis with no change to the report. The study exercised different shapes and public SDKs, including Daytona's legacy container path, whose observed idle-stop behavior and cost model differ from the v2 prices above. Both completed their clean ten-sandbox, 30-minute holds. Daytona's legacy idle transition produced an HTTP 502 on the next exec. The study's $0.74 E2B and approximately $0.39 Daytona figures are list-rate estimates from observed windows with different shapes. Its m7i $0.08064 figure matches the compute-only calculation. This report uses $0.08319 with benchmark overhead. [Ohio results][measured] · [Provider behavior][measured-behavior] · [Billing verification][measured-cost] · [Compute-only m7i input][compute-density] · [Loaded m7i rates][m7i-cost]

### Vendor BYOC

| Paperplanes advantage | Why | Evidence |
| --- | --- | --- |
| Deploy the runtime directly on customer Linux/KVM | Standalone installation has no vendor account or control plane dependency. With an optional console, Pilot opens the outbound control connection and guest commands and files use the customer endpoint. Daytona v2 BYOC requires its control plane, Kubernetes and a separate proxy pool. E2B BYOC uses E2B's control plane and scoped operator access. | [Runtime data paths][data-paths] · [AWS hosted path][aws-hosted] · [Daytona requirements][daytona-byoc-raw] · [E2B topology][e2b-byoc-raw] |
| Inspect and operate the runtime independently | Apache-2.0 runtime and customer-held state. Teams can tune admission and disk I/O per workload. Daytona's production v2 runtime is closed source, while E2B also publishes an Apache-2.0 runtime. | [Paperplanes license][license] · [Host configuration][capacity-install] · [Daytona licensing][daytona-byoc] · [E2B licensing][e2b-license] |

| Where Paperplanes is behind | Why | What would close it |
| --- | --- | --- |
| Turnkey deployment and support | E2B provisions and operates its Enterprise BYOC across AWS, GCP and Azure. Daytona supplies a managed control plane and deployment packaging while the customer operates Kubernetes. Paperplanes' hosted AWS guide still requires prepared hosts, supported versions and enrollment. [E2B BYOC][e2b-byoc] · [Daytona BYOC][daytona-byoc] · [Paperplanes AWS guide][aws-hosted] | Repeatable fleet provisioning, lifecycle automation, and clear support and upgrade ownership. |
| Total cost and service comparison | Vendor fees, actual density and contract terms are quote-specific. All three architectures keep the guest runtime on customer infrastructure. Network boundary alone gives no measured unit-cost or isolation advantage over either BYOC offering. [BYOC cost](#vendor-byoc-cost) · [E2B terms][e2b-byoc] · [Daytona terms][daytona-byoc] | Obtain matched quotes and bill-of-materials data. Run the same workloads on the quoted hardware with comparable headroom and support scope. |

### Self-hosted

| Paperplanes advantage | Why | Evidence |
| --- | --- | --- |
| A direct runtime and optional fleet view across enrolled hosts | Run the Apache-2.0 runtime independently per host and use Pilot to manage enrolled hosts from one console. E2B Embed packages its API, dashboard and orchestrator on a single KVM node without a vendor account. Multi-host visibility helps when teams already operate more than one host. | [Paperplanes data paths][data-paths] · [Fleet enrollment][pilot-fleet] · [E2B Embed][e2b-embed] |
| Current Firecracker runtime with measured host-tuning and fault evidence | Paperplanes publishes workload-specific passing density and guest containment probes. Daytona's archived v0 local stack uses legacy technology and carries no production support. The current Daytona v2 hosting stack is closed source. E2B Embed also provides Firecracker isolation. | [Measured knees][density] · [Isolation probes][isolation] · [Daytona v0][daytona-legacy] · [E2B isolation][e2b-license] |

| Where Paperplanes is behind | Why | What would close it |
| --- | --- | --- |
| Single-node packaging and bring-up | E2B Embed bundles a dashboard and control plane and documents Compose, Kubernetes, x86-64/arm64 and Terraform paths for three cloud providers. Paperplanes documents a standalone x86-64 KVM installation and a distinct console enrollment flow. [Embed requirements][e2b-embed] · [Paperplanes install][install] | A comparable single-node bundle and measured bring-up on supported host types. |
| Cross-host state recovery and fleet reliability | Local snapshot and restore are node operations. Losing the host stops its VMs and may lose local state. New work can go to a healthy host if routing and spare capacity are available. Alpha.11 validated a six-hour single-host replacement run and flagged low-disk admission. Pilot alpha.4's six-hour report flags the fault gate because fresh-work probes were missing or insufficient. The pending runtime alpha.13 run documented a SQLite state-device fault that needed manual recovery. [Node recovery][snapshots] · [Alpha.11 report][alpha11-disposition] · [Pilot alpha.4 report][pilot-alpha4] · [Alpha.13 tracking issue][alpha13-issue] | Demonstrate durable cross-host restore with measured recovery and data-loss objectives, automated storage recovery, independent fault probes and multi-AZ failover evidence. |

The runtime alpha.13 report was still pending at the source cutoff. The alpha.13 assessment here uses the public fault record. Pilot alpha.4 has a checked-in report with a pending release disposition. Its single-host results include existing-guest operations during a confirmed gateway partition, with fresh-work continuity unobserved in that window. [Runtime evidence index][reliability-index] · [Alpha.13 tracking issue][alpha13-issue] · [Pilot alpha.4 fault matrix][pilot-alpha4]

## Claims we can make publicly today

1. Paperplanes is an Apache-2.0 Rust runtime that runs Firecracker microVMs on customer-operated x86-64 Linux/KVM hosts and can run without a hosted account. [Runtime README][runtime] · [Cargo license][cargo-license]
2. With the hosted AWS setup, Pilot initiates the outbound control connection and clients send commands and files directly to the customer's data endpoint. [Runtime control and data paths][data-paths] · [Hosted AWS setup][aws-hosted]
3. At the measured 60-slot alpha.10 small-workload boundary on Ohio m7i, 2 vCPU / 2 GiB guests cost an estimated $0.08319 per occupied VM-hour at full occupancy and dated On-Demand rates, including benchmark storage and runner. [Measured boundary][density] · [m7i VM-hour calculation][m7i-cost]
4. On a dedicated r7iz metal host with a same-AZ runner and paused clones, the alpha.12 draft reached the first command in 0.30143 s p50 with 100/100 successes in the 100-attempt Burst run. [Published Burst result][speed] · [Benchmark method][speed-method]
5. In the five-neighbour nested-KVM blast-radius run, neighbours had zero exec and create failures across the ten measured scenarios. The overall suite passed eight and flagged two in-flight error responses. The allowlisted TCP control connected, and the host, metadata, neighbouring VM and non-allowlisted egress probes were blocked in the tested setup. [Blast-radius matrix][blast] · [Isolation probes][isolation]

## Claims not yet supportable

| Claim | Evidence still needed |
| --- | --- |
| Cheaper in general, or cheaper than either BYOC offering | Production occupancy, matched shape and workload density (especially 4 GiB coding and CPU-bound eval), warm capacity and redundancy, full bills including operator time, and equivalent BYOC quotes. |
| Faster than Daytona or E2B across workloads | Matched current deployment versions, regions, paths, warm state, shapes and cohorts. Include repeated DAX and file and lifecycle measurements. Existing DAX results favor Daytona. [Published comparison][speed] · [Ohio study method][measured-method] |
| Superior isolation or a clean full blast-radius pass | Matched vendor tests with verified placement and faults at the same scope, plus a rerun of the two flagged in-flight exits on the fixed runtime. The merged fix changes the original API response. [Merged fix][in-flight-fix] · [Blast-radius matrix][blast] · [Ohio bounded controls][measured-controls] |
| Production SLA, 99.9% measured availability, or seamless host/AZ/Spot state recovery | A full fleet SLI and fault run with distinct AZs, enough spare capacity, working failover routing and tested cross-host recovery. Later pending runtime and Pilot release evidence does not establish fleet availability. [Availability target and limits][alpha11-availability] · [Pilot disposition][pilot-alpha4] · [Runtime alpha.13 storage fault][alpha13-issue] |

## Reproduce

```sh
python bench/cost/model.py
python bench/cost/model.py --coding-density 30
python bench/cost/model.py --host c5d.metal
python -B -m unittest discover -s bench/cost -v
```

[Model script](../../../bench/cost/model.py) · [Tests](../../../bench/cost/test_model.py). These are scenario estimates from dated inputs.

[managed-rates]: https://github.com/Lasdw6/pprplanes/blob/9f0b10371648ddf1f77d22b57c9dbb7734ca035e/docs/benchmarks/2026-12-08-cost/competitor-pricing.md#managed-cost-per-running-sandbox-hour
[e2b-cloud]: https://github.com/Lasdw6/pprplanes/blob/9f0b10371648ddf1f77d22b57c9dbb7734ca035e/docs/benchmarks/2026-12-08-cost/competitor-pricing.md#managed-cloud
[daytona-cloud]: https://github.com/Lasdw6/pprplanes/blob/9f0b10371648ddf1f77d22b57c9dbb7734ca035e/docs/benchmarks/2026-12-08-cost/competitor-pricing.md#managed-cloud-v2
[e2b-byoc]: https://github.com/Lasdw6/pprplanes/blob/9f0b10371648ddf1f77d22b57c9dbb7734ca035e/docs/benchmarks/2026-12-08-cost/competitor-pricing.md#enterprise-byoc-and-self-hosting
[daytona-byoc]: https://github.com/Lasdw6/pprplanes/blob/9f0b10371648ddf1f77d22b57c9dbb7734ca035e/docs/benchmarks/2026-12-08-cost/competitor-pricing.md#enterprise-byoc-and-self-hosting-1
[daytona-legacy]: https://github.com/Lasdw6/pprplanes/blob/9f0b10371648ddf1f77d22b57c9dbb7734ca035e/docs/benchmarks/2026-12-08-cost/competitor-pricing.md#legacy-v0-cloud-and-self-hosting
[e2b-license]: https://github.com/Lasdw6/pprplanes/blob/9f0b10371648ddf1f77d22b57c9dbb7734ca035e/docs/benchmarks/2026-12-08-cost/competitor-pricing.md#isolation-licensing-and-compliance
[e2b-pricing-raw]: https://github.com/Lasdw6/pprplanes/blob/9f0b10371648ddf1f77d22b57c9dbb7734ca035e/docs/benchmarks/2026-12-08-cost/raw/e1-e2b-price.txt#L8-L100
[e2b-billing-raw]: https://github.com/Lasdw6/pprplanes/blob/9f0b10371648ddf1f77d22b57c9dbb7734ca035e/docs/benchmarks/2026-12-08-cost/raw/e2-e2b-billing.txt#L9-L25
[e2b-byoc-raw]: https://github.com/Lasdw6/pprplanes/blob/9f0b10371648ddf1f77d22b57c9dbb7734ca035e/docs/benchmarks/2026-12-08-cost/raw/e5-e2b-byoc-docs.txt#L9-L26
[e2b-embed]: https://github.com/Lasdw6/pprplanes/blob/9f0b10371648ddf1f77d22b57c9dbb7734ca035e/docs/benchmarks/2026-12-08-cost/competitor-pricing.md#L40
[daytona-pricing-raw]: https://github.com/Lasdw6/pprplanes/blob/9f0b10371648ddf1f77d22b57c9dbb7734ca035e/docs/benchmarks/2026-12-08-cost/raw/d1-daytona-price-md.txt#L10-L92
[daytona-billing-raw]: https://github.com/Lasdw6/pprplanes/blob/9f0b10371648ddf1f77d22b57c9dbb7734ca035e/docs/benchmarks/2026-12-08-cost/raw/d3-daytona-billing.txt#L9-L32
[daytona-regions-raw]: https://github.com/Lasdw6/pprplanes/blob/9f0b10371648ddf1f77d22b57c9dbb7734ca035e/docs/benchmarks/2026-12-08-cost/raw/d9-daytona-regions.txt#L24-L28
[daytona-byoc-raw]: https://github.com/Lasdw6/pprplanes/blob/9f0b10371648ddf1f77d22b57c9dbb7734ca035e/docs/benchmarks/2026-12-08-cost/raw/d5-daytona-byoc.txt#L10-L24
[measured]: https://github.com/Lasdw6/Paperplanes/blob/aaf932ce6a4a63f91d450babac94929b4df77eee/docs/benchmarks/2026-12-08-cost/measured-e2b-daytona.md#e2b-and-daytona-managed-cloud-measurements
[measured-method]: https://github.com/Lasdw6/Paperplanes/blob/aaf932ce6a4a63f91d450babac94929b4df77eee/docs/benchmarks/2026-12-08-cost/measured-e2b-daytona.md#workloads-and-limits
[measured-behavior]: https://github.com/Lasdw6/Paperplanes/blob/aaf932ce6a4a63f91d450babac94929b4df77eee/docs/benchmarks/2026-12-08-cost/measured-e2b-daytona.md#provider-behavior
[measured-cost]: https://github.com/Lasdw6/Paperplanes/blob/aaf932ce6a4a63f91d450babac94929b4df77eee/docs/benchmarks/2026-12-08-cost/measured-e2b-daytona.md#cost-and-cleanup
[measured-controls]: https://github.com/Lasdw6/Paperplanes/blob/aaf932ce6a4a63f91d450babac94929b4df77eee/docs/benchmarks/2026-12-08-cost/measured-e2b-daytona.md#bounded-failure-controls
[aws-rates]: ../2026-12-05/density-cost.md#L21-L29
[aws-overhead]: ../../../bench/density/cost.md#customer-side-costs
[m7i-cost]: ../../validation/density-2026-12-03.md#m7imetal-24xl
[density]: ../../validation/density-2026-12-03.md#measured-knees
[nvme]: ../../validation/density-2026-12-03.md#local-nvme-comparison
[speed]: ../2026-12-07/comparison.md#burst-and-dax-results
[speed-method]: ../2026-12-07/comparison.md#method-and-comparability
[compute-density]: ../2026-12-07/comparison.md#self-hosted-aws-density-and-compute-cost
[alpha11-availability]: ../../reliability/v0.1.0-alpha.11.md#monthly-runtime-availability
[alpha11-disposition]: ../../reliability/v0.1.0-alpha.11.md#evidence-and-disposition
[pilot-alpha4]: https://github.com/Lasdw6/paperplanes-pilot/blob/6969875f61e812f4c8f9f911d29085e4fb70e502/docs/reliability/v0.1.0-alpha.4.md#fault-matrix
[reliability-index]: https://github.com/Lasdw6/Paperplanes/tree/eab855009d374d261651cbdddfcdb61a1d8ded58/docs/reliability
[alpha13-issue]: https://github.com/Lasdw6/Paperplanes/issues/138
[blast]: ../../reliability/blast-radius-2026-12-08.md#paperplanes-sandbox-blast-radius
[isolation]: ../../reliability/blast-radius-2026-12-08.md#isolation-probes
[in-flight-fix]: https://github.com/Lasdw6/Paperplanes/pull/139
[data-paths]: ../../architecture.md#control-and-data-paths
[snapshots]: ../../architecture.md#snapshots-and-recovery
[aws-hosted]: ../../aws-hosted.md#run-a-hosted-paperplanes-runtime-in-your-aws-account
[install]: ../../install.md#install-paperplanes-on-ubuntu-2404
[capacity-install]: ../../install.md#configure-host-and-workload-capacity
[pilot-fleet]: https://github.com/Lasdw6/pprplanes/blob/9f0b10371648ddf1f77d22b57c9dbb7734ca035e/docs/pilot.md#enroll-and-operate-a-pilot
[license]: ../../../LICENSE#L1
[cargo-license]: ../../../Cargo.toml#L16
[runtime]: ../../../README.md#paperplanes
