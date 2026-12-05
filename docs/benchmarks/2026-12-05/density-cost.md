# AWS bare-metal density and cost per VM-hour

The measured density is the last passing concurrent VM count before the first failing count. The table uses the December 3–4, 2026 alpha.10 measurements from us-east-2. The idle and small tiers used 2 vCPU / 2 GiB VMs. The large tier used 8 vCPU / 16 GiB VMs and ran OpenCode dependency installation and typecheck. Each timed hold lasted at least 300 seconds and completed at least four workload cycles per VM. [Density method and raw results](../../validation/density-2026-12-03.md) · [Measurement PR #68](https://github.com/Lasdw6/Paperplanes/pull/68)

The final harness revision includes the parked-clone handling, workload-based criteria, and batched small-fixture setup used to produce these boundaries. [Tested revision](https://github.com/Lasdw6/Paperplanes/tree/1536e214bcde34e26f9110a06fcfb80bfc82208e/bench/density) · [PR #51](https://github.com/Lasdw6/Paperplanes/pull/51) · [PR #65](https://github.com/Lasdw6/Paperplanes/pull/65) · [PR #78](https://github.com/Lasdw6/Paperplanes/pull/78)

| EC2 host | Tier | VMs per host, pass / first fail | First failure | On-demand | 1-year Compute SP | 3-year Compute SP | Spot median |
| --- | --- | ---: | --- | ---: | ---: | ---: | ---: |
| r7iz.metal-16xl | Idle | 16 / 17 | Profile admission limit | $0.38155 | $0.28021 | $0.18630 | $0.11173 |
| r7iz.metal-16xl | Small | 16 / 17 | Profile admission limit | $0.38155 | $0.28021 | $0.18630 | $0.11173 |
| r7iz.metal-16xl | Large | 1 / 2 | Cycle slowdown and typecheck failure | $6.10483 | $4.48330 | $2.98083 | $1.78773 |
| m7i.metal-24xl | Idle | 50 / 51 | Create and exec slowdown | $0.09982 | $0.07415 | $0.05213 | $0.02839 |
| m7i.metal-24xl | Small | 60 / 61 | Create slowdown | $0.08319 | $0.06179 | $0.04344 | $0.02366 |
| m7i.metal-24xl | Large | 2 / 3 | Cycle slowdown | $2.49562 | $1.85377 | $1.30331 | $0.70977 |
| c5d.metal | Idle | 60 / 61 | Exec slowdown | $0.07749 | $0.05639 | $0.03778 | $0.01583 |
| c5d.metal | Small | 47 / 48 | Cycle slowdown | $0.09893 | $0.07199 | $0.04823 | $0.02021 |
| c5d.metal | Large | 2 / 3 | Create slowdown and typecheck failure | $2.32480 | $1.69180 | $1.13330 | $0.47505 |

Rates are estimated USD per occupied VM-hour with every passing slot in use. Divide the compute rate plus fixed overhead by the passing VM count. At 50% slot occupancy the listed cost per occupied VM-hour doubles. The r7iz idle and small results measure the stock 16-VM profile limit. Physical density above that limit remains unmeasured. The other hosts used a 128-VM server and profile limit. Burst launch latency and sustained density are measured in separate trials. [Cost model and utilization examples](../../validation/density-2026-12-03.md#cost-at-the-measured-knees)

| EC2 host | AWS price snapshot (UTC) | On-demand USD/h | 1-year Compute SP USD/h | 3-year Compute SP USD/h | Spot median USD/h | Fixed overhead USD/h |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| r7iz.metal-16xl | 2026-12-03 | 5.95200 | 4.33047 | 2.82800 | 1.63490 | 0.15283 |
| m7i.metal-24xl | 2026-12-03 | 4.83840 | 3.55470 | 2.45378 | 1.26670 | 0.15283 |
| c5d.metal | 2026-12-04 | 4.60800 | 3.34200 | 2.22500 | 0.90850 | 0.04160 |

AWS prices are for shared-tenancy Linux in us-east-2. Savings Plans use No Upfront Compute rates and assume the hourly commitment is fully covered by eligible usage. The Spot estimate is the time-weighted median across the three Ohio Availability Zones over the 30 days ending on the snapshot date. It depends on market conditions and excludes interruption and replacement time. [AWS Price List](https://docs.aws.amazon.com/cli/latest/reference/pricing/get-products.html) · [AWS Savings Plans rates](https://docs.aws.amazon.com/cli/latest/reference/savingsplans/describe-savings-plans-offering-rates.html) · [AWS Spot price history](https://docs.aws.amazon.com/cli/latest/reference/ec2/describe-spot-price-history.html) · [December 3 AWS snapshot](../../../bench/density/aws-us-east-2.json) · [December 4 AWS snapshot](../../validation/density-2026-12-03/raw/nvme-price-snapshot.json)

Fixed overhead includes one on-demand-priced t3.medium runner per host. The r7iz and m7i estimates also include a 640 GiB gp3 volume at 6,000 IOPS and 500 MiB/s, prorated over 730 hours. The c5d used included local NVMe, which loses data on termination. The estimates exclude runner root storage, T3 surplus credits, traffic, public IPv4, durable copies, taxes, and operator time. [r7iz calculator output](../../validation/density-2026-12-03/raw/r7iz-cost.md) · [m7i calculator output](../../validation/density-2026-12-03/raw/m7i-cost.md) · [c5d calculator output](../../validation/density-2026-12-03/raw/nvme-cost.md)
