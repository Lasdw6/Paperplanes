# Phase 2 AWS runbook

Run only after the owner gives the go-ahead and confirms the Ohio
onboarding tests are finished. Use Ohio (us-east-2), a fresh isolated
guided Console project, a private endpoint and a single non-burstable
Linux client in the server's AZ. Run one server at a time, share the
client, and remove each server as soon as its rows and traces are
complete. Use one new VPC if the guided receipts allow the deployments
to share it. Verify remaining VPC quota and the usable VPC design before
requesting a plan. Use a dedicated benchmark network. Retain receipts,
prices and raw logs in private storage and sanitize before publishing.

## Price and capacity

| Row | Preferred market | Deadline from launch | Explicit Spot maximum, USD/hour | Spot compute maximum |
| --- | --- | ---: | ---: | ---: |
| c8i.2xlarge | One-time Spot | 2 h | 0.30 | 0.60 |
| c8i.8xlarge | One-time Spot | 2 h | 0.90 | 1.80 |
| c7i.metal-24xl | One-time Spot, manual hosted enrollment | 2 h | 1.60 | 3.20 |
| c7i.large client | On-Demand | 7 h | n/a | 0.63 On-Demand estimate |

The combined runtime compute ceiling is $5.60 if all three are Spot.
At the historical Ohio On-Demand rates ($0.37484, $1.49936, and
$4.284 per hour), the same two-hour runtime windows would cost $12.32
before shared charges. The two nested rows on On-Demand plus capped
metal would cost up to $6.95 in runtime compute.
Allow about **$12 total** including the runner, manager, encrypted
volumes, private networking and setup. **$15 is the whole-run cap.**
Before each approval, recompute paid and committed spend using current
rates, all remaining resource deadlines, whole-price ceilings, and the
cleanup costs of resources that outlive compute. Leave at least $3 of
the cap for cleanup and unmetered usage. If the estimates exceed the
available budget, drop metal first. Recalculate before continuing.
Record both On-Demand and Spot cost views with their dated rates and
keep the actual billed market and spending separate.

Confirm the current On-Demand (expected 128 vCPUs) and Standard Spot
(expected 192 vCPUs) quotas and active usage. Allow 96 free Spot vCPUs
plus any other active Spot capacity for the metal row. Skip it if its
quota, cap, availability or remaining budget does not fit. The catalog
limits of 7, 32 and 96 describe the small profile. Larger guests may
hit CPU, memory, or disk earlier. A 100-request launch measures the
actual admission and records refused and queued requests.
See the [capacity catalog](../../deploy/terraform/aws/guided-capacity-v1.json)
and [historical rates](../../deploy/terraform/aws/prices.json).

## Workstation preflight and client

The Windows wrapper checks the test AWS account before each command,
selects the existing dedicated profile and enforces the workstation lock
and inter-call spacing. Keep raw command output with the private receipts.
Use the existing scoped approval path for the guided manager and runtime.
The variables below are required setup inputs. Use values from the approved
isolated test network, never a production VPC, subnet, security group or role.

```powershell
$env:BENCH_AWS_GO = '1'  # Only after approval
$env:BENCH_ONBOARDING_CLEAR = '1'  # Only after the owner clears Ohio
# Set BENCH_AWS_ACCOUNT using the private worklist rules, then set BENCH_RUN,
# BENCH_ZONE, BENCH_PRIVATE_DIR, BENCH_CLIENT_SUBNET, BENCH_CLIENT_SG and BENCH_KEY.
$guard = 'bench/provider-comparison/aws-guard.py'
$types = 'c8i.2xlarge', 'c8i.8xlarge', 'c7i.metal-24xl', 'c7i.large'
python $guard -- ec2 describe-instance-type-offerings --location-type availability-zone --filters "Name=location,Values=$env:BENCH_ZONE" "Name=instance-type,Values=$($types -join ',')"
python $guard -- service-quotas get-service-quota --service-code ec2 --quota-code L-1216C47A
python $guard -- service-quotas get-service-quota --service-code ec2 --quota-code L-34B43A08
python $guard -- service-quotas get-service-quota --service-code vpc --quota-code L-F678F1CE
python $guard -- ec2 describe-vpcs
python $guard -- ec2 describe-spot-instance-requests --filters 'Name=state,Values=open,active'
$from = [DateTimeOffset]::UtcNow.AddHours(-6).ToString('yyyy-MM-ddTHH:mm:ssZ')
python $guard -- ec2 describe-spot-price-history --instance-types c8i.2xlarge c8i.8xlarge c7i.metal-24xl --availability-zone $env:BENCH_ZONE --product-descriptions 'Linux/UNIX' --start-time $from --max-items 12
$launch = Join-Path $env:BENCH_PRIVATE_DIR 'client-request.json'
python bench/provider-comparison/launch-runner.py $env:BENCH_RUN $env:BENCH_CLIENT_SUBNET $env:BENCH_CLIENT_SG $env:BENCH_KEY | Set-Content -Encoding utf8NoBOM $launch
python $guard -- ec2 run-instances --cli-input-json "file://$launch"
```

