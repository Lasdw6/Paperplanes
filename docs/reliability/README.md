# Release reliability checklist

Before the tag, run the AWS module's plan test. GitHub Actions are off, so nothing runs it for you:

~~~sh
python3 -B deploy/terraform/aws/tests/plan.py
~~~

1. Tag the exact runtime or Pilot candidate. The Depot release workflow builds the assets from the tag and stages them in a GitHub draft. Download the draft assets with `gh release download VERSION` and compare `SHA256SUMS` with the checksums in the build log. Keep the tag and draft assets fixed while collecting evidence.
2. Install those assets on an empty, dedicated KVM host. For the runtime, check out the candidate tag and use the [runtime installer](../install.md) with the locally verified assets. Install Pilot using its release archive, and enroll it as a dedicated test host through the [Pilot install guide](https://github.com/Lasdw6/paperplanes-pilot/blob/main/docs/install.md). Record the exact versions and hashes of both installed binaries.
3. Complete the [reboot preflight](#reboot-preflight), then calibrate density and run the soak from the same [in-region EC2 runner](../../bench/reliability/README.md#in-region-release-runner). The runner is separate from the fixture and reaches its API over a private connection with TCP RTT p95 at most 5 ms. Use at least 24 hours and size the calibrated workload and duration to exceed 100 steady sandbox-hours. Cover the full fault matrix and hold automatic package changes on both machines for the soak window. Use the six-hour plan below for a first validation run.
4. On an empty, dedicated hosted fixture, configure the [hosted management listener](../hosted-runtime.md) with the agent profile and a lease maximum of at least 24 seconds. Run the lease probe below using separate lifecycle and customer-delete token files. Use test credentials for the dedicated account and fixture. On the isolated Linux fixture, build the runtime library tests with `cargo test -p pp-server --lib --no-run`. Run [the managed internet switch check](../../install/test-sandbox-type-internet.sh) as root with the resulting test executable to verify the real helper and the shipped systemd restrictions. Record the switch results in the release evidence.
5. Store the soak, lease, fault, and host evidence where reviewers can access it. Link failures to issues with the relevant run ID, expected and observed behavior, and a reproduction. Keep the first run alongside any repeats. Record any owner decision on a release with a flagged or incomplete gate in the report. The evidence remains pending until the gate passes.
6. Generate the runtime and Pilot reports in one `report.mjs` invocation with the same evidence and metadata. Use `--pilot-output-dir` for the Pilot checkout's `docs/reliability` directory. Submit each report at `docs/reliability/VERSION.md` in a PR. Once the applicable report is on `main`, dispatch the Release workflow with that version. It verifies the report against the tag and staged checksum, attaches it to the draft, and publishes the release.

Use [the drained upgrade procedure](../install.md#upgrade-a-standalone-runtime)
for a predecessor without matching live compatibility. Schedule the
[live upgrade scenario](../../bench/reliability/README.md#fixed-count-live-upgrade-on-bare-metal)
when both artifacts publish matching compatibility. The release gate scores
any scheduled live upgrade using its rollback and VM continuity evidence.

See the [alpha.31 AWS checks](../validation/v0.1.0-alpha.31.md) for the open
sleep, backup, and server-removal validation.

### Upgrading from runtime v0.1.0-alpha.23 to v0.1.0-alpha.24

Alpha.24 keeps retained disks through compatible same-schema upgrades, supports
sandbox types, and retries owed backups. Sandbox sleep support is off by default.
Alpha.23 uses SQLite schema 9 and alpha.24 uses schema 14. This upgrade requires
a drained server. Record a schema-9 database backup and verify rollback restores
it before the alpha.23 runtime starts. A newer executor can keep verified
retained disks in a drained upgrade, but the shipped alpha.23 executor runs
the first upgrade and requires its retained-disk blockers to clear.

### Upgrading from runtime v0.1.0-alpha.24 to v0.1.0-alpha.25

Alpha.25 fixes networking and saved memory after a sandbox wakes, and can
restore a sandbox under its own ID. Sandbox sleep support stays off by default.
Alpha.24 uses SQLite schema 14 and alpha.25 uses schema 15, so this upgrade
requires a drained server. Upgrade every server and the backup cleanup tool
that share a bucket before restoring a sandbox under its own ID.

## Reboot preflight

Before installing on a new EC2 bare-metal fixture, record its AMI, kernel,
kernel command line, and boot ID. Connect to the fixture over SSH, wait for
cloud-init to finish, and reboot from the guest after flushing pending writes.

~~~sh
sudo cloud-init status --wait && sudo sync && sudo systemctl reboot
~~~

Wait for cloud-init and `sync` to succeed before issuing the reboot. Use the
same sequence for the installed preflight. Allow at least 30 minutes for SSH
to return with a different `/proc/sys/kernel/random/boot_id`. Record elapsed
time and poll the system, instance, and attached EBS status checks. AWS
documents that the [system check can fail temporarily during a bare-metal restart](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/monitoring-system-instance-status-check.html#system-status-checks).
Keep the observation window open even if the system check reports impairment.
If a new boot ID never appears, record the last checks and console output
and investigate before starting density calibration.
Save `aws ec2 get-console-output --instance-id "$INSTANCE_ID" --latest --output json`
before the reboot, during an extended outage, and when the host returns or
the observation window ends. Record when each capture was taken and check
its contents for evidence of the current boot.

For the installed preflight, use dedicated block devices for the reflink-enabled
XFS sandbox mount at `/var/lib/paperplanes-sandboxes` and the ext4 SQLite state
mount at `/var/lib/paperplanes/server`. Add both filesystem UUIDs to
`/etc/fstab` with `nofail` so a missing data volume does not block the OS
from reaching SSH. Use `errors=remount-ro` for the dedicated ext4 state
volume. The installer gates the API on the configured writable UUID and runs
an offline filesystem check before remounting it after a fault. When validating
an older release whose installer lacks a server mount dependency, add one with
`sudo systemctl edit paperplanes-server.service`:

~~~ini
[Unit]
RequiresMountsFor=/var/lib/paperplanes/server
~~~

Run `sudo findmnt --verify` before rebooting. After SSH returns with a new
boot ID, use `findmnt --mountpoint` for each path and compare the mounted
filesystem type and UUID with `/etc/fstab`. Verify the [installed runtime services
and authenticated inventory](../install.md#verify-the-installation) before
density calibration. If the fixture uses a boot memory cap, repeat the check
after applying it and record the effective kernel command line and memory.
The preflight observation window is separate from the soak fault matrix's
recovery thresholds.

For a device-mapper state fixture, create the linear mapping at a nonzero
offset on a fresh backing device and format the mapper. Verify that the
filesystem's `/dev/disk/by-uuid` link resolves to the mapper after reboot.
Run `crash-host` from the external runner and let the crash hook release its
offline-disk guard. Verify that the same UUID returns writable and fresh
create and exec round trips finish within 180 seconds of observing the new
boot ID over SSH. Record platform return and
end-to-end recovery separately. Run the [dedicated SQLite I/O fault test](../../bench/reliability/README.md#fault-matrix)
and record mapper restoration, the writable mount, fresh writes within 60
seconds of mapper restoration, and `PRAGMA quick_check`. During measurement,
leave the mount, udev, and API service recovery to the installed units.

## Monthly availability evidence

The target is 99.9% per UTC calendar month for a self-hosted deployment with at least two On-Demand hosts across availability zones. A single host or Spot host carries no availability SLO. Measure from an external runner through the deployment's normal routing. Schedule one fresh create and verified exec probe each minute. Count failed and unobserved minutes against the budget. For a 30-day month, 0.1% is 43 minutes 12 seconds.

Pass `--availability fleet.json` with the full month's probe record when available. Supply `month` in `YYYY-MM` format, `hosts` with distinct `id`, `zone`, and `purchase_option: "on-demand"` fields, and `good_minutes`, `failed_minutes`, and `unobserved_minutes`. The three counts must cover the full month. Link the raw evidence with `evidence_url`. Keep this fleet result alongside the separate request SLIs, survival exposure, and fault measurements from the single-host soak.

## Six-hour validation

Use at least three calibrated lanes for simultaneous CI churn, long-lived agents, and parked sandboxes. When the host calibrates at two lanes, report that the long-lived lane alternates between agent and parked work. The runner and host clocks should agree before starting. Verify that both the dedicated sandbox mount and the SQLite state mount return after reboot using the [reboot preflight](#reboot-preflight). Confirm the sandbox mount before offline disk inspection. Keep the runner off the fault host. Check that Pilot is connected before testing its restart and partition.

Save the following as a fault plan. For the last entry, install `hooks.py` on the runner. Its crash configuration names the same SSH endpoint as the soak and the absolute installed paths to host-side `host.py` and `disk-check.py`. For a 24-hour release run, add the remaining scenarios from the fault matrix with their respective adapters and time budgets.

~~~json
[
  {"name":"kill-server","at":900},
  {"name":"restart-server","at":2700},
  {"name":"restart-pilot","at":4500,"hold":75},
  {"name":"pilot-loss","at":6300,"hold":75},
  {"name":"near-full-sandboxes","at":8100,"hold":75},
  {"name":"host-memory-pressure","at":9900,"hold":75},
  {"name":"guest-oom","at":11700},
  {"name":"clock-skew","at":13500,"hold":75},
  {"name":"crash-host","at":15300,"hook":["/usr/bin/python3","/path/on/runner/hooks.py","crash","/path/on/runner/crash.json"]}
]
~~~

~~~sh
node bench/reliability/run.mjs --density density-agent/report.json --seconds 21600 \
  --host "$BENCH_SSH" --host-script /usr/local/libexec/paperplanes-bench/reliability/host.py \
  --fault-plan six-hour.json --out soak --approve-faults --approve-delete-created
~~~

## Lease probe and report

The lease probe configuration contains the fields below. Use the private loopback address or an SSH tunnel to it. Check that the hosted inventory is empty. The probe creates and deletes only its own labeled test sandboxes. It measures the management API on the installed runtime.

~~~json
{
  "management_url": "http://127.0.0.1:8081",
  "runtime_version": "v0.1.0-alpha.15",
  "account_id": "reliability-account",
  "host_id": "release-test-host",
  "profile_revision": "rev-1",
  "lifecycle_token_file": "/private/lifecycle.token",
  "customer_delete_token_file": "/private/customer-delete.token"
}
~~~

~~~sh
node bench/reliability/lease.mjs --config hosted.json --trials 10 \
  --out lease.json --approve-delete-created
node bench/reliability/report.mjs --version "$RUNTIME_VERSION" --soak soak/report.json \
  --lease lease.json --metadata release-metadata.json \
  --pilot-output-dir "$PILOT_CHECKOUT/docs/reliability"
~~~

The generator uses [the report template](template.md) and reads the Pilot report version from `pilot.version` in the shared metadata. Commit the metadata to the evidence bundle and link it from both reports. Keep private probe configuration and credential files outside the committed evidence. Set `runtime_version` to the installed release on the hosted lease fixture. Run the lease trial during the verified soak or within 24 hours before or after it.

For a pending report, pass `--fault-retry report.json` for each repeat on the same host and runtime build. The report displays both observations and keeps the steady-state SLIs from the original soak.

For a pending report, use `--interrupted-soak report.json` to include prior host-loss observations on the same runtime build. A terminally interrupted primary soak leaves release evidence pending. Accepted reports use a single replayed soak and reject supplemental run inputs. Their exec-tail analysis uses the verified archive. Pending reports can use `--exec-events` to analyze a separate JSONL or gzip-compressed JSONL file.

| Key | Value |
| --- | --- |
| `runtime` | `version`, source `commit`, `binary_sha256` of the installed runtime, `artifact_sha256` of the release `paperplanes` asset, and `guest_image_sha256` of the installed image |
| `pilot` | `version`, source `commit`, `binary_sha256` of the installed Pilot, and `artifact_sha256` of its release archive |
| `host`, `runner`, `firecracker` | Instance types and storage/network characteristics, runner location, and Firecracker version |
| `evidence` | HTTPS links for `soak`, `lease`, and related artifacts such as density, events, host snapshots, and cleanup audit |
| `issues` | Object from failed fault name to issue URL |
| `follow_ups` | Object from follow-up label to issue URL, including diagnostics associated with passed faults |
| `exec_workload` | Observed commands behind the phases that make up the exec tail when raw events are provided |
| `owner_decision` | HTTPS link to the owner's explicit acceptance and rationale for a flagged or incomplete gate |
| `spend_usd`, `spend_basis`, `notes` | Cost, how it was measured or estimated, and observation limits |

Publication requires an accepted report backed by a replayed release gate PASS, verified hosted lease trials, and matching build provenance. The report records the gate and missing evidence for pending runs.
