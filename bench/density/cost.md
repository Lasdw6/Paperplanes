# Cost at the density knee

All rates are USD. Compute rates price a whole bare-metal host, regardless of how many VMs are running. The metal run supplies the measured knee for each tier and machine. The rates here are list or observed public rates before tax or negotiated discounts.

## AWS us-east-2

Linux/UNIX shared tenancy. On-demand is from AWS Price List `GetProducts`. The one- and three-year plans are No Upfront **Compute Savings Plans** from `DescribeSavingsPlansOfferingRates`. Both queries were run 2026-12-03 UTC. Spot uses the 30-day history ending 2026-12-03 20:38:45 UTC. Every row covers all three Ohio AZs for the full 720 hours per AZ. The median is weighted by time at each price across the AZs. The max is the highest observed rate. Interruption buckets are the public Linux/Ohio Spot Advisor snapshot read on 2026-12-03. They summarize historical interruption frequency and are separate from the price history. A Spot interruption takes down the whole host and its VMs. Recovery time and replacement capacity are outside the rate model. [Price List API](https://docs.aws.amazon.com/aws-cost-management/latest/APIReference/API_pricing_GetProducts.html) · [Savings Plans API](https://docs.aws.amazon.com/savingsplans/latest/APIReference/API_DescribeSavingsPlansOfferingRates.html) · [Spot history](https://docs.aws.amazon.com/cli/latest/reference/ec2/describe-spot-price-history.html) · [Spot Advisor](https://aws.amazon.com/ec2/spot/instance-advisor/) · [Advisor data](https://spot-bid-advisor.s3.amazonaws.com/spot-advisor-data.json)

| Instance | On-demand $/h | 1y Compute SP $/h | 3y Compute SP $/h | Spot median $/h | Spot max $/h | Spot interruption |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| r7iz.metal-16xl | 5.95200 | 4.33047 | 2.82800 | 1.63490 | 2.76720 | <5% |
| m5n.metal | 5.71200 | 4.16800 | 2.52900 | 1.11690 | 1.33970 | <5% |
| m7i.metal-24xl | 4.83840 | 3.55470 | 2.45378 | 1.26670 | 1.92480 | 10–15% |
| m7i.metal-48xl | 9.67680 | 7.10940 | 4.90755 | 2.07770 | 3.06510 | <5% |
| c7i.metal-24xl | 4.28400 | 3.09584 | 2.06842 | 1.25700 | 1.73950 | 10–15% |
| c7i.metal-48xl | 8.56800 | 6.19168 | 4.13684 | 2.00980 | 2.83220 | 15–20% |
| m8i.metal-48xl | 10.16064 | 7.46487 | 5.15293 | 2.91060 | 3.77160 | <5% |
| m8i.metal-96xl | 20.32128 | 14.92974 | 10.30586 | 2.63520 | 8.52100 | >20% |
| c8i.metal-48xl | 8.99616 | 6.50109 | 4.34357 | 1.67770 | 2.59870 | 15–20% |
| c8i.metal-96xl | 17.99232 | 13.00219 | 8.68714 | 3.34520 | 17.12300 | >20% |
| m7a.metal-48xl | 11.12832 | 8.17581 | 5.64369 | 2.64500 | 3.33040 | 5–10% |

The [dated AWS snapshot](aws-us-east-2.json) preserves SKUs, offering IDs, Spot window endpoints and AZ coverage. To refresh via read-only AWS APIs:

```sh
python3 bench/density/aws-prices.py --profile baselayer > aws-current.json
```

## Customer-side costs

| Item | USD rate and calculation | Date and source |
| --- | --- | --- |
| Sandbox gp3 capacity | 640 GiB × $0.08/GiB-month = $51.20/month | 2026-12-03, [AWS Price List snapshot](aws-us-east-2.json) |
| Sandbox gp3 IOPS | (6,000 − 3,000 included) × $0.005/IOPS-month = $15.00/month | 2026-12-03, [AWS Price List snapshot](aws-us-east-2.json), [EBS pricing](https://aws.amazon.com/ebs/pricing/) |
| Sandbox gp3 throughput | (500 − 125 included) MiB/s × $0.04/MiB/s-month = $15.00/month | 2026-12-03, [AWS Price List snapshot](aws-us-east-2.json), [EBS pricing](https://aws.amazon.com/ebs/pricing/) |
| Total sandbox volume | $81.20/month or $0.11123/host-hour at 730 h/month | 2026-12-03, sum of the three snapshot components above |
| Internet egress | $0.09 per billable GB in the first paid EC2 tier. AWS aggregates the first 100 GB/month of free internet transfer out across eligible services and regions. Enter billable GB or the effective marginal rate for the customer's tier. | 2026-12-03, [EC2 on-demand pricing](https://aws.amazon.com/ec2/pricing/on-demand/), [Ohio VPC example](https://aws.amazon.com/vpc/pricing/) |
| NAT gateway processing | $0.045 per processed GB across both directions when used. Add $0.045 per provisioned same-AZ gateway-hour and allocate across the hosts sharing it. Cross-AZ and additional AZ charges depend on topology. | 2026-12-03, [Ohio VPC pricing](https://aws.amazon.com/vpc/pricing/) |
| Runner/API | $0.04160 per hour for one on-demand Linux t3.medium. Allocate its fraction per host. Include runner root storage, T3 Unlimited surplus credits and any separate production API/control-plane charges in the actual hourly override. | 2026-12-03, [AWS Price List snapshot](aws-us-east-2.json) |

The default fixed overhead on AWS is $0.15283 per host-hour for one sandbox volume and one runner/API, before NAT and any runner extras, from the 2026-12-03 rates above. The model treats the host as continuously provisioned. Egress and NAT processed GB are incremental per **used** VM-hour. Separate ingress from internet egress, and include both directions only in the NAT processing quantity.

## Hetzner dedicated

Hetzner publishes USD directly. These recurring prices are before VAT and exclude IPv4. Monthly prices divided by 730 give the hourly equivalents. The dedicated Linux servers support KVM as a virtualization option. Verify `/dev/kvm` on the delivered server. Use the included local NVMe instead of AWS gp3 for these rows and measure a new knee on each dedicated configuration. The default 1 Gbit/s plans include traffic under Hetzner's terms. The limited EX44 offer depends on stock. [Hetzner USD price list, checked 2026-12-03](https://docs.hetzner.com/general/infrastructure-and-availability/price-adjustment/) · [Dedicated virtualization support](https://docs.hetzner.com/managed/managed-server/managed-vs-bare-metal-server/) · [AX configurations](https://docs.hetzner.com/robot/dedicated-server/server-lines/ax-server/) · [EX configurations](https://docs.hetzner.com/robot/dedicated-server/server-lines/ex-server/)

| Dedicated hardware | USD/month | Setup USD | USD/h at 730 h |
| --- | ---: | ---: | ---: |
| AX102-1 | 302.10 | 149.00 | 0.41384 |
| AX162-1 | 722.10 | 359.00 | 0.98918 |
| EX63-1 | 172.10 | 84.00 | 0.23575 |
| EX44-1-LTD | 72.10 | 0.00 | 0.09877 |

Add IPv4, optional uplink and other recurring services if purchased. The calculator can amortize setup over a specified number of months. Its runner default still prices the quoted AWS runner/API. Supply the actual control-plane allocation for a Hetzner deployment.

## Purchase mixes and utilization

Let `N` be the highest passing VM count at the measured knee, `V` the vCPU allocation per VM, and `u` the fraction of the host's `N` slots used on average over paid hours. Utilization means occupied VM-hour capacity here. Let `H` be the selected host rate, `F` the hourly share of fixed costs, and `T` the variable traffic charge per used VM-hour.

```
Cost per VM-hour at 100% utilization = (H + F) / N + T
Cost per used VM-hour at utilization u = (H + F) / (N × u) + T
Fully loaded cost per vCPU-hour = cost per VM-hour / V
Blend host rate = 0.70 × Compute Savings Plan rate + 0.30 × on-demand rate
```

| Purchase mix | H | Idle N | Small N | Large N |
| --- | --- | --- | --- | --- |
| All on-demand | Published on-demand host rate | pending | pending | pending |
| 1-year plan | 1-year No Upfront Compute SP rate | pending | pending | pending |
| 3-year plan | 3-year No Upfront Compute SP rate | pending | pending | pending |
| Spot | Observed 30-day median, with max sensitivity | pending | pending | pending |
| 70% plan / 30% on-demand | Compute SP blend shown for each term | pending | pending | pending |

The fixed portion per used VM-hour is multiplied by `3.3333×`, `1.6667×` and `1.1111×` at 30%, 60% and 90% use, respectively. A 70% blend assumes that share of running host-hours consumes a fully used commitment at the listed plan rate. A customer owes its Savings Plan commitment in underused hours too. The model counts all paid host-hours in the utilization denominator and assumes any committed spend beyond these host-hours is allocated separately.

Feed same-instance reports to the calculator. It prints USD/VM-hour and USD/vCPU-hour at the knee, plus USD per used VM-hour at each utilization for every purchase mix. Omit reports to leave density-dependent results pending.

```sh
python3 bench/density/cost.py r7iz.metal-16xl \
  "$IDLE_REPORT" "$SMALL_REPORT" "$LARGE_REPORT" \
  --runner-hosts 1 --egress-gb 0.2 --nat-hosts 1 --nat-gb 0.4
```

Use `--ratio 1`, `--ratio 2` or `--ratio 4` for a measured ratio cap. If a sweep passes its final count, rerun with a higher test count or explicitly price the lower bound with `--allow-lower-bound`. For local NVMe and a 12-month setup amortization, use `python3 bench/density/cost.py AX102-1 "$HETZNER_IDLE_REPORT" --setup-months 12`. The traffic values in the AWS example are inputs, independent of the benchmark workload.

For a sandbox filesystem on EC2 instance store, supply `--instance-store` and the matching price snapshot. The instance rate includes the local device. Price external persistence separately. Stopping, hibernating, or terminating that EC2 instance erases its instance-store volumes. Copy any retained sandbox disks to durable storage before those events. [EC2 instance-store lifetime](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/instance-store-lifetime.html)

## Managed sandbox list prices

The list rates below were checked 2026-12-03. Hourly CPU and memory costs use the published billing dimensions. VM-hour examples use the full 2 vCPU / 2 GiB and 8 vCPU / 16 GiB allocations for the hour. The examples exclude plan fees, disk, egress, credits and standby discounts. Check the vendor's tier and size availability.

| Provider | USD per vCPU-h | USD per GiB-h | 2 vCPU / 2 GiB USD/h | 8 vCPU / 16 GiB USD/h | Basis, checked 2026-12-03 |
| --- | ---: | ---: | ---: | ---: | --- |
| E2B | 0.05040 | 0.01620 | 0.13320 | 0.66240 | $0.000014/vCPU-s and $0.0000045/GiB-s. Confirm 16 GiB availability separately. [Pricing](https://e2b.dev/pricing) |
| Daytona | 0.05040 | 0.01620 | 0.13320 | 0.66240 | Linux compute and RAM, billed by the second. [Pricing](https://www.daytona.io/pricing) |
| Modal | 0.07096 | 0.02401 | 0.18994 | 0.95184 | Non-preemptible sandbox rate of $0.00003942 per physical core-second (2 vCPU) and $0.00000667/GiB-s. Charges the higher of requested and actual usage. [Pricing](https://modal.com/pricing) · [Billing](https://modal.com/docs/guide/sandbox-resources) |
| Blaxel | Bundled | 0.04445 | 0.08891* | 0.71125* | $0.0000115/GB-second of allocated RAM while active. CPU scales with memory. The GiB normalization treats the published GB as decimal and applies 1.073741824 GB/GiB. [Pricing](https://blaxel.ai/pricing) |

*Blaxel figures are memory-priced active-hour equivalents with CPU bundled. The public rate gives no independent vCPU price or guaranteed CPU equivalence at either allocation. Snapshot storage is billed during standby under the published schedule.
