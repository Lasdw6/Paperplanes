| Trial | N | vCPU / host CPU | Create p50/p95 ms | Exec p50/p95 ms | RSS median MiB/VM | Held | Healthy | Result |
| --- | ---: | ---: | ---: | ---: | ---: | --- | --- | --- |
| Baseline | 1 | — | 61.22 / 62.63 | 5.12 / 5.56 | — | — | yes | single VM |
| density-2-attempt-1 | 2 | 0.04 | 60.30 / 101.12 | 4.39 / 4.77 | 177.0 | yes | yes | pass |
| density-4-attempt-1 | 4 | 0.08 | 103.30 / 103.34 | 4.35 / 4.94 | 176.9 | yes | yes | degraded (create p50/p95 regression, fixture p50/p95 regression) |
| density-4-attempt-2 | 4 | 0.08 | 99.86 / 100.25 | 4.24 / 42.95 | 176.9 | yes | yes | degraded (create p50/p95 regression, fixture p50/p95 regression) |
| density-3-attempt-1 | 3 | 0.06 | 102.74 / 102.77 | 4.23 / 5.30 | 176.9 | yes | yes | degraded (create p50/p95 regression, fixture p50/p95 regression) |
| density-3-attempt-2 | 3 | 0.06 | 99.77 / 100.10 | 4.29 / 5.08 | 177.0 | yes | yes | degraded (create p50/p95 regression, fixture p50/p95 regression) |
| density-2-attempt-2 | 2 | 0.04 | 59.38 / 100.29 | 4.32 / 4.90 | 176.9 | yes | yes | pass |

Highest passing count: 2. First failing count: 3
Binding-resource evidence: undetermined
- 1:1 target (48 VMs): above first degradation, highest measured passing N within cap 2
- 2:1 target (96 VMs): above first degradation, highest measured passing N within cap 2
- 4:1 target (192 VMs): above first degradation, highest measured passing N within cap 2
- 8:1 target (384 VMs): above first degradation, highest measured passing N within cap 2
