# Minimum-size and oversubscription benchmarks on m7i.metal-24xl

The December 6, 2026 UTC run uses an On-Demand m7i.metal-24xl in us-east-2c
and a separate same-zone Spot t3.medium runner through private HTTPS. The
96-vCPU Standard Spot quota had 16 vCPUs in use by another run. The
96-vCPU i7i.metal-24xl could not fit in the remaining quota.

The node reports 96 logical CPUs across 48 physical cores and 386,535 MiB
of physical memory. It runs Linux `7.0.0-1021-aws` with XFS on encrypted 4 TiB
gp3 sandbox storage at 6,000 IOPS and 500 MiB/s, a separate encrypted 768 GiB
gp3 swap device, and a 2 GiB host memory reserve. The server and each
benchmark profile admit up to 1,024
sandboxes, subject to the resource budgets. The trials use a 256-stack
configured network prewarm limit and 32 parked warm clones for the
selected profile. Each policy uses a fresh benchmark SQLite database on
the dedicated host, after checking that the previous one has no live guests.

The runtime was installed from the public alpha.11 release, then updated with
locally built artifacts following the release workflow. The candidate source
commit `0458890d987928d4b663e1aeb8382cb7043a294a` combines the merged host policy,
the [earlier launch-path head](https://github.com/Lasdw6/Paperplanes/commit/058fd539c6f7c55982a28228be0df98c0976c0ec),
and the [swap recheck](https://github.com/Lasdw6/Paperplanes/pull/99).
The measured binary SHA-256 is
`f6b3e151966e0832681770f73912d4b529f9cb5a89d4e431493f4b1c991b90e7`.
The runner uses the harness merged in [PR #96](https://github.com/Lasdw6/Paperplanes/pull/96),
with the inventory sampling and auxiliary probe changes in this report's PR.

## Minimum guest viability

Each profile uses the stock warm agent image, 1 vCPU and a 4 GiB disk.
At each memory size, 20 single-guest creates passed. The first five included
a 20-second hold with at least four health execs, a binary file write/read
round trip and guest OOM checks. Two subsequent two-guest holds passed at
each size with the same checks. Both operator ratios were set to 8× for
these trials. The two-guest counts measure viability.

| Guest RAM | Singles passed | Two-guest holds passed | Single-guest create p50 / p95 | Single-guest exec p50 / p95 |
| --- | ---: | ---: | ---: | ---: |
| [128 MiB](raw/viability-128/report.json) | 20/20 | 2/2 | 169.23 / 173.90 ms | 6.53 / 8.00 ms |
| [256 MiB](raw/viability-256/report.json) | 20/20 | 2/2 | 53.36 / 57.22 ms | 6.50 / 8.11 ms |
| [512 MiB](raw/viability-512/report.json) | 20/20 | 2/2 | 53.41 / 58.01 ms | 6.56 / 7.63 ms |

128 MiB is the smallest tested guest size that passed. At that allocation,
the median stock `node -v` warmup took 127.8 ms. The medians for the other
sizes were 12.4 ms each. Each median uses the 20 node-side
`pp_create.clone_warmup` events, one per single-guest create.
[128 MiB samples](raw/viability-128/node-warmup.json)
· [256 MiB samples](raw/viability-256/node-warmup.json)
· [512 MiB samples](raw/viability-512/node-warmup.json)

At the report root, `operator_capacity.committed_memory_mib` records 24,832 MiB
across 32 parked clones in the first 128 MiB host sample. Admission charges
776 MiB per clone, comprising 128 MiB of guest RAM, 128 MiB plus 8 MiB for
monitor overhead, and 512 MiB for the drive cache allowance. In the second
two-guest hold, measured `memory_footprint.cgroup_increment_mib` was 64.16 MiB
for the cohort, with median VM RSS of 85.51 MiB.
[128 MiB report](raw/viability-128/report.json)

Sandbox UUIDs in the published reports are replaced by truncated SHA-256
labels with a `vm-` prefix. The reports use the host model and availability
zone as the host label.

## Standing density at minimum size

Both 128 MiB tiers use 1 vCPU, a 4 GiB writable disk and 8× CPU and memory
policies. The runner creates in batches of 64 and holds each assembled cohort
for five minutes. Every guest completes a file round trip, then answers a
health exec on a staggered five-second schedule. The light tier also launches
Node with a 16 MiB heap limit to verify the file in each cycle. A cohort
**held** when every requested guest was present throughout the recorded
hold. **Healthy** also requires successful operations, zero OOM kills,
zero full memory PSI and zero sustained full I/O PSI. The minimum-size
and 2 vCPU cohorts use that same rule. Full I/O pressure is sustained when
two consecutive sampling intervals each exceed 5% full I/O PSI. The
five-minute holds skip the standard-tier latency thresholds.

The [cohort grades](raw/cohort-grades.json) apply the current harness rule
to each archived step. The original reports retain the harness verdicts
and search boundaries recorded during the run. For example, the 592-guest
holds cleared the original workload checks and fail the current health
grade on sustained full I/O PSI. Reproduce the grades with
`node bench/density/regrade.mjs docs/benchmarks/2026-12-06-m7i-oversubscription/raw`.

| 128 MiB workload, 8× CPU and memory | Hold result | First create or workload failure | Create p50 / p95 | Health exec p50 / p95 | Compute per sandbox-hour |
| --- | --- | ---: | ---: | ---: | ---: |
| [Idle, raised descriptor limit](raw/min-idle-128-retry/report.json.gz) | **592 held**, zero OOM or full memory PSI, gp3 saturated with 38.9% full I/O PSI p95 | 593 | 924.77 / 1,581.76 ms | 4.50 / 4.94 ms | $0.00817 |
| [Light, raised descriptor limit](raw/min-light-128/report.json.gz) | **592 held**, zero OOM or full memory PSI, gp3 saturated with 13.0% full I/O PSI p95 | 593, one admission rejection | 925.99 / 1,572.67 ms | 4.20 / 4.80 ms | $0.00817 |
| [Idle, default descriptor limit](raw/min-idle-128/report.json.gz) | **32 healthy**, highest observed minimum-size count with zero sustained full I/O PSI | — | 235.56 / 280.25 ms | 6.09 / 6.98 ms | $0.15120 |
| [Idle, default descriptor limit](raw/min-idle-128/report.json.gz) | 118 held with sustained full I/O PSI | 119 | 356.58 / 741.56 ms | 5.64 / 6.10 ms | $0.04100 |

The latency values come from the second completed hold at each reported count,
with a single observed hold at 32. The maximum with zero sustained full I/O
PSI is unmeasured for the raised descriptor limit and the light workload.
Those sweeps started at 192 guests, where they already recorded sustained
full I/O PSI.

The inherited-limit idle control sustained **118 sandboxes** in both
five-minute holds. Both 119-guest attempts admitted 118 and returned HTTP 409
for the last create. The node inherited a soft `RLIMIT_NOFILE` of 1,024. Its
admission budget subtracts startup descriptors and a 64-descriptor cleanup
reserve, then budgets eight descriptors per VM. The descriptor budget
accounted for the admission boundary while the holds recorded zero host and
VM cgroup OOM kills and zero memory full PSI at p95. Compute cost at this
occupancy was **$0.04100 per sandbox-hour**.
[Control report](raw/min-idle-128/report.json.gz)
· [Process limits](raw/min-idle-128/node-rlimits.txt)

In the second 118-guest hold, create p50/p95 were 356.58/741.56 ms and health
exec p50/p95 were 5.64/6.10 ms. Node create RPC p95 was 704.90 ms, including
clone warmup at 226.71 ms p95. The node create worker wait was 0.05 ms p95.
These phase distributions overlap and use separate percentiles.
[Control phase timings](raw/min-idle-128/phase-timing.json.gz)

The raised-limit rerun uses the same candidate binary and a systemd drop-in
setting both descriptor limits to 65,536. The standalone installer and R1
bootstrap now set that value. The field that identifies the binding resource
in capacity errors was added after this candidate build.
[Descriptor provisioning](https://github.com/Lasdw6/Paperplanes/pull/105)
· [Capacity error detail](https://github.com/Lasdw6/Paperplanes/pull/106)

With the raised descriptor limit, **592 idle sandboxes per host** completed
both five-minute holds at **$0.00817 per sandbox-hour** in compute. All 592
guests answered health execs in both runs while the disk saturated early
in each hold. The running guests requested
6.17 vCPUs per host logical CPU under the configured 8× policies.
The cgroup charge rose by 16.5 GiB at the end of each hold. Host available
memory stayed above 354 GiB, memory full PSI remained zero, and no host or
VM cgroup OOM counters increased.

One 593-guest hold passed the workload and survival checks while the disk
saturated, so it failed the cohort health grade. Two repeats
returned an HTTP 409 for the last create. The host error reported 384,264
MiB of non-swappable commitment against a 384,487 MiB limit, leaving less
than the next guest's 648 MiB reservation. The two 594-guest attempts also
reached this reservation limit. After each failed create phase, inventory
showed 592 running guests and one paused warm clone. The completed 593-guest
hold used every reserved slot for a running guest.
[Raised-limit reports](raw/min-idle-128-retry/report.json.gz)
· [Phase and inventory evidence](raw/min-idle-128-retry/phase-timing.json.gz)

In the second 592-guest hold, client create p95 was 1,581.76 ms and node
create RPC p95 was 1,539.71 ms across 592 calls. On-demand network namespace,
TAP and nftables setup reached 658.72 ms p95 across 145 recorded calls. The
node's create worker wait was 0.57 ms p95 across 448 recorded calls. The
configured 256-stack prewarm pool can replenish up to its budget while
additional network slots are allocated on demand. These timing spans and
sample populations overlap.
[Raised-limit phase timings](raw/min-idle-128-retry/phase-timing.json.gz)

At 512 idle guests, every create succeeded and all guests remained running
in all 151 hold samples. The first sample after create contained 508 running
records. The four missing IDs were in node diagnostics and appeared as
running in the next inventory, 1.942 seconds later. The VM histories and
kernel and runtime logs showed zero OOM kills or unexpected Firecracker or
jailer exits. The original harness invalidated the attempt on its initial
inventory check, and the retry preserves the first verified 384-guest hold
and samples the inventory again when needed.
[Original 512-guest attempt](raw/min-idle-128-raised-fd/report.json.gz)
· [VM state histories](raw/min-idle-128-raised-fd/vm-history.json)
· [Kernel and runtime log checks](raw/min-idle-128-raised-fd/exit-evidence.txt)

The simultaneous end-of-hold OOM reads returned 118 HTTP 409 responses.
They used the regular `/exec` route against separate sandboxes. Customers
can hit the same app and node worker ceiling of 128 concurrent guest
operations when bursts overlap. The harness now batches auxiliary OOM
probes in groups of 64 outside the timed hold. The runtime fix queues guest
operations in a bounded backlog with one pending or active operation per
sandbox, and gives clients retryable errors for shared saturation.
[Guest-operation queue](https://github.com/Lasdw6/Paperplanes/pull/107)

On merged main at `2fe9c2e18c528d3285cb7747b042fb118e94b66b`, a fresh
512-guest cohort ran the same OOM-counter exec concurrently across all
512 sandboxes. Every request returned HTTP 200 on its first attempt. The
burst completed in 343.19 ms with 260.36 ms response p95. No guest OOM
counter increased. Node queue logs recorded zero rejections, with up to
86 workers in use in the recorded events. The runtime binary SHA-256 was
`2c3941a75faba60a1c8dfd8df730181872e3a6c000e83d23bd31df6cca5408cb`.
[Merged-main burst report](raw/guest-burst-512/report.json.gz)
· [Queue observations](raw/guest-burst-512/queue.json)

The light workload held **592 sandboxes** in both runs with sustained disk
saturation, zero host and VM cgroup OOM kills and zero memory full PSI.
In the second disk-saturated hold, the Node file check and health exec
together took 28.63 ms p50 and 166.60 ms p95. Host CPU utilization was
3.86% p95. At 593, one create attempt ended
after an HTTP/2 `GOAWAY` with code 0 from the private NGINX proxy. The other
reached 592 running guests and one paused warm clone, then received the
same host reservation error as the idle attempts. The host-capacity
observation comes from that rejection.
[Light phase and inventory evidence](raw/min-light-128/phase-timing.json.gz)

### Disk activity after launch

The second 592-guest idle hold recorded 17,669.89 MiB of writes on the
sandbox device, of which 23.08 MiB were charged to the VMM parent cgroup.
The light hold recorded 21,375.07 MiB of device writes and 23.08 MiB charged
to the same cgroup. All 592 guest cgroups wrote a median of 0.039 MiB. The
sandbox device recorded zero reads across both holds. `pswpin`, `pswpout`
and `pgscan_direct` stayed flat, with unchanged free swap and zero additional
major faults in the VMM parent cgroup. This places the I/O burst on the
host write side of provisioning.
[Idle I/O counters](raw/min-idle-128-retry/io-attribution.json)
· [Light I/O counters](raw/min-light-128/io-attribution.json)

The guest `vmlinux` asset is 42.23 MiB and lives on the ext4 root volume.
Each freshly staged jail receives a separate `vmlinux` inode on the XFS
sandbox volume. `stage_kernel` attempts a reflink and falls back to a
sparse full copy across these mounts. From the start of create through the
second 592-guest idle hold, the sandbox device wrote 21,860.18 MiB. Kernel
staging produces host writes that can flush after the guests are ready.
The proposed fix caches one verified, immutable kernel per digest on the
sandbox volume and shares it across newly staged jails.
[Kernel staging code](https://github.com/Lasdw6/Paperplanes/blob/2fe9c2e18c528d3285cb7747b042fb118e94b66b/crates/pp-vmm/src/firecracker.rs#L2176-L2187)
· [Kernel reuse issue](https://github.com/Lasdw6/Paperplanes/issues/111)
· [Kernel cache PR](https://github.com/Lasdw6/Paperplanes/pull/112)

The 500 MiB/s gp3 limit bound the post-create flush in the first minute.
Idle write p95 fell to 2.53 MiB/s in the third 30-second interval and was
near zero after two minutes. Runtime logs and the server database were on
the separate root volume, and the sampler streamed its read-only host
observations to the runner. More storage throughput, such as the local NVMe
available on i7i.metal-24xl, would change this storage boundary.
[Device layout](raw/io-storage-layout.json)
· [AWS storage-optimized instance specifications](https://docs.aws.amazon.com/ec2/latest/instancetypes/so.html)

During the separate 512-guest merged-main replay, an XFS write trace
attributed 16.55 GiB of requested file writes to `cp` targeting `vmlinux`
and 1.64 GiB to the jailer targeting its Firecracker executable. Firecracker
requested about 82 MiB of writes to writable rootfs layers. The trace
records file-write requests, and the earlier throughput figures use
block-device counters.
[Replay trace](raw/guest-burst-512/io-trace.txt)

NGINX served HTTP/2 to the runner and used HTTP/1.1 upstream to Paperplanes.
The access log counted 99,540 HTTP/2 requests before the failed create window
and 462 during it, at the configured 100,000-request keepalive limit.
The connection lifetime was eight hours and create batches contained 64
requests, with up to 1,024 streams allowed by the proxy. A loopback control
with NGINX 1.24.0 reproduced `NO_ERROR` (0) and recorded last-stream ID 199,999
at the same request limit. Raising only the limit to 200,000 let all 100,032
control requests complete. The metal logs retained the error code and
request counts. The last-stream ID comes from the loopback control.
Long-lived customer proxy connections can reach the same request limit.
[Proxy evidence](raw/min-light-128/goaway.json)
· [Follow-up on rotation and safe recovery](https://github.com/Lasdw6/Paperplanes/issues/110)
· [NGINX 1.24.0 keepalive handling](https://github.com/nginx/nginx/blob/release-1.24.0/src/http/v2/ngx_http_v2.c#L1277-L1289)

The two larger guest sizes each passed two 192-guest idle holds of 90 seconds
under the same 8× CPU and memory configuration. All guests passed file and
health checks, with zero host and VM cgroup OOM kills and zero full memory
PSI. All four holds recorded sustained full I/O pressure. The statistics
below come from the second hold at each size.

| Guest RAM | Guests held | Full I/O PSI p95 | Create p50 / p95 | Health exec p50 / p95 | Compute per sandbox-hour |
| --- | ---: | ---: | ---: | ---: | ---: |
| [256 MiB](raw/min-idle-256/report.json.gz) | 192 | 53.22% | 279.43 / 406.54 ms | 5.54 / 8.76 ms | $0.02520 |
| [512 MiB](raw/min-idle-512/report.json.gz) | 192 | 46.60% | 284.23 / 409.88 ms | 5.63 / 8.85 ms | $0.02520 |

## Admission ceilings on the measured host

The node has 384,487 MiB after its 2,048 MiB reserve. At 8×, the reported
total commitment limit is 1,092,274 MiB, including disk swap minus its
reserve. Each guest can back only its own RAM with swap. The monitor and
drive-cache allowances still consume the physical budget. The idle and
light runs sampled 786,431 MiB of free disk swap before their first creates
and at the end of their second 592-guest holds.
[First host sample](raw/viability-128/report.json)
· [Idle samples](raw/min-idle-128-retry/phase-timing.json.gz)
· [Light samples](raw/min-light-128/phase-timing.json.gz)

| Guest RAM | Total commitment per VM | Non-swappable commitment per VM | Guest ceiling at 1× / 2× / 4× | 8× upper bound on m7i |
| --- | ---: | ---: | ---: | ---: |
| 128 MiB | 776 MiB | 648 MiB | 96 / 192 / 384 | 593 |
| 256 MiB | 912 MiB | 656 MiB | 96 / 192 / 384 | 586 |
| 512 MiB | 1,184 MiB | 672 MiB | 96 / 192 / 384 | 572 |

The last column divides usable physical memory by the non-swappable
commitment because each result lies below the 768-vCPU bound at 8×. These
budgets include parked clones, and disk, network, descriptor and live
pressure checks can lower the count available for running guests. The
512 MiB cache floor leaves room for buffered writes and writeback. These
health and light probes do little sustained writing, and shrinking that
allowance would require validation with a write-heavy cohort.
[Nominal m7i and i7i admission ceilings](../2026-12-05/oversubscription.md#minimum-size-admission-ceilings)

## 2 vCPU and 2 GiB capacity by operator ratio

Each row uses the stock warm Burst profile with a 4 GiB disk and the indicated
CPU and memory ratios. Each cohort submits its creates together and runs
for at least 90 seconds and four cycles per guest. The idle workload probes exec.
The small workload runs two PBKDF2 workers and installs a local 1 MiB npm
package with an empty cache before each exec probe.

Healthy cohorts completed all creates and workload checks, retained every
VM through the hold, and showed zero OOM kills, zero full memory PSI and
zero sustained full I/O PSI. The timings retain isolated I/O stalls. Counts
below a tested admission boundary give measured lower bounds. The
configured 1×, 2×, 4× and 8× policies have CPU ceilings of 48, 96, 192 and
384 two-vCPU guests. Parked clones also consume that budget.

| CPU and memory policy | Healthy idle guests | Healthy small guests | CPU admission ceiling | Compute per observed idle guest-hour | Compute per observed small guest-hour |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1× | [≥24](raw/idle-1x/report.json.gz) | [48](raw/capacity-small-1x/report.json.gz) | 48 | $0.20160 | $0.10080 |
| 2× | [≥10](raw/idle-2x/report.json.gz) | [≥9](raw/small-2x/report.json.gz) | 96 | $0.48384 | $0.53760 |
| 4× | [≥9](raw/idle-4x/report.json.gz) | [≥24](raw/small-4x/report.json.gz) | 192 | $0.53760 | $0.20160 |
| 8× | [≥16](raw/idle-8x/report.json.gz) | [≥10](raw/small-8x/report.json.gz) | 384 | $0.30240 | $0.48384 |

Fixed-count 1× trials reached 48 running guests in both tiers. The
small-workload cohort passed the health checks, with 0.19% full I/O PSI p95
and zero sustained full I/O PSI. The idle cohort retained every guest and
completed its probes, with 5.51% full I/O PSI p95 and sustained full I/O
pressure during the hold. Both 49-guest trials returned HTTP 409 when CPU
commitment reached 96 vCPUs.
[1× fixed idle cohort](raw/capacity-idle-1x/report.json.gz)
· [1× fixed small cohort](raw/capacity-small-1x/report.json.gz)

Both 24-guest attempts at 8× idle completed all operations and retained the
cohort. They recorded sustained full I/O PSI, with p95 of 5.59% and 5.60%.
The largest idle hold in that latency sweep with zero sustained full I/O
PSI and zero full memory PSI had 16 guests.
[8× idle health and pressure measurements](raw/idle-8x/report.json.gz)

## 2 vCPU and 2 GiB launch-latency knees

Each policy and tier starts with 20 sequential creates, including full
workload cycles in the first five single-guest trials. A create regression
requires p50 to exceed its baseline by the larger of 10% or 25 ms and p95
to exceed its baseline by the larger of 20% or 20 ms. The harness also has
exec and workload latency gates. It repeats trials to confirm the highest
passing and first failing counts. The 8× small search reused the earlier
boundary counts as starting points.
[Harness method and thresholds](../../../bench/density/README.md#how-the-harness-finds-the-knee)

| Policy | Tier | Single-guest create p95 | Create p95 gate | Last latency pass / first fail | Create p95 at failing count | Trigger |
| ---: | --- | ---: | ---: | ---: | ---: | --- |
| 1× | [Idle](raw/idle-1x/report.json.gz) | 57.51 ms | 77.51 ms (1.35×) | 10 / 11 | 102.36–103.40 ms | create p50/p95 regression |
| 1× | [Small](raw/small-1x/report.json.gz) | 57.18 ms | 77.18 ms (1.35×) | 8 / 9 | 92.86–95.08 ms | create p50/p95 regression |
| 2× | [Idle](raw/idle-2x/report.json.gz) | 56.27 ms | 76.27 ms (1.36×) | 8 / 9 | 96.84–97.84 ms | create p50/p95 regression |
| 2× | [Small](raw/small-2x/report.json.gz) | 57.71 ms | 77.71 ms (1.35×) | 8 / 9 | 93.60–96.17 ms | create p50/p95 regression |
| 4× | [Idle](raw/idle-4x/report.json.gz) | 56.13 ms | 76.13 ms (1.36×) | 8 / 9 | 92.95–93.77 ms | create p50/p95 regression |
| 4× | [Small](raw/small-4x/report.json.gz) | 56.09 ms | 76.09 ms (1.36×) | 10 / 11 | 95.60–96.67 ms | create p50/p95 regression |
| 8× | [Idle](raw/idle-8x/report.json.gz) | 55.66 ms | 75.66 ms (1.36×) | 8 / 9 | 92.05–93.71 ms | create p50/p95 regression |
| 8× | [Small](raw/small-8x/report.json.gz) | 56.48 ms | 76.48 ms (1.35×) | 9 / 10 | 98.77–99.05 ms | create p50/p95 regression |

The 1× idle run resumed from an earlier controller disconnect using the
same host, build, profile and recorded baseline. At that policy, the
single-guest create p50 and p95 were 55.91 and 57.51 ms. The corresponding
thresholds were 80.91 and 77.51 ms. Both 11-guest attempts exceeded both
thresholds. All 24 guests in the two 24-guest attempts also stayed healthy
through their holds. Their create p95 was 144.96 and 154.11 ms. The
December 3 idle run had a 268.40 ms single-guest create p95 and a different
runtime configuration. The relative knees reflect their different baselines.
[1× idle report](raw/idle-1x/report.json.gz)
· [December 3 idle measurements](../../validation/density-2026-12-03.md#measured-knees)

In the 1× small workload, single-guest create p95 was 57.18 ms. The two
24-guest cohorts completed their workloads. They reached create p95 of
151.42 and 163.91 ms, with median workload cycles of 22.15 and 22.10 seconds
against a baseline of 21.77 seconds.
[1× small report](raw/small-1x/report.json.gz)

Across the first 11-guest attempt, server create critical-path p95 was
74.94 ms and node RPC p95 was 54.52 ms. The node's guest-ready path included
clone warmup at 21.79 ms p95 and clone flush at 17.57 ms p95. Server ready
write p95 was 14.83 ms, which included 11.88 ms p95 waiting for the writer.
The spans overlap. The node reported about 371 GiB available during the
hold, zero memory full PSI and zero host or VM cgroup OOM kills.
[1× idle phase timings](raw/idle-1x/phase-timing.json.gz)

## Hourly compute cost

Paperplanes BYOC prices use the Ohio m7i On-Demand compute rate of $4.8384
per host-hour divided by the number of occupied, passing slots. They
exclude Paperplanes fees, storage, networking and the benchmark runner.
[December 3 AWS price snapshot](../../../bench/density/aws-us-east-2.json)

Public rates checked December 5, 2026 give E2B and Daytona $0.13320 per
running hour for 2 vCPU and 2 GiB. Modal's price is $0.18990 for one physical
core, equivalent to 2 vCPU, and 2 GiB. Modal charges the greater of reserved
and used resources, so default idle usage can cost less than this allocation.
These figures exclude plan charges, discounts and credits.
[E2B pricing](https://e2b.dev/pricing) · [Daytona pricing](https://www.daytona.io/pricing)
· [Modal Sandbox pricing](https://modal.com/products/sandboxes)

| Matched passing workload | Cohort | Paperplanes BYOC | E2B | Daytona | Modal |
| --- | ---: | ---: | ---: | ---: | ---: |
| [Idle, 1×](raw/idle-1x/report.json.gz) | 24 | $4.84 | $3.20 | $3.20 | $4.56 |
| [Small, 1×](raw/capacity-small-1x/report.json.gz) | 48 | $4.84 | $6.39 | $6.39 | $9.12 |

These are estimated hourly totals for the largest healthy measured cohort in each workload.

## Tensorlake comparison

Tensorlake's BYOC announcement gives up to 1,000 sandboxes on i7i.metal-24xl
and describes the ceiling as workload-dependent. The published example
leaves guest sizing, activity and CPU and memory oversubscription ratios
unspecified. A matched density comparison requires those parameters on
the same host type. The [pricing comparison](../2026-12-05/oversubscription.md)
uses explicit compute and memory allocations.
[Tensorlake BYOC announcement](https://www.tensorlake.ai/blog/introducing-tensorlake-byoc)
