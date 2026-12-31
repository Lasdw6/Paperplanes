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

Set the three runtime windows from the build-box dry timeline plus
bootstrap and teardown margin. The guard accepts at most two hours per
runtime and seven hours for the shared schedule. If the dry matrix
doesn't fit, keep warm and cold startup, the 100-way burst, wake and
both density modes, then reduce supporting repetitions before getting
a new plan approved. Report the exact executed sample counts.

The budget calculator prices the full two-hour runtime backup even for
shorter reviewed windows. It includes the Spot ceilings, client, gp3 volumes
and performance, ephemeral IPv4 addresses, estimated external data,
requests and logs, including a watchdog polling margin. The layout
has no manager, NAT gateway, hosted DNS zone, or allocated Elastic IP. The guard holds
back $3 of the **$15** cap for cleanup and billing variance, subtracts
prior spend, and drops metal before permitting the first plan that
would exceed the cap. It rejects uncapped Spot, On-Demand runtime
plans and any second instance of the same planned type. Keep AWS cost
receipts and produce actual Spot and counterfactual On-Demand cost
views using the same windows. A price spike can interrupt Spot. Carry
forward interrupted cells and their spend. [EC2 Spot behavior](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/how-spot-instances-work.html).

The outer [CloudFormation stack](network.yml) creates only the dedicated
network, the client Session Manager profile and a watchdog **before**
runtime provisioning. The VPC has a direct Internet Gateway. An
ephemeral public IPv4 address permits SSM and artifact downloads.
Security groups expose no public ingress. The client uses the
runtime's **private** address and TLS origin in all measurements.
The watchdog terminates instances and cancels open Spot requests only for this run, checks
the per-host and global deadlines, deletes the run's three exact
Spot log groups after expiry, and disables itself. Encrypted gp3
volumes are delete-on-termination. Cloud-init also arms a local
shutdown independently of the workstation. The VPC and IAM resources
must still be removed from the recorded state during teardown.

## Workstation preflight and network

Choose a unique run ID of `ppbench-` plus eight or nine lowercase
letters or digits. Create a private directory with that exact name.
Supply the
expected account via `BENCH_AWS_ACCOUNT` from the private worklist.
Set `BENCH_ZONE` to an available benchmark AZ and
`BENCH_REVIEWED_HOURS` to the comma-separated confirmed window for
small nested, large nested, and metal. Set `BENCH_PRIOR_SPEND` to
any already incurred benchmark spend outside those windows. Set
`BENCH_DEADLINE_EPOCH` to the fixed UTC Unix expiration at most seven
hours after stack creation. Keep those values, logs and receipts
private. The wrapper serializes approved requests under the workstation
lock and uses the designated AWS profile. All operations begin by
verifying the account.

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
$benchNetwork = (Get-Content (Join-Path $env:BENCH_PRIVATE_DIR 'receipt.json') -Raw | ConvertFrom-Json).network
python $cap stage $env:BENCH_HOST_TYPE $env:BENCH_SPOT_CEILING (Join-Path $env:BENCH_MANUAL_MODULE 'compute.tf') --client-group $benchNetwork.BenchmarkClientGroup
python $guard --terraform -- "-chdir=$root" init -input=false
python $guard --terraform -- "-chdir=$root" plan -input=false "-var-file=$deployment" "-out=$plan"
terraform "-chdir=$root" show -json $plan | Set-Content -Encoding utf8NoBOM $planJson
python $cap verify $env:BENCH_HOST_TYPE $env:BENCH_SPOT_CEILING $planJson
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
described in [the harness instructions](README.md). Keep the public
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

Preserve only sanitized per-attempt startup attribution in the report.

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
