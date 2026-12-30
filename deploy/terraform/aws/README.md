# AWS hosted runtime Terraform module

For automated deployments, use the [versioned Terraform contract for Pilot](PILOT.md).

## Release notes

**Disk limits in the node's settings (unreleased).** Moving an existing server to a
module version with this change replaces it. Cloud-init now writes the sandbox
volume's throughput and IOPS to the node's settings, which changes the EC2 user
data. Terraform deletes the instance and its sandbox EBS volume, with every sandbox
on it, and creates a new server. To keep a server, stay on its pinned module version
and [add the settings by hand](../../../docs/aws-hosted.md#disk-limits).

**Hardware-scaled capacity.** Upgrading an existing standalone deployment to the module with hardware-scaled
capacity changes the runtime host's EC2 user data. Terraform replaces the
instance because `user_data_replace_on_change` is enabled. Its sandbox EBS
volume is set to delete on termination. Review the replacement in the saved
plan and back up any sandbox data you need before applying. Guided setup uses
immutable module pins for existing installations.

Follow the [AWS hosted runtime guide](../../../docs/aws-hosted.md) from account
setup through enrollment and sandbox creation. The [root configuration](root)
uses a customer-owned S3 backend with DynamoDB locking. To call the module
from another root, pass the `deployment` object shown in the
[example manifest](root/deployment.example.tfvars.json).

A customer-side runner drives the module with a manifest and saved plan.

1. During customer-side setup, run `deployment.py seed-state MANIFEST`
   with the customer setup identity before handing the deployment to Pilot.
   It conditionally creates the empty state object at the exact key and
   preserves an existing object. Render the partial backend configuration with `deployment.py backend MANIFEST`.
2. Run `terraform init -input=false -backend-config=backend.hcl` and
   `terraform plan -input=false -lock-timeout=5m -var-file=MANIFEST -out=host.tfplan`.
3. Run `deployment.py summary host.tfplan` and send the resulting JSON to the
   console. Show the resource actions, rate date, monthly estimates, and
   exclusions. Generate a fresh plan after an edit. Bind the approval to the
   customer account and the reported `plan_sha256`. Keep backend config, state,
   and saved plans with the customer.
4. Verify the approved digest and let Terraform acquire the customer-side lock
   for `terraform apply -input=false -lock-timeout=5m host.tfplan`. Require
   explicit human approval for plans containing deletes or replacements.
   Review a fresh plan if Terraform reports stale state.
5. Read `terraform output -json host`. Stage the independently verified trust
   JSON, Pilot ZIP, and any private TLS files via a customer Session Manager
   connection. Run `paperplanes-enroll` on the host and wait for console
   readiness.
6. Before decommissioning, record the deployed resources with
   `deployment.py receipt MANIFEST`. Revoke the Pilot, run the
   [host uninstall](../../../docs/install.md#uninstall-a-host) over Session
   Manager, and review and approve a saved destroy plan. After applying it,
   run `deployment.py verify-empty RECEIPT`.

Run these commands from the root using `python3 ../deployment.py`. The runner
role provisions infrastructure and reads or writes state. The runtime instance
role lets the SSM agent maintain its Session Manager connection for this deployment.
A Spot runtime can also publish to its own interruption log stream. Sandbox
network rules block instance metadata, and the host enforces IMDSv2 with an
IPv4 hop limit of one.

With sandbox internet On, the host security group permits additional outbound
IPv4 TCP and UDP traffic. The host's own trusted processes share those wider
permissions. The runtime filters guest traffic independently. A sandbox can
connect to its server's public load balancer, which returns HTTP 403 to traffic
from the server's NAT IP.

A customer-side runner needs a foothold before invoking Terraform. A
CloudFormation quick-create stack can install a runner such as Pilot with a
Terraform executor, grant it a scoped provisioning and backend role, and
supply the customer-owned state bucket and lock table. The console needs the
AWS account and GitHub registration, editable manifest fields, a cost and
resource preview, and approval bound to the saved plan. The runner needs
an authenticated enrollment channel to fetch and stage the ZIP, independently
pinned trust JSON, and any privately issued certificate. The workload
runtime's instance profile is separate from the runner's provisioning role.

## Customer-owned provisioning role

From the Terraform root, generate the runner policy and a separate permissions
boundary for the EC2 workload role. Use the exact account, region, state key,
deployment name, and any supplied zone ID in the approved manifest.

~~~bash
python3 ../deployment.py provisioning-policy deployment.tfvars.json --kind runtime_boundary > runtime-boundary.json
python3 ../deployment.py provisioning-policy deployment.tfvars.json > pilot-provisioner.json
# Pilot contract v1 only
python3 ../deployment.py provisioning-policy deployment.tfvars.json --kind backend > pilot-backend.json
# Public mode only
python3 ../deployment.py provisioning-policy deployment.tfvars.json --kind public_endpoint > pilot-public-endpoint.json
~~~

The customer-side foothold installs the boundary as a managed policy named
`<deployment>-runtime-boundary`. The approval gate supplies the generated
policies to the isolated runner for the approved operation. The runner
policy fits an inline role policy. The v1 backend and public endpoint
policies each fit a customer-managed policy. ALB
creation requires the deployment request tag. Mutations require the existing
resource tag, and listener and rule creation also check the parent tag. Set
`deployment.runtime_permissions_boundary_arn` to the managed policy ARN.
Tagged EC2 rules check both the parent group tag and the new rule request
tag. For `acm-customer`, the customer operator supplies a dedicated ACM
certificate ARN. Terraform manages the validation CNAME, waits for issuance,
and configures the listener. The customer operator separately approves and
deletes that certificate after teardown. For `acm-dns`, the guided manifest
lets Terraform request the dedicated certificate. The approved teardown
receipt supplies the exact ARN for deletion.

The runner can pass only the deployment runtime role to EC2. Session Manager
access is restricted to instances carrying the deployment tag. DynamoDB
access covers the state lock and checksum keys. Route 53 writes cover the
configured zone and hostname records. Account-wide service-linked roles for
Spot or the ALB must already exist when using this scoped role.

Private guided deployments can create a private zone in the selected VPC.
The [Pilot contract](PILOT.md) describes the bootstrap grant and the
receipt-scoped teardown grant. To reuse an associated zone, set
`endpoint.private_zone_id` and `existing_network`. The scoped runner
manages the host record in that specific zone.
The Terraform runner needs Python 3 and AWS CLI on its path to read a
provided private zone by ID and verify the returned VPC associations.
The scoped role is intended for commercial AWS accounts using the default
Terraform workspace. Its live policy acceptance
is part of the customer run. The [required-action fixture](tests/required-actions.json)
covers AWS actions for private and public plans and their teardown. The
offline plans check that every planned resource and declared data source in the scoped runner paths has an action mapping for
the pinned AWS provider version. For provider changes, review the provider's
create, read, wait, and delete functions for every mapped resource. That
review must include dependent service permissions and actions such as
`DescribeCapacityReservation` that do not appear in Terraform's plan JSON.
Keep the mapping and positive and negative action cases in sync.
[AWS provider ALB implementation](https://github.com/hashicorp/terraform-provider-aws/blob/v6.33.0/internal/service/elbv2/load_balancer.go)

The operator cases cover the manual path for private zones and
customer-provisioned certificates. Private zone creation requires
`ec2:DescribeVpcs`.
[Route 53 CreateHostedZone](https://docs.aws.amazon.com/Route53/latest/APIReference/API_CreateHostedZone.html)

CI checks the generated rules offline. To repeat
the read-only IAM simulation with a customer profile that allows
`iam:SimulateCustomPolicy`:

~~~bash
python3 ../tests/required_actions.py --profile CUSTOMER_PROFILE
~~~

The fixture uses synthetic resource ARNs and verifies allowed and denied
requests. The simulator evaluates the submitted identity policies. Live
acceptance also depends on the customer's IAM boundaries and resource
policies, and on the provider's actual AWS requests.

Spot launches also tag the separate request through a launch template. The
runner can cancel only deployment-tagged requests after cleanup is approved.
For Spot, the host cordons local admissions on the EC2 interruption notice
and writes its status to CloudWatch. Create a replacement only from a newly
reviewed and approved saved plan and enroll it as a new host.
