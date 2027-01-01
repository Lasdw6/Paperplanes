# Hosted elastic server v1

Closes a server to new sandboxes, proves that nothing is left on it, and marks it for retirement. The runtime never stops the machine. The caller does that after it holds an empty receipt and the server is `retiring`.

It is off by default. Set `PP_HOSTED_ELASTIC=1` in the runtime service to turn it on. The runtime then lists `hosted.elastic.v1` in `GET /hosted/v1/features`. Without the switch these routes do not exist, no tables are added, and every existing response stays the same.

Use the lifecycle bearer on the runtime management listener.

| Request | Order type |
| --- | --- |
| `GET /hosted/v1/elastic` | none |
| `POST /hosted/v1/elastic/close` | `pp-elastic-close+jwt` |
| `POST /hosted/v1/elastic/inventory` | none |
| `POST /hosted/v1/elastic/retire` | `pp-elastic-retire+jwt` |
| `POST /hosted/v1/elastic/open` | `pp-elastic-open+jwt` |

## Orders

`open`, `close` and `retire` take `signed_order` (compact JWS) and `budget`, like hosted placement orders. Sign with a current, unrevoked enrollment signer. The protected header has `alg: ES256`, `kid` and the `typ` above. The payload has `iss` (the enrolled bootstrap issuer), `aud` (`paperplanes-runtime-elastic`), `iat`, `exp` (at most 300 seconds later), `account_id`, `host_id`, `boot_id` and `order`.

The answer is `applied` with the new state, or `refused` with a reason. A refused order changes nothing and its `operation_id` can be used again. After a lost reply, send the same `order` again. The runtime returns the first answer, also after a restart. `iat`, `exp`, `boot_id` and the signature may be new. A different order with a used `operation_id` is refused as `operation_conflict`. A replayed answer can be old, so read the status before relying on it.

## States

| State | New hosted sandboxes | New local sandboxes | Next |
| --- | --- | --- | --- |
| `verifying` | refused | allowed, for checks | `open`, `closed` |
| `open` | allowed | allowed, unless there is a lease deadline | `closed` |
| `closed` | refused | refused | `open`, `retiring` |
| `retiring` | refused | refused | none |

A server that has never had a sandbox starts in `verifying`. A server that already has sandbox records starts in `open`, so turning the switch on does not interrupt it.

`epoch` starts at 1 and goes up each time the server opens or closes. `open` and `close` name the epoch they expect. The state is saved before the answer is sent and survives restarts.

- **Close** refuses new sandboxes, restores and placements. Sandboxes already here keep working. They can wake, run, extend their lease and be deleted until retirement begins. Creates that were accepted earlier may finish. A server can be closed while its node is down.
- **Open** is the only way back. `PUT /hosted/v1/drain` is separate and cannot reopen a closed server. Opening needs a working node on the same boot, no teardown fence, no upgrade hold and a lease deadline that has not passed. The first opening also needs the server to be empty, so sandboxes made by the checks must be deleted first.
- **Retire** is permanent. It names the newest receipt by `nonce` and `sequence`. The runtime repeats the whole check and commits only if the server is still empty. Before it commits, the node stops accepting work that could add or change sandbox data, such as a create, a backup or a wake, and answers from that state. If the node or the runtime stops before the commit, the server stays `closed`: ask for a new receipt and try again. The node accepts work again after `open` or after its own restart.

Older clients see refusals they already know. Hosted creates are rejected as `draining`. Local creates get the existing 409 for a draining server. Turning the switch off does not reopen a server. These routes disappear, but new sandboxes and leases past the deadline are refused as before. The database itself enforces both, so they also hold when an older runtime opens it. That runtime reports a storage error. To use the server again, turn the switch on and send `open`.

## Lease deadline

Set `PP_HOSTED_LEASE_DEADLINE` to an RFC 3339 UTC time ending in `Z`. No create, restore, placement or lease extension can pass it. They are rejected as `invalid_lease`. A create is judged as if it became ready at the very end of its budget. Local sandboxes have no lease, so they are refused once the server has been opened.

The deadline is saved. Starting without the variable keeps it, and starting with another time replaces it. An earlier time does not shorten leases that were already granted. The runtime does not start if the value is invalid or the switch is off.

## Disks after a lease ends

