# Same-host sandbox sleep

For explicit or automatic sleep, start the node with `--sleep-enabled` or
`PP_NODE_SLEEP_ENABLED=true` and enable the sandbox profile's `sleep` policy.
The defaults keep sleep disabled. `install.sh --sleep-enabled` and the AWS module's
`sleep_enabled` turn it on for a server. Later installs and upgrades keep the
installer's setting. To turn it off, set `PP_NODE_SLEEP_ENABLED=false` in
`/etc/paperplanes/node.env` and restart `paperplanes-node` and `paperplanes-server`.
Profiles are copied into each new sandbox's
policy when it is reserved. Updates apply to subsequent sandboxes. The guest
needs agent protocol 7 and must report sleep support in its health reply. The
activity report checks for a VMGenID driver on either the ACPI or platform
bus. Firecracker 1.16.0 changed the ACPI hardware ID of this device. Wake
requires the guest's reseed confirmation regardless of that binding.

```json
{
  "enabled": true,
  "idle_seconds": 300,
  "allow_background": false,
  "allow_connections": false,
  "max_sleep_seconds": 3600
}
```

Automatic sleep starts after the sandbox has been idle for `idle_seconds`.
Guest operations reset the clock when they finish. Status, activity, metrics
and snapshot lookup reads leave the clock alone. The clock also restarts
after a wake or an API restart. The node tries the longest-idle eligible sandbox
first and checks a few guests at a time. A refusal delays the next check.
Sleep depends only on the sandbox's own activity and works when the
Console or manager is unavailable.

A running command or file operation keeps the sandbox awake. The guest also
checks CPU use, disk activity, background processes and TCP connections.
The CPU check excludes stolen host time. A guest stays awake when it has too
little CPU time to measure, or when its activity report is missing or stale.

The guest measures for 0.75 seconds. It counts as busy if one of these is true:

- It used more CPU time than `PP_NODE_SLEEP_CPU_PERCENT` allows, in percent of
  **one** CPU, however many vCPUs it has. The default is 20, which lets a sandbox
  with an idle browser sleep. Lower it if slow jobs in your sandboxes must keep
  them awake, or raise it up to 100.
- A task was running or waiting for a CPU the whole time.
- It read or wrote more than 1 MiB, or used a disk in more than half of the
  sample. A single journal commit or delayed write does not count.

Images built before this check report less. For them, any use of a disk counts as
busy, and the CPU limit applies to their rounded share of all vCPUs. They sleep
less reliably in the first seconds after a start. CPU use they
report as 5% or less never keeps them awake, whatever `PP_NODE_SLEEP_CPU_PERCENT`
says. Rebuild or update the image to get the finer check. Newer images work on
older hosts too, with the older check.

A sleep request asks a busy guest again for about five seconds. If the guest is
still busy it returns the conflict, and the caller can try again. Between two
tries, requests reach the guest, and a running command ends the sleep request.
Automatic sleep tries a busy guest again after 2, 4, 8, 16 and 32 seconds and then
waits for a new idle period. A request to the sandbox always starts a new one.

A job that works less than the limit, or in short bursts, can be put to sleep. It
keeps its memory and continues after the next wake.

Enable `allow_background` or `allow_connections`
only if that work can stop while the sandbox sleeps. Guest timers and
future UDP traffic are outside the activity report. A TCP connection may
need to reconnect after wake.

