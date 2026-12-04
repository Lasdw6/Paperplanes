# Run a hosted Paperplanes runtime in your AWS account

The Terraform module provisions an Ubuntu 24.04 metal host, encrypted sandbox
storage, outbound Pilot connectivity, and a private or public HTTPS data
endpoint. After enrollment, your clients use the Paperplanes API for sandbox
lifecycle requests and connect directly to your endpoint for commands and files.

This path requires hosted API access and compatible published releases. Use
a runtime release with hosted v1 and `--release-checksums-sha256`, and a
Pilot release whose setup accepts `--hosted-enrollment-sha256`. Standalone
alpha releases that predate hosted v1 cannot enroll. Confirm account access and
release pins with Paperplanes before provisioning.

## 1. Prepare the accounts and workstation

- Sign in to your AWS account with an identity that can manage the resources in
  the plan, pass the deployment's runtime role, and open Session Manager
  sessions. Install AWS CLI v2, the [Session Manager plugin], Terraform 1.14.3,
  Git, GitHub CLI, Python 3, jq, OpenSSL, and OpenSSH. Use Bash for this guide.
- Check that your selected metal instance is offered in the desired AZ and that
  your Standard vCPU quota covers it. The default `c5n.metal` uses 72 vCPUs.
  Spot has a separate quota. A Spot interruption terminates the host and
  deletes both attached volumes.
- For **private**, choose a dedicated hostname such as
  `sandbox.runtime.example.com`. Clients need private DNS, a route inside the
  VPC, and trust for the certificate you install. Step 4 includes a test
  certificate. Use your own PKI for a durable deployment.
- For **public**, choose a hostname in a delegated, customer-owned public Route
  53 zone. Terraform creates the ACM validation CNAME and the ALB alias. If
  your DNS is hosted elsewhere, delegate a subdomain to Route 53. The ALB
  terminates TLS and forwards only data requests over HTTP inside the VPC.
- When reusing a VPC, choose a private host subnet with outbound HTTPS via NAT
  or equivalent routing and access to the VPC DNS resolver. Allow HTTPS to
  Ubuntu mirrors, release artifact hosts, both regional Systems Manager
  endpoints, and `pilot.paperplanes.sh`. In private mode, enable VPC DNS
  support and hostnames. Data ingress is restricted to the primary VPC IPv4
  CIDR. In public mode, choose two internet-routed public subnets in distinct
  AZs, including the host's AZ. ALB and Spot may create shared account-level
  service-linked roles on first use.
- Sign in to the Paperplanes console and confirm hosted access is enabled for
  your account.

[Session Manager plugin]: https://docs.aws.amazon.com/systems-manager/latest/userguide/session-manager-working-with-install-plugin.html

Set up a versioned, encrypted S3 bucket and DynamoDB lock table once. If you
already have a backend, use a new state key in it. This example uses Ohio.
For `us-east-1`, omit the S3 `--create-bucket-configuration` argument.

~~~bash
export AWS_PROFILE=paperplanes-operator
export AWS_REGION=us-east-2
account=$(aws sts get-caller-identity --query Account --output text)
bucket="paperplanes-tf-$account-$AWS_REGION"
table=paperplanes-terraform-locks

aws s3api create-bucket --bucket "$bucket" \
  --create-bucket-configuration "LocationConstraint=$AWS_REGION"
aws s3api put-public-access-block --bucket "$bucket" --public-access-block-configuration \
  BlockPublicAcls=true,IgnorePublicAcls=true,BlockPublicPolicy=true,RestrictPublicBuckets=true
aws s3api put-bucket-versioning --bucket "$bucket" --versioning-configuration Status=Enabled
aws s3api put-bucket-encryption --bucket "$bucket" --server-side-encryption-configuration \
  '{"Rules":[{"ApplyServerSideEncryptionByDefault":{"SSEAlgorithm":"AES256"}}]}'
aws dynamodb create-table --table-name "$table" --billing-mode PAY_PER_REQUEST \
  --attribute-definitions AttributeName=LockID,AttributeType=S \
  --key-schema AttributeName=LockID,KeyType=HASH
aws dynamodb wait table-exists --table-name "$table"
~~~

Scope the runner's [backend permissions] to the bucket prefix, deployment
state key, and lock table. Keep state, saved plans, and receipts in your AWS
account. Paperplanes only needs the exported resource and cost summary.
Use the pinned Terraform version for DynamoDB locking.

[backend permissions]: https://developer.hashicorp.com/terraform/language/backend/s3#permissions-required

## 2. Fill the manifest and review the plan

Check out a reviewed revision of the [runtime repository] that includes this
guide. Run the rest of the workstation commands from `deploy/terraform/aws/root`.

~~~bash
umask 077
cp deployment.example.tfvars.json deployment.tfvars.json
ssh-keygen -t ed25519 -f ~/.ssh/paperplanes-runtime
aws ssm get-parameter \
  --name /aws/service/canonical/ubuntu/server/24.04/stable/current/amd64/hvm/ebs-gp3/ami-id \
  --query Parameter.Value --output text
