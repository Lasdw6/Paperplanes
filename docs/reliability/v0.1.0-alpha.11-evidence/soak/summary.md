# Reliability soak b44b0636-48e1-45f9-bbf1-4b29ddc5c858

Gate **flagged** · target 2 sandboxes · 360.0 minutes

| Window | Create | Capacity | Create p50 / p95 / p99 (ms) | Exec | Exec p50 / p95 / p99 (ms) | File transfer | Delete | Deaths / sandbox-hours |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| all | 99.864% | 0.721% | 155 / 266 / 286 | 99.989% | 197 / 3294 / 3454 | 100.000% | 99.750% | 0 / 10.995 |
| steady | 100.000% | 0.000% | 155 / 266 / 286 | 100.000% | 203 / 3293 / 3454 | 100.000% | 100.000% | 0 / 10.610 |

| Fault | Result | Recovery (ms) | Failed checks |
| --- | --- | --- | --- |
| kill-server | pass | 18893 |  |
| restart-server | pass | 22381 |  |
| restart-pilot | pass | 10896 |  |
| pilot-loss | pass | 0 |  |
| near-full-sandboxes | fail | 3492 | create behavior during confirmed storage fault |
| host-memory-pressure | pass | 10622 |  |
| guest-oom | pass | 12818 |  |
| clock-skew | pass | 10230 |  |
| crash-host | pass | 41155 |  |

Final resource findings none
