# FIFO network setup sweep

The test used source-built main `8c049cd`, cold-boot candidate
`931896a`, and warm-restore candidate `b22fe35`. All three
used the same bundled guest, Firecracker, and workload resources on one
Ubuntu 24.04 Spot `c7i.metal-24xl`. The loopback client issued the public
API create and `node -v` requests. There were 96 vCPUs, 182.19 GiB of
available RAM, and 627.21 GiB free on a 640 GiB gp3 XFS sandbox volume.
The profile and fleet limits were 100. The profiles used one vCPU, 1 GiB
of RAM, and a 4 GiB disk. See the [common methodology](README.md).

Each configuration ran 960 attempts in three repetitions at each
concurrency and host-cache condition. All candidate configurations enabled
atomic idempotency reservation and a FIFO setup semaphore within the node's
existing blocking workers. Only namespace, TAP, and firewall setup held a
permit. Disk staging, Firecracker boot, and readiness used the remaining
worker capacity independently. No extra mutation cap was needed given
[the measured API dispatch time](07-create-critical-path.md).

The warm variants built the private template before the three measured
bursts in each cell. First warm creates, including template construction,
took 2.732 s at cap 8, 2.753 s at cap 16, and
2.758 s at cap 32. The measured restores were on demand.
The catalog rejected reusing the cold profile ID when the runner switched
to warm mode. The runner registered `agent-warm` with the same resource
and admission settings before taking any warm measurements.

The [sanitized JSONL](08-bounded-create.jsonl) contains all 6,720 attempts.
The table reports p50 / p95 / p99 time to the first successful command in
seconds, with success counts in parentheses. Phase tables report p50 in
milliseconds. `client_after_create` is measured from the create response
through the successful command response for the same attempt.

| N | Host cache | main | cold-8 | warm-8 | cold-16 | warm-16 | cold-32 | warm-32 |
|---:|---|---:|---:|---:|---:|---:|---:|---:|
| 10 | cold | 1.635 / 1.652 / 2.487 (30/30) | 1.608 / 1.629 / 1.629 (30/30) | 1.064 / 1.135 / 1.135 (30/30) | 1.653 / 1.681 / 1.682 (30/30) | 1.083 / 1.126 / 1.126 (30/30) | 1.638 / 1.685 / 1.685 (30/30) | 1.035 / 1.081 / 1.081 (30/30) |
| 10 | warm | 1.409 / 1.460 / 2.215 (30/30) | 1.346 / 1.431 / 1.434 (30/30) | 0.621 / 0.713 / 0.714 (30/30) | 1.378 / 1.417 / 1.417 (30/30) | 0.661 / 0.753 / 0.756 (30/30) | 1.412 / 1.459 / 1.460 (30/30) | 0.643 / 0.705 / 0.706 (30/30) |
| 50 | cold | 2.228 / 3.216 / 4.135 (150/150) | 2.387 / 3.016 / 3.045 (150/150) | 1.930 / 2.381 / 2.389 (150/150) | 2.449 / 2.989 / 3.107 (150/150) | 2.251 / 2.516 / 2.521 (150/150) | 2.724 / 2.993 / 2.997 (150/150) | 2.411 / 2.565 / 2.569 (150/150) |
| 50 | warm | 1.949 / 3.536 / 3.944 (150/150) | 2.070 / 2.692 / 2.796 (150/150) | 2.158 / 2.456 / 2.461 (150/150) | 2.143 / 2.711 / 2.816 (150/150) | 2.271 / 2.444 / 2.450 (150/150) | 2.182 / 2.769 / 2.801 (150/150) | 2.282 / 2.453 / 2.461 (150/150) |
| 100 | cold | 4.297 / 5.965 / 6.814 (300/300) | 5.353 / 5.966 / 6.000 (300/300) | 5.062 / 5.530 / 5.542 (300/300) | 5.395 / 5.935 / 5.953 (300/300) | 5.230 / 5.772 / 5.811 (300/300) | 5.356 / 5.914 / 5.938 (300/300) | 5.435 / 5.878 / 5.917 (300/300) |
| 100 | warm | 3.731 / 5.705 / 6.765 (300/300) | 5.394 / 5.966 / 6.022 (300/300) | 5.871 / 6.170 / 6.186 (300/300) | 5.448 / 5.909 / 5.935 (300/300) | 5.936 / 6.163 / 6.180 (300/300) | 5.334 / 5.842 / 5.854 (300/300) | 5.863 / 6.090 / 6.109 (300/300) |

### N=100, cold host cache

