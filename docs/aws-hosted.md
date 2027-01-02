# Run a hosted Paperplanes runtime in your AWS account

The Terraform module provisions an Ubuntu 24.04 host, encrypted sandbox
storage, outbound Pilot connectivity, and a private or public HTTPS data
endpoint. After enrollment, your clients use the Paperplanes API for sandbox
lifecycle requests and connect directly to your endpoint for commands and files.
Use this guide for the manual deployment path. For customer-side automation,
see the [Terraform contract for Pilot](../deploy/terraform/aws/PILOT.md).

This path requires hosted API access and compatible published releases. Use
a runtime release with hosted v1 and `--release-checksums-sha256`, and a
Pilot release whose setup accepts `--hosted-enrollment-sha256`. Standalone
alpha releases that predate hosted v1 cannot enroll. Confirm account access and
release pins with Paperplanes before provisioning.

## Sandbox internet access

In guided setup, Internet access for sandboxes is on by default on new servers.
Choose Off to block public internet access. AWS charges for data transfer.
On a compatible guided server, open **Servers**, select the server, and use
**Settings** to change access with the owner passkey. The host firewall applies
the change to running and new sandboxes while they continue to run. Earlier
installations keep their original setting.

For compatible guided servers, Terraform configures the host's outbound rules
and the public listener guard at setup in both modes. The host starts with
guest forwarding blocked and restores the last verified mode on boot. The
manager opens forwarding after checking the firewall and confirms the setting
with a test sandbox.

The switch saves On after the canary succeeds while the kernel lease still
limits forwarding. An interruption before promotion lets the lease expire.
A node service restart sees the unpromoted table and restores Off. A full host
reboot in that interval loses the table and can restore the saved, approved On
setting. Use Off in Settings to clear it.

For switch operations, exit code `0` means success, `1` means an operation
failed, and `2` means an unknown command. Exit code `3` means the firewall
confirmed Off, but the host could neither save Off nor durably remove a
possibly stale On record. A node service restart keeps the block while the
switch table is present. Restore writable storage and retry Off before a host
reboot, which can restore the old On setting. If the switch cannot confirm the
live block, it still attempts to save Off for the next startup.

For a manual Terraform deployment, use `deployment.guest_egress = "internet"`
with a compatible runtime and guest image in a new VPC with a private IPv4 CIDR.
The default, `"runtime-profile"`, retains outbound HTTPS for host management
and the existing sandbox profile. In Internet mode, the EC2 security group
allows the additional IPv4 TCP and UDP ports needed for guests. Host processes
share that security group. On public deployments, the ALB refuses requests
from the server's NAT IP before they reach the runtime.

Starting with runtime `v0.1.0-alpha.29`, the module applies this setting before
the first start. Alpha.28 manual deployments with Internet mode can fail to
restart the API.

Guests can reach public IPv4 TCP and UDP services, including public DNS. Private
and special-use ranges, the AWS VPC and its resolver, instance metadata, the
runtime host, other sandboxes, IPv6 and port 25 stay blocked.

## 1. Prepare the accounts and workstation

- Sign in to your AWS account with an identity that can manage the resources in
  the plan, pass the deployment's runtime role, and open Session Manager
  sessions. Install AWS CLI v2, the [Session Manager plugin], Terraform 1.14.3,
  Git, curl, Python 3, jq, OpenSSL, and OpenSSH. Use Bash for this guide.
- Check that your selected instance is offered in the desired AZ and that
  your Standard vCPU quota covers it. The default `c5n.metal` uses 72 vCPUs.
  For nested virtualization on a supported C8i, M8i or R8i instance, set
  `deployment.virtualization` to `nested` and set `deployment.instance_type`
  to a supported size such as [`c8i.4xlarge`](validation/compute-sdk-ec2-nested-virt-2026-12-04.md).
  The module sets `NestedVirtualization=enabled` for these hosts.
  Spot has a separate quota. On notice, the host stops accepting new hosted
  sandboxes and reports the interruption and cordon state using a pinned,
  checksum-verified AWS CLI v2 build. The report is written to the
  `/paperplanes/<deployment>/spot` CloudWatch log group. EC2 terminates
  the host and deletes its volumes on interruption. Review and explicitly
  approve a new Terraform plan before creating a replacement, then enroll
  the replacement as a new host.
