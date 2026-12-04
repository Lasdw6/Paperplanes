# AWS hosted runtime Terraform module

Follow the [AWS hosted runtime guide](../../../docs/aws-hosted.md) from account
setup through enrollment and sandbox creation. The [root configuration](root)
uses a customer-owned S3 backend with DynamoDB locking. To call the module
from another root, pass the `deployment` object shown in the
[example manifest](root/deployment.example.tfvars.json).

A customer-side runner drives the module with a manifest and saved plan.

1. Render the partial backend configuration with `deployment.py backend MANIFEST`.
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
   `deployment.py receipt MANIFEST`. Review and approve a saved destroy plan.
   After applying it, run `deployment.py verify-empty RECEIPT`.

Run these commands from the root using `python3 ../deployment.py`. The runner
role provisions infrastructure and reads or writes state. The runtime instance
role lets the SSM agent maintain its Session Manager connection for this deployment.
A Spot runtime can also publish to its own interruption log stream. Sandbox
network rules block instance metadata, and the host enforces IMDSv2 with an
IPv4 hop limit of one.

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
zone ID and deployment name in the approved manifest.

~~~bash
python3 ../deployment.py provisioning-policy deployment.tfvars.json --kind runtime_boundary > runtime-boundary.json
python3 ../deployment.py provisioning-policy deployment.tfvars.json > pilot-provisioner.json
# Public mode only
python3 ../deployment.py provisioning-policy deployment.tfvars.json --kind public_endpoint > pilot-public-endpoint.json
~~~

The customer-side foothold installs the boundary as a managed policy named
`<deployment>-runtime-boundary` and attaches the runner policy as an inline
policy to its dedicated Pilot execution role. For public mode, also attach
the public endpoint policy as a customer-managed policy on that role. ALB
creation requires the deployment request tag. Mutations require the existing
resource tag, and listener and rule creation also check the parent tag. Set
`deployment.runtime_permissions_boundary_arn` to the managed policy ARN.
The runner can pass only the deployment runtime role to EC2. Session Manager
access is restricted to instances carrying the deployment tag. DynamoDB
access covers the state lock and checksum keys. Route 53 writes cover the
configured zone and hostname records. Account-wide service-linked roles for
Spot or the ALB must already exist when using this scoped role.

For private guided deployments, the foothold provisions a private zone named
for the exact data hostname and associates it with the selected VPC. Pass its ID as
`endpoint.private_zone_id` and set `existing_network` to that VPC. The
scoped runner manages the host record in that specific zone. In the manual
fallback, Terraform can still create both the VPC and its private zone.
The Terraform runner needs Python 3 and AWS CLI on its path to read a
provided private zone by ID and verify the returned VPC associations.
The scoped role is intended for commercial AWS accounts using the default
Terraform workspace and SSE-S3 state encryption. Its live policy acceptance
is part of the customer run.

For Spot, the host cordons local admissions on the EC2 interruption notice
and writes its status to CloudWatch. Create a replacement only from a newly
reviewed and approved saved plan and enroll it as a new host.
