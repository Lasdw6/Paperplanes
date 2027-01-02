# Changelog

## Unreleased

## v0.1.0-alpha.32

Install this release on a fresh server. The database schema is now at version 16. See the
[open AWS checks](docs/validation/v0.1.0-alpha.32.md).

### Changed

- Giving up a sandbox (`runtime.hosted.supersede`) no longer stops one that is awake,
  waking up or falling asleep. The server answers 409 with the new code
  `sandbox_awake`, records nothing, and the sandbox runs on. Before this, a sandbox
  that woke just before the order lost everything since its last backup. A sleeping,
  stopped or absent sandbox is given up as before.
- Giving up a sandbox first checks that its newest backup has the last state of the
  disk, and makes that backup if it is missing. If that is not possible, the server
  answers 409 with the new code `sandbox_not_backed_up`, a `reason`, the time of the
  newest backup and a `disk_state`, and the sandbox stays. An order that accepts this
  exact `disk_state` in `accept_disk_gap` goes on without these changes. The receipt
  says in `final_snapshot.disk` whether the backup has everything. This backup also
  works on a server that waits for a confirmation after a reboot. Before this, a
  sandbox that crashed or slept since its last backup came back older on the other
  server, and nobody was told.
- An order to put a sandbox to sleep that finds it in use now says why. The hosted
  management API answers 409 with the new code `sandbox_in_use` and a `reason`:
  `background`, `connections`, `busy` (a command or file transfer), `cpu_busy` or
  `activity_unknown`. The sandbox stays awake and nothing was changed. Before this, the
  answer was the general `conflict`.

### Fixed

- Deleting a stopped sandbox no longer takes the last backup of an earlier copy, from before
  the sandbox was started again, for its own last backup. Before, the delete could then skip
  the last backup.
- Moving a sandbox to another server now ends with `deadline_exceeded` if its data could
  not be loaded in the time that the order gives. Before, every repeated order started the
  same load again, and no final answer ever came.
- A move without an answer now ends by itself if its order does not come again for 10
  minutes, or when its lease ends. Before, the sandbox and its room stayed taken for good.
- A start order now waits a moment if a backup or another load is running, at most a minute.
  Before, it gave up at once and nothing happened until the order came again. The log of the
  server now says why an order has no final answer yet.
- If a server crashes or is restarted during a backup or a restore, it now removes what that
  left in the backup storage after 15 minutes. Before, no cleanup of old backups could run
  until someone removed it by hand.
- If the key that signed a release, a confirmation or a start is revoked while it runs, the
  order now stops. Before, it went on to the end. Orders that another key signed go on.
  Revoking a customer's key still stops no order. Revoking the trust root now also refuses
  orders from its signers.
- When a moved sandbox was deleted before anyone asked how its start ended, the answer now
  says `deleted`. Before, it still said `running`.
- A complete backup now says with `restore_bytes` how much data a restore has to load.
  `uploaded_bytes` only counts what that backup added to the storage.
- A hosted backup now says with `generation` which generation of the sandbox made it. An
  order to place the backup has to name that number.
- A sandbox from the warm template that left the server for the backup storage still kept a
  link to the memory of its template. After the template was made anew, the old memory
  stayed on the disk until the sandbox was deleted. The link is removed now.
- `sleepers_not_copied` no longer counts a sandbox with a finished copy that only waits to
  leave the server. It still counts one whose copy is missing a part or is damaged. If the
  last sleep or wake of a sandbox failed, the log says so.
- If the kernel or image file behind a warm template changes, or is only moved away and
  back, the server now builds the template again in the background. New sandboxes start
  without it until then, and `warm_pools` says `preparing`. Before, the next create had to
  build it in its own time. If that took too long, every later create of this profile
  could fail until the node restarted.
- A warm template that gives its room to a new sandbox or a wake is built again about a
  second after there is room. Before, this counted as a failed build, so the next try came
  after 5 seconds and then later and later, up to a minute. On a server that filled up
  right after its start, more sandboxes than needed started without the template.

## v0.1.0-alpha.31

Install this release on a fresh server and skip alpha.30. Alpha.30 never copied a sleeping
sandbox to S3 if it had started from the warm template, and that is how most sandboxes
start. The database schema stays at version 15. See the
[open AWS checks](docs/validation/v0.1.0-alpha.32.md).

### Fixed

- With `PP_BACKUP_SLEEP_COPIES`, sleeping sandboxes that started from the warm template
  were never copied to the backup storage, and that is how most sandboxes start. With
  `PP_BACKUP_SLEEP_RELEASE` they also kept their disk and memory on the server. They are
  copied now, also the ones that are asleep already.

