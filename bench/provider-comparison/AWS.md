# Phase 2 AWS runbook

Wait for the owner's go and Ohio onboarding clearance before any AWS
API call. Use Ohio (`us-east-2`), one isolated VPC, one AZ and one
non-burstable client. Launch each runtime through the public Terraform
module as a one-time capped Spot instance. Terminate and verify each
runtime before starting the next. All results carry the label
**public Terraform module, not guided setup**.

Use runtime `v0.1.0-alpha.27` at
`7eafa71e286301052a61428aa84fc208cb606dfb`. Use the published Agent
root filesystem and kernel, the Pilot bootstrap artifact selected by
the release manifest, and the [capacity catalog](../../deploy/terraform/aws/guided-capacity-v1.json)
disk and slot settings. Verify release artifact digests before launch.
Pilot remains unenrolled. Use the loopback standalone runtime behind the
test host's private TLS endpoint.

## Budget and expiry

| Runtime row | Explicit Spot maximum per hour | Catalog slots | gp3 data GiB / IOPS / MiB/s |
| --- | ---: | ---: | --- |
| c8i.2xlarge | $0.30 | 7 | 89 / 3000 / 125 |
| c8i.8xlarge | $0.90 | 32 | 289 / 3200 / 267 |
| c7i.metal-24xl | $1.60 | 96 | 801 / 9600 / 800 |

Derive the runtime windows from the dry timeline before approval. It
scales the measured serial, burst, wake and density work to the paid
schedule, then budgets setup and teardown. It requires real 4 GiB warm
attribution and either demonstrated automatic sleep or a verified
abort-budget refusal on a fresh node. The guard accepts at
most two hours per runtime and seven hours for the shared schedule.
If the dry matrix does not fit, obtain approval for a smaller matrix
and repeat the estimate with the exact counts.

The budget prices those same runtime and client windows. It includes
the Spot ceilings, client, gp3 volumes and performance, ephemeral IPv4
addresses, estimated external data, requests and logs. The layout
has no manager, NAT gateway, hosted DNS zone, or allocated Elastic IP. The guard holds
back $3 of the **$15** cap for cleanup and billing variance, subtracts
prior spend, and drops metal before permitting the first plan that
would exceed the cap. It rejects uncapped Spot, On-Demand runtime
plans and any second instance of the same planned type. Keep AWS cost
receipts and produce actual Spot and counterfactual On-Demand cost
views using the same windows. A price spike can interrupt Spot. Carry
forward interrupted cells and their spend. [EC2 Spot behavior](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/how-spot-instances-work.html).

The cost bound verifies that six extra minutes across the scheduled
resources fit inside the $3 reserve. This includes a five-minute expiry
poll plus one minute for execution. Keep the actual cleanup and billing
receipts.

The outer [CloudFormation stack](network.yml) creates only the dedicated
network, the client Session Manager profile and a watchdog **before**
runtime provisioning. The VPC has a direct Internet Gateway. An
ephemeral public IPv4 address permits SSM and artifact downloads.
Security groups expose no public ingress. The client uses the
runtime's **private** address and TLS origin in all measurements.
The watchdog terminates run-tagged instances, cancels run-tagged Spot
requests, removes run-tagged unattached volumes at each deadline, and
deletes the run's three exact Spot log groups at shared expiry. It
can disable itself once the remaining volumes are deleting or attached
with delete-on-termination to a terminating instance. Detached or
ambiguous volumes still keep the watchdog active. Encrypted gp3 volumes
also have delete-on-termination. Cloud-init arms a local shutdown using
the quoted limit.

