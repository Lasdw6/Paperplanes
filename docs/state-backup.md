# S3 state backup

A state snapshot contains the writable Firecracker root disk and the SQLite
catalog fields needed to identify the source sandbox and recreate it under
its installed profile. The replacement host starts with a fresh runtime
database. Its admin can list snapshots in the same bucket and prefix,
inspect the source IDs, and restore a snapshot into a new sandbox.

## Configuration

Backup is opt-in per host. A node without <code>PP_BACKUP_BUCKET</code>
leaves backup disabled. On a Pilot-managed host, use <code>sudo pilot configure-backup</code>
to set the bucket and policy, then restart the node during maintenance.
Pilot derives the account from the local enrollment. The Console reports
the effective policy and coordinates recovery.

Set these variables in the node service environment, normally in
<code>/etc/paperplanes/node.env</code>, and restart the node during a
maintenance window. Use one prefix per standalone trust boundary or per
source host to make inventory and retention easier to manage.

| Variable | Meaning |
| --- | --- |
| <code>PP_BACKUP_BUCKET</code> | Existing S3 bucket. Setting this enables the feature. |
| <code>PP_BACKUP_PREFIX</code> | Object prefix. Defaults to <code>paperplanes</code>. The runtime appends <code>/v1/</code> for standalone backup and <code>/hosted/&lt;account&gt;/v1/</code> for hosted backup. |
| <code>PP_BACKUP_HOSTED_ACCOUNT</code> | Hosted enrollment account ID. Pilot sets it from the local host configuration. Leave unset for standalone backup. |
| <code>PP_BACKUP_HOST_ID</code> | Host inventory ID for maintenance and standalone registrations. Required for applied cleanup unless supplied with <code>--host-id</code>. Hosted exports and restores use the enrollment host ID. |
| <code>PP_BACKUP_REGION</code> | Signing region. Defaults to <code>AWS_REGION</code> or <code>us-east-1</code>. Use <code>auto</code> for R2. |
| <code>PP_BACKUP_ENDPOINT</code> | Optional S3-compatible endpoint. Custom endpoints use path-style requests. Use HTTPS across networks. |
| <code>PP_BACKUP_SSE</code> | Defaults to <code>aes256</code>, which requests SSE-S3 on every PUT. Use <code>bucket</code> if the provider implements encryption as a bucket property. Verify that bucket's encryption before using this mode. |
| <code>PP_BACKUP_KMS_KEY</code> | Optional KMS key ID or ARN. Writes request SSE-KMS and specify this key. Requires a provider that supports SSE-KMS. |
| <code>PP_BACKUP_MIB_PER_SECOND</code> | Export target in MiB/s. Defaults to 16. The node applies a lower ceiling when the disk budget requires it. |
| <code>PP_BACKUP_RESTORE_MIB_PER_SECOND</code> | Restore target in MiB/s. Defaults to 64. The node caps this at one quarter of its sustained disk budget, including lower configured physical limits. |
| <code>PP_BACKUP_FULL_VERIFY_SECONDS</code> | Age of a sandbox's last full scan at which its next export scans the disk again. Defaults to 3600 seconds. Zero makes every export a full scan. |
| <code>PP_BACKUP_INTERVAL_SECONDS</code> | Minimum interval between scheduled attempts for each sandbox. Defaults to 300 seconds. Zero disables scheduling. To turn automatic backups off, also set <code>PP_BACKUP_ON_PAUSE</code> and <code>PP_BACKUP_ON_STOP</code> to false. Then sleeping sandboxes are not backed up either, and an expired sandbox gets no last backup. A backup that someone asks for still works. The scheduler checks every five seconds and services one eligible sandbox per check. |
| <code>PP_BACKUP_COORDINATION_STALE_SECONDS</code> | Positive age in seconds at which a transfer or GC registration degrades backup health. Defaults to 21600 (six hours), three times the two-hour export I/O deadline, allowing headroom for slow storage and maintenance. |
| <code>PP_BACKUP_ON_PAUSE</code> | Defaults to true on sandboxes with a supported pause operation. |
| <code>PP_BACKUP_ON_STOP</code> | Defaults to true. Attempts a best-effort capture before explicit deletion and captures after hosted lease expiry when the retained disk is available. Explicit customer deletion ends retention protection for the sandbox's snapshots. |
| <code>PP_BACKUP_SLEEP_COPIES</code> | Defaults to false. Copies hosted sandboxes that sleep for five minutes to the bucket, with their memory. See [Copies of sleeping sandboxes](#copies-of-sleeping-sandboxes). |
| <code>PP_BACKUP_SLEEP_RELEASE</code> | Defaults to false. Needs <code>PP_BACKUP_SLEEP_COPIES</code>. Lets a finished copy replace the files on the server, so that the sandbox wakes from the bucket. See [Waking from the bucket](#waking-from-the-bucket). |

The node uses the AWS SDK's default credential chain, including instance
roles, shared profiles, and environment credentials. The API server and
guest need no bucket credentials. Give the node <code>s3:ListBucket</code>
for the backup prefix and <code>s3:GetObject</code> and
<code>s3:PutObject</code> for its objects. SSE-KMS also needs permission to
generate data keys and decrypt. Use a separate maintenance credential with
<code>s3:DeleteObject</code> for retention. Bucket access grants access to
guest files and sandbox metadata. Keep the bucket private and grant write
access only to trusted nodes and operators.

For R2, use the account's S3 endpoint and <code>PP_BACKUP_SSE=bucket</code>.
R2 encrypts stored objects automatically. For MinIO, configure a MinIO KMS
to accept SSE-S3 requests from the default mode.
[R2 S3 compatibility](https://developers.cloudflare.com/r2/api/s3/api/) ·
[MinIO server-side encryption](https://github.com/minio/minio/blob/master/docs/kms/README.md)

## Hosted recovery

Install the same bucket, prefix, region, compatible profile revision, and
guest assets on the replacement host. Register it under the same Console
account. Open the original sandbox's **State snapshots** in Fleet, select
the replacement host, and choose a committed snapshot. Restore creates a
new sandbox with a fresh ID and lease. The original host may be offline.

Each account has a separate manifest, chunk, and coordination namespace.
The sandbox ID further scopes manifest inventory within that account.
Restrict the node's S3 permissions to the account's namespace and ListBucket
prefix. The management listener derives the namespace from the trusted
local enrollment and rejects requests addressed to another account or host.

## Standalone export and restore

Use an admin token on a standalone runtime. The
[OpenAPI contract](../contracts/runtime-api/v0/openapi.yaml) describes the
responses and error codes.

The node resumes a VM left paused by an interrupted backup when it reattaches
to it. If the VM stays paused while its catalog entry says it is running,
`/v0/healthz` reports `recovery.degraded` and counts it in
`recovery.unexpected_paused_sandboxes`. A cataloged user pause is preserved.

| Request | Result |
| --- | --- |
| <code>POST /v0/sandboxes/{sandbox_id}/snapshots</code> | Returns HTTP 202 and a snapshot ID after the disk capture. Upload continues in the background. |
| <code>GET /v0/snapshots/{snapshot_id}</code> | Returns capture time, source metadata, and <code>pending</code>, <code>complete</code>, or <code>failed</code>. A complete snapshot reports new chunk bytes uploaded. |
| <code>GET /v0/snapshots?cursor=…</code> | Lists committed snapshot IDs. Pass the returned cursor for the next page. Omit the cursor for the first page. |
| <code>POST /v0/snapshots/{snapshot_id}/restore</code> | Verifies and stages the disk, cold boots it, and returns HTTP 201 with a new sandbox ID and the source labels. The call can take up to 30 minutes. |

Wait for <code>complete</code> before relying on a backup. A replacement
host needs the same prefix and a compatible workload profile, kernel, and
guest assets. Use the same profile definition and image release when
possible. A shared-root snapshot requires the exact immutable base digest.
Install that base image through the usual runtime asset configuration before
restoring. The runtime checks the guest profile, disk size, and required
base digest before booting any VM. Restore uses the normal admission limits.
Each successful restore allocates a new sandbox. Keep its request open
through completion and check the sandbox inventory if a response is lost.

## Guarantees and limits

- Export uses a reflink on the sandbox volume, such as on the recommended
  XFS configuration. The node briefly pauses a running VM for the
  reflink and verifies that it resumed before contacting S3. If bounded
  resume retries cannot confirm a running VM, capture fails and
  <code>/v0/healthz</code> reports degraded backup recovery while that VM
  remains affected. Retrying capture attempts to resume the affected VM
  before taking a new snapshot. A filesystem without working reflinks
  returns a capture failure. Snapshot capture is crash
  consistent. Flush guest writes and quiesce databases where application
  consistency is required. Guest processes, RAM, and network connections
  are recreated on boot.
- Writable disks up to 64 GiB are supported. Legacy sandboxes export their
  full writable root image. Sandboxes with a shared read-only base export
  their writable overlay. The runtime currently has a single writable
  guest drive. Remote mounts and separately managed data volumes require
  their own backup.
- Sparse or zero regions are represented as holes. Nonzero chunks are
  addressed by SHA-256 and shared across snapshots in the same prefix.
  On reflink XFS, the node compares the new capture's extent map with the
  retained capture for the last committed manifest. It reuses a chunk hash
  only when the corresponding bytes map to holes in both files or to the
  same shared blocks on the same XFS data device. Both captures hold their
  blocks while the running VM writes to its own disk. Changed or uncertain
  ranges are read and hashed in 4 MiB chunks. This uses Firecracker's
  existing file-backed disk capture and covers in-place writes and hole
  changes without relying on guest instrumentation or file timestamps.
- The node keeps at most 64 private captures totaling up to 64 GiB of
  logical disk size. They use space on the sandbox volume while their
  blocks are retained. Captures expire after an hour without reuse and
  are lost on restart. The next export uses a full scan when the previous
  capture or manifest is unavailable, the layout changed, or filesystem
  mappings cannot be compared. The node also rereads and rehashes the
  disk periodically. If that scan disagrees with a hash the extent
  comparison would have reused, the node publishes the scanned result,
  degrades backup health, and disables reuse until restart. [Linux FIEMAP interface](https://docs.kernel.org/filesystems/fiemap.html)
- The runtime publishes an immutable manifest after all required chunk
  writes complete. It checks the previous manifest while its transfer
  registration protects referenced chunks from Paperplanes garbage
  collection. A full scan rehashes the local capture and checks object
  presence and length. A replacement host verifies each downloaded
  chunk's length and SHA-256 before passing the staged disk to Firecracker.
- The manifest carries the source catalog row and guest profile reference.
  This is sufficient to discover and recover a sandbox from an empty
  SQLite database. Host configuration, token files, hosted leases, and
  idempotency history require separate recovery provisioning.
- One export or restore at a time per node limits competing disk and network
  work. Exports are paced to at most one sixteenth of the configured sustained
  disk ceiling, including lower physical limits. Restore uses its own
  aggregate rate for download starts and disk writes, with up to four 4 MiB
  downloads in flight and one disk writer. Both operations use idle Linux
  I/O priority where supported and spend no launch burst credits. Throughput
  may be lower than the target due to object-store latency or disk flushes.
  Cold boot then uses the normal sandbox I/O policy.
- Scheduled backups defer while the upload worker is busy. Watch
  <code>recovery.backup</code> and <code>recovery.degraded</code> in
  <code>/v0/healthz</code> for failures. Pending and failed exports are local
  and temporary. The last committed snapshot determines the recoverable point.
- With automatic backups off, the status in <code>recovery.backup</code> is
  <code>off</code>, and the server counts as healthy. It becomes <code>failed</code> and
  degrades the server if a backup or restore that someone asked for fails, if the
  storage does not take a copy of a sleeping sandbox or give it back, or if the storage
  cannot be read. It is <code>off</code> again after the next success. For a sleeping
  sandbox, that is its own next success, or when it runs again or is gone.

| Teardown | Final backup and disk behavior |
| --- | --- |
| Customer delete | The delete does not wait for the upload. The server copies the disk first and keeps that copy until the backup is stored, also over a restart. It tries again after 1 to 10 minutes, or when an unfinished cleanup that the backup waits for has ended. Backups and restores of other sandboxes go first. Backup health shows these as <code>final_backups_waiting</code>. If the disk cannot be copied, or if that would leave less room than one more sandbox with a 4 GiB disk needs, the delete goes on without a backup. The list of backups then shows a failed one, and backup health counts it in <code>final_backups_lost</code> for seven days. If policy or a capture result is unavailable, the runtime warns and asks the node to delete. A capture that still reads the disk makes the node return a retryable error. For an expired sandbox, the runtime can wait up to 30 seconds for an existing upload. A staged upload can finish after deletion. The runtime checks object storage before trusting a completion reported by the node's local index. |
| Hosted stop, lease or lifetime expiry | The node stops the VM on time. The runtime keeps undecided disks until the first sweep that can read backup policy. If stop backups are off at that sweep, nothing is owed. An already recorded final backup stays owed until upload is confirmed. A busy worker can be retried on the next sweep. A failed or unconfirmed attempt increases the retry delay up to five minutes. Success or a policy change resets the delay. |
| Failed create | Cleans up the unpublished sandbox. No final backup is required. |
| Drain and upgrade | Retains admission fences. During the cutover hold, an expired sleeper stays parked and automatic disk cleanup waits. The runtime records the undecided disk for the sweep after the hold. |

### Last backups that are not stored yet

If the backup storage cannot be reached, the disks of deleted sandboxes stay on the
server. A server is not empty while it has some, so it cannot be given back. They
are listed as <code>final_backup_waiting</code>, with their number. To see them on the
server, run:

```bash
sudo paperplanes final-backups
```

Fix the access to the storage, and the server stores them by itself. If nobody needs
them any more, give up one or all of them:

```bash
sudo paperplanes final-backups --give-up SANDBOX_ID
sudo paperplanes final-backups --give-up all
```

**This deletes the last state of those sandboxes for good.** They are then shown as
failed with <code>given_up</code> and counted in <code>final_backups_lost</code>. Backups
that were stored before stay. If backups are turned off on the server, only
<code>all</code> works and the loss is written to the log only.

The command also names the sandboxes whose last backup was lost or given up in the last
seven days.

<code>POST /hosted/v1/final-backups</code> on the local management API, with
<code>account_id</code> and <code>host_id</code>, only shows what belongs to them:
<code>waiting</code>, <code>sandbox_ids</code> and <code>lost_sandbox_ids</code>. It needs
backups to be on.

If the account of the backup storage has changed, a last backup of the old account is not
uploaded. Its disk stays on the server, and the command still shows it.

After an upgrade, hosts with automatic disk release enabled continue to
process their existing retained disks. With disk release off, recorded
final-backup obligations still retry. Legacy capture receipts are picked up
only when stop backups are enabled. With both options off, an older live
export does not cause a new final capture.

An object-store outage does not prevent the VM from stopping. An owed backup
can retry when the store recovers.

### Restore and object-store outages

The node verifies the complete writable disk before boot. A missing or
corrupt chunk fails the restore and the node discards the staged disk. After
boot, the sandbox can continue through an object-store outage.

Booting before the disk is local would require a block backend that can
verify the full chunk before serving any read from it. A writable
overlay or equivalent allocation map would keep backfill from
overwriting guest writes. The backend would need to pin the manifest's
chunks against garbage collection through backfill, and bound retries
before returning a guest I/O error on a cache miss during an outage.
Staging the entire disk before boot keeps guest I/O independent of S3
availability by the time the restore API returns.
[Local export and restore measurements](benchmarks/2026-12-12-state-backup/README.md)

Scheduled and lifecycle backups reuse a completed snapshot when its disk
contents and restore metadata match. The node records the check locally,
and snapshot detail reports <code>checked_at_ms</code> separately from
<code>captured_at_ms</code>. A check on an unchanged disk writes nothing to
S3. After a restart or loss of the private reflink, the node compares the
captured contents against the committed chunk digests. A missing check
record or an unavailable manifest takes the normal export path. Explicit
capture requests and the last backup of a deleted sandbox still publish a
new snapshot ID.

The periodic scheduler selects running disks and standalone paused disks
that still need a check after pausing. Pausing records the pending check
even when pause-triggered backups are disabled or storage is busy. A
completed check clears it. When full verification is due, an unchanged
disk check also verifies the length and presence of the stored chunks.

## Hosted backup self-test

Call <code>POST /hosted/v1/backup-self-test</code> with the local node
credential on the node socket, or with the lifecycle credential on the
private hosted management listener. The runtime advertises
<code>backup_self_test</code> in its hosted features response. The test uses
a one-MiB file-backed sandbox to verify manifest publication, chunk reads
and restored contents. It uses no VM slot or customer usage records.

One test can run per host ID. A short S3 lease returns <code>busy</code>
to concurrent checks for that host. The test overwrites a fixed manifest
and chunk under <code>hosted/&lt;account&gt;/v1/self-test/&lt;host&gt;/</code>
and checks that their contents came from the current run. The node needs only list,
read and write permissions. Daily cleanup removes diagnostic objects older
than one day, including abandoned tests from older runtimes. It reports
them separately from customer snapshots and chunks. Diagnostic objects are
excluded from the cleanup safety thresholds. On versioned buckets, the
bucket lifecycle policy expires noncurrent versions.

## Retention

Run garbage collection from a maintenance machine with the same bucket
configuration. The default command previews the work and uses a 7-day
retention period. Set <code>PP_BACKUP_RETENTION_DAYS</code> or pass
<code>--retain-days</code> to change it. For hosted storage, set the same
<code>PP_BACKUP_HOSTED_ACCOUNT</code> on the maintenance machine. Retention validates
all manifests before deleting eligible expired manifests and unreferenced
chunks older than 24 hours. Cleanup protects the latest completed snapshot
of each generation unless the shared prefix records retirement. A hosted
delete durably queues a marker covering that generation and every earlier
generation of the same sandbox. The marker never covers a later generation.
The deletion grace period starts at the marker's storage timestamp and
lasts for the configured retention period. For a confirmed standalone
deletion, run <code>paperplanes backup-mark-deleted --sandbox-id ID --host-id HOST</code>
with the standalone bucket configuration. Expiry is recorded only after
the disk has been reclaimed. The
last snapshot of that generation stays protected for a full retention
period from the later of its lease expiry and the storage service's marker
timestamp. A backup published at or after the marker invalidates that expiry
evidence. Cleanup uses the storage service's clock to judge age and its
publication timestamps to identify the newest snapshot. If publication
and capture time identify different newest snapshots, it keeps both.
The runtime retries retirement delivery after failures, including after a
restart. Missing retirement evidence keeps the snapshot.

A hosted restore pins its exact source snapshot before releasing its
transfer registration. That snapshot stays eligible for restore even if
its source sandbox is deleted. Deleting the restored sandbox's generation
releases the pin. So does a placement that failed for good. An interrupted restore can
leave a conservative pin. If the node restarts after a crash, or the server after a reboot,
the node ends the transfer registrations of its earlier process by itself after 15 minutes.
After a reboot it only does so for registrations under the enrollment host ID of this
server, and if the hardware ID of the server and <code>/etc/machine-id</code> are also the
same. So a copy of a virtual machine that is enrolled as another server never ends the
transfers of the original. Never run two copies with the same enrollment. On a server without
an enrollment, or if the hardware has no usable ID, clear them by hand after a reboot.
Restores that predate pinning have no recorded source pin.

The generation is S3 user metadata on the manifest object. Missing metadata
means generation 1. The manifest body, chunk layout and coordination
exclusion are compatible with earlier runtimes. Run cleanup only after
upgrading all servers sharing the backup bucket and the maintenance binary.
An earlier cleanup binary can delete protected snapshots. An earlier server
can lose registration ownership or omit a restore source pin.

The preview can run during transfers and writes JSON to standard output.
It includes the exact object keys, ETags, sizes and modification times,
totals per reason (<code>retention_schedule</code>, <code>deleted</code>,
<code>expired</code>), and the current registration holders. Save that
JSON for apply. Apply rechecks eligibility against the current inventory
and deletes only object versions listed in the preview. Reapplying the
same file skips objects already removed or that have become ineligible.
The coordination record keeps recent verified retirement proofs so a
replayed preview can still explain an orphan chunk after an earlier batch
removed its retired manifest.

Exports and restores register in <code>coordination.json</code> at the
root of the prefix. If the registration write loses its reply, the
runtime checks for the same holder and retries only the same conditional
write while that version is current. Cleanup reads the inventory without
the lock, then uses the coordination revision to verify that the
inventory is still current when it acquires the lock. A transfer records its confirmed
publications or marker changes in a bounded history in the same
conditional write that removes its registration. A publication protects its
referenced chunks. A restore pin protects its source manifest and chunks.
These protections only remove entries from the approved delete set.
New hosted deletion markers can make more objects eligible for a fresh
preview. Each delete uses its approved ETag.

Cleanup rescans without the lock when another cleaner changes the
inventory, a manifest disappears or changes during a scan, or the
history has a gap. Older writers, unknown changes, and history overflow
create gaps. Removing a deletion marker, refreshing a standalone
marker, or fencing a registration also invalidates the history. A
publication that cancels a retirement can protect earlier snapshots or
pins, so cleanup rescans. An expiry marker also needs a rescan if the
plan already relied on expiry for that placement.

Cleanup releases the lock between batches to give exports and restores
a chance to register. If transfers keep arriving while cleanup waits, a
short coordination flag lets the transfers already registered finish
before the next cleanup batch. Backup uploads retry a busy registration
with jitter. Use <code>--lock-seconds</code> to change the 60-second batch
window or <code>--max-run-seconds</code> to change the 30-minute total
apply window.

A preview lists up to 65,536 eligible object versions. Each manifest is
included with the chunks that lose their final reference in that run.
Cleanup saves the verified explanations for that run before deleting
manifests and deletes chunks only after the relevant manifest deletes
are acknowledged. If the explanation list or the object cap would be
exceeded, the preview takes fewer manifest groups. Old unreferenced
chunks have a separate cap of 8,192 in each preview. Chunks approved
with a retiring manifest or recorded in the cleanup journal stay
eligible when that manifest has been removed. The 24-hour orphan grace
period still applies.

Cleanup duration depends on listing latency, the number of keys in the
prefix, and the number of object versions the preview approves. In the
local million-key test, two rounds cleared 700 snapshots and 20,793
chunks in about 6 minutes and 21 seconds, including both previews.
Both rounds fit within one 30-minute window when the manager generates
a fresh preview after the first round. The fixture ages one snapshot and 18 distinct chunks per sandbox per
day, so 50 sandboxes add 50 snapshots and 900 chunks per modeled day.
Most keys in that fixture are recent chunks.

For a busier planning example, assume each five-minute attempt publishes
a snapshot that eventually releases four unique chunks. In steady
state that means 1,440 expired objects per sandbox per day. One preview
per day can cover at most 45 sandboxes at that churn because of the
65,536-object cap. A manager that generates fresh previews can spend
the rest of its window on additional rounds.

The following estimates use a 30-minute window including previews,
about 161 seconds for two inventory listings of one million keys,
and 50 ms manifest-read and delete latency. Eight concurrent deletes
give a modeled rate of 160 deletes per second during requests, or about
135 per second for full batches after the 150 ms transfer windows.
Inventory time is counted separately. The model keeps 294 manifests per
sandbox after steady cleanup and scales listing time for inventories
above one million keys. The outage
projection starts from 14 missed days of five-minute publications plus
the first recovery day's arrivals.

| Sandboxes | Objects expiring per day | Steady cleanup time | Objects cleared on the first recovery day |
| --- | --- | --- | --- |
| 50 | 72,000 | About 19 minutes | About 23,000 |
| 100 | 144,000 | About 40 minutes | 0, because the scans exceed the window |

With those inputs, the model keeps pace at up to 86 sandboxes in steady
state and starts reducing a 14-day backlog at up to 41. The inventory
scans are the main catch-up cost. Use measured publication churn,
inventory size, and storage latency when sizing a production window.

Both preview and apply report <code>more_remaining</code>. After a
successful apply with <code>more_remaining: true</code>, generate and
apply a fresh preview. The apply result can also report remaining work
when its time limit expires. Resolve any reported safety stop before
continuing.

Apply keeps the latest snapshot of each live sandbox generation outside
the deletion set. Apply stops before its first delete if unexplained
removals account for more than half of stored snapshots or bytes. Old
unreferenced chunks are excluded from that calculation. Retirement
records can explain scheduled removal. For a first run, setting
<code>PP_BACKUP_RETENTION_DAYS</code> to the manager's configured retention
days establishes that policy. Add <code>PP_BACKUP_TIERED_RETENTION=1</code>
to establish the tiered schedule, which also makes it the default for
previews. Other first-run policies count live snapshot removals toward the
snapshot threshold. After the first apply, only an approved change can
shorten the policy or enable tiers.
The approved policy is stored in <code>maintenance/cleanup-policy.json</code>
under the backup prefix. A shorter policy, enabling tiers after an
earlier apply, or a missing policy with evidence of prior cleanup
returns <code>retention_policy_changed</code> with exit status 3. Approve that change
or a percentage exception by passing <code>--override-preview-digest</code>
with the SHA-256 of the exact preview. The protection for the latest live
snapshot still applies. If supplied, retention flags on <code>--apply</code> must match
the preview.
Apply prints JSON with the deleted, skipped and remaining totals, the
outcome and a stable reason code. Oversized previews report
<code>preview_too_large</code> and digest mismatches report
<code>preview_digest_mismatch</code>, both with exit status 2. If later
batches detect a safety issue, the report includes deletes from prior
batches. Exit status 3 indicates a safety stop, 4 indicates a blocked
lock at the deadline, and 5 indicates the total time limit.
<code>inventory_scan_timeout</code> identifies a run that spent its
remaining time checking the inventory. A blocked result identifies the
registrations observed at the lock deadline. On
Ctrl-C or SIGTERM, apply finishes the in-flight deletes, releases the batch
lock and reports exit status 6. If forced termination leaves an
unconfirmed lock, use the fenced recovery procedure below before replaying
the preview.

### Copies of sleeping sandboxes

A bucket can also hold copies of sleeping sandboxes, in
<code>sleep/&lt;sandbox&gt;/&lt;generation&gt;/&lt;copy&gt;/</code>. Servers make
them only with <code>PP_BACKUP_SLEEP_COPIES=true</code>. Before its first copy, a
server sets <code>sleep_copies</code> in <code>coordination.json</code>. Without it,
cleanup neither lists this folder nor reports it.

The server keeps its own files and wakes sandboxes from them, unless you also turn on
[waking from the bucket](#waking-from-the-bucket). A copy uses at most the restore
rate, pauses while a backup or restore runs, and ends when the sandbox wakes. Failed
copies are in the log and are tried again. Backup health shows <code>failed</code>
until the copy succeeds, or the sandbox runs again or is gone. If a sandbox could not be
copied for 15 minutes for any reason, the log has one warning that says why, and backup
health counts the sandbox in <code>sleepers_not_copied</code>. If you
turn copies off later, the server makes no new ones. Each sandbox's last copy stays in
the bucket until that sandbox runs again, is deleted or expires. Saved memory can contain passwords and
keys, and anyone who can read the bucket can read it.

**Before you turn this on,** give the cleanup role the rights on
<code>sleep/</code> below. Cleanup stops and removes nothing, backups included, if
the bucket has copies that it may not list or read. The log names the missing
rights.

A copy can be the only one of a sandbox, so its age alone is never a reason
to remove it:

| Copy | Cleanup |
| --- | --- |
| The sandbox ran again, or has a finished copy of a later sleep | Removed at the next run |
| <code>released.json</code> without both <code>claim.json</code> and <code>used.json</code> | Kept, whatever the other files say, until the sandbox is deleted or expires |
| The sandbox was deleted | Removed at the next run |
| The sandbox expired | Memory is removed at the next run, the record after the retention period |
| The sandbox expired on a server with backups off | Removed at the next run |
| No <code>record.json</code>, and nothing was added for 24 hours | Removed. A server gives up a copy after six hours and starts a new one |
| Any other copy | Kept |

A kept record also protects its disk blocks in <code>chunks/</code>. They become
unreferenced when the record is gone, so a later run removes them. Copies are not
backups: no list of backups has them, and nobody can restore from them. They do not
count toward the limits on removing more than half of the backups. A file with an
unknown name, version, or field stops the whole run before it removes anything.
Totals have a <code>sleep_objects</code> field only if there are copies.

### Waking from the bucket

With <code>PP_BACKUP_SLEEP_RELEASE=true</code>, a finished copy becomes the only one
that counts. The server first checks the SHA-256 of every file of the copy in the
bucket. From then on the sandbox wakes only from the bucket.

After that, the server looks up every file of the copy once more and removes its own
disk and memory files of the sandbox. Only when they are gone does it count their space
as free for other sandboxes. If a file is missing in the bucket or the bucket does not
answer, the server keeps its files and tries again later. It removes them as soon as the
copy counts, not only when it needs the space.

A sandbox in the bucket does not count toward <code>retained_disk_limit_mib</code>. It
counts again before a wake downloads anything. If the limit has no room for it by then,
the wake fails like on a full server, and the sandbox stays asleep. Delete a sandbox or
raise the limit, then wake it again. After a wake that failed, it can take a few seconds
until the sandbox no longer counts.

A wake goes in this order:

1. The server reserves disk space for the whole sandbox. Without enough space the wake
   fails and nothing changes.
2. It claims the copy with a file that can be created only once. So two servers can
   never wake the same sandbox.
3. It downloads the disk and the memory into new files and checks every part.
4. Only then are the new files used, and the sandbox starts.

A server that stops at any point repeats the wake with its own claim. Until the
download is done, a wake answers that the sandbox is busy. After that:

| Problem | What happens |
| --- | --- |
| The bucket does not answer | The download waits up to 60 seconds, then the wake fails with 503 <code>backup_unavailable</code>. Nothing is lost. Wake it again |
| Saved memory is missing or damaged | The sandbox starts from its disk. The log says so |
| A part of the disk is missing or damaged | The sandbox does not start. The wake fails with 409 and the log names the part |
| Another server claimed the copy | The wake fails with 409 here |
| The sandbox is deleted or expires | The download ends and its files are removed |

A sandbox in the bucket is still backed up, also when it is deleted or expires. The
backup names the disk blocks that its copy already has there, so nothing is uploaded
and the sandbox is not woken. After a delete, the copy stays until the last backup is
stored or [given up](#last-backups-that-are-not-stored-yet).

A sandbox that stops while it is in the bucket, for example because nobody confirmed it
after a server reboot, cannot start again from the disk of its server. It stays stopped.
Restore its last backup instead.

Keep the bucket settings of a server for as long as it has sandboxes there. If you turn
this or the copies off, sandboxes that are already in the bucket still wake from it, and
no others are moved. Do not install an older version while sandboxes are in the bucket: it does
not know that their files on the server are out of date or removed.

An older cleanup could remove disk blocks that only sleeping sandboxes need. Before you
turn on the copies, ask the program that runs <code>backup-gc</code> what it knows:

~~~sh
paperplanes version --sleep-storage
~~~

It must print <code>1</code> or a higher number. A version that refuses the option is too
old and must not clean up this bucket.

Use an S3-compatible endpoint that implements conditional PUT and DELETE
atomically. Keep current-key object lifecycle rules disabled and upgrade
every server and maintenance binary sharing the bucket before applying
cleanup. If a conditional write or lock release cannot be confirmed, the
runtime reports that state and preserves the registration for fenced
recovery. Backup health also reports an overdue cleanup registration
based on the storage clock, even if storage refused the health update.

~~~sh
paperplanes backup-gc --retain-days 7 > backup-preview.json
paperplanes backup-gc --apply --preview backup-preview.json --host-id maintenance-1
~~~

Grant <code>s3:ListBucket</code> on the backup bucket, with an
<code>s3:prefix</code> condition that covers the full keys inside the
account's backup prefix, including the four control objects below.
Grant <code>s3:GetObject</code> on those controls and on every object the
cleaner can delete. S3 requires <code>GetObject</code> authorization for
conditional deletes with <code>If-Match</code> and for <code>HeadObject</code>.
The cleanup role can read backup contents inside the customer's backup
namespace.

| Control object | Mutation actions |
| --- | --- |
| <code>coordination.json</code> | <code>s3:PutObject</code> |
| <code>maintenance/cleanup-started</code> | <code>s3:PutObject</code> |
| <code>maintenance/cleanup-policy.json</code> | <code>s3:PutObject</code> |
| <code>maintenance/cleanup-chunks-v1.json</code> | <code>s3:PutObject</code>, <code>s3:DeleteObject</code> |

Grant <code>s3:GetObject</code> and <code>s3:DeleteObject</code> on eligible state data in
<code>manifests/</code> and <code>chunks/</code>, and in <code>sleep/</code> if
servers keep sleeping sandboxes there. For each host using
backup self-test, also grant <code>s3:GetObject</code> and <code>s3:DeleteObject</code> on
<code>self-test/&lt;host-id&gt;/manifest.json</code>,
<code>self-test/&lt;host-id&gt;/chunk</code>, and
<code>self-test/&lt;host-id&gt;/lease</code>. Cleanup uses a local manifest
cache and the four fixed S3 control objects. It ignores other diagnostic
names and nested self-test attempt directories.

If transfers repeatedly change the inventory, cleanup briefly holds back
new transfer registrations while existing transfers finish. The waiting
flag expires automatically. The exclusive batch then reuses cached
manifest versions and relists before deleting. Run maintenance from the
runtime data directory or set <code>PP_BACKUP_DATA_DIR</code> to that
directory. Maintenance removes abandoned manifest caches on its next run.

Pass <code>--tiered-retention</code> to preview a schedule that keeps
every snapshot for two hours, the latest snapshot in each UTC hour
through 24 hours, and the latest snapshot on each UTC day through the
retention limit. Sampling is per sandbox and generation. The latest
live snapshot and pinned restore sources stay protected.

Registrations have no automatic expiry. A crashed transfer or an
unacknowledged manifest write can leave a registration that blocks GC.
Other exports and restores can still run. If GC itself loses its delete
acknowledgement or crashes, its registration blocks transfers as well.
Each backup-enabled node reads the coordination record at startup and
once a minute, even with scheduled exports disabled. In
<code>/v0/healthz</code>, <code>recovery.backup.coordination</code> shows
the oldest registration's holder, owner and age at the last probe, and whether
GC is blocking transfers. A registration at or above the configured age
threshold degrades backup health. Older records that contain only a
holder ID display a null age and degrade health immediately. A failed
read reports <code>recovery.backup.coordination_error</code> and also
degrades backup health. A successful probe clears this coordination
failure once the record is healthy again.

To clear an individual registration from the same machine and boot, use
the local command with the holder UUID. Add <code>--cleanup</code> for
exclusive GC. The command checks the PID namespace, PID and process start
time, waits 15 minutes after observing the exit, then rechecks the process
and the registration before clearing.

~~~sh
paperplanes backup-clear-local-registration b23c11de-8af5-4bf6-be64-93fad95e39c3 --cleanup
~~~

For a stopped or terminated host or an ended boot, use a trusted fencing
authority's signed receipt and the maintenance credential. The authority
verifies that the exact recorded host is stopped or terminated, or that
the same host now has a different boot ID. Record that observation time,
wait at least 15 minutes, then record the end of the wait and issue the
signed receipt. Keep a stopped host stopped through clearance. S3 does
not guarantee that an unacknowledged PUT or DELETE has settled within
15 minutes. The wait is an operational precaution.

The last deletes of a cleanup can still arrive after its registration was
cleared. Cleanup therefore lists the files of each batch in
<code>coordination.json</code> before it deletes them, and the list stays if the
cleanup did not finish. Until it is gone, a backup that needs a disk block on it
fails with <code>unfinished_cleanup</code> and is tried again on schedule. All
other backups and every restore go on. Backup health shows the number of such
cleanups as <code>unfinished_cleanups</code>.

Nobody has to clear any of this by hand. Every delete is signed with the time at
which S3 answered just before the cleanup took its lock, and S3 refuses a request that
was signed more than 15 minutes ago. Every server checks this once a minute by reading
<code>coordination.json</code> with the same old signing time. Only if S3 refuses that as
too old does the server do the following:

- It clears the registration of a cleanup that took its lock more than 30 minutes
  ago. A cleanup never holds its lock for longer than 10 minutes, and one that was
  paused can no longer delete anything.
- It removes a list after 24 hours. Backup health shows that time as
  <code>deletes_settle_at_ms</code>.

If a cleanup stops in the middle, backups therefore wait for 30 minutes at most, and
those that need one of its blocks for about a day. With eight lists, cleanup
stops with <code>too_many_unfinished_cleanups</code> until the first of them can go.

Amazon S3 documents the limit of 15 minutes. If another S3-compatible store accepts
old requests, the registration and the lists stay and the server log says so. The
registration of an older version, which did not list its files, also stays. Clear
such a registration as described above.

Install the raw 32-byte Ed25519 public key in the root-owned regular file
<code>/etc/paperplanes/backup-fence.pub</code> with no group or world write
permission. Supply the original JSON and its raw 64-byte detached signature.

~~~sh
paperplanes backup-clear-registration --evidence evidence.json --signature evidence.sig
~~~

The receipt can be valid for at most five minutes after issue. Use
<code>cleanup: true</code> for exclusive GC and <code>cleanup: false</code>
for a transfer. Copy the owner host ID, recorded boot ID and holder from
the preview. Include the exact bucket and full prefix with its trailing
slash. A reboot proof uses <code>{"kind":"boot_ended","current_boot_id":"..."}</code>.
For a terminated instance use <code>{"kind":"terminated"}</code>.

~~~json
{
  "version": 2,
  "bucket": "backup-example",
  "prefix": "paperplanes/hosted/example-account/v1/",
  "holder": "b23c11de-8af5-4bf6-be64-93fad95e39c3",
  "cleanup": true,
  "owner": {"host_id": "host-1", "boot_id": "fe0c87da-3c55-458e-a40a-e417a2610ee5"},
  "reference": "backup-fence-record-42",
  "proof": {"kind": "stopped"},
  "observed_at_ms": 1798328700000,
  "waited_until_ms": 1798329600000,
  "issued_at_ms": 1798329600000,
  "expires_at_ms": 1798329660000
}
~~~

Clearing is conditional on the current registration and removes only the
named holder. If the registration belongs to a node process that is
still running, restart that node first. Then use the exact local exit
proof for the previous process, or a signed receipt if its boot ended.

Do not delete <code>coordination.json</code>. It also holds the lists of files that
unfinished cleanups may still delete. For an entry without trustworthy ownership,
contact Paperplanes.

GC removes current objects. On a versioned bucket, space is freed only
when the bucket lifecycle policy expires the noncurrent versions.


The standalone deletion command checks the local runtime catalog read-only.
Set <code>--database</code> to the server's catalog path if it differs
from <code>paperplanes.sqlite3</code>. The catalog must record the
sandbox as deleted. Use <code>--force</code> only when you have separately
verified deletion of an ID missing from that catalog. A live catalog
entry always blocks the command. Cleanup ignores a standalone marker when
a snapshot was published at or after the marker. Repeating the marking
command refreshes the marker after a confirmed deletion. To undo the marker
for future cleanup, run <code>paperplanes backup-unmark-deleted
--sandbox-id UUID --host-id maintenance-1</code>.