- When a sleeping sandbox cannot be copied for 15 minutes, the log now has one warning with
  the reason. Backup health counts these sandboxes in `sleepers_not_copied`.

- A server without room for more warm VMs wrote a log line four times a second. Now it
  says so once.

- After a save ran out of time, large sandboxes waited 15 minutes for their next
  try, even when the disk was fast again. With `PP_NODE_SLEEP_COPY_MEMORY`, other
  large saves were then copies, and those did not count as proof. Now they do.

- A new sandbox no longer waits for a template that the server prepares in the
  background, for example right after a reboot. If that template has the last free room,
  the server stops preparing it, starts the sandbox and prepares the template later.
  Before, the create could use up its whole time and then fail as if the server were full.
  If room comes too late anyway, the answer is 503 `lifecycle_busy` with `Retry-After`,
  and the same request can be sent again.

- When the setup of an AWS server fails, its log now says why. The last line names the
  step and the script line, and above it are the free disk space and memory and the state
  of the services. Checks that stopped the setup without a word now have a message. The
  report never has text from the service logs, as that could hold a secret.

- A server with a missing or unusable sandbox launch file reports the problem
  and zero free slots to Pilot. It reports available capacity again when the
  files are restored and the image passes verification.

## v0.1.0-alpha.30

Install this release on a fresh server. Use it instead of alpha.29. The database
schema stays at version 15. See the [open AWS checks](docs/validation/v0.1.0-alpha.32.md).

### Fixed

- Preparing a sandbox type, or saving a sandbox for sleep, no longer holds up
  the other sandboxes on servers with sandbox disk limits. The saved memory
  went to the disk in one write of up to its whole size, and every other write
  waited behind it. With 1 GiB that took about 17 seconds on a default gp3 volume,
  and creates during that time could fail. It now goes out in steps of 4 MiB.

## v0.1.0-alpha.29

Install this release on a fresh server. Firecracker 1.19.0 cannot take over sandboxes
or snapshots from 1.14.1. The database schema stays at version 15. See the
[open AWS checks](docs/validation/v0.1.0-alpha.32.md).

### Sleep and wake

- Hosted sandboxes can keep their sleeping state in S3. `PP_BACKUP_SLEEP_COPIES`
  makes a checked copy, and `PP_BACKUP_SLEEP_RELEASE` lets the server free its
  local disk space and wake from S3. Both switches are off by default. Only one
  server can claim a copy. The wake checks the files, starts from disk if saved
  memory is unusable, and reports when storage is unavailable or the disk cannot
  be read. Downloads share a server-wide limit and are cleaned up if the
  sandbox is deleted or expires. Copies already in S3 can still wake after
  the switches are turned off.
- Capacity reports sleepers in S3 as `power.in_storage`. The count excludes
  sandboxes whose disks are still local. The server advertises
  `sandbox_sleep_storage` when a backup bucket is configured. Check cleanup
  compatibility with `paperplanes version --sleep-storage` before enabling
  copies. Use a cleanup binary that prints 1 or higher.
- Sleep is still off by default. Enable it with `install.sh --sleep-enabled` or
  the AWS module's `sleep_enabled`. Reinstalls keep the chosen setting. Hosted
  sleepers stay visible and can wake even with sleep off. The features response
  always lists `sandbox_sleep_wake` when there is a node and uses
  `sandbox_sleep_enabled` for the switch. Hosted sleep returns 409
  `sleep_unavailable` while it is off.
- Idle sandboxes can sleep with the default settings and this release's guest
  image. The log explains refusals caused by CPU or disk use, background work,
  or open connections. After a slow save, the server retries other idle
  sandboxes about once a minute and reports `disk_slow` for up to 15 minutes.
  A fast large save ends that wait early.
- A hosted wake waits briefly for the backup after an automatic sleep. Busy
  hosted wakes and deletes return `lifecycle_busy` with `Retry-After`. Other
  busy deletes also return 409 with a reason and `Retry-After`. After a node
  restart, a delete waits for the VM from an abandoned save to stop.

### Backups and restores

- With backups off, the server skips both sleep backups and the last backup
  of an expired sandbox. Cleanup removes the expired sandbox's whole sleep copy
  when no last backup is owed. Backup health at `/v0/healthz` reports `off` and
  still shows failures, including failed copies to S3 and sleeping sandboxes
  that could not be recovered from storage.
