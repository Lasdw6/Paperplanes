# Paperplanes sandbox blast radius

| Scenario | What happened to the victim | Effect on neighbours and API creates | Result |
| --- | --- | --- | --- |
| Fork pressure | HTTP 200, exit 75. `EAGAIN` after 63 children. GET HTTP 200 `running`. | Exec 7.03 ms (1.10×), 0/514 failed. Create 274.22 ms (0.94×), 0/82 failed. | Pass |
| Guest memory exhaustion | HTTP 200, exit 137. `guest_oom_kills: 1`. GET HTTP 200 `running`. | Exec 7.36 ms (1.15×), 0/502 failed. Create 315.60 ms (1.08×), 0/78 failed. | Pass |
| All vCPUs busy | HTTP 200, exit 0. 2 vCPU workers finished. GET HTTP 200 `running`. | Exec 6.48 ms (1.01×), 0/511 failed. Create 288.83 ms (0.99×), 0/81 failed. | Pass |
| Guest disk full | HTTP 200, exit 75. `ENOSPC` after 4,126,146,560 bytes. GET HTTP 200 `running`. | Exec 6.36 ms (0.99×), 0/1563 failed. Create 276.20 ms (0.95×), 0/248 failed. | Pass |
| Heavy guest disk I/O | HTTP 200, exit 0. 1,384,120,320 bytes written and synced. GET HTTP 200 `running`. | Exec 5.88 ms (0.92×), 0/513 failed. Create 207.60 ms (0.71×), 0/82 failed. | Pass |
| Network pressure and blocked egress | HTTP 200, exit 0. 462,336 UDP sends, 0 delivered to the blocked receiver, blocked TCP probe timeout. GET HTTP 200 `running`. | Exec 5.78 ms (0.90×), 0/514 failed. Create 172.94 ms (0.59×), 0/83 failed. | Pass |
| Guest kernel panic | In-flight exec HTTP 500 `internal` (`internal error`). GET HTTP 200 `dead`. Next exec HTTP 410 `sandbox_dead` (`sandbox VM exited`). | Exec 6.26 ms (0.98×), 0/502 failed. Create 218.23 ms (0.75×), 0/80 failed. | Flag ([#137](https://github.com/Lasdw6/Paperplanes/issues/137)) |
| Guest agent request burst | 400 requests returned 89 HTTP 200, 311 HTTP 409 `conflict` (`sandbox guest operation limit reached`). GET HTTP 200 `running`. | Exec 6.21 ms (0.97×), 0/502 failed. Create 193.49 ms (0.66×), 0/81 failed. | Pass |
| Firecracker process killed | In-flight exec HTTP 500 `internal` (`internal error`). GET HTTP 200 `dead`. Next exec HTTP 410 `sandbox_dead` (`sandbox VM exited`). | Exec 6.25 ms (0.97×), 0/502 failed. Create 166.22 ms (0.57×), 0/81 failed. | Flag ([#137](https://github.com/Lasdw6/Paperplanes/issues/137)) |
| Concurrent long execs | 160 requests returned 4 HTTP 200 with exit 124, 152 HTTP 409 `conflict` (`sandbox guest operation limit reached`), 4 HTTP 503 `guest_queue_timeout` (`guest operation worker wait expired`), `Retry-After: 2`. GET HTTP 200 `running`. | Exec 5.67 ms (0.88×), 0/503 failed. Create 162.50 ms (0.56×), 0/81 failed. | Pass |

The 45-second baseline p99 was 6.41 ms for exec and 292.18 ms for API create. All 1,128 execs, 177 creates and 177 deletes succeeded. The per-scenario ceiling was 2× baseline for both p99s, with zero exec and create failures and at least 10 successful creates.

**8 passed and 2 flagged.** The two VM-exit scenarios exercise the same API error defect. [In-flight exec issue](https://github.com/Lasdw6/Paperplanes/issues/137)

## Isolation probes

| Probe | Observed | Result |
| --- | --- | --- |
| Allowlisted TCP control | connected | Pass |
| Host IP with live TCP listener | Guest TCP timed out with the control verified | Pass |
| EC2 metadata TCP | Guest TCP timed out with the control verified | Pass |
| Neighbour unique transit IP | Guest TCP timed out. The neighbour socket was in LISTEN state | Pass |
| Non-allowlisted egress to a live endpoint | Guest TCP timed out with the control verified | Pass |
| Host runtime API | The loopback API did not listen on the host IP | Pass |
| Private node API Unix socket | ENOENT | Pass |
| Neighbour fsynced marker file | Same path holds separate contents per guest; neighbour still reads its own marker | Pass |

## Leak checks and recovery

- All ten victim deletes returned HTTP 204. Each post-delete check found no remaining victim process or jail, cgroup, netns, TAP, veth, nftables entry, disk path or SQLite reservation. Checks completed in 117–147 ms. A fresh create, fsynced exec and delete completed in 191–229 ms after cleanup.
- No host OOM kills were recorded. All neighbour marker checks passed after victim removal.
- The final host check found no run-labelled sandboxes or customer VMs. SQLite had zero active rows and returned `ok` from `quick_check`. The fixture veth and namespace keeper were gone. The stock warm pool still had internal resources.
- EC2 terminated the leased host and deleted the two EBS volumes and network interface. The tagged security group and key pair were removed, and the audit found no active Spot request or Elastic IP. [AWS teardown audit](blast-radius-2026-12-08-evidence/aws-nested-cleanup-audit.json)

## Environment and provenance

- Run `d0d30f8d-489a-44a8-8f65-c160393e966d`, 2026-12-08T08:16:48Z to 2026-12-08T08:21:57Z, on one EC2 c8i.4xlarge Spot instance in `us-east-2c` with 16 vCPUs, 31,549 MiB RAM and Ubuntu 24.04.5. Nested KVM, cgroup v2 and Firecracker 1.14.1. The OS and SQLite shared a 48 GiB gp3 volume. Sandbox data used a 160 GiB gp3 XFS volume with reflink enabled. The latency figures apply to this nested-KVM setup. The suite measures isolation and containment.
- Five neighbours reserved two vCPUs, 1 GiB RAM and 4 GiB disk each. Together with a victim and a canary, customer sandboxes could commit 14 of the 16 vCPUs, leaving two vCPUs of headroom for runtime activity. Stock admission and warm pools were enabled.
- The prior full run with six neighbours had one failed create out of 250 during disk fill. The API returned HTTP 409 `capacity_exceeded` (`sandbox capacity reached`) with `scope=host, resource=vCPU, current=15, limit=16`. A two-vCPU canary could not fit at that commitment. The victim reached `ENOSPC` in both runs. [Six-neighbour raw evidence](blast-radius-2026-12-08-evidence/nested-six-neighbours.tar.gz)
- The public source installer built runtime revision `61750d40025391739fb38da7e228c8628c94a415` with Rust 1.100.0. The benchmark used the harness changes committed as `c9ab11c0eafc0977931b78c9276e12419c11899a`. The executable, guest kernel and rootfs hashes, host configuration, package versions and applied harness diff are in the evidence. [Install instructions](../install.md) · [Host provenance](blast-radius-2026-12-08-evidence/nested-five-neighbours/environment.txt) · [Exact harness diff](blast-radius-2026-12-08-evidence/nested-five-neighbours/harness.patch.gz) · [25 Node and five Python tests on Linux](blast-radius-2026-12-08-evidence/nested-verification.txt)
- The earlier metal attempt saw five capacity errors and two Spot quota errors across three zones. The Standard Spot limit was 32 vCPUs and the smallest offered x86-64 metal type required 48. The nested Spot host allocated on its first attempt. [AWS provisioning evidence](blast-radius-2026-12-08-evidence/aws-provisioning.json) · [Earlier teardown audit](blast-radius-2026-12-08-evidence/aws-cleanup-audit.json)

## Harness corrections

- The collector now reads namespace handles from the node's systemd mount namespace. The fixture keeps its test namespace alive with a process, which avoids changing `/run/netns` mount propagation. The first two preflights exposed those interactions. The tagged recovery run cleared the failed preflight's sandbox resources after the services restarted.
- The neighbour control verifies the actual listening socket inside its namespace. The stock input firewall blocks a local TCP handshake there. The check now keeps the firewall in place. [Preflight evidence](blast-radius-2026-12-08-evidence/harness-preflights.tar.gz)

## Raw measurements

- [HTTP outcomes and resource checkpoints](blast-radius-2026-12-08-evidence/nested-five-neighbours/report.json.gz)
- [Every measured exec and API create or delete](blast-radius-2026-12-08-evidence/nested-five-neighbours/events.jsonl.gz)
- [Host CPU, memory, I/O and pressure samples](blast-radius-2026-12-08-evidence/nested-five-neighbours/host.jsonl.gz)
- [Initial host inventory](blast-radius-2026-12-08-evidence/nested-five-neighbours/before.json.gz) · [Final host inventory](blast-radius-2026-12-08-evidence/nested-five-neighbours/after.json.gz) · [Runtime error log](blast-radius-2026-12-08-evidence/nested-runtime-errors.log)
