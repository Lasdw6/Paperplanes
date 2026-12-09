# Reliability soak c25c5b00-56e0-4344-b990-aaee11288f0b

Gate **incomplete** · target 2 sandboxes · 3.5 minutes

| Window | Create | Capacity | Create p50 / p95 / p99 (ms) | Exec | Exec p50 / p95 / p99 (ms) | File transfer | Delete | Deaths / sandbox-hours |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| all | 100.000% | 0.000% | 65 / 69 / 74 | 100.000% | 15 / 8236 / 8244 | 100.000% | 85.057% | 0 / 0.104 |
| steady | 100.000% | 0.000% | 61 / 73 / 74 | 100.000% | 60 / 8237 / 8245 | 100.000% | 100.000% | 0 / 0.079 |

## Host interruptions (0)


| Fault | Result | Recovery | Recovery (ms) | Probe creates (during / total) | Probe capacity rejections | Failed checks |
| --- | --- | --- | --- | --- | --- | --- |
| sqlite-fsync | pass | recovered | 4454 | 25 / 31 | 0 |  |

Final resource findings none