- For **private**, choose a dedicated hostname such as
  `sandbox.runtime.example.com`. Clients need private DNS, a route inside the
  VPC, and trust for the certificate you install. Step 4 includes a test
  certificate. Use your own PKI for a durable deployment.
- For **public**, choose a hostname in a delegated, customer-owned public Route
  53 zone. Use a hostname of at most 64 ASCII characters for ACM. Request a
  dedicated certificate with your AWS operator identity. Terraform creates the
  ACM validation CNAME and the ALB alias. If your DNS is hosted elsewhere,
  delegate a subdomain to Route 53. The ALB
  terminates TLS and forwards only data requests over HTTP inside the VPC.
- When reusing a VPC, choose a private host subnet with outbound HTTPS via NAT
  or equivalent routing and access to the VPC DNS resolver. Allow HTTPS to
  Ubuntu mirrors, release artifact hosts, both regional Systems Manager
  endpoints, and `pilot.paperplanes.sh`. For Spot, also allow
  `awscli.amazonaws.com`. In private mode, enable VPC DNS support and hostnames. Data ingress is restricted to the primary VPC IPv4
  CIDR. In public mode, choose two internet-routed public subnets in distinct
  AZs, including the host's AZ. ALB and Spot may create shared account-level
  service-linked roles on first use.
- Sign in to the Paperplanes console and confirm hosted access is enabled for
  your account.

The [guided capacity catalog](../deploy/terraform/aws/guided-capacity-v1.json)
lists projections for x86-64 hosts running the 1 vCPU, 1 GiB agent profile.
Set `pin_agent_capacity` and supply the catalog's sandbox count, gp3 size, IOPS
and throughput to use that profile in a new deployment. Cloud-init uses the
same count for the profile and the runtime server. The Firecracker node still
checks CPU, memory, disk, network slots, and file descriptors before admitting
each sandbox.

With `sandbox_disk_limits`, the host tells the runtime what the sandbox volume can
do, in `paperplanes-node.service.d/30-disk-limits.conf`. Set it for new
deployments, as in the example manifest. Reads may use the full
throughput. Writes may use four fifths of the throughput and IOPS, so saving the
memory of one sandbox leaves room for the others. A volume without its own
values counts as a default gp3 volume: 125 MiB/s and 3,000 IOPS.

`sleep_copy_memory` is off by default. It lets sandboxes sleep automatically
whose memory takes long to save. It needs a runtime that supports it; older ones
ignore it.

`sleep_enabled` turns sandbox sleep on for the server. It is off by default. Each
sandbox profile or type still decides whether its sandboxes sleep. See
[Same-host sandbox sleep](sleep-wake.md).

All three are off unless you set them. Terraform passes them to a server only at its
first boot. **On an existing server they change nothing**, and neither do a new module
version, `runtime`, `pilot` or `max_sandboxes`: Terraform keeps the server and its
sandboxes. Changing manual `guest_egress` or moving to or from the managed
internet switch replaces the server. Using the managed switch on a running
server keeps it. If you change egress while first upgrading to this module,
review an explicit replacement plan. To change these three settings on an existing server, create the same file
on it by hand:

```ini
# /etc/systemd/system/paperplanes-node.service.d/30-disk-limits.conf
# For a gp3 volume with default settings
[Service]
Environment=PP_NODE_DISK_READ_MIB_PER_SEC=125
Environment=PP_NODE_DISK_WRITE_MIB_PER_SEC=100
Environment=PP_NODE_DISK_WRITE_IOPS=2400
```

For sleep, add `Environment=PP_NODE_SLEEP_ENABLED=true` under `[Service]`.
To save large sandbox memory in small steps during automatic sleep, add
`Environment=PP_NODE_SLEEP_COPY_MEMORY=true`. Then run
`systemctl daemon-reload && systemctl restart paperplanes-node paperplanes-server`.

To replace the server, drain it and save a plan.

```bash
terraform plan -var-file=deployment.tfvars.json \
  -replace=module.host.aws_instance.host -out=replace.tfplan
```

