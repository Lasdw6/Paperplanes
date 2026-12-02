# Idempotency and admission

Each benchmark attempt sends its own idempotency key. The server checks
for a matching key and reserves capacity together in a SQLite immediate
transaction. The transaction ends before the node starts the VM. Requests
for an in-flight key wait for its stored result without holding a lifecycle
worker. A failed create can release the key for another atomic claim.

Both variants use the same guest image on the same `c7i.metal-24xl`.
The before runtime was built from `4ad07da` and the after runtime from
`72d4caa`. Both use the source installer, the pinned Rust toolchain,
locked dependencies, and the static musl target. The dedicated volume
has 640 GiB. See the [benchmark methodology](README.md).

Time to first successful command in seconds, with successful attempts in
parentheses.

Both revisions' [per-attempt timings](06-idempotency-admission.jsonl) are available.

| N | Cache | Before p50 / p95 / p99 (pass) | After p50 / p95 / p99 (pass) |
|---:|---|---:|---:|
| 10 | cold | 1.647 / 2.483 / 2.508 (30/30) | 1.655 / 1.691 / 1.692 (30/30) |
| 10 | warm | 1.432 / 2.228 / 2.265 (30/30) | 1.437 / 1.467 / 1.468 (30/30) |
| 50 | cold | 2.130 / 3.699 / 4.591 (150/150) | 2.431 / 2.981 / 3.092 (150/150) |
| 50 | warm | 1.989 / 3.496 / 3.927 (150/150) | 2.178 / 2.794 / 2.853 (150/150) |
| 100 | cold | 4.099 / 5.969 / 7.904 (300/300) | 4.290 / 5.890 / 5.907 (300/300) |
| 100 | warm | 3.792 / 5.628 / 7.648 (300/300) | 4.266 / 5.796 / 5.817 (300/300) |

After, cold-cache N=100 phase percentiles in milliseconds.

| Phase | p50 | p95 | p99 | Samples |
|---|---:|---:|---:|---:|
| admit | 506.091 | 1045.686 | 1095.217 | 300 |
| cgroup | 0.028 | 1.906 | 16.659 | 300 |
| disk_stage | 28.325 | 122.014 | 159.757 | 300 |
| firecracker_boot | 19.247 | 27.588 | 39.443 | 300 |
| guest_ready | 908.721 | 1007.980 | 1027.439 | 300 |
| host_admit | 4.500 | 8.687 | 17.915 | 300 |
| jailer_spawn | 43.525 | 87.234 | 92.734 | 300 |
| netns_tap_nft | 808.725 | 2256.989 | 2548.302 | 300 |

Cold N=100 admission p95 fell from 4.096 seconds to 1.046 seconds as
network setup p95 rose from 0.799 seconds to 2.257 seconds. End-to-end
p50 was higher in every comparison. This result leaves the admission
change in draft under the release criterion. Both revisions completed
all 960 attempts.

A separate 32-request burst with one shared idempotency key returned
identical create responses and exactly one live VM. The original result
replayed after deletion. The workspace regression also covers an
independent create completing while a duplicate waits for its claim.
