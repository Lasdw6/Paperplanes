# Phase 1 bare-metal validation · 2026-12-02

One Ubuntu 24.04 amd64 Spot <code>c7i.metal-24xl</code> in <code>us-east-2</code>.
The final run cloned the public branch at
<code>df43f4a5de23f628860de344bbba084c590773e4</code> and built the runtime
and guest directly on the host with [the installer](../../install/install.sh).
The host used an Intel Xeon Platinum 8488C and AWS kernel
<code>7.0.0-1018-aws</code>. A clean runtime installation on the same host
reused the Ubuntu packages downloaded during earlier attempts.

## Self-hosting timeline

All timestamps are UTC. Launch is the EC2 <code>LaunchTime</code>, and host
ready is the cloud-init completion event in the EC2 console log. The first
successful exec occurred during the first installation, before an intermittent
vsock file-transfer error. The later public-source run passed the entire suite.

| Phase | Evidence | Elapsed |
| --- | --- | ---: |
| Provision | EC2 launch 05:37:54 to cloud-init complete and shutdown scheduled 05:38:25 | 31.0 s |
| Initial install | Cloud-init complete to runtime API listening at 05:38:50.452527. Includes SSH and bundle transfer. | ~25.5 s |
| Initial first create and exec | Runtime API listening to the 05:39:01.007367 error logged after the first sandbox exec and file round trip | ≤10.55 s |
| Launch to first successful exec | EC2 launch to that same upper bound | ≤1 min 07.01 s |
| Public source reattempt | Installer fix committed 05:49:01 to the 05:50:33 AWS termination request, which followed the successful test and guest cleanup. Includes push, clone, install and the full suite. | ≤1 min 33 s |
| Launch to successful exec on documented source path | EC2 launch to the same AWS upper bound. Includes the earlier attempts. | ≤12 min 40 s |
| AWS teardown | AWS termination request 05:50:33 to final tag verification 06:04:53 | ~14 min 20 s |

The public-source build itself took 40.00 s according to Cargo. The first
accepted exec ran after all concurrent creates completed. The source
installer's separate start and ready times were not captured in this run.
The validation harness now prints timestamps for install start, install ready,
the create batch, and the first guest exec.

## Public-source test results

| Operation | Result |
| --- | --- |
| Cold create, 10 admitted under 11 concurrent requests | p50 4,975.70 ms, p95 9,017.73 ms |
| <code>uname -a</code>, 10 sandboxes | p50 6.03 ms, p95 6.28 ms |
| Pause and resume | 4.63 ms and 6.65 ms |
| Guest clock after resume | 0.284 ms absolute skew |
| Guest clock after full snapshot restore | 0.667 ms absolute skew |
| Egress | Denied TCP timed out at 3,003.17 ms. Allowlisted TCP connected in 10.03 ms. |

All ten binary file round trips passed. The guest returned distinct stdout,
stderr, and exit status. The server rejected the eleventh concurrent create
with the fleet capacity error and rejected a second sandbox on the single-slot
profile with the profile capacity error. The runtime replayed the original
create result after deletion. Read and operate scopes enforced their limits.
Admin deleted all ten sandboxes. The node rejected a protocol mismatch,
restored a full snapshot with its copied disk, and rejected a CPU mismatch.

The final host check found zero Firecracker processes, sandbox namespaces,
TAP and veth pairs, sandbox nftables tables, jails, or test snapshots.
AWS confirmed the instance was terminated and returned zero remaining test volumes, keys, security groups, interfaces, network resources, snapshots, AMIs, and validation tags. A one-time Spot request was still listed during the first cleanup verification and had closed by the follow-up check. AWS retained the terminated instance and closed Spot request as history without validation tags.

## Operator steps and corrections

1. On the workstation, verified the named profile with
   <code>aws sts get-caller-identity</code>, read the Canonical Ubuntu AMI
   using <code>aws ssm get-parameter</code> against
   <code>/aws/service/canonical/ubuntu/server/24.04/stable/current/amd64/hvm/ebs-gp3/ami-id</code>,
   and checked <code>ec2 describe-vpcs</code>, <code>describe-availability-zones</code>,
   <code>describe-images</code>, and <code>describe-instance-type-offerings</code>.
   All calls used <code>--profile baselayer --region us-east-2</code>.
2. With no VPC in the region, used <code>ec2 create-vpc</code>,
   <code>create-internet-gateway</code>, <code>attach-internet-gateway</code>,
   <code>create-route</code>, and <code>create-subnet</code> to provision a
   disposable public subnet. Used <code>create-security-group</code> and
   <code>authorize-security-group-ingress</code> to allow only TCP 22 from the
   workstation's public address. Used <code>create-key-pair</code> and restricted
   its local file with <code>icacls</code>. Obtained the source address with
   <code>Invoke-RestMethod https://checkip.amazonaws.com</code>. Tagged the
   temporary resources at creation and used <code>ec2 create-tags</code> for the
   default route table, ACL and security group created with the VPC. The tags were
   <code>project=paperplanes-test</code> and <code>owner=codex-phase1</code>.
3. Launched one instance with <code>ec2 run-instances --cli-input-json</code>,
   one-time Spot, terminate on interruption and instance shutdown, and a
   delete-on-termination gp3 root volume. Cloud-init user data ran
   <code>shutdown -h +240</code>. Used <code>ec2 wait instance-running</code>,
   <code>describe-instance-attribute</code>, and SSH with
   <code>test -c /dev/kvm</code> and
   <code>sudo cloud-init status --wait</code> to verify readiness and the timer.
4. For the first path, prepared WSL Debian with
   <code>apt-get update</code> and <code>apt-get install -y build-essential
   musl-tools podman e2fsprogs</code>, installed Rust 1.96.1 with Rustup
   and ran <code>rustup target add x86_64-unknown-linux-musl</code>.
   Built the static binaries using
   <code>CC_x86_64_unknown_linux_musl=musl-gcc cargo build --locked --release
   -p paperplanes -p pp-guest --target x86_64-unknown-linux-musl</code>.
   Packed the binaries and installer inputs with <code>tar -czf</code>, sent
   them with <code>scp</code>, and ran the earlier installer with
   <code>--binary</code> and <code>--guest-binary</code>. An HTTP file call
   failed with <code>Broken pipe</code> after exec and a file round trip
   had already succeeded. Read service logs with <code>sudo journalctl -u
   paperplanes-node -u paperplanes-server --no-pager</code>. Firecracker parses
   the nonblocking vsock CONNECT line as soon as data is readable. The fix
   writes the complete line in one host write.
5. An upload of the earlier bundle structure reached the new source installer
   and failed its complete-checkout preflight because the bundle lacked
   <code>Cargo.lock</code>. The original instructions assumed locally built
   binaries. [The install guide](../install.md) now covers the public source
   checkout, the pinned bootstrap toolchain and artifact origins, scoped
   token generation, service checks, and a create/exec/files/delete smoke test.
   The documented sequence uses only the source clone and the installer.
6. On the same dedicated host, confirmed no Firecracker remained and ran
   <code>sudo systemctl disable --now paperplanes-server.service
   paperplanes-node.service</code>. Used <code>sudo mv</code> to archive only the
   test-created config, data, binaries, service units, and sysctl file.
   Ran <code>sudo systemctl daemon-reload</code>,
   <code>sudo apt-get update -qq</code>, and
   <code>sudo apt-get install -y --no-install-recommends ca-certificates git openssl</code>.
   Cloned with <code>git clone --depth 1 --branch phase1/firecracker
   https://github.com/Lasdw6/Paperplanes.git</code> and ran
   <code>sudo python3 -u install/validate-metal.py .</code> on the checkout.
   The first source attempt failed because malformed shell continuations
   passed a literal <code>+</code> to <code>rustup-init</code>. Fixed the
   installer, pushed the branch, recloned it on the same host, and reran.
7. The successful harness generated the three bearer hashes and ran
   <code>bash install/install.sh --token-config HASHES --max-sandboxes 10
   --profiles-dir PROFILES</code>, then used the loopback HTTP API for the
   validation above. It checked final VM resources with <code>ip netns
   list</code>, <code>ip -j link show</code>, <code>nft list tables</code>,
   <code>pgrep -x firecracker</code>, and the node's state directories.
8. Teardown ran <code>ec2 terminate-instances</code>,
   <code>wait instance-terminated</code>, <code>delete-key-pair</code>,
   <code>delete-security-group</code>, <code>delete-subnet</code>,
   <code>detach-internet-gateway</code>, <code>delete-internet-gateway</code>,
   and <code>delete-vpc</code>. Rechecked the Spot request and removed test tags from the retained history records with <code>ec2 delete-tags</code>. Followed with describe calls for both tags
   and resource types shown below. Used <code>ec2 get-console-output --latest</code>
   and <code>ec2 describe-instances</code> to capture launch and shutdown
   timings. Also queried <code>resourcegroupstaggingapi get-resources</code>
   for the validation tag. When the tag indexes reported deleted entries,
   described the volume, interface, and security group by ID and got
   <code>NotFound</code> for each. Issued <code>ec2 delete-tags</code> and
   reran both tag indexes.

## Transcript

The log includes the installer output, recovery attempts, runtime checks,
console timing markers, and AWS verification. Addresses, account identifiers,
and cloud resource identifiers are redacted.

