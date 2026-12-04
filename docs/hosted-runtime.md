# Hosted runtime enrollment

The hosted configuration enables two additional loopback listeners on the same
runtime and SQLite store that serve standalone v0. Pilot sends phase 1 requests
to the private management listener. A customer-operated HTTPS proxy forwards
only the data paths to the data listener. Use a dedicated origin and preserve the
request path without rewriting it. The runtime validates proofs against the
configured HTTPS origin and request path. It ignores forwarding headers.

Start the runtime with `paperplanes server --token-file … --hosted-config …`.
Use the same runtime database and workload profiles as the standalone server.
The enrollment configuration is JSON. Relative file paths resolve beside that
file. A database accepts one enrollment account, host, and data origin.

```json
{
  "management_bind": "127.0.0.1:8081",
  "data_bind": "127.0.0.1:8082",
  "enrollment": {
    "account_id": "account-123",
    "host_id": "host-123",
    "data_origin": "https://sandboxes.example.net",
    "trust_root_id": "root-1",
    "retained_disk_limit_mib": 512000,
    "profiles": {
      "agent": {
        "revision": "rev-1",
        "lease": { "default_seconds": 1800, "maximum_seconds": 86400 }
      }
    }
  },
  "bootstrap_issuer": "https://paperplanes.sh",
  "root_public_jwk": { "kty": "EC", "crv": "P-256", "x": "<base64url>", "y": "<base64url>" },
  "session_issuer": "https://sandboxes.example.net",
  "session_kid": "runtime-session-1",
  "session_key_file": "session.pkcs8",
  "lifecycle_token_file": "lifecycle.tokens.json",
  "customer_delete_token_file": "customer-delete.tokens.json",
  "trust_admin_token_file": "trust-admin.tokens.json",
  "local_operator_token_file": "operator.tokens.json"
}
```

Independently verify the account trust root before configuring it. Install the
signed bootstrap signer set through `PUT /hosted/v1/signer-set` using the
trust-admin credential. Include both signer keys in the set during a planned
overlap, then publish a later version that removes the retiring key. Keep the
session-signing key in a runtime-readable file with restrictive permissions.
Generate a P-256 key in unencrypted PKCS#8 DER format, for example with
`openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256` piped to
`openssl pkcs8 -topk8 -nocrypt -outform DER`. Keep the key across server
restarts so unexpired local session credentials continue to work.

Use separate token hash files for the four hosted credentials and the standalone
credential. Each hosted file uses the same hash-file format as v0 with
`scope: "admin"` within its own purpose. Give Pilot the lifecycle credential and
separately provision the customer-delete credential to the component that verifies
the customer's exact-target delete authorization. The existing Pilot approval
path continues to use the standalone admin credential. Keep the local-operator
credential on the customer host.

To revoke access during a control-plane outage, send
`POST /hosted/v1/local-revocations` on the private management listener with the
local-operator bearer and a JSON body such as
`{"kind":"grant","subject_id":"grant-123"}`. The local journal is independent of
Pilot's sequence and persists the cutoff across restarts. The host returns
`204` after closing matching in-flight data requests and draining already
dispatched guest work. Use
`PUT /hosted/v1/drain` to stop new admissions while retaining existing leases
and direct access.

Phase 1 supports bounded exec and binary files up to 1 MiB. Use absolute guest
file paths without dot components or symlinks. An upload publishes its completed
contents by atomic rename in the guest. The Firecracker node enforces the lease
while the runtime API is down. It anchors the maximum to the original readiness
time and commits a new deadline before acknowledging an update. Hosted compute
stops if the node exits. The runtime rejects data requests at the lease cutoff
and reconciles retired sandboxes after an outage. The node keeps its retained
disk under the configured sandbox filesystem and counts it against available disk
until an authorized delete. The enrollment's `retained_disk_limit_mib` defaults
to 500 GiB and charges the profile's disk size from admission through expiry and
retention until cleanup. Existing hosted sandboxes keep their original
generation and client binding. A server restart preserves direct access when the
node and guest survive. A node restart stops its guests and carries forward the
hosted disks and create outcomes.
