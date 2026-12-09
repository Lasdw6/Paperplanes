| Trial | N | vCPU / host CPU | Create p50/p95 ms | Exec p50/p95 ms | RSS median MiB/VM | Held | Healthy | Result |
| --- | ---: | ---: | ---: | ---: | ---: | --- | --- | --- |
| Baseline | 1 | — | 59.70 / 61.43 | 5.31 / 6.04 | — | — | yes | single VM |
| density-2-attempt-1 | 2 | 0.04 | 59.93 / 101.01 | 4.68 / 5.28 | 176.9 | yes | yes | pass |
| density-4-attempt-1 | 4 | 0.08 | 103.21 / 103.58 | 4.44 / 4.77 | 176.9 | yes | yes | degraded (create p50/p95 regression, fixture p50/p95 regression) |
| density-4-attempt-2 | 4 | 0.08 | 105.30 / 105.69 | 4.37 / 5.46 | 177.0 | yes | yes | degraded (create p50/p95 regression, fixture p50/p95 regression) |
| density-3-attempt-1 | 3 | 0.06 | 98.27 / 98.47 | 4.40 / 4.75 | 177.0 | yes | yes | degraded (create p50/p95 regression, fixture p50/p95 regression) |
| density-3-attempt-2 | 3 | 0.06 | 101.33 / 101.73 | 4.30 / 4.89 | 177.0 | yes | yes | degraded (create p50/p95 regression, fixture p50/p95 regression) |
| density-2-attempt-2 | 2 | 0.04 | 58.52 / 100.23 | 4.35 / 10.01 | 177.0 | yes | yes | pass |

Highest passing count: 2. First failing count: 3
Binding-resource evidence: undetermined
- 1:1 target (48 VMs): above first degradation, highest measured passing N within cap 2
- 2:1 target (96 VMs): above first degradation, highest measured passing N within cap 2
- 4:1 target (192 VMs): above first degradation, highest measured passing N within cap 2
- 8:1 target (384 VMs): above first degradation, highest measured passing N within cap 2
