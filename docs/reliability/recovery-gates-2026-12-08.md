# API restart and planned reboot recovery on nested EC2 KVM

The alpha.13 soak observed 30.315 s after `kill-server`, no completed recovery streak after `restart-server`, and 852.340 s after `reboot`. The stock m5zn.metal preflight took 834.053 s to return to SSH before Paperplanes was installed. That observation puts most of the bare-metal reboot delay before runtime startup. [Alpha.13 report](v0.1.0-alpha.13.md) · [Metal preflight](v0.1.0-alpha.13-evidence/preflight.json)

The alpha.13 workload recorded its first successful creates 2.950 s into the kill window and 6.825 s into the restart window. Those timestamps measure create acknowledgements. The recovery gate requires three complete create and fsynced exec round trips. [Alpha.13 request events](v0.1.0-alpha.13-evidence/soak/events.jsonl.gz)

| Scenario | Gate | c8i.4xlarge control | c8i.4xlarge candidate |
| --- | ---: | ---: | ---: |
| `kill-server` | 30 s | 16.398 s | 15.285 s |
| `restart-server` | 30 s | 10.400 s | 8.233 s |
| `reboot` | 180 s | 35.586 s | 33.890 s |

## Setup

The paired control and candidate used the same c8i.4xlarge Spot instance with nested virtualization in `us-east-2c`, Ubuntu 24.04, kernel `7.0.0-1021-aws`, Firecracker `v1.14.1`, a 100 GiB gp3 XFS sandbox filesystem, and a separate 4 GiB gp3 ext4 state filesystem. The effective regional standard Spot quota was 32 vCPUs. The request for 192 was still open. The independent Debian WSL runner used Node `v24.23.0`, an SSH tunnel for the loopback API, and separate SSH connections for host telemetry.

The runs used the same attested alpha.13 guest image and stock `agent` profile. The control used `5ebca64`, including the independent probe sentinel and unattended state-mount recovery. The first candidate used `2c93665`. Its reboot passed after one cold create returned HTTP 500 when the guest initialization acknowledgement timed out. The final candidate, `3d9d9b1`, uses the existing nonce-based recovery for cold launches on guest protocol 5 and later. [Fault matrix and recovery definition](../../bench/reliability/README.md)

The external density calibration used 20 baseline trials and a 20-second hold at count two. The control and first candidate each degraded at count two. The final candidate used five local calibration trials and confirmed count two after an initial single-VM trial reported sustained I/O pressure. The independent runner used one workload lane plus the probe in all three runs. It scheduled `kill-server`, `restart-server`, and `reboot` at 20, 85, and 150 seconds. The final run entered normal cleanup after passing the three fault checkpoints.

## Runtime phases

On the control reboot, the node started at 4.874 s after kernel boot. The network pool was ready at 5.261 s, the warm pool at 23.500 s, and the API was listening at 23.617 s. Preparing the warm template and pool occupied 18.239 s between the two pool checkpoints. After `kill-server` the API began listening again in 5.102 s on the control and 5.217 s on the first candidate, including systemd's five-second restart delay. After ordinary `restart-server` it began listening again in 38 ms and 44 ms, respectively. The fresh-work measurement also includes generation sampling, the probe cadence, and the three completed round trips.

On the first candidate reboot the node was ready at 5.006 s after kernel boot, and the API was listening at 5.169 s. Startup resource recovery took 156 ms, the state open took 64 ms, and the 4 GiB base image verification took 6.179 s. The first cold launch finished at 13.193 s while the warm template was still being prepared. The template finished at 23.434 s. Cold launches use the verified image and perform the same identity initialization and warmup before publication. The node shares the verified inode between template preparation and foreground creates within the process.

On the final candidate reboot, the node was ready at 6.413 s after kernel boot, the API at 6.554 s, and the first cold launch at 14.467 s. The warm template finished at 24.239 s. All five probes that started after the scheduled reset completed successfully.

With a 35-second guest exec already in progress, a separate restart exercise measured 33.087 s to an authenticated sandbox lookup on the control and 15.300 s on the final candidate. The candidate closed the in-flight client connection at its stop limit. The same guest survived on both builds and retained the marker written by the command.

## Verification

Each run passed its scenario-specific resource and SQLite checks and reported zero residual resources at the final checkpoint. Both API faults preserved the existing guest and its marker. Each reboot reclaimed the old VMMs and restored warm capacity. The final build also passed the isolated KVM cold-create ordering and network pool tests. [Fault checks, timing excerpts, and AWS cleanup](recovery-gates-2026-12-08-evidence.json)

AWS confirmed both fixture instances were terminated, neither Spot request was active, and the fixture EBS volumes, network interfaces, and security group were gone.

These are short, single-host nested-KVM measurements. The three-minute gate for the m5zn.metal fixture remains unverified with the candidate.
