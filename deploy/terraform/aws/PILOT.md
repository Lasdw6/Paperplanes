# Terraform contract v1 for Pilot

Pin a reviewed commit of this repository, Terraform 1.14.3 or a later 1.14 patch, and the
[provider lockfile](root/.terraform.lock.hcl). Run the fixed [Terraform root](root)
in an isolated customer runner. The console supplies typed values. The runner
gets short-lived AWS authority from the customer's approval gate. The
[open-source guide](../../../docs/aws-hosted.md) covers manual operation.

## Installation state

The customer's setup stack can include [state-stack.yml](state-stack.yml) as a
nested stack or deploy it separately for one installation. Use a unique
installation name per AWS account. Keep this stack outside the fleet's
Terraform state. Its outputs map directly to `state.bucket`, `state.key`,
`state.region`, `state.dynamodb_table`, and optional `state.kms_key_id`.
Check that its `Account` matches the installation. Set `state.use_lockfile`
to `true`. Pass the customer-managed state KMS key ARN for guided onboarding.
The template also supports SSE-S3 for disposable or manual installations.
State stays versioned with public access blocked and TLS enforced. Use `state.use_lockfile` on v2 controller stacks. The Terraform
runner also acquires a DynamoDB lock when a legacy installation supplies a
`state.dynamodb_table`. Keep the table configured while migrating runners that
still use it. Restrict runner access
to the exact state and lock objects, and keep state versions and stack
deletion under the customer's setup identity.

## Plan and apply

[deployment-v1.schema.json](deployment-v1.schema.json) describes the exact
JSON-to-tfvars mapping. Start with the [example input](deployment-v1.example.json)
and replace the sample identifiers and pins. The compiler also validates
relationships between fields. Use Python 3.10 or later with `jsonschema` 4.x
for this step. Once initialized, keep a separate root working directory per
installation. From the root, run:

~~~bash
umask 077
python3 ../deployment.py compile-manifest approved-input.json > deployment.tfvars.json
python3 ../deployment.py seed-state deployment.tfvars.json
python3 ../deployment.py backend deployment.tfvars.json --verify-owner > backend.hcl
terraform init -input=false -lockfile=readonly -backend-config=backend.hcl
terraform plan -input=false -lock-timeout=5m -var-file=deployment.tfvars.json -out=host.tfplan
python3 ../deployment.py summary host.tfplan > plan-summary.json
~~~

Seed the key once with the setup identity. The conditional write preserves an
existing state. Each plan pins one host, its virtualization mode, purchase
option, storage, network, endpoint, release pins, and profile and build
references. A new VPC has a private host subnet and NAT egress; an existing
network supplies the subnets and outbound route. Management uses outbound
HTTPS and SSM. Guest destination policy is enforced by the runtime profile.
Set `guest_egress` to `internet` only when the reviewed plan explicitly enables
sandbox internet and the runtime and guest image support it. Otherwise use
`runtime-profile`. Internet mode requires a new RFC 1918 VPC and adds IPv4 TCP
and UDP egress rules, excluding port 25, to the host security group.
Verify quota, AMI provenance, offerings and the approved profile's egress
before dispatch. `runtime.installer_commit` can pin a compatible runtime
installer independently of the artifact tag. It is fetched only from the
runtime repository.

Private mode creates private DNS or uses the specified private zone. Supply
the customer TLS chain and key during enrollment. Public mode exposes HTTPS
data routes through an ALB in the customer's delegated Route 53 zone.
`acm-dns` requests and validates a dedicated certificate from that hostname,
and `acm-customer` validates a supplied dedicated ACM certificate. Reserve a
fresh hostname and its validation record for either mode. For `acm-customer`,
the customer setup identity supplies the certificate ARN. For `acm-dns`, the
generated endpoint policy limits issuance to the approved hostname and DNS
validation, with installation tags.

For a scoped runner, create the runtime boundary named in the example and set
`runtime_permissions_boundary_arn` to its ARN. Generate the runner policy with
`deployment.py provisioning-policy deployment.tfvars.json` and its state
policy with `--kind backend`. Attach both for the approved operation. The state
policy is separate so a greenfield Spot runner with KMS fits AWS policy size
limits. A managed private
zone gets its ID from AWS at creation. The bootstrap policy limits zone creation
to the approved region and VPC when known, and limits record writes to creating
the approved A record. Route 53 exposes no IAM tag conditions for
`route53:ChangeTagsForResource` on hosted zones. The bootstrap grant uses
`hostedzone/*` because AWS assigns the zone ID during creation. ACM also needs
a certificate wildcard for tag-on-create in the chosen account and region.
Give those grants only to the fixed, isolated runner during the approved
operation.