~~~

Edit the manifest with your account, backend, deployment name and unique state
key, the Ubuntu AMI, and the contents of the SSH public key. Keep the private key
on your workstation. For public mode, set two entries in `availability_zones`
and add the Route 53 zone ID as `endpoint.public_zone_id`, without the
`/hostedzone/` prefix. For an existing VPC, remove `availability_zones` and
supply `existing_network.vpc_id` and `existing_network.host_subnet_id`.
Public mode also needs two `existing_network.public_subnet_ids`.

Download the runtime checksum file and the Pilot archive. Verify both GitHub
attestations against the release workflows and tags. Record the digests and the
full runtime commit in the manifest.

~~~bash
runtime_tag='REPLACE_WITH_HOSTED_RUNTIME_TAG'
pilot_tag='REPLACE_WITH_HOSTED_PILOT_TAG'
downloads=$(mktemp -d)
r=Lasdw6/Paperplanes
p=Lasdw6/paperplanes-pilot
gh release download "$runtime_tag" -R "$r" -D "$downloads" -p SHA256SUMS
gh release download "$pilot_tag" -R "$p" -D "$downloads" -p pilot-linux-x86_64.tar.gz
gh attestation verify "$downloads/SHA256SUMS" -R "$r" \
  --signer-workflow "$r/.github/workflows/release.yml" --source-ref "refs/tags/$runtime_tag"
gh attestation verify "$downloads/pilot-linux-x86_64.tar.gz" -R "$p" \
  --signer-workflow "$p/.github/workflows/release.yml" --source-ref "refs/tags/$pilot_tag"
sha256sum "$downloads/SHA256SUMS" "$downloads/pilot-linux-x86_64.tar.gz"
git fetch origin tag "$runtime_tag"
git rev-parse "$runtime_tag^{commit}"
~~~

Review the resource actions and both monthly estimates before applying. The
snapshot covers three benchmarked metal types in Ohio. Spot is an estimate.
Missing rates appear as `null`. The base estimate uses 730 hours per month
and shows which usage-based costs are excluded.

~~~bash
python3 ../deployment.py backend deployment.tfvars.json --verify-owner > backend.hcl
terraform init -input=false -backend-config=backend.hcl
terraform plan -input=false -lock-timeout=5m -var-file=deployment.tfvars.json -out=host.tfplan
python3 ../deployment.py summary host.tfplan > summary.json
jq '{data_origin, purchase, monthly_base_estimate_usd, resources}' summary.json
~~~

[runtime repository]: https://github.com/Lasdw6/Paperplanes

## 3. Apply and wait for bootstrap

~~~bash
terraform apply -input=false -lock-timeout=5m host.tfplan
terraform output -json host
instance=$(terraform output -json host | jq -er .instance_id)
origin=$(terraform output -json host | jq -er .data_origin)
~~~

When the instance appears online in Systems Manager, open an authenticated
Session Manager shell. Wait for cloud-init and compare the host key fingerprint
with the fingerprint shown on your first SSH connection.

~~~bash
aws ssm start-session --target "$instance"
# In the Session Manager shell:
sudo cloud-init status --wait
sudo ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub
exit
~~~

Use Session Manager as your SSH transport. There is no inbound SSH rule.

~~~bash
proxy="aws ssm start-session --target %h --document-name AWS-StartSSHSession --parameters portNumber=%p"
ssh_options=(-i ~/.ssh/paperplanes-runtime -o IdentitiesOnly=yes \
  -o HostKeyAlgorithms=ssh-ed25519 -o "ProxyCommand=$proxy")
ssh "$${ssh_options[@]}" "ubuntu@$instance" 'install -d -m 0700 ~/paperplanes-enrollment'
~~~

If cloud-init fails, inspect `/var/log/cloud-init-output.log` in the session.

## 4. Enroll in the console

Go to **Settings → Connections → Self-hosted fleet** and select **Create Pilot
and download bundle**. Obtain your hosted trust file and its exact SHA-256
through your account's independently verified enrollment channel. Use the data
origin and zone in `terraform output -json host`, the manifest's region and
slot limit, and the `agent` profile. Follow the [Pilot hosted enrollment
contract] for the file shape, profile and lease settings, and default token
and state paths. The trust file must match the Paperplanes account in the ZIP.

Place `pilot.zip` and `hosted-enrollment.json` in a private local directory.
For private mode, also put the chain and private key there as `tls.pem` and
`tls.key`. The following command creates a short-lived test leaf instead.
For long-lived hosts, obtain the chain and key from your PKI and track renewal.

