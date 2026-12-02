# Self-hosting metrics

The benchmark began from an empty tagged inventory in `us-east-2`. It
used two fresh Ubuntu 24.04 instances and a new XFS sandbox volume. EC2
Fleet returned one Spot host using capacity-optimized placement across
eight eligible x86 metal types and three availability zones. The
separate on-demand runner used the same zone and VPC. Instance-initiated
shutdown terminates both instances and cloud-init scheduled shutdown
after four hours. SSH ingress was restricted to the workstation and
HTTPS ingress was scoped to the benchmark security group.

## Setup time

| Milestone | Elapsed | Boundary |
| --- | ---: | --- |
| AWS provisioning | 28.9 s | Begin temporary AWS resource creation through both instances reaching running |
| Runtime host preparation | 24 s | Remote bootstrap start through packages, XFS mount, profile and token preparation |
| Released install | 18 s | Documented `install.sh --release v0.1.0-alpha.2` invocation |
| Private TLS | 1 s | Release install completion through proxy configuration and reload |
| First successful exec | 362.2 s | EC2 metal launch timestamp through first successful `node -v` in Burst TTI |
| Pilot install and enrollment | Outside the direct SDK benchmark | API calls went over private HTTPS |

The first-exec interval includes gaps between provisioning, bootstrap and
starting the benchmark, plus runner setup and upstream dependency builds.
The bootstrap scripts ran in parallel. The smaller setup intervals
describe their respective commands and overlap the end-to-end interval.
The harness's fastest interactive attempt completed 2.058 s after the
first request.

## Operator steps and prerequisites

The workstation invoked one provisioning script, one parallel bootstrap
script and separate commands for Burst TTI, Harbor and DAX. The scripts
handled the shell commands on both hosts. There were zero interactive
shell entries and zero console interactions. Host preparation required
the XFS entry in `/etc/fstab`, a hashed-token file, a new profile JSON
and a private TLS proxy configuration. The runner received three
artifacts over SSH, consisting of the certificate and two scoped token
files. A runner hosts-file entry bound the private DNS name for TLS.

Prerequisites were an AWS account authorized to provision the temporary
network and EC2 resources, a 96-vCPU metal Spot quota, an on-demand
runner slot, a public workstation IP for SSH, outbound internet for
Ubuntu and release assets, and an x86-64 host with KVM and an XFS volume.
Harbor also needed Docker for task image builds and a Linux client with
Python 3.12 or later. It used oracle mode without model credentials.

## Gaps and retries

- The installer verified the release and both services started on the
  first host install. The documented API binds to loopback. The private
  TLS proxy and trust distribution were additional customer setup.
- Fleet and profile limits were both 100. The host admitted 67 guests
  before rejecting further creates. The host resource reservation must
  be sized independently from both slot limits.
- The local dependency install filled the workstation's available disk
  space. Removing the two disposable build directories restored room.
  Upstream ComputeSDK dependencies installed successfully on EC2.
- The Harbor runner install required the `git+https` package URL form.
  Terminal-Bench preparation also needed image conversion and static
  IPv4 entries for verifier package sources.
- Early Harbor trials exposed missing log directories, a UV download
  redirect and Docker device aliases needed by the reference scripts.
  The trial evidence records each retry.
- DAX needed public GitHub and pre-release npm package endpoints in
  addition to Debian and npm mirrors. The runtime only accepts TCP IPv4
  egress entries, so each update registered a new profile instead of
  changing a registered one.

## Teardown

The runtime API returned an empty sandbox inventory before EC2 cleanup.
The runner terminated first. The metal host stayed in `shutting-down`
through the initial termination wait. AWS accepted force termination,
and a later retry also requested bypassing OS shutdown. Once both
instances were terminated, the remaining VPC resources were removed.
EC2 retained historical tags on terminated instances, the Instant Fleet,
the cancelled Spot request, deleted volumes and deleted interfaces.
The cleanup removed those tags after verifying the live inventory.
[AWS termination methods](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/instance-terminate-methods.html)

Teardown took **19m 05.7s** from the first inventory check through both
tag indexes reporting zero. The Resource Groups Tagging API returned
zero records before provisioning, 21 before teardown and zero afterward.
Final EC2 describe calls also returned zero active instances or other
benchmark resources, and zero matching EC2 tag records.
[Sanitized inventories](raw/inventory.json)
