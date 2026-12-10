## Backup time and throughput

Cells give the median and observed range over completed trials. Full exports use a new S3 prefix for each cap and trial.

| Payload | Cap (MiB/s) | Export | Time (s) | Uploaded (MiB) | Upload rate (MiB/s) | Request cost (USD) | Added storage (USD/month) |
| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 1 GiB random file | 16 | full | 98.69 (96.95–99.08, n=3) | 1116.00 (1116.00–1116.00, n=3) | 11.31 (11.26–11.51, n=3) | 0.001523 (0.001523–0.001523, n=3) | 0.025067 (0.025067–0.025067, n=3) |
| 1 GiB random file | 16 | incremental | 75.69 (75.31–76.00, n=3) | 8.00 (8.00–8.00, n=3) | 0.11 (0.11–0.11, n=3) | 0.000139 (0.000139–0.000139, n=3) | 0.000180 (0.000180–0.000180, n=3) |
| 1 GiB random file | 31 | full | 65.66 (65.47–65.92, n=3) | 1116.00 (1116.00–1116.00, n=3) | 17.00 (16.93–17.05, n=3) | 0.001523 (0.001523–0.001523, n=3) | 0.025067 (0.025067–0.025067, n=3) |
| Developer checkout and Cargo target | 16 | full | 88.34 (88.25–92.81, n=3) | 1008.00 (1004.00–1008.00, n=3) | 11.36 (10.86–11.42, n=3) | 0.001377 (0.001372–0.001377, n=3) | 0.022641 (0.022551–0.022641, n=3) |
| Developer checkout and Cargo target | 16 | incremental | 68.30 (68.14–68.80, n=3) | 8.00 (8.00–8.00, n=3) | 0.12 (0.12–0.12, n=3) | 0.000128 (0.000127–0.000128, n=3) | 0.000180 (0.000180–0.000180, n=3) |
| Developer checkout and Cargo target | 31 | full | 59.73 (59.44–60.12, n=3) | 1008.00 (1004.00–1008.00, n=3) | 16.87 (16.77–16.89, n=3) | 0.001377 (0.001372–0.001377, n=3) | 0.022641 (0.022551–0.022641, n=3) |
| 10 GiB random file | 16 | full | 899.16 (898.77–899.31, n=3) | 10336.00 (10336.00–10340.00, n=3) | 11.50 (11.50–11.50, n=3) | 0.013970 (0.013970–0.013975, n=3) | 0.232161 (0.232161–0.232251, n=3) |
| 10 GiB random file | 16 | incremental | 689.26 (688.56–693.23, n=3) | 8.00 (8.00–8.00, n=3) | 0.01 (0.01–0.01, n=3) | 0.001060 (0.001060–0.001060, n=3) | 0.000185 (0.000185–0.000185, n=3) |
| 10 GiB random file | 31 | full | 604.16 (599.67–608.44, n=3) | 10340.00 (10340.00–10340.00, n=3) | 17.11 (16.99–17.24, n=3) | 0.013975 (0.013975–0.013975, n=3) | 0.232251 (0.232251–0.232251, n=3) |

## Impact on co-located sandboxes

Each latency cell gives pooled nearest-rank p50 and p99 in milliseconds. Baseline lanes ran with the same source, profile, and runner path as the full-export lanes.

| Payload | Cap (MiB/s) | Create baseline | Create during full export | Exec baseline | Exec during full export |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1 GiB random file | 16 | 219.00 / 609.00 (n=331, 0 errors) | 219.00 / 625.00 (n=526, 0 errors) | 141.00 / 563.00 (n=911, 0 errors) | 172.00 / 594.00 (n=1,357, 0 errors) |
| 1 GiB random file | 31 | 218.00 / 609.00 (n=342, 0 errors) | 218.00 / 594.00 (n=350, 0 errors) | 141.00 / 547.00 (n=954, 0 errors) | 172.00 / 578.00 (n=891, 0 errors) |
| Developer checkout and Cargo target | 16 | 218.00 / 593.00 (n=349, 0 errors) | 203.00 / 609.00 (n=497, 0 errors) | 141.00 / 500.00 (n=972, 0 errors) | 172.00 / 578.00 (n=1,282, 0 errors) |
| Developer checkout and Cargo target | 31 | 218.00 / 609.00 (n=346, 0 errors) | 203.00 / 578.00 (n=335, 0 errors) | 141.00 / 563.00 (n=951, 0 errors) | 157.00 / 578.00 (n=874, 0 errors) |
| 10 GiB random file | 16 | 218.00 / 609.00 (n=339, 0 errors) | 203.00 / 594.00 (n=5,040, 0 errors) | 141.00 / 485.00 (n=951, 0 errors) | 171.00 / 578.00 (n=13,057, 0 errors) |
| 10 GiB random file | 31 | 203.00 / 531.00 (n=362, 0 errors) | 203.00 / 610.00 (n=3,314, 0 errors) | 140.00 / 516.00 (n=1,016, 0 errors) | 172.00 / 578.00 (n=8,534, 0 errors) |

