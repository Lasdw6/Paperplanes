# Bare-metal sandbox density

A density knee is the highest measured concurrent VM count that passes before the first degraded count. The report is specific to the machine, storage, runtime build, active profile limits and workload. Run each tier separately on a dedicated bare-metal host with a separate Linux runner.

| Tier | VM | Workload and observations |
| --- | --- | --- |
| `agent` | Stock 1 vCPU / 1 GiB / 4 GiB warm agent | Install and verify a fixed 1 MiB local Debian package, run two PBKDF2 workers, and probe exec. Use this tier for the [reliability soak](../reliability/README.md). |
| `idle` | 2 vCPU / 2 GiB / 4 GiB, warm Burst | Create a burst and keep every VM running. Probe with a short exec every 5 seconds. Measure create, exec, per-VM Firecracker RSS, VM cgroup charges and host memory headroom. |
| `small` | Same warm Burst profile | Run two fixed PBKDF2 workers, then install a fixed 1 MiB local npm package with an empty npm cache and issue a short exec. Repeat throughout the hold. Setup copies npm from the pinned runner using the sandbox file API, keeping the released guest image and the stock deny-by-default policy. The local package keeps workload bytes constant. This tier exercises CPU and disk. |
| `min-idle` | 1 vCPU / 128, 256 or 512 MiB / 4 GiB, stock warm guest image | Verify a binary file write/read after create and run a health exec every five seconds. |
| `min-light` | Same minimum-size profile | Read and validate the file in a fresh memory-capped Node process before each health exec. |
| `large` | 8 vCPU / 16 GiB / 20 GiB, cold DAX | Install Bun 1.3.14 and shallow-fetch the pinned OpenCode revision once per VM. Repeat `bun install` and `bun turbo typecheck --concurrency=2` with fresh dependencies and a fresh Bun package cache each cycle. Issue a short exec between cycles. The fixture comes from the [pinned ComputeSDK workload](https://github.com/computesdk/benchmarks/blob/5cf32d05b39e97a15072cf1b546dba7117d84a85/benchmarks/scripts/dax-benchmark.sh) and uses the bundled image's system packages. |

The large tier limits Turbo task concurrency to two after the default workload exhausted a single 16 GiB guest on c5d.metal. The report records `typecheck_concurrency`. Start with a fresh baseline when changing concurrency so the baseline and density steps measure the same workload. [c5d.metal evidence](https://github.com/Lasdw6/Paperplanes/issues/79#issuecomment-7447386330)

## How the harness finds the knee

1. Establish the same-host baseline with 20 fresh single-VM rounds. Each latency-scored density step repeats concurrent creates and fixture setup on fresh cohorts of the requested size. Divide the configured hold across enough rounds to collect at least 20 observations of each metric. Each round starts the workload together and completes at least four cycles per VM. The combined cohort hold is 300 seconds by default. Active guests run continuously within each round and issue the short exec between cycles because the runtime allows one guest operation per VM. Health-only and capacity-only runs keep a single cohort for the full hold.
2. Step through 2, 4, 8, 16, 32, 48, 64 and 96 where applicable, plus counts at 1×, 2×, 4× and 8×. The default sweep includes one VM above the smaller of the installed server and profile caps. On an operator-configured runtime, the targets use the logical CPU count reported by node admission. Older releases use unique online socket/core pairs from `lscpu`. The report records that choice in `cpu_ratio_denominator` and includes any observed runtime policy. Set each policy on the node before starting its run.
3. Compare nearest-rank p50 and p95 from 20 evenly sampled observations per metric on both the baseline and the cohort. For repeated work within a guest, retain up to four evenly distributed observations before sampling across guests. Increases must exceed both the p50 threshold of 10% and the p95 threshold of 20%, with each threshold raised to its absolute floor if needed. Create uses floors of 25 ms and 20 ms. Exec uses 5 ms and 20 ms. Fixture setup uses its single-guest p95−p50 spread for both floors, with a minimum of 1 ms. This requires the measured shift to exceed the normal baseline spread for the same fixture. The small and large tiers keep the strict 15% median threshold for the sum of their completed cycle phases. The report retains each round's timings and health evidence. Older latency reports cannot be resumed for measurement under this sampling rule.
4. Sandbox/API errors, failed commands, VM loss, OOM kills and timeouts fail the health grade. Fail a hold when host full-memory stall time exceeds 0.5% of the whole hold or 5% of any sample interval. Both use changes in `/proc/pressure/memory`'s cumulative `full total` value. The hold threshold catches sustained stalls, and the interval threshold catches short severe stalls while allowing isolated microsecond-scale blips. Fail sustained swap-in above 1,024 pages per second in two consecutive intervals and full I/O PSI above 5% in two consecutive hold intervals. These checks apply to every tier, including `--health-only` and `--capacity-only`. The `held` grade tracks whether the entire cohort was present throughout a recorded hold. The `healthy` grade adds operation success, OOM and pressure checks. Latency thresholds affect the sweep result separately. Retry a failed baseline trial once and retain both attempts. Missing host telemetry, an unverified host/API pairing or a baseline that fails again invalidates the run.
5. Continue past an isolated failing trial. Require two failed attempts at a count before ending the ascending sweep, then bisect its interval with the preceding pass. Require two passing attempts at the reported lower boundary as well. A third attempt resolves a split result. A fully passing custom sweep reports a confirmed lower bound. Each ratio row gives the target and the highest measured passing count within the cap. A stock admission limit can censor the higher ratios.

Use `--resume OLD_DIR --out NEW_DIR` to reassess a completed run and continue the sweep using its original trials and host samples. For a lost controller, retain only saved trials and set `checkpoint_recovered_at` after verifying that the old controller has exited and the sandbox inventory is empty. The harness checks the host, profile, runtime binaries and capacity references before reusing those measurements.

The default latency knee includes concurrent create bursts. A create-bound knee can precede steady-state CPU or disk limits. For release soak calibration, use `agent --gate-sizing`. The report records a `steady-state` knee policy based on health, exec and fixture latency, and the median duration of completed install and test cycles. For cycles, degradation means a median increase above 15%. Each step's concurrent create p50 and p95 remain visible alongside its burst latency grade. A burst latency regression leaves the steady-state grade intact. Failed creates still fail the health grade.

Use the same runner, its transport, image, stock profiles and capacity limits in every paired run. The fleet starts with an empty customer sandbox inventory and can retain the runtime's internal paused clones. The collector includes those clones in host resource totals. Warm adoption keeps the original jail and cgroup IDs, so the harness checks the observed running cohort size against successful creates and retains those host IDs through each round.

Run the agent controller against its loopback stub before allocating a fixture.

~~~sh
node bench/density/run.mjs agent --gate-sizing --dry-run --out density-stub
~~~

The stub drives all 20 baseline trials, injects a failure to exercise the retry, and confirms a two-guest cohort. Its report is marked as a dry run and is rejected as soak input.

Use `--capacity-only --counts N,M` with `idle`, `small`, `min-idle`, or
`min-light` to measure fixed cohorts near an admission ceiling. The harness runs the typed workload and
checks create success, survival, OOM counters and full host pressure. It
records latency and I/O PSI for each cohort. This mode evaluates each count
once without a single-guest baseline or a latency knee, and continues to
the next requested count after a cohort fails its health grade.

### Attribute the limit

`report.json` stores the installed profile, runtime binary SHA-256, service arguments, workload/hold metrics, phase-level counters and binding-resource evidence at the first failed count. Each assessed step includes `grades.held` and `grades.healthy`. A null `held` means there was no recorded hold. `host.jsonl` records timestamped PSI totals, CPU ticks including steal, host and per-VM cgroups, memory events and RSS, filesystem free space, device I/O, per-interface counters and TCP stats, open files, netns inventory and available runtime journal events. The two files join on sampler sequence and sandbox ID. `summary.md` gives the staircase at a glance. Treat IDs and journal text as internal data.

| Suspect | Check against the previous passing step |
| --- | --- |
| CPU | Host busy and CPU `some` PSI rise together, with more runnable tasks. Compare steal, cgroup CPU throttling, and the CPU/typecheck phases to separate VM quotas, host contention and noisy neighbors. |
| RAM | Compare host MemAvailable, memory `full` PSI, swap, reclaim and OOM counters with each guest's reservation and the cgroup anon/file charge. Snapshot mappings can count shared pages in multiple VMM RSS totals. Compare summed RSS with the aggregate cgroup charge increase and host MemAvailable change. A small resident footprint shows physical memory savings. Admission still reserves guest RAM against host capacity, so call it effective overcommit only if admitted guest allocations actually exceed usable host RAM without pressure. |
| Disk bandwidth or IOPS | Compare device p95 MiB/s and IOPS with the provisioned volume and instance limits, and cgroup `io.stat`, `io.max`, reclaim and `io.pressure` with install latency. A hit on the cgroup byte limit can occur while the device has headroom. Compute device and cgroup rates over the same time range. |
| Network | Compare uplink byte/s, drops and TCP retransmits with DAX fetch/install and the configured NIC limit. Verify registry/peer pacing separately when transfers slow below line rate. The runner can also add transport delay, so capture its CPU and steal when the runtime spans stay flat. |
| Runtime | Read the API capacity scope and rejected operation. Compare profile/server limits, the TAP/netns inventory or network errors, process/system FD use and SQLite `admit_store_wait`/`admit_commit` against total create time. Bind the host scope to RAM or disk using the node admission log and the sampled reserves. Report the binding resource as undetermined if signals remain ambiguous. |

Record whether [PR #46](https://github.com/Lasdw6/Paperplanes/pull/46) is present in the **installed** build. With refillable credits, separate create/setup from steady hold and look at the repeated install cycles after the initial burst. Compare the provisioned physical disk, parent cgroup bytes/s and the per-guest sustained allowance. Physical IOPS caps are opt-in in #46. Leave credits, IOPS settings, disk engine, systemd defaults, network pool and memory reserves at the deployed values. Keep pre-#46 and post-#46 results separate. No cache flush or guest sysctl override is part of the run.

## Run on metal

The small tier expects a Node.js runner distribution with `lib/node_modules/npm` under the same install prefix as `bin/node`. The harness resolves the real Node executable before looking for npm, so a separate system npm on `PATH` does not supply the fixture. Use the pinned Node.js distribution archive on the runner.

Use the [runtime install procedure](../../docs/install.md), a dedicated empty fleet, its production Firecracker/image, and a private HTTPS endpoint or loopback tunnel. Run the API and sampler against the same physical node. The collector requires Linux cgroup v2, PSI, Python 3.11+, and noninteractive SSH access to the specific root-owned sampler as root via `sudo -n`. The AWS reference volume is one 640 GiB gp3 with 6,000 IOPS and 500 MiB/s on the sandbox filesystem. Check the effective block device in the metadata and record aggregate instance limits if those are lower.

On the dedicated metal host, run the three-minute mount namespace churn test to exercise `/proc/<pid>/mountinfo` reads during process exit. The test reports the number of namespaces and successful reads.

```sh
cd bench/density
sudo env PAPERPLANES_TEST_MOUNTINFO_CHURN=1 python3 -B -m unittest \
  test_host.ProcessReadTest.test_read_mountinfo_while_private_mount_namespaces_exit
```

Set `tier` to `idle`, `small` or `large` on each machine. On the metal host, from the runtime checkout:

```sh
sudo bash bench/density/prepare-host.sh "$tier"
```

The command reuses the installed tier profile when present. It otherwise derives Burst from the installed agent profile or calls the existing DAX profile helper. It changes the workload allocation/image as needed and inherits the installed profile admission limit. A fresh default install has server `max_sandboxes=64` and the stock agent profile has `max_per_node=16`. The historical 100-way Burst comparison used a different deployment declaration. Keep actual deployed limits when measuring production density.

On the separate runner, use Node 24.23.0 and set `PP_BENCH_URL`, `PP_BENCH_OPERATE_TOKEN` and `PP_BENCH_ADMIN_TOKEN` through the runner's secret store as for [ComputeSDK](../computesdk/README.md). Set `METAL_SSH` to the verified SSH destination (e.g. `bench@metal.internal`). An operator authorizes deletion of the ephemeral VMs for this run with the explicit flag.

```sh
npm ci --prefix clients/node --ignore-scripts
node bench/density/run.mjs "$tier" --host "$METAL_SSH" \
  --host-script /usr/local/libexec/paperplanes-density-host.py \
  --disk-mib-s 500 --disk-iops 6000 \
  --out "density-$tier-$(date -u +%Y%m%dT%H%M%SZ)" --approve-delete-created
```

Adjust the disk reference values to match the observed volume. Supply `--uplink IFACE --uplink-mbit-s RATE` if the measured network ceiling is known. These values affect attribution only. Use `--profile ID` for a matching already-installed profile and install the collector with the same host command. A run uses the same pooled Node HTTP client as ComputeSDK. Its own runner retains all VMs for each hold, records v0 errors and labels owned sandboxes for cleanup. Existing `pp_create`, `pp_exec` and `pp_exec_stats` events are captured when the shipped log level emits them. Higher-volume debug logging belongs in a separate diagnostic pass.

Each new cohort starts after the preceding run's owned guests are gone. Cleanup lists only to identify this run's unique label and deletes only those IDs with operator approval. The API also protects `ppr.ignore`. After a hard runner interruption, review the run ID in `report.json` and authorize recovery on the same dedicated API:

```sh
node bench/density/run.mjs --cleanup-run "$RUN_ID" --approve-delete-created
```

Small-tier fixture setup stages npm in groups of up to eight VMs to limit simultaneous file uploads through the private proxy. Use `--setup-batch N` to change that limit, for example `--setup-batch 4` for a proxy with tighter upload capacity. Each new small trial records its effective batch size. All VMs still start the timed small workload together.

For the minimum guest check, prepare and test 128, 256 and 512 MiB profiles.
Pass the memory in MiB as the second argument to `prepare-host.sh`, and pass
the same size to the runner with `--guest-memory-mib`. Use `--counts 2` for
the initial viability runs. Each trial checks file integrity, guest OOM
counters, and at least four health cycles per VM. Minimum-size holds spread
their probes across the five-second interval. The light workload uses a Node
heap ceiling equal to one eighth of the guest RAM and records that ceiling in
the report.

Minimum-size tiers require a runtime that exposes `node_diagnostics.capacity`.
Set `PP_NODE_CPU_OVERSUBSCRIPTION` and `PP_NODE_MEMORY_OVERSUBSCRIPTION` in the
`paperplanes-node` systemd service environment for each trial, even for the
1× control. Verify the ratios in the report. Ratios above 1× for memory
require enabled disk swap and memory PSI. The runner records the standalone
fleet (server) and profile count limits separately under `admission_limit`.
[Runtime configuration](../../docs/install.md#configure-host-and-workload-capacity)

To measure standing density at the smallest passing size, run `min-idle` and
`min-light` with `--health-only --create-batch 64` and enough sandbox storage
for the full cohort. Health-only runs retain latency and workload timings and
use the same operation, OOM and full PSI checks described above. The runner
batches post-hold guest OOM probes separately from
timed workload cycles. Report these holds alongside the separate burst
results and keep the network, disk, and warm-pool settings in the evidence.

For a large-tier diagnostic run, add `--large-diagnostics`. `guest.jsonl` records filesystem space, inodes, guest OOM counters and cache directory identities before and after each cycle. It also records both complete typecheck output streams. The runner reads those streams from guest shared memory after measuring the command. The extra probes are outside the install and typecheck timings. Archive this sidecar separately and review it before publication.

`host.jsonl` records the configured launch-credit capacity and refill rate. It includes live node allowance and exact per-instance grants when the installed runtime exposes them. On earlier releases it also reads the configured Firecracker writable-drive bucket. The minimum pacing bucket can mask small grants, so those observations carry an upper bound.

## Proxy transport

Each baseline and density cohort starts with a fresh HTTP pool. Size the
dedicated proxy's request limit above the requests sent by the busiest
connection in one cohort, including inventory, creates, setup, the hold
and final probes. Size the age limit above the full elapsed cohort. Apply
the same settings in paired runs. The [NGINX server include](nginx-keepalive.conf)
starts at 200,000 requests, one hour of connection age and 75 seconds
idle. Keep those limits finite and use the
[production defaults](../../docs/architecture.md#http-latency-diagnostics)
for customer traffic.

Define this format inside NGINX's `http` block before including the fragment
in the private TLS `server` block. Validate the configuration with
`nginx -t`. Archive the corresponding access log with the report.

```nginx
log_format paperplanes_density '$msec connection=$connection request=$connection_requests status=$status';
```

`report.json` retains each cohort's highest observed response ordinal per
proxy connection and the HTTP/2 GOAWAY codes with timestamps. A GOAWAY
during a measured cohort invalidates it even if all refused requests
recover. The runner saves the transport evidence, cleans up the owned
VMs, and stops the sweep before recording a capacity knee. For a diagnostic
run, use Node's HTTP/2 trace to capture the peer's exact last stream ID
alongside its GOAWAY code. In Bash, attach this redirection to the density
command and keep the filtered trace with the report.

```bash
NODE_DEBUG=http2 node bench/density/run.mjs ... \
  2> >(awk '/^HTTP2 [0-9]+: .*goaway [0-9]+ received \[last stream id: [0-9]+\]/ { print; fflush(); next }
            !/^HTTP2 [0-9]+:/ { print > "/dev/stderr" }' > density-goaway.log)
```

Run the loopback transport control with
`node --test bench/density/transport.test.mjs`. It sends a code-0 GOAWAY
at a fixed request budget during an active wave and verifies the transport
classification without needing a metal host.

## Measured results

The December 6 m7i report contains the 1×, 2×, 4× and 8× idle and small
trials, minimum-size idle and light holds, and compute costs.
[December 6 capacity and latency measurements](../../docs/benchmarks/2026-12-06-m7i-oversubscription/README.md)

The December 3 report includes large-tier and additional instance results.
[December 3 benchmark archive](../../docs/validation/density-2026-12-03.md)

Record instance model and AZ, physical cores and logical CPUs, RAM, kernel, runtime revision and hashes, filesystem and storage provisioned rates, runner shape and transport, and the test date. Keep a production policy variant per report. Price the measured results with the [cost model](cost.md).
