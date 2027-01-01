# Changelog

## Unreleased

- The node keeps and reports sandbox disks whose records are missing or unreadable.
- An expired restore order leaves no launch record.
- With backups turned off, sleeping sandboxes are no longer backed up. Before, a server
  with no schedule and with the backups on pause and on stop both off still backed up
  every sandbox that fell asleep.
- With backups turned off, an expired sandbox also gets no last backup, even if someone
  asked for a backup of it before. The next cleanup removes its whole copy from the
  sleep storage, not only the memory.
- With backups turned off, `/v0/healthz` shows the backup status `off`. Before, it showed
  `pending` or `complete`. Failures still show as `failed`. This includes a storage that
  does not take copies of sleeping sandboxes, which was only in the log before.
- The cost estimate of a Terraform plan counts a Gateway endpoint to S3 in the
  deployment's region as free. Before, such a plan had no estimate. Any other VPC
  endpoint still leaves the estimate unknown.
- `GET /hosted/v1/capacity?image=1` also says whether the server is still checking its
  sandbox image after a start, or whether that check failed. Before, a server that was
  checking looked like a full one. A failed check is repeated after five minutes.
- `POST /v0/sandboxes` waits for that check too. On a server whose sandbox image is
  missing or damaged it answers 503 `image_unusable` and creates nothing. Before, it
  answered 500 `internal`.
- A restore no longer fails when the backup storage does not answer for a while. It
  reads the missing parts again, with pauses of 1 to 30 seconds, until the time of the
  restore itself ends. Every part is still checked against its checksum. Wrong data
  and refused access end the restore at once, as before.
- A cleanup that was interrupted can no longer damage later backups. After its lock is
  cleared, its last deletes could still reach the backup storage and remove a disk block
  that a new backup had used again. Now such a backup fails with `unfinished_cleanup`
  and is tried again until the storage refuses those deletes, which the servers check
  after 24 hours. Backup health shows `unfinished_cleanups` and `deletes_settle_at_ms`.
  Update every server and maintenance binary that uses the bucket.
- The servers clear the lock of a cleanup that stopped in the middle after about 30
  minutes, once the storage proves that it refuses the deletes of that cleanup. Before,
  such a lock stopped every backup until somebody cleared it by hand.
- An empty folder that somebody made by hand in the backup storage, such as `sleep/`, no
  longer stops every cleanup. Any other unknown file there still does.
- The last backup of a deleted sandbox is no longer lost if it cannot be stored at once.
  The server keeps a copy of the disk and tries again, also after a restart. Backups and
  restores of other sandboxes go first. Backup health shows `final_backups_waiting` and
  `final_backups_lost`. No copy is kept if there would be no room for another sandbox.
- `paperplanes final-backups` shows the last backups that are not stored yet, names the
  sandboxes whose last backup was lost, and can give up waiting ones.
  `POST /hosted/v1/final-backups` only shows them. A server with such backups is not empty
  and says `final_backup_waiting`. The uninstaller stops and names them, unless it gets
  `--discard-last-backups`.
- Sleeping hosted sandboxes can move to the backup storage and wake from it. Every part is
  checked before the server removes its own files, and again before the sandbox starts.
  Only one server can wake it. In the meantime its space on the server and under
  `retained_disk_limit_mib` is free for other sandboxes. `PP_BACKUP_SLEEP_RELEASE` turns this on and needs `PP_BACKUP_SLEEP_COPIES`.
  Both are off by default. Backups of such a sandbox are made from its copy in the
  storage. The capacity report says how many there are in `power.in_storage`. Servers
  with a backup bucket list the feature `sandbox_sleep_storage`. After the switches are
  turned off, the sandboxes that are still there wake as before. `paperplanes version
  --sleep-storage` prints a number if `backup-gc` of that version can clean up such a
  storage. An older version refuses the option and must not be used for it.
- Restores that are refused because a backup is running hold back scheduled backups
  for 60 seconds at most. Then the next backup that is due has its turn.
- The AWS Terraform module can prepare one extra On-Demand server for peaks with
  `extra_server`: its address, network interface and a launch template for each server
  type. It does not start the server. It is off by default, and existing servers
  keep their user data.
