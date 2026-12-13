# PR #167 bare-metal live-upgrade test

**Failed.** The installed node could not re-enter a survivor's network namespace
after systemd stopped it. The candidate and the restored baseline both entered
a restart loop. The normal forward phase was skipped, and the API remained
unavailable with the upgrade fence in place. [Stock runner evidence](raw/upgrade-evidence.json)
· [Node and API journal](raw/main-systemd.log#L14) · [Installer journal](raw/main-upgrade-journal.log#L4)

## Fixture

One Spot c5.metal instance ran Ubuntu 24.04.5 on kernel
7.0.0-1021-aws in us-east-2a. It had 96 logical CPUs, KVM, cgroup v2,
systemd 255, Firecracker v1.14.1, and a separate 96 GiB XFS sandbox
volume with reflink enabled. SSM carried the commands and evidence.
[Host inventory](raw/host.txt) · [AWS record](raw/aws-cleanup.json)

Both bundles were built on the host from PR #167 at
3fe56178f1b40c50e12cb1559daaed5b8aadad70 using the release workflow's
musl build and checksum layout. A used v0.0.0. For B, a throwaway local
commit changed the runtime package version and its lockfile entry to
v0.1.0. The binaries had different SHA-256 hashes and reported reattach
protocol v2-reattach-5. The compatibility manifests matched. The
on-disk handoff file used format 4. Bundle A was installed through
install/install.sh with 16 configured prepared network slots.
[Bundle A checksums](raw/bundle-A-SHA256SUMS) · [Bundle B checksums](raw/bundle-B-SHA256SUMS)
· [Runtime A compatibility](raw/bundle-A-runtime-compat.json) · [Runtime B compatibility](raw/bundle-B-runtime-compat.json)
· [Version-only patch](raw/bundle-B-version-only.patch) · [Baseline installer log](raw/baseline-install.log)

The documented bench/reliability/upgrade-under-load.py run used
--sandboxes 16, --max-command-gap-ms 30000, and --approve-delete-created.
The runner config pins the successor installer and checksum-file
digests. Each additional fault used a fresh stock install after a fenced
failure. I quarantined the previous runtime state and retired only the
disposable fixture's VM processes and network resources between those
attempts. The installed code and systemd unit definitions came from the
tested revision throughout. [Runner config](raw/upgrade-config.json)
· [Fixture reset example](raw/b-fixture-reset.log)

## 16-sandbox run

- The first installer attempt exited 1 after 80,631 ms. The candidate
  could not acknowledge reattachment, so the planned post-acknowledgement
  injection was never reached. Rollback restored the baseline binary
  hash and version, and the restored node failed the same startup check.
  At 13:00:23 UTC the installer recorded an incomplete rollback and a retained
  backup. The forward phase was skipped. [Raw installer output](raw/upgrade-evidence.json)
  · [Installer journal](raw/main-upgrade-journal.log)
- After the last successful command in each of the 16 guest streams,
  the observed gaps reached lower bounds of 64,831 to 64,916 ms. The lack of successful bracketing samples left the
  maximum gaps and post-upgrade guest boot-ID continuity unverified.
  The summary records every sandbox ID, observed boot ID, pre-upgrade
  Firecracker identity, and gap lower bound. All 16 runner delete calls
  failed while the API was unavailable. [Per-sandbox summary](summary.json)
  · [Raw command samples and cleanup errors](raw/upgrade-evidence.json)
- The host still had all 16 original Firecracker PIDs in their VM
  cgroups, and entering their network namespaces through the live
  process showed 16 TAP devices. The named /run/netns paths from the
  failing handoff resolved to tmpfs backing files, and the node's
  ip -n lookup returned EINVAL. The corrected shutdown probe also
  saw nsfs mounts for prepared stacks inside the running node's
  mount namespace. The stock service uses systemd filesystem namespace
  settings that disable propagation of its mounts back to the host.
  [Live cgroups, mounts and TAPs](raw/wedge-live-state.log)
  · [Mount observations from the shutdown probe](raw/c-repeat.json)
  · [Node unit at line 16](https://github.com/Lasdw6/Paperplanes/blob/3fe56178f1b40c50e12cb1559daaed5b8aadad70/install/paperplanes-node.service#L16)
  · [Named namespace creation at line 83](https://github.com/Lasdw6/Paperplanes/blob/3fe56178f1b40c50e12cb1559daaed5b8aadad70/crates/pp-vmm/src/firecracker/network.rs#L83)
  · [Survivor TAP verification at line 132](https://github.com/Lasdw6/Paperplanes/blob/3fe56178f1b40c50e12cb1559daaed5b8aadad70/crates/pp-vmm/src/firecracker/network.rs#L132)
  · [systemd mount propagation](https://freedesktop.org/software/systemd/man/latest/systemd.exec.html#PrivateMounts=)

## Additional probes

For the two mid-swap signals, a Bash DEBUG trap paused the stock installer
after the candidate binary and version files were installed and before
it released the node lock. The test independently checked the candidate
digest, pending handoff, durable swap marker and API fence before sending
the real signal.

| Probe | Result | Evidence |
| --- | --- | --- |
| (a) Kill one of two survivor Firecracker processes during upgrade | **Fail.** The candidate and rollback entered the namespace startup failure. The explicit recovery attempt exited 1, the catalog request timed out, the killed sandbox still had dead=0, and its cgroup remained. The failure also occurred with no kill in the main run, so this run could not isolate the survivor-loss fix. | [Injection and host state](raw/probes.json) · [Installer](raw/a-installer.log) · [Recovery](raw/a-recover.log) · [systemd](raw/a-systemd.log) |
| (b) Restart after a committed upgrade, create a sandbox, and restart again | **Blocked before either restart.** The separate one-sandbox forward attempt exited 1 with the same startup failure. | [Forward installer](raw/b-forward-install.log) · [systemd](raw/b-systemd.log) |
| (c) Check prepared network teardown on graceful stop | **Pass on repeat.** The first probe required an empty internal inventory and stopped before shutdown when it saw the stock warm VM. The repeat confirmed no API-owned sandboxes, one internal VM and nine prepared stacks with TAPs and nftables. The node exited successfully and all nine prepared namespaces, host veths and associated nftables entries were gone. | [Initial probe](raw/probes.json) · [Repeat and before/after network state](raw/c-repeat.json) · [systemd](raw/c-repeat-systemd.log) |
| (d) Recover after SIGKILL of the installer mid-swap | **Fail.** The installer exited -9. install.sh --recover restored v0.0.0 and exited 1. The node still failed survivor namespace verification, and the backup and fence remained. | [Injection and recovery state](raw/probes.json) · [Recovery](raw/d-recover.log) · [systemd](raw/d-systemd.log) |

The relevant code paths are the installer swap and start at
install/install.sh:470, the candidate health check at
install/live_upgrade_helpers.sh:446, same-boot recovery at
install/live_upgrade_helpers.sh:354, and prepared stack teardown at
crates/pp-vmm/src/firecracker/network/pool.rs:153.
[Swap and candidate start](https://github.com/Lasdw6/Paperplanes/blob/3fe56178f1b40c50e12cb1559daaed5b8aadad70/install/install.sh#L470)
· [Commit check](https://github.com/Lasdw6/Paperplanes/blob/3fe56178f1b40c50e12cb1559daaed5b8aadad70/install/live_upgrade_helpers.sh#L446)
· [Recovery](https://github.com/Lasdw6/Paperplanes/blob/3fe56178f1b40c50e12cb1559daaed5b8aadad70/install/live_upgrade_helpers.sh#L354)
· [Network pool shutdown](https://github.com/Lasdw6/Paperplanes/blob/3fe56178f1b40c50e12cb1559daaed5b8aadad70/crates/pp-vmm/src/firecracker/network/pool.rs#L153)

## AWS cleanup

EC2 accepted termination of the sole instance, i-0df113435d391994a,
at 13:15:43 UTC and later reported it terminated. The first cleanup
check saw a delayed EC2 shutdown, followed by a successful verification
after the force retry. The Spot request was canceled, and the temporary
SSM instance profile and role were deleted. The two EBS volumes,
vol-03a941c0eb40629b1 and vol-0428ee8b9cd7f9ad8, returned
InvalidVolume.NotFound. Final describe queries for Run=upgrade-167
returned zero nonterminal EC2 instances, EBS volumes, security groups,
keypairs, ENIs or active Spot requests. [AWS cleanup proof](raw/aws-cleanup.json)
· [Force termination request](raw/aws-force-terminate.json)

The published AWS cleanup receipt uses placeholders for the AWS account ID,
public IP addresses and public DNS names. The SSM archive digest records the
host evidence archive verified at collection. The controller wrote the cleanup
receipt separately.