| Phase | main | cold-8 | warm-8 | cold-16 | warm-16 | cold-32 | warm-32 |
|---|---:|---:|---:|---:|---:|---:|---:|
| admit | 484.744 | 315.738 | 248.997 | 404.962 | 256.292 | 455.456 | 346.831 |
| cgroup | 0.023 | 0.055 | 0.094 | 0.042 | 0.074 | 0.047 | 0.066 |
| critical_path | 2045.203 | 2130.567 | 1362.781 | 1781.339 | 1359.909 | 1871.468 | 1450.617 |
| disk_stage | 17.623 | 22.239 | 23.752 | 22.274 | 22.719 | 24.166 | 26.947 |
| firecracker_boot | 18.467 | 25.359 | â€” | 25.774 | â€” | 25.249 | â€” |
| guest_ready | 825.379 | 989.205 | 77.695 | 843.382 | 20.472 | 825.346 | 53.861 |
| host_admit | 4.267 | 4.514 | 4.808 | 4.532 | 4.942 | 4.504 | 4.673 |
| jailer_spawn | 27.682 | 43.945 | 43.021 | 44.581 | 44.377 | 46.741 | 45.929 |
| mutate_wait | 0.056 | 0.057 | 0.054 | 0.056 | 0.055 | 0.056 | 0.055 |
| netns_tap_nft | 348.170 | 146.402 | 151.224 | 251.582 | 225.322 | 319.725 | 323.796 |
| netns_wait | â€” | 470.027 | 599.663 | 157.159 | 309.459 | 0.000 | 0.000 |
| node_rpc | 0.497 | 0.520 | 0.464 | 0.562 | 0.483 | 0.576 | 0.492 |
| snapshot_load | â€” | â€” | 7.878 | â€” | 10.088 | â€” | 12.623 |
| warm_lookup | â€” | â€” | 0.009 | â€” | 0.008 | â€” | 0.009 |
| client_after_create | 1254.131 | 2523.247 | 3114.336 | 2829.204 | 3526.955 | 2673.548 | 3600.152 |

### N=100, warm host cache

| Phase | main | cold-8 | warm-8 | cold-16 | warm-16 | cold-32 | warm-32 |
|---|---:|---:|---:|---:|---:|---:|---:|
| admit | 947.901 | 552.708 | 586.553 | 565.957 | 576.891 | 565.517 | 588.183 |
| cgroup | 0.021 | 0.043 | 0.043 | 0.044 | 0.035 | 0.040 | 0.040 |
| critical_path | 2095.146 | 2083.805 | 1728.669 | 1989.379 | 1707.424 | 2008.193 | 1725.822 |
| disk_stage | 17.751 | 19.673 | 19.838 | 20.396 | 19.721 | 20.316 | 20.793 |
| firecracker_boot | 15.213 | 24.429 | â€” | 27.802 | â€” | 24.036 | â€” |
| guest_ready | 815.902 | 995.456 | 14.634 | 1015.846 | 14.606 | 994.786 | 14.430 |
| host_admit | 4.490 | 4.701 | 5.016 | 4.859 | 4.849 | 4.613 | 4.844 |
| jailer_spawn | 24.079 | 43.229 | 42.354 | 42.395 | 31.960 | 26.678 | 25.302 |
| mutate_wait | 0.059 | 0.058 | 0.057 | 0.057 | 0.059 | 0.059 | 0.057 |
| netns_tap_nft | 327.792 | 160.366 | 157.352 | 220.549 | 223.211 | 285.445 | 304.884 |
| netns_wait | â€” | 185.856 | 173.370 | 19.392 | 36.779 | 0.000 | 0.000 |
| node_rpc | 0.554 | 0.601 | 0.699 | 0.642 | 0.600 | 0.597 | 0.597 |
| snapshot_load | â€” | â€” | 5.991 | â€” | 10.884 | â€” | 9.213 |
| warm_lookup | â€” | â€” | 0.011 | â€” | 0.010 | â€” | 0.011 |
| client_after_create | 978.695 | 2666.990 | 3767.003 | 2797.284 | 3934.822 | 2681.642 | 3793.922 |

## Merge gate

A qualifying configuration lowers both p50 and p95 in all six cells with
the same success rate. The table lists passing cells and the geometric mean of each
candidate's p50 and p95 ratios across the six cells.

| Configuration | Passing cells | Mean latency ratio |
|---|---:|---:|
| warm-8 | 3/6 | 0.817 |
| warm-32 | 2/6 | 0.846 |
| warm-16 | 2/6 | 0.849 |
| cold-8 | 2/6 | 1.028 |
| cold-16 | 1/6 | 1.039 |
| cold-32 | 0/6 | 1.052 |

All 6,720 attempts succeeded. Every candidate increased N=100 p50 in both
cache conditions. Warm restore at cap 8 met both latency targets in three
cells, the most of any candidate. At cold-cache N=100, that configuration
reduced create critical-path p50 from 2.045 s to 1.363 s and guest readiness
p50 from 825 ms to 78 ms. The median interval from the create response
through `node -v` rose from 1.254 s to 3.114 s. With warm caches that
interval rose from 0.979 s to 3.767 s. The added time was after the
create response. The code candidates remain ineligible under the
all-concurrency merge gate.

The combined variant returned 32 matching
idempotent create replies from one VM and replayed the response after
removal. Warm restore checks passed for guest identity, network separation,
write isolation, and shared read-only backing. A separate sandbox reached
its 4 GiB disk limit in 102.412 s while the
sibling executed Node and SQLite inventory responded. The cgroups reported
0 OOM events and 0 OOM kills.
