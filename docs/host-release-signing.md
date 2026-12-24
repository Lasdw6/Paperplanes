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

Run the normal release checks and use the final bytes. Pilot signs its
existing `pilot-linux-x86_64.tar.gz`. For a runtime upgrade, assemble this
archive from the verified runtime release directory:

~~~sh
tar -C dist -czf paperplanes-host-upgrade-linux-x86_64.tar.gz \
  guest-protocol upgrade-compat.json paperplanes vmlinux rootfs.ext4.zst
~~~

Use these exact archive names on the component's GitHub release. Include
`release-keys.json` in the runtime archive only when rotating keys.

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
envelope. Publish the matching `*-host-release.json` beside each archive.
Provide the envelope and the enclosed tag and archive digest to the Console
release catalog. Use new tags for new builds and keep published bytes fixed.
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
include a replacement array with both old and new keys inside a runtime
upgrade archive signed by an already trusted key. Owners approve that
upgrade normally. The executor installs the keys with the runtime and restores
the previous keys if it rolls back. Keep signing with the old key until hosts
have taken the overlap release. Then sign with the new key and use a later
runtime upgrade to remove the retiring key. New setups get the current array
from the reviewed controller bundle. A host that skipped the overlap release
needs a release signed by a key it still trusts, or customer-operated recovery.