- If the last backup of a deleted sandbox cannot be saved right away, the server
  keeps its local disk or S3 copy and retries after restart. Other backups and
  restores go first. If keeping a local copy would leave no room for another
  sandbox, the server reports the loss. Health shows `final_backups_waiting`
  and `final_backups_lost`. Use `paperplanes final-backups` to list them or
  discard waiting copies. `POST /hosted/v1/final-backups` lists them. A server
  with waiting final backups reports `final_backup_waiting` instead of empty.
  Uninstall stops and names them unless run with `--discard-last-backups`.
- An interrupted cleanup's pending deletes cannot remove disk blocks that later
  backups reuse. The server clears a dead cleanup's lock after about 30 minutes
  once storage rejects its old requests. Backups blocked by pending deletes retry
  with `unfinished_cleanup`. Health shows `unfinished_cleanups` and
  `deletes_settle_at_ms`. Update all servers and maintenance binaries sharing
  the bucket before running cleanup. Empty folder markers are allowed. Unknown
  files still stop cleanup.
- Restores retry temporary storage failures until the restore deadline. Bad
  checksums and denied access still end a restore immediately. Interrupted
  restores and failed warm template builds retry with staggered pauses. A
  restore waiting on a backup can hold scheduled backups back for up to one
  minute.
- Hosted start failures return a reason code and explanation. Retrying a move
  keeps the original failure. An expired restore order leaves no launch record.
  A restore moved to another server frees its sandbox slot on the old server.
  Any disk left behind still counts until deleted.

### Server setup and recovery

- Sandboxes run on Firecracker 1.19.0. AMX is available again on Intel CPUs
  that support it and keeps its state across prepared starts, wakes, and
  restores. Guest clocks stay steady when a sandbox wakes.
- The node starts even if some sandbox records are missing or unreadable. It
  keeps their disks, reports them in health, and logs where to find them. Startup
  also explains that a leftover command can hold the host lock.
- Hosted capacity reports a pending or failed image check with
  `GET /hosted/v1/capacity?image=1`. Failed checks retry after five minutes.
  Standalone creates wait for the same check and return 503 `image_unusable`
  if the image is missing or damaged. An install no longer rejects a valid
  image just because a sandbox starts during the check. Refused upgrades with
  too much saved memory explain the amount, the limit, and how to proceed.
- AWS setup applies sandbox internet settings before the first runtime start,
  so manual Internet mode still works after a restart. Updating the setup script
  or first-boot settings keeps a running server and its sandbox disk. Changes
  apply to new servers. Changing manual sandbox internet or switching between
  manual and managed mode still replaces the server. See the [AWS guide](docs/aws-hosted.md).
- Removal with sandbox backups can verify that the S3 gateway endpoint is gone.
  Terraform estimates count an S3 gateway endpoint in the deployment region as
  free. Other VPC endpoints still make the estimate unknown.
- The AWS module can prepare an address, network interface, and launch
  templates for one extra On-Demand server with `extra_server`. This is off by
  default and leaves launch to the manager. Signed orders can close a server
  to new sandboxes, prove it is empty, mark it for retirement, and cap sandbox
  leases at its deadline. This is off by default.
- AWS bootstrap and the installer wait up to ten minutes for package locks.
  The installer also waits for the package index lock. On a server set up
  outside AWS, a partially removed service account is cleaned up before the
  next setup. The release includes the source archive for that setup.

## v0.1.0-alpha.28

The database schema stays at version 15. Sleep stays off unless you turned it on.
Install this version fresh; sandboxes from earlier alphas are not carried over.

- Clients with `exec` access can put a sandbox to sleep and wake it on its data
  address, with `POST /data/v1/sandboxes/{id}/sleep` and `/wake`. Repeating either
  is safe. The SDKs have `sleep()` and `wake()`, and the CLI has `ppr sleep` and
  `ppr wake`.
- A sandbox can run a command after every wake. Set `on_wake` when you create it or
  in its profile. The command knows whether the sandbox kept its memory or started
  from disk, and its result shows in the sandbox's power status.
- Hosted sandboxes work again after a host reboot when the control plane never sends
  placement orders, as with released Pilots. They keep their IDs and files, and the
  next request starts them from disk. Since alpha.26 every request got
  `waiting_for_boot_confirmation` forever. After its first valid signed order, a
  control plane has to confirm each reboot, as before.
- A hosted sandbox that was awake during a host reboot is no longer archived. Like one
  that was asleep, it starts from disk at its next request and says so, also when
  the placement is confirmed.
- `GET /hosted/v1/features?placement=1` tells the control plane whether this server
  waits for a confirmation after a reboot.
