## Export at 16 MiB/s

Cells give the median and observed range in seconds or MiB. A dash indicates missing data.

| Payload | Export | Dec 9 time (s) | Dec 12 time (s) | Dec 9 upload (MiB) | Dec 12 upload (MiB) |
| --- | --- | ---: | ---: | ---: | ---: |
| Developer checkout and Cargo target | Full | 88.34 (88.25–92.81, n=3) | 88.94 (88.73–89.30, n=3) | 1008.00 (1004.00–1008.00, n=3) | 1012.00 (1012.00–1012.00, n=3) |
| Developer checkout and Cargo target | After 1 MiB write | 68.30 (68.14–68.80, n=3) | 1.14 (1.14–1.22, n=3) | 8.00 (8.00–8.00, n=3) | 8.00 (8.00–8.00, n=3) |
| Developer checkout and Cargo target | After 5% overwrite | — | 5.16 (5.08–5.34, n=3) | — | 52.00 (52.00–52.00, n=3) |
| 10 GiB random file | Full | 899.16 (898.77–899.31, n=3) | 896.94 (896.75–898.44, n=3) | 10336.00 (10336.00–10340.00, n=3) | 10340.00 (10336.00–10340.00, n=3) |
| 10 GiB random file | After 1 MiB write | 689.26 (688.56–693.23, n=3) | 1.20 (1.03–1.20, n=3) | 8.00 (8.00–8.00, n=3) | 8.00 (8.00–8.00, n=3) |
| 10 GiB random file | After 5% overwrite | — | 45.81 (45.78–45.86, n=3) | — | 528.00 (528.00–528.00, n=3) |

## Scheduled recovery after source termination

RPO is the age of the last recovered acknowledged write at the fault request. RTO runs
from the fault request to the first guest exec. Both include the controller path.

| Payload | Measurement | Dec 9 | Dec 12 |
| --- | --- | ---: | ---: |
| Developer checkout and Cargo target | RPO (s) | 154.57 (92.41–214.03, n=3) | 156.33 (57.81–180.22, n=3) |
| Developer checkout and Cargo target | Acknowledged bytes lost | 315 (180–441, n=3) | 315 (99–369, n=3) |
| Developer checkout and Cargo target | Bytes lost with ack after manifest publication | 144 (9–261, n=3) | 135 (0–261, n=3) |
| Developer checkout and Cargo target | RTO to first guest exec (s) | 117.05 (116.81–119.20, n=3) | 49.50 (48.91–50.77, n=3) |
| Developer checkout and Cargo target | Restore request to first guest exec (s) | 90.53 (89.67–91.45, n=3) | 22.02 (21.98–22.11, n=3) |
| 10 GiB random file | RPO (s) | 960.78 (900.82–1016.62, n=3) | 69.93 (12.73–133.93, n=3) |
| 10 GiB random file | Acknowledged bytes lost | 2052 (1917–2169, n=3) | 126 (0–270, n=3) |
| 10 GiB random file | Bytes lost with ack after manifest publication | 144 (0–261, n=3) | 117 (0–261, n=3) |
| 10 GiB random file | RTO to first guest exec (s) | 951.28 (934.80–958.11, n=3) | 233.53 (233.47–234.45, n=3) |
| 10 GiB random file | Restore request to first guest exec (s) | 923.55 (906.59–931.72, n=3) | 205.72 (205.61–205.88, n=3) |

## Co-located create and exec latency

The cells show pooled nearest-rank p50 and p99 in milliseconds, the successful sample count,
and errors. Successes completed inside the measured window. Recovery uses the replacement's
tunnel and neighbors. Export uses the source's tunnel and neighbors.

| Payload | Window | Dec 9 create | Dec 12 create | Dec 9 exec | Dec 12 exec |
| --- | --- | ---: | ---: | ---: | ---: |
| Developer checkout and Cargo target | Source idle | 218.00 / 593.00 (n=349, 0 errors) | 203.00 / 579.00 (n=371, 0 errors) | 141.00 / 500.00 (n=972, 0 errors) | 125.00 / 469.00 (n=1,065, 0 errors) |
| Developer checkout and Cargo target | Full export | 203.00 / 609.00 (n=497, 0 errors) | 203.00 / 594.00 (n=515, 0 errors) | 172.00 / 578.00 (n=1,282, 0 errors) | 156.00 / 578.00 (n=1,343, 0 errors) |
| Developer checkout and Cargo target | Export after 1 MiB write | 203.00 / 609.00 (n=378, 0 errors) | 203.00 / 375.00 (n=8, 0 errors) | 157.00 / 563.00 (n=986, 0 errors) | 141.00 / 359.00 (n=18, 0 errors) |
| Developer checkout and Cargo target | Export after 5% overwrite | — | 203.00 / 578.00 (n=31, 0 errors) | — | 156.00 / 578.00 (n=82, 0 errors) |
| Developer checkout and Cargo target | Replacement idle | — | 188.00 / 1282.00 (n=359, 0 errors) | — | 125.00 / 469.00 (n=1,142, 0 errors) |
| Developer checkout and Cargo target | Restore through first exec | — | 219.00 / 516.00 (n=131, 0 errors) | — | 140.00 / 516.00 (n=368, 0 errors) |
| 10 GiB random file | Source idle | 218.00 / 609.00 (n=339, 0 errors) | 203.00 / 609.00 (n=365, 0 errors) | 141.00 / 485.00 (n=951, 0 errors) | 141.00 / 469.00 (n=1,008, 0 errors) |
| 10 GiB random file | Full export | 203.00 / 594.00 (n=5,040, 0 errors) | 203.00 / 593.00 (n=5,244, 0 errors) | 171.00 / 578.00 (n=13,057, 0 errors) | 157.00 / 516.00 (n=13,614, 1 error) |
| 10 GiB random file | Export after 1 MiB write | 203.00 / 609.00 (n=3,901, 0 errors) | 188.00 / 312.00 (n=9, 0 errors) | 157.00 / 578.00 (n=10,122, 0 errors) | 141.00 / 266.00 (n=20, 0 errors) |
| 10 GiB random file | Export after 5% overwrite | — | 203.00 / 578.00 (n=268, 0 errors) | — | 156.00 / 516.00 (n=699, 0 errors) |
| 10 GiB random file | Replacement idle | — | 203.00 / 1563.00 (n=338, 0 errors) | — | 125.00 / 468.00 (n=1,062, 0 errors) |
| 10 GiB random file | Restore through first exec | — | 203.00 / 578.00 (n=1,252, 0 errors) | — | 140.00 / 468.00 (n=3,561, 0 errors) |
