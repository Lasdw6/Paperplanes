# Minimum-size density on the alpha.12 draft candidate

The December 6, 2026 UTC rerun uses the alpha.12 draft candidate at
`f3eca4e9b96bc891e76f8ec2780eec2e48d3e1f9`. The GitHub release workflow
attestation verifies the tag, source commit and checksum manifest. The
installer verified all five assets, including the installed runtime hash
`ce830cc6ed24abcec511815df56fc7c5d19c4084f715ddc620c9006955109a03`.
The manifest SHA-256 was
`4baab5ba681f3a6ffacca5f982e944ad0bf27d19cc6e22cc4f5db02cc4797048`.
[Draft candidate revision](https://github.com/Lasdw6/Paperplanes/commit/f3eca4e9b96bc891e76f8ec2780eec2e48d3e1f9)
· [Release build](https://github.com/Lasdw6/Paperplanes/actions/runs/47678632317)

## Observed capacity

The **repeat-confirmed healthy maximum was 592 light sandboxes**. The
**highest observed held count was 593 light sandboxes**. The binding
admission limit was the **648 MiB non-swappable reservation per guest**.
Lifting that constraint gives a **projected ceiling of 768 allocations**
at the measured 8× CPU policy, subject to the remaining budgets and
pressure criteria.

| Workload | Healthy observations at the upper boundary | Highest observed held | Limit observed above the held maximum |
| --- | ---: | ---: | --- |
| Idle | [592](raw/idle-r2-592/report.json.gz), one of two attempts | **592**, both attempts | Host non-swappable memory reservation at 593 |
| Light | [592](raw/light-r2-592/report.json.gz), two of two attempts. [593](raw/light-r2-593/report.json.gz), one healthy hold and one admission rejection | **593**, one of two attempts | Host non-swappable memory reservation at 594 |

The idle tier passed at 384, 416 and 424. The 432-, 448- and 512-guest
holds retained every guest and failed the health grade on sustained full
I/O PSI. The second 592-guest idle hold passed with a full I/O PSI p95 of
3.75% and no pair of consecutive intervals above 5%. The first 592-guest
idle hold had a lower p95 of 3.49% and failed that interval check. The
observed idle maximum is one healthy hold at 592. I/O writeback timing
limits the repeatability of that grade.
[424-guest idle hold](raw/idle-bracket-424/report.json.gz)
· [432-guest idle hold](raw/idle-bracket-432/report.json.gz)
· [First 592-guest idle hold](raw/idle-r1-592/report.json.gz)

The final 593-guest idle attempt recorded a non-swappable memory
rejection and a host sampler exit with `ENODEV`. The capacity table
uses the completed and validated holds and the initial clean admission
probes. The sampler error leaves the final attempt without a hold grade.
[Final admission and sampler record](raw/idle-final-593-admission.json)

The 593-guest light hold retained the entire cohort, with no paused
clones. Full I/O PSI p95 was 1.16%, and the hold had zero sustained
full I/O PSI, full memory pressure or OOM kills. Minimum host available
memory was 339,724 MiB, and host CPU utilization p95 was 3.92%. The other
593-guest attempt returned a capacity rejection with one parked clone
occupying the final reservation. Both 592-guest light holds passed.
[593-guest light hold](raw/light-r2-593/report.json.gz)
· [Second 592-guest light hold](raw/light-r2-592/report.json.gz)

## Method

The run matches the earlier m7i.metal-24xl setup in us-east-2c with a
same-zone t3.medium Spot runner, a 4 TiB XFS gp3 sandbox volume provisioned
at 6,000 IOPS and 500 MiB/s, and a separate 768 GiB gp3 swap volume. The
node uses 8× CPU and memory policies, a 2 GiB memory reserve, a 32-guest
warm pool and a 256-stack configured network prewarm limit. The server
and profile caps are both 1,024. The release sets the descriptor limit
to 65,536. Linux `7.0.0-1021-aws` reported 96 logical CPUs, 48 physical
cores, one NUMA node and 386,535 MiB of physical memory.
[Volume configuration](raw/storage.json)

Each guest uses the stock warm image, 1 vCPU, 128 MiB RAM and a 4 GiB
writable disk. Creates arrive in batches of 64. The five-minute idle
hold runs a paced health exec and checks a file round trip. The light
hold also verifies the file from a fresh Node process with a 16 MiB
heap ceiling. Each cohort has a fresh HTTP/2 client, and NGINX retains
the previous connection settings.

A cohort **held** when every requested guest stayed present throughout
the recorded hold. To grade **healthy**, all workload checks must also
pass, all OOM counters must stay flat, full memory PSI must stay at zero,
and no two consecutive intervals may both exceed 5% full I/O PSI. The
fixed counts measure capacity independently of any launch-latency knee.
The earlier sweep included sequential single-guest baselines and searched
the boundary with a staircase. This rerun uses fixed-count timed holds
and compares equal workloads at 512 and 592.
[Harness and grading rules](../../../bench/density/README.md)

## Binding budgets and projection

The initial 593-guest attempts in both tiers returned HTTP 409 with
`resource: non-swappable memory`. The error recorded 384,264 MiB of
commitment against a 384,487 MiB budget. Both 594-guest attempts reached
the same budget. One 594-guest attempt observed 593 running VMs during
create. A cohort at that count requires its own completed five-minute
hold to receive a survival or health grade.
[593-guest idle admission](raw/idle-r1-593/report.json.gz)
· [593-guest light admission](raw/light-r1-593/report.json.gz)

Each guest commits 776 MiB, comprising 128 MiB of guest RAM, 136 MiB
of monitor and host metadata allowance, and 512 MiB of drive cache
allowance. Only the 128 MiB guest RAM can be backed by swap. The other
**648 MiB per guest** counts against usable physical RAM. The budget
allows 593 allocations by integer division. The rejected 593-guest
attempts observed 592 running guests and one paused warm clone, leaving
223 MiB in the budget. The swap and full-memory pressure counters stayed
flat during the completed high-density holds.
[Idle admission inventory](raw/idle-r1-593/phase-timing.json.gz)
· [Light admission inventory](raw/light-r1-593/phase-timing.json.gz)

**The next projected admission ceiling is 768 allocations**, based on
96 logical CPUs at 8× and one vCPU per guest. This includes warm clones.
At today's 648 MiB charge, 768 allocations would require 497,664 MiB
of usable physical RAM, 113,177 MiB above the observed budget. With the
same RAM, the charge would need to fall to at most 500 MiB per allocation.
The current total commitment budget is 1,092,274 MiB, enough for
768 × 776 MiB, and 768 guests would request 3 TiB of writable disks on
the 4 TiB volume. The descriptor, network, and fleet/profile ceilings
are above 768.

The projection assumes that the non-swappable reservation is raised
enough and the host can still meet the workload and pressure criteria.
Healthy operation at 768 remains unmeasured. The idle I/O failures
show why a higher memory budget alone would leave an additional
constraint. The current 8× one-vCPU policy gives an admission ceiling
below 1,000 even with a larger physical-memory budget.

## Matched comparison

The table uses the first alpha.12 attempt at each matched count and the
second earlier hold where two were available.

| Cohort | Earlier held / healthy | Alpha.12 held / healthy | Earlier full I/O PSI p95 | Alpha.12 full I/O PSI p95 | Sandbox writes during hold, earlier → alpha.12 |
| --- | --- | --- | ---: | ---: | ---: |
| [512 idle](raw/idle-r1-512/report.json.gz) | Yes / no | Yes / no | 41.01% | 2.97% | — → 1,712 MiB |
| [592 idle](raw/idle-r1-592/report.json.gz) | Yes / no | Yes / no | 38.91% | 3.49% | 17,670 → 1,880 MiB |
| [592 light](raw/light-r1-592/report.json.gz) | Yes / no | Yes / yes | 12.96% | 1.27% | 21,375 → 1,878 MiB |

All three groups had zero OOM kills and zero full memory PSI on the
draft. At 512 idle, adjacent intervals at about 22 and 24 seconds
recorded 24.03% and 7.28% full I/O PSI. At 592 idle, two adjacent
intervals at about 30 and 32 seconds reached 5.15% and 6.92%.
The initial 592-guest light hold had one interval above 5%. In the
second 592-guest idle hold, the device wrote 1,872 MiB and the cohort
cleared the sustained I/O check.
[512 idle I/O evidence](raw/idle-r1-512/io-attribution.json)
· [592 idle I/O evidence](raw/idle-r1-592/io-attribution.json)
· [592 light I/O evidence](raw/light-r1-592/io-attribution.json)

### Why the 592-guest holds graded differently

The health grade uses the host-wide `full` counter from
`/proc/pressure/io`. The sandbox XFS gp3 device, `259:0`, wrote about
1.83 GiB in each hold. The Firecracker parent cgroup accounted for
23–31 MiB in its `io.stat` on that device. The four holds recorded zero
swap in or out, no direct reclaim, and no OOM kills. This points to
host-side writeback on the sandbox volume. The retained cgroup
accounting measures bytes and leaves the individual cgroups' shares
of the host-wide stall time unverified.

| 592-guest hold | Sandbox writes (MiB) | VMM parent writes (MiB) | Full I/O PSI above 5%, seconds after hold start | Sustained full I/O PSI |
| --- | ---: | ---: | --- | --- |
| [Idle 1](raw/idle-r1-592/io-attribution.json) | 1,880.04 | 31.06 | 20, 26, **30 and 32**, 112 | Yes |
| [Idle 2](raw/idle-r2-592/io-attribution.json) | 1,871.88 | 23.00 | 20, 28, 82 | No |
| [Light 1](raw/light-r1-592/io-attribution.json) | 1,877.80 | 23.00 | 20 | No |
| [Light 2](raw/light-r2-592/io-attribution.json) | 1,879.68 | 23.00 | 20, 26 | No |

The sustained event occurred about 30 seconds after the hold began,
during post-create writeback. The first 30 seconds reached a sandbox
write p95 of 390–426 MiB/s in the idle holds and 379–384 MiB/s in the light
holds. By 60–90 seconds, write p95 was below 3 MiB/s in all four holds.
The two later idle spikes were isolated. Linux full I/O PSI measures
the time during which every non-idle task is stalled on I/O. The light
probes add runnable work, which can change full PSI even at comparable
write volume. The observed split follows the timing of the early
stalls. The run leaves their precise scheduling cause unverified.
[Linux PSI accounting](https://docs.kernel.org/accounting/psi.html)

The recorded kernel staging events were all hardlinks. The 512-guest
idle journal had 512 hardlinks. The 592-guest journals retained 561
and 354 idle events and 357 and 355 light events, with zero copy or
reflink fallbacks in those events. During the first 592-guest light
hold the verified 42.23 MiB kernel inode had 594 links, covering the
cache entry and 593 jails including the parked clone. Some of the
592-guest journals capture only part of the staging activity.

The Firecracker executable remains a separate 3.27 MiB file per jail
on the sandbox filesystem, about 1,938 MiB across 592 jails. The earlier
XFS trace attributed 1.64 GiB of requested writes to the jailer
executable during a 512-guest replay. That volume is consistent with
the remaining early sandbox writes after kernel reuse.
[Kernel and executable observations](raw/asset-observation.txt)
· [512 idle staging journal summary](raw/idle-r1-512/phase-timing.json.gz)
· [Earlier XFS write trace](../2026-12-06-m7i-oversubscription/raw/guest-burst-512/io-trace.txt)

The earlier 512-way exec replay measured the guest-operation queue on
merged main. That replay issued one simultaneous exec per sandbox and
had no five-minute healthy-capacity hold. [Earlier density and burst results](../2026-12-06-m7i-oversubscription/README.md)

Tensorlake reports up to 1,000 sandboxes on an i7i.metal-24xl, a
96-vCPU host with 768 GiB of RAM, depending on workload resource
requirements. Its post leaves guest sizes, CPU and memory policies,
workload activity, hold duration and pressure criteria unspecified.
This rerun measures a stock 128 MiB guest on a 96-vCPU m7i with roughly
half that host memory, at stated 8× policies and a five-minute hold.
A comparison includes those method and hardware differences.
[Tensorlake BYOC announcement](https://www.tensorlake.ai/blog/introducing-tensorlake-byoc)

## Spend and teardown

After collecting the cohort evidence and checking that the sandbox fleet
was empty, we requested termination for the two benchmark instances at
22:06:34 UTC. The automatic backstop was 22:16:03 UTC.

The m7i remained in `shutting-down` for several minutes. At 22:19:03 UTC,
both instances were confirmed terminated, the Spot request was cancelled,
and the tagged VPC and live network inventory were empty. Direct lookups
confirmed that all four EBS volumes and both ENIs were gone. EC2 still
returned historical tag metadata for those IDs and the terminated
instance records. The final us-east-2 scan found no nonterminal metal
instance.
[Teardown receipt](raw/teardown-receipt.json)

Estimated spend was **$7.39**, including $6.46 in metal compute, $0.02
in runner compute, $0.90 in gp3 storage and $0.01 in public IPv4. The
estimate uses the observed Spot rate and prorates storage through
verification. EC2 bills instance usage while an instance is running.
[Ohio pricing snapshot](../../../bench/density/aws-us-east-2.json)
· [EC2 instance billing by state](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/ec2-instance-lifecycle.html#billing-by-instance-state)
