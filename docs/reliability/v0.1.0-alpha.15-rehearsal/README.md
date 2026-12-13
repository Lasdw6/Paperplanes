# Runtime v0.1.0-alpha.15 fault rehearsal

The release rehearsal ran on an On-Demand EC2 m5zn.metal in us-east-2b with a 60 GiB boot memory cap, 400 GiB gp3 XFS sandbox storage and a separate 4 GiB gp3 ext4 SQLite device-mapper volume. A c7i.large ran the workload, the private API relay and the independent SSH observations. Both hosts held automatic package updates.

The matrix tested a local build of main at `71578f95c46cb0e7185d9387e7aa36b50fd43f14`. The installed runtime SHA-256 was `80f23673d526062c95666e43960f4b7466ca667688289025c417391e365318c6`. Its guest assets came from the checksum-verified alpha.14 release because the guest source, protocol and image inputs matched. The upgrade trial started on the attested alpha.14 artifact and attempted to install the local rehearsal build under load.

Density passed at 2 lanes and first degraded at 3 lanes. The matrix ran for 50.42 minutes with two lanes and an additional recovery probe slot. The SQLite fsync fault covers the SQLite storage impairment row.

## Fault observations

The saved reports record 18 passes and 1 failure across the 19 scenarios after repeats. Every outcome below is report-only. The complete event and host logs remain unavailable.

| Fault | Outcome | Runtime recovery (s) | Platform boot (s) | End to end (s) | Failed checks |
| --- | --- | ---: | ---: | ---: | --- |
| kill-server | pass | 11.064 | — | — | — |
| restart-server | pass | 11.064 | — | — | — |
| restart-pilot | pass | 2.724 | — | — | — |
| pilot-loss | pass | 0.000 | — | — | — |
| runner-loss | pass | 3.935 | — | — | — |
| guest-oom | pass | 4.066 | — | — | — |
| host-memory-pressure | pass | 3.151 | — | — | — |
| clock-skew | pass | 2.652 | — | — | — |
| spot-notice | pass | 2.624 | — | — | — |
| near-full-sandboxes | pass | 2.526 | — | — | — |
| full-sandboxes | pass | 2.760 | — | — | — |
| full-state | pass | 6.755 | — | — | — |
| sqlite-fsync | pass | 5.471 | — | — | — |
| kill-vmm | fail | 3.066 | — | — | surviving sentinels preserved |
| kill-node | pass | 26.752 | — | — | — |
| restart-node | pass | 25.328 | — | — | — |
| reboot | fail | — | 808.770 | — | three fresh create and exec round trips |
| crash-host | fail | — | — | — | fault execution and observation |
| upgrade | fail | 2.170 | — | — | next version installed under load |
| kill-vmm repeat | pass | 3.087 | — | — | — |
| reboot repeat | pass | 22.113 | 815.265 | 837.378 | — |
| crash-host repeat | fail | — | 803.666 | — | three fresh create and exec round trips, same writable state filesystem recovered, no fault resource leaks, SQLite quick_check |
| crash-host offset mapper repeat | pass | 24.040 | 812.509 | 836.549 | — |

The stock boot preflight observed a new boot over SSH in 829.743 seconds. The installed preflight took 836.897 seconds, returned both original filesystem UUIDs writable and retained the package hold. The reboot and crash rows measure runtime recovery from the first new boot observed over SSH.

The first VMM fault recovered fresh work in 3.066 seconds and retired the victim. The injector selected the only long-lived marker sentinel, which left the neighbor continuity check without evidence. The VMM repeat report records a separate marker sentinel and recovery in 3.087 seconds. Its raw event and host logs are unavailable, so the neighbor heartbeat, three-probe sequence and cleanup cannot be independently verified.

The initial reboot brought up the runtime, but the runner's SSH relay hit systemd's start limit during the platform outage. The runner recorded 180 failed reconciliation requests within the runtime budget. The recovery summary omitted those failures and the crash fault could not read inventory. The boot repeat used the patched harness and a relay configured to keep reconnecting. The surviving excerpt covers the initial reboot's failed retries only. The complete initial reboot and repeat cannot be replayed from it. [Original probe retries](reboot-probe-retries.jsonl.gz)

The first crash repeat verified the offline guest marker. The zero-offset state mapper exposed the ext4 UUID on the backing device and the mapper, and the boot selected the backing device for fsck. The offline check refused that busy device, leaving the API unavailable. The final repeat used a fresh EBS volume with a 2,048-sector mapping offset. It recalibrated density after the sandbox volume's NVMe device name changed. The harness also recorded failed probe cleanup attempts when they blocked the recovery slot. [Original mount failure](crash-state-mount.txt) · [Replacement mount](replacement-state-mount.txt)

The stock upgrade installer refused to proceed while sandboxes were active. The run confirmed that the prior version and binary stayed installed and fresh work resumed. [Upgrade limitation](https://github.com/Lasdw6/Paperplanes/issues/134)

## Evidence

- Primary matrix run `328b919d-a4f3-4091-be05-9df726d7dbf2`. [Report](rehearsal-matrix/report.json) · [Density](density-rehearsal/report.json)
- Focused upgrade run `5d04a2c0-a48f-48ef-b65c-88c6d881d6ae`. [Report](rehearsal-upgrade/report.json) · [Density](density-upgrade/report.json)
- Focused VMM repeat `d658e2f8-1ed2-4db9-a5a6-a16ff6674d9a`. [Report](rehearsal-vmm-retry/report.json)
- Reboot and crash repeat `c12c4385-7f23-4acc-aa33-4b57ae271abf`. [Report](rehearsal-boot-retry/report.json)
- Crash repeat with the offset mapper `ef0628ca-4995-4964-bf06-7a75bde991b2`. [Report](rehearsal-crash-repeat/report.json) · [Density](density-crash-repeat/report.json)
- [Stock reboot preflight](stock-reboot-preflight.json) · [Installed reboot preflight](installed-reboot-preflight.json)
- AWS verified zero resources scoped to this rehearsal after teardown. [Audit](aws-cleanup-audit.json)

The recovered working directory supplied the matrix and upgrade plans, the launch scripts for the three focused repeats, and the base source archive. The recovered input manifest retains the dated run reports' requested durations, density fractions and probe intervals, plus the scheduled faults and holds. It omits deployment paths and external hook arguments. [Recovered run inputs](recovered-run-inputs.json)

The base archive identifies `71578f95c46cb0e7185d9387e7aa36b50fd43f14`. Applying the recovered patch to that revision produces runner and scorer files byte-identical to those in `7f3734448010fc2817045833b368b7b8c6eda55e`. The following command shows that code change.

```sh
git diff 71578f95c46cb0e7185d9387e7aa36b50fd43f14 7f3734448010fc2817045833b368b7b8c6eda55e -- bench/reliability/run.mjs bench/reliability/results.mjs
```

The monitor files contain checkpoints of the reports. The source and schedule evidence helps reconstruct the setup, while the VMM heartbeat, probe streak and cleanup and the complete reboot sequence still require the missing raw logs.

Future runs automatically retain the full raw logs and their run inputs in the output directory. [Reliability harness evidence archive](../../../bench/reliability/README.md#raw-evidence-archive)
