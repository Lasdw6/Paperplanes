# First exec diagnostics

Ubuntu 24.04 Spot `c7i.metal-24xl` hosted the loopback API client and all
three source builds. Main before tracing was `8c049cd`,
main with tracing was `b985fa3`, and warm cap 8
with tracing was `90f0ac9`. The bundled images used the same
pinned Debian base, kernel, and Node.js. Each install built its matching
guest agent. The host had 96 vCPUs, 185.03 GiB available RAM, and
627.41 GiB free on the 640 GiB gp3 XFS sandbox volume before installation.
The volume was provisioned for 500 MiB/s and 6,000 IOPS. The fleet and
workload limits were 100. See the [common methodology](README.md).

The [sanitized per-attempt data](09-first-exec-samples.jsonl) contain all
2,520 requests. The [host timeline](09-first-exec-host.jsonl) records CPU
percentages, runnable tasks, read bytes, and concurrent first execs in each
sample. All attempts completed `node -v` successfully.

## Tracing overhead

Each side ran three cold-cache and three warm-cache repetitions at N=10,
50, and 100. Both sides sampled the host and cgroups with the same client.
End-to-end times are in seconds.

| N | Cache | Before p50 / p95 / p99 (pass) | After p50 / p95 / p99 (pass) |
|---:|---|---:|---:|
| 10 | cold | 1.654 / 1.661 / 1.662 (30/30) | 1.628 / 3.255 / 3.314 (30/30) |
| 10 | warm | 1.412 / 2.243 / 2.249 (30/30) | 1.443 / 2.219 / 2.299 (30/30) |
| 50 | cold | 2.235 / 3.980 / 4.115 (150/150) | 2.166 / 3.854 / 4.751 (150/150) |
| 50 | warm | 1.996 / 3.469 / 4.552 (150/150) | 1.935 / 3.254 / 3.675 (150/150) |
| 100 | cold | 4.014 / 5.966 / 6.880 (300/300) | 3.984 / 6.059 / 7.122 (300/300) |
| 100 | warm | 4.014 / 5.698 / 6.624 (300/300) | 3.729 / 5.676 / 6.647 (300/300) |

Cold-cache N=100 phase times in milliseconds. Parentheses contain the
number of attempts that emitted that phase.

| Phase | Before p50 / p95 / p99 (samples) | After p50 / p95 / p99 (samples) |
|---|---:|---:|
| admit | 1308.932 / 4264.058 / 5348.725 (300) | 507.565 / 4304.118 / 5560.529 (300) |
| cgroup | 0.020 / 1.679 / 6.556 (300) | 0.019 / 1.798 / 11.242 (300) |
| client_after_create | 1080.275 / 1727.165 / 1835.538 (300) | 1274.324 / 1975.059 / 2028.345 (300) |
| client_exec_other | Unavailable | 1.214 / 2.257 / 3.413 (300) |
| critical_path | 2377.359 / 5515.705 / 6430.589 (300) | 2001.286 / 5524.755 / 6669.275 (300) |
| disk_stage | 15.976 / 123.873 / 159.260 (300) | 16.889 / 126.369 / 158.941 (300) |
| exec_admit | Unavailable | 29.901 / 252.699 / 269.942 (300) |
| exec_exited | Unavailable | 1115.704 / 1780.898 / 1814.449 (300) |
| exec_node_dispatch | Unavailable | 3.750 / 34.004 / 51.845 (300) |
| exec_received | Unavailable | 0.124 / 0.240 / 1.700 (300) |
| exec_spawned | Unavailable | 64.226 / 134.026 / 144.839 (300) |
| firecracker_boot | 17.820 / 32.820 / 48.336 (300) | 18.974 / 43.523 / 49.220 (300) |
| guest_ready | 821.294 / 911.880 / 925.302 (300) | 818.690 / 931.449 / 942.378 (300) |
| host_admit | 4.232 / 26.635 / 47.404 (300) | 4.237 / 31.251 / 42.191 (300) |
| jailer_spawn | 42.391 / 85.868 / 105.967 (300) | 42.400 / 89.192 / 106.611 (300) |
| mutate_wait | 0.056 / 0.128 / 0.161 (300) | 0.056 / 0.185 / 0.240 (300) |
| netns_tap_nft | 326.897 / 686.058 / 787.232 (300) | 320.911 / 665.168 / 804.451 (300) |
| node_rpc | 0.485 / 1.423 / 6.262 (300) | 0.475 / 2.026 / 3.955 (300) |
| rpc_total | Unavailable | 1145.857 / 1908.131 / 1941.561 (300) |
| vsock_connect | Unavailable | 0.198 / 0.518 / 1.581 (300) |