- A hosted sandbox whose VM ends because the server shuts down is no longer taken for
  one that exited by itself. Depending on timing, a normal reboot archived it as
  `stopped`. A VM that really exits is now archived about a second later than before.
- A hosted create that failed only answers with reasons from the published contract.
  Since alpha.27 one that ran out of time answered `deadline_exceeded`, which released
  Pilots refuse, so customers saw `result_unavailable`. It now answers
  `readiness_failed`. The log keeps the exact reason.
- After a start, a server reads its whole sandbox image before it can start one. Until
  then it reports no free places, and a hosted create gets a retryable 503 and leaves
  no failed attempt behind. Before, it was accepted and then ran out of time. If the
  check takes more than five minutes, the health report says so.
- The same goes for a hosted restore, and a sandbox that moves to this server keeps
  its order pending. Before, both could fail for good.
- A hosted restore that arrives during a backup gets a retryable 503 and leaves no
  failed attempt behind, and the next scheduled backup lets it go first. Before, it
  failed for good. After a host reboot this was likely, because the server backs up
  its sandboxes one after another.
- On a full server, a request to a sleeping sandbox waits up to 30 seconds for room,
  as intended, and its 503 then says `no_room`. Since alpha.27 it got
  `wake_unavailable` at once.
- A hosted sandbox that failed to start from disk three times is no longer given up
  until someone wakes it. It rests for 1, 2, 5 and then 15 minutes, and the first
  request after each rest tries once more. The 503 `disk_start_failed` says in
  `Retry-After` when that is. An explicit wake still starts at once.
- An expired hosted sandbox says that it expired after a host reboot. Before, it asked
  to try again.
- After a host reboot, waking a standalone sandbox without
  `"allow_memory_loss":true` now asks for that consent. Before, the error spoke of a
  placement confirmation.
- When many sandboxes wake at once, they get their turn in the order in which they
  asked. Before, one could wait while later ones went first.
- Requested sleeps are saved in order and go before automatic ones. A sleep that ran
  out of time behind others says so, and no longer that the sandbox is in use.
- Automatic sleep waits while any sandbox is waiting to wake, not only while one is
  waking. It also leaves disk space for one more sandbox of the same size, so
  saved memory cannot use up the space that new sandboxes need.
- A sandbox type can decide how its sandboxes sleep: never, or after how many idle
  minutes, for how long, whether they keep their memory, and which command runs
  after a wake. Without saved memory, any size can sleep and each wake starts from
  disk. This needs the new type spec `sandbox-type-spec/v2`.
- Sandboxes with much memory can sleep automatically on a slow disk, if you set
  `PP_NODE_SLEEP_COPY_MEMORY=true`. Before, automatic sleep was refused if saving the
  memory could keep a request waiting for more than 20 seconds. With the setting, the
  node copies the memory in small steps, and a request stops the copy.
- A sandbox that cannot sleep automatically on its server says so, with a reason and a
  message in `cannot_sleep` of its power status. The server then tries once an hour, or
  when the sandbox was used. Before, it kept trying.
- Saving a warm template of a large sandbox type gets time that fits its memory size and
  the disk's write limit, up to five minutes. If it still fails, health says why the type
  starts cold.
- The AWS module can tell a server the throughput and IOPS of its sandbox volume, with
  `sandbox_disk_limits`. A fifth of the writes is then kept for running sandboxes.
  Without it, the server counts with 500 MiB/s.
- Two calls that wake the same standalone sandbox at once both succeed.
- Tiny disk writes in an idle guest, such as a journal commit, no longer keep it
  awake. This needs an image with the new guest agent. Older images keep working,
  and new images work on older hosts.
- A sleep request asks a busy guest again for about five seconds before it returns
  the conflict. Automatic sleep tries a busy guest again after a few seconds,
  not after a whole new idle period.
- `PP_NODE_SLEEP_CPU_PERCENT` sets how much CPU time a guest may use and still
  sleep, in percent of one CPU. The default of 20 lets a sandbox with an idle
  browser sleep. Before, the limit was 5% of all vCPUs: a sandbox with one to three
  vCPUs may now use more, and one with more than four may use less.
- Automatic sleep of a large sandbox is no longer refused forever with
  `abort_too_slow` on a fast disk whose write limit is configured. The runtime
  measures the disk for about half a second after such a refusal, at most once an
  hour and without pausing a guest. Without `PP_NODE_DISK_WRITE_MIB_PER_SEC` or
  `PP_NODE_DISK_BANDWIDTH_MIB_PER_SEC` it stays with 125 MiB/s until large saves
  show another speed.