`disk_at_lease_end` in the status says what this server does with the disk of an ended sandbox. It applies to every sandbox type on the server.

| Value | Meaning |
| --- | --- |
| `deleted` | The disk is deleted. |
| `deleted_after_backup` | Backups are set up. A required backup must finish first, so a failing one keeps the disk. |
| `kept` | The disk stays. Set `PP_HOSTED_RECLAIM_FINISHED=1` to change this. |
| `unknown` | The node did not answer. |

A server with `kept` disks does not become empty by itself. Check for `deleted` or `deleted_after_backup` before placing sandboxes on a server that should retire.

## Receipts

Send `account_id`, `host_id`, `boot_id`, `epoch`, `nonce` and `budget` to `inventory`. Use a new random nonce of 22 to 128 characters from `A-Z a-z 0-9 - _` each time. A wrong boot or epoch gets an error and no receipt.

The answer holds one compact JWS signed by the runtime with `typ` `pp-elastic-inventory+jwt` and `aud` `paperplanes-elastic-receipt`. Check it with the key pinned for this server at enrollment. `receipt_key` in the status shows the same key, and is only as trustworthy as the connection it came through.

Accept a server as empty only if all of this holds.

- The signature, `typ`, `aud` and `iss` are right and `exp` has not passed. Receipts last 60 seconds.
- `account_id`, `host_id`, `boot_id`, `epoch` and `nonce` are the ones you sent.
- `sequence` is higher than any you have seen from this server.
- `runtime_instance` matches the current status, and `node_instance` is present.
- `admission` is `closed` or `retiring`, `result` is `empty` and `blockers` is an empty list.

Treat a missing, unreadable or unknown answer as not empty. Pass receipts on byte for byte. A restart of the runtime or the node, a reboot, a newer receipt or a new epoch makes a receipt useless for `retire`.

An empty receipt says that nothing is left on the server. It names no sandbox and is not a fence for hosted placement v1.

### What blocks

`blockers` lists reasons with counts, in a fixed order. It never has sandbox IDs, names or paths. One sandbox can count under several reasons. New reasons may be added. A reason you do not know also means not empty, so accept any text there and do not reject the receipt.

| Reason | Found |
| --- | --- |
| `admission_open` | The server is not closed. |
| `awake`, `sleeping` | A sandbox that is running or asleep. |
| `stopped` | A stopped sandbox whose disk was not released. |
| `protected` | A sandbox with the `ppr.ignore` label. |
| `quarantined` | Data set aside for an operator. |
| `unfinished_create` | A create or restore without a final result. |
| `unfinished_move` | A superseded placement that the node has not confirmed as stopped. |
| `deleting` | A delete or expiry that has not finished. |
| `unpublished` | A sandbox that is ready but not yet returned to its caller. |
| `local_disk` | A disk or snapshot kept on this server. |
| `expired_disk` | The disk of a sandbox whose lease has ended. |
| `backup_unfinished` | A backup that is running, one that a restart interrupted and that is not settled yet, or a retention marker that was not delivered. |
| `final_backup_waiting` | The last backup of a deleted sandbox that is not in the backup storage yet. Show it as "N last backups not stored yet". It ends when the backup is stored, or when somebody on the server gives it up with `paperplanes final-backups`. |
| `lease_active` | A lease that has not ended, or a lease change in progress. |
| `access_active` | An access grant that still works, or an open connection. |
| `unclassified` | Anything the runtime does not recognise, any sandbox on record that the node cannot find, and other work in progress on the node, such as a wake. |
| `inventory_unavailable` | The node did not answer, or does not support this check. |

Every backup that was accepted while the switch is on ends before a server counts as empty, also when its sandbox is already deleted. It is `complete` in storage or reads as `failed`. After a restart, the node looks for an interrupted one in storage and gives it up only once storage confirms that it is missing. While storage cannot be reached it keeps blocking. A customer delete does not wait for a backup, and a failed one is not retried after the sandbox is gone. The disk of an expired sandbox stays until its required backup is complete.

Warm pool machines that no sandbox has used, shared images and templates do not block.

`fixtures.json` has the exact bytes of each message and signed examples. Run `python contracts/runtime-api/hosted-elastic-v1/validate.py` to check them against the schema.
