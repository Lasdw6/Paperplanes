# Hosted placement v1

Use the lifecycle bearer on the runtime management listener. Discover support through `GET /hosted/v1/features`. A runtime that advertises `hosted.placement.v1` returns its current `boot_id` UUID there. The original hosted-v1 create, snapshot restore, and create-status formats still apply.

| Pilot operation | Runtime request | Order type |
| --- | --- | --- |
| `runtime.hosted.place` | `POST /hosted/v1/placements` | `pp-placement-place+jwt` |
| `runtime.hosted.confirm` | `POST /hosted/v1/placements/confirm` | `pp-placement-confirm+jwt` |
| `runtime.hosted.supersede` | `POST /hosted/v1/placements/supersede` | `pp-placement-supersede+jwt` |

## When a server waits for confirmation

`GET /hosted/v1/features?placement=1` adds an object that says whether this server waits for a signed confirmation after each reboot.

`"placement": {"boot_id": "…", "waits_for_confirmation": true}`

The plain request never returns this object, because released Pilots refuse a reply with a field they do not know. If the object is missing from the answer, the runtime is older than 0.1.0-alpha.28. It always waits, but an upgrade can end that, so treat it as `false`.

A server starts with `false`. After a reboot it then keeps its sandboxes without a confirmation, because a control plane that never sent it an order cannot have started them elsewhere. The first valid order changes the answer to `true` for good. An order counts if its signature, issuer, audience, account, host and validity period are accepted, even if it names an earlier boot or a sandbox this server does not have. It is saved before the order is answered. Upgrades, restarts and rollbacks do not undo it. A `place` or `supersede` accepted by an earlier runtime counts as well.

Console must follow these rules. The runtime cannot check them, because the other server may be off.

- Before moving or restoring a sandbox away from a server, see `true` from that server, for its current `boot_id`. This includes a placement that uses `instance_stopped` as its fence. A stopped server can be started again. If it had reported `false`, it would then start its old copy next to the new one.
- To change `false` to `true`, send the server any valid order, such as a `confirm` for one of its sandboxes. Read the answer again before relying on it.
- Without such an answer, use only a fence after which the old disk cannot start again, such as `instance_terminated`.
- Read the answer again whenever a server connects with a new `boot_id`. A server restored from an old disk can report `false` even if it reported `true` before. Send it no traffic until its confirmations or supersede orders have been acknowledged.
- The answer does not name the server's database. After replacing or restoring that database without a reboot, `boot_id` stays the same, so read the answer again then too.

## Orders

The request body contains `signed_order` (compact JWS) and `budget` (the hosted-v1 `Budget` with `remaining_ms` and `deadline_ms`). Use a current, unrevoked enrollment signer from the hosted signer set. The protected header contains `alg: ES256`, `kid`, and the operation's `typ`. The signed payload contains these fields.

- `iss` equals the enrolled bootstrap issuer. `aud` equals `paperplanes-runtime-placement`.
- `iat` and `exp` are integer Unix seconds. An order can be valid for up to 300 seconds. The runtime accepts at most 30 seconds of forward skew on `iat`.
- `target` is the hosted-v1 target with `account_id`, `host_id`, `sandbox_id`, and `generation`. The host and account must match the enrollment receiving the order.
- `boot_id` comes from that host's current features response. `order` contains the operation-specific fields below.

## Place

`order` contains `operation_id`, `profile_id`, `profile_revision`, `predecessor` (a complete hosted-v1 target), `source`, `fence`, `revision_floor`, `lease_expires_at`, `lease_maximum_at`, `metadata`, and optional `binding` (the hosted-v1 `BindingRequest`). Lease timestamps are absolute and use the hosted-v1 format. The destination starts at `revision_floor + 1`. The account and sandbox UUID stay the same and the destination generation is predecessor generation plus one. The destination applies its current profile, lease, admission, disk, and grant policies.

