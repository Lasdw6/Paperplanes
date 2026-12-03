# ComputeSDK metal investigation, round 6

One r7iz.metal-16xl and one separate t3.medium runner in us-east-2c served the entire
investigation. The paired controls used verified alpha.9 and fresh guests. The separate runner
used ComputeSDK at `5cf32d05b39e97a15072cf1b546dba7117d84a85`, with the same pinned DAX
workload and Bun 1.3.14 as in round 5. The final official DAX used the merged source build
`01adf7c2eeca`, default Sync, counter sampling off, and an 8-vCPU / 16-GiB / 20-GiB cold
guest.

| Official DAX | Install | Typecheck | Total |
| --- | ---: | ---: | ---: |
| Round 5, alpha.9 | 39.436 s | 26.958 s | 78.784 s |
| Round 6, merged revert | 29.374 s | 26.830 s | 68.423 s |

[Official DAX and installed hashes](compute-sdk-metal-2026-12-03-r6/raw/final-dax.json.gz) · [Round 5 baseline](compute-sdk-metal-2026-12-03-r5.md) · [Merged revert](https://github.com/Lasdw6/Paperplanes/pull/44)

## Guest memory defaults

| Diagnostic | Install | Typecheck | Direct / kswapd scans | Guest OOM kills |
| --- | ---: | ---: | ---: | ---: |
| #42 overrides A | 36.013 s | 27.711 s | 38,894 / 335,284 | 0 |
| Kernel defaults A | 27.662 s | 26.430 s | 0 / 0 | 0 |
| #42 overrides B | 36.269 s | 26.707 s | 0 / 239,548 | 0 |
| Kernel defaults B | 35.242 s | 26.302 s | 0 / 304,680 | 0 |
| #42 OOM repeat 1 | 36.026 s | 26.192 s | 0 / 116,204 | 0 |
| #42 OOM repeat 2 | 36.434 s | 26.261 s | 19,910 / 365,386 | 0 |
| Defaults, 500 MiB/s control | 13.549 s | 28.608 s | 0 / 0 | 0 |

The shipped settings bounded dirty writeback at 64/192 MiB and set watermark scale 50. Both
paired installs were faster with kernel ratios 10/20 and watermark scale 10. The size of the
improvement and reclaim counts varied across pairs. The final guest booted with kernel
defaults, and #41's OOM telemetry stayed enabled when requested.

Round 6 recorded 0 guest OOM kills across these 16-GiB diagnostics. The lowest sampled
MemAvailable (#42 OOM repeat 2) was 1.93 GiB, with 13.05 GiB of anonymous pages. Shmem was
0.86 MiB, unevictable 4 KiB, mlocked 0 KiB, slab 413 MiB, of which 40 MiB was unreclaimable,
and page tables 33 MiB. The guest had zero swap. Root and /tmp were ext4-backed, and the 64
MiB /dev/shm was empty at startup. The device inventory contained virtio block, network and
vsock. The peak sampled sum of guest tsgo RSS was 13.04 GiB.

The bare host ran the same typecheck on eight affined CPUs. Across 30 compiler invocations,
the largest tsgo `time -v` RSS was 4.62 GiB. The peak sampled sum across concurrent tsgo
processes was 11.23 GiB. The RSS sum can count shared pages more than once. Anonymous compiler
memory dominated the guest samples. The archived round 5 kernel log records a global OOM and a
killed tsgo process with 2.57 GiB of anonymous RSS. The seven new typechecks completed, so the
cause of the earlier kill remains unconfirmed.

[Guest meminfo, reclaim, and dmesg](compute-sdk-metal-2026-12-03-r6/raw/memory-controls.json.gz) · [Bare-host time and RSS samples](compute-sdk-metal-2026-12-03-r6/raw/native-typecheck.json.gz) · [Round 5 OOM evidence](compute-sdk-metal-2026-12-03-r5/raw/r7iz-dax-sync.json.gz)

## Network and disk controls

| 12-stream download | Host MiB/s | Guest MiB/s | Guest TCP retransmits | Guest lookup p50 |
| --- | ---: | ---: | ---: | ---: |
| registry.npmjs.org | 661.5 | 428.6 | 0 | 0.85 ms |
| S3 (us-east-2) | 1002.1 | 675.0 | 0 | 0.85 ms |

Host ENI MTU was 9001 and both veth ends, TAP and guest eth0 were 1500. Guest TCP PMTU was
1500 on both downloads. Veth and TAP had GSO, TSO and GRO enabled, plus TX checksum offload.
TAP RX checksum offload was fixed off. The guest lookups used the pinned hosts entries in the
DAX image.

The Firecracker net event-loop thread used 0.08 s of CPU over the 0.214 s npm batch and 0.21 s
over the 0.284 s S3 batch. Host and namespace conntrack showed zero drops, early drops and
failed inserts. On a separate S3 batch, timed conntrack and nftables hooks accounted for
approximately 0.74 and 3.01 µs per observed host-veth packet, including host and namespace
hooks and probe overhead.

The guest delivered hundreds of MiB/s over its normal egress policy. With kernel defaults,
raising the diagnostic disk budget from 125 to 500 MiB/s reduced install from 27.662–35.242 s
to 13.549 s on the same host. That approached round 5's 10.897 s bare-host install and
identifies disk bandwidth as a major limiter in this test. The official comparison retained
the default drive budget and the existing egress policy.

Round 5's t3.medium reported zero earned credits and nonzero surplus use around Burst,
consistent with Unlimited mode. CPU steal was unmeasured, and the five-minute samples leave
the 55 ms pre-send increase unattributed.

[MTU, offloads, retransmits, thread CPU and packet-cost evidence](compute-sdk-metal-2026-12-03-r6/raw/network.json.gz) · [Round 5 runner CloudWatch samples](compute-sdk-metal-2026-12-03-r6/raw/round-5-runner-credits.json)

The final inventory at `2026-12-03T18:12:17Z` counted zero active instances, EBS volumes, and
ENIs in us-east-1, us-east-2 and us-west-2, along with zero remaining test VPC, networking, or
launch resources. The regional S3 fixture was deleted.

[Before inventory](compute-sdk-metal-2026-12-03-r6/raw/aws-before.json) · [Final inventory](compute-sdk-metal-2026-12-03-r6/raw/aws-after.json) · [S3 cleanup evidence](compute-sdk-metal-2026-12-03-r6/raw/s3-cleanup.json)