~~~text
Resolved Canonical Ubuntu 24.04 amd64 gp3 through SSM.
Created the tagged temporary network, key pair and SSH group. TCP 22 is restricted to this machine.
Launched one c7i.metal-24xl Spot instance in us-east-2a with terminate on shutdown and four-hour user-data shutdown.
SSH, /dev/kvm and the cloud-init shutdown timer verified.
Host kernel 7.0.0-1018-aws (x86_64)
Running install/install.sh with a fleet cap of ten.
Reading package lists...
Building dependency tree...
Reading state information...
curl is already the newest version (8.5.0-2ubuntu10.16).
curl set to manually installed.
e2fsprogs is already the newest version (1.47.0-2.4~exp1ubuntu4.1).
e2fsprogs set to manually installed.
iproute2 is already the newest version (6.1.0-1ubuntu6.4).
iproute2 set to manually installed.
nftables is already the newest version (1.0.9-1ubuntu0.1).
nftables set to manually installed.
The following additional packages will be installed:
  containernetworking-plugins golang-github-containers-common
  golang-github-containers-image libjq1 libssl3t64
Recommended packages:
  netavark
The following NEW packages will be installed:
  containernetworking-plugins golang-github-containers-common
  golang-github-containers-image skopeo umoci
The following packages will be upgraded:
  ca-certificates jq libjq1 libssl3t64 openssl
