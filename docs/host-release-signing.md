# Signing releases for host upgrades

Guided host setup installs the public release-signing keys from the pinned
controller bundle. New installs also pin the installed Pilot archive and
runtime checksum manifest. The customer authorizes each upgrade with their
own passkey. The host checks the release signature or local pin independently.

## Prepare the release key

In the publisher's AWS account, create a single-region asymmetric KMS key
with key spec `ECC_NIST_P256`, usage `SIGN_VERIFY` and origin `AWS_KMS`.
The private key stays in KMS. Give the release role `kms:Sign` for this key
and allow the release operator to read its public key. Use a dedicated
release CLI profile. Customers and the controller need no KMS permissions.

~~~sh
PROFILE=paperplanes-release
REGION=us-east-1
KEY_ARN=$(aws --profile "$PROFILE" --region "$REGION" kms create-key \
  --key-spec ECC_NIST_P256 --key-usage SIGN_VERIFY --origin AWS_KMS \
  --description 'Paperplanes host upgrade release signing' --query KeyMetadata.Arn --output text)
aws --profile "$PROFILE" --region "$REGION" kms get-public-key \
  --key-id "$KEY_ARN" --query PublicKey --output text | base64 --decode > release-signing.der
~~~

Record the key ARN and the SHA-256 fingerprint of the DER public key in the
release controls. Review the key policy and grant signing to the release
role before using the key. Supply the verified DER public key to Pilot's
guided setup renderer with `--release-signing-key release-signing.der`.

## Sign and publish

The runtime release workflow builds a deterministic
`paperplanes-host-upgrade-linux-x86_64.tar.gz` from the final Linux assets and
ships it with `SHA256SUMS` and build provenance. Pilot uses the existing
`pilot-linux-x86_64.tar.gz`. Run the normal release checks and sign those
exact archives. Keep KMS signing separate from the build workflow.

~~~sh
python3 install/sign_host_release.py runtime "$RUNTIME_TAG" \
  paperplanes-host-upgrade-linux-x86_64.tar.gz \
  --profile "$PROFILE" --key-arn "$KEY_ARN" --public-key release-signing.der \
  > runtime-host-release.json
python3 install/sign_host_release.py pilot "$PILOT_TAG" pilot-linux-x86_64.tar.gz \
  --profile "$PROFILE" --key-arn "$KEY_ARN" --public-key release-signing.der \
  > pilot-host-release.json
~~~

Check that both signing commands succeeded. The script verifies the KMS
signature locally against the supplied public key before writing the
envelope. Publish the archives through the usual release gate. Then publish
the matching envelopes with their tags and archive digests in the Console
release catalog. The draft release verifier expects the attested build assets
and reliability report. Use new tags for new builds and keep published bytes fixed.
The usual runtime `SHA256SUMS` and split assets still serve normal installs.

## Format and rotation

The envelope has two strings, `statement` and `signature`. Both use standard
RFC 4648 base64, with padding where required. The decoded statement is
ASCII JSON in this exact order, with no whitespace or trailing newline:

~~~text
{"purpose":"paperplanes.host-release.v1","component":"pilot","tag":"v1.2.3","sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}
~~~

Use `pilot` or `runtime` for the component and a lowercase SHA-256 hex
digest of the complete archive. Sign those exact bytes with ECDSA P-256
and SHA-256 (`ECDSA_SHA_256`, KMS message type `RAW`). The decoded
signature is the ASN.1 DER ECDSA signature. The verifier checks the
canonical form and target, then verifies the transmitted bytes directly.
The decoded statement and signature limits are 256 and 72 bytes respectively.

The local `/etc/paperplanes-host-ops/release-keys.json` is a JSON array of one
to eight distinct base64 DER SubjectPublicKeyInfo P-256 public keys. To rotate,
commit `install/next-release-keys.json` with both old and new keys for the
runtime release that introduces the new key. The workflow includes the file
as `release-keys.json` inside the archive. Sign that archive with an already
trusted key. Owners approve that
upgrade normally. The executor installs the keys with the runtime and restores
the previous keys if it rolls back. Keep signing with the old key until hosts
have taken the overlap release. Then sign with the new key and use a later
runtime upgrade to remove the retiring key. New setups get the current array
from the reviewed controller bundle. A host that skipped the overlap release
needs a release signed by a key it still trusts, or customer-operated recovery.

## Runtime archive contents

Format 1 starts with a regular file named `host-upgrade-format` containing
the ASCII bytes `1` and a newline. The other required regular files are
`guest-protocol`, `upgrade-compat.json`, `paperplanes`, `vmlinux`, and
`rootfs.ext4.zst`. The optional `release-keys.json` carries a rotation.
The optional `host-ops.tar` carries `host-ops.py` and its three Python helpers.
The workflow includes the executor bundle in each runtime release.
Unknown formats or members fail during staging before admission is paused.
Ship support for a new format inside a release using the current format
before publishing the first archive in the new format.

After the runtime upgrade has a durable successful receipt and releases its
active operation, the old executor checks the candidate against the current
journal, release trust, and installed Pilot protocol. It publishes the
replacement through a single atomic symlink under `/usr/local/sbin`.
A failed self-check leaves the old executable in place and is recorded in
`result.executor_update`. This preserves the successful runtime result.
The executor can recover the update journal across a power loss.
The systemd units and separate Spot notifier continue to come from the
installer. Keeping those entry points fixed lets the host switch all Python
executor files through one symlink without a systemd reload. Updating a unit
or the Spot notifier still requires an installer update.
