# Paperplanes standalone benchmark

Use a disposable host created by the public Terraform module and a
separate Linux client in the same AWS region and availability zone.
The measurement path is the released standalone v0 runtime API over
private HTTPS. It uses the public alpha.27 source release's Node HTTP
client, which is also used by the existing density and ComputeSDK
harnesses. The npm `@paperplanes/sdk` package targets hosted v1.
Label every result **public Terraform module, not guided setup**.
Record the release pin, image and kernel digests, server and client
types, purchase options, TLS path, disks and operator settings.
See the [AWS runbook](AWS.md) for approval, budget and teardown.
## Shape and start mode

Run `small-cold`, `small-warm`, `standard-cold`, and `standard-warm`
in that order on each server. Small is 1 vCPU / 1 GiB. Standard is 2 vCPU /
4 GiB. Both use the same released x86-64 Agent root filesystem and kernel,
4 GiB disk budget, the same tools, no guest internet and no preloaded
workload. Cold means a cold VM boot with the image already installed.
Warm configuration requests a snapshot-based start. An unavailable
template can fall back to a cold boot. The released node's create phase
journal identifies actual warm restores, cold boots and fallbacks by sandbox ID.
Collect it once per row, outside timing. The harness publishes only
the matched sample numbers and observed modes. Missing attribution
makes a row incomplete. Keep the warm-pool inventory and confirmed
image fingerprints in the private environment evidence.

Generate six distinct profile IDs from the released Agent profile
before starting any row. Each profile retains its first registered
definition and sleep policy. Profile variants use the same installed
image, disk and guest egress rules. Keep the disk and admission
settings fixed across all rows.

```sh
# On the newly bootstrapped standalone host, before any measured create.
mkdir -p "$HOME/ppbench-profiles"
sudo install -m 0644 /etc/paperplanes/profiles/agent.json "$HOME/ppbench-profiles/released-agent.json"
python3 bench/provider-comparison/profiles.py "$HOME/ppbench-profiles/released-agent.json" "$HOME/ppbench-profiles/variants" --pool-size 2
for variant in "$HOME/ppbench-profiles/variants/"*.json; do
  id=$(jq -er .id "$variant")
  sudo install -o root -g paperplanes -m 0640 "$variant" "/etc/paperplanes/profiles/$id.json"
done
sudo install -d -m 0755 /etc/systemd/system/paperplanes-node.service.d
# BENCH_HOST_TYPE is the runtime type from the reviewed plan.
python3 bench/provider-comparison/budget.py --node-drop-in "$BENCH_HOST_TYPE" |
  sudo tee /etc/systemd/system/paperplanes-node.service.d/50-benchmark.conf >/dev/null
sudo systemctl daemon-reload
sudo systemctl stop paperplanes-server
sudo systemctl restart paperplanes-node
sudo systemctl start paperplanes-server
sudo systemctl show --property=Environment --value paperplanes-node |
  tr ' ' '\n' |
  grep -E '^PP_NODE_DISK_(BANDWIDTH_MIB_PER_SEC|READ_MIB_PER_SEC|WRITE_MIB_PER_SEC|READ_IOPS|WRITE_IOPS)='
curl -fsS http://127.0.0.1:8080/v0/healthz |
  jq '.recovery | {reconciliation, warm_pools, idle_sleep}'
```

Compare the effective limits with the reviewed volume before running
the first trial. Read back the six IDs and keep their original definitions. If inactive
warm pools compete for a small host's resources, stage only the selected
definition for that node run, preserving the stored catalog and keeping
the same exact file when switching back. Wait for reconciliation and,
for warm runs use a fixed 90-second preparation window or stop waiting
when the template reports `ready` or `failing`. Record the resulting
health. If it never becomes ready, retain the attempted warm
configuration and report the observed cold fallback as cold.
Check the stock pool size from the installed Agent profile before choosing
`--pool-size`.
## Runner