## Recovery after abrupt EC2 stop

The write span runs from the last restored acknowledgement to the final source acknowledgement. RTO from the fault request ends at HTTP 201 for running or at the first successful guest exec. The probe-to-exec column begins at the first failed source API probe.

| Payload | Policy | Bytes lost | Bytes lost with ack after S3 publication | Lost write span (s) | Recovered write age at fault (s) | Request to running (s) | Request to exec (s) | Probe to exec (s) | Restore API alone (s) |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 GiB random file | scheduled | 306 (207–441, n=3) | 135 (0–261, n=3) | 141.29 (95.80–204.00, n=3) | 151.46 (104.38–214.43, n=3) | 126.38 (124.72–129.94, n=3) | 126.50 (125.03–130.05, n=3) | 100.11 (97.94–103.06, n=3) | 99.69 (97.22–102.44, n=3) |
| 1 GiB random file | on-stop | 0 (0–0, n=3) | 0 (0–0, n=3) | 0.00 (0.00–0.00, n=3) | 104.88 (103.92–105.15, n=3) | 126.55 (126.28–126.73, n=3) | 126.80 (126.39–126.89, n=3) | 99.38 (99.30–99.94, n=3) | 98.91 (98.73–99.45, n=3) |
| Developer checkout and Cargo target | scheduled | 315 (180–441, n=3) | 144 (9–261, n=3) | 145.31 (83.86–203.95, n=3) | 154.57 (92.41–214.03, n=3) | 116.72 (116.62–119.12, n=3) | 117.05 (116.81–119.20, n=3) | 90.91 (90.17–91.98, n=3) | 90.44 (89.25–91.38, n=3) |
| Developer checkout and Cargo target | on-stop | 0 (0–0, n=3) | 0 (0–0, n=3) | 0.00 (0.00–0.00, n=3) | 95.90 (95.29–96.34, n=3) | 117.31 (117.25–117.42, n=3) | 117.47 (117.41–117.61, n=3) | 90.41 (90.22–90.58, n=3) | 89.89 (89.64–90.05, n=3) |
| 10 GiB random file | scheduled | 2052 (1917–2169, n=3) | 144 (0–261, n=3) | 948.29 (889.43–1004.87, n=3) | 960.78 (900.82–1016.62, n=3) | 951.16 (934.67–958.00, n=3) | 951.28 (934.80–958.11, n=3) | 923.92 (907.42–932.12, n=3) | 923.42 (906.47–931.61, n=3) |
| 10 GiB random file | on-stop | 0 (0–0, n=3) | 0 (0–0, n=3) | 0.00 (0.00–0.00, n=3) | 904.74 (901.65–910.26, n=3) | 950.20 (936.31–966.67, n=3) | 950.31 (936.42–966.77, n=3) | 921.95 (909.12–939.52, n=3) | 921.64 (908.70–939.20, n=3) |

| On-stop payload | Delete request to manifest publication (s) | Delete acknowledgement to publication (s) |
| --- | ---: | ---: |
| 1 GiB random file | 98.39 (97.71–98.41, n=3) | 98.16 (97.45–98.17, n=3) |
| Developer checkout and Cargo target | 89.54 (89.46–89.72, n=3) | 89.30 (89.11–89.43, n=3) |
| 10 GiB random file | 896.21 (896.01–902.19, n=3) | 895.93 (895.73–901.81, n=3) |

## EC2 launch outside the recovery path

| Host group | Request to SSH (s) | Request to fixture readiness (s) |
| --- | ---: | ---: |
| Initial source | 47.96 | 294.34 |
| On-Demand replacement | 105.59 | 299.08 |
| Successor source allocation (on-demand) | 50.22 (43.48–50.80, n=3) | 96.34 (96.31–97.88, n=3) |
| Successor source allocation (spot) | 297.99 (46.81–1278.28, n=10) | 345.42 (93.56–1324.48, n=10) |

The initial rows time guest journal events and include commissioning. Successor rows time the controller's SSH and runtime API probes from the first allocation attempt, including any retries for capacity.
