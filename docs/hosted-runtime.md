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
and reconciles retired sandboxes after an outage. The enrollment's `retained_disk_limit_mib`
defaults to 500 GiB and charges the profile's disk size from admission through
expiry and retention until cleanup. The node applies the same profile disk
charge and also checks filesystem free space and its disk reserve. Existing hosted sandboxes keep their original
generation and client binding. A server restart preserves direct access when the
node and guest survive. A node restart stops its guests and carries forward the
hosted disks and create outcomes.

### Retained sandbox disks

New guided installations set `PP_HOSTED_RECLAIM_FINISHED=1` in a local runtime
service drop-in. Existing or manual installations can opt in by setting the
same environment variable on the runtime service. An opted-in host reclaims
disk only when a create passes other admission checks and needs disk capacity,
including its local retained-disk limit. It chooses the smallest sufficient set
of eligible disks, starting with the earliest finish time across expired and
crash-stopped sandboxes. Historical crash-stop records without a finish
timestamp use their creation time for ordering. Console records their deletion
without generating a stop time. All users and workloads for an account on
the same host share this pool. Running, protected and standalone sandboxes,
and sandboxes with pending mutations or active captures and exports, remain
ineligible.

A finished sandbox's metadata remains visible until deletion. The guest data
API and lease update API require a running sandbox. Customers with hosted
backups can list and restore completed snapshots in the Console even after the
source sandbox is deleted. This starts a new sandbox from the backup store.
When a stop requires on-stop backup, reclaim waits for verified completion,
including after the host restarts or on-stop backup is disabled. If capture fails
or completion cannot be verified, the source disk stays reserved and a customer
can still delete it explicitly. A retained guest disk becomes eligible as soon
as these checks pass.

Pilot forwards terminal sandbox state through inventory reconciliation when it
and Console negotiate reclaim support. The Console uses the finished and deleted
timestamps to write usage and release the reservation. It can apply the same
observation again after interruption or rollback. Placement credits only disk
the host reports as eligible under the negotiated capability.
For a fixed account quota, the Console credits this disk when the host's local
retained-disk limit plus the reservations on other hosts fits the account quota.
Customers can delete finished sandboxes to free space when an account quota
limits admission before host-local reclaim can apply.

Roll out compatible Console and Pilot versions before upgrading the runtime
and node together. Older Console or Pilot versions omit reclaim credit and
reconcile through their legacy inventory path. A runtime that predates this
feature ignores the service environment variable.

The on-demand path is local to the host configuration. The customer-delete
credential is still required for a caller to delete a specific sandbox.


## Drained upgrades

The optional host operations executor upgrades an enrolled runtime after it
has drained. New creates pause. Running sandboxes can finish, and retained or
protected records can still block the upgrade. The executor never deletes
sandboxes or retained records. A Pilot-only upgrade restarts Pilot and leaves
admission open.

An operation can carry `not_before_ms` and `deadline_ms`, both Unix timestamps
in milliseconds. The executor starts work on or after not-before and cancels
if it has yet to begin replacing files at the deadline. With no deadline it
allows 24 hours from the start of the runtime drain. After a cutover begins,
verification or rollback runs to completion. A deadline cancellation reopens
admission. Its result gives the active, retained, and untracked blocker counts
when the runtime and node can report them.

The operation uses locally approved release digests. The runtime bundle must
include its compatibility manifest and support `paperplanes check-state`.
The executor checks disk space for staging and rollback, makes and checks a
SQLite backup with the runtime stopped, then runs the release's migration on
a throwaway copy. Before reopening it checks the running versions, runtime
health, enrolled identity, sandbox ceiling, and Pilot readiness.

Pilot's local admin socket must report `hosted-reconciled` as the fifth line of
its `status` reply after the Console has acknowledged reconciliation for the
current session. Pilots that only report connectivity cannot verify a new
cutover. The existing Pilot inbox protocol also needs support for the optional
timing fields before Console can send them. Guided installs still require
explicit enablement.

The timer resumes unfinished work after a restart. If cutover fails or is
interrupted before verification, the executor restores the previous files and
keeps the live SQLite database if it is healthy and still has the previous
schema. This preserves signer retirements, revocations, spent proofs, leases,
deletion records, and fences written during cutover. For a schema or version
change it can restore the backup if the live database matches the saved
migration rehearsal exactly. If the two differ, it leaves the host fenced for
operator recovery.

The operation's phase is in
`/var/lib/paperplanes-host-ops/status/<id>.json` and outcome details are in
`<id>.result.json` in the same directory. `waiting_for_pilot` means local
verification passed and the timer is waiting for Pilot before reopening.
The new release has 15 minutes to establish Pilot readiness. Reboots keep
the recorded wait and changes to the wall clock have no effect. If the new
release times out, the executor rolls it back. After rollback it keeps the
old versions running and waits for Pilot with admission closed.
`reopen_pending` means the executor is retrying admission reopen. A terminal
result can show `drained` for a later drain or `fenced` for a teardown fence.

### Clear a recovery-required operation

1. Stop `paperplanes-host-ops.timer` and `paperplanes-host-ops.service`. Read
   the operation ID from `/var/lib/paperplanes-host-ops/active.json` and confirm
   its status is `recovery_required`. Keep the matching `work/<id>/` directory,
   status files, live SQLite database and any WAL for investigation.
2. Repair the files and database as a compatible pair while the runtime is
   stopped. Preserve or reconcile every authorization change in the live
   database before starting an older runtime. If that cannot be verified, keep
   the host fenced. After verifying the database's persisted drain and the
   compatible files, remove `/var/lib/paperplanes-host-ops/runtime-offline` if
   present and start the runtime socket, node, and server. Verify runtime
   health, enrollment, sandbox limits, and Pilot reconciliation.
3. Resolve the failed operation in the control plane. Stop `pilot.service`
   before clearing the inbox. If `inbox/request.json` exists, confirm its ID
   matches `active.json`, then move it into `work/<id>/` for the recovery record.
   Move `active.json` into that directory as well and keep the terminal status.
   Start Pilot and the host operations timer. Reopen with a fresh
   `PUT /hosted/v1/drain` mutation only after readiness checks pass and any
   later drain or teardown has been resolved.
