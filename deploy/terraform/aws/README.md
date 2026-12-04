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
role only lets the SSM agent maintain its Session Manager connection. Sandbox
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
