# Sandbox blast radius

Run the suite on an empty, disposable Ubuntu 24.04 EC2 Spot host in
`us-east-2` with working KVM, cgroup v2, nftables, and a dedicated XFS
sandbox volume. Use bare metal or enable nested virtualization on a supported
EC2 instance type. Record which was used. The [reliability host collector](../reliability/host.py)
provides the physical inventories, SQLite checks, and scoped VMM fault.
Use the [stock installer](../../docs/install.md) and record the installed
revision, release provenance, instance type, and volume configuration.

Use a dedicated EC2 allocation with a run-specific tag, a host-side shutdown
backstop, delete-on-termination volumes, and metadata enabled with IMDSv2
required. Restrict inbound access to the operator's SSH address. Permit no
shared application traffic. Use the `pprplanes` profile and record a teardown
audit for the run's instance, volumes, network interfaces, Spot request,
and any dedicated keys or network resources.

## Run on the host

Install Node.js 22 or later and keep the checkout's `bench/blast-radius`,
`bench/reliability`, and `bench/density` directories together. The preparation
script derives two profiles from the installed `agent` profile. Both reserve
2 vCPUs, 1 GiB RAM and 4 GiB disk. The victim profile allows a single TCP
destination for the isolation control. The rest of its egress uses the same
deny-by-default policy as the neighbour profile.

```sh
sudo bash bench/blast-radius/prepare-host.sh --dedicated-host

sudo --preserve-env=PP_BENCH_URL,PP_BENCH_OPERATE_TOKEN,PP_BENCH_ADMIN_TOKEN \
  node bench/blast-radius/run.mjs --local --out /tmp/blast-radius-run \
  --approve-faults --approve-delete-created
```

Set the two scoped runtime tokens in the shell from the host's secret store.
`PP_BENCH_URL` defaults to `http://127.0.0.1:8080`. The run requires a new
output directory and an empty API, node inventory and SQLite inventory.
At the start, verify the host can reach EC2 metadata over TCP. The probe
attempts a connection without requesting a token or metadata.

The default is 20 neighbours. Budget for one additional victim and one
create canary at the same time. With stock CPU admission, a 16-vCPU host
can admit at most eight of these two-vCPU profiles. Leave room for internal
warm-pool commitments. Five neighbours, one victim and one canary reserve
14 vCPUs on a 16-vCPU host. Verify memory and disk headroom too.

Other defaults are a 45-second baseline, zero neighbour exec and
API create failures, and a p99 ceiling of 2× baseline for both operations.
Adjust these with `--neighbours`, `--baseline-seconds`, `--failures`, and
`--p99-ratio`. Set `--hold-seconds` for the ordinary pressure windows and
`--disk-seconds` for the longer fill window. The default minimum of 10
successful API creates per window is configurable with `--min-create-samples`.
The report includes the sample counts. With fewer than 100 observations, the
nearest-rank p99 is the highest observed latency. `--only` accepts a
comma-separated subset of scenario names for a targeted rerun.

| Scenario | Evidence that the condition occurred |
| --- | --- |
| `process-exhaustion` | A guest UID reaches a 64-process limit under bounded fork pressure. The run records the kernel's EAGAIN and child count. |
| `guest-oom` | The allocator exhausts guest memory. The guest OOM counter and API diagnostic are recorded with the VM's host cgroup memory limit, peak and OOM counters. |
| `cpu-saturation` | Two guest workers spin together. The VM cgroup's CPU usage and throttling counters are sampled. |
| `disk-full` | A file on the victim's guest root filesystem hits ENOSPC. Its API exec response includes the write count and error. |
| `disk-io` | Sustained writes and fsyncs against an 8 MiB guest file change the VMM's cgroup I/O counters. |
| `network-pressure` | Bounded UDP sends reach the victim TAP. The owned test subnet's receiver counters and a TCP probe verify blocked egress. |
| `guest-panic` | The dedicated victim triggers its guest kernel's SysRq crash. The API exec response and subsequent sandbox state are checked. |
| `guest-request-burst` | 400 valid exec and file requests exercise the public API, node and vsock agent on one sandbox. The runner records exact results and matches file contents. |
| `kill-vmm` | The host collector verifies the exact benchmark VMM's cgroup and uses a pidfd to terminate it while a victim exec is in progress. |
| `concurrent-long-execs` | 160 long requests hit one sandbox. The runner checks accepted exec deadlines, explicit admission responses and neighbour progress. |

The network fixture uses two IPv4 TEST-NET addresses on a local veth peer.
The host connects to both TCP listeners and the victim must reach the
allowlisted address. A separate listener in the first neighbour's namespace
provides a live target at its unique transit address. The collector verifies
the listening socket in that namespace with the firewall in place. Guests use
the same guest-facing IPv4 address in their respective namespaces. A file probe
checks for the first neighbour's fsynced marker at the same path in the victim.
Each neighbour also has its own marker throughout the latency measurements.

The reported window includes the pressure and, for short faults, an
observation period through the configured hold. A separate API lane creates
and deletes a canary throughout that window. Following victim deletion, the
collector verifies the scoped process, cgroup, netns, TAP, veth, nftables
state, jail disk and SQLite reservation. It records the elapsed time from
verified cleanup to the first fresh create that also passes a synced exec.
The ceilings for cleanup and recovery default to 30 seconds each.

`report.json` holds the measured outcomes, HTTP response bodies, physical
IDs, budgets, cleanup and recovery data. `events.jsonl` records every
measured neighbour and canary attempt and the two burst workloads.
`host.jsonl` contains timestamped host memory, CPU, PSI and I/O counters.
`summary.md` is generated from the same results. A flagged result means
a check observed a failure. An incomplete result means the fault,
measurement or required control could not be established. The report
applies to the recorded configuration and workloads, including the sample
count and time spent under each condition.

The runner handles ordinary interruption and removes sandboxes bearing its
run label. If it loses the control channel, resume cleanup on the same host:

```sh
sudo --preserve-env=PP_BENCH_URL,PP_BENCH_ADMIN_TOKEN \
  node bench/blast-radius/run.mjs --local --out /tmp/blast-radius-recovery \
  --cleanup-run "$RUN_ID" --approve-delete-created
```