The runtime skips protected, unready, dead, paused and near-expiry
sandboxes. It skips automatic sleep during upgrades or drain, and checks
disk space before pausing. Automatic sleep is refused if the node estimates
it would take more than 20 seconds to abort, unless the server
[copies the memory itself](#large-memory-on-a-slow-disk). The runtime counts the memory this
save will write, which is the whole guest unless it can skip some of it.
For a repeat sleep it counts memory the guest changed or read since the wake,
plus everything the last image stored, because pages still in the page cache
are written again. It also counts scattered writes against the disk's operations
per second, and adds time to copy the block list. If recent saves were slower
than the disk's limits, it expects as much less from its operations. If that
takes too long but a full capture does not, it uses a full capture.
The estimate starts at 125 MiB/s.
It uses the slowest recent save. A save smaller than 512 MiB can lower
the estimate, but cannot raise it. A faster rate applies only within 25% of
the largest measured save. A failed save lowers the rate. A request can
cancel a capture before it commits. A request that arrives after commit
uses the wake path. Standalone data
requests can restore memory automatically. Starting a standalone sandbox
from disk still requires an explicit wake with consent.

### Settings and limits

Set these per profile with `sleep` and `on_wake`, or per sandbox type with
[the second type spec](../contracts/runtime-api/sandbox-types/v2/README.md). A type's
settings replace the profile's. They apply to new sandboxes. A sandbox keeps the
settings it was created with.

| Setting | Values | Default | Where |
| --- | --- | --- | --- |
| Sleep on or off | | off | profile, type |
| Idle time before sleep, `idle_seconds` | types: 1 minute to 1 day | none | profile, type |
| Keep the memory, `keep_memory` | yes or no | yes | type |
| Longest time that saved memory is kept, `max_sleep_seconds` | types: 1 minute to 1 day | none | profile, type |
| Sleep despite background work, `allow_background` | yes or no | no | profile, type |
| Sleep despite open connections, `allow_connections` | yes or no | no | profile, type |
| [Command after a wake](#run-a-command-after-every-wake), `on_wake` | up to 5 minutes, requests wait at most 10 seconds | none | profile, type, sandbox |
| CPU use that keeps a sandbox awake, `PP_NODE_SLEEP_CPU_PERCENT` | up to 100% of one CPU | 20% | server |
| Copy large memory in small steps, `PP_NODE_SLEEP_COPY_MEMORY` | true or false | false | server |

**The CPU rule.** By default, a job that steadily uses 25% of one CPU keeps its sandbox
awake, and one that uses 15% does not. The rule looks at CPU use only. A background
process, a running command or an open connection keeps the sandbox awake whatever it
uses, unless the setting above allows it.

**Without saved memory.** With `keep_memory` off, sleep flushes the disk and ends the
VM. The same checks decide whether the sandbox may sleep. It needs no disk space for
memory, any memory size can sleep, and the sleep has no time limit of its own. Each
wake starts from the disk with a higher boot number and the reason
`memory_not_kept`, and needs no consent. Programs get no signal to shut down, as when
a machine loses power, so they must be able to start again from what is on the disk.
Use `on_wake` to start them.

The lease keeps running in both cases, and a sandbox is retired when it ends.

### Large memory on a slow disk

Firecracker saves memory in one step that cannot be stopped. A request that arrives
meanwhile waits for all of it, so a sandbox does not sleep automatically if that could
take more than 20 seconds. At 125 MiB/s, this affects most sandboxes with 2 GiB of
memory or more.

With `PP_NODE_SLEEP_COPY_MEMORY=true`, the node copies the memory of these sandboxes
itself, in small steps. A request stops the copy, and the sandbox continues with the
memory it had. How long the request waits does not depend on the memory size. All
other sleeps, and sleeps you ask for, work as before.

- The node compares the finished copy with the sandbox's memory before it uses it.
- The copy uses at most three quarters of the disk's write limit. It gives way to
  other sandboxes that use the disk, but keeps a quarter for itself. Without a
  configured limit it counts with 125 MiB/s.
- If the copy cannot finish within the longest allowed pause of two minutes, or before
  the lease needs the time, the sandbox stays awake. For the next 15 minutes the node
  expects the lower speed.
- It works only with the released Firecracker 1.19.0 for x86-64, which the node checks
  by its content. It does not cover sandboxes with more than 3 GiB, unless they started
  from a warm template or woke from sleep.
- The saved files have the usual format, so sandboxes that are asleep can wake without
  this setting. Turn it off and restart the node to go back. A runtime with another
  Firecracker version cannot load their memory.

For alpha.31, see the [open AWS sleep checks](validation/v0.1.0-alpha.31.md#sleep-and-first-boot).

### Many sandboxes at once

- Two sandboxes can wake at the same time. The others get a slot in the order in
  which they first asked. A request to a hosted sandbox's data address waits for
  its turn. `POST /v0/sandboxes/{id}/wake` waits up to two seconds, and the hosted
  management API does not wait. Both then return a conflict. Ask again: the place is
  kept for five seconds, and a caller that pauses for more than half a second lets
  others go first.
- The node saves one sandbox at a time. Requested sleeps are saved in order and
  before automatic ones. A sleep that is still waiting after 30 seconds
  returns an error saying that other sandboxes are being saved.
- An automatic sleep does not start while a wake runs or waits. Once it has
  stopped its guest, it finishes, unless that same sandbox gets a request.
- An automatic sleep starts only if the disk can take the saved memory and, after
  that, one more sandbox of the same size. Otherwise it is refused with
  `disk_space`. A requested sleep needs room for its own memory only.
- The node never puts an awake sandbox to sleep to make room for another one.

`GET /v0/healthz` reports process-local counters under `recovery.idle_sleep`
for automatic sleeps, wakes observed by the scheduler and refusals by reason.

If the server cannot put an idle sandbox to sleep at all, its power status has
`cannot_sleep` with a `reason`, a plain `message` and the time since. The reasons are
`abort_too_slow` (the disk is too slow to save the memory while a request may arrive)
and `unavailable` (the memory cannot be saved, for example because it takes over two
minutes). `cannot_sleep` under `recovery.idle_sleep` counts these sandboxes. After three
tries the server tries again only once an hour, or when the sandbox was used. The field
goes away once the sandbox gets past that check. Hosted lists include it when asked with
`power=1&cannot_sleep=1`, on servers that report `sandbox_cannot_sleep`.

If a save runs out of time, for example because other sandboxes keep the disk busy, the
server expects a slow disk for 15 minutes, or until a large save is fast again. A large
sandbox may not fit its time limits until then. It is refused with `disk_slow`, which
shows only in the counters, and is tried again about every minute. The sandbox whose own
save failed waits longer after each failure, up to an hour.

Health also shows whether the support check is starting, ready, or disabled.
Restart the API if the node gains sleep support after reporting sleep disabled.
Saved memory is discarded after `max_sleep_seconds`. The sandbox then shows as
`wake_failed`, keeps its disk and does not run. The next request starts a hosted
sandbox from disk. A standalone sandbox can start from disk once its owner accepts
memory loss.

On the standalone API, use `POST /v0/sandboxes/{id}/sleep`,
`POST /v0/sandboxes/{id}/wake` with `{"allow_memory_loss":false}`, and
`GET /v0/sandboxes/{id}/power` or `/activity`. Authorized hosted lifecycle
clients can use the equivalent management endpoints under
`/hosted/v1/sandboxes`. Hosted inventory and capacity support the
`power=1` query option. `GET /hosted/v1/features` reports
`sandbox_sleep_enabled` when sleep is on. If you turn sleep off, sandboxes that
already sleep still show as asleep and can still wake. The sandbox lifecycle
stays `running`. Hosted lifecycle clients can update a
profile's stored policy with `PUT /hosted/v1/sleep-policy`.

Clients of a hosted sandbox use its data address, the SDKs' `sleep()` and
`wake()`, or `ppr sleep` and `ppr wake`. These need a grant with `exec`.

| Request | Reply |
| --- | --- |
| `POST /data/v1/sandboxes/{id}/sleep` | `{"state":"asleep","boot":1}` |
| `POST /data/v1/sandboxes/{id}/wake` | `{"state":"awake","boot":1,"started_from_disk":false}` |

Neither takes a body, and both are safe to repeat. A sleep request that finds the
sandbox already falling asleep or waking waits for that to finish, for up to 150
seconds. Two sleep requests can wait for one sandbox at a time. A wake request
waits up to 30 seconds, like any other request. `started_from_disk` is true only
if the sandbox started from disk during that request. Waking a sandbox that is
already awake returns false. `boot` goes up by one with every start from disk, so
compare it if an earlier reply was lost. The `paperplanes-wake-reason` header is
different: after a start from disk it is repeated for that whole boot, also on
requests that woke nothing. When the wait runs out, or the
server is busy, the reply is a retryable 503.

| Refusal | Meaning |
| --- | --- |
| 409 `sandbox_in_use` | A command or other work kept the sandbox awake. Try again later. |
| 409 `sleep_unavailable` | Sleep is off for this sandbox, or it has too much memory to save quickly enough. |
| 409 `conflict` | The sandbox cannot wake here: a part of its disk is missing or damaged in the backup storage, or another server woke it. Trying again does not help. |
| 503 `backup_unavailable` | The backup storage with the files of this sandbox did not answer. Nothing is lost. Try again later. |

A command or upload that arrives during a sleep wins: it ends the sleep, or wakes
the sandbox if the sleep was already done. On the standalone API, a repeated sleep
or wake also succeeds, but one that overlaps another returns 409.

Sleep flushes the writable disk, pauses the VM, and syncs the image and
journal before ending the Firecracker process. If the disk fills during
capture, the node removes the partial image and returns a disk capacity
error after resuming the guest. The node retries an interrupted readiness
check within its deadline. If a capture response is lost, it confirms the
guest is awake before returning a retryable error. The sandbox keeps its disk
and network slot identity. Wake restores a single-use memory image on the
same boot. Hosted sandboxes automatically start from disk if the memory
checkpoint is unusable. Standalone callers give explicit consent. The
restored guest must acknowledge a forced kernel reseed with fresh
host entropy and a synchronized clock before network and guest access
reopen. Sandboxes with internet access or an egress allowlist refresh
the guest's gateway address and check an IPv4 round trip while the uplink
is fenced. New TAPs keep the same gateway MAC. The probe stays on the
sandbox TAP and leaves egress rules in place. A missing reply logs a
warning and the node opens the uplink with the restored memory intact.
If opening the uplink or writing the final record fails, power remains
`waking`. Retry wake to finish with the same VM. The health sweep keeps it
alive until a hosted lease ends or an owner deletes it. A standalone
checkpoint loader can finish waking after a node restart on the same host.
A hosted VM still stops if its node loses lease ownership. If the guest
does not acknowledge wake, the runtime keeps the restored VM and retries.
Once three tries have failed, a wake that accepts memory loss stops the VM and
returns a retryable error, and the next one starts from disk. Without that
consent, the VM stays and later wakes keep trying.

A hosted sandbox that cannot start from disk gets three quick tries, one and two
seconds apart. After that it rests, and the first request after each rest starts
one more try. The rests last 1, 2 and 5 minutes, then always 15. Until the next
try, requests get a 503 with `x-paperplanes-queue-reason: disk_start_failed`, and
`Retry-After` says how long that is. Nothing starts without a request, and the
disk stays as it is. An explicit management wake starts a new round at once. A
successful start ends the count, and a node restart does not.

A cold boot increments `boot`. Data
responses include `paperplanes-boot` and repeat `paperplanes-wake-reason`
for that boot. A request waiting for wake can hold for up to 30 seconds,
with at most eight holds per sandbox and 64 per host. While sleep is
enabled, upload bodies are limited separately: 64 per host, and for each sandbox
the running plus waiting operations its guest accepts. After a host
reboot, saved memory is not used. See
[After a server reboot](#after-a-server-reboot) for hosted sandboxes. A
standalone sandbox never starts from disk by itself. Commands, file requests and
wakes return 409 until its owner sends `"allow_memory_loss":true`. If the saved memory cannot be read for 20
seconds, wake treats it as lost. A check that starts more than five minutes after
the last error counts as a separate outage. Lease renewals continue while wake verifies
the image. While asleep, the sandbox consumes disk capacity
and its lease continues to run. Wake can return a retryable capacity error. New creates leave room for one
sleeping sandbox by default. Set `--wake-reserve-slots` or
`PP_NODE_WAKE_RESERVE_SLOTS` to change that count.

### After a server reboot

Hosted sandboxes keep their IDs and files. One that was asleep stays asleep. One
that was awake counts as asleep, also on a server where sleep is off. Nothing
starts by itself: the next request starts the sandbox from its disk, with a higher
`boot` and the usual `paperplanes-wake-reason`. Programs and memory from before
the reboot are gone. A sandbox whose lease ended during the reboot is expired, and
one that had stopped before stays stopped.

A sandbox may only start here if it was not started on another server meanwhile.
Only a signed [placement order](../contracts/runtime-api/hosted-placement-v1/README.md)
can do that, so the rule depends on the control plane:

- It never sent this server an order. The runtime then keeps its sandboxes by
  itself, within seconds after the start. Until then a request gets the 503 below.
- It sent at least one valid order. From then on every reboot needs a signed
  confirmation for each sandbox. Requests get a retryable 503 with reason
  `waiting_for_boot_confirmation` until it arrives.

#### Files of a sandbox that stays stopped

A hosted sandbox whose VM ended by itself stays stopped: requests get a 404, and its
disk stays on the server until the sandbox is deleted, or until
[disk release](hosted-runtime.md#finished-sandbox-disks) removes it if that is on.
Its disk counts against the free space and `retained_disk_limit_mib`. Delete the
sandbox to remove the disk. To copy files off it first, mount it read-only as root
on the server. `ID` is the sandbox ID, and the retained folder is on the sandbox
volume, usually `/var/lib/paperplanes-sandboxes`:

```sh
sudo mkdir -p /mnt/old
sudo mount -o ro,noload,loop /var/lib/paperplanes-sandboxes/retained/ID/root/rootfs-upper.ext4 /mnt/old
# copy what you need, then
sudo umount /mnt/old
```

Files that the sandbox changed or added are in `/mnt/old/upper`. Files that come from
the image are not on this disk. Do not mount it writable or move it while the sandbox
exists.

### Recovery during wake

Wake holds the sandbox lifecycle lock until an operation finishes or yields
for a retry. During that operation the sweep skips the sandbox, another wake
or sleep gets busy, and delete waits for the lock. The hosted lease remains
enforced. When wake leaves a live VM for retry, the sweep keeps it alive,
sleep stays blocked, and delete can reclaim it. An expired hosted lease
retires the VM and retains its disk.

| Point in wake | Standalone node restart | Wake retry | Host command fails | Journal write fails |
| --- | --- | --- | --- | --- |
| Requested or verifying | Find the saved checkpoint | Verify again | Keep the checkpoint | Keep the checkpoint |
| Loaded, before commit | Stop the paused loader | Load the same checkpoint | Stop the loader and keep the checkpoint. If the stop also fails, the next wake or sweep finishes it | Same as a failed host command |
| Committed, names still present | Reattach the paused loader | Remove the checkpoint names | Keep the loader | Retry the pending transition |
| Names removed, loader paused | Reattach the paused loader | Resume the same loader | Keep the loader while it can still resume | Retry the pending transition |
| Running, guest acknowledgement pending | Reattach with the uplink fenced | Repeat guest wake, up to three counted tries | Retry without counting a try | Keep the pending wake |
| Acknowledged, uplink fenced | Reattach with the uplink fenced | Open the uplink on the same VM | Report `waking` | Keep the pending wake |
| Uplink open, final journal write pending | Fence the link and verify policy | Finish wake on the same VM | Report `waking` | Keep the live VM |
| Awake with network | Reattach the running VM | Return its existing boot | Normal lifecycle rules apply | Normal lifecycle rules apply |

A saved checkpoint is removed only when a committed wake consumes it, when it
or its lease expires, when the sandbox is deleted, or when its owner accepts
the memory loss. A checkpoint whose journal is damaged cannot be loaded and is
also removed.

The table covers a standalone node restart. Other events behave as follows:

| Event | Before the names are removed | After the names are removed |
| --- | --- | --- |
| Hosted node restart | The VM stops. Wake loads the checkpoint again | The VM stops. The memory is lost and wake starts from disk |
| Firecracker exits | Wake loads the checkpoint again | The memory is lost. Wake starts from disk under the memory-loss rules |
| Guest never acknowledges wake | Not applicable | Once three tries have failed, a wake that allows memory loss stops the VM and the next one starts from disk. Without that consent the VM stays and wake asks for it |
| Host reboot | Hosted sandboxes stay asleep and start from disk at their next request, [once they may](#after-a-server-reboot). Standalone sandboxes start from disk with consent | Same |
| Upgrade hold | New wakes wait for the upgrade to finish | The upgrade waits for the wake to finish |
| Lease renewal | The wake continues with the new lease | Same |

If the host has no internet capacity left when the node restarts, a waking
internet sandbox stays fenced with its memory. Each wake retry rebuilds and
checks its firewall policy before the uplink opens.

Each sleep is backed up once when backups are on, even without a schedule. If
<code>PP_BACKUP_INTERVAL_SECONDS</code> is 0 and <code>PP_BACKUP_ON_PAUSE</code> and
<code>PP_BACKUP_ON_STOP</code> are both false, no sleep is backed up. If the disk of a hosted
sandbox has not changed, the check confirms its last backup again instead of
uploading a new one.

Memory files contain sandbox secrets. Put the sandbox filesystem on
encrypted storage when required by your environment. The runtime writes the
files with mode 0600 and deletes their names before resuming the restored
VM. Firecracker can still map the unlinked memory file until it exits.
Sleeping images are local only.

New checkpoints use a sparse memory file. On a cold boot of a guest with up to
3 GiB of memory, the runtime skips memory the guest never touched. It does so
only while the Firecracker cgroup allows no swap and uses none, and it checks
both again after pausing the guest and after the save.

A guest that woke from sleep can sleep again without a full capture. The runtime
holds the deleted image open while the guest runs. The next sleep makes a copy
that shares its disk blocks (a reflink), and Firecracker writes only memory that
changed or is still cached into the copy. The held image is never written, and
no wake can start from it. It is closed when the VM process stops or restarts.

Copies of copies would break the image into ever more pieces, which are slow to
read and to copy. When the pieces of a new image average less than 64 KiB, the
runtime rewrites each 64 KiB block that is split, before it saves the image. The
guest is paused during this, but a request can still cancel it. Such an image can
keep short runs of zeroes that a first capture would leave out.

The rewrite stops when the remaining pause time is needed to check the image. It
also measures, every 8 MiB, in how many pieces the rewritten blocks ended up. If
free disk space is broken up, that can be more than one, and it then leaves out
blocks that already have as few. In both cases the image is still correct, but
keeps more pieces. Once an image has more than one piece for each 64 KiB of guest
memory, the next sleep uses a full capture, which writes the image anew.

An automatic sleep that has no time for a full capture uses a repeat capture
instead. If its image has so many pieces that copying them takes too long as
well, automatic sleep of that VM is refused with `abort_too_slow` until it sleeps
by request, or its VM process restarts. This needs a disk without larger free areas, or
one too slow to finish the rewrite in time, again and again.

Before such an image is saved, and while the guest is still paused, the runtime
asks the kernel which pages the guest changed and compares each one with the
new image. All other parts that the new image does not share with the held one
must equal the held one. If a page differs, or the check cannot read everything,
the guest stays awake with its memory, the sleep returns a retryable `SleepBusy`
error, and the node logs an error. That VM then uses full captures until the runtime
restarts. A Firecracker process that exits during the check does not count.

A sandbox is paused for at most 120 seconds. If nothing that it could save fits in
that time, a sleep request returns HTTP 501 and names the amount of memory. An
automatic sleep is counted as `unavailable`. For a guest with up to 3 GiB, only the
memory it touched counts, or what a repeat sleep has to write. A larger guest always
writes all its memory first, also what it never used, and the zeroes are removed
later. So its size and the disk's write limit decide, with the default read limit of
500 MiB/s:

| Write limit | Largest guest above 3 GiB that can sleep |
|---|---|
| 125 MiB/s | about 10.7 GiB |
| 250 MiB/s | about 17.8 GiB |
| 500 MiB/s | about 26.8 GiB |
| 1,000 MiB/s | about 35.6 GiB |

A lower `peak_mib_per_sec` of the sandbox counts instead of the volume's limit.

Before pausing, the runtime estimates both captures from the disk's bandwidth and
operations per second. It uses the shorter one that fits the lease and the pause
limit. Without a configured limit on operations, it assumes 24 per second for
each MiB/s of bandwidth, as on a default gp3 volume. The estimate only decides
which capture starts. A save on a slower disk can use all the time that the lease
and the 120 second pause limit leave. After a repeat sleep runs out of time, that
VM uses full captures until a sleep succeeds or 15 minutes pass. A save that ran
out of time also lowers the expected speed, to what it wrote in that time or less.
That lasts 15 minutes, or until a large save shows that the disk is faster again.

Until a save has been measured, the runtime assumes 125 MiB/s. That can make it
refuse every automatic sleep of a large guest. If you configured a higher limit for
the volume, with `PP_NODE_DISK_WRITE_MIB_PER_SEC` or
`PP_NODE_DISK_BANDWIDTH_MIB_PER_SEC`, it then measures the disk for about half a
second: it writes small amounts with pauses between them to a temporary 64 MiB file,
at most once an hour. No guest is paused for this. The next attempt expects the
measured speed, but never more than the configured limit or than the slowest of the
last eight large saves. A sandbox with a lower limit of its own, from
`PP_NODE_DISK_PEAK_MIB_PER_SEC` or its profile's `peak_mib_per_sec`, is expected to
save no faster than that, and its saves do not count for other sandboxes.

Such a short measurement cannot find the limits of a cloud volume, which allow
bursts. Without a configured limit the runtime therefore keeps the assumed speed
until large saves show another one. Set `PP_NODE_DISK_WRITE_IOPS` too if the volume
does more than 3,000 operations per second. See [Disk I/O](install.md#disk-io).

Firecracker cannot stop a save, so it finishes one even if the node process is
killed meanwhile. After a restart, a standalone sandbox shows as `sleeping` until
then, for up to three minutes. Its current internet limits are set before it goes on
running with its memory. If the disk is full, it waits for space during that time.
If its VM process died too, or the wait runs out, the sandbox shows as `failed`. It
keeps its disk, and can be started from it or deleted.
Requests to it get the retryable `SleepBusy` error, except that it can be deleted.
On a slow disk a delete can return a conflict first, while the stopped sandbox
finishes its writes. The answer then has `Retry-After`, and asking again works. Neither the restart nor other
sandboxes wait. A hosted sandbox stops at a node restart, as before.

If the node cannot read a sandbox's records at startup because of an I/O error, it
does not start, and it does not stop the sandbox or remove its disk. The error in
the log of `paperplanes-node` names the folder. **Until the node starts, all sandboxes
on the server are without network**, because it takes the network links it manages
down when it cannot check who owns them. systemd tries again every two seconds, so a
passing error needs no action. Damaged records do not stop the node: the folder is
set aside with its disk.

If the error stays, run `journalctl -u paperplanes-node` and `dmesg` to see whether
the disk is failing. To start the node without that sandbox:

1. Stop the services:
   `systemctl stop paperplanes-server paperplanes-node.socket paperplanes-node`.
2. Stop the sandbox's VM, if it still runs. `ID` is the name of the folder:
   `echo 1 > /sys/fs/cgroup/paperplanes-vms/ID/cgroup.kill`.
   Its memory is lost, its disk is not.
3. Move the folder out of `jails/firecracker`, to another place on the same volume. Its
   disk is `root/rootfs-upper.ext4`. Copy that file if you need the data: once the
   services run, the API counts the sandbox as gone.
4. Start the services:
   `systemctl start paperplanes-node.socket paperplanes-node paperplanes-server`.

If the file system itself is damaged, stop every VM and unmount the volume before
you repair it.

These guests use a full capture:

- warm-template clones, until they have slept and woken once ([why](#the-first-sleep-of-a-clone))
- guests with host swap
- the first sleep of each VM after a runtime restart, unless the VM starts
  after the restart
- guests with more than 3 GiB of memory
- woken guests with a memory balloon or hot-plugged memory
- woken guests on a filesystem without reflinks
- woken guests for which a full capture is estimated to be faster

The 3 GiB limit worked around a fault in Firecracker 1.14.1. On x86 a larger guest
has two memory slots. If the first slot ended with untouched pages, a partial save
wrote the second slot at the wrong offsets. Firecracker fixed this in 1.14.2
([#5705](https://github.com/firecracker-microvm/firecracker/pull/5705)). The limit
stays until larger guests are tested without it.

#### The first sleep of a clone

A sandbox started from a warm template saves all its memory on its first sleep, and
not only what differs from the template. Firecracker finds the pages to save
by asking the kernel which ones are in memory. All clones share one template file and
its cached pages, so nearly every page counts, whether the sandbox changed it or not.
Two ways around that were rejected:

- A copy of the template for each sandbox loses the shared cache. Starts get slower
  and use more memory.
- Letting the VM process own the shared file, so that the kernel answers differently,
  would let one sandbox's VM process change the memory that others start from.

Zeroes are still left out of the first image, and later sleeps save only changes. The
copy described below could later save only the changed pages here too.

Both kinds of capture then deallocate blocks after confirming every byte in the
block is zero. This step only saves space. It stops when the remaining pause
time is needed for verification, and the image stays valid with the zeroes that
are still allocated. The file retains its original length, and Firecracker
reads holes as zeroes when restoring. No guest changes are required.

Before a wake, format 2 checks the memory file length, allocated ranges and
their bytes, and verifies the complete VM state file. Inserting allocated
zeroes in a hole also invalidates the checkpoint. The runtime checks the file
identities again after Firecracker loads the paused guest. Older releases
refuse format 2. A sandbox without a memory image is recorded as format 1, also
while its first capture runs, so a rollback can still start it from its disk.
One case remains: if the host stops just after a wake has used up the image,
an older release refuses the sandbox until the newer runtime has opened it.
The new reader still accepts format 1, including checkpoints from alpha.24 and
alpha.25. Filesystems without extent reporting continue to use format 1 and
the whole-file verification path.

The full guest memory size and VM state allowance are reserved before each
capture. Once the checkpoint is durable, the runtime charges the allocated
memory blocks and VM state. Wake uses a private mapping of the checkpoint,
so guest writes cannot grow the file. The old allocation remains charged while
that mapping lives, and the next capture reserves its own full allowance. This
also holds for a repeat sleep, although its image shares blocks with the old one.
For sparse checkpoints, the reported snapshot size includes allocated memory
blocks and the VM state length.

Configured backups clone the quiescent
writable disk and upload it in the background. Sleeping lease expiry
discards the memory image and retains the disk for final backup and release.
A hosted upgrade can carry a sleeping checkpoint when both runtimes
verify the same checkpoint and the release preserves the guest protocol,
kernel, Firecracker, and catalog formats. Start while the checkpoint and
lease have time for the required storage checks. A near-expiry checkpoint
or a sleep or wake in progress can delay or block cutover. An upgrade checks
at most 7 GiB of saved data: the full memory size of each sandbox that sleeps
with its memory, and each of their images once. Above that it is refused before
anything stops. Delete some of these sandboxes, or wake them and let them
finish. Resolve an
incompatible checkpoint while the runtime is online. If the host reboots
during a held cutover, the executor rolls back to the previous runtime and
the hosted wake path requires its usual after-reboot confirmation.

At startup, a jail with a damaged sleep record is renamed to
`<id>.quarantined-<id>` in the instances directory instead of being deleted.
It keeps its disk. If its sandbox cannot be identified from any record, no
hosted disk on that node can be confirmed missing, so quota stays held and a
drained upgrade is refused. The error names the directory. Copy the disk you
need from its `root` directory, move the quarantined directory out of the
instances directory, then retry. Apply the same procedure to an isolated
`<id>.deleting` directory named by the upgrade check. A deletion directory
with a readable `awake` marker can pass because startup retries its removal
outside the live inventory. The next check runs without a restart. Resolve any quarantined sleeper with the current runtime
before manually reinstalling an older binary. Older runtimes can treat its
disk as missing and release the disk charge.

A jail or a `retained` directory whose `vm.json` or `retain.json` is missing or
unreadable stays where it is. The node starts, stops that sandbox, keeps its
disk charge, and refuses to delete, replace or release it. `/v0/healthz` counts
it under `recovery.missing_sandbox_records` or
`recovery.unreadable_sandbox_records`, and the node log names it. To resolve it,
stop the node and repair the record, or move the whole directory out of
`jails/firecracker` or `retained` and keep it. Then start the node again.

Changing the `sleep` section in a profile file after the profile was first
registered does not change the stored policy, including turning sleep off.
Use `PUT /hosted/v1/sleep-policy`.

## Measuring on a real host

Prepare disposable standalone sandboxes whose profile allows sleep and one
additional neighbour on the same host. Run `python3 bench/sleep-wake.py
--help` for arguments. Set `PP_BENCH_RUNTIME_TOKEN` in the environment. Pass
one `--sandbox` for a single wake or multiple `--sandbox` arguments for
concurrent wakes. Repeat for 1024, 2048, and 4096 MiB on each host and storage
layout. Set the sample count high enough to report tail percentiles.

The tool records checkpoint bytes, the interval from pausing through image
sync and verification, request latency, and neighbour exec latencies against
an idle baseline. It requires memory restore on every wake. Keep VM size,
host type, and storage conditions in the run metadata.


## Testing held upgrades with KVM

Use a dedicated warm-pool test fixture with a fresh sandbox filesystem for
each case. A failed case can leave its sleeper behind. Select a single
case with `-k NAME` when reusing the host with a newly prepared filesystem.
Set `PP_TEST_SLEEP_KVM_DIR` to its
root and set `PP_WARM_POOL_TEST_JAILER` and
`PP_WARM_POOL_TEST_FIRECRACKER` to the fixture's binaries.
Set `PP_TEST_SLEEP_WRITER` to the built `pp-vmm` test executable,
`PP_TEST_RUNTIME_BINARY` to the installed runtime build and
`PP_TEST_SLEEP_CANDIDATE` to a separately built compatible runtime. The
incompatibility cases also use `PP_TEST_SLEEP_INCOMPATIBLE`, a runtime that
advertises the same capability but rejects the checkpoint. Run the
following from the repository root as a user with sudo access.

```sh
sudo --preserve-env=PP_TEST_SLEEP_KVM_DIR,PP_WARM_POOL_TEST_JAILER,PP_WARM_POOL_TEST_FIRECRACKER,PP_TEST_SLEEP_WRITER,PP_TEST_RUNTIME_BINARY,PP_TEST_SLEEP_CANDIDATE,PP_TEST_SLEEP_INCOMPATIBLE unshare --mount --propagation private env PP_TEST_SLEEP_REQUIRE_KVM=1 PYTHONPATH=install python3 -B -m unittest -v test_host_ops.CutoverTest -k executor_
```

## Run a command after every wake

Set `on_wake` in a create request or in a profile. It runs after every wake, and
not after the first start. Use it to refresh what goes stale while a sandbox
sleeps, such as connections, tokens and caches, or to start services again after a
start from disk.

```json
{
  "profile_id": "agent",
  "on_wake": {
    "argv": ["/bin/sh", "-c", "/root/after-wake.sh"],
    "timeout_ms": 30000,
    "wait_ms": 5000
  }
}
```

The command runs as root, like any command sent to the sandbox. It gets two
variables:

- `PAPERPLANES_WAKE` is `memory` if the sandbox kept its memory, and `disk` if it
  started from its disk. After `disk`, no process from before is running.
- `PAPERPLANES_BOOT` is the boot number, which grows with each start from disk.

`argv` names a program and its arguments, and no shell reads it. It can hold up to
64 arguments and 8 KiB. The image needs the `env` program, which practically every
image has.

Requests wait for the command, but at most `wait_ms`: 5 seconds by default, 10
seconds at most, and 0 to not wait. Then they run beside it. A request never uses
up its own time to start by waiting. The wake call itself returns at once. The
command is stopped after `timeout_ms`: 30 seconds by default, 5 minutes at most.

The command counts as a running command, so the sandbox stays awake until it ends.
A process it leaves behind counts as background work, which keeps the sandbox awake
unless `allow_background` is set.

`GET /v0/sandboxes/{id}/power` shows the last run under `on_wake`: its `status`,
`source`, `boot`, `exit_code`, `duration_ms` and the last 4 KiB of its output. A
command that fails does not fail the wake. The status is one of:

- `pending` or `running`
- `succeeded`, for exit code 0
- `failed`, for any other exit code or if it could not start
- `timed_out`
- `interrupted`, if the server stopped while it ran

The command starts at most once for each wake. If the server stops before the
command started, it starts when the server is back. If the server stops while it
runs, it may have finished, and it is not run again.

A sandbox keeps the command it was created with. A changed profile applies to new
sandboxes. One restored from a snapshot gets its profile's command. A command
applies from the next sleep, so a sandbox that already slept when the server was
upgraded wakes without it. Hosted clients see the result in lists requested with
`power=1&on_wake=1`, from servers that report `sandbox_on_wake`.