5 upgraded, 5 newly installed, 0 to remove and 16 not upgraded.
Need to get 18.9 MB of archives.
After this operation, 75.8 MB of additional disk space will be used.
Get:1 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 libssl3t64 amd64 3.0.13-0ubuntu3.17 [1947 kB]
Get:2 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 openssl amd64 3.0.13-0ubuntu3.17 [1002 kB]
Get:3 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 ca-certificates all 20261130ubuntu0.24.04.1 [131 kB]
Get:4 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/universe amd64 containernetworking-plugins amd64 1.1.1+ds1-3ubuntu0.24.04.3 [7203 kB]
Get:5 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble/universe amd64 golang-github-containers-image all 5.29.2-2 [33.4 kB]
Get:6 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/universe amd64 golang-github-containers-common all 0.57.4+ds1-2ubuntu0.2 [39.9 kB]
Get:7 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 jq amd64 1.7.1-3ubuntu0.24.04.3 [65.8 kB]
Get:8 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 libjq1 amd64 1.7.1-3ubuntu0.24.04.3 [143 kB]
Get:9 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/universe amd64 skopeo amd64 1.13.3+ds1-2ubuntu0.24.04.3 [6177 kB]
Get:10 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/universe amd64 umoci amd64 0.4.7+ds-4ubuntu0.24.04.3 [2203 kB]
Preconfiguring packages ...
Fetched 18.9 MB in 1s (19.8 MB/s)
(Reading database ...
(Reading database ... 5%
(Reading database ... 10%
(Reading database ... 15%
(Reading database ... 20%
(Reading database ... 25%
(Reading database ... 30%
(Reading database ... 35%
(Reading database ... 40%
(Reading database ... 45%
(Reading database ... 50%
(Reading database ... 55%
(Reading database ... 60%
(Reading database ... 65%
(Reading database ... 70%
(Reading database ... 75%
(Reading database ... 80%
(Reading database ... 85%
(Reading database ... 90%
(Reading database ... 95%
(Reading database ... 100%
(Reading database ... 79306 files and directories currently installed.)
Preparing to unpack .../libssl3t64_3.0.13-0ubuntu3.17_amd64.deb ...
Unpacking libssl3t64:amd64 (3.0.13-0ubuntu3.17) over (3.0.13-0ubuntu3.16) ...
Setting up libssl3t64:amd64 (3.0.13-0ubuntu3.17) ...
(Reading database ...
(Reading database ... 5%
(Reading database ... 10%
(Reading database ... 15%
(Reading database ... 20%
(Reading database ... 25%
(Reading database ... 30%
(Reading database ... 35%
(Reading database ... 40%
(Reading database ... 45%
(Reading database ... 50%
(Reading database ... 55%
(Reading database ... 60%
(Reading database ... 65%
(Reading database ... 70%
(Reading database ... 75%
(Reading database ... 80%
(Reading database ... 85%
(Reading database ... 90%
(Reading database ... 95%
(Reading database ... 100%
(Reading database ... 79306 files and directories currently installed.)
Preparing to unpack .../0-openssl_3.0.13-0ubuntu3.17_amd64.deb ...
Unpacking openssl (3.0.13-0ubuntu3.17) over (3.0.13-0ubuntu3.16) ...
Preparing to unpack .../1-ca-certificates_20261130ubuntu0.24.04.1_all.deb ...
Unpacking ca-certificates (20261130ubuntu0.24.04.1) over (20260816ubuntu0.24.04.2) ...
Selecting previously unselected package containernetworking-plugins.
Preparing to unpack .../2-containernetworking-plugins_1.1.1+ds1-3ubuntu0.24.04.3_amd64.deb ...
Unpacking containernetworking-plugins (1.1.1+ds1-3ubuntu0.24.04.3) ...
Selecting previously unselected package golang-github-containers-image.
Preparing to unpack .../3-golang-github-containers-image_5.29.2-2_all.deb ...
Unpacking golang-github-containers-image (5.29.2-2) ...
Selecting previously unselected package golang-github-containers-common.
Preparing to unpack .../4-golang-github-containers-common_0.57.4+ds1-2ubuntu0.2_all.deb ...
Unpacking golang-github-containers-common (0.57.4+ds1-2ubuntu0.2) ...
Preparing to unpack .../5-jq_1.7.1-3ubuntu0.24.04.3_amd64.deb ...
Unpacking jq (1.7.1-3ubuntu0.24.04.3) over (1.7.1-3ubuntu0.24.04.2) ...
Preparing to unpack .../6-libjq1_1.7.1-3ubuntu0.24.04.3_amd64.deb ...
Unpacking libjq1:amd64 (1.7.1-3ubuntu0.24.04.3) over (1.7.1-3ubuntu0.24.04.2) ...
Selecting previously unselected package skopeo.
Preparing to unpack .../7-skopeo_1.13.3+ds1-2ubuntu0.24.04.3_amd64.deb ...
Unpacking skopeo (1.13.3+ds1-2ubuntu0.24.04.3) ...
Selecting previously unselected package umoci.
Preparing to unpack .../8-umoci_0.4.7+ds-4ubuntu0.24.04.3_amd64.deb ...
Unpacking umoci (0.4.7+ds-4ubuntu0.24.04.3) ...
Setting up umoci (0.4.7+ds-4ubuntu0.24.04.3) ...
Setting up libjq1:amd64 (1.7.1-3ubuntu0.24.04.3) ...
Setting up golang-github-containers-image (5.29.2-2) ...
Setting up containernetworking-plugins (1.1.1+ds1-3ubuntu0.24.04.3) ...
Setting up jq (1.7.1-3ubuntu0.24.04.3) ...
Setting up golang-github-containers-common (0.57.4+ds1-2ubuntu0.2) ...
Setting up openssl (3.0.13-0ubuntu3.17) ...
Setting up ca-certificates (20261130ubuntu0.24.04.1) ...
Updating certificates in /etc/ssl/certs...
rehash: warning: skipping ca-certificates.crt,it does not contain exactly one certificate or CRL
0 added, 8 removed; done.
Running hooks in /etc/ca-certificates/update.d...
done.
Setting up skopeo (1.13.3+ds1-2ubuntu0.24.04.3) ...
Processing triggers for man-db (2.12.0-4build2) ...
Processing triggers for libc-bin (2.39-0ubuntu8.12) ...

Running kernel seems to be up-to-date.

The processor microcode seems to be up-to-date.

Restarting services...
 /etc/needrestart/restart.d/systemd-manager
 systemctl restart packagekit.service ssh.service systemd-hostnamed.service systemd-journald.service systemd-networkd.service systemd-resolved.service systemd-timedated.service systemd-udevd.service udisks2.service

Service restarts being deferred:
 systemctl restart systemd-logind.service

No containers need to be restarted.

User sessions running outdated binaries:
 ubuntu @ session #5: sshd[2390]
 ubuntu @ user manager service: systemd[2140]

No VM guests are running outdated hypervisor (qemu) binaries on this host.
Getting image source signatures
Copying blob sha256:b1dd3d113aab1041fd80cc61d9db7ffbc058f756bf46fc149a0d9aa8b85935f4
Copying config sha256:b1cc73e64d14d8ef890b767427fe0cc67eb4b78ee513cc7166e739f25e2de095
Writing manifest to image destination
Pass 1: Checking inodes, blocks, and sizes
Pass 2: Checking directory structure
Pass 3: Checking directory connectivity
Pass 4: Checking reference counts
Pass 5: Checking group summary information
paperplanes: 4235/262144 files (0.1% non-contiguous), 57950/1048576 blocks
e2fsck 1.47.0 (5-Feb-2023)
Created symlink /etc/systemd/system/multi-user.target.wants/paperplanes-node.service → /etc/systemd/system/paperplanes-node.service.
Created symlink /etc/systemd/system/multi-user.target.wants/paperplanes-server.service → /etc/systemd/system/paperplanes-server.service.
Node protocol v0, Firecracker v1.14.1, CPU Intel(R) Xeon(R) Platinum 8488C
Concurrent create returned ten HTTP 201 and one HTTP 409 capacity_exceeded.
Create p50=5322.66 ms p95=9527.10 ms n=10
Sandbox 01 uname -a and binary file round trip passed (6.44 ms exec).
Traceback (most recent call last):
  File "/home/ubuntu/phase1-bundle/install/validate-metal.py", line 288, in <module>
    main()
  File "/home/ubuntu/phase1-bundle/install/validate-metal.py", line 280, in main
    validate(tokens)
  File "/home/ubuntu/phase1-bundle/install/validate-metal.py", line 179, in validate
    path = file_round_trip(vm_id, operate)
           ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  File "/home/ubuntu/phase1-bundle/install/validate-metal.py", line 76, in file_round_trip
    expect(204, call("PUT", path, token, data, {"Content-Type": "application/octet-stream"}))
  File "/home/ubuntu/phase1-bundle/install/validate-metal.py", line 50, in expect
    raise AssertionError(f"expected HTTP {status}, got {actual}: {body!r}")
AssertionError: expected HTTP 204, got 500: {'error': {'code': 'internal', 'message': 'internal error'}}
Started paperplanes-node.service - Paperplanes sandbox node.
Started paperplanes-server.service - Paperplanes runtime API.
2026-12-02T05:38:50.437773Z  INFO paperplanes: Paperplanes listening address=[address]:8081
2026-12-02T05:38:50.452527Z  INFO paperplanes: Paperplanes listening address=[address]:8080
2026-12-02T05:39:01.007367Z ERROR pp_server::http_error: runtime request failed error=Broken pipe (os error 32)
Initial validation failed. Waiting for a same-host repair before cleanup.
Rerunning the installer and complete validation suite on the same host.
Cleanup verified: zero Firecracker processes, jails, snapshots, namespaces, TAP/veth pairs or nftables tables.
Host kernel 7.0.0-1018-aws (x86_64)
Running the public source installer with a fleet cap of ten.
Run the installer from a complete source checkout and provide existing profile and image paths.
Traceback (most recent call last):
  File "/home/ubuntu/phase1-repair/install/validate-metal.py", line 293, in <module>
    main()
  File "/home/ubuntu/phase1-repair/install/validate-metal.py", line 277, in main
    subprocess.run([
  File "/usr/lib/python3.12/subprocess.py", line 571, in run
    raise CalledProcessError(retcode, process.args,
subprocess.CalledProcessError: Command '['bash', PosixPath('/home/ubuntu/phase1-repair/install/install.sh'), '--token-config', PosixPath('/tmp/paperplanes-validation-7dau442j/hashes.json'), '--max-sandboxes', '10', '--profiles-dir', PosixPath('/tmp/paperplanes-validation-7dau442j/profiles')]' returned non-zero exit status 2.
Started paperplanes-node.service - Paperplanes sandbox node.
Started paperplanes-server.service - Paperplanes runtime API.
2026-12-02T05:38:50.437773Z  INFO paperplanes: Paperplanes listening address=[address]:8081
2026-12-02T05:38:50.452527Z  INFO paperplanes: Paperplanes listening address=[address]:8080
2026-12-02T05:39:01.007367Z ERROR pp_server::http_error: runtime request failed error=Broken pipe (os error 32)
Repair attempt failed.
Resetting the earlier test installation and running the documented public source path on the same bare-metal host.
Removed "/etc/systemd/system/multi-user.target.wants/paperplanes-node.service".
Removed "/etc/systemd/system/multi-user.target.wants/paperplanes-server.service".
Reading package lists...
Building dependency tree...
Reading state information...
ca-certificates is already the newest version (20261130ubuntu0.24.04.1).
ca-certificates set to manually installed.
openssl is already the newest version (3.0.13-0ubuntu3.17).
openssl set to manually installed.
The following additional packages will be installed:
  git-man
Suggested packages:
  git-daemon-run | git-daemon-sysvinit git-doc git-email git-gui gitk gitweb
  git-cvs git-mediawiki git-svn
The following packages will be upgraded:
  git git-man
2 upgraded, 0 newly installed, 0 to remove and 14 not upgraded.
Need to get 4788 kB of archives.
After this operation, 13.3 kB of additional disk space will be used.
Get:1 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 git-man all 1:2.43.0-1ubuntu7.5 [1101 kB]
Get:2 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 git amd64 1:2.43.0-1ubuntu7.5 [3687 kB]
debconf: unable to initialize frontend: Dialog
debconf: (Dialog frontend will not work on a dumb terminal, an emacs shell buffer, or without a controlling terminal.)
debconf: falling back to frontend: Readline
debconf: unable to initialize frontend: Readline
debconf: (This frontend requires a controlling tty.)
debconf: falling back to frontend: Teletype
dpkg-preconfigure: unable to re-open stdin:
Fetched 4788 kB in 0s (81.7 MB/s)
(Reading database ...
(Reading database ... 5%
(Reading database ... 10%
(Reading database ... 15%
(Reading database ... 20%
(Reading database ... 25%
(Reading database ... 30%
(Reading database ... 35%
(Reading database ... 40%
(Reading database ... 45%
(Reading database ... 50%
(Reading database ... 55%
(Reading database ... 60%
(Reading database ... 65%
(Reading database ... 70%
(Reading database ... 75%
(Reading database ... 80%
(Reading database ... 85%
(Reading database ... 90%
(Reading database ... 95%
(Reading database ... 100%
(Reading database ... 79390 files and directories currently installed.)
Preparing to unpack .../git-man_1%3a2.43.0-1ubuntu7.5_all.deb ...
Unpacking git-man (1:2.43.0-1ubuntu7.5) over (1:2.43.0-1ubuntu7.4) ...
Preparing to unpack .../git_1%3a2.43.0-1ubuntu7.5_amd64.deb ...
Unpacking git (1:2.43.0-1ubuntu7.5) over (1:2.43.0-1ubuntu7.4) ...
Setting up git-man (1:2.43.0-1ubuntu7.5) ...
Setting up git (1:2.43.0-1ubuntu7.5) ...
Processing triggers for man-db (2.12.0-4build2) ...
debconf: unable to initialize frontend: Dialog
debconf: (Dialog frontend will not work on a dumb terminal, an emacs shell buffer, or without a controlling terminal.)
debconf: falling back to frontend: Readline
debconf: unable to initialize frontend: Readline
debconf: (This frontend requires a controlling tty.)
debconf: falling back to frontend: Teletype

Running kernel seems to be up-to-date.

The processor microcode seems to be up-to-date.

Restarting services...

Service restarts being deferred:
 systemctl restart systemd-logind.service

No containers need to be restarted.

No user sessions are running outdated binaries.

No VM guests are running outdated hypervisor (qemu) binaries on this host.
Cloning into '/tmp/tmp.IDyF9njNyu'...
d2eabd672563693cd91ca69c13ec5c145d9acb9f
Host kernel 7.0.0-1018-aws (x86_64)
Running the public source installer with a fleet cap of ten.
Reading package lists...
Building dependency tree...
Reading state information...
ca-certificates is already the newest version (20261130ubuntu0.24.04.1).
curl is already the newest version (8.5.0-2ubuntu10.16).
e2fsprogs is already the newest version (1.47.0-2.4~exp1ubuntu4.1).
iproute2 is already the newest version (6.1.0-1ubuntu6.4).
jq is already the newest version (1.7.1-3ubuntu0.24.04.3).
jq set to manually installed.
nftables is already the newest version (1.0.9-1ubuntu0.1).
openssl is already the newest version (3.0.13-0ubuntu3.17).
skopeo is already the newest version (1.13.3+ds1-2ubuntu0.24.04.3).
umoci is already the newest version (0.4.7+ds-4ubuntu0.24.04.3).
The following additional packages will be installed:
  binutils binutils-common binutils-x86-64-linux-gnu bzip2 cpp cpp-13
  cpp-13-x86-64-linux-gnu cpp-x86-64-linux-gnu dpkg-dev g++ g++-13
  g++-13-x86-64-linux-gnu g++-x86-64-linux-gnu gcc gcc-13 gcc-13-base
  gcc-13-x86-64-linux-gnu gcc-x86-64-linux-gnu libasan8 libatomic1 libbinutils
  libc-dev-bin libc6-dev libcc1-0 libcrypt-dev libctf-nobfd0 libctf0
  libdpkg-perl libgcc-13-dev libgomp1 libgprofng0 libhwasan0 libisl23 libitm1
  liblsan0 libmpc3 libquadmath0 libsframe1 libstdc++-13-dev libtsan2 libubsan1
  linux-libc-dev lto-disabled-list make musl musl-dev rpcsvc-proto
Suggested packages:
  binutils-doc gprofng-gui bzip2-doc cpp-doc gcc-13-locales cpp-13-doc
  debian-keyring g++-multilib g++-13-multilib gcc-13-doc gcc-multilib
  manpages-dev autoconf automake libtool flex bison gdb gcc-doc
  gcc-13-multilib gdb-x86-64-linux-gnu glibc-doc bzr libstdc++-13-doc make-doc
Recommended packages:
  fakeroot libalgorithm-merge-perl manpages-dev libc-devtools
  libfile-fcntllock-perl
The following NEW packages will be installed:
  binutils binutils-common binutils-x86-64-linux-gnu build-essential bzip2 cpp
  cpp-13 cpp-13-x86-64-linux-gnu cpp-x86-64-linux-gnu dpkg-dev g++ g++-13
  g++-13-x86-64-linux-gnu g++-x86-64-linux-gnu gcc gcc-13 gcc-13-base
  gcc-13-x86-64-linux-gnu gcc-x86-64-linux-gnu libasan8 libatomic1 libbinutils
  libc-dev-bin libc6-dev libcc1-0 libcrypt-dev libctf-nobfd0 libctf0
  libdpkg-perl libgcc-13-dev libgomp1 libgprofng0 libhwasan0 libisl23 libitm1
  liblsan0 libmpc3 libquadmath0 libsframe1 libstdc++-13-dev libtsan2 libubsan1
  linux-libc-dev lto-disabled-list make musl musl-dev musl-tools rpcsvc-proto
0 upgraded, 49 newly installed, 0 to remove and 14 not upgraded.
Need to get 71.7 MB of archives.
After this operation, 254 MB of additional disk space will be used.
Get:1 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 binutils-common amd64 2.42-4ubuntu2.11 [241 kB]
Get:2 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 libsframe1 amd64 2.42-4ubuntu2.11 [16.6 kB]
Get:3 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 libbinutils amd64 2.42-4ubuntu2.11 [578 kB]
Get:4 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 libctf-nobfd0 amd64 2.42-4ubuntu2.11 [98.8 kB]
Get:5 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 libctf0 amd64 2.42-4ubuntu2.11 [94.5 kB]
Get:6 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 libgprofng0 amd64 2.42-4ubuntu2.11 [849 kB]
Get:7 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 binutils-x86-64-linux-gnu amd64 2.42-4ubuntu2.11 [2463 kB]
Get:8 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 binutils amd64 2.42-4ubuntu2.11 [18.0 kB]
Get:9 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 libc-dev-bin amd64 2.39-0ubuntu8.12 [20.4 kB]
Get:10 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 linux-libc-dev amd64 6.8.0-151.151 [1712 kB]
Get:11 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble/main amd64 libcrypt-dev amd64 1:4.4.36-4build1 [112 kB]
Get:12 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble/main amd64 rpcsvc-proto amd64 1.4.2-0ubuntu7 [67.4 kB]
Get:13 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 libc6-dev amd64 2.39-0ubuntu8.12 [2125 kB]
Get:14 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 gcc-13-base amd64 13.3.0-6ubuntu2~24.04.1 [51.6 kB]
Get:15 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 libisl23 amd64 0.26-3build1.1 [680 kB]
Get:16 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 libmpc3 amd64 1.3.1-1build1.1 [54.6 kB]
Get:17 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 cpp-13-x86-64-linux-gnu amd64 13.3.0-6ubuntu2~24.04.1 [10.7 MB]
Get:18 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 cpp-13 amd64 13.3.0-6ubuntu2~24.04.1 [1042 B]
Get:19 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble/main amd64 cpp-x86-64-linux-gnu amd64 4:13.2.0-7ubuntu1 [5326 B]
Get:20 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble/main amd64 cpp amd64 4:13.2.0-7ubuntu1 [22.4 kB]
Get:21 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 libcc1-0 amd64 14.2.0-4ubuntu2~24.04.1 [48.0 kB]
Get:22 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 libgomp1 amd64 14.2.0-4ubuntu2~24.04.1 [148 kB]
Get:23 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 libitm1 amd64 14.2.0-4ubuntu2~24.04.1 [29.7 kB]
Get:24 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 libatomic1 amd64 14.2.0-4ubuntu2~24.04.1 [10.5 kB]
Get:25 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 libasan8 amd64 14.2.0-4ubuntu2~24.04.1 [3027 kB]
Get:26 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 liblsan0 amd64 14.2.0-4ubuntu2~24.04.1 [1322 kB]
Get:27 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 libtsan2 amd64 14.2.0-4ubuntu2~24.04.1 [2772 kB]
Get:28 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 libubsan1 amd64 14.2.0-4ubuntu2~24.04.1 [1184 kB]
Get:29 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 libhwasan0 amd64 14.2.0-4ubuntu2~24.04.1 [1641 kB]
Get:30 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 libquadmath0 amd64 14.2.0-4ubuntu2~24.04.1 [153 kB]
Get:31 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 libgcc-13-dev amd64 13.3.0-6ubuntu2~24.04.1 [2681 kB]
Get:32 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 gcc-13-x86-64-linux-gnu amd64 13.3.0-6ubuntu2~24.04.1 [21.1 MB]
Get:33 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 gcc-13 amd64 13.3.0-6ubuntu2~24.04.1 [494 kB]
Get:34 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble/main amd64 gcc-x86-64-linux-gnu amd64 4:13.2.0-7ubuntu1 [1212 B]
Get:35 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble/main amd64 gcc amd64 4:13.2.0-7ubuntu1 [5018 B]
Get:36 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 libstdc++-13-dev amd64 13.3.0-6ubuntu2~24.04.1 [2420 kB]
Get:37 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 g++-13-x86-64-linux-gnu amd64 13.3.0-6ubuntu2~24.04.1 [12.2 MB]
Get:38 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 g++-13 amd64 13.3.0-6ubuntu2~24.04.1 [16.0 kB]
Get:39 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble/main amd64 g++-x86-64-linux-gnu amd64 4:13.2.0-7ubuntu1 [964 B]
Get:40 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble/main amd64 g++ amd64 4:13.2.0-7ubuntu1 [1100 B]
Get:41 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble/main amd64 make amd64 4.3-4.1build2 [180 kB]
Get:42 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 libdpkg-perl all 1.22.6ubuntu6.6 [268 kB]
Get:43 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 bzip2 amd64 1.0.8-5.1ubuntu0.1 [34.6 kB]
Get:44 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble/main amd64 lto-disabled-list all 47 [12.4 kB]
Get:45 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble-updates/main amd64 dpkg-dev all 1.22.6ubuntu6.6 [1074 kB]
Get:46 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble/main amd64 build-essential amd64 12.10ubuntu1 [4928 B]
Get:47 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble/universe amd64 musl amd64 1.2.4-2 [416 kB]
Get:48 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble/universe amd64 musl-dev amd64 1.2.4-2 [616 kB]
Get:49 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble/universe amd64 musl-tools amd64 1.2.4-2 [5540 B]
Fetched 71.7 MB in 0s (157 MB/s)
Selecting previously unselected package binutils-common:amd64.
(Reading database ...
(Reading database ... 5%
(Reading database ... 10%
(Reading database ... 15%
(Reading database ... 20%
(Reading database ... 25%
(Reading database ... 30%
(Reading database ... 35%
(Reading database ... 40%
(Reading database ... 45%
(Reading database ... 50%
(Reading database ... 55%
(Reading database ... 60%
(Reading database ... 65%
(Reading database ... 70%
(Reading database ... 75%
(Reading database ... 80%
(Reading database ... 85%
(Reading database ... 90%
(Reading database ... 95%
(Reading database ... 100%
(Reading database ... 79390 files and directories currently installed.)
Preparing to unpack .../00-binutils-common_2.42-4ubuntu2.11_amd64.deb ...
Unpacking binutils-common:amd64 (2.42-4ubuntu2.11) ...
Selecting previously unselected package libsframe1:amd64.
Preparing to unpack .../01-libsframe1_2.42-4ubuntu2.11_amd64.deb ...
Unpacking libsframe1:amd64 (2.42-4ubuntu2.11) ...
Selecting previously unselected package libbinutils:amd64.
Preparing to unpack .../02-libbinutils_2.42-4ubuntu2.11_amd64.deb ...
Unpacking libbinutils:amd64 (2.42-4ubuntu2.11) ...
Selecting previously unselected package libctf-nobfd0:amd64.
Preparing to unpack .../03-libctf-nobfd0_2.42-4ubuntu2.11_amd64.deb ...
Unpacking libctf-nobfd0:amd64 (2.42-4ubuntu2.11) ...
Selecting previously unselected package libctf0:amd64.
Preparing to unpack .../04-libctf0_2.42-4ubuntu2.11_amd64.deb ...
Unpacking libctf0:amd64 (2.42-4ubuntu2.11) ...
Selecting previously unselected package libgprofng0:amd64.
Preparing to unpack .../05-libgprofng0_2.42-4ubuntu2.11_amd64.deb ...
Unpacking libgprofng0:amd64 (2.42-4ubuntu2.11) ...
Selecting previously unselected package binutils-x86-64-linux-gnu.
Preparing to unpack .../06-binutils-x86-64-linux-gnu_2.42-4ubuntu2.11_amd64.deb ...
Unpacking binutils-x86-64-linux-gnu (2.42-4ubuntu2.11) ...
Selecting previously unselected package binutils.
Preparing to unpack .../07-binutils_2.42-4ubuntu2.11_amd64.deb ...
Unpacking binutils (2.42-4ubuntu2.11) ...
Selecting previously unselected package libc-dev-bin.
Preparing to unpack .../08-libc-dev-bin_2.39-0ubuntu8.12_amd64.deb ...
Unpacking libc-dev-bin (2.39-0ubuntu8.12) ...
Selecting previously unselected package linux-libc-dev:amd64.
Preparing to unpack .../09-linux-libc-dev_6.8.0-151.151_amd64.deb ...
Unpacking linux-libc-dev:amd64 (6.8.0-151.151) ...
Selecting previously unselected package libcrypt-dev:amd64.
Preparing to unpack .../10-libcrypt-dev_1%3a4.4.36-4build1_amd64.deb ...
Unpacking libcrypt-dev:amd64 (1:4.4.36-4build1) ...
Selecting previously unselected package rpcsvc-proto.
Preparing to unpack .../11-rpcsvc-proto_1.4.2-0ubuntu7_amd64.deb ...
Unpacking rpcsvc-proto (1.4.2-0ubuntu7) ...
Selecting previously unselected package libc6-dev:amd64.
Preparing to unpack .../12-libc6-dev_2.39-0ubuntu8.12_amd64.deb ...
Unpacking libc6-dev:amd64 (2.39-0ubuntu8.12) ...
Selecting previously unselected package gcc-13-base:amd64.
Preparing to unpack .../13-gcc-13-base_13.3.0-6ubuntu2~24.04.1_amd64.deb ...
Unpacking gcc-13-base:amd64 (13.3.0-6ubuntu2~24.04.1) ...
Selecting previously unselected package libisl23:amd64.
Preparing to unpack .../14-libisl23_0.26-3build1.1_amd64.deb ...
Unpacking libisl23:amd64 (0.26-3build1.1) ...
Selecting previously unselected package libmpc3:amd64.
Preparing to unpack .../15-libmpc3_1.3.1-1build1.1_amd64.deb ...
Unpacking libmpc3:amd64 (1.3.1-1build1.1) ...
Selecting previously unselected package cpp-13-x86-64-linux-gnu.
Preparing to unpack .../16-cpp-13-x86-64-linux-gnu_13.3.0-6ubuntu2~24.04.1_amd64.deb ...
Unpacking cpp-13-x86-64-linux-gnu (13.3.0-6ubuntu2~24.04.1) ...
Selecting previously unselected package cpp-13.
Preparing to unpack .../17-cpp-13_13.3.0-6ubuntu2~24.04.1_amd64.deb ...
Unpacking cpp-13 (13.3.0-6ubuntu2~24.04.1) ...
Selecting previously unselected package cpp-x86-64-linux-gnu.
Preparing to unpack .../18-cpp-x86-64-linux-gnu_4%3a13.2.0-7ubuntu1_amd64.deb ...
Unpacking cpp-x86-64-linux-gnu (4:13.2.0-7ubuntu1) ...
Selecting previously unselected package cpp.
Preparing to unpack .../19-cpp_4%3a13.2.0-7ubuntu1_amd64.deb ...
Unpacking cpp (4:13.2.0-7ubuntu1) ...
Selecting previously unselected package libcc1-0:amd64.
Preparing to unpack .../20-libcc1-0_14.2.0-4ubuntu2~24.04.1_amd64.deb ...
Unpacking libcc1-0:amd64 (14.2.0-4ubuntu2~24.04.1) ...
Selecting previously unselected package libgomp1:amd64.
Preparing to unpack .../21-libgomp1_14.2.0-4ubuntu2~24.04.1_amd64.deb ...
Unpacking libgomp1:amd64 (14.2.0-4ubuntu2~24.04.1) ...
Selecting previously unselected package libitm1:amd64.
Preparing to unpack .../22-libitm1_14.2.0-4ubuntu2~24.04.1_amd64.deb ...
Unpacking libitm1:amd64 (14.2.0-4ubuntu2~24.04.1) ...
Selecting previously unselected package libatomic1:amd64.
Preparing to unpack .../23-libatomic1_14.2.0-4ubuntu2~24.04.1_amd64.deb ...
Unpacking libatomic1:amd64 (14.2.0-4ubuntu2~24.04.1) ...
Selecting previously unselected package libasan8:amd64.
Preparing to unpack .../24-libasan8_14.2.0-4ubuntu2~24.04.1_amd64.deb ...
Unpacking libasan8:amd64 (14.2.0-4ubuntu2~24.04.1) ...
Selecting previously unselected package liblsan0:amd64.
Preparing to unpack .../25-liblsan0_14.2.0-4ubuntu2~24.04.1_amd64.deb ...
Unpacking liblsan0:amd64 (14.2.0-4ubuntu2~24.04.1) ...
Selecting previously unselected package libtsan2:amd64.
Preparing to unpack .../26-libtsan2_14.2.0-4ubuntu2~24.04.1_amd64.deb ...
Unpacking libtsan2:amd64 (14.2.0-4ubuntu2~24.04.1) ...
Selecting previously unselected package libubsan1:amd64.
Preparing to unpack .../27-libubsan1_14.2.0-4ubuntu2~24.04.1_amd64.deb ...
Unpacking libubsan1:amd64 (14.2.0-4ubuntu2~24.04.1) ...
Selecting previously unselected package libhwasan0:amd64.
Preparing to unpack .../28-libhwasan0_14.2.0-4ubuntu2~24.04.1_amd64.deb ...
Unpacking libhwasan0:amd64 (14.2.0-4ubuntu2~24.04.1) ...
Selecting previously unselected package libquadmath0:amd64.
Preparing to unpack .../29-libquadmath0_14.2.0-4ubuntu2~24.04.1_amd64.deb ...
Unpacking libquadmath0:amd64 (14.2.0-4ubuntu2~24.04.1) ...
Selecting previously unselected package libgcc-13-dev:amd64.
Preparing to unpack .../30-libgcc-13-dev_13.3.0-6ubuntu2~24.04.1_amd64.deb ...
Unpacking libgcc-13-dev:amd64 (13.3.0-6ubuntu2~24.04.1) ...
Selecting previously unselected package gcc-13-x86-64-linux-gnu.
Preparing to unpack .../31-gcc-13-x86-64-linux-gnu_13.3.0-6ubuntu2~24.04.1_amd64.deb ...
Unpacking gcc-13-x86-64-linux-gnu (13.3.0-6ubuntu2~24.04.1) ...
Selecting previously unselected package gcc-13.
Preparing to unpack .../32-gcc-13_13.3.0-6ubuntu2~24.04.1_amd64.deb ...
Unpacking gcc-13 (13.3.0-6ubuntu2~24.04.1) ...
Selecting previously unselected package gcc-x86-64-linux-gnu.
Preparing to unpack .../33-gcc-x86-64-linux-gnu_4%3a13.2.0-7ubuntu1_amd64.deb ...
Unpacking gcc-x86-64-linux-gnu (4:13.2.0-7ubuntu1) ...
Selecting previously unselected package gcc.
Preparing to unpack .../34-gcc_4%3a13.2.0-7ubuntu1_amd64.deb ...
Unpacking gcc (4:13.2.0-7ubuntu1) ...
Selecting previously unselected package libstdc++-13-dev:amd64.
Preparing to unpack .../35-libstdc++-13-dev_13.3.0-6ubuntu2~24.04.1_amd64.deb ...
Unpacking libstdc++-13-dev:amd64 (13.3.0-6ubuntu2~24.04.1) ...
Selecting previously unselected package g++-13-x86-64-linux-gnu.
Preparing to unpack .../36-g++-13-x86-64-linux-gnu_13.3.0-6ubuntu2~24.04.1_amd64.deb ...
Unpacking g++-13-x86-64-linux-gnu (13.3.0-6ubuntu2~24.04.1) ...
Selecting previously unselected package g++-13.
Preparing to unpack .../37-g++-13_13.3.0-6ubuntu2~24.04.1_amd64.deb ...
Unpacking g++-13 (13.3.0-6ubuntu2~24.04.1) ...
Selecting previously unselected package g++-x86-64-linux-gnu.
Preparing to unpack .../38-g++-x86-64-linux-gnu_4%3a13.2.0-7ubuntu1_amd64.deb ...
Unpacking g++-x86-64-linux-gnu (4:13.2.0-7ubuntu1) ...
Selecting previously unselected package g++.
Preparing to unpack .../39-g++_4%3a13.2.0-7ubuntu1_amd64.deb ...
Unpacking g++ (4:13.2.0-7ubuntu1) ...
Selecting previously unselected package make.
Preparing to unpack .../40-make_4.3-4.1build2_amd64.deb ...
Unpacking make (4.3-4.1build2) ...
Selecting previously unselected package libdpkg-perl.
Preparing to unpack .../41-libdpkg-perl_1.22.6ubuntu6.6_all.deb ...
Unpacking libdpkg-perl (1.22.6ubuntu6.6) ...
Selecting previously unselected package bzip2.
Preparing to unpack .../42-bzip2_1.0.8-5.1ubuntu0.1_amd64.deb ...
Unpacking bzip2 (1.0.8-5.1ubuntu0.1) ...
Selecting previously unselected package lto-disabled-list.
Preparing to unpack .../43-lto-disabled-list_47_all.deb ...
Unpacking lto-disabled-list (47) ...
Selecting previously unselected package dpkg-dev.
Preparing to unpack .../44-dpkg-dev_1.22.6ubuntu6.6_all.deb ...
Unpacking dpkg-dev (1.22.6ubuntu6.6) ...
Selecting previously unselected package build-essential.
Preparing to unpack .../45-build-essential_12.10ubuntu1_amd64.deb ...
Unpacking build-essential (12.10ubuntu1) ...
Selecting previously unselected package musl:amd64.
Preparing to unpack .../46-musl_1.2.4-2_amd64.deb ...
Unpacking musl:amd64 (1.2.4-2) ...
Selecting previously unselected package musl-dev:amd64.
Preparing to unpack .../47-musl-dev_1.2.4-2_amd64.deb ...
Unpacking musl-dev:amd64 (1.2.4-2) ...
Selecting previously unselected package musl-tools.
Preparing to unpack .../48-musl-tools_1.2.4-2_amd64.deb ...
Unpacking musl-tools (1.2.4-2) ...
Setting up lto-disabled-list (47) ...
Setting up binutils-common:amd64 (2.42-4ubuntu2.11) ...
Setting up linux-libc-dev:amd64 (6.8.0-151.151) ...
Setting up libctf-nobfd0:amd64 (2.42-4ubuntu2.11) ...
Setting up libgomp1:amd64 (14.2.0-4ubuntu2~24.04.1) ...
Setting up bzip2 (1.0.8-5.1ubuntu0.1) ...
Setting up libsframe1:amd64 (2.42-4ubuntu2.11) ...
Setting up rpcsvc-proto (1.4.2-0ubuntu7) ...
Setting up gcc-13-base:amd64 (13.3.0-6ubuntu2~24.04.1) ...
Setting up make (4.3-4.1build2) ...
Setting up libquadmath0:amd64 (14.2.0-4ubuntu2~24.04.1) ...
Setting up libmpc3:amd64 (1.3.1-1build1.1) ...
Setting up libatomic1:amd64 (14.2.0-4ubuntu2~24.04.1) ...
Setting up libdpkg-perl (1.22.6ubuntu6.6) ...
Setting up libubsan1:amd64 (14.2.0-4ubuntu2~24.04.1) ...
Setting up musl:amd64 (1.2.4-2) ...
Setting up libhwasan0:amd64 (14.2.0-4ubuntu2~24.04.1) ...
Setting up libcrypt-dev:amd64 (1:4.4.36-4build1) ...
Setting up libasan8:amd64 (14.2.0-4ubuntu2~24.04.1) ...
Setting up libtsan2:amd64 (14.2.0-4ubuntu2~24.04.1) ...
Setting up libbinutils:amd64 (2.42-4ubuntu2.11) ...
Setting up libisl23:amd64 (0.26-3build1.1) ...
Setting up libc-dev-bin (2.39-0ubuntu8.12) ...
Setting up libcc1-0:amd64 (14.2.0-4ubuntu2~24.04.1) ...
Setting up liblsan0:amd64 (14.2.0-4ubuntu2~24.04.1) ...
Setting up libitm1:amd64 (14.2.0-4ubuntu2~24.04.1) ...
Setting up libctf0:amd64 (2.42-4ubuntu2.11) ...
Setting up cpp-13-x86-64-linux-gnu (13.3.0-6ubuntu2~24.04.1) ...
Setting up libgprofng0:amd64 (2.42-4ubuntu2.11) ...
Setting up libgcc-13-dev:amd64 (13.3.0-6ubuntu2~24.04.1) ...
Setting up libc6-dev:amd64 (2.39-0ubuntu8.12) ...
Setting up libstdc++-13-dev:amd64 (13.3.0-6ubuntu2~24.04.1) ...
Setting up binutils-x86-64-linux-gnu (2.42-4ubuntu2.11) ...
Setting up cpp-x86-64-linux-gnu (4:13.2.0-7ubuntu1) ...
Setting up cpp-13 (13.3.0-6ubuntu2~24.04.1) ...
Setting up gcc-13-x86-64-linux-gnu (13.3.0-6ubuntu2~24.04.1) ...
Setting up binutils (2.42-4ubuntu2.11) ...
Setting up dpkg-dev (1.22.6ubuntu6.6) ...
Setting up gcc-13 (13.3.0-6ubuntu2~24.04.1) ...
Setting up cpp (4:13.2.0-7ubuntu1) ...
Setting up g++-13-x86-64-linux-gnu (13.3.0-6ubuntu2~24.04.1) ...
Setting up gcc-x86-64-linux-gnu (4:13.2.0-7ubuntu1) ...
Setting up gcc (4:13.2.0-7ubuntu1) ...
Setting up musl-dev:amd64 (1.2.4-2) ...
Setting up g++-x86-64-linux-gnu (4:13.2.0-7ubuntu1) ...
Setting up g++-13 (13.3.0-6ubuntu2~24.04.1) ...
Setting up musl-tools (1.2.4-2) ...
Setting up g++ (4:13.2.0-7ubuntu1) ...
update-alternatives: using /usr/bin/g++ to provide /usr/bin/c++ (c++) in auto mode
Setting up build-essential (12.10ubuntu1) ...
Processing triggers for man-db (2.12.0-4build2) ...
Processing triggers for libc-bin (2.39-0ubuntu8.12) ...

Running kernel seems to be up-to-date.

The processor microcode seems to be up-to-date.

Restarting services...

Service restarts being deferred:
 systemctl restart systemd-logind.service

No containers need to be restarted.

No user sessions are running outdated binaries.

No VM guests are running outdated hypervisor (qemu) binaries on this host.
Building static runtime and guest binaries with Rust 1.96.1
error: error: unexpected argument '+' found

Usage: rustup-init[EXE] [OPTIONS]

For more information, try '--help'.

Traceback (most recent call last):
  File "/tmp/tmp.IDyF9njNyu/install/validate-metal.py", line 293, in <module>
    main()
  File "/tmp/tmp.IDyF9njNyu/install/validate-metal.py", line 277, in main
    subprocess.run([
  File "/usr/lib/python3.12/subprocess.py", line 571, in run
    raise CalledProcessError(retcode, process.args,
subprocess.CalledProcessError: Command '['bash', PosixPath('/tmp/tmp.IDyF9njNyu/install/install.sh'), '--token-config', PosixPath('/tmp/paperplanes-validation-7mdhc3mg/hashes.json'), '--max-sandboxes', '10', '--profiles-dir', PosixPath('/tmp/paperplanes-validation-7mdhc3mg/profiles')]' returned non-zero exit status 1.
Started paperplanes-node.service - Paperplanes sandbox node.
Started paperplanes-server.service - Paperplanes runtime API.
2026-12-02T05:38:50.437773Z  INFO paperplanes: Paperplanes listening address=[address]:8081
2026-12-02T05:38:50.452527Z  INFO paperplanes: Paperplanes listening address=[address]:8080
2026-12-02T05:39:01.007367Z ERROR pp_server::http_error: runtime request failed error=Broken pipe (os error 32)
Stopping paperplanes-server.service - Paperplanes runtime API...
paperplanes-server.service: Deactivated successfully.
Stopped paperplanes-server.service - Paperplanes runtime API.
Stopping paperplanes-node.service - Paperplanes sandbox node...
paperplanes-node.service: Deactivated successfully.
Stopped paperplanes-node.service - Paperplanes sandbox node.
paperplanes-node.service: Consumed 2.920s CPU time, 1.8G memory peak, 0B memory swap peak.
Public source validation attempt failed.
Resetting the earlier test installation and running the documented public source path on the same bare-metal host.
Reading package lists...
Building dependency tree...
Reading state information...
ca-certificates is already the newest version (20261130ubuntu0.24.04.1).
git is already the newest version (1:2.43.0-1ubuntu7.5).
git set to manually installed.
openssl is already the newest version (3.0.13-0ubuntu3.17).
0 upgraded, 0 newly installed, 0 to remove and 14 not upgraded.
Cloning into '/tmp/tmp.pgA35LAG49'...
df43f4a5de23f628860de344bbba084c590773e4
Host kernel 7.0.0-1018-aws (x86_64)
Running the public source installer with a fleet cap of ten.
Reading package lists...
Building dependency tree...
Reading state information...
build-essential is already the newest version (12.10ubuntu1).
ca-certificates is already the newest version (20261130ubuntu0.24.04.1).
curl is already the newest version (8.5.0-2ubuntu10.16).
e2fsprogs is already the newest version (1.47.0-2.4~exp1ubuntu4.1).
iproute2 is already the newest version (6.1.0-1ubuntu6.4).
jq is already the newest version (1.7.1-3ubuntu0.24.04.3).
musl-tools is already the newest version (1.2.4-2).
nftables is already the newest version (1.0.9-1ubuntu0.1).
openssl is already the newest version (3.0.13-0ubuntu3.17).
skopeo is already the newest version (1.13.3+ds1-2ubuntu0.24.04.3).
umoci is already the newest version (0.4.7+ds-4ubuntu0.24.04.3).
0 upgraded, 0 newly installed, 0 to remove and 14 not upgraded.
Building static runtime and guest binaries with Rust 1.96.1
info: profile set to 'minimal'
info: default host triple is x86_64-unknown-linux-gnu
info: syncing channel updates for '1.96.1-x86_64-unknown-linux-gnu'
info: latest update on 2026-06-30, rust version 1.96.1 (31fca3adb 2026-06-26)
info: downloading component 'cargo'
info: downloading component 'rust-std'
info: downloading component 'rust-std' for 'x86_64-unknown-linux-musl'
info: downloading component 'rustc'
info: installing component 'cargo'
info: installing component 'rust-std'
info: installing component 'rust-std' for 'x86_64-unknown-linux-musl'
info: installing component 'rustc'
info: default toolchain set to '1.96.1-x86_64-unknown-linux-gnu'

  1.96.1-x86_64-unknown-linux-gnu installed - rustc 1.96.1 (31fca3adb 2026-06-26)


Rust is installed now. Great!

To get started you need Cargo's bin directory (/tmp/tmp.C5ufD71NgA/cargo/bin)
in your PATH
environment variable. This has not been done automatically.

To configure your current shell, you need to source
the corresponding env file under /tmp/tmp.C5ufD71NgA/cargo.

This is usually done by running one of the following (note the leading DOT):
. "/tmp/tmp.C5ufD71NgA/cargo/env"            # For sh/bash/zsh/ash/dash/pdksh
source "/tmp/tmp.C5ufD71NgA/cargo/env.fish"  # For fish
source $"/tmp/tmp.C5ufD71NgA/cargo/env.nu"  # For nushell
    Updating crates.io index
 Downloading crates ...
  Downloaded anstyle-parse v1.0.0
  Downloaded anstyle-query v1.1.5
  Downloaded anstream v1.0.0
  Downloaded atomic-waker v1.1.2
  Downloaded dyn-clone v1.0.20
  Downloaded cpufeatures v0.2.17
  Downloaded equivalent v1.0.3
  Downloaded errno v0.3.15
  Downloaded anstyle v1.0.14
  Downloaded document-features v0.2.12
  Downloaded serde_urlencoded v0.7.1
  Downloaded percent-encoding v2.3.2
  Downloaded fallible-streaming-iterator v0.1.9
  Downloaded num-conv v0.2.2
  Downloaded http-body v1.1.0
  Downloaded socket2 v0.6.5
  Downloaded fallible-iterator v0.3.0
  Downloaded displaydoc v0.2.7
  Downloaded strsim v0.11.1
  Downloaded digest v0.10.7
  Downloaded shlex v2.0.1
  Downloaded mime v0.3.18
  Downloaded deranged v0.5.9
  Downloaded stable_deref_trait v1.2.1
  Downloaded smallvec v1.16.6
  Downloaded signal-hook-registry v1.4.8
  Downloaded proc-macro2 v1.0.107
  Downloaded serde_derive v1.0.229
  Downloaded generic-array v0.14.7
  Downloaded futures-task v0.3.34
  Downloaded cfg-if v1.0.5
  Downloaded httpdate v1.0.3
  Downloaded slab v0.4.12
  Downloaded tokio-macros v2.7.2
  Downloaded powerfmt v0.2.1
  Downloaded lazy_static v1.5.1
  Downloaded serde_path_to_error v0.1.20
  Downloaded nu-ansi-term v0.50.3
  Downloaded itoa v1.0.19
  Downloaded time-macros v0.2.32
  Downloaded serde_norway v0.9.42
  Downloaded tower-service v0.3.3
  Downloaded sync_wrapper v1.0.2
  Downloaded icu_locale_core v2.4.0
  Downloaded thiserror v2.0.21
  Downloaded zerofrom-derive v0.1.8
  Downloaded zmij v1.0.23
  Downloaded mio v1.2.5
  Downloaded zerofrom v0.1.8
  Downloaded tracing-log v0.2.0
  Downloaded writeable v0.6.4
  Downloaded zerovec-derive v0.11.7
  Downloaded tracing-attributes v0.1.31
  Downloaded tracing-core v0.1.36
  Downloaded thiserror-impl v2.0.21
  Downloaded yoke v0.8.4
  Downloaded uuid v1.29.3
  Downloaded zerotrie v0.2.5
  Downloaded url v2.5.9
  Downloaded zerovec v0.11.9
  Downloaded typenum v1.20.1
  Downloaded tower v0.5.3
  Downloaded utoipa-gen v5.5.0
  Downloaded ureq v3.5.2
  Downloaded syn v2.0.119
  Downloaded vcpkg v0.2.15
  Downloaded tracing-subscriber v0.3.23
  Downloaded time v0.3.55
  Downloaded syn v3.0.10
  Downloaded ureq-proto v0.7.1
  Downloaded icu_normalizer v2.4.0
  Downloaded utoipa v5.5.0
  Downloaded unsafe-libyaml-norway v0.2.15
  Downloaded utf_types v1.0.0
  Downloaded unicode-ident v1.0.27
  Downloaded tinystr v0.8.5
  Downloaded clap_builder v4.6.10
  Downloaded axum v0.8.9
  Downloaded tracing v0.1.44
  Downloaded serde_json v1.0.154
  Downloaded icu_properties_data v2.4.0
  Downloaded futures-util v0.3.34
  Downloaded cc v1.12.0
  Downloaded synstructure v0.14.0
  Downloaded rusqlite v0.38.0
  Downloaded hyper-util v0.1.21
  Downloaded hashbrown v0.17.2
  Downloaded hashbrown v0.16.1
  Downloaded version_check v0.9.5
  Downloaded idna v1.1.0
  Downloaded libc v0.2.191
  Downloaded hyper v1.13.0
  Downloaded http v1.6.0
  Downloaded base64 v0.23.1
  Downloaded utf8parse v0.2.2
  Downloaded utf8_iter v1.1.0
  Downloaded subtle v2.6.1
  Downloaded memchr v2.8.3
  Downloaded indexmap v2.14.2
  Downloaded icu_properties v2.4.0
  Downloaded icu_collections v2.4.0
  Downloaded yoke-derive v0.8.4
  Downloaded utf8-zero v0.8.1
  Downloaded tower-layer v0.3.3
  Downloaded time-core v0.1.9
  Downloaded thread_local v1.1.10
  Downloaded serde v1.0.229
  Downloaded tokio v1.54.1
  Downloaded bitflags v2.13.2
  Downloaded base64 v0.22.1
  Downloaded getrandom v0.4.3
  Downloaded cookie v0.18.3
  Downloaded clap_derive v4.6.9
  Downloaded clap v4.6.10
  Downloaded bytes v1.12.2
  Downloaded axum-core v0.5.6
  Downloaded sharded-slab v0.1.7
  Downloaded serde_core v1.0.229
  Downloaded ryu v1.0.23
  Downloaded log v0.4.35
  Downloaded litrs v1.1.0
  Downloaded icu_provider v2.4.0
  Downloaded find-msvc-tools v0.1.16
  Downloaded cookie_store v0.22.1
  Downloaded sha2 v0.10.9
  Downloaded serde_derive_internals v0.30.0
  Downloaded schemars v1.2.3
  Downloaded quote v1.0.47
  Downloaded pkg-config v0.3.34
  Downloaded pin-project-lite v0.2.18
  Downloaded once_cell v1.21.4
  Downloaded matchit v0.8.4
  Downloaded litemap v0.8.3
  Downloaded hashlink v0.11.1
  Downloaded foldhash v0.2.0
  Downloaded schemars_derive v1.2.3
  Downloaded http-body-util v0.1.5
  Downloaded form_urlencoded v1.2.3
  Downloaded is_terminal_polyfill v1.70.2
  Downloaded idna_adapter v1.2.2
  Downloaded futures-core v0.3.34
  Downloaded clap_lex v1.1.2
  Downloaded heck v0.5.0
  Downloaded crypto-common v0.1.7
  Downloaded ref-cast-impl v1.0.27
  Downloaded ref-cast v1.0.27
  Downloaded icu_normalizer_data v2.4.0
  Downloaded colorchoice v1.0.5
  Downloaded potential_utf v0.1.6
  Downloaded block-buffer v0.10.4
  Downloaded httparse v1.10.1
  Downloaded libsqlite3-sys v0.36.0
   Compiling proc-macro2 v1.0.107
   Compiling quote v1.0.47
   Compiling unicode-ident v1.0.27
   Compiling itoa v1.0.19
   Compiling serde_core v1.0.229
   Compiling libc v0.2.191
   Compiling serde v1.0.229
   Compiling zmij v1.0.23
   Compiling serde_json v1.0.154
   Compiling cfg-if v1.0.5
   Compiling memchr v2.8.3
   Compiling getrandom v0.4.3
   Compiling ryu v1.0.23
   Compiling pin-project-lite v0.2.18
   Compiling bytes v1.12.2
   Compiling hashbrown v0.17.2
   Compiling log v0.4.35
   Compiling equivalent v1.0.3
   Compiling httparse v1.10.1
   Compiling once_cell v1.21.4
   Compiling version_check v0.9.5
   Compiling unsafe-libyaml-norway v0.2.15
   Compiling futures-core v0.3.34
   Compiling shlex v2.0.1
   Compiling ref-cast v1.0.27
   Compiling find-msvc-tools v0.1.16
   Compiling smallvec v1.16.6
   Compiling pkg-config v0.3.34
   Compiling vcpkg v0.2.15
   Compiling thiserror v2.0.21
   Compiling typenum v1.20.1
   Compiling tower-service v0.3.3
   Compiling dyn-clone v1.0.20
   Compiling foldhash v0.2.0
   Compiling percent-encoding v2.3.2
   Compiling slab v0.4.12
   Compiling futures-task v0.3.34
   Compiling sync_wrapper v1.0.2
   Compiling base64 v0.22.1
   Compiling atomic-waker v1.1.2
   Compiling utf8parse v0.2.2
   Compiling httpdate v1.0.3
   Compiling tower-layer v0.3.3
   Compiling bitflags v2.13.2
   Compiling colorchoice v1.0.5
   Compiling base64 v0.23.1
   Compiling fallible-streaming-iterator v0.1.9
   Compiling anstyle-query v1.1.5
   Compiling fallible-iterator v0.3.0
   Compiling mime v0.3.18
   Compiling anstyle v1.0.14
   Compiling is_terminal_polyfill v1.70.2
   Compiling clap_lex v1.1.2
   Compiling lazy_static v1.5.1
   Compiling matchit v0.8.4
   Compiling strsim v0.11.1
   Compiling cpufeatures v0.2.17
   Compiling heck v0.5.0
   Compiling utf8-zero v0.8.1
   Compiling nu-ansi-term v0.50.3
   Compiling subtle v2.6.1
   Compiling cc v1.12.0
   Compiling hashbrown v0.16.1
   Compiling anstyle-parse v1.0.0
   Compiling thread_local v1.1.10
   Compiling tracing-core v0.1.36
   Compiling futures-util v0.3.34
   Compiling form_urlencoded v1.2.3
   Compiling sharded-slab v0.1.7
   Compiling generic-array v0.14.7
   Compiling anstream v1.0.0
   Compiling clap_builder v4.6.10
   Compiling tracing-log v0.2.0
   Compiling http v1.6.0
   Compiling syn v3.0.10
   Compiling syn v2.0.119
   Compiling tracing-subscriber v0.3.23
   Compiling hashlink v0.11.1
   Compiling errno v0.3.15
   Compiling mio v1.2.5
   Compiling socket2 v0.6.5
   Compiling signal-hook-registry v1.4.8
   Compiling crypto-common v0.1.7
   Compiling block-buffer v0.10.4
   Compiling digest v0.10.7
   Compiling libsqlite3-sys v0.36.0
   Compiling http-body v1.1.0
   Compiling ureq-proto v0.7.1
   Compiling sha2 v0.10.9
   Compiling http-body-util v0.1.5
   Compiling uuid v1.29.3
   Compiling indexmap v2.14.2
   Compiling serde_path_to_error v0.1.20
   Compiling serde_derive_internals v0.30.0
   Compiling serde_derive v1.0.229
   Compiling tokio-macros v2.7.2
   Compiling ref-cast-impl v1.0.27
   Compiling thiserror-impl v2.0.21
   Compiling clap_derive v4.6.9
   Compiling schemars_derive v1.2.3
   Compiling tokio v1.54.1
   Compiling utoipa-gen v5.5.0
   Compiling tracing-attributes v0.1.31
   Compiling clap v4.6.10
   Compiling tracing v0.1.44
   Compiling axum-core v0.5.6
   Compiling serde_norway v0.9.42
   Compiling schemars v1.2.3
   Compiling serde_urlencoded v0.7.1
   Compiling ureq v3.5.2
   Compiling pp-profile v0.0.0 (/tmp/tmp.pgA35LAG49/crates/pp-profile)
   Compiling hyper v1.13.0
   Compiling tower v0.5.3
   Compiling utoipa v5.5.0
   Compiling hyper-util v0.1.21
   Compiling axum v0.8.9
   Compiling pp-api v0.0.0 (/tmp/tmp.pgA35LAG49/crates/pp-api)
   Compiling pp-guest v0.0.0 (/tmp/tmp.pgA35LAG49/crates/pp-guest)
   Compiling pp-vmm v0.0.0 (/tmp/tmp.pgA35LAG49/crates/pp-vmm)
   Compiling rusqlite v0.38.0
   Compiling pp-store v0.0.0 (/tmp/tmp.pgA35LAG49/crates/pp-store)
   Compiling pp-server v0.0.0 (/tmp/tmp.pgA35LAG49/crates/pp-server)
   Compiling paperplanes v0.0.0 (/tmp/tmp.pgA35LAG49/crates/paperplanes)
    Finished `release` profile [optimized] target(s) in 40.00s
Getting image source signatures
Copying blob sha256:b1dd3d113aab1041fd80cc61d9db7ffbc058f756bf46fc149a0d9aa8b85935f4
Copying config sha256:b1cc73e64d14d8ef890b767427fe0cc67eb4b78ee513cc7166e739f25e2de095
Writing manifest to image destination
e2fsck 1.47.0 (5-Feb-2023)
Pass 1: Checking inodes, blocks, and sizes
Pass 2: Checking directory structure
Pass 3: Checking directory connectivity
Pass 4: Checking reference counts
Pass 5: Checking group summary information
paperplanes: 4235/262144 files (0.1% non-contiguous), 57950/1048576 blocks
Created symlink /etc/systemd/system/multi-user.target.wants/paperplanes-node.service → /etc/systemd/system/paperplanes-node.service.
Created symlink /etc/systemd/system/multi-user.target.wants/paperplanes-server.service → /etc/systemd/system/paperplanes-server.service.
Node protocol v0, Firecracker v1.14.1, CPU Intel(R) Xeon(R) Platinum 8488C
Concurrent create returned ten HTTP 201 and one HTTP 409 capacity_exceeded.
Create p50=4975.70 ms p95=9017.73 ms n=10
Sandbox 01 uname -a and binary file round trip passed (6.16 ms exec).
Sandbox 02 uname -a and binary file round trip passed (6.01 ms exec).
Sandbox 03 uname -a and binary file round trip passed (6.01 ms exec).
Sandbox 04 uname -a and binary file round trip passed (6.05 ms exec).
Sandbox 05 uname -a and binary file round trip passed (6.28 ms exec).
Sandbox 06 uname -a and binary file round trip passed (6.09 ms exec).
Sandbox 07 uname -a and binary file round trip passed (5.73 ms exec).
Sandbox 08 uname -a and binary file round trip passed (6.15 ms exec).
Sandbox 09 uname -a and binary file round trip passed (5.95 ms exec).
Sandbox 10 uname -a and binary file round trip passed (5.81 ms exec).
Exec p50=6.03 ms p95=6.28 ms n=10
Read token inventory allowed, read token guest access denied, operate token delete denied.
TCP egress denied in 3003.17 ms
Pause=4.63 ms resume=6.65 ms guest clock skew=0.000284 s.
Full snapshot restored with its private disk and guest clock skew=0.000667 s. CPU mismatch rejected.
Admin deleted all ten sandboxes and the original idempotency response replayed after deletion.
TCP egress allowed in 10.03 ms
Cleanup verified: zero Firecracker processes, jails, snapshots, namespaces, TAP/veth pairs or nftables tables.
Same-host repair and validation passed.
Explicit instance termination confirmed (state terminated).
describe-instances returned 0 active tagged resources.
describe-volumes returned 0 active tagged resources.
describe-network-interfaces returned 0 active tagged resources.
describe-key-pairs returned 0 active tagged resources.
describe-security-groups returned 0 active tagged resources.
describe-subnets returned 0 active tagged resources.
describe-internet-gateways returned 0 active tagged resources.
describe-route-tables returned 0 active tagged resources.
describe-network-acls returned 0 active tagged resources.
describe-vpcs returned 0 active tagged resources.
describe-spot-instance-requests returned 1 active tagged resources.
Cleanup describe-spot-instance-requests failed. Tagged resources remain.
Removed validation tags from a retained terminated EC2 history record.
Removed validation tags from a retained terminated EC2 history record.
Final AWS verification instances = 0
Final AWS verification volumes = 0
Final AWS verification key pairs = 0
Final AWS verification security groups = 0
Final AWS verification network interfaces = 0
Final AWS verification subnets = 0
Final AWS verification internet gateways = 0
Final AWS verification route tables = 0
Final AWS verification network ACLs = 0
Final AWS verification VPCs = 0
Final AWS verification Spot requests = 0
Final AWS verification owned snapshots = 0
Final AWS verification owned AMIs = 0
Final AWS verification EC2 project tag records = 2
Final AWS verification EC2 owner tag records = 2
Final AWS verification instances = 0
Final AWS verification volumes = 0
Final AWS verification key pairs = 0
Final AWS verification security groups = 0
Final AWS verification network interfaces = 0
Final AWS verification subnets = 0
Final AWS verification internet gateways = 0
Final AWS verification route tables = 0
Final AWS verification network ACLs = 0
Final AWS verification VPCs = 0
Final AWS verification Spot requests = 0
Final AWS verification owned snapshots = 0
Final AWS verification owned AMIs = 0
Final AWS verification EC2 project tag records = 2
Final AWS verification EC2 owner tag records = 2
Final AWS verification regional tag inventory matches = 3
Direct describe of tagged network-interface returned NotFound. Its tag-index record outlived the resource.
Requested removal of retained network-interface tag-index entries.
Direct describe of tagged volume returned NotFound. Its tag-index record outlived the resource.
Requested removal of retained volume tag-index entries.
Direct describe of tagged security-group returned NotFound. Its tag-index record outlived the resource.
Requested removal of retained security-group tag-index entries.
Final AWS verification EC2 project tag records = 0
Final AWS verification EC2 owner tag records = 0
Final AWS verification regional tag inventory matches = 0
AWS verification passed for both tags, including snapshots, AMIs and regional tag inventory.

EC2 console timing evidence
[   14.397573] cloud-init[2098]: Shutdown scheduled for Wed 2026-12-02 09:38:25 UTC, use 'shutdown -c' to cancel.
[   14.456600] cloud-init[2098]: Cloud-init v. 26.2-0ubuntu1~24.04.2 finished at Wed, 02 Dec 2026 05:38:25 +0000. Datasource DataSourceEc2Local.  Up 14.45 seconds
[  OK  ] Reached target cloud-init.target - Cloud-init target.

EC2 describe-instances report
LaunchTime: 2026-12-02 05:37:54 UTC
StateTransitionReason: User initiated (2026-12-02 05:50:33 UTC)
Final AWS tag verification: 2026-12-02 06:04:53 UTC
~~~
