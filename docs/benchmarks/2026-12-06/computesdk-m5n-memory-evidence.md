# ComputeSDK DAX memory evidence on m5n.metal

The December 6–7, 2026 UTC rerun of the alpha.12 draft completed **99/100** at 8 vCPU / 16 GiB. The one failure reproduced the earlier typecheck SIGKILL and captured a guest-wide OOM kill of `tsgo`. A separately labeled 8 vCPU / 24 GiB control on the same host completed **100/100**, with zero reported guest OOM kills. [16 GiB attempt records](raw/m5n-memory-evidence/dax-16g.json) · [24 GiB attempt records](raw/m5n-memory-evidence/dax-24g.json)

## Results

| m5n DAX profile | Success | Guest OOM reported | p50 | p90 | p99 | Max | Successful under 100 s |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Earlier alpha.12, 16 GiB | 96/100 | Unavailable | 77.726 s | 79.039 s | 81.512 s | 81.512 s | 96/100 |
| Evidence rerun, 16 GiB | 99/100 | 1/100 | 77.402 s | 79.347 s | 80.383 s | 80.383 s | 99/100 |
| Evidence rerun, 24 GiB | 100/100 | 0/100 | 76.520 s | 77.881 s | 78.639 s | 78.843 s | 100/100 |

The standard 16 GiB profile completed 99/100 attempts under 100 s and 98/100 under 80 s. Its median was 77.402 s, compared with 77.726 s in the earlier alpha.12 series and 90.271 s for the single stock alpha.11 result. The 24 GiB control used 50% more configured RAM, so it is a separate resource profile from the upstream 8 vCPU / 16 GiB target. [Earlier alpha.12 comparison](computesdk-numa-alpha12.md#dax) · [Alpha.11 m5n result](computesdk-m5n.md)

At 24 GiB, all 100 builds completed under 80 s. This supports using the 24 GiB profile when reporting the 100/100 DAX result on m5n. The standard comparison stays at 16 GiB with its measured success rate. The captured failure points to benchmark guest sizing. Host placement and admission had room during the reproduced failure. [24 GiB result](raw/m5n-memory-evidence/dax-24g.json) · [Failure capture](raw/m5n-memory-evidence/dax-16g-failures.json)

The earlier m5n Burst run remains 100/100 at 100 concurrent attempts with a 0.448 s p50. This evidence round measured DAX. [Burst record](raw/alpha12-numa/m5n-burst.json)

## What killed the typecheck process

Attempt 78 reproduced the earlier `tsgo` SIGKILL. The guest returned exit 1 during typecheck, with six of seven phases complete. The exec reply reported one guest OOM kill. The guest kernel recorded `CONSTRAINT_NONE` and `global_oom` and identified `tsgo` as the killed process. The guest had zero swap and reported about 57 MiB free in its Normal zone, below that zone's low watermark. This establishes a guest-wide memory exhaustion event for the reproduced failure. [Attempt 78 pre-delete evidence](raw/m5n-memory-evidence/dax-16g-failures.json)

The active VMM was bound to host node 0. The 150 samples during the failed exec show at least 169.9 GiB of estimated available memory on node 0 and 188.0 GiB on node 1. The VMM's anonymous residency was on node 0, and the VMM cgroup had zero `max`, `oom`, and `oom_kill` events. The host and VMM cgroup recorded zero additional memory PSI stall time within the sampled window. This failure occurred inside the guest's RAM budget, with headroom on the selected host node. [Per-attempt pressure](raw/m5n-memory-evidence/dax-16g.json) · [One-second host readings](raw/m5n-memory-evidence/dax-16g-numa-samples.jsonl.gz)

The four historical alpha.12 failures had the same typecheck SIGKILL symptom. Their original artifacts lack a guest OOM counter or guest kernel log, so the cause of each earlier failure remains unverified. The earlier alpha.11 stock run and five additional observations all passed at 16 GiB. Those six observations leave whether the failure is new to alpha.12 unresolved. [Earlier alpha.12 failure evidence](raw/alpha12-numa/m5n-dax-failure-evidence.json) · [Alpha.11 runs and controls](computesdk-m5n.md)

## NUMA coverage

| Guest RAM | Two-node coverage | Active VMM coverage | Minimum node 0 / node 1 estimated available memory | Most full memory-stall time per attempt, host / VMM |
| --- | ---: | ---: | ---: | ---: |
| 16 GiB | 100/100 | 100/100 | 169.7 GiB / 187.9 GiB | 0 µs / 0 µs |
| 24 GiB | 100/100 | 100/100 | 164.6 GiB / 187.8 GiB | 0 µs / 0 µs |

The kernel's host-wide direct reclaim and OOM kill counters were zero when sampled at the end of each run. The per-node sysfs files on this kernel did not expose the direct reclaim counter. Both profiles placed all 100 VMMs on node 0. The artifacts include node memory headroom, NUMA counters, resident bytes, and memory pressure for each attempt. [16 GiB samples](raw/m5n-memory-evidence/dax-16g-numa-samples.jsonl.gz) · [24 GiB samples](raw/m5n-memory-evidence/dax-24g-numa-samples.jsonl.gz) · [16 GiB end-of-run host counters](raw/m5n-memory-evidence/dax-16g-host-vmstat-end.json) · [24 GiB end-of-run host counters](raw/m5n-memory-evidence/dax-24g-host-vmstat-end.json)

## Method

The alpha.12 draft candidate at `f3eca4e` ran on one on-demand `m5n.metal` in `us-east-2a` with a separate Spot `c7i.large` runner. The host had two Intel Xeon Platinum 8259CL sockets, Ubuntu 24.04, Firecracker 1.14.1, and an encrypted 640 GiB gp3 volume provisioned at 6,000 IOPS and 500 MiB/s. Paperplanes used XFS reflink and the Sync disk engine. The runner used private HTTP/2 over TLS. The documented draft installer verified the pinned manifest and the installed runtime matched its attested binary digest. [Host and runner environment](raw/m5n-memory-evidence/environment.json) · [Release provenance](raw/m5n-memory-evidence/provenance.json) · [Draft install procedure](../../install.md)

The runner used the Paperplanes evidence overlay from main at `fe2d6ea` with the alpha.12 HTTP client and ComputeSDK's upstream DAX command at `5cf32d0`. It launched 100 serial cold sandboxes at 8 vCPU and a 20 GiB root disk. The standard guest had 16 GiB of configured RAM. Successful DAX attempts completed all seven upstream phases and had neither a harness error nor a reported guest OOM kill. Rank statistics use successful DAX totals, with median p50, nearest-rank p90 and p99, and the slowest successful total as max. The success and threshold counts use all scheduled attempts. [Evidence adapter](https://github.com/Lasdw6/Paperplanes/pull/119) · [Pinned upstream DAX script](https://github.com/computesdk/benchmarks/blob/5cf32d05b39e97a15072cf1b546dba7117d84a85/benchmarks/scripts/dax-benchmark.sh) · [Harness reproduction](../../../bench/computesdk/README.md)

```sh
pnpm exec tsx packages/benchsdk-runner/dist/bin.js run \
  benchmarks/sandbox/paperplanes-dax.bench.ts --provider paperplanes \
  --iterations 100 --concurrency 1 --no-ingest
```

The harness verified `pp_exec_stats=warn` from the live systemd node and wrote the exec OOM field for each attempt. Alpha.12 emits only positive deltas of the guest's `/proc/vmstat` `oom_kill` counter. A null field means the exec reply omitted the count. The failure collector captured guest `dmesg` and host VMM cgroup counters before cleanup. Kernel messages in the failure artifact are excerpts of the captured records. [16 GiB live logging](raw/m5n-memory-evidence/preflight-logging-16g.json) · [24 GiB live logging](raw/m5n-memory-evidence/preflight-logging-24g.json) · [Guest counter implementation](https://github.com/Lasdw6/Paperplanes/blob/f3eca4e9b96bc891e76f8ec2780eec2e48d3e1f9/crates/pp-guest/src/linux.rs#L1184)

A read-only host sampler recorded both NUMA nodes, host and VMM memory PSI, the VMM memory mask, per-node cgroup residency, and cgroup events about once a second. The proxy timed requests on the same host clock. Serial creates and the first exec request defined each attempt's window. Each row of the compressed trace carries an attempt number and milliseconds since its create request. Node headroom is sampled free memory plus clean inactive file pages as estimated from node meminfo. It is a reclaimable-memory proxy. The host kernel exposes the direct-reclaim counter in host vmstat. Memory PSI stalls are measured for the whole host and the VMM cgroup. Node-local headroom and VMM residency show placement at the sample times. [Sampler](raw/m5n-memory-evidence/sample-numa.py)

The 24 GiB series ran second on the same allocation. It copied the cold DAX profile, changed the profile ID and RAM, reused the same guest image and network allowlist, and restarted the node and API services before the second series. This order leaves host-cache and service-restart effects in the timing comparison. [Profile decision and budget check](raw/m5n-memory-evidence/profile-decision.json) · [24 GiB failure-capture records](raw/m5n-memory-evidence/dax-24g-failures.json)

## Spend and teardown

| DAX window | Estimated total | Per requested attempt | Per successful attempt |
| --- | ---: | ---: | ---: |
| 16 GiB | $13.16 | $0.132 | $0.133 |
| 24 GiB | $12.89 | $0.129 | $0.129 |

The full allocation cost an estimated **$26.75**, including setup, both DAX windows, and teardown. The estimate uses Ohio shared Linux on-demand pricing, time-weighted `us-east-2a` Spot history, and gp3 and public IPv4 through the verified-empty check. Compute is metered through the termination request. The estimate excludes taxes and data transfer. [Spend calculation and dated price inputs](raw/m5n-memory-evidence/spend.json) · [AWS Price List documentation](https://docs.aws.amazon.com/awsaccountbilling/latest/aboutv2/finding-prices-in-service-price-list-files.html) · [AWS EBS pricing](https://aws.amazon.com/ebs/pricing/) · [AWS public IPv4 pricing](https://aws.amazon.com/vpc/pricing/)

The test allocation had a six-hour, 30-minute shutdown backstop. Scoped EC2 describes verified zero remaining live instances, volumes, interfaces, active Spot requests, keys, and tagged network resources at **2026-12-07 03:20:08 UTC**. The us-east-2 metal inventory was empty at that check. [Teardown inventory](raw/m5n-memory-evidence/teardown.json) · [Self-hosting timeline](self-hosting.md#m5n-memory-evidence-rerun)
