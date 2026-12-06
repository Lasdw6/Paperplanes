# {{title}}

{{eligibility}}

## Monthly runtime availability

Paperplanes targets **99.9% availability per UTC calendar month** for self-hosted deployments with at least two On-Demand hosts in distinct availability zones. A single host and Spot capacity receive no availability SLO. The deployment needs routing that can reach a healthy host and enough capacity on the surviving hosts to serve the workload.

One scheduled minute is good when an external client can create a fresh sandbox and verify an exec result within that minute through the normal placement and failover path. The SLI is good minutes divided by scheduled minutes. Failed and unobserved minutes consume the 0.1% budget, including during upgrades. A 30-day month permits **43 minutes 12 seconds** of unavailable or unobserved time.

{{availability}}

### What the deployment can survive

| Failure | Fresh work and surviving sandboxes | Affected sandboxes |
| --- | --- | --- |
| One host lost | A healthy host can take new work if routing moves traffic and remaining capacity is sufficient. Its existing sandboxes keep working. | Running VMs on the lost host stop. In-memory state and host-local storage have no cross-host recovery guarantee. |
| One availability zone lost | A healthy host in another zone can serve fresh work when routing and required shared dependencies remain reachable. | Sandboxes in the lost zone are unavailable. Single-zone storage and state can be lost or inaccessible. |
| Rolling upgrade | Drain and upgrade one host at a time while another can accept new work. | A sandbox still running on a node that restarts stops. Drain or finish that work before restarting the node. |
| Spot reclaim | The eligible On-Demand hosts keep serving when optional Spot capacity is reclaimed and they can carry the load. | Sandboxes on the reclaimed Spot host stop. Replacing one of the two required On-Demand hosts with Spot makes the deployment ineligible. |
| Both hosts, a regional outage, or an unavailable shared dependency | The two-host layout cannot absorb these failures. It also cannot serve more work than the surviving hosts can admit. | Availability follows the affected hosts and dependencies. |

The single-host fault matrix below measures local recovery and sandbox continuity. It cannot verify host or AZ failover, a rolling upgrade, or service continuity across a Spot reclaim.

## Environment and provenance

{{environment}}

## Service-level indicators

Steady state excludes injection, recovery, and reconciliation windows. The all-windows column includes the planned outages.

- Create success requires a running sandbox and a valid test ID. The report gives success over all attempts and success after removing typed capacity rejections.
- Exec success requires the expected exit and output. An explicitly requested deadline counts as success when the guest returns the expected timeout. Create and exec latency use the runner's monotonic clock and nearest-rank percentiles of successful attempts.
- Upload success requires acknowledgement. Download success also requires byte equality. Delete success requires acknowledgement and separately counts requests that found the sandbox already absent.
- Hosted lease extension succeeds when the runtime acknowledges the new deadline, the sandbox is running past the original deadline, and it expires at the new deadline.
- Survival divides unexpected deaths by observed live and parked sandbox-hours. The table separates planned losses and gives the one-sided 95% upper rate when no unexpected deaths occur.
- Control-plane outage continuity measures successful exec and file operations on already-running sandboxes while the Pilot gateway connection is confirmed down. Marker probes verify that the same sandboxes kept serving.

{{slis}}

### What drives exec tail latency

{{exec_tail}}

{{host_interruptions}}
## Fault matrix

{{faults}}

## Evidence and disposition

{{disposition}}