Review the plan before running `terraform apply replace.tfplan`. Applying it
deletes the old server and its sandboxes.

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
Use the pinned Terraform version for DynamoDB locking. The generated backend
uses a deployment-specific workspace listing prefix. If updating an existing
root to use the scoped policy, rerun `terraform init -reconfigure` with the
generated backend configuration and the same default-workspace state key.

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
`/hostedzone/` prefix. Request the public certificate with your customer setup
identity before planning. Keep this ARN for retries. Use a dedicated hostname
with no existing ACM validation record in the selected zone.

~~~bash
hostname=$(jq -er .deployment.endpoint.hostname deployment.tfvars.json)
name=$(jq -er .deployment.name deployment.tfvars.json)
region=$(jq -er .deployment.region deployment.tfvars.json)
token=$(printf '%s:%s' "$name" "$hostname" | sha256sum | cut -c1-32)
certificate_arn=$(aws --region "$region" acm request-certificate \
  --domain-name "$hostname" --validation-method DNS --idempotency-token "$token" \
  --tags "Key=PaperplanesDeployment,Value=$name" --query CertificateArn --output text)
printf '%s\n' "$certificate_arn"
aws --region "$region" acm describe-certificate --certificate-arn "$certificate_arn" \
  --query 'Certificate.DomainValidationOptions[0].ResourceRecord'
~~~

Set `endpoint.public_certificate_arn` to the ARN. Wait for the certificate
description to show the validation CNAME before planning. The Terraform runner
reads only the supplied certificate and writes the CNAME from ACM.

For an existing VPC, remove `availability_zones` and
supply `existing_network.vpc_id` and `existing_network.host_subnet_id`.
Public mode also needs two `existing_network.public_subnet_ids`.

Obtain the expected SHA-256 for the runtime's `SHA256SUMS` independently.
Run this Bash block to check the downloaded file and the Pilot archive
against their expected digests. The runtime tag includes the installer
that accepts the checksum pin, so omit `runtime.installer_commit`.

~~~bash
(
set -euo pipefail
umask 077
runtime_tag='v0.1.0-alpha.31'
read -r -p 'Expected alpha.31 SHA256SUMS SHA-256: ' runtime_checksums_sha256
pilot_tag='v0.1.0-alpha.18'
pilot_archive=pilot-linux-x86_64.tar.gz
pilot_archive_sha256='51e11418fb3060d3ed7826b94d1b62c2de4ff3184302c8ef6fb1a81aeef8bd39'
downloads=$(mktemp -d)
runtime_release="https://github.com/Lasdw6/Paperplanes/releases/download/$runtime_tag"
pilot_release="https://github.com/Lasdw6/paperplanes-pilot/releases/download/$pilot_tag"
curl --fail --silent --show-error --location --proto '=https' \
    "$runtime_release/SHA256SUMS" -o "$downloads/runtime-SHA256SUMS"
printf '%s  %s\n' "$runtime_checksums_sha256" "$downloads/runtime-SHA256SUMS" | sha256sum --check --strict
curl --fail --silent --show-error --location --proto '=https' \
    "$pilot_release/$pilot_archive" -o "$downloads/$pilot_archive"
curl --fail --silent --show-error --location --proto '=https' \
    "$pilot_release/SHA256SUMS" -o "$downloads/pilot-SHA256SUMS"
printf '%s  %s\n' "$pilot_archive_sha256" "$pilot_archive" > "$downloads/pilot-expected.sha256"
cmp "$downloads/pilot-expected.sha256" "$downloads/pilot-SHA256SUMS"
cd "$downloads"
sha256sum --check --strict pilot-SHA256SUMS
)
~~~