| Source | Accepted fence | Additional checks |
| --- | --- | --- |
| `{"kind":"retained_disk"}` | `{"kind":"local_retained_disk"}` | Same host, stopped catalog record with the same profile and revision, disk still charged, a valid retained lease whose limits are carried forward and no unresolved local jail or lease change. |
| `{"kind":"snapshot","snapshot_id":"…","generation":1}` | One of `instance_stopped`, `instance_terminated`, `runtime_released`, or `owner_destroyed` with `evidence_id` | A committed snapshot for the specified sandbox and predecessor generation on another host, or a verified fallback as described below. The destination must have no live local copy or physical disk collision. The destination verifies the profile and the snapshot's writable disk. |

The control plane attests to cross-host fence evidence in the signed order. Remote stop and evidence collection belong to the control plane. An unreachable server and a pending stop never qualify. The runtime verifies a retained disk locally before starting it. An ambiguous disk or a local collision requires operator resolution.

For recovery from a failed intermediate placement, include the signed optional `fallback` object. Its `latest_confirmed_snapshot_id` must match the selected snapshot. Use `snapshot_release` to identify and fence the generation that produced the snapshot. List every intervening generation through the predecessor, in ascending order, in `superseded` (at most 32). Each entry includes its full target, its release fence, and the actual source ordered for that generation. Encode `started_from` as `{"kind":"snapshot","snapshot_id":"…"}` or `{"kind":"retained_disk"}`. Record the ordered source even when that launch failed before booting. The runtime checks local placement history against the attestation. A fallback may return to the predecessor host after that host verifies local disk absence.

For every same-ID snapshot restore, the runtime checks committed manifests under the backup transfer lock. A newer committed snapshot fails the placement with reason `newer_snapshot:<snapshot-id>`. Console should reconcile that snapshot and issue a fresh successor order with the original sources of all intervening generations. A deadline or storage failure before launch leaves the placement pending for an exact retry. An unreadable manifest that could be newer stops the restore with reason `unreadable_snapshot:<snapshot-id>`. The operator log identifies the object. Console must obtain every required release fence before observing the latest confirmed snapshot.

A capacity rejection before reservation carries no recorded placement effect. Retry the exact order while the lease and signature are valid, or refresh its signed envelope. A positively identified pre-launch storage or host capacity refusal can also be retried under the same generation. An uncertain launch is settled without spawning again.

Place returns the hosted-v1 `CreateOutcome`. The returned attempt has both `attempt_key` and `operation_id` equal to the signed `operation_id`. A ready result contains the original ID, new generation and optional new grant. A grant revoked while restoring stays unusable. For an unconfirmed result, call `POST /hosted/v1/create-status` with the attempt, or resend the same order. Keep every field in `order` and `target` identical. The signature, times on the envelope, boot ID after an observed reboot, and budget may be refreshed. The runtime refuses lower generations and refuses an attempt to change an existing order. A prior durable result may have been overtaken by a later fence, so Pilot must reconcile generation before publishing access.

If the budget ends while the backup is still loading, the attempt fails with `deadline_exceeded` and nothing stays on the server. Repeating the order returns the same answer, so give a large backup enough time: `restore_bytes` of the snapshot says how much has to be loaded. Its `generation` is the number that the order has to name for it as a source. A storage that gives no answer until then counts as slow. An order waits up to a quarter of its budget, and at most a minute, for another load or backup to end. If that is not enough, or a fault of the storage or the server's disk was not over by then, the attempt stays pending, and the same order can come again.

A pending attempt gets a final answer by itself 10 minutes after the time of its last order is over, or when the lease of the order ends, if that is earlier. Allow one more minute. Repeating the order starts the 10 minutes again, asking for its status does not. If the sandbox did start and only the answer got lost, the attempt is `ready`. Otherwise it fails with `interrupted_create`. `released_at` is only there if the node confirmed that no disk and no running copy of it are on the server. It says nothing about the backup storage: what an interrupted load left there, like its registration or the pin of its source, is cleaned up afterwards. If a disk was kept, the sandbox is recorded as stopped. While the node cannot tell, the attempt stays pending and keeps its room.