- A sleep that ran out of time no longer leaves too high a speed estimate for the
  next ones.
- A sandbox that was still saving its memory when the node process was killed
  keeps that memory when the node restarts at once. It shows as `sleeping` until
  the save ends, and can be deleted meanwhile. Neither the restart nor other
  sandboxes wait for it, also when the disk is full. If its VM process died as
  well, it keeps its disk, even if the node cannot record that yet.
- An I/O error on a sandbox's sleep journal at startup no longer stops a running
  sandbox. The node does not start until the file can be read, and names it. Until
  then, all sandboxes on the server are without network. systemd now keeps trying
  without a limit. `docs/sleep-wake.md` explains how to repair the folder.
- A running sandbox is no longer stopped when only the start or the end of an attempt
  to sleep could not be recorded.
- A sandbox that cannot sleep because saving its memory would pause it for more
  than 120 seconds says so. A sandbox with up to 3 GiB of memory is no longer
  refused for memory it never touched, or that a repeat sleep need not save. Above
  3 GiB, all memory still counts: at 125 MiB/s about 10.7 GiB can sleep.
- A sandbox with a lower disk limit of its own no longer lowers the save speed that
  the node expects for the others.
- A failed file lookup at startup no longer counts as a missing file when the node
  decides whether to archive a hosted disk or remove an unfinished snapshot.
- A wake that needs room held by a warm template under construction stops that
  build, instead of returning HTTP 503 after two seconds. The build is tried
  again later.
- New sandboxes no longer see AMX, the matrix instructions of recent Intel
  processors. With Firecracker 1.14.1, a program that first used AMX in a sandbox
  that was prepared ahead, woken or restored could silently get wrong results.
  Programs that ask for AMX now hear that it is not available and use other
  instructions, so results are correct. AMX stays hidden until Firecracker is
  upgraded. On virtual servers with AMX, starts and some memory-heavy work are
  slightly slower.
- A sandbox prepared in advance is no longer thrown away when a busy server stalls
  just before it sends the start request. The request is sent again. Before, the
  create started another sandbox and took longer, or failed when that ran out of time.
- Setup on your own server, which is not offered yet, leaves the HTTPS proxy to Pilot
  when the server has a Paperplanes address.

## v0.1.0-alpha.27

- Spare sandboxes kept ready for fast starts give way to real creates and wakes.
  A server with idle spares could refuse a create it had room for. The runtime
  now removes a spare only when memory, vCPUs or disk are short, and a template
  can take a spare's room too. A wake can still return a retryable HTTP 503 while
  a template is being built.
- A sandbox with up to 3 GiB of memory that woke from sleep can sleep again
  without saving all its memory. This lets idle 2 GiB sandboxes sleep
  automatically after a wake on storage where a full save took too long. The
  runtime checks everything it wrote to the new image before it stops the
  guest, and keeps the guest awake if a page is wrong. It rewrites an image that
  has broken into small pieces, and saves all memory when it expects that to be
  faster. Alpha.26 can wake these images. Sandboxes with host swap, or with more
  than 3 GiB, still save all memory, as does the first sleep after a runtime
  restart.

## v0.1.0-alpha.26

- A sleeping sandbox stores only the memory it uses, so sleep and wake write and
  read less. Sleeping sandboxes from alpha.24 and alpha.25 still wake. Alpha.25
  refuses memory images made by alpha.26 without changing them. Sleep stays off
  by default.
- A create whose profile needs an image that is not installed returns HTTP 422
  `image_not_installed` with the profile and image names. It previously returned
  a generic error. A hosted create records the refusal and needs a new key once
  the image is installed.
- Hosted capacity names the missing `default` profile when several are enrolled.

## v0.1.0-alpha.25

- A sandbox restored from a backup can keep its ID. The runtime tracks sandbox
  generations and stops and fences the old copy before a replacement starts.

- Restore the gateway address on wake for sandboxes with internet access or an
  egress allowlist. A missing network probe reply logs a warning and preserves
  restored memory.
- Interrupted sleep readiness checks and lost capture replies return retryable
  SleepBusy conflicts after the node confirms the guest can stay awake. These
  cases previously surfaced as driver errors.
- Sleep on slow storage returns a retryable `lifecycle_busy` error that names
  the storage. It previously reported the sandbox as active.
- A failed wake never removes saved memory that can still be restored. A guest
  that does not confirm wake after three tries can start from its disk, under
  the usual memory-loss rules.
