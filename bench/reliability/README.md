# Paperplanes release reliability

Measure the self-hosted data plane for each release on a named host, storage configuration, runtime build, guest image and runner path. The [release checklist](../../docs/reliability/README.md) turns the measurements into the versioned report. Repeat the measurements when those conditions change.

## Check permanent node loss

Prepare a dedicated standalone source node and a separate replacement
endpoint. Both need the same [S3 backup](../../docs/state-backup.md)
configuration, compatible Firecracker guest assets, and the same workload
profile. Use a dedicated bucket prefix and disable scheduled and lifecycle
exports for the measurement. Reserve room for the victim, its neighbour,
and one create probe. Choose a payload size and export rate that produce
enough successful observations in both windows.

Run from a machine that survives the fault. Set
<code>PP_BACKUP_BENCH_SOURCE_TOKEN</code> and
<code>PP_BACKUP_BENCH_REPLACEMENT_TOKEN</code> to the two standalone admin
tokens through the runner's secret store.

~~~sh
python3 -B bench/reliability/node-loss.py \
  --source-url "$SOURCE_URL" --replacement-url "$REPLACEMENT_URL" \
  --profile agent --payload-mib 128 --baseline-seconds 30 \
  --replace-hook /absolute/path/to/dedicated-replacement-hook \
  --out node-loss-run --approve-node-loss
~~~

The hook receives the run UUID and inherits only <code>PATH</code> and the
standard locale settings. Configure provider access in the hook, for example
with an instance role or an explicitly selected local AWS profile.
The hook must abruptly stop the dedicated source, destroy its sandbox and
SQLite volumes, and start a replacement with fresh storage. Verify those effects in the hook before returning JSON on stdout
with <code>source_identity</code>, <code>replacement_identity</code>, and
<code>source_storage_destroyed</code> set to <code>true</code>. Record
resource IDs and the kind of isolation used. The harness verifies that the
source API is unreachable, the replacement inventory is empty, the
replacement can discover the manifest, and the restored sandbox has a new
ID with the source labels. It reads back the pre-capture marker and checks
the SHA-256 of the workload's payload after boot. A second, acknowledged
write after the snapshot demonstrates the potential data loss.

The report includes two controller-clock bounds for RPO at the time the
fault was requested, using the start and end of the capture request.
RTO runs from the replacement-hook invocation through a successful file
read and payload checksum. The report also gives the restore and
verification time separately. Compare baseline create and neighbour exec
p50 and p99 with the corresponding export window. Record successful
sample counts, errors, payload size, and upload bytes with the latencies.
Use the minimum sample count to reject short windows.

When running on AWS, verify that <code>aws sts get-caller-identity --profile
pprplanes</code> shows the dedicated test account. Use <code>us-east-2</code>
and tag all temporary resources with the run UUID. Replace the account ID
with <code>000000000000</code> in published evidence.
Set volumes to delete on termination and use an independent shutdown
backstop. Use standalone tokens with no production-console enrollment.
Tear down the source and replacement instances, their EBS volumes,
interfaces and any dedicated network, access, or S3 resources. Verify
deletion and save the result in a separate teardown audit file.

## Check hosted lease recovery

Run `test-hosted-leases.mjs` on a dedicated Linux KVM test host with a private
mount and network namespace. Mount a clean tmpfs at `/run`, mount sysfs and
cgroup v2 in the namespace, bring up loopback, and enable IPv4 forwarding.
Pass paths to the built runtime, the `hosted_lease_kvm` integration test binary,
an empty root-owned disk directory on a separate filesystem from `/run`, the
installed guest assets, and the pinned Firecracker and jailer binaries.
Build the API fixture with `cargo test -p pp-server --test hosted_lease_kvm
--no-run`. The fixture supplies the same hosted management routes as the
runtime and runs in a separate, killable process. The test injects a lost
lease update acknowledgement on the private Unix socket after the node
persists it. It checks that losing the API response preserves a live extension,
and that losing the node stops compute and rejects an unacknowledged extension
when the VM shut down early.

## Run the soak

Install the Node client dependencies before running the reliability JS suite from the repository root.