A `ready` attempt stays `ready` after the sandbox ended, because it did start. Call `get` for the exact target to learn its current state: `expired` and `stopped` are final, and the runtime keeps its record until it is deleted. Once it is deleted, `get` answers 404, and `sandbox.state` in the `ready` answer is `deleted`: nothing of this generation is left on the server.

Revocations and new signer sets never wait for an order to end. If the key that signed an order is revoked or is no longer in the signer set, the order stops. A `supersede` or `confirm` that has not taken effect yet is refused with 403 and changes nothing. One that already took effect still ends. A start that is still loading fails with `order_withdrawn`, with `released_at` if nothing of it is left. A start that is still on its way to the node is refused when it arrives. Only the starts of that key stop, not one that another key signed for the same sandbox. If the start was already bringing up the sandbox, it may still end as `ready`, but without a grant. If the node cannot be told, the revocation counts all the same, but is answered with an error. Repeat it until it succeeds. Sign a fresh order with a valid key to go on. Revoking a customer's key, grant or binding stops no order. A start then ends without the grant of that key.

A node interruption can leave the attempt pending and the disk retained. An exact retry settles the attempt without launching the same generation a second time. A failed launch that left a recoverable disk keeps its charge and a stopped record. Recovery of that disk requires a separate, signed successor order. Signed customer deletion uses the existing hosted-v1 delete route for the destination generation. It cancels an admitted restore durably and acknowledges absence only after the node has removed any copy for that generation.

## Confirm and supersede

`confirm` uses `order: {}`. It confirms the still-current placement on this boot. A sandbox that was asleep stays asleep and `running`, and one that was awake counts as asleep too. Any saved memory is dropped, and the next request starts it from disk with the usual `paperplanes-wake-reason`. Runtimes before 0.1.0-alpha.28 stop it instead. If the API is newer than the node, as when only one service restarted during an upgrade, `confirm` returns a retryable 503 and changes nothing. The runtime retires any other previous-boot compute to disk before confirming it. A retained disk that needs compute again requires a fresh successor placement. On a server that waits for confirmation, Console must also send one before pre-alpha.24 sandboxes regain data access after an upgrade, because their Linux catalog records have no boot ID.

`supersede` uses `order: {"successor": …}` with the full successor target. It gives up a sandbox that is asleep, stopped or not on this server. A sandbox that is awake, waking up or falling asleep runs on, and the endpoint returns 409 with code `sandbox_awake`. That refusal is final for this request: nothing was stopped, fenced or recorded, and the sandbox still belongs to this server. The same order can be sent again once the sandbox sleeps. The node decides this under the lock that every wake needs, so a wake and a release never both succeed. A wake after an accepted release is refused.

Before the release, the runtime checks that the newest backup has the last state of the disk. If it does not, the runtime makes that backup now and waits up to five seconds for it. This also works for a sleeping sandbox that is only in the backup storage, for a stopped one whose disk is still there, and on a server that waits for a confirmation after a reboot. The sandbox does not start for it. If the backup is not complete by then, the endpoint returns 409 with code `sandbox_not_backed_up`, a `reason`, and `captured_at` if there is a backup and no newer one is being uploaded. That is the time of the disk state it holds. Nothing was stopped, fenced or recorded, and the sandbox still belongs to this server.

| `reason` | Meaning | What to do |
| --- | --- | --- |
| `in_progress` | The backup is being made now, or waits for another one | Send the order again after a few seconds |
| `crashed` | The sandbox stopped by itself, and its last disk is gone | Ask the owner |
| `backup_failed` | The backup failed. A new one may be running already | Try again, or ask the owner |
| `not_backed_up` | This server has no backup storage. In a receipt also: the owner went on while the backup was missing or still being made | Ask the owner |
| `unknown` | There is a disk, but the server does not know whose | Ask the owner |

The refusal also has a `disk_state`, a UUID that names the disk as it is now. It changes whenever the sandbox could have written again: with every sleep, once more when it stops, and when a start that had no answer yet succeeds after all. It stays the same while nothing can write, also across a restart of the server. Treat it as opaque.