[Route 53 IAM actions and conditions](https://docs.aws.amazon.com/service-authorization/latest/reference/list_route53.html)

Keep the actual plan, state and receipt local. Review the summary and bind
approval to the installation, operation, pinned revision, current state,
and saved-plan SHA-256. The gate verifies and consumes that approval before
calling the apply helper. The helper verifies the digest and scope, rejects
deletes or replacements, and passes the saved bytes to Terraform.

~~~bash
python3 ../deployment.py apply-approved host.tfplan --sha256 "$approved_plan_sha256"
terraform output -json handoff
python3 ../deployment.py receipt deployment.tfvars.json > receipt.json
~~~

After the first apply, the gate verifies the receipt's AWS IDs and their
association with the installation. For a managed private zone, replace the
bootstrap provisioner policy with the regenerated policy below. It binds
`route53:CreateHostedZone` to the literal VPC from the receipt and limits
tagging and record creation to the recorded zone.

~~~bash
python3 ../deployment.py provisioning-policy deployment.tfvars.json \
  --receipt receipt.json --phase provision > pilot-provisioner.json
~~~

Reconcile state and AWS inventory after an uncertain result. A fresh plan
with the same inputs for a converged installation is a no-op. Terraform
rejects a stale saved plan under the state lock. Review any changed plan
before applying it.

The versioned `handoff` output reports the host and network IDs, data origin,
certificate provisioning state, SSM transport, and profile/build references.
The `requested_releases` pins apply to new servers. Check a running server for
its installed versions. Pilot resumes installation using the fixed
`paperplanes-enroll` entrypoint and the independently verified hosted trust
digest. Keep the Pilot bundle, trust file and private TLS material out of
Terraform. Use the [enrollment procedure](../../../docs/aws-hosted.md#4-enroll-in-the-console)
for staging semantics. Pilot must check bootstrap, TLS and profile readiness
and verify reachability from the client network before declaring success.

For an endpoint using a public hosted zone created by the controller stack,
set `managed_public_zone: true` in the endpoint manifest. Terraform verifies
that the supplied zone is public and its apex matches the runtime hostname.
Terraform manages the ACM validation record and runtime alias in that zone.
The controller stack manages the zone's lifetime.

## Extra server for peaks

`extra_server` prepares a place for one more On-Demand server. It is off when you leave it out.
Each type has its own sandbox count and disk:

~~~json
"extra_server": {
  "types": {
    "c8i.2xlarge": { "max_sandboxes": 7, "sandbox_volume_gib": 89 }
  }
}
~~~

Terraform creates one network interface, one launch template for each type, and an address:
`extra.` in front of the main hostname. In public mode it also adds a certificate and a load
balancer rule. It never starts the server, and none of these parts has a base charge. The `handoff`
output lists them under `extra_server`. AWS lets one server at a time use the interface, so there is
never a second extra server.

The launch has to set two tags in UTC, such as `2026-12-31T21:00:00Z`: `PaperplanesLeaseDeadline`,
the latest end of any sandbox lease, and `PaperplanesStopAt`. The server does not start its runtime
without them. After the stop time it checks every minute and powers off once the runtime reports no
sandboxes, or if it was never enrolled. AWS then deletes the server and its disks. A server that still
has sandboxes stays on and keeps costing money. Its log says why.

It works with C8i, M8i and R8i types and needs contract v1. In public mode the certificate has to come
from this module.

`deployment.py receipt` refuses while an extra server exists, so end it before a teardown.

## Teardown

Drain the deployment, preserve any approved retained data, and capture a
receipt from the exact state before reviewing the full destroy plan. Obtain
fresh human approval for the plan and receipt. Use a teardown identity
scoped to the resources and actions approved for deletion.
Render the runner policy with `provisioning-policy deployment.tfvars.json
--receipt receipt.json` for a managed private zone. For a managed certificate,
render the public endpoint policy with `--kind public_endpoint --receipt
receipt.json` as well. These policies use the exact managed IDs from the
approved receipt.

~~~bash
python3 ../deployment.py receipt deployment.tfvars.json > receipt.json
terraform plan -destroy -input=false -lock-timeout=5m -var-file=deployment.tfvars.json -out=destroy.tfplan
python3 ../deployment.py summary destroy.tfplan > destroy-summary.json
python3 ../deployment.py destroy destroy.tfplan --sha256 "$approved_destroy_sha256" \
  --receipt receipt.json --receipt-sha256 "$approved_receipt_sha256"
~~~

The helper verifies AWS inventory after Terraform applies the approved plan.
The receipt indexes deterministic deployment tags and exact IDs, including
objects that AWS cannot tag independently, such as Route 53 records and
route table associations. Service-created interfaces are checked by VPC and
the host interface by ID. Run `deployment.py verify-empty receipt.json` again
while AWS converges. Keep the original receipt after a partial teardown so
remaining IDs stay visible. A supplied dedicated ACM certificate requires a
separate customer-approved deletion before an empty result. A managed ACM
certificate is included in the destroy plan.

After fleet verification, revoke the host enrollment and approve the setup
stack's cleanup separately. Under the setup identity, empty the dedicated
bucket of object versions, delete markers and incomplete multipart uploads,
then delete the stack. Verify the bucket and table are gone. Any shared or
retained resources must be recorded explicitly. A supplied
`state.kms_key_id` stays under the customer's lifecycle. The backend check
reports it as `customer_managed_kms_key_arn`, while `empty` describes the S3
bucket and DynamoDB table.

~~~bash
python3 ../deployment.py verify-backend-removed receipt.json
~~~