At N=100, tracing changed the pooled p50 by -30 ms cold and -285 ms warm,
and p95 by +92 ms cold and -22 ms warm. At cold-cache N=10, two admission
outliers took 1.976 s and 2.033 s inside the existing create admission
path. Their first command intervals were both about 435 ms, within the
baseline command range. The overhead comparison varied across workloads
and supports proceeding with the tracing change without a latency claim.

## N=100 rootfs diagnosis

Both columns recorded three repetitions per cache condition using the
same observation settings. Warm cap 8 built its private template before
the measured bursts. End-to-end times are in seconds.

| Host cache | Instrumented main p50 / p95 / p99 | Warm cap 8 p50 / p95 / p99 |
|---|---:|---:|
| cold | 3.984 / 6.059 / 7.122 | 5.641 / 6.027 / 6.073 |
| warm | 3.729 / 5.676 / 6.647 | 5.886 / 6.143 / 6.159 |

Phase p50 in milliseconds. Guest durations fall within the host RPC and
are measured with the guest monotonic clock.

| Phase | Main cold | Warm cap 8 cold | Main warm | Warm cap 8 warm |
|---|---:|---:|---:|---:|
| client_after_create | 1274.324 | 3627.006 | 944.251 | 3795.404 |
| exec_admit | 29.901 | 213.827 | 16.427 | 269.870 |
| exec_node_dispatch | 3.750 | 0.569 | 3.537 | 0.553 |
| vsock_connect | 0.198 | 0.224 | 0.188 | 0.222 |
| rpc_total | 1145.857 | 3444.113 | 942.236 | 3601.608 |
| exec_received | 0.124 | 0.150 | 0.128 | 0.147 |
| exec_spawned | 64.226 | 169.569 | 52.126 | 221.169 |
| exec_exited | 1115.704 | 3200.058 | 859.190 | 3391.225 |
| client_exec_other | 1.214 | 1.319 | 1.290 | 1.060 |

| Per-VM counter | Main cold p50/p95 | Warm cap 8 cold p50/p95 | Main warm p50/p95 | Warm cap 8 warm p50/p95 |
|---|---:|---:|---:|---:|
| Host `pgfault` delta | 3846.00 / 4388.00 | 6441.00 / 6568.00 | 3860.00 / 4373.00 | 6439.00 / 6465.00 |
| Host `pgmajfault` delta | 0.00 / 0.00 | 0.00 / 60.00 | 0.00 / 0.00 | 0.00 / 0.00 |
| Guest root read MiB | 19.32 / 19.33 | 19.31 / 19.31 | 19.32 / 19.33 | 19.31 / 19.31 |

Host samples below cover intervals with at least 20 concurrent first execs
at the sample midpoint. The numbers are medians of the three per-run
aggregates. The volume figures include overlapping create activity.

| Configuration | Peak execs | Peak runnable | User % | System % | I/O wait % | Steal % | Idle % | Read MiB | Read MiB/s |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| instrumented-cold | 47.0 | 160.0 | 6.2 | 13.7 | 20.2 | 0.0 | 60.3 | 1800.1 | 484.0 |
| warm-cold | 100.0 | 170.0 | 3.0 | 9.2 | 38.7 | 0.0 | 49.2 | 2076.9 | 457.0 |
| instrumented-warm | 33.0 | 164.0 | 7.1 | 14.7 | 18.4 | 0.0 | 60.1 | 1651.3 | 483.0 |
| warm-warm | 100.0 | 142.0 | 2.2 | 6.3 | 35.6 | 0.0 | 55.8 | 2033.5 | 438.9 |

The dominant measured cost is rootfs reads during the first exec. Warm cap 8
concentrated 100 execs into a load spike, with about 19.3 MiB read by each
guest. The host volume read roughly 2 GiB per exec-heavy window and reached
439–457 MiB/s average read throughput. The guest child runtime accounted
for most of the extra RPC time. Median host major faults were zero, and
warm-cache runs still spent 3.391 s in the guest child with zero p95 major
faults. The host averaged 49–56% idle CPU and 36–39% I/O wait in the warm
cap-8 windows. These measurements select the shared read-only rootfs and
per-sandbox upper layer as the next comparison.