Count active Standard Spot usage when comparing the quota with the 96-vCPU
ask. Verify the client subnet and security group belong to the receipt's
temporary VPC and the subnet is in the chosen AZ. The generated client is
private. Use the isolated setup's private access path, e.g. the approved
bastion or Session Manager path. Verify cloud-init and its scheduled
shutdown over that path before installing Node 24.23.0 and running the
benchmark. The release setup requires the normal passkey approval.
[EC2 nested virtualization](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/amazon-ec2-nested-virtualization.html)
· [Spot history](https://docs.aws.amazon.com/cli/latest/reference/ec2/describe-spot-price-history.html).

## Guided host, deadlines and runs

1. Use the isolated Console's released customer setup package. Create the
   test manager and private VPC in Ohio. Select each nested type in turn,
   record the exact approved plan and disable guest internet. Choose the
   same AZ as the client and keep the guided storage settings.
   Approve Spot only when the plan includes an explicit maximum at or
   below the table. The checked-in baseline module has no cap field. Stage
   the price-only override in the isolated package for each nested row
   if the test setup can load that package through its usual guided
   approval. Use the same price verifier against its exported plan, with
   the row's instance type and ceiling. If the guided path cannot produce
   and verify a capped plan, use On-Demand as a
   labeled fallback within the $15 bound. Keep the workload and host size
   fixed. For the metal row use
   [manual hosted enrollment](../../docs/aws-hosted.md), labeled in every
   result, with the same private network and published versions where
   available. Set `instance_type` to `c7i.metal-24xl`, `virtualization` to
   `metal`, and `purchase` to `spot`. Stage and validate the manual cap
   before obtaining approval of the exact plan.
2. Record the receipt IDs for the client, runtime and manager. Tag each
   run-owned resource with `BenchmarkRun` where supported by its service
   and retain exact receipt IDs where it is not. Configure a fixed
   2-hour runtime deadline and 7-hour shared expiry. Arm an independent
   EC2 termination schedule before starting the measurements. The
   preapproved scheduler role must be scoped to the run-owned instance
   ARNs. A per-instance schedule uses the request below. Use the same
   deadline for the manager and client at the shared expiry. Keep the
   schedule if teardown is interrupted until the named instances are
   verified terminal. Recheck all IDs against the receipt before acting.
3. Stage the benchmark profiles on the disposable guided runtime using the
   commands in [README](README.md), check `/dev/kvm`, image fingerprint,
   idle sleep, and warm readiness, then run the four latency rows and both density modes on the same
   runner. Collect raw output for every attempt. Do not rerun only slow
   or failed trials. Export the traces before moving to the next host.
4. Remove the runtime through the isolated Console and its receipt-scoped
   cleanup action while the manager is still up. Repeat for each host.
   Remove the runner and shared manager, then the dedicated setup stack
   using its generated cleanup receipt. Cross-check every resource class
   below. Keep the AWS cost attribution open until metering settles.

```powershell
# A pre-approved scheduler role must allow ec2:TerminateInstances only for
# this receipt's run-owned instance IDs. Its ARN is kept in private input.
$target = @{
  Arn = 'arn:aws:scheduler:::aws-sdk:ec2:terminateInstances'
  RoleArn = $env:BENCH_SCHEDULER_ROLE
  Input = (@{ InstanceIds = @($env:BENCH_INSTANCE_ID) } | ConvertTo-Json -Compress)
  RetryPolicy = @{ MaximumEventAgeInSeconds = 300; MaximumRetryAttempts = 5 }
} | ConvertTo-Json -Compress
python $guard -- scheduler create-schedule --group-name $env:BENCH_SCHEDULE_GROUP --name $env:BENCH_SCHEDULE_NAME --schedule-expression "at($env:BENCH_DEADLINE_UTC)" --schedule-expression-timezone UTC --flexible-time-window '{"Mode":"OFF"}' --action-after-completion DELETE --target $target
python $guard -- scheduler get-schedule --group-name $env:BENCH_SCHEDULE_GROUP --name $env:BENCH_SCHEDULE_NAME
```

The fixed guest leases limit sandbox lifetime. For the client, shutdown
terminates the EC2 instance and deletes its encrypted root volume. The
external schedule covers the runtime, client and manager if the operator
or guest loses access. AWS can charge for other resources after instances
end, so finish the guided teardown even if the deadline fired.

## Manual Spot ceiling

Prepare a private copy of the public runtime deployment module and its
root from the attested benchmark revision. Fill the documented manual
enrollment inputs and use the isolated benchmark network. Stage the
ceiling in the private copy before the normal Terraform plan.
Run these from the isolated workstation, using the same approved setup
identity and operator lock policy as the public deployment guide.
The price verifier reads the proposed plan locally and makes no AWS calls.
A reviewed plan and receipt are required before any apply.

```powershell
$cap = 'bench/provider-comparison/spot-cap.py'
$root = Join-Path $env:BENCH_MANUAL_MODULE 'root'
$deployment = Join-Path $env:BENCH_PRIVATE_DIR 'metal.tfvars.json'
$plan = Join-Path $env:BENCH_PRIVATE_DIR 'metal.tfplan'
$planJson = Join-Path $env:BENCH_PRIVATE_DIR 'metal.plan.json'
python $cap stage c7i.metal-24xl 1.60 (Join-Path $env:BENCH_MANUAL_MODULE 'compute.tf')
terraform "-chdir=$root" plan -input=false "-var-file=$deployment" "-out=$plan"
terraform "-chdir=$root" show -json $plan | Set-Content -Encoding utf8NoBOM $planJson
python $cap verify c7i.metal-24xl 1.60 $planJson
Get-FileHash -Algorithm SHA256 $plan
```

Use the attested plan and approval procedure in the manual guide to apply
the exact plan above. Scheduler targets require a preapproved role with
an exact instance ARN, a run-specific schedule group, and UTC deadlines
set from the receipts. The scheduler's planned actions must not include
an unrelated EC2 instance. Make the instance, schedule and role records
part of the teardown receipt.
## Zero-left proof

Keep the setup and per-host teardown receipts, listing every affected ID.
The CLI selectors below must yield empty inventory after removal. Take
before and after snapshots, and wait at least 30 seconds between polls.
Where a service returns terminal tombstones, keep state and timestamps
instead of requiring them to disappear. Use the guarded wrapper for each
CLI call. A check that cannot enumerate a resource remains unresolved.

```powershell
$runTag = "Name=tag:BenchmarkRun,Values=$env:BENCH_RUN"
python $guard -- ec2 describe-regions --filters 'Name=opt-in-status,Values=opt-in-not-required,opted-in'
python $guard -- ec2 describe-instances --filters $runTag 'Name=instance-state-name,Values=pending,running,stopping,stopped,shutting-down'
python $guard -- ec2 describe-volumes --filters $runTag
python $guard -- ec2 describe-network-interfaces --filters $runTag
python $guard -- ec2 describe-addresses --filters $runTag
python $guard -- ec2 describe-nat-gateways --filter $runTag 'Name=state,Values=pending,available,deleting,failed'
python $guard -- ec2 describe-vpcs --filters $runTag
python $guard -- ec2 describe-spot-instance-requests --filters $runTag 'Name=state,Values=open,active'
python $guard -- resourcegroupstaggingapi get-resources --tag-filters "Key=BenchmarkRun,Values=$env:BENCH_RUN"
python $guard -- scheduler list-schedules --group-name $env:BENCH_SCHEDULE_GROUP
```

Repeat the regional inventory with `--audit --region REGION` in all enabled
regions. For the exact receipt IDs, also check EC2 volumes and interfaces
in the VPC, load balancers and target groups, Route 53 zones and records,
ACM, CloudWatch groups, any S3 state or backup buckets and DynamoDB lock
tables, IAM roles and instance profiles, and the CloudFormation setup
stack. Match exact IDs from the guided cleanup receipt. Inspect any
pending KMS deletion date and report it separately. Do not mark an
incomplete cleanup as zero. See
[receipt-based teardown](../../deploy/terraform/aws/PILOT.md#teardown).