After both checks pass, set these fields under `deployment` in
`deployment.tfvars.json`. [Pilot source commit](https://github.com/Lasdw6/paperplanes-pilot/commit/642059f7f62d6a893d64bc6961f65e74947befbf)

| Field | Value |
| --- | --- |
| `runtime.tag` | `v0.1.0-alpha.31` |
| `runtime.commit` | Full source commit of the verified `v0.1.0-alpha.31` tag |
| `runtime.checksums_sha256` | Verified SHA-256 of the runtime's `SHA256SUMS` file |
| `pilot.tag` | `v0.1.0-alpha.18` |
| `pilot.archive_sha256` | `51e11418fb3060d3ed7826b94d1b62c2de4ff3184302c8ef6fb1a81aeef8bd39` |

Seed the exact S3 state key with your customer setup identity before you
switch to scoped Pilot credentials. The conditional write creates a zero-byte
placeholder for a fresh key and preserves any existing state object.

Review the resource actions and both monthly estimates before applying. The
snapshot covers three benchmarked metal types in Ohio. Spot is an estimate.
Missing rates appear as `null`. The base estimate uses 730 hours per month
and shows which usage-based costs are excluded.

~~~bash
python3 ../deployment.py seed-state deployment.tfvars.json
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
ssh "${ssh_options[@]}" "ubuntu@$instance" 'install -d -m 0700 ~/paperplanes-enrollment'
~~~

If cloud-init fails, inspect `/var/log/cloud-init-output.log` in the session. The last
line names the step and the script line that failed. The report above it has the reason
if the setup knows it, the free disk space and memory, and the state of the services. It
never has text from the service logs. Read those on the server with
`sudo journalctl -b -u paperplanes-node -u paperplanes-server`.

## 4. Enroll in the console

Go to **Settings → Self-hosted fleet** and select **Create Pilot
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
hostname=${origin#https://}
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
for file in "${files[@]}"; do sources+=("$stage/$file"); done
scp "${ssh_options[@]}" "${sources[@]}" "ubuntu@$instance:paperplanes-enrollment/"
ssh "${ssh_options[@]}" "ubuntu@$instance"
~~~

Run the corresponding command on the host. Replace `VERIFIED_SHA256` with
the digest obtained independently of the console ZIP. First follow
[Pilot's host authority key procedure][Pilot host authority key] in a root
shell on the EC2 instance. Keep the private key at
`/root/pilot-host-authority.der`, and have the enrollment operator pin the
printed public key to this account and host before running enrollment.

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
Pilot connected and the runtime ready.

### Hosted and legacy permissions

[`paperplanes-enroll`](../deploy/terraform/aws/host/enroll.sh) calls
`pilot setup --read-only` for legacy v0 operations. Hosted v1 lifecycle
requests use the verified enrollment and separate lifecycle credentials.
Use the scoped account key in step 5 to create and delete hosted sandboxes.
Pilot reserves the enrolled `agent` profile for hosted creates and blocks
legacy guest commands and file access on this host.

For legacy operations on local sandboxes, edit `[policy]` in
`/etc/pilot/pilot.toml` as root. Keep the existing `allowed_ops` entries and
add only the operations you need, such as `runtime.sandboxes.pause`,
`runtime.sandboxes.resume`, or `runtime.sandboxes.delete`. For legacy create,
add `runtime.sandboxes.create`, set `allowed_profiles` to installed profiles
outside the hosted enrollment, and set a positive `max_concurrent_sandboxes`.
Rerunning setup preserves the installed policy.

~~~bash
sudo -u pilot pilot check-config &&
    sudo systemctl restart pilot.service &&
    sudo pilot status
~~~

For delegated deletes, [register an approval passkey][Pilot policy and approval guide].
Each delegated delete requires fresh approval.

[Pilot hosted enrollment contract]: https://github.com/Lasdw6/paperplanes-pilot/blob/v0.1.0-alpha.18/docs/hosted-enrollment.md
[Pilot host authority key]: https://github.com/Lasdw6/paperplanes-pilot/blob/v0.1.0-alpha.18/docs/hosted-enrollment.md#provision-the-host-authority-key
[Pilot policy and approval guide]: https://github.com/Lasdw6/paperplanes-pilot/blob/v0.1.0-alpha.18/docs/install.md#3-enroll-a-passkey-while-pilot-runs

## 5. Create your first sandbox

Create an account key on [keys.paperplanes.sh] with scopes for sandbox
create, read and delete, plus direct data exec, file read and file write.
Use Linux or macOS with Node.js 22.19 or later. For private mode, run the
client from within the VPC with working DNS and trust for the runtime's
certificate. Set `NODE_EXTRA_CA_CERTS` to the certificate authority PEM
(or the exact self-signed test certificate). For public mode, Node uses
its regular trust store.

The [sample Node client] binds create to a fresh P-256 DPoP key, checks the
returned endpoint against the approved Terraform origin, runs one command
and verifies a file round trip. The flag below approves cleanup of the
sandbox this run creates.

~~~bash
origin=$(terraform output -json host | jq -er .data_origin)
# Private only. Use the certificate or CA trusted by your data client.
# export NODE_EXTRA_CA_CERTS=/absolute/path/to/runtime-ca.pem
read -rsp 'Paperplanes account API key: ' api_key
printf '\n'
printf '%s' "$api_key" | node ../hosted-smoke.mjs "$origin" --delete-after-check
unset api_key
~~~

Wait for the output confirming both the file round trip and sandbox deletion.
If you lose the create response before the script knows the sandbox ID, use
the printed idempotency key to reconcile the original create in the hosted
control plane. Review the account's sandbox inventory and explicitly approve
a scoped delete for the smoke-test sandbox when identified.

[sample Node client]: ../deploy/terraform/aws/hosted-smoke.mjs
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

Get human approval for teardown. Drain the host and explicitly delete test
sandboxes through the authorized customer path. Revoke the Pilot enrollment
and verify that Settings shows **Revoked**. Use Session Manager to run the
[host uninstall and local verification](install.md#uninstall-a-host).
Remove any operator-staged enrollment ZIP, trust bundle, and private TLS files
from their staging locations. Record the deployment before applying the
reviewed destroy plan.

~~~bash
python3 ../deployment.py receipt deployment.tfvars.json > receipt.json
terraform plan -destroy -input=false -lock-timeout=5m \
  -var-file=deployment.tfvars.json -out=destroy.tfplan
python3 ../deployment.py summary destroy.tfplan
terraform apply -input=false -lock-timeout=5m destroy.tfplan
~~~

For public mode, separately approve deletion of the dedicated ACM certificate
and use the customer operator identity to delete it after the ALB is gone.

~~~bash
aws --region "$(jq -er .deployment.region deployment.tfvars.json)" acm delete-certificate \
  --certificate-arn "$(jq -er .deployment.endpoint.public_certificate_arn deployment.tfvars.json)"
~~~

In either mode, verify cleanup.

~~~bash
python3 ../deployment.py verify-empty receipt.json
~~~

The last command checks the same S3 backend and state lineage, then confirms
empty Terraform state and checks AWS inventory by IDs and tags, including the
disks and deployment DNS records. Repeat the read-only check if AWS is still
finishing deletion. Shared backend resources, existing VPCs and DNS zones,
and account-wide service-linked roles remain owned by the account.
Retire a dedicated backend or provisioning stack only after preserving the
receipt and verifying the deployment is empty. Review and approve that
teardown separately.

## Schedule a test deployment cleanup review

For a disposable acceptance deployment, use a dedicated test state key and
set `deployment.test_expires_at` to a UTC timestamp such as
`2026-12-05T01:00:00Z` before the initial apply. Terraform tags deployable
resources with `PaperplanesTestExpiresAt`. Customer manifests omit this
field by default.

After applying, capture `receipt.json` using the verification instructions
above. Keep the receipt even if Spot later terminates the instance. Refresh
the receipt after any new approved apply while the instance is in state.

An operator can opt in by scheduling the commands below for this one test
root directory. For example, configure a daily cron job or a customer-side
Pilot job with the dedicated test runner identity. The job reads the same
backend and checks the deployment tags in state before preparing a full destroy
plan. This covers the host, its attached EBS volumes, the deployment ALB, NAT
gateway, public IP and private DNS zone when present.

~~~bash
# In the initialized Terraform root for this disposable test deployment.
set -euo pipefail
umask 077
status=$(python3 ../deployment.py test-expiry deployment.tfvars.json)
if jq -e '.expired == true' <<< "$status" >/dev/null; then
  test -s receipt.json
  terraform plan -destroy -input=false -lock-timeout=5m \
    -var-file=deployment.tfvars.json -out=expiry.tfplan
  python3 ../deployment.py summary expiry.tfplan > expiry-review.json
fi
~~~

The scheduled job prepares the review only. An operator drains the host and
approves each destroy plan before running the apply and verification steps
above. Disable the schedule after verification.