- A delete that is refused because the sandbox is falling asleep, waking up or being
  backed up says so, asks to try again and sends `Retry-After`. The status stays 409.
- After a node restart, a delete of a sandbox whose save was given up waits up to 22
  seconds for its stopped VM, as it does otherwise. Before, it was refused at once.
- A hosted wake order no longer fails with `conflict` when it arrives during the short
  backup that follows an automatic sleep. It waits up to two seconds. If the sandbox
  is still busy, it answers `lifecycle_busy` with `Retry-After`.
- The list of supported features depends only on the server's version and
  configuration. Before, a server with sleep off listed sleep for as long as one
  sandbox was asleep. Now every server with a node lists `sandbox_sleep_wake`: sleeping
  sandboxes stay visible and can wake, also with sleep off. The new `sandbox_sleep_enabled` says
  whether sleep is on. With sleep off, a hosted sleep order is refused with 409
  `sleep_unavailable`.
- Sleep can be turned on when a server is installed: `install.sh --sleep-enabled`, or
  `sleep_enabled` in the AWS Terraform module. Both are off by default. Later installs
  and upgrades keep the installer's setting. Existing AWS servers keep their user data.
- The log says why a requested sleep was refused: CPU or disk use, a background
  process or an open connection.
- An idle sandbox falls asleep by itself with the default sleep settings. Its image counted
  our own supervisor and a helper of the kernel as background programs, so automatic
  sleep only worked with `allow_background`. Sandboxes need an image with this
  version's `pp-guest`.
- A restore that never finished, and that the control plane then moved to another
  server, no longer counts toward this server's sandbox limit. Its disk still counts
  until the sandbox is deleted. Before, its place stayed taken, also after a restart.
- A hosted delete that cannot start yet, because the sandbox is being backed up or put
  to sleep, answers `lifecycle_busy` with `Retry-After` instead of `conflict`. The
  sandbox still exists, and the delete can be ordered again. The answer now comes
  before the deadline of the request.
- A server can be closed to new sandboxes, prove that it is empty and be marked
  for retirement, with signed orders and receipts. A lease deadline can keep every
  sandbox within the time a server is meant to run. Off by default. See
  `docs/hosted-runtime.md`.
- An install or upgrade on a running server no longer stops with "base image failed
  validation" because the server starts a sandbox while the image is being checked. An
  image with changed contents is still refused.
- An upgrade that is refused because too much memory of sleeping sandboxes is saved now
  says how much, what the limit is and what to do.
- A server can copy sleeping hosted sandboxes to the backup bucket, with their memory,
  and check the copies. Set `PP_BACKUP_SLEEP_COPIES=true`. It is off by default. The
  server keeps its own files, and nothing wakes from a copy yet.
- An idle sandbox no longer stays awake for up to an hour because the save of another one
  was slow. The server expects a slow disk for 15 minutes after such a save, or until a
  large save is fast again. Sandboxes refused during that time are tried again about every
  minute, and the counters show them as `disk_slow`.
- Failed warm template builds and interrupted restores retry with longer, staggered pauses.
- Hosted start failures report a reason code and a short explanation. Retried moves keep the original failure.
- An expired restore order leaves no launch record.
- A server set up by the AWS Terraform module with `guest_egress = "internet"` starts again
  after a restart. Setup changed the `agent` sandbox type after the server had stored it,
  and the server refuses a changed type. Setup now writes it before the first start, also
  for servers with the switch for sandbox internet.
- AWS bootstrap and this release's installer wait for the package install and
  archive locks. The installer also waits for the package index lock. Each
  allows up to 10 minutes total for these locks.
- The AWS Terraform module no longer replaces a running server, and deletes its sandboxes,
  because its setup script or a setting for the first boot has changed. Those changes reach
  new servers only. Changing manual sandbox internet or moving to or from the
  managed switch still replaces the server. See [the AWS guide](docs/aws-hosted.md).
- Sandboxes run on Firecracker 1.19.0. AMX is available again on Intel processors
  that have it, and keeps its data after a prepared start, a wake and a restore.
  Guest clocks no longer jump or run backwards after a wake.
- Install fresh; servers with Firecracker 1.14.1 are not upgraded.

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
