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
until disk release or an authorized delete. The enrollment's `retained_disk_limit_mib` defaults
to 500 GiB and charges the profile's disk size from admission through expiry and
retention until cleanup. A sandbox that sleeps
[in the backup bucket](state-backup.md#waking-from-the-bucket) does not count until it
wakes. Existing hosted sandboxes keep their original
generation and client binding. A server restart preserves direct access when the
node and guest survive. A node restart stops its guests and carries forward the
hosted disks and create outcomes.

### Runtime capabilities

Call `GET /hosted/v1/features` on the private management listener with the
lifecycle credential. The list depends on the server's version and configuration
only. It does not change when a sandbox sleeps or wakes. A 404 from an earlier
runtime indicates no optional capabilities.

| Capability | Meaning |
| --- | --- |
| `sandbox_sleep_wake` | The server reports which sandboxes sleep and accepts wake orders, also with sleep off. |
| `sandbox_sleep_enabled` | Sleep is on: the server also accepts sleep orders and sleep policies. |
| `sandbox_type_sleep` | Sleep is on, and sandbox types can have a sleep policy. |
| `sandbox_sleep_storage` | The server has a backup bucket and can [wake sandboxes from it](state-backup.md#waking-from-the-bucket), also if it no longer moves any there. `power.in_storage` in the capacity report says how many of `asleep` are only there. If it is missing, the number is unknown. |

With sleep off, a sleep order or sleep policy is refused with 409 `sleep_unavailable`.
A wake order is refused with 503 `backup_unavailable` if the backup storage that has the
files of the sandbox does not answer. The sandbox stays asleep, and a later order can work.

### Finished sandbox disks

Guided setup through Pilot enables disk release when
<code>PP_GUIDED_RELEASE_FINISHED_DISKS=1</code> is supplied or enrollment sets
<code>release_finished_disks</code> to true. Existing and manual installations
can set <code>PP_HOSTED_RECLAIM_FINISHED=1</code> in the runtime service.
The runtime releases an expired or stopped sandbox's disk after the node
confirms the sandbox has stopped and any required backup has completed. A
failed scheduled capture also keeps the disk until a retry completes. The
startup sweep waits up to five seconds before admission opens. Maintenance
continues in batches of up to 32 disks, with four workers and a 400 ms
node-call deadline.
The record and metadata stay visible until customer deletion. Customers can
restore completed snapshots after disk release. Guest data and lease updates
require a running sandbox.

With <code>PP_BACKUP_ON_STOP=false</code>, a sandbox with an earlier scheduled export
still gets a stopped capture before its disk is released, unless the schedule and
<code>PP_BACKUP_ON_PAUSE</code> are off too. A sandbox without an outstanding capture can
release its disk without another backup. If the owning
node confirms the disk is missing before a required capture can complete, the
runtime records the loss of the final state and releases the retained disk quota.

### Retiring a server

A server can be closed to new sandboxes, checked and marked for retirement, so
the machine can be removed without losing anything. This is off by default. Set
`PP_HOSTED_ELASTIC=1` in the runtime service to turn it on. Use
`PP_HOSTED_LEASE_DEADLINE`, for example `2027-01-01T18:00:00Z`, if no lease on
the server may end after a certain time.

Closing stops new sandboxes only. Sandboxes already on the server keep working
and can sleep and wake. The runtime then signs a receipt that says the server is
empty, or lists what is still there without naming a sandbox. Retirement needs an
empty receipt and is permanent. The runtime never stops the machine itself.

Turn the switch on after an upgrade has finished, not in the same step. It adds
tables to the runtime database, and a rollback compares that database with the
one from before the upgrade. Turning the switch off later does not remove them. A
closed server stays closed and the lease deadline still applies. Turn the switch
on again to reopen the server.

The [hosted elastic contract](../contracts/runtime-api/hosted-elastic-v1/README.md)
has the requests, the reasons that block retirement and signed examples.

## Drained upgrades

The optional host operations executor upgrades an enrolled runtime after it
has drained. New creates pause while running sandboxes finish. A stopped
hosted sandbox can keep its retained disk through an upgrade when its lease,
quota, ownership, and on-disk archive agree and the release uses the same
runtime state schema and compatible node protocol. Both runtime builds must
support the retained-disk cutover hold. The executor sets the hold while the
services are stopped and clears it after it durably commits the upgrade or
finishes rollback. The recorded final backup can finish after the services
restart and the hold clears. Unresolved leases, protected records,
unidentified archives, and incomplete archive deletion still block. A
Pilot-only upgrade restarts Pilot and leaves admission open.

A retained disk blocks a schema-changing upgrade for as long as it stays on
the host. An unfinished required backup can keep that disk indefinitely, even
if new backups are disabled. Let the final backup finish and enable disk
release. If the old backup bucket is unavailable, configure a working bucket
and restart the runtime and node. The node can capture the retained disk
again and release it once the replacement backup completes. If you delete
the sandbox, its disk is released, and the server keeps a copy until the last backup
is stored or [given up](state-backup.md#last-backups-that-are-not-stored-yet). A completed backup still leaves the disk in
place when disk release is disabled. An upgrade starting from alpha.23 uses alpha.23's executor, so the
hold-aware retained-disk path is available only on a later upgrade.

An operation can carry `not_before_ms` and `deadline_ms`, both Unix timestamps
in milliseconds. The executor starts work on or after not-before and cancels
if it has yet to begin replacing files at the deadline. For protocol 2, the
default is two hours from the scheduled start or, for an immediate job, from
the executor's acceptance. The timer persists that deadline alongside the job
and applies it to Pilot-only and runtime upgrades. An explicit deadline is
used as submitted. Verification or rollback continues after cutover starts.
A deadline cancellation reopens admission once Pilot has reconciled. Its
result gives the active, retained, and untracked blocker counts when available. Blocker
details identify storage or lease records that need attention. A rollback
with a compatible schema preserves the live catalog and its disk-release
state.

The executor requires the requested tag and digest in the host's root-owned
pins or a release statement signed by a key the host already trusts.
Protocol 2 refuses downgrades in either case. A customer passkey approval
binds the exact component, tag and digest. See [Signing releases](host-release-signing.md)
for the publisher workflow. The Console controls what it displays at approval.
The runtime bundle must include its compatibility
manifest and support `paperplanes check-state`.
The executor checks disk space for staging and rollback, makes and checks a
SQLite backup with the runtime stopped, then runs the release's migration on
a throwaway copy. This release migrates the live SQLite database. After a
successful upgrade, the previous runtime cannot open the migrated database
and manual downgrade is unsupported. The installer can still roll back a
failed upgrade using its pre-upgrade backup. Before reopening it checks the running versions, runtime
health, enrolled identity, sandbox ceiling, and Pilot readiness.

Pilot's local admin socket must report `hosted-reconciled` as the fifth line of
its `status` reply after the Console has acknowledged reconciliation for the
current session. Pilots that only report connectivity cannot verify a new
cutover. Enable the executor with a Pilot that supports owner-approved host
operations protocol 2. Pilot verifies a WebAuthn assertion against the
independently installed owner passkey before writing a protocol 2 request
to the inbox. The executor rejects fresh requests from the older unsigned
protocol. It can finish a previously accepted operation from its root-owned
active record. Protocol 2 requests remain bound to the approved account and
host if the machine is re-enrolled before a scheduled cutover. New guided AWS setups install the verified owner passkey and release keys
before enabling the timer. The host advertises signed release support
after setup has enabled the executor.

The timer resumes unfinished work after a restart. A Spot notice blocks a
new cutover and keeps admission drained. If cutover already started, the
executor can finish verification or roll back while the host remains alive.
An EC2 termination ends work on that host. The executor preserves its
recovery journal across a reboot of the same disk. Protocol 2 jobs are stored
in `active-v2.json`. The legacy executable cannot load that record or
accept a protocol 2 inbox request. Cutover and rollback replace the selected runtime and Pilot files.
A signed runtime release can supply a new executor. Its installation starts
after a durable successful receipt and when the host has no active
operation. The current executor checks the replacement before switching it.
An executor update failure leaves the successful runtime result intact and
keeps the previous executor. If an administrator replaces
the executor manually, restore protocol 2 before resuming an active job.
If cutover fails or is interrupted before verification, the executor restores
the previous files and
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
`reopen_pending` means the executor is retrying admission reopen. Each
uncommitted attempt requires reconciliation for the current Pilot session.
If the previous attempt already reopened admission, the executor records the
result without sending another open request. A terminal result can show
`drained` for a later drain or `fenced` for a teardown fence. Blocker counts
are updated during the drain. A queued job can be cancelled until the
executor persists `staging`. Keep terminal status files across upgrades and
recovery because Pilot uses them as receipts for spent operation IDs.

An owner-approved same-host upgrade can carry a committed sleeping sandbox
with its saved memory and writable disk when both installed and candidate
runtimes support the sleep checkpoint hold and the schema, Firecracker
build, CPU, and guest assets remain compatible. The staged runtime verifies
the same checkpoint evidence before the hold is written. Requests that
would wake a held sandbox receive a retryable response. Keep enough lease
and checkpoint time for verification. Expired leases are retired once the
hold is released. If saved memory expires during verification, the upgrade
rolls back and reports the affected sandbox. A host reboot before commit
also rolls back. Hosted wakes then follow the rules for
[a server reboot](sleep-wake.md#after-a-server-reboot). Resolve
an incompatible checkpoint while the runtime is online. A hosted cutover
can interrupt host API service.

### Recover a held sleeper

A reboot during a held cutover rolls back the runtime. The old reader
checks the sandbox, writable disk, and lease. It leaves the old boot ID in
the journal, so Pilot still has to confirm placement before the disk can
start. Changes to the host kernel, CPU microcode, or volume device number
do not by themselves prevent rollback. If automatic recovery needs a retry,
keep the runtime fenced and run the following with the operation ID.

`sudo paperplanes-host-ops --resume-retained-recovery OPERATION`

If a damaged checkpoint prevents restart, keep the node, API and socket
stopped. Read the sandbox ID from the result or the host-operations journal.
In the retained cutover hold file under `/etc/paperplanes`, find that
`sandbox_id` in the `sleepers` map. Its key is the instance ID. Move only
that instance directory on the sandbox filesystem. Rename `jails/firecracker/INSTANCE` to
`jails/firecracker/SANDBOX.held-recovery`, using the logical sandbox ID in
the new name. Preserve the directory and its files. If Firecracker has a
different executable name, use its corresponding jail directory.

Follow the operation-record and service steps below and use
`--clear-retained-hold`. The command verifies every remaining sleeper against the hold. For the
set-aside sleeper, it records what the reader found and uses the hold's
identity, lease, and disk charge. It names the sandbox and directory in
the result and journal. A healthy set-aside checkpoint must be moved back
or explicitly approved with `--allow-healthy-sleeper SANDBOX`. If the reader
reports a storage error, a transition, or an interrupted check, retry when
the reader can finish. If an older installed reader cannot report confirmed
damage, or the current reader still cannot establish it, use the same flag
to explicitly approve quarantine. If the entire instance directory is
missing, use `--missing-sleeper SANDBOX` to record the loss and keep the disk charge pending operator resolution.
On restart, the runtime reports that sandbox as stopped or expired and
keeps its disk charge. Automatic disk release and hosted deletion leave
the quarantine intact. The next upgrade reports it as an explicit
blocker. Preserve or recover the needed disk data, then remove the
quarantine from the instances directory and resolve the sandbox in the
control plane before retrying an upgrade. Keep a copy outside the jail
inventory if the disk is still needed.

### Clear a recovery-required operation

The operation's `<id>.result.json` shows up to three archive blockers and
the number omitted. Read the full list with
`journalctl -u paperplanes-host-ops.service`. If a mount or archive read
fails, the host stays fenced and the timer retries rollback when storage
is readable. Missing, symlinked, or damaged archive records need operator
repair.

After repairing the archive and verifying that its contents match the
drained catalog, resume the original operation with:

```sh
sudo paperplanes-host-ops --resume-retained-recovery OPERATION
```

Use the operation ID from the active record. The command rechecks the
archives and resumes rollback under the existing hold. It keeps the
operation journal and checks Pilot readiness before reopening admission.
Check the result file if verification still fails.

If an archive cannot be repaired and the sandbox owner accepts losing its
final local state, use the manual procedure below.

1. Stop `paperplanes-host-ops.timer`, `paperplanes-host-ops.service`,
   `paperplanes-server.service`, `paperplanes-node.socket`, and
   `paperplanes-node.service`. Read the operation ID from the request inside
   `/var/lib/paperplanes-host-ops/active-v2.json` (or `active.json` for a legacy
   operation) and confirm its status is `recovery_required`. Keep
   `work/<id>/`, the status files, the live SQLite database, and any WAL.
2. Repair the files and database as a compatible pair while the runtime is
   stopped. Preserve or reconcile every authorization change in the live
   database before starting an older runtime. If that cannot be verified,
   keep the host fenced. Verify that the database still records the drain
   and that each archive you are keeping matches the catalog.
3. Find `SANDBOX_DIR` in `/etc/paperplanes/node.env` and confirm its filesystem
   is mounted. Move `$SANDBOX_DIR/retained/<sandbox-id>` into the root-owned
   directory `$SANDBOX_DIR/retained-recovery/<operation-id>/` on the same
   filesystem. Move any corresponding `<sandbox-id>.deleting` and
   `<sandbox-id>.delete.json` entries there as well. Keep the quarantined
   files and the catalog record. Previously completed backups remain
   available. The missing archive blocks the next upgrade until
   finished-disk release clears its catalog charge or the sandbox is deleted.
4. Resolve the failed operation in the control plane and stop
   `pilot.service` before clearing the inbox. If `inbox/request.json`
   exists, confirm its ID matches the active record, then move it into
   `work/<id>/`. Move the active record into that directory and keep the
   terminal status. With the runtime still stopped, run
   `sudo paperplanes-host-ops --clear-retained-hold OPERATION`. The command
   rechecks the archives and lists any remaining blockers before it clears
   the hold.
5. Remove `/var/lib/paperplanes-host-ops/runtime-offline` if present and
   start the runtime socket, node, and server. Start Pilot and the host
   operations timer. Verify runtime health, enrollment, sandbox limits, and
   Pilot reconciliation. Reopen with a fresh `PUT /hosted/v1/drain` mutation
   after readiness checks pass and any later drain or teardown is resolved.