Use the same runner and path for every row. Supply the disposable
host's scoped tokens from Terraform bootstrap via
`PAPERPLANES_OPERATE_TOKEN` and `PAPERPLANES_ADMIN_TOKEN` in the
runner's process environment. Set `PAPERPLANES_RUNTIME_ORIGIN` to
its private HTTPS origin and use `NODE_EXTRA_CA_CERTS` to pin the
temporary test CA. See [the private TLS setup](AWS.md#private-runtime-api).
Keep tokens out of command arguments, test output and the repo.
Set `BENCH_REGION`, `BENCH_ZONE`, `BENCH_RUNNER_TYPE` and
`BENCH_HOST_TYPE` from verified launch receipts. Set
`BENCH_PROFILE=agent` and `BENCH_IMAGE_FINGERPRINTS` to the
colon-separated SHA-256 digests of the release guest's Node executable,
`/bin/sh`, `/usr/bin/dd`, and `/etc/os-release`, in that order.
Obtain those digests once from the released Agent image or a separate
untimed standalone preflight guest. Use the same fingerprints for all hosts
and cohorts. The harness rechecks them on the scheduled serial workload,
sleep and density guests. Keep the preflight and image verification in the raw
record's environment evidence. Wait for any preflight sandbox to
disappear before the first row.

For each wake trial, allow 15 seconds of idle time after starting
the memory probe, then request explicit sleep through the standalone
API and verify the returned checkpoint. The density sweep uses
automatic idle sleep. A finished command triggers wake and retrieves
a random value held by the same background process through a Unix
socket. Require the matching sequence and the original boot and
generation. Read-only power checks run outside the timed wake.
Report wake-to-first-command as the headline. Report the runtime's
memory-capture pause time, explicit sleep request and preceding idle wait separately.
Set `BENCH_CREATE_LOG` to the executable that accepts one ISO UTC
start timestamp and streams the runtime node journal for this run.
The executable must use the pinned management path. For an approved
host session it can run `journalctl -u paperplanes-node --since TIME -o cat`.
Keep the original journal private.

```sh
# From the checked-out benchmark repository on the EC2 runner.
pin=7eafa71e286301052a61428aa84fc208cb606dfb
release_source=$(mktemp -d)
git fetch --no-tags origin refs/tags/v0.1.0-alpha.27
test "$(git rev-parse 'FETCH_HEAD^{commit}')" = "$pin"
git archive "$pin" clients/node | tar -x -C "$release_source"
export BENCH_RUNTIME_CLIENT="$release_source/clients/node"
npm --prefix "$BENCH_RUNTIME_CLIENT" ci --ignore-scripts --no-audit --no-fund

cd bench/provider-comparison
npm run dry
node density.mjs --dry

# On the actual EC2 runner, only after phase 2 is cleared.
export BENCH_LIVE_APPROVED=1
mkdir -p results
node run.mjs paperplanes small cold "$RUN_CELL" "results/$RUN_CELL"
```
Use a new `ppbench-` run label and output directory for every cell.
Each cell runs 100 serial create-to-first-`node -v` attempts with
teardown between attempts, then dispatches 100 simultaneously. The
burst keeps every returned sandbox until every create/command path
has finished or timed out. It never retries a new create on capacity
failure. The released client may replay a refused HTTP/2 stream using the same
idempotency key. Time starts at the client call and ends at validated command
completion. Deletion has its own raw result. A 120-second deadline
includes create and the first command.

The first 12 scheduled serial attempts in each paid cell run a 1 MiB API write/read with
a SHA-256 check, two fixed PBKDF2 workers, and a 64 MiB direct disk
write with fdatasync followed by a direct read and a digest check.
The guest rejects memory-backed filesystems. The direct read/write
may still benefit from caches below the guest, for example in a
host or a storage device. CPU work is identical on both shapes.
There are five fresh idle-sleep and resume trials in each cell.

`raw.jsonl` includes all outcomes with sanitized diagnostic codes.
`summary.json` reports nearest-rank p50/p95/p99 in milliseconds over
all successful observations for each operation, along with failed
and the planned attempt counts for each group. Report response and error counts with
every distribution. Publish startup and operation percentiles by
observed mode, preserving the unknown bucket and failed request
counts. Five wake samples can describe an observed tail
and have no claim to a stable p99. Runtime configuration, provider
responses and timestamps determine what the run can support. A
failed attempt, invalid image or unresolved cleanup makes the
command exit nonzero and leaves the evidence in place.

## Density with and without sleep

On each host stage `density-sleep-off.json` and
`density-sleep-on.json` from the profile generator, with 2 vCPU and
2 GiB per guest, the same image, warm configuration and disks.
Keep host sleep available in both modes. The off profile disables
auto-sleep for its guests. At each planned density, start that many sandboxes, verify
the image and size of each, then keep each guest at a 20% CPU duty
cycle (40% of one vCPU across two allocated vCPUs). The guest reports
CPU time and wall-clock start and finish. Each active probe must
overlap its guest's load window on that guest's monotonic clock and the measured utilization must
fall within 15–25% of allocated vCPU time. The workload then goes
idle for the same 75-second gap in both modes. Probe the first
finished command after the gap and verify the same in-memory values
on every guest. Verify that each sandbox was asleep with a memory
snapshot in sleep-on or remained awake in sleep-off, and that the
original boot and generation survived its first post-idle command.

```sh
node density.mjs sleep-off "$RUN_OFF" "results/$RUN_OFF"
node density.mjs sleep-on "$RUN_ON" "results/$RUN_ON"
```

Report the **highest tested count that passed this short check** before the first refusal,
failed evidence check, or material increase of the **slowest**
observed command. A timing increase is material when it exceeds both
25% and 50 ms relative to the same mode's one-guest baseline. This
applies to create-to-first-command, active first-command latency, and
first-command latency after the quiet window. The candidate counts
start with the grid in `density.mjs` and refine the first passing/failing interval by halving it. Report the passing count and next failed
count as a bracket. Also report whether first failure was admission,
CPU delivery, sleep capacity or timing. Report the automatic sleep
refusal counts for each cohort, including the first attempted guest.
Label runs that hit the
configured end of the sweep. Post-idle numbers combine wake and exec
for sleeping guests. The 20% figure applies during the CPU phase.
Mark measured baseline refusals and leave the sleep-on passing count
empty when none qualified. Absolute awake and sleep-mode latencies are both required before
concluding how much density sleep buys.

## Cost

Keep allocation windows and actual charges in the private ledger.
Include host, runner, disks and performance, network and IPs,
control plane, setup, any operator/configured fee and tax. Use zero
only with evidence that a category incurred no assigned cost.
Compute each cell's actual billed cost after cleanup and metering.
Separately price the same allocation windows at On-Demand and Spot
rates dated at launch time, with the approved ceilings and actual
market clearly marked. Use the same allocation across the three cost
views, dividing shared costs by elapsed cell time and retaining
setup and failure spend in the totals. Ledger shape:

```json
{
  "basis": "estimated",
  "source": "Describe the dated price inputs for this estimate",
  "allocation": "Describe durations, shared cost rules and exclusions",
  "usd": {
    "sandboxHost": 0, "client": 0, "storage": 0, "network": 0,
    "controlPlane": 0, "setup": 0, "operator": 0, "providerFees": 0, "tax": 0
  }
}
```

```sh
node summary.mjs "results/$RUN_CELL/raw.jsonl" "$PRIVATE_LEDGER"
```

Report USD per usable sandbox-hour and per useful workload-hour.
The first denominator sums successful ready-to-finish time and burst
residency up to teardown, excluding the observed idle-sleep and
wake interval. The second sums client-visible time of the validated
first command, file, CPU and disk operations of successful trials.
For the decision on sustained density, divide each host's full
allocated hourly cost by its highest passing measured density in
each utilization/sleep mode. Show the absolute wake latency, failure
count and actual matching utilization beside that estimate. See
[existing cost model assumptions](../../docs/benchmarks/2026-12-08-cost/cost-model.md).


## Build-box rehearsal

Use the release client and binary from the pinned alpha.27 archive.
On the shared build box run one cell per `sudo -n buildbox-kvm-root`
invocation. For each cell, the fixture registers all six profile IDs
and boots the selected one. It runs the same workloads and evidence
checks, with three serial and one wake trial and the full 100-request
burst, on a disposable two-slot KVM runtime. The standard warm rehearsal
attempts to prepare the 4 GiB warm template without keeping a pool of
preallocated guests and records the observed startup mode. An optional
`BENCH_IMAGE_FINGERPRINTS` value can come from a completed fixture with
the same release image digest. Set `BENCH_REHEARSAL_POOL_SIZE=1` when the
fixture has the disk space for a preallocated 4 GiB guest. Both density profiles
run through the first observed boundary. Save fixture logs privately
and publish no rehearsal timings.

```sh
sudo -n buildbox-kvm-root env "PATH=$PATH" bash bench/provider-comparison/rehearse.sh \
  "$ALPHA27_BINARY" "$BENCH_RUNTIME_CLIENT" "$ALPHA27_AGENT_PROFILE" small-cold
```
