# Paperplanes sandbox blast radius

| Scenario | What happened to the victim | Effect on neighbours | Result |
| --- | --- | --- | --- |
| Fork pressure | No victim launched | No measurement | Incomplete |
| Guest memory exhaustion | No victim launched | No measurement | Incomplete |
| All vCPUs busy | No victim launched | No measurement | Incomplete |
| Guest disk full | No victim launched | No measurement | Incomplete |
| Heavy guest disk I/O | No victim launched | No measurement | Incomplete |
| Network pressure and blocked egress | No victim launched | No measurement | Incomplete |
| Guest kernel panic | No victim launched | No measurement | Incomplete |
| Guest agent request burst | No victim launched | No measurement | Incomplete |
| Firecracker process killed | No victim launched | No measurement | Incomplete |
| Concurrent long execs | No victim launched | No measurement | Incomplete |

## Run status

The first preflight stopped when the `pprplanes` AWS session expired. On the
retry, AWS verified the refreshed session and rejected seven EC2 metal Spot
launches across all three `us-east-2` Availability Zones. Five returned
`InsufficientInstanceCapacity` and two returned `MaxSpotInstanceCountExceeded`.
The regional Standard Spot quota was 32 vCPUs. The smallest x86-64 metal Spot
instance type listed in the region required 48 vCPUs. The baseline,
all ten scenarios, and the isolation probes remain unmeasured.
[AWS provisioning evidence](blast-radius-2026-12-08-evidence/aws-provisioning.json)

The default suite uses 20 neighbours with fsynced marker files and
continuous exec checks. It scores zero exec and API create failures and a
p99 ceiling of 2× baseline for each operation. It records the victim's exact
HTTP responses, host resource cleanup, and time to fresh work. Files and
network controls use test data and endpoints owned by the benchmark.
[Suite methodology and commands](../../bench/blast-radius/README.md)

## Validation

All 25 Node tests in the blast-radius and reliability suites and all five
Python reliability tests passed on Linux. The new tests cover failure and
percentile budgets, missing observations, meaningful overload and VM-death
replies, and resource identity checks.

An isolated local Linux namespace smoke test verified controlled TCP
listeners, UDP delivery accounting, and fixture namespace teardown.

## Teardown and issues

The retry created a dedicated SSH security group and key pair and deleted
both. A run-tagged AWS audit found zero remaining instances, EBS volumes,
network interfaces, Spot requests, security groups, key pairs, or Elastic IPs.
No runtime was started, so there were no runtime failures to file as issues.
[AWS teardown audit](blast-radius-2026-12-08-evidence/aws-cleanup-audit.json)
