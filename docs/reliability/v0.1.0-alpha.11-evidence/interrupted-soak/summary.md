# Reliability soak 3fcef594-e6b8-4973-8e8c-33c362e3886a

Gate **flagged** · target 2 sandboxes · 184.6 minutes

| Window | Create | Capacity | Create p50 / p95 / p99 (ms) | Exec | Exec p50 / p95 / p99 (ms) | File transfer | Delete | Deaths / sandbox-hours |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| all | 100.000% | 1.399% | 147 / 263 / 312 | 99.925% | 195 / 3270 / 3428 | 99.956% | 98.085% | 0 / 5.640 |
| steady | 100.000% | 0.000% | 147 / 262 / 309 | 99.930% | 200 / 3270 / 3432 | 99.953% | 97.986% | 0 / 5.210 |

| Fault | Result | Recovery (ms) | Failed checks |
| --- | --- | --- | --- |
| kill-server | pass | 18483 |  |
| restart-server | pass | 14764 |  |
| restart-pilot | pass | 10351 |  |
| pilot-loss | pass | 0 |  |
| near-full-sandboxes | fail | 3761 | create behavior during confirmed storage fault |
| host-memory-pressure | pass | 12211 |  |
| guest-oom | pass | 11299 |  |
| clock-skew | pass | 14039 |  |
| crash-host | fail | n/a | fault execution and observation |

Final resource findings pending

Cleanup error Cleanup incomplete: Unable to read API inventory: UND_ERR_CONNECT_TIMEOUT
