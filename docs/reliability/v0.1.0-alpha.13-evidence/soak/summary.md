# Reliability soak 7e49d519-9847-4fb5-ae98-3e50ccbafc37

Gate **flagged** · target 2 sandboxes · 1440.0 minutes

| Window | Create | Capacity | Create p50 / p95 / p99 (ms) | Exec | Exec p50 / p95 / p99 (ms) | File transfer | Delete | Deaths / sandbox-hours |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| all | 94.689% | 0.629% | 60 / 62 / 70 | 99.881% | 64 / 8238 / 8268 | 99.954% | 94.587% | 0 / 45.066 |
| steady | 100.000% | 0.000% | 60 / 62 / 69 | 99.910% | 65 / 8238 / 8268 | 99.958% | 94.969% | 0 / 44.292 |

## Host interruptions (2)

- reboot at 2026-12-07T12:50:15.988Z · host returned 2026-12-07T13:03:50.931Z · 120 affected observations
- crash-host at 2026-12-07T21:50:17.799Z · host returned 2026-12-07T22:04:15.107Z · 534 affected observations

| Fault | Result | Recovery (ms) | Failed checks |
| --- | --- | --- | --- |
| kill-server | fail | 30315 | three fresh create and exec round trips |
| restart-server | fail | n/a | three fresh create and exec round trips |
| restart-pilot | pass | 26463 |  |
| pilot-loss | pass | 0 |  |
| kill-vmm | pass | 29139 |  |
| kill-node | pass | 41973 |  |
| restart-node | pass | 36157 |  |
| reboot | fail | 852340 | three fresh create and exec round trips |
| near-full-sandboxes | fail | 2744 | create behavior during confirmed storage fault |
| full-sandboxes | pass | 1475 |  |
| full-state | pass | 4048 |  |
| host-memory-pressure | fail | 24868 | host memory was pressured without an OOM kill |
| guest-oom | pass | 24061 |  |
| clock-skew | pass | 18977 |  |
| runner-loss | pass | 19926 |  |
| spot-notice | fail | 0 | consumer observed the interruption notice |
| crash-host | fail | 1338285 | three fresh create and exec round trips |
| upgrade | fail | 22011 | fault applied, next version installed under load |
| sqlite-fsync | fail | n/a | fault execution and observation |

Final resource findings none
