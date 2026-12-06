| Trial | N | vCPU:pCPU | Create p50/p95 ms | Exec p50/p95 ms | RSS median MiB/VM | Result |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| Baseline | 1 | â€” | 147.45 / 166.74 | 42.85 / 142.76 | â€” | single VM |
| density-2-attempt-1 | 2 | 0.25 | 146.13 / 169.53 | 77.00 / 289.64 | 169.3 | degraded (exec p50/p95 regression) |
| density-2-attempt-2 | 2 | 0.25 | 161.69 / 193.12 | 39.24 / 147.74 | 169.4 | pass |
| density-2-attempt-3 | 2 | 0.25 | 167.69 / 191.69 | 40.82 / 46.75 | 169.3 | pass |
| density-4-attempt-1 | 4 | 0.50 | 236.30 / 283.72 | 78.15 / 174.48 | 169.3 | degraded (create p50/p95 regression, exec p50/p95 regression, install p50/p95 regression) |
| density-4-attempt-2 | 4 | 0.50 | 274.93 / 305.01 | 59.51 / 281.71 | 169.4 | degraded (create p50/p95 regression, exec p50/p95 regression, install p50/p95 regression) |
| density-3-attempt-1 | 3 | 0.38 | 201.61 / 201.68 | 51.55 / 245.69 | 169.3 | degraded (create p50/p95 regression, exec p50/p95 regression, install p50/p95 regression) |
| density-3-attempt-2 | 3 | 0.38 | 203.75 / 203.82 | 74.39 / 101.99 | 169.4 | degraded (create p50/p95 regression) |

Highest passing count: 2. First failing count: 3
Binding-resource evidence: undetermined
- 1:1 target (8 VMs): above first degradation, highest measured passing N within cap 2
- 2:1 target (16 VMs): above first degradation, highest measured passing N within cap 2
- 4:1 target (32 VMs): above first degradation, highest measured passing N within cap 2
