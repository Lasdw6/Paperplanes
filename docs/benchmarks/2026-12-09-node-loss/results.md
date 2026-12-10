## Backup time and throughput

Cells give the median and observed range over completed trials. Full exports use a new S3 prefix for each cap and trial.

| Payload | Cap (MiB/s) | Export | Time (s) | Uploaded (MiB) | Upload rate (MiB/s) | Request cost (USD) | Added storage (USD/month) |
| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 1 GiB random file | 16 | full | 98.69 (96.95–99.08, n=3) | 1116.00 (1116.00–1116.00, n=3) | 11.31 (11.26–11.51, n=3) | 0.001523 (0.001523–0.001523, n=3) | 0.025067 (0.025067–0.025067, n=3) |
| 1 GiB random file | 16 | incremental | 75.69 (75.31–76.00, n=3) | 8.00 (8.00–8.00, n=3) | 0.11 (0.11–0.11, n=3) | 0.000139 (0.000139–0.000139, n=3) | 0.000180 (0.000180–0.000180, n=3) |
| 1 GiB random file | 31 | full | 65.66 (65.47–65.92, n=3) | 1116.00 (1116.00–1116.00, n=3) | 17.00 (16.93–17.05, n=3) | 0.001523 (0.001523–0.001523, n=3) | 0.025067 (0.025067–0.025067, n=3) |
| Developer checkout and Cargo target | 16 | full | 92.81 (n=1) | 1008.00 (n=1) | 10.86 (n=1) | 0.001377 (n=1) | 0.022641 (n=1) |
| Developer checkout and Cargo target | 16 | incremental | 68.80 (n=1) | 8.00 (n=1) | 0.12 (n=1) | 0.000128 (n=1) | 0.000180 (n=1) |
| Developer checkout and Cargo target | 31 | full | 60.12 (n=1) | 1008.00 (n=1) | 16.77 (n=1) | 0.001377 (n=1) | 0.022641 (n=1) |
| 10 GiB random file | 16 | full | 899.31 (n=1) | 10340.00 (n=1) | 11.50 (n=1) | 0.013975 (n=1) | 0.232251 (n=1) |
| 10 GiB random file | 16 | incremental | 693.23 (n=1) | 8.00 (n=1) | 0.01 (n=1) | 0.001060 (n=1) | 0.000185 (n=1) |
| 10 GiB random file | 31 | full | 608.44 (n=1) | 10340.00 (n=1) | 16.99 (n=1) | 0.013975 (n=1) | 0.232251 (n=1) |

## Impact on co-located sandboxes

Each latency cell gives pooled nearest-rank p50 and p99 in milliseconds. Baseline lanes ran with the same source, profile, and runner path as the full-export lanes.

| Payload | Cap (MiB/s) | Create baseline | Create during full export | Exec baseline | Exec during full export |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1 GiB random file | 16 | 219.00 / 609.00 (n=331, 0 errors) | 219.00 / 625.00 (n=526, 0 errors) | 141.00 / 563.00 (n=911, 0 errors) | 172.00 / 594.00 (n=1,357, 0 errors) |
| 1 GiB random file | 31 | 218.00 / 609.00 (n=342, 0 errors) | 218.00 / 594.00 (n=350, 0 errors) | 141.00 / 547.00 (n=954, 0 errors) | 172.00 / 578.00 (n=891, 0 errors) |
| Developer checkout and Cargo target | 16 | 219.00 / 578.00 (n=115, 0 errors) | 204.00 / 640.00 (n=169, 0 errors) | 141.00 / 562.00 (n=317, 0 errors) | 172.00 / 531.00 (n=433, 0 errors) |
| Developer checkout and Cargo target | 31 | 219.00 / 750.00 (n=110, 0 errors) | 203.00 / 547.00 (n=109, 0 errors) | 156.00 / 578.00 (n=303, 0 errors) | 172.00 / 578.00 (n=284, 0 errors) |
| 10 GiB random file | 16 | 219.00 / 609.00 (n=110, 0 errors) | 219.00 / 610.00 (n=1,649, 0 errors) | 141.00 / 531.00 (n=297, 0 errors) | 172.00 / 578.00 (n=4,243, 0 errors) |
| 10 GiB random file | 31 | 203.00 / 484.00 (n=121, 0 errors) | 204.00 / 609.00 (n=1,109, 0 errors) | 140.00 / 469.00 (n=338, 0 errors) | 172.00 / 578.00 (n=2,858, 0 errors) |

