# Reliability soak f91ec81c-77a1-43e0-b658-12df93a357df

Gate **flagged** · target 2 sandboxes · 963.4 minutes

| Window | Create | Capacity | Create p50 / p95 / p99 (ms) | Exec | Exec p50 / p95 / p99 (ms) | File transfer | Delete | Deaths / sandbox-hours |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| all | 100.000% | 1.410% | 60 / 62 / 67 | 99.974% | 65 / 8238 / 8269 | 100.000% | 99.265% | 0 / 29.983 |
| steady | 100.000% | 0.000% | 60 / 62 / 66 | 99.996% | 65 / 8238 / 8269 | 100.000% | 99.967% | 0 / 29.403 |

## Host interruptions (2)

- reboot at 2026-12-08T17:29:10.264Z · host returned 2026-12-08T17:43:00.630Z · 911 affected observations
- crash-host at 2026-12-09T02:29:11.982Z · host returned 2026-12-09T02:42:51.339Z · 1337 affected observations

| Fault | Result | Recovery | Recovery (ms) | Probe creates (during / total) | Probe capacity rejections | Failed checks |
| --- | --- | --- | --- | --- | --- | --- |
| kill-server | pass | recovered | 9063 | 10 / 10 | 0 |  |
| restart-server | pass | recovered | 9068 | 10 / 10 | 0 |  |
| restart-pilot | pass | recovered | 2718 | 75 / 79 | 0 |  |
| pilot-loss | pass | recovered | 0 | 77 / 84 | 0 |  |
| kill-vmm | pass | recovered | 3068 | 4 / 4 | 0 |  |
| kill-node | pass | recovered | 27832 | 5 / 5 | 0 |  |
| restart-node | pass | recovered | 26685 | 5 / 5 | 0 |  |
| reboot | fail | unobserved (no eligible probes) | n/a | 834 / 834 | 0 | three fresh create and exec round trips |
| near-full-sandboxes | fail | recovered | 2748 | 75 / 79 | 70 | create behavior during confirmed storage fault |
| full-sandboxes | pass | recovered | 2734 | 75 / 79 | 66 |  |
| full-state | fail | unobserved (fault execution or observation incomplete) | n/a | n/a / 1 | 0 | fault execution and observation |
| host-memory-pressure | pass | recovered | 2778 | 60 / 98 | 50 |  |
| guest-oom | pass | recovered | 4063 | 5 / 5 | 0 |  |
| clock-skew | pass | recovered | 2662 | 75 / 79 | 0 |  |
| runner-loss | fail | recovered | 3974 | 0 / 4 | 0 | runner lost transport during partition, independent data-plane probe remained available |
| spot-notice | fail | recovered | 0 | 75 / 79 | 0 | consumer observed the interruption notice |
| crash-host | fail | unobserved (no eligible probes) | n/a | 8 / 8 | 0 | three fresh create and exec round trips |
| upgrade | fail | recovered | 3068 | 4 / 4 | 0 | fault applied, next version installed under load |

Final resource findings none
