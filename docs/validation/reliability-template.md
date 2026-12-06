# Release reliability report

Use the [release checklist and report generator](../reliability/README.md) for new versioned release reports.

## Build and test environment

- Release tag, runtime Git SHA, binary and guest image SHA-256, kernel and Firecracker versions
- Host model, KVM, physical and logical CPUs, RAM, storage filesystem, device and observed limits
- Runner model, network path and clock offset between runner and host
- Stock profile, admission caps, warm and networking pool defaults
- Density artifact, last pass / first degradation, limiting resource and whether the knee is bounded
- Requested and achieved knee fraction, role lanes, measured duration and test date
- Run ID and links to report.json, summary.md, events.jsonl, host.jsonl and fault evidence

## Results

| SLI | Steady state | All windows | Target | Result |
| --- | --- | --- | --- | --- |
| Create success | successful / eligible | successful / eligible | ≥99.9% | |
| Capacity rejection by scope | rejected / attempts | rejected / attempts | ≤0.1% | |
| Create latency p50 / p99 / p99.9 and N | | | ≤300 / 1,000 / 2,500 ms | |
| Exec success and customer deadlines | successful / attempts, timeout count | successful / attempts, timeout count | ≥99.95% | |
| Unexpected deaths per 1,000 sandbox-hours | deaths, observed hours, rate, interval or bound | deaths, observed hours, rate | ≤1 steady state | |
| Recovery | | see faults | per-scenario budgets | |
| Leak checkpoint | | affected resources | zero residuals | |
| Crash disk integrity | | matching checksums and clean filesystems / eligible disks | 100% | |

## Fault results

| Fault | Expected behavior | Observed behavior and failed assertion | Recovery / budget | Lost or surviving sandboxes | Leaks / integrity | Evidence and issue | Outcome |
| --- | --- | --- | --- | --- | --- | --- | --- |
| SIGKILL node | Reclaim old fleet, warm pool restored | | / 90 s | | | | |
| SIGKILL server | Preserve data plane VMs, reconcile writes | | / 30 s | | | | |
| SIGKILL random VMM | Lose only victim, reclaim its resources | | / 60 s | | | | |
| Restart node | Reclaim old fleet, warm pool restored | | / 90 s | | | | |
| Restart server | Preserve VMs and guest data | | / 30 s | | | | |
| Reboot host | Reconcile old fleet, recover warm pool | | / 180 s | | | | |
| Abrupt host loss | Reboot checks plus offline disk integrity | | / 180 s | | | | |
| Full sandbox filesystem | Reject unsafe creates, release capacity after freeing disk | | / 60 s | | | | |
| Full state filesystem | Safe errors, valid database, resume writes | | / 60 s | | | | |
| SQLite fsync failure or read-only | Safe errors, valid database, resume writes | | / 60 s | | | | |
| Pilot/control-plane loss | Local creates and exec stay available | | / 10 s | | | | |
| Runner network loss | Independent path remains healthy, runner reconnects | | / 30 s | | | | |
| Simulated Spot notice | Observe consumer, report drain and serving behavior | | / 30 s | | | | |
| In-place upgrade | Verify new version, catalog integrity and recovery | | / 180 s | | | | |

## Resource and integrity evidence

Record before / after checkpoints and unit generations. Account for warm pool inventory and normal SQLite tombstones. Include VMMs, TAP/netns/veth slots, cgroups, recorded disk limits, unacknowledged and pending SQLite rows, jail directories and mounts. Give the observed PSI, RSS, FDs, conntrack, free blocks and I/O trends, and explain measurement gaps. Identify which disk-credit claims are supported by evidence and the launch credit balance, cumulative grants and refill bounds.

Include the offline disk sample count, probe hashes, filesystem check results, and the interval between crash, disk inspection and runtime startup. Record clone-init hook revision, invocation, result and evidence.

## Release gate

- Budgets consumed and any missed target
- Observability gaps, skipped or unsupported scenarios, and confidence limits
- Known issues, reproduction evidence, and fixes or mitigations under review
- Pass, flagged or incomplete
- Owner decision for any release with flagged results