~~~bash
umask 077
stage=$(mktemp -d)
# Put the enrollment files in $stage before transferring them.
# Private test deployments only:
hostname=$${origin#https://}
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 7 \
  -subj "/CN=$hostname" -addext "subjectAltName=DNS:$hostname" \
  -keyout "$stage/tls.key" -out "$stage/tls.pem"
~~~

Transfer the files using SSH over Session Manager.

~~~bash
files=(pilot.zip hosted-enrollment.json)
if [[ $(terraform output -json host | jq -er .endpoint) == private ]]; then
  files+=(tls.pem tls.key)
fi
sources=()
for file in "$${files[@]}"; do sources+=("$stage/$file"); done
scp "$${ssh_options[@]}" "$${sources[@]}" "ubuntu@$instance:paperplanes-enrollment/"
ssh "$${ssh_options[@]}" "ubuntu@$instance"
~~~

Run the corresponding command on the host. Replace `VERIFIED_SHA256` with
the digest obtained independently of the console ZIP.

~~~bash
cd ~/paperplanes-enrollment
# Public
sudo paperplanes-enroll pilot.zip hosted-enrollment.json VERIFIED_SHA256
# Private
sudo paperplanes-enroll pilot.zip hosted-enrollment.json VERIFIED_SHA256 tls.pem tls.key
sudo pilot status
~~~

Enrollment generates runtime credentials on the host and starts Pilot. Remove
the staged ZIP and any copied private key once setup succeeds. Distribute only
the public certificate or CA to private clients. Wait for the console to show
Pilot connected and the runtime ready. To use delegated deletes, follow the [Pilot policy and approval guide] to
explicitly grant the operation and register an approval passkey.

[Pilot hosted enrollment contract]: https://github.com/Lasdw6/paperplanes-pilot/blob/main/docs/hosted-enrollment.md
[Pilot policy and approval guide]: https://github.com/Lasdw6/paperplanes-pilot/blob/main/docs/install.md#3-enroll-a-passkey-while-pilot-runs

## 5. Create your first sandbox

Create an account key on [keys.paperplanes.sh] with `sandboxes:create` and
`sandboxes:read`. This example creates an `agent` sandbox with a
ten-minute lease and leaves direct-access credentials scoped to SDK sessions.

~~~bash
read -rsp 'Paperplanes account API key: ' api_key
printf '\n'
api=https://api.paperplanes.sh/v1
request_id=$(python3 -c 'import uuid; print(uuid.uuid4())')
pp_curl() {
  printf 'header = "Authorization: Bearer %s"\n' "$api_key" |
    curl --config - --fail-with-body --silent --show-error "$@"
}
request='{"profile_id":"agent","timeout_seconds":600}'
headers=$(mktemp)
pp_curl -D "$headers" -H "Idempotency-Key: $request_id" \
  -H 'Content-Type: application/json' -d "$request" "$api/sandboxes" | jq .
cat "$headers"
~~~

A `201` with `state: running` confirms the first sandbox. For `202`,
poll the API's relative `Location` at the interval in `Retry-After`.
Once the operation succeeds, replay the same request with its original
idempotency key to retrieve the ready sandbox. Use a hosted SDK with v1 key
binding to run commands or transfer files directly. Private SDK clients need
the VPC route, private DNS, and TLS trust for the data endpoint.

[keys.paperplanes.sh]: https://keys.paperplanes.sh/

## Timing

Use these planning allowances until the fresh-account run measures each step.
Time quota approvals and DNS delegation separately. The [prior manual
benchmark] reached a first guest exec in 5m 36s with a local console and
prearranged access. The Terraform path has only been planned offline.

| Step | Planning allowance | Measurement |
| --- | ---: | --- |
| Account and workstation | 5–10 min operator time | Signed-in accounts to backend, key and release pins ready |
| Plan and review | 2–5 min | Manifest ready to plan approved |
| Apply and bootstrap | 5–15 min | Apply start to successful cloud-init |
| Enrollment | 2–5 min | Bundle download to ready host in the console |
| First sandbox | 1–2 min | First create request to running sandbox |

[prior manual benchmark]: benchmarks/2026-12-02-e2e-r3/self-hosting.md

## Tear down and verify

Get human approval for teardown. Drain the host, explicitly delete test
sandboxes through the authorized customer path, and revoke the Pilot
enrollment in the console. Record the deployment before applying the reviewed
destroy plan.

~~~bash
python3 ../deployment.py receipt deployment.tfvars.json > receipt.json
terraform plan -destroy -input=false -lock-timeout=5m \
  -var-file=deployment.tfvars.json -out=destroy.tfplan
python3 ../deployment.py summary destroy.tfplan
terraform apply -input=false -lock-timeout=5m destroy.tfplan
python3 ../deployment.py verify-empty receipt.json
~~~

The last command checks empty Terraform state and AWS inventory, including the
disks and deployment DNS records. Repeat the read-only check if AWS is still
finishing deletion. Shared backend resources, existing VPCs and DNS zones,
and account-wide service-linked roles remain owned by the account.
