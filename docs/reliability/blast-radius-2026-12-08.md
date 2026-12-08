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

The AWS CLI reported that the `pprplanes` session had expired during the
preflight for EC2 metal Spot in `us-east-2`. The hardware baseline and
isolation probes remain unmeasured. This report contains no hardware
evidence for customer-facing isolation or availability claims.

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

No EC2 resources were allocated for this attempt. There were no sandbox
observations to file as GitHub issues.