~~~sh
npm ci --prefix clients/node --ignore-scripts
node --test bench/reliability/*.test.mjs
~~~

Use the [stock installation](../../docs/install.md), its bundled `agent` profile and a dedicated empty fleet. Keep the stock admission limits, warm and network pools, disk settings, guest settings and restart policy. Synchronize the runner and fixture clocks. Install the host scripts under a root-owned directory, retaining their `density/host.py` and `reliability/host.py` paths. Keep `packages.sh` beside the reliability host helper. The runner needs noninteractive SSH and `sudo -n` for those helpers.

### In-region release runner

Use a small, dedicated EC2 Linux runner in the fixture's VPC and Availability Zone for both release density and the entire soak. The runner and metal fixture must be distinct instances. Enable IMDSv2 on both. Pin the same clean harness revision on the runner and deploy its host helpers to the fixture. Run the harness from a service on the runner so an operator disconnect cannot interrupt it. Use private SSH to the fixture for control and telemetry. The CI, agent and parked workload lanes, recovery probes, fault orchestration and hosted lease probe run from the independent runner. [EC2 instance metadata](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/ec2-instance-metadata.html)

Publish a dedicated HTTPS listener on the fixture's **primary private IPv4 address** in front of the stock loopback API. Use a certificate with that IP in its SAN and trust the benchmark CA on the runner with `NODE_EXTRA_CA_CERTS`. Restrict the listener's security-group ingress to the runner's security group. For example, install this server block in a fixture-local NGINX with the paths and private address filled in. Use the same listener for density and soak and enable it across fixture reboots.

~~~nginx
server {
    listen FIXTURE_PRIVATE_IPV4:8443 ssl http2;
    ssl_certificate /path/to/fixture.crt;
    ssl_certificate_key /path/to/fixture.key;
    include /etc/nginx/paperplanes-reliability-storage-fault.conf;
    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Connection "";
    }
}
~~~

Install [the storage fault include](nginx-storage-fault.conf) at the path in the example. It marks only the proxy's own upstream 502 and 504 responses and strips that header from responses forwarded from the runtime. Validate the listener with `nginx -t` and the runner's authenticated API inventory after the fixture reboot preflight. Apply the [density keepalive settings](../density/README.md#proxy-transport). Set `PP_BENCH_URL=https://FIXTURE_PRIVATE_IPV4:8443`. Both release commands verify the two placements through IMDSv2 and take 20 fresh TCP handshakes from the runner's private IP to the API endpoint. The runner reads the kernel's TCP RTT from each connected socket. Their nearest-rank p95 must be at most 5 ms. Density resume and the soak must use the same qualified path as calibration. Soak replay verifies the archived density, start and finish observations. The report records runner and fixture placement plus RTT without storing their private addresses. Latency SLIs measure the API requests end to end over this private path, including fixture TLS termination.

For `runner-loss`, partition only the runner's traffic to the fixture API address and port. Keep control SSH working so the existing independent fixture-loopback sentinel probe can verify continuity during the partition. The Pilot loss hook still partitions only the fixture Pilot service's Console gateway traffic. Validate both routes during preflight. Use `--local` or an SSH API relay for diagnostic runs outside release mode.

Tag the runner, its security group, volumes, ENIs and any Spot request or key pair with the same `Run`, `Purpose`, and `Owner` as the fixture. Track both instance IDs in a supervisor outside the pair. Set the no-progress watchdog from fixture and runner progress. Record the teardown trigger before terminating either instance, and keep the diagnostic hold for failures after preflight. Retry AWS monitoring and credential failures independently of the progress watchdog. Use runner storage that survives fixture faults and copy the checkpointed evidence over an encrypted channel to independent storage before tearing the runner down. Terminate each instance when its work is complete, and reconcile tagged instances, volumes, security groups, key pairs, ENIs and Spot requests after teardown.

After installing dependencies, run `sudo bash bench/reliability/packages.sh hold` on the runner and run the installed copy on the fixture. The guard masks Ubuntu's automatic update units across reboots, holds unattended-upgrades and needrestart, and puts needrestart in list-only mode. Release runs verify the guard and check for package activity before and after the soak. Use `--package-guard` for rehearsals. If the runner stops unexpectedly, collect `packages.sh status` and its stderr on both machines before restoring. Run `sudo bash packages.sh restore` on both machines after the final checkpoint.

~~~sh
npm ci --prefix clients/node --ignore-scripts

node bench/density/run.mjs agent --gate-sizing --release --host "$METAL_SSH" \
  --host-script /usr/local/libexec/paperplanes-bench/density/host.py \
  --out density-agent --approve-delete-created

node bench/reliability/run.mjs --density density-agent/report.json \
  --fraction 0.8 --seconds 86400 --host "$METAL_SSH" \
  --host-script /usr/local/libexec/paperplanes-bench/reliability/host.py \
  --out reliability-agent --fault-plan /path/to/faults.json \
  --pilot-archive /path/to/pilot-linux-x86_64.tar.gz \
  --approve-faults --approve-delete-created --release --runtime-release "$RUNTIME_VERSION"
~~~

For Pilot release evidence, keep the exact staged archive on the runner and pass it with `--pilot-archive`. The runner uses authenticated `gh` to verify the archive's release attestation for the tag reported by the Pilot executable. It matches the archived binary against the running service and records Pilot's build identity in the run manifest and soak events. Pilot publication requires matching release metadata and matching observations at both soak boundaries. The archive and GitHub CLI are optional for runtime-only publication.

Supply `PP_BENCH_URL`, `PP_BENCH_OPERATE_TOKEN` and `PP_BENCH_ADMIN_TOKEN` through the runner's secret store. The soak checks the runtime hashes, stock profile, kernel and sandbox filesystem against the density report. It creates a canary to verify the sampled host and runtime API match. Target concurrency is `max(1, floor(knee.last_pass × fraction))`. Preserve whether the knee was bracketed or is a lower bound. Use 24–72 hours and the default density hold for release runs. Local runs can use `--hold-seconds 20 --baseline-trials 5` and a 30–60 minute soak.

Release calibration requires `agent --gate-sizing --release`. The sizing policy uses guest health, exec latency, fixture setup latency, and the median time of completed install and test cycles to select the knee. The density report records concurrent create latency separately.

For a live upgrade, install and calibrate the baseline before the soak. Schedule the upgrade as the first fault. Set `--seconds` to leave at least 24 measured hours and 100 steady sandbox-hours on the successor after the install commits. Keep enough time for the upgrade itself and later fault windows. The collector takes the binary digest and compatibility report from each running service's executable at soak start, immediately after the upgrade, and at soak finish. Host samples track the backing executable throughout the run. The report names the baseline as the upgrade source and binds publication to the measured successor.

The authenticated release catalog and attested compatibility files establish the newest compatible published predecessor, including published prereleases. A release with a compatible published predecessor requires its live upgrade. When every older published release is incompatible, `--staged-runtime-baseline TAG@COMMIT:SHA256` permits an older compatible draft. Use its exact attested tag, source commit, and runtime binary SHA-256. Replay checks the recorded publication states and compatibility evidence, then verifies the pin against the baseline the runner measured. The report identifies the staged draft and includes its commit and digest.

Both running services must be observed at least every 35 seconds outside verified service outages. Coverage is measured from the earlier request to the later observation's completion. The successor's first verified runtime build opens coverage at the request, and the first complete identity observation at or after the measurement boundary closes it. Measured time on the successor begins when the initial verification completes. A sample taking more than 35 seconds fails identity verification, and longer gaps contribute neither runtime hours nor steady sandbox-hours.

A lane holds at most one acknowledged sandbox. About 60% of lanes churn CI-style sandboxes that install and verify a fixed offline Debian package and run the density CPU test. Agent lanes run four to six hours with periodic execs and deliberate customer-deadline probes. Parked lanes hold 30 minutes, pausing via the API and occasionally resuming to verify a durable marker. Local runs compress dwell times. One or two lanes share roles in time. Use at least three lanes for simultaneous coverage of all roles. The gate measures overlap among live CI and agent sandboxes and parked sandboxes during verified paused intervals. The report gives the theoretical maximum sandbox-hours for the selected load and duration. Three lanes over 24 hours can yield at most 72 sandbox-hours. A stock fixture that passes density at three lanes can try a 48-hour run at that calibrated load, leaving 44 theoretical sandbox-hours for fault windows and between-sandbox gaps. Keep one additional admission slot for probes. At five lanes, a 24-hour run has up to 120 sandbox-hours. Record the actual steady exposure and SLI results.

`events.jsonl` records each API attempt and fault event. `host.jsonl` records host samples. The runner checkpoints `report.json` and `summary.md` every 30 seconds and after faults. Store raw reports with the density evidence. The runner cleans up only its labeled sandboxes, including late create acknowledgements. If the runner is interrupted, use its run UUID and the same dedicated API.

~~~sh
node bench/reliability/run.mjs --cleanup-run "$RUN_ID" --approve-delete-created
~~~

### Record verified host loss

Pass `--host-state FILE` to accept a terminal host-state update from an independent observer on the runner. Start with a fresh path. Once the provider or the host control channel verifies the instance was lost, atomically rename a JSON file into place using the run UUID printed by the harness.

~~~json
{
  "run_id": "<soak run UUID>",
  "cause": "spot-reclaim",
  "interrupted_unix_ms": 1780000000000,
  "notice_status": "observed"
}
~~~

Use the effective interruption time in Unix milliseconds, with synchronized clocks. The supported causes are `spot-reclaim`, `backstop-termination`, `host-terminated`, and `host-stopped`. The optional notice status is `observed`, `not-observed`, or `unknown` (the default). A notice by itself leaves the run active. So do SSH failures and runtime API errors while the observer has supplied no terminal state. An invalid update, including a loss time at or before the latest successful host sample, stops the run with a host-state error.

On verified terminal loss, the runner checkpoints the measured window through the interruption, stops sampling and issuing requests, and marks final cleanup evidence unavailable. The report records the cause, time, last live host sample when available, notice status, and affected operations. Raw events retain the observed request outcomes. Preserve the interrupted attempt and use On-Demand capacity for the replacement release run when quota permits.

## Raw evidence archive

When a run finishes, its output directory contains the `events.jsonl.gz` and `host.jsonl.gz` observation streams, including the final cleanup checkpoint when collected. The uncompressed streams remain available during the run. Keep both compressed streams with `report.json`, `summary.md` and `run-inputs.json`. Each evidence type has its own allowlist of typed fields. Free-form diagnostics and mount paths are stored as digests. Mount records carry a separate validated instance ID for resource reconciliation. The report binds all three archive files to their SHA-256 digests. The manifest records the Git revision when available and the SHA-256 of the deployed host helper. Dirty checkouts record fingerprints of every changed path and file content. Release evidence requires clean provenance and verified hook fingerprints. Fingerprints cover the executable, scripts, command identities and canonical public adapter settings. Commands with opaque arguments are unverified. For the runner and crash adapters, supply local copies of the remote scripts at the configured absolute paths and set `remote_script_sha256` by script field name. The adapter checks the remote digests before running.

Decompress the streams for inspection or reanalysis with `gzip -dc events.jsonl.gz` and `gzip -dc host.jsonl.gz`. Recovery round trips link through `attempt_id` in the probe, create and fsynced exec records. The publisher requires the event and host streams beside the report and derives the gate from their observations. Earlier archives without those observations remain report-only. Replay requires the format from `run-inputs.json` or `report.json` and equal, well-formed expected and observed digests on both probe and heartbeat markers. The report records the final steady-state cutoff at verified recovery separately from the fault's reconciliation end, so replay can classify workload requests that arrived while reconciliation was still running.

Release runs archive a bounded diagnostic window for each fault in `events.jsonl.gz`. Look for fault events with `outcome: diagnostics` for server, node and Pilot unit journals, the kernel journal and the fixture proxy error log. Entries retain timestamps, recognized diagnostic categories and original message digests. Free-form message contents stay off the archive. Enable persistent `journald` storage on the fixture to keep pre-reboot entries available for the reboot and crash fault windows.

## SLIs and initial targets

Use the all-run and steady-state windows. The steady-state calculation excludes the interval from effective injection through verified recovery. Attribute attempts that overlap a fault window to that fault, including requests already in flight when injection starts. Both SLI windows exclude failed attempts that overlap a verified host reboot. On terminal loss, both windows end at the interruption time. Transport failures after the last successful host sample and observations after the interruption are counted under host loss. Earlier failures and HTTP error responses received before terminal loss stay in the SLIs. The reboot fault still measures recovery and integrity. Workload API counters count individual HTTP attempts. The fault matrix counts dedicated probe requests separately from workload SLIs and sandbox-hours.

For a fault that deliberately loses a VM, the workload lane stops sending guest operations at dispatch. For `kill-vmm`, the runner inventories the fleet while workload lanes continue normally, then identifies eligible seeded victims with a separate sentinel. The built-in injector receives one victim. A custom hook can select any eligible victim and reports which VM it removed. Replay v6 attributes a typed `410 sandbox_dead` to the planned loss when the request started at or after dispatch and host samples confirm loss of that exact sandbox under a passing fault. Other 410 responses remain failures, including responses within a reboot window and those for guests expected to survive a reattaching node restart.

| SLI | Formula and collection | Initial target |
| --- | --- | --- |
| Create success | `successful creates / (attempts − capacity rejections)`. A success is HTTP 201 with a running sandbox ID and the expected run label. Capacity rejection is HTTP 409 with code `capacity_exceeded`. Other HTTP and transport errors consume budget. | ≥99.9% steady state |
| Capacity rejection | `capacity rejections / create attempts`. Keep API scope and details for attribution. | ≤0.1% steady state at the declared load |
| Create latency | Measure successful requests through response decoding with the runner's monotonic clock. Sort N observations and take the one-based rank `ceil(p × N)`. Report p50, p95, p99, and p99.9 in milliseconds with N. The create table also shows success over all attempts, including capacity rejections. | p50 / p99 / p99.9 ≤300 / 1,000 / 2,500 ms steady state |
| Exec success and latency | Divide verified completions by attempts and report p50 / p95 / p99 over their observed durations. HTTP 200 with exit 124 counts only in the explicit customer deadline probe. Transport timeouts and incorrect exit/output consume budget. | ≥99.95% steady state |
| File transfer success | Count upload HTTP 204 and download HTTP 200 with exact byte equality. CI lanes and agent heartbeats transfer a 64 KiB binary payload. Show upload and download counts separately. | Report every failure |
| Delete success | Divide HTTP 204 acknowledgements by DELETE attempts during the window. A 404 establishes absence for cleanup and has its own counter. | Report every failure |
| Hosted lease extension | A scoped PATCH confirms the exact cutoff and next revision. The same sandbox reports running after its original cutoff and expired after the extended cutoff. Count these outcomes over PATCH attempts and report setup and cleanup errors separately. | Report every failure |
| Control-plane outage continuity | While Pilot is confirmed disconnected, count successful authenticated exec and file requests to agent sandboxes already running at fault start. Require a verified marker heartbeat from every sentinel, including after Pilot reconnects. The probe uses the runtime API over the private fixture listener. | 100% of attempts and sentinels |
| Sandbox survival | `1,000 × unexpected deaths / sandbox-hours`. Sum time from create acknowledgement through intended deletion, confirmed VM loss, or the end of the window. Include paused VMMs. Two consecutive host samples with a missing VMM confirm a loss and place it at the first absence. A VMM disappearance after an intended benchmark delete is a retirement even if the API could not acknowledge it. Separate planned fleet losses. | ≤1 unexpected death per 1,000 steady sandbox-hours |
| Recovery | Elapsed wall time from injection, from releasing an intentionally held impairment, or from observing the new boot over SSH, through the third consecutive fresh create and fsynced exec after the last failed probe. A continuously serving fault can report zero outage when a fresh round trip succeeds during the confirmed impairment and the post-fault recovery check passes. | Scenario-specific below |
| Resource leaks | Count resources remaining after the 30-second post-fault reconciliation window and after final cleanup. Join logical sandbox IDs to physical instance IDs. Check VMMs, jail mounts and directories, cgroups, SQLite active/pending rows, TAP/netns slots, host veths and node disk credit grants. During churn, count unacknowledged rows once they have remained active at least 30 seconds. At the final idle checkpoint, count every active row with the run label and no acknowledged ID. Report tombstones separately from active reservations. | Zero residuals |
| Crash disk integrity | `passing writable disks / disks with acknowledged marker fsync`. Sync a unique marker and its containing directory, then verify its digest. On the next boot, inspect offline copies before the node runs. Replay the guest journal, require a clean `e2fsck -fn` result and compare the hash. A missing disk fails. | 100% |

A zero denominator is missing evidence. With zero observed deaths, report the one-sided 95% Poisson upper rate `−ln(0.05) × 1,000 / sandbox-hours` alongside the observed rate.

### PASS requires

| Gate or fault outcome | Positive evidence required |
| --- | --- |
| Release eligibility | Release mode, clean source revision, current archive format and matching archive digests, deployed helper digest, and verified fingerprints for every configured adapter. |
| Soak and workload coverage | At least 24 measured hours, 100 steady sandbox-hours, and simultaneous CI, agent and verified paused parked exposure. A live upgrade starts the successor's measurement window when the running successor is verified. Successful pause and resume responses establish parked intervals. |
| Create success and capacity | At least 1,000 successful measured creates, at least 99.9% success after capacity rejection, and at most 0.1% capacity rejection. |
| Create latency | Measured p50, p99 and p99.9 at or below 300, 1,000 and 2,500 ms. |
| Exec and survival | At least 2,000 measured execs, at least 99.95% verified success, and at most one unexpected death per 1,000 measured steady sandbox-hours. |
| Transfers, delete and pause transitions | Successful observations of upload, download, delete, pause and resume, with no failures. A confirmed delete 404 may establish absence. |
| Completion, clone-init and final checkpoint | Completed uninterrupted run, successful clone-init validation, no run, cleanup or steady telemetry errors, and readable final resource inventories with no residuals. |
| Publication archive | Nonempty event and host streams bound to the manifest by digests, with observations through the declared soak duration and a post-cleanup checkpoint. The manifest run ID must match both soak boundary events, and its schedule must match the observed fault starts, injections and completions. |
| Publication replay | Recompute steady SLIs, workload exposure, every fault outcome and final reconciliation from the streams. Require a replayed release PASS and agreement with the report. Render measurements and timings from replay and show the environment from the archived density inputs. |
| Publication hosted leases | Each planned trial proves the original cutoff, the acknowledged extension and its revision, survival past the original cutoff, expiration after the extended cutoff, and successful cleanup. The recorded runtime version must match the release, and the lease run must start and finish within the soak window plus 24 hours on either side. |
| Publication release artifacts | Replay verifies matching node and server binaries throughout the tested release's measurement window and binds the release version and SHA-256 to the measured binary. The release metadata identifies the runtime and Pilot builds and the guest image, and links the soak and lease evidence. |
| Every fault | Verified application, three consecutive supported recovery trips within the scenario budget, a complete reconciled audit with zero residuals, balanced launch credits, and SQLite `quick_check` equal to `ok`. A held interval requires confirmed bounds. An adapter that applies and restores a fault must verify restoration. |
| `kill-node`, `restart-node` | Target generation captured before dispatch and a distinct ready generation afterward. When the measured runtime reports `v2-reattach-*`, every pre-fault sandbox keeps its Firecracker PID, process start time, and guest boot ID, and returns a successful exec within the command-gap limit. No sandbox may be lost or marked dead. For runtimes that discard VMs, the prior sandbox VMMs must be gone and the warm pool repopulated. |
| `kill-server`, `restart-server` | Target generation captured immediately before dispatch and a distinct ready, healthy generation afterward, with surviving sentinels and verified post-fault marker heartbeats. |
| `kill-vmm` | Dispatched victim confirmed gone, no confirmed non-victim deaths during the fault, and surviving sentinels with verified post-fault marker heartbeats. |
| `reboot` | New boot observed, pre-fault VMMs gone, and warm pool repopulated. |
| `crash-host` | Reboot evidence plus offline fsck and confirmed marker digests for the pre-fault disks, on the same writable state filesystem after recovery. |
| `full-sandboxes`, `near-full-sandboxes` | Confirmed storage pressure and disk-capacity rejection, existing guest service, and surviving sentinels. |
| `full-state` | Confirmed storage exhaustion and accounted-for admissions, existing guest service or a verified state-mount outage, and surviving sentinels. |
| `sqlite-read-only`, `sqlite-fsync` | Confirmed write impairment, safe admission rejection, existing guest service or a verified state-mount outage, and surviving sentinels. The fsync fault also requires verified restoration of the same writable state filesystem. Either passing SQLite fault can satisfy the shared release coverage requirement. |
| `pilot-loss` | Confirmed disconnection and reconnection, verified agent heartbeats and fresh round trips during disconnection, and surviving sentinels. |
| `restart-pilot` | Captured Pilot generation replaced by a distinct ready generation, confirmed controller disconnection and reconnection, verified agent heartbeats during the interval, and surviving sentinels. |
| `host-memory-pressure` | Pressure observed without an OOM kill, verified guest service through the held fault, and surviving sentinels. |
| `guest-oom` | Workload killed by guest OOM, successful client heartbeat afterward, and surviving sentinels. |
| `clock-skew` | Both the skew and restoration observed, verified guest service through the held fault, and surviving sentinels. |
| `runner-loss` | Runner transport fails during the partition while a separate data-plane probe verifies a sentinel marker, followed by verified sentinel continuity. |
| `spot-notice` | Consumer observes the notice, new creates get the Spot drain reason, guest work remains verified during the interval, and sentinels survive. |
| `upgrade` | The stock installer rolls back an injected failure, then installs the successor. Every pre-dispatch sandbox keeps its Firecracker process and guest boot ID. After rollback, every guest must start and complete a successful exec within 30 seconds before the forward install can start. Fixture-local probes score the rollback and forward command gaps separately against `--max-command-gap-ms` (default 30,000 ms). Resumed workload sessions must also produce fresh sentinel heartbeats. |

An isolated SSH transport failure gets one prompt retry. The events retain the original exit code and stderr, and a sample that still fails remains a telemetry gap.

The collector samples host CPU/memory/I/O PSI totals, RAM and OOM events, service and VMM RSS and FDs, system file count, conntrack where available, filesystem free blocks/inodes, block I/O and resource inventories every five seconds. Group trend checkpoints by service generation and VM count. A reboot resets cumulative counters. Score orphan resources by identity because the warm pool and prepared network slots are legitimate and can turn over between samples.

The private node diagnostic maps API IDs to instance IDs and reports per-VM disk grants and the node's launch credit balance. Between checkpoints in one node generation, the balance must lie between `max(0, min(capacity, previous + refill) − grants)` and `min(capacity, previous + refill − grants)`, with 4 MiB tolerance for sampling and rounding. A changed boot ID or node PID starts a new accounting generation. Remaining bytes in Firecracker's per-drive bucket require a separate direct I/O test.

### Error budget

Steady-state budgets are `0.001 × eligible creates`, `0.0005 × exec attempts`, `sandbox-hours / 1,000` deaths and `0.001 × create attempts` capacity rejections. Compare exact rates without rounding failure allowance up. A budget overrun, latency miss, leak, failed scenario or integrity failure flags the release. A publishable pass also requires at least 24 hours, 1,000 successful creates, 2,000 execs, 100 steady sandbox-hours, final resource evidence and scenario coverage. A local run publishes its measurements as development evidence.

Keep the first valid run alongside any repeat. A flagged release requires linked evidence and an explicit owner release decision. Report missing evidence as incomplete, with the shortfall and next measurement recorded.

## Fault matrix

The fault plan is a JSON array in elapsed-second order. Set `hold` to 5–120 seconds for held faults. Space entries by their recovery budget plus 30 seconds for cleanup observations. The operator authorizes fault injection with `--approve-faults`. Workloads continue during the fault.

~~~json
[
  {"name":"kill-server","at":300},
  {"name":"kill-vmm","at":600},
  {"name":"restart-node","at":900},
  {"name":"full-state","at":1200,"hold":30}
]
~~~

All scenarios require recovery round trips, SQLite `quick_check` and a resource check. Existing agent and parked sentinels keep their continuity checks. A dedicated probe issues a fresh create, verifies a fsynced marker with exec, then deletes its sandbox. It runs during injection and until recovery or the deadline, including when every workload lane is occupied. Use `--probe-interval-ms` to set the minimum interval between probe starts (default 1,000 ms, range 250–10,000 ms). Probes run serially in one additional admission slot under the stock profile and server limits. The calibrated target and fraction count workload lanes. At the configured admission limit, the harness reports an unobserved recovery due to the missing slot. Runtime HTTP 409 `capacity_exceeded` responses are recorded with their scope and counted per fault. If capacity rejects every eligible probe, the report identifies the evidence gap.

The fault matrix reports **recovered** for three in-budget round trips after the last unsuccessful probe, using the new service or boot generation where required. It reports **did not recover** for observed failures without a qualifying streak by the deadline, and **unobserved** when the evidence is insufficient, including zero attempts or an incomplete streak with no observed failure. Zero attempts inside a confirmed impairment are recorded explicitly.

Use at least two calibrated workload lanes for `kill-vmm` so a seeded victim and an independent sentinel are available.

For reboot and crash-host, the runner observes the new boot ID over SSH for up to 30 minutes. It reports elapsed time from the scheduled reset to the first observed new boot, from that observation to the recovery streak, and the sum. The 180-second runtime budget starts at platform return and includes offline disk verification and crash-guard release. SSH polling bounds the platform return estimate.

| Scenario | Pass check and recovery budget | Current runtime behavior |
| --- | --- | --- |
| `kill-node` | Replacement node serves fresh work ≤90 s and meets the continuity or fleet-loss checks above | Systemd restarts the node. Runtimes with reattachment recover the same-boot sandboxes. Older runtimes reclaim the lost fleet. |
| `kill-server` | Existing VMs and data survive, fresh work ≤30 s | The separate node keeps VMs alive and the API opens the SQLite WAL. Startup reconciliation reclaims unpublished creates. A keyed retry can recover the original ID during the 60-second publication grace. [#29](https://github.com/Lasdw6/Paperplanes/issues/29) |
| `kill-vmm` | A seeded victim dies and its resources clear, at least one separate agent or parked sentinel survives with its marker, and fresh work recovers within 60 s | The injector selects a victim without consuming the last durable sentinel. The node reaps the process and releases its resources. The API retires the reservation and reports the sandbox as dead. [#59](https://github.com/Lasdw6/Paperplanes/issues/59) |
| `restart-node` | Replacement node serves fresh work ≤90 s and meets the continuity or fleet-loss checks above | Runtimes with reattachment preserve the sandbox processes. Completed snapshots also persist across restarts. |
| `restart-server` | VMs and marker data survive, fresh work ≤30 s | API and node have separate systemd services. Existing VMMs keep running. |
| `restart-pilot` | Pilot leaves and rejoins the console with a new PID, existing local guest work continues, fresh work ≤30 s | The installed Pilot service stops during the hold, then starts and reconnects. |
| `reboot` | Boot ID changes, orphan resources are reclaimed, warm pool restored ≤180 s | Node startup rebuilds the warm pool and reclaims old jails. Running VMs are lost. |
| `crash-host` | Reboot checks plus all offline disk checks pass, same state UUID comes back writable, fresh work ≤180 s | The guard releases normal systemd startup after the offline disk checks. Let the installed service recover the state mount. |
| `full-sandboxes` | Confirm ENOSPC, reject new creates, existing VMs survive, recover ≤60 s after freeing space | Admission checks disk reserve. External consumption can exhaust promised space and cause guest write failure. |
| `near-full-sandboxes` | Start at 64 MiB free or less, sample free space below the configured reserve throughout the hold, observe typed create rejection and successful existing guest exec during that interval, fresh work ≤60 s after freeing space | The filler uses only the dedicated sandbox mount. It samples free space every 250 ms and tops up when free space exceeds the target by more than 1 MiB. A sampled reserve breach remains in the archive and restarts the qualifying hold once corrected. The injector allows at most 30 extra seconds. Replay validates the full hold on the injector timeline and checks the independent host samples inside it. |
| `host-memory-pressure` | Confirm available RAM stays below the configured reserve and at or above 768 MiB for the full qualifying hold, with no host OOM kill. Existing guest work continues and fresh work returns within 60 s. | The injector samples `MemAvailable` every 250 ms. It targets 128 MiB below the reserve, capped at 4 GiB, and adds or releases touched anonymous pages when headroom moves more than 64 MiB from that target. A reserve breach stays in the archive and restarts the qualifying hold after headroom returns below the reserve, with at most 30 seconds of extension. Replay v4 checks the complete injector timeline and the independent host samples within the qualifying hold. |
| `guest-oom` | Kernel kills the guest payload, guest OOM count rises, the same guest serves its marker, fresh work ≤30 s | A bounded allocator runs inside an owned agent sandbox. |
| `clock-skew` | Observe at least 100 seconds of host wall-clock offset, keep existing guest work serving, restore within two seconds and recover ≤30 s | The clock moves forward 120 seconds while time synchronizers are stopped. The injector restores wall time using monotonic elapsed time. |
| `full-state` | Confirm single-block ENOSPC on the dedicated ext4 state mount, observe valid commits or HTTP 500 when a create needs space, preserve guest exec and DB integrity, recover ≤60 s | Reservation commit precedes VM creation. SQLite can reuse existing WAL pages. Writes requiring new blocks can fail until space is restored. |
| `sqlite-read-only` or `sqlite-fsync` | Confirm impairment and safe admission failures, preserve existing VMs and recover ≤60 s after the fault ends | With replay v5, a 502 or 504 only counts when the dedicated proxy marks it as its own upstream failure and an in-window host sample within 6 s of the response confirms an absent server and unwritable state mount. A host observation contradicting that outage during the request rules out credit. Typed HTTP 503 `storage_unavailable` and status-less failures during a confirmed outage keep their existing rules. All successful creates during the fault still fail the check. Linux can refuse an injected read-only remount while writable handles remain open. |
| `pilot-loss` | Confirm Pilot disconnects and reconnects, verify a fresh create and fsynced exec round trip and existing guest work during the partition, recovery ≤10 s | The injector blocks the configured Pilot gateway addresses and port for the installed Pilot service UID. |
| `runner-loss` | Confirm runner transport errors and successful independent guest exec, recover ≤30 s after restoring transport | Loss of the runner leaves existing VMs running. Requests committed before a lost response can leave an unclaimed VM. [#29](https://github.com/Lasdw6/Paperplanes/issues/29) |
| `spot-notice` | Mock notice is fetched by the installed consumer, drain signal observed, data plane checked ≤30 s | The shipped runtime has no IMDS polling or interruption drain. [EC2 interruption notices](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/spot-instance-termination-notices.html) |
| `upgrade` | Injected rollback and successor install preserve all Firecracker processes and guest boot IDs, with a successful exec on every guest between installs, bounded command gaps in each transition, a valid catalog, and fresh work recovering ≤180 s | Schedule on a standalone fixture with matching compatibility manifests. Use the documented drain procedure for other release pairs. [Installation](../../docs/install.md) |

The destructive disk helpers require dedicated state and sandbox mountpoints separate from their parent filesystems. They remove the exclusive `.pp-reliability-fill` file or restore write mode on exit. If the injector itself is terminated, use the control channel for restoration. The stock runtime requires a direct ext4/XFS block device for sandbox I/O enforcement. Keep host reboot and power reset outside the runner's failure domain.

Run the targeted VMM-exit regression on a dedicated, empty local runtime with the usual bench URL and admin token. It uses the same host collector and injector as the soak and verifies the response to an in-flight exec.

~~~sh
python3 -B bench/reliability/test-kill-vmm.py --approve-faults --approve-delete-created
~~~

To inject the API crash between readiness and publication, run:

~~~sh
python3 -B bench/reliability/test-unpublished-create.py --approve-faults --approve-delete-created
~~~

On a dedicated local runtime with an ext4 UUID entry in `/etc/fstab` and a
linear device-mapper target for SQLite, run:

~~~sh
python3 -B bench/reliability/test-sqlite-fault.py --mapper STATE_MAPPER --approve-faults --approve-delete-created
~~~

The fixture restores the linear table and observes the writable mount, three
fresh create and exec round trips, the surviving guest marker, and SQLite
`quick_check`. The installed service handles filesystem and API recovery.

For cancellation during host-side staging, use an additional cold workload profile named `staging` on the dedicated fixture. Put a `cp` shim first on the node service's PATH. When the target is a cold jail's `root/rootfs.ext4`, the shim should write partial output, publish its PID and the target path as two lines in an atomic marker, then `exec sleep 120`. Forward all other invocations to the real `cp`. The test closes the create connection while the helper is blocked and verifies that the helper was reaped, the pending reservation and physical resources cleared, and fresh work recovered.

~~~sh
python3 -B bench/reliability/test-staging-cancellation.py --marker /path/to/fixture-marker --approve-faults --approve-delete-created
~~~

### Deployment adapters and clone initialization

A fault entry can supply a `hook` array containing the executable and its arguments. The runner provides `PP_RELIABILITY_CONTEXT` as JSON with the run, scenario, hold time, API URL, old boot ID, storage path and durable marker IDs, physical instance IDs and digests. Runner bearer variables are withheld. Return one JSON object on stdout and diagnostics on stderr. A timed adapter returns `applied:true` and `active_from_ms` / `active_to_ms` in Unix milliseconds.

| Adapter | Procedure and evidence |
| --- | --- |
| Pilot partition | The built-in test targets the stock enrolled service. A deployment with a different topology can supply an adapter that confirms both `control_plane_disconnected` and `control_plane_reconnected` and returns the verified disconnected interval. |
| Runner partition | Run `hooks.py runner CONFIG` with `apply` and `restore` argv arrays that block and restore the runner's API path. Keep the separate control SSH path available. Set `host`, `host_script` and the absolute `marker_token_file` on that fixture. The fixture reads the active agent marker via its authenticated loopback API. The runner checks definite transport errors on its own path and correlates the marker digest and timestamps with the partition. |
| SQLite fsync | Apply a state-volume-only device fault through the window adapter. Return `{"sqlite_io_error":true}` only when the SQLite or device error is observed. |
| Spot notice | Run `hooks.py spot CONFIG`. The loopback IMDSv2 endpoint is passed to the verification command as `AWS_EC2_METADATA_SERVICE_ENDPOINT`. Run the adapter on the fixture so the installed consumer can reach loopback. Configure `verify` to run the consumer against the mock and return `drain_observed:true` after observing the marker. Configure `restore` to remove the mock marker before recovery probes are scored. |
| Host crash | Use `hooks.py crash CONFIG` on the external runner with `host`, `host_script`, and `disk_check` fields. Use the same SSH endpoint as the soak. The adapter guards runtime startup, hard reboots the dedicated Linux host, checks offline disks, and re-enables startup. If SSH stays unavailable, restore service startup with `sudo python3 host.py crash-restore RUN_ID` once the host returns. |
| Upgrade | Run `hooks.py upgrade CONFIG` on the fixture with the runner context. Supply the successor checkout's absolute `installer` path, absolute `artifacts` directory, `release`, `installer_sha256` and `checksums_sha256`. Store the fixture-local operate bearer in a protected regular file at `/etc/paperplanes-bench/credentials/operate` or `/etc/paperplanes-bench/credentials/operate.token`, and supply that path as `operate_token_file`. The archive retains the path, and only the fixture reads its contents. Guest probes use the loopback server on port 8080 by default. Set `api_port` if the fixture uses a different port. Verify the staged release checksums and installer provenance independently before the soak. The hook temporarily resumes parked guests for continuous exec probes and restores their paused state when monitoring ends. It records both installer wall times, binary hashes, Firecracker PIDs and start times, and timestamped guest boot ID probes. |

During each installer transition, the command gap runs from the request of one successful exec to the completion of the next successful exec on that guest. The intervening readiness barrier provides a new starting point for the forward transition. Installer wall times appear in the report as timing evidence. Only the probe gaps are compared with the command-gap limit.

### Fixed-count live upgrade on bare metal

Start on an empty, standalone bare-metal fixture with the baseline release
installed through the stock installer. Stage the verified successor in
`/srv/paperplanes-candidate` and check out its source. Set `NEXT_RELEASE`,
`PP_BENCH_OPERATE_TOKEN`, and `PP_BENCH_ADMIN_TOKEN` for the fixture. The two
bundles must have matching compatibility manifests and distinct runtime
binaries.

Read the compiled protocol from both verified bundles before staging them.

~~~sh
"$BASELINE_DIR/paperplanes" version --upgrade-compat | jq -er '.node_protocol'
"$CANDIDATE_DIR/paperplanes" version --upgrade-compat | jq -er '.node_protocol'
~~~

~~~sh
ARTIFACTS=/srv/paperplanes-candidate
INSTALLER="$(realpath install/install.sh)"
jq -n --arg installer "$INSTALLER" --arg artifacts "$ARTIFACTS" \
  --arg release "$NEXT_RELEASE" \
  --arg installer_sha256 "$(sha256sum "$INSTALLER" | cut -d ' ' -f 1)" \
  --arg checksums_sha256 "$(sha256sum "$ARTIFACTS/SHA256SUMS" | cut -d ' ' -f 1)" \
  '{installer:$installer,artifacts:$artifacts,release:$release,
    installer_sha256:$installer_sha256,checksums_sha256:$checksums_sha256}' \
  > upgrade-config.json
sudo --preserve-env=PP_BENCH_OPERATE_TOKEN,PP_BENCH_ADMIN_TOKEN \
  python3 -B bench/reliability/upgrade-under-load.py \
  --config upgrade-config.json --sandboxes 16 --out upgrade-evidence.json \
  --approve-delete-created
~~~

The fixture runs commands in every sandbox at roughly 250 ms intervals. The
report records the maximum elapsed time between successful commands that
brackets each attempt, guest boot identity, and Firecracker process identity.
The run fails if any sandbox exceeds the 30-second command gap limit in
either attempt. Set `--max-command-gap-ms` to choose a different limit.
The first attempt injects a failure after the candidate acknowledges all
reattachments. The second starts only after every sandbox has returned its
marker and original boot ID through the restored runtime.
The fixture deletes its labeled test sandboxes at the end.

### Ordinary node restarts on bare metal

The general soak selects its checks from the measured runtime's node protocol.
For reattaching releases, it briefly resumes parked sandboxes for their guest
boot probes and restores their paused state. `--max-command-gap-ms` sets the
maximum gap between the verified pre-fault and post-fault execs, up to the
default 30-second limit. Use the dedicated check below for repeated restarts
with additional sandbox creation between attempts.

On the same kind of empty, standalone fixture, run the restart mode with
the stock node unit installed. It restarts that unit twice and creates
one more sandbox between the restarts. It requires the same guest marker,
guest boot ID, Firecracker PID and process start time for every sandbox
across each restart, and applies the same command-gap limit.

~~~sh
sudo --preserve-env=PP_BENCH_OPERATE_TOKEN,PP_BENCH_ADMIN_TOKEN \
  python3 -B bench/reliability/upgrade-under-load.py \
  --restart-node --sandboxes 15 --max-command-gap-ms 30000 \
  --out restart-evidence.json --approve-delete-created
~~~

If the runner dies mid-injection, restore the run's guard on the dedicated host after it returns with `sudo python3 /path/to/host.py crash-restore RUN_ID`.

For clone-init, install the stock `clone-init.py` on the fixture at `/usr/local/libexec/paperplanes-bench/reliability/clone-init.py`. Build the `pp-vmm` test executable from the runtime source with `cargo test -p pp-vmm --locked --no-run` and install that executable as `/usr/local/libexec/paperplanes-bench/reliability/clone-stress`. Use `--clone-hook /absolute/path/to/clone-init.py --clone-at SECONDS` on the runner. The hook verifies the same script bytes on both hosts and starts the isolated `firecracker::warm::metal_tests::concurrent_pool_adoption_stress` test in a delegated systemd unit. Before opening Firecracker, its test processes move into a leaf so the empty parent can enable I/O and other cgroup v2 controllers. Use a separate fixture, or include the single clone lane when calibrating the release load. [#55](https://github.com/Lasdw6/Paperplanes/pull/55) · [#38](https://github.com/Lasdw6/Paperplanes/issues/38) · [#53](https://github.com/Lasdw6/Paperplanes/issues/53)

Run `./bench/reliability/clone-init.py --check-only --host "$BENCH_SSH" --storage /var/lib/paperplanes-sandboxes` before the soak. It verifies the executable, guest image reflink, delegated cgroup and I/O controller using isolated scratch storage. Other `--clone-hook` executables can use the same JSON context and success response `{"passed":true,"evidence":{...}}`. The event stream records a failed command's exit code or signal and bounded, redacted stdout and stderr. It retains recognized diagnostics and selected source locations from the child output.

File issues for observed unsafe or leaky behavior with the revision and binary hashes, run ID, fault timing, shortest reproduction, and affected resources. Link an existing issue when it covers the same behavior.
