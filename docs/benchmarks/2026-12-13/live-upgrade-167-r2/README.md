# PR #167 bare-metal live-upgrade retest

**Main run passed. Ordinary node restart failed.** The injected post-reattachment failure rolled back to A, and the forward upgrade committed B. All 16 guests kept their original boot IDs and Firecracker process identities. The longest measured command gap was 3,776 ms during rollback and 2,519 ms during the forward upgrade, against the 30,000 ms limit. The separate ordinary-restart probe reproduced guest loss across two sequential restarts. [Stock runner evidence](raw/upgrade-evidence.json) · [Installer handoff journal](raw/paperplanes-retired-r2-a-handoff.log) · [Node and API journal](raw/main-systemd.log) · [Restart repeat](raw/b-repeat.json)

This run tested revision `e44ab8062e2f411fad3b44131c79d27ad0bfd31a` on the same Spot c5.metal fixture and Ubuntu 24.04 AMI as the first round. The sandbox storage is a dedicated 96 GiB XFS volume with reflink enabled. Commands and evidence travel through SSM. [Tested revision](https://github.com/Lasdw6/Paperplanes/tree/e44ab8062e2f411fad3b44131c79d27ad0bfd31a) · [First-round report](../live-upgrade-167/README.md)

## Fixture and procedure

The host builds both Linux musl bundles from the pinned revision using the release workflow's inputs and checksum layout. Bundle A uses v0.0.0. Bundle B uses a local v0.1.0 package and lockfile edit. The baseline install uses the stock service and 16 prepared network slots.

~~~sh
python3 -B bench/reliability/upgrade-under-load.py \
  --config /srv/upgrade-167-r2/raw/upgrade-config.json \
  --sandboxes 16 --max-command-gap-ms 30000 \
  --approve-delete-created --out /srv/upgrade-167-r2/raw/upgrade-evidence.json
~~~

For the mid-swap probes, the driver stops the installer at the top-level node-lock release after verifying the durable swap marker, pending handoff, API fence and installed successor digest. It uses real process signals. The degraded-recovery probe temporarily removes `CAP_SYS_PTRACE` from the node service while the installer is paused. The driver removes the override before the final recovery attempt.

The fixture workflow and the two probe entry points are recorded alongside the measurements. [AWS and SSM driver](driver/aws-run.py) · [Metal build and load run](driver/build-and-run.sh) · [Fault probes](driver/probe-scenarios.py) · [Restart repeat](driver/b-repeat.py)

## Bundle and installer evidence

Both bundles report `v2-reattach-6` and have matching compatibility manifests. The packaged runtime digests differ. The stock baseline service installed with `CAP_SYS_PTRACE`. [A protocol](raw/bundle-A-runtime-compat.json) · [B protocol](raw/bundle-B-runtime-compat.json) · [A checksums](raw/bundle-A-SHA256SUMS) · [B checksums](raw/bundle-B-SHA256SUMS) · [B version-only diff](raw/bundle-B-version-only.patch) · [Installed unit](raw/installed-node-unit.txt) · [Host inventory](raw/host.txt)

The injection returned exit 2 after 21,468 ms and reached `rolled_back`. The forward installer returned exit 0 after 20,447 ms and reached `committed`. The same 16 host Firecracker PIDs and process start ticks appear before the injection, after rollback and after commit. All runner-created sandboxes were deleted through the API. [Runner configuration](raw/upgrade-config.json) · [Runner evidence](raw/upgrade-evidence.json)

## Per-sandbox command gaps

The gaps are the largest intervals between consecutive successful guest commands spanning each phase. The boot ID shown was observed before the injection, after rollback and after commit. [Command samples](raw/upgrade-evidence.json) · [Machine-readable summary](summary.json)

| Sandbox ID | Rollback max (ms) | Forward max (ms) | Boot ID preserved | Guest boot ID |
| --- | ---: | ---: | --- | --- |
| `31f28f35-7813-41e8-882a-9fc051c2cdb6` | 3767 | 2268 | Yes | `f99e9f8f-2439-469d-8f8d-4f675c6fce41` |
| `a4c93d28-07a0-495e-862d-5f73c90e6c42` | 3516 | 2264 | Yes | `6dd8f50f-2773-45a1-b7bf-a8de6060c075` |
| `9dfa7bef-f3c7-4ab6-98d8-3bc4e6f67bd7` | 3521 | 2267 | Yes | `159a3843-dd35-4e8b-9329-a3c6be821cda` |
| `e63ab88a-7de6-4a58-8e5e-1540c69eb490` | 3522 | 2269 | Yes | `733a3907-3ef4-44f5-ace6-60d72d41669e` |
| `ff9f5132-14f8-49fa-9f3b-7f6874524a6a` | 3776 | 2516 | Yes | `a104a2ac-9d29-4558-af0b-04db152767fc` |
| `c2a9948e-3965-4bd7-b11f-f37fa39eace4` | 3521 | 2261 | Yes | `93d983c4-24a4-41b7-9933-c119bdcba964` |
| `8be8b61d-fc32-446f-864d-16b359a51f89` | 3517 | 2515 | Yes | `36d0252a-e723-4a12-9cfa-5d54ad90961b` |
| `8c38ddf5-d71c-4fd6-81ae-36dd2483d5e4` | 3520 | 2515 | Yes | `6af26cf2-2753-4604-a763-69297750f91f` |
| `fa154cc2-faa7-4307-8a2d-0dbfdbce409f` | 3521 | 2269 | Yes | `715a53f8-250d-441d-890d-c2e3c2559633` |
| `9a79a884-69ea-4a35-abcb-ddf5d097018b` | 3776 | 2515 | Yes | `1716c7b2-9d4c-407f-bccf-9d89351460b9` |
| `93f52fdc-a3bc-4b9e-b65c-b8fbca354f78` | 3520 | 2516 | Yes | `647fc711-cf76-4695-856f-4627b7aa7cb7` |
| `f82a851d-86a6-405e-9422-c31ff7255913` | 3519 | 2515 | Yes | `71894f10-a922-4ff2-9b60-d02a8c855746` |
| `ddc7a36c-13f7-4955-b15a-578e0e14a039` | 3522 | 2269 | Yes | `080fac29-4e54-4ec3-b41e-0c101c3fd8a6` |
| `c575431d-9b61-4d89-8fe5-d39b0ddef7de` | 3775 | 2516 | Yes | `0dc6b9e9-890b-4f9f-b2a7-a3b4695df555` |
| `a2172749-2616-48bc-bf67-208a0c8b89a1` | 3520 | 2516 | Yes | `b307018b-e716-4b3a-9b60-e7a769bc21cf` |
| `bfb30c16-228f-4bc7-bac6-9ef95fd1ad08` | 3775 | 2519 | Yes | `143dfe7d-f63c-4e89-945b-739aba00c5c6` |

## Fixture replacement

The first instance, `i-00ee206f4ad2141b4`, built and checksummed Bundle A. The driver called `paperplanes --version`, which prints only the package version. Its protocol check stopped the fixture before the baseline install. The corrected driver calls `paperplanes version` for the human-readable protocol and `paperplanes version --upgrade-compat` for the JSON protocol and schema. [First build log](raw/first-attempt/host-run.log) · [First version output](raw/first-attempt/bundle-A-version.txt) · [Version subcommand implementation](https://github.com/Lasdw6/Paperplanes/blob/e44ab8062e2f411fad3b44131c79d27ad0bfd31a/crates/paperplanes/src/main.rs#L376)

The authorized replacement, `i-075ad843466657127`, launched after an EC2 describe returned `terminated` for the first instance and the tagged-resource checks returned empty. Spot c5.metal capacity was available in `us-east-2c` after capacity errors in `us-east-2a` and `us-east-2b`. Both instances used AMI `ami-064e9f551eeaee19a`. [First cleanup](raw/first-attempt/aws-cleanup.json) · [Replacement preflight and launch](raw/aws-cleanup.json)

## Additional probes

| Probe | Result | Evidence |
| --- | --- | --- |
| (a) Kill one Firecracker during the swap | **Pass.** SIGKILL reached the selected Firecracker after the successor swap. Its cgroup and jail were removed and SQLite recorded `dead=1`. The successor committed. The other 15 retained their boot IDs and Firecracker identities, with guest command gaps of 12,050–12,305 ms. | [Probe measurements](raw/probes.json) · [Installer](raw/a-installer.log) · [Handoff journal](raw/paperplanes-retired-r2-d-handoff.log) |
| (b) Ordinary node restart, create, and restart again | **Fail.** The initial restart exited 1 with a missing-veth error. An independent committed upgrade with 15 guests reproduced the same failure. After systemd recovered, every original Firecracker process was gone and all 15 guest exec calls returned HTTP 410. The driver created one new guest. The second `systemctl restart` exited 0, and that guest's Firecracker process was gone and exec returned HTTP 410. | [First restart journal](raw/b-systemd.log#L6) · [Independent repeat measurements](raw/b-repeat.json) · [Repeat journal](raw/b-repeat-systemd.log#L26) |
| (c) Graceful shutdown removes prepared network stacks | **Pass.** The node exited successfully. All seven observed prepared namespaces, TAP-backed stacks, host veths and associated host nftables entries were gone after shutdown. | [Before and after snapshots](raw/probes.json) · [Node journal](raw/c-systemd.log) |
| (d) SIGKILL the installer mid-swap and run `--recover` | **Pass.** The installer exited on SIGKILL with the durable swap marker and fence observed. Recovery exited 0, restored A, reached `rolled_back` and removed the fence and backup. Both guests retained their boot IDs and Firecracker identities. Their maximum command gaps were 13,027 and 13,276 ms. | [Probe measurements](raw/probes.json) · [Systemd](raw/d-systemd.log) · [Handoff journal](raw/paperplanes-retired-r2-b-repeat-handoff.log#L1) |
| (e) Force the candidate and restored node to fail reattachment | **Pass.** The temporary capability override produced permission errors during reattachment. Rollback reached `rollback_degraded` with the fence removed and the recovery backup retained. Both Firecracker processes, their network namespace inodes and their TAPs survived. Catalog list and detail returned HTTP 200 with the degraded response header. Health, create, delete and exec returned HTTP 503. The first explicit recovery kept the system degraded with the fault in place. The second exited 0 after the override was removed, reached `rolled_back` and restored exec with the original boot IDs. The deliberately extended fault window produced command gaps of 117,066 and 117,067 ms. | [Probe and HTTP evidence](raw/probes.json) · [Systemd failures](raw/e-systemd.log) · [Handoff journal](raw/paperplanes-retired-r2-b-repeat-handoff.log#L5) |

In probe (b), both restart attempts in the independent repeat started with the committed handoff in `upgrade-handoff.completed.json`. Ordinary admission moves it there. Startup loads only the active handoff, so this state takes the cold reconciliation path. That path removes the prior VM cgroups before running orphan network cleanup. The first startup's veth deletion returned `Cannot find device`. The second restart exited 0 and still lost the newly created guest. Successful command samples for every lost guest ended before its restart. [Handoff retirement](https://github.com/Lasdw6/Paperplanes/blob/e44ab8062e2f411fad3b44131c79d27ad0bfd31a/crates/pp-vmm/src/firecracker/upgrade_handoff.rs#L33) · [Startup handoff lookup](https://github.com/Lasdw6/Paperplanes/blob/e44ab8062e2f411fad3b44131c79d27ad0bfd31a/crates/pp-vmm/src/firecracker/upgrade_handoff.rs#L110) · [Cold cgroup reconciliation](https://github.com/Lasdw6/Paperplanes/blob/e44ab8062e2f411fad3b44131c79d27ad0bfd31a/crates/pp-vmm/src/firecracker.rs#L2695) · [Veth deletion](https://github.com/Lasdw6/Paperplanes/blob/e44ab8062e2f411fad3b44131c79d27ad0bfd31a/crates/pp-vmm/src/firecracker/network.rs#L262)

Probe (e) exercised the verified Firecracker process's namespace open and the installer transition that publishes the read-only state before removing the fence. The second recovery used the stock service capabilities. [Namespace open](https://github.com/Lasdw6/Paperplanes/blob/e44ab8062e2f411fad3b44131c79d27ad0bfd31a/crates/pp-vmm/src/firecracker/socket.rs#L417) · [Degraded rollback](https://github.com/Lasdw6/Paperplanes/blob/e44ab8062e2f411fad3b44131c79d27ad0bfd31a/install/live_upgrade_helpers.sh#L302)

## AWS cleanup

The first instance was confirmed terminated at 14:52:48 UTC. Its final tag-scoped describe calls found zero nonterminal instances, volumes, security groups, keypairs, ENIs or active Spot requests. The replacement launched at 14:53:50 UTC. [First cleanup proof](raw/first-attempt/aws-cleanup.json) · [Replacement preflight and instance inventory](raw/aws-cleanup.json)

The launcher requested replacement termination at 15:08 UTC, canceled its Spot request and deleted the temporary SSM role and instance profile. EC2 subsequently confirmed `i-075ad843466657127` terminated. At 15:30:10 UTC, the final describe sequence for `Run=upgrade-167-r2` found zero nonterminal instances, volumes, security groups, keypairs, ENIs or active Spot requests. The replacement's two DeleteOnTermination volumes were `vol-03e90b2755a8a6796` and `vol-0f9da091257362cee`. Its network interface was `eni-0a26a620d58f210a4`. A transient AWS rate limit interrupted one verification pass. The final sequential describes used the same `pprplanes` profile in `us-east-2`. [Final replacement cleanup proof](raw/aws-cleanup.json)