If the owner goes on without these changes, sign that value into the order: `"accept_disk_gap": "…"`. The runtime compares it under the same lock as the release. If the disk is still in that state, the sandbox is released without them. Otherwise the order counts as one without an approval: the runtime tries the backup, and a new refusal has the new `disk_state`. So ask the owner again. An approval skips only this refusal. A sandbox that is awake is still refused.

Only a refusal with the reason `unknown` can come without a `disk_state`. Then the runtime cannot tell if the disk may still change, and nobody can accept the gap. Usually this ends by itself within seconds, when the server has cleaned up after the VM. It lasts if the server found a damaged record at its start and set the files aside. Such a sandbox needs an operator, and the runtime would not release it with an approval either.

To clean up an old copy that already runs elsewhere, send the order first without an approval. If it is refused, sign the `disk_state` of that refusal.

A sandbox can wake and sleep again while its backup is made. The node compares the sleep that the backup belongs to, and the endpoint then returns a retryable 503.

For an accepted order, the node durably fences the prior placement before it retires compute and discards memory. An order arriving before placement still writes a fence. Success requires the node to confirm that every local copy at or below the requested generation has stopped. If the node does not answer, the endpoint returns a retryable 503, and the placement may or may not be fenced. Repeat the same order until it returns success or `sandbox_awake`. A release that had already gone through returns success. A purged, superseded local copy allows a higher generation to return to that host. A customer deletion of the current identity remains final. The old disk stays charged for owner recovery. Dispose of these archives through the existing scoped delete flow. A valid, unexpired token with a valid, unconsumed key proof can receive `410 sandbox_moved` on the old host. The response carries no destination address. An invalid proof receives `404 not_found`.

Confirm returns the target and boot ID after the runtime and node accept the action. Confirm requires local storage and node readiness. Supersede returns the target and boot ID after the runtime has durably fenced the requested placement and the node confirms it stopped. Console can count the old copy as released when it receives this acknowledgment, regardless of the snapshot state.

The supersede response carries a separate `final_snapshot`.

- `{"state":"known","snapshot_id":"…","generation":2}` identifies the latest committed snapshot through the acknowledged generation and names the generation that published it. Its `disk` says whether it has the last state of the disk: `{"covered":true}`, or `{"covered":false}` with a `reason` from the table above, except `in_progress`, and with `captured_at` if known. It was decided before the release and stays the same when the order is repeated. A receipt without `disk` proves nothing. If the server knows nothing about the sandbox and has no disk of it, the reason is `unknown`. If that placement started from a snapshot and never became ready, nothing is missing.
- `{"state":"none"}` confirms that no committed snapshot was found through that generation.
- `{"state":"unknown","reason":"…"}` reports a lookup still outstanding. Reasons are `upload_pending`, `deadline`, `storage_unavailable`, `backups_disabled`, and `unreadable_snapshot:<snapshot-id>`. Repeat the same supersede order to refresh this field.

The runtime waits only for uploads of the superseded copy, within the request budget. It re-reads the snapshot named by the node’s durable publication record before returning it. Once a writer is quiescent and the grace period elapses, a conditional empty marker can settle a missing publication. The marker prevents a delayed PUT from replacing it and is hidden from snapshot inventory, restore, and cleanup. New snapshots carry a monotonic sequence within their generation. Legacy snapshots fall back to capture time. Placement independently checks committed inventory before boot, including when the supersede acknowledged a stop with an unknown snapshot.

Deleting an older copy preserves any newer pending placement. Pilot should finish every required confirmation or supersede before marking a reconnected host ready. An invalid or unauthorized signed order returns 403 with code `policy_denied`. A wrong boot or placement conflict returns 409. A valid data request waiting for boot confirmation receives retryable 503 with reason `waiting_for_boot_confirmation`. An expired sandbox reports that it expired, also before a confirmation.

Release, Pilot forwarding, placement policy and proof collection belong to later steps. Use `POST /hosted/v1/snapshots/restore` for the existing restore-as-copy workflow.
