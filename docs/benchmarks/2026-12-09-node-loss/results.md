## Backup time and throughput

Cells give the median and observed range over completed trials. Full exports use a new S3 prefix for each cap and trial.

| Payload | Cap (MiB/s) | Export | Time (s) | Uploaded (MiB) | Upload rate (MiB/s) | Request cost (USD) | Added storage (USD/month) |
| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 1 GiB random file | 16 | full | 98.69 (n=1) | 1116.00 (n=1) | 11.31 (n=1) | 0.001523 (n=1) | 0.025067 (n=1) |
| 1 GiB random file | 16 | incremental | 76.00 (n=1) | 8.00 (n=1) | 0.11 (n=1) | 0.000139 (n=1) | 0.000180 (n=1) |
| 1 GiB random file | 31 | full | 65.92 (n=1) | 1116.00 (n=1) | 16.93 (n=1) | 0.001523 (n=1) | 0.025067 (n=1) |
| Developer checkout and Cargo target | 16 | full | 92.81 (n=1) | 1008.00 (n=1) | 10.86 (n=1) | 0.001377 (n=1) | 0.022641 (n=1) |
| Developer checkout and Cargo target | 16 | incremental | 68.80 (n=1) | 8.00 (n=1) | 0.12 (n=1) | 0.000128 (n=1) | 0.000180 (n=1) |
| Developer checkout and Cargo target | 31 | full | 60.12 (n=1) | 1008.00 (n=1) | 16.77 (n=1) | 0.001377 (n=1) | 0.022641 (n=1) |
| 10 GiB random file | 16 | full | — | — | — | — | — |
| 10 GiB random file | 16 | incremental | — | — | — | — | — |
| 10 GiB random file | 31 | full | — | — | — | — | — |

## Impact on co-located sandboxes

Each latency cell gives pooled nearest-rank p50 and p99 in milliseconds. Baseline lanes ran with the same source, profile, and runner path as the full-export lanes.

| Payload | Cap (MiB/s) | Create baseline | Create during full export | Exec baseline | Exec during full export |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1 GiB random file | 16 | 219.00 / 610.00 (n=105, 0 errors) | 204.00 / 625.00 (n=177, 0 errors) | 141.00 / 578.00 (n=293, 0 errors) | 172.00 / 578.00 (n=456, 0 errors) |
| 1 GiB random file | 31 | 219.00 / 594.00 (n=115, 0 errors) | 219.00 / 593.00 (n=115, 0 errors) | 141.00 / 579.00 (n=325, 0 errors) | 172.00 / 609.00 (n=291, 0 errors) |
| Developer checkout and Cargo target | 16 | 219.00 / 578.00 (n=115, 0 errors) | 204.00 / 640.00 (n=169, 0 errors) | 141.00 / 562.00 (n=317, 0 errors) | 172.00 / 531.00 (n=433, 0 errors) |
| Developer checkout and Cargo target | 31 | 219.00 / 750.00 (n=110, 0 errors) | 203.00 / 547.00 (n=109, 0 errors) | 156.00 / 578.00 (n=303, 0 errors) | 172.00 / 578.00 (n=284, 0 errors) |
| 10 GiB random file | 16 | — | — | — | — |
| 10 GiB random file | 31 | — | — | — | — |

## Recovery after abrupt EC2 stop

The write span runs from the last restored acknowledgement to the final source acknowledgement. RTO from the fault request ends at HTTP 201 for running or at the first successful guest exec. The probe-to-exec column begins at the first failed source API probe.

| Payload | Policy | Bytes lost | Bytes lost with ack after S3 publication | Lost write span (s) | Recovered write age at fault (s) | Request to running (s) | Request to exec (s) | Probe to exec (s) | Restore API alone (s) |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 GiB random file | scheduled | 207 (n=1) | 0 (n=1) | 95.80 (n=1) | 104.38 (n=1) | 126.38 (n=1) | 126.50 (n=1) | 100.11 (n=1) | 99.69 (n=1) |
| 1 GiB random file | on-stop | 0 (n=1) | 0 (n=1) | 0.00 (n=1) | 104.88 (n=1) | 126.73 (n=1) | 126.89 (n=1) | 99.38 (n=1) | 98.91 (n=1) |
| Developer checkout and Cargo target | scheduled | 180 (n=1) | 9 (n=1) | 83.86 (n=1) | 92.41 (n=1) | 116.72 (n=1) | 116.81 (n=1) | 90.91 (n=1) | 90.44 (n=1) |
| Developer checkout and Cargo target | on-stop | 0 (n=1) | 0 (n=1) | 0.00 (n=1) | 95.90 (n=1) | 117.42 (n=1) | 117.61 (n=1) | 90.41 (n=1) | 89.89 (n=1) |
| 10 GiB random file | scheduled | — | — | — | — | — | — | — | — |
| 10 GiB random file | on-stop | — | — | — | — | — | — | — | — |

## EC2 launch outside the recovery path

| Host group | Launch to SSH (s) | Launch to fixture readiness (s) |
| --- | ---: | ---: |
| Initial source | 47.96 | 294.34 |
| On-Demand replacement | 105.59 | 299.08 |
| Successor sources (on-demand) | 46.85 (43.48–50.22, n=2) | 97.11 (96.34–97.88, n=2) |
| Successor sources (spot) | 47.18 (46.81–47.55, n=2) | 101.38 (101.27–101.50, n=2) |

The initial rows time guest journal events and include commissioning. Successor rows time the controller's SSH and runtime API probes.