## Recovery after abrupt EC2 stop

The write span runs from the last restored acknowledgement to the final source acknowledgement. RTO from the fault request ends at HTTP 201 for running or at the first successful guest exec. The probe-to-exec column begins at the first failed source API probe.

| Payload | Policy | Bytes lost | Bytes lost with ack after S3 publication | Lost write span (s) | Recovered write age at fault (s) | Request to running (s) | Request to exec (s) | Probe to exec (s) | Restore API alone (s) |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 GiB random file | scheduled | 306 (207–441, n=3) | 135 (0–261, n=3) | 141.29 (95.80–204.00, n=3) | 151.46 (104.38–214.43, n=3) | 126.38 (124.72–129.94, n=3) | 126.50 (125.03–130.05, n=3) | 100.11 (97.94–103.06, n=3) | 99.69 (97.22–102.44, n=3) |
| 1 GiB random file | on-stop | 0 (0–0, n=3) | 0 (0–0, n=3) | 0.00 (0.00–0.00, n=3) | 104.88 (103.92–105.15, n=3) | 126.55 (126.28–126.73, n=3) | 126.80 (126.39–126.89, n=3) | 99.38 (99.30–99.94, n=3) | 98.91 (98.73–99.45, n=3) |
| Developer checkout and Cargo target | scheduled | 180 (n=1) | 9 (n=1) | 83.86 (n=1) | 92.41 (n=1) | 116.72 (n=1) | 116.81 (n=1) | 90.91 (n=1) | 90.44 (n=1) |
| Developer checkout and Cargo target | on-stop | 0 (n=1) | 0 (n=1) | 0.00 (n=1) | 95.90 (n=1) | 117.42 (n=1) | 117.61 (n=1) | 90.41 (n=1) | 89.89 (n=1) |
| 10 GiB random file | scheduled | 1917 (n=1) | 0 (n=1) | 889.43 (n=1) | 900.82 (n=1) | 934.67 (n=1) | 934.80 (n=1) | 907.42 (n=1) | 906.47 (n=1) |
| 10 GiB random file | on-stop | 0 (n=1) | 0 (n=1) | 0.00 (n=1) | 901.65 (n=1) | 936.31 (n=1) | 936.42 (n=1) | 909.12 (n=1) | 908.70 (n=1) |

| On-stop payload | Delete request to manifest publication (s) | Delete acknowledgement to publication (s) |
| --- | ---: | ---: |
| 1 GiB random file | 98.39 (97.71–98.41, n=3) | 98.16 (97.45–98.17, n=3) |
| Developer checkout and Cargo target | 89.72 (n=1) | 89.43 (n=1) |
| 10 GiB random file | 896.01 (n=1) | 895.73 (n=1) |

## EC2 launch outside the recovery path

| Host group | Request to SSH (s) | Request to fixture readiness (s) |
| --- | ---: | ---: |
| Initial source | 47.96 | 294.34 |
| On-Demand replacement | 105.59 | 299.08 |
| Successor source allocation (on-demand) | 50.22 (43.48–50.80, n=3) | 96.34 (96.31–97.88, n=3) |
| Successor source allocation (spot) | 47.51 (46.81–575.51, n=4) | 101.38 (93.56–622.91, n=4) |

The initial rows time guest journal events and include commissioning. Successor rows time the controller's SSH and runtime API probes from the first allocation attempt, including any retries for capacity.
