# Terraform contract v1 for Pilot

Pin a reviewed commit of this repository, Terraform 1.14.3, and the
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
State stays versioned with public access blocked and TLS enforced. The pinned
Terraform version acquires both S3 and DynamoDB locks. Restrict runner access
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
Verify quota, AMI provenance, offerings and the approved profile's egress
before dispatch. `runtime.installer_commit` can pin a compatible runtime
installer independently of the artifact tag. It is fetched only from the
runtime repository.

Private mode creates private DNS or uses the specified private zone. Supply
the customer TLS chain and key during enrollment. Public mode exposes HTTPS
data routes through an ALB in the customer's delegated Route 53 zone.
`acm-dns` requests and validates a dedicated certificate from that hostname,
and `acm-customer` validates a supplied dedicated ACM certificate. Reserve a
fresh hostname and its validation record for either mode. The scoped policy
generator uses `acm-customer`; the customer setup identity authorizes and
requests that certificate separately. `acm-dns` requires a customer operator
or isolated AWS gate with authority for the full saved plan, since ACM
tag-on-create requires tag permissions on a certificate whose ARN is unknown.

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

Reconcile state and AWS inventory after an uncertain result. A fresh plan
with the same inputs for a converged installation is a no-op. Terraform
rejects a stale saved plan under the state lock. Review any changed plan
before applying it.

The versioned `handoff` output reports the host and network IDs, data origin,
certificate provisioning state, release pins, SSM transport, and the
profile/build references. Pilot resumes installation using the fixed
`paperplanes-enroll` entrypoint and the independently verified hosted trust
digest. Keep the Pilot bundle, trust file and private TLS material out of
Terraform. Use the [enrollment procedure](../../../docs/aws-hosted.md#4-enroll-in-the-console)
for staging semantics. Pilot must check bootstrap, TLS and profile readiness
and verify reachability from the client network before declaring success.

## Teardown

Drain the deployment, preserve any approved retained data, and capture a
receipt from the exact state before reviewing the full destroy plan. Obtain
fresh human approval for the plan and receipt. Use a teardown identity
scoped to the resources and actions approved for deletion.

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
retained resources must be recorded explicitly.

~~~bash
python3 ../deployment.py verify-backend-removed receipt.json
~~~