After a crash the operator still removes the network stack and the
runtime Terraform resources, including the VPC, IGW, subnet, route
table, security groups, launch templates, IAM resources, key pairs,
disabled rule, watchdog, and CloudFormation metadata. Their idle
allocation cost in this layout is $0 per day. The active costs are in
the quote for compute, disks, IPv4, traffic, logs and invocations.
[VPC pricing](https://aws.amazon.com/vpc/pricing/),
[CloudFormation pricing](https://aws.amazon.com/cloudformation/pricing/),
[EventBridge pricing](https://aws.amazon.com/eventbridge/pricing/).

## Workstation preflight and network

Choose a unique run ID of `ppbench-` plus eight or nine lowercase
letters or digits. Create a private directory with that exact name.
Supply the
expected account via `BENCH_AWS_ACCOUNT` from the private worklist.
Set `BENCH_ZONE` to an available benchmark AZ. Set `BENCH_PRIOR_SPEND` to
any already incurred benchmark spend outside those windows. Set
`BENCH_DEADLINE_EPOCH` to the fixed UTC Unix expiration using the
approved client minutes in the receipt. Keep those values, logs and receipts
private. The wrapper serializes approved requests under the workstation
lock and uses the designated AWS profile. All operations begin by
verifying the account.

```sh
# Build box only. Each subdirectory holds the matching private raw.jsonl and summary.json.
python3 bench/provider-comparison/timeline.py "$PRIVATE_OUTPUT/rehearsal-timeline.json" --capture "$REHEARSAL_CELLS"
```

Name the input subdirectories `small-cold`, `small-warm`,
`standard-cold`, `standard-warm`, `density-off`, `density-on`, and
`density-on-125`. Preserve the summary file modification times when
grouping the fixtures. Copy the timeline into the private run
directory, approve its SHA-256 and set `BENCH_APPROVED_TIMELINE_SHA`
to that lowercase digest. The guard checks it before the first AWS
call and persists the approved digest and windows in `receipt.json`.
Omit cells in its `unsupportedCells` field and publish them as
“not supported yet on this size,” together with the observed refusal.
Keep the timeline and receipt out of public artifacts.
For the private Linux runner, transfer only the `hostMinutes` and
`unsupportedCells` fields from that receipt into a file with a private
path and export it as `BENCH_RECEIPT`. The density runner consults that
file before opening a runtime connection.

```powershell
$guard = 'bench/provider-comparison/aws-guard.py'
$env:BENCH_AWS_GO = '1'           # Only after explicit go
$env:BENCH_ONBOARDING_CLEAR = '1'  # Only after Ohio clearance
$types = 'c8i.2xlarge', 'c8i.8xlarge', 'c7i.metal-24xl', 'c7i.large'
python $guard -- ec2 describe-instance-type-offerings --location-type availability-zone --filters "Name=location,Values=$env:BENCH_ZONE" "Name=instance-type,Values=$($types -join ',')"
python $guard -- service-quotas get-service-quota --service-code ec2 --quota-code L-1216C47A
python $guard -- service-quotas get-service-quota --service-code ec2 --quota-code L-34B43A08
python $guard -- service-quotas get-service-quota --service-code vpc --quota-code L-F678F1CE
python $guard -- ec2 describe-spot-instance-requests --filters 'Name=state,Values=open,active'
$from = [DateTimeOffset]::UtcNow.AddHours(-6).ToString('yyyy-MM-ddTHH:mm:ssZ')
python $guard -- ec2 describe-spot-price-history --instance-types c8i.2xlarge c8i.8xlarge c7i.metal-24xl --availability-zone $env:BENCH_ZONE --product-descriptions 'Linux/UNIX' --start-time $from
$receipt = Join-Path $env:BENCH_PRIVATE_DIR 'receipt.json'
$clientMinutes = (Get-Content $receipt -Raw | ConvertFrom-Json).clientMinutes
$env:BENCH_DEADLINE_EPOCH = [string]([DateTimeOffset]::UtcNow.AddMinutes($clientMinutes).ToUnixTimeSeconds())
python $guard --network create
# Confirm CREATE_COMPLETE, with at least 30 seconds between polls.
python $guard --network discover
python $guard --client
```

Compute remaining Spot headroom using active allocations and the pending
request sizes. The metal candidate needs 96 free Standard Spot vCPUs
and an AZ with capacity inside its price ceiling. If either is missing,
publish the skip reason. Count VPCs before creating the isolated stack.
The stack's outputs, resource IDs, watchdog and client instance are
recorded in `receipt.json`. The guard resolves the actual VPC and
AZ of its subnet and security group before creating the client.
Use `python $guard --session INSTANCE_ID` for a short Session Manager
session on an exact recorded instance. The client SSM profile is in the
network stack. The runtime SSM role is in the public module.
[EC2 quotas](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/ec2-resource-limits.html).

## One runtime at a time

Copy `deploy/terraform/aws` to a new directory under the receipt directory
per host. Keep each Terraform state local in that private directory.
In the scratch `root/main.tf` switch the `backend "s3"` declaration
to an empty `backend "local" {}`. Start from
[`deployment-v1.example.json`](../../deploy/terraform/aws/deployment-v1.example.json).
Omit `contract_version`, `state`, `profile_revision`, `build_digest` and any
sample IAM boundary from that hosted contract example. Keep the local
state and let the module create the disposable runtime role.
Set the manifest name to RUN-small, RUN-large or RUN-metal, set
`owner` to RUN, and use `existing_network.vpc_id` and
`existing_network.host_subnet_id` from the actual network receipt.
Use a unique .internal test hostname and map it to the private IP in the client hosts file from the verified receipt. Keep
`guest_egress = "runtime-profile"`, `purchase = "spot"` and
`pin_agent_capacity = true`. Set `virtualization` to `nested` for
the C8i types and `metal` for C7i. Pin the correct Amazon Ubuntu
24.04 AMI and verified runtime and Pilot artifacts as documented in the
[public deployment guide](../../docs/aws-hosted.md). Use a disposable
operator SSH public key generated on the private client in the manifest. Set `test_expires_at` in UTC
within the reviewed host window and the shared deadline.

```powershell
# Supply these per row from the private manifest and receipt.
$root = Join-Path $env:BENCH_MANUAL_MODULE 'root'
$deployment = Join-Path $env:BENCH_MANUAL_MODULE 'deployment.tfvars.json'
$plan = Join-Path $env:BENCH_MANUAL_MODULE 'create.tfplan'
$planJson = Join-Path $env:BENCH_MANUAL_MODULE 'create.plan.json'
$cap = 'bench/provider-comparison/spot-cap.py'
$receipt = Get-Content (Join-Path $env:BENCH_PRIVATE_DIR 'receipt.json') -Raw | ConvertFrom-Json -AsHashtable
$benchNetwork = $receipt.network
$hostMinutes = $receipt.hostMinutes[$env:BENCH_HOST_TYPE]
python $cap stage $env:BENCH_HOST_TYPE $env:BENCH_SPOT_CEILING (Join-Path $env:BENCH_MANUAL_MODULE 'compute.tf') --client-group $benchNetwork.BenchmarkClientGroup --minutes $hostMinutes
python $guard --terraform -- "-chdir=$root" init -input=false
python $guard --terraform -- "-chdir=$root" plan -input=false "-var-file=$deployment" "-out=$plan"
terraform "-chdir=$root" show -json $plan | Set-Content -Encoding utf8NoBOM $planJson
python $cap verify $env:BENCH_HOST_TYPE $env:BENCH_SPOT_CEILING $planJson --minutes $hostMinutes
Get-FileHash -Algorithm SHA256 $plan
# Set BENCH_APPROVED_PLAN_SHA to the lowercase SHA-256 of the reviewed plan.
python $guard --terraform -- "-chdir=$root" apply $plan
```

The scratch override adds only the explicit price cap, ephemeral IPv4
for control-plane traffic, the run ownership tag and the fixed local
shutdown. It omits the private hosted zone and uses the same private VPC path with a host-file entry. It allows evidence SSH only from the benchmark client security group. The guard inspects the exact saved plan for its cap, expiry,
subnet, encrypted delete-on-termination gp3 layout, cost and allowed
resources, then records the intent and exact IDs. It refuses a second
create after an ambiguous apply. Recover partial applies by reading the
recorded state and comparing run-tagged EC2 inventory before cleanup.

## Private runtime API

Use the scoped SSM sessions to set up the host and transfer approved
inputs. The client needs Node 24.23.0 and the checked-out harness.
Confirm `/dev/kvm`, release and image checksums, and the verified SSM
connection. Stage six unique profile IDs with the released image as
described in [the harness instructions](README.md). Configure the
benchmark-only systemd drop-in with the actual planned volume limits.
Keep the public
runtime API behind TLS and private VPC ingress. The Terraform bootstrap's
temporary local scoped tokens are available only on the test host.

```sh
# In the disposable runtime host session, using the run's private DNS name.
case "$PRIVATE_DNS" in (*[!a-z0-9.-]*|'') exit 2;; esac
sudo install -d -m 0700 /etc/nginx/ppbench-tls
sudo openssl req -new -x509 -newkey rsa:3072 -nodes -days 1 \
  -subj "/CN=$PRIVATE_DNS" -addext "subjectAltName=DNS:$PRIVATE_DNS" \
  -keyout /etc/nginx/ppbench-tls/key.pem -out /etc/nginx/ppbench-tls/fullchain.pem
sudo chmod 0600 /etc/nginx/ppbench-tls/key.pem
sudo install -m 0644 bench/provider-comparison/nginx-runtime.conf /etc/nginx/conf.d/ppbench-runtime.conf
sudo nginx -t
sudo systemctl enable --now nginx
sudo systemctl reload nginx
```

Transfer the public certificate and the two test tokens to the private
client through verified SSM sessions without printing the token values.
Use Node's `NODE_EXTRA_CA_CERTS` and the two token environment variables
listed in the harness. Keep the files in a private temporary client
directory. In the initial host SSM session get the SSH host key fingerprint
and pin the runtime host key on the client. Set `BENCH_CREATE_LOG`
to a client executable like the snippet below. `PPBENCH_RUNTIME_SSH`
selects the private host and its dedicated client SSH identity.
That management path is used outside the workload timer.

```sh
#!/bin/sh
exec ssh -o BatchMode=yes -o StrictHostKeyChecking=yes "$PPBENCH_RUNTIME_SSH" \
  sudo -n journalctl --unit=paperplanes-node --since="$1" --output=cat --no-pager
```

Before the first measured row, run this command on the client with
`"$BENCH_CREATE_LOG" '1 hour ago' >"$PRIVATE_EVIDENCE/startup-journal.preflight"`
and check the private file is nonempty.
If it fails or is empty, immediately destroy that runtime using the
receipt steps below. Both live harness entry points also check the
journal before measuring. Preserve only sanitized per-attempt startup
attribution in the report.

## Released storage limits

Alpha.27 refuses an automatic sleep plan when its predicted request
abort time exceeds 20 seconds. For full capture it computes
`ceil((guest MiB + 16) / effective write MiB/s) + 4 seconds`.
The minimum effective rates are 65, 129 and 257 MiB/s for 1, 2 and
4 GiB respectively. The 125 MiB/s row can refuse a 2 GiB full
capture even at one guest. At sustained 267 MiB/s the 4 GiB full plan
meets the 20-second limit exactly. At 800 MiB/s the full plans fit.
Those are storage-ceiling calculations. The release starts at a
125 MiB/s estimate, uses slower recent saves when applicable, and
can estimate fewer pages for a sparse capture. Report the refusal
counters and actual power state from each density cohort. Fresh nodes
rehearsed with both 125 and 800 MiB/s settings refused automatic
capture of the 2 GiB density guest before a first successful save.
[Alpha.27's estimated save-rate implementation](https://github.com/Lasdw6/Paperplanes/blob/v0.1.0-alpha.27/crates/pp-vmm/src/firecracker/sleep.rs).

Warm template preparation gives the guest up to five seconds to
prepare for cloning and gives the Firecracker snapshot API up to 30
seconds. The full 4 GiB memory write alone needs about 137 MiB/s to
fit 30 seconds. The 125 MiB/s row cannot promise that case. The 267
and 800 MiB/s rows leave storage headroom at their configured ceilings.
The 4 GiB rehearsal attributed all successful starts to the warm
template on the 800 MiB/s fixture. The 125 MiB/s rehearsal hit the
fixture disk quota during preparation. Other snapshot work and
concurrent I/O can still affect the outcome. Keep the 125 MiB/s cell
as **warm-configured** and report the observed startup per attempt.
Use only observed warm starts in warm percentiles.
[Alpha.27 warm template capture code](https://github.com/Lasdw6/Paperplanes/blob/v0.1.0-alpha.27/crates/pp-vmm/src/firecracker/warm.rs),
[Alpha.27 Firecracker API timeout](https://github.com/Lasdw6/Paperplanes/blob/v0.1.0-alpha.27/crates/pp-vmm/src/firecracker.rs).

### Disk space for a 4 GiB warm row

Alpha.27 holds 4,100 MiB for each 4 GiB sandbox disk, including its
4 MiB overhead. Admission also sees already written extents. For a
conservative plan, budget twice 4,100 MiB per active guest and per
prewarmed spare. A warm template can occupy 8,196 MiB for its guest
disk and RAM. Warm clones hard-link the template memory and VM state.
Allow 4 GiB for the stock root image and 1 GiB for the node reserve.

| Host | Catalog slots | Data disk | Conservative use with two extra spares | Remaining before other use |
| --- | ---: | ---: | ---: | ---: |
| c8i.2xlarge | 7 | 89 GiB | 85.07 GiB | 3.93 GiB |
| c8i.8xlarge | 32 | 289 GiB | 285.27 GiB | 3.73 GiB |
| c7i.metal-24xl | 96 | 801 GiB | 797.77 GiB | 3.23 GiB |

On an otherwise empty volume, preparation can need about 29 GiB before
filesystem metadata if both the builder and captured output are fully
allocated and reserved. Prepare one warm template at a time before the
burst. Record actual free space on the sandbox XFS mount, including
existing assets, prior templates and any retained checkpoints. If the
remaining capacity cannot support the planned slots, retain its
capacity refusals in the result. The table checks provisioned space.
It does not establish guest capacity on a running host.
[Alpha.27 disk admission and warm clone staging](https://github.com/Lasdw6/Paperplanes/blob/v0.1.0-alpha.27/crates/pp-vmm/src/firecracker.rs).

## Immediate teardown and zero-left proof

After each runtime's rows, stage its raw results and evidence off the
host, then destroy the exact runtime plan. Use the private saved
receipt. Require a fresh comparison of the destroy plan to the exact
resource IDs from the recorded apply. The guard accepts deletes only
against those IDs. If a host is still billable and its state cannot
reconcile, the guarded `--terminate` only acts on IDs in the receipt
with the matching run tag and VPC. The watchdog also covers expiry
during operator or client loss. The next runtime waits for the prior
instance to reach terminal status.

```powershell
$destroy = Join-Path $env:BENCH_MANUAL_MODULE 'destroy.tfplan'
python $guard --terraform -- "-chdir=$root" plan -destroy -input=false "-var-file=$deployment" "-out=$destroy"
Get-FileHash -Algorithm SHA256 $destroy
# Set BENCH_APPROVED_PLAN_SHA to the lowercase digest of the reviewed destroy plan.
python $guard --terraform -- "-chdir=$root" apply $destroy

# After all runtime destroys, terminate the exact client ID and delete the network.
python $guard --terminate $env:BENCH_CLIENT_ID
python $guard --network delete
# After AWS converges, verify every recorded resource and run tags.
python $guard --audit-receipt
```

Keep the before inventory and receipt, including instance, volume, ENI,
Spot-request, IAM, DNS and stack IDs. When the resources converge, prove
the exact recorded instances are terminal and every other recorded
resource is removed. Use the relevant allowlisted describe or list
operation on each exact ID, including scopes where individual resources
lack a tag. Search by both run and deployment tags in all enabled
regions and wait at least 30 seconds between retries. Inspect the
network stack, watchdog, log groups, route table, subnets, groups and
IAM roles in the CloudFormation receipt as well. Retain terminal
tombstones and mark any unknown state as pending cleanup. The private
manifest's state and certificate are local artifacts. [Receipt-based teardown](../../deploy/terraform/aws/PILOT.md#teardown).
