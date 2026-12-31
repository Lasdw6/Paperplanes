# Paperplanes SDK benchmark

Run this harness only on a real disposable setup and a separate Linux
client in the same AWS region and availability zone. Use the pinned
[@paperplanes/sdk](../../packages/sdk/README.md), with one isolated project,
one enrolled server and a pinned private data origin. Record the runtime
and Pilot release, image and kernel artifact digests, server and runner
types, purchase options, private TLS path, disk settings and host
configuration. See the [AWS runbook](AWS.md) for approval, budget and
teardown. The harness does not provision cloud resources.

## Shape and start mode

Run `small-cold`, `small-warm`, `standard-cold`, and `standard-warm`
in that order on each server. Small is 1 vCPU / 1 GiB. Standard is 2 vCPU /
4 GiB. Both use the same released x86-64 Agent root filesystem and kernel,
4 GiB disk budget, the same tools, no guest internet and no preloaded
workload. Cold means a cold VM boot with the image already installed.
Warm means the public warm template is ready. A warm-configured create
can still fall back to a cold boot. Preserve the warm-pool inventory
before and after the run. Inspect the per-create runtime journal where
available and avoid calling a warm-configured percentile a warm-hit
percentile unless each sample can be attributed.

Guided enrollment advertises the `agent` profile. Stage one variant at
a time through the runtime's documented profile configuration on the
empty benchmark host. Save the released file and generate variants
from that same copy. This is an operator configuration change on the
disposable host and is part of the run record. Verify that the hosted
SDK returns the intended resources before keeping its row.

```sh
# On the newly guided test host, with no running sandboxes.
mkdir -p "$HOME/ppbench-profiles"
sudo install -m 0644 /etc/paperplanes/profiles/agent.json "$HOME/ppbench-profiles/released-agent.json"
python3 bench/provider-comparison/profiles.py "$HOME/ppbench-profiles/released-agent.json" "$HOME/ppbench-profiles/variants" --pool-size 2
sudo install -d -m 0755 /etc/systemd/system/paperplanes-node.service.d
printf '[Service]\nEnvironment=PP_NODE_SLEEP_ENABLED=true\n' |
  sudo tee /etc/systemd/system/paperplanes-node.service.d/50-benchmark-sleep.conf >/dev/null
sudo systemctl daemon-reload

# Repeat for each empty cohort, using the same enrollment ID and released image.
variant=small-cold
sudo install -o root -g paperplanes -m 0640 "$HOME/ppbench-profiles/variants/$variant.json" /etc/paperplanes/profiles/agent.json
sudo systemctl stop paperplanes-server
sudo systemctl restart paperplanes-node
sudo systemctl start paperplanes-server
curl -fsS http://127.0.0.1:8080/v0/healthz |
  jq '.recovery | {reconciliation, warm_pools, idle_sleep}'
```

Use the guided pool limit from the released host profile for
`--pool-size`. For warm rows, verify `warm_pools.agent.status == "ready"`
and record the settled pool inventory. For cold rows, the selected
configuration disables the template. Wait for reconciliation before
each row. Keep profiles, CPU oversubscription, disk provisioning and
runtime configuration in the published run evidence.

## Runner

Use the same runner and path for every row. Supply the SDK key in
`PAPERPLANES_API_KEY` with create and access scopes and enumeration
permissions. Set `PAPERPLANES_DELETE_KEY` if list/delete needs a
separate key. Pass the test control URL in `PAPERPLANES_BASE_URL` and
the isolated runtime's exact HTTPS origin in `PAPERPLANES_RUNTIME_ORIGIN`.
Set `PAPERPLANES_RUNTIME_CA_FILE` if the private endpoint uses a
private CA. Supply credentials through the process environment and
keep them out of command arguments, test output and the repo.

Set `BENCH_REGION`, `BENCH_ZONE`, `BENCH_RUNNER_TYPE` and
`BENCH_HOST_TYPE` from verified launch receipts. Set
`BENCH_PROFILE=agent` and `BENCH_IMAGE_FINGERPRINTS` to the
colon-separated SHA-256 digests of the release guest's Node executable,
`/bin/sh`, `/usr/bin/dd`, and `/etc/os-release`, in that order.
Obtain those digests once from the released Agent image or a separate
untimed SDK preflight guest. Use the same fingerprints for all hosts
and cohorts. The SDK harness rechecks them on each serial, sleep and
density guest. Keep the preflight and image verification in the raw
record's environment evidence. Wait for any preflight sandbox to
disappear before the first row.

Set `BENCH_SLEEP_OBSERVER` to an executable wrapper invoking
[`sleep-observer.sh`](sleep-observer.sh) over the private SSH path.
Use a pinned host key and `BatchMode=yes`. On a dedicated runtime
the observer reads only the single process's idle-sleep counters and
a process epoch. The first guest operation after the observed sleep
is a finished SDK exec. It retrieves a random value held only by the
same background process, using a Unix socket plus a sequence check.
SDK calls carry the timed workload. Health reads prove the lifecycle
transition outside the timed wake interval. The matching post-wake
counter is also required. Setup has no simulated server.

```sh
cd bench/provider-comparison
npm ci --ignore-scripts --no-audit --no-fund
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
failure. The SDK may replay its own idempotent requests inside its
deadline. Time starts at the SDK call and ends at validated command
completion. Deletion has its own raw result. A 120-second deadline
includes create and the first command.

Each successful serial create runs a 1 MiB SDK write/read with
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
every distribution. Five wake samples can describe an observed tail
and have no claim to a stable p99. Runtime configuration, provider
responses and timestamps determine what the run can support. A
failed attempt, invalid image or unresolved cleanup makes the
command exit nonzero and leaves the evidence in place.

## Density with and without sleep

On each host stage `density-sleep-off.json` and
`density-sleep-on.json` from the profile generator, with 2 vCPU and
2 GiB per guest, the same image, warm configuration and disks.
The sleep-counters observer must be ready in both modes. The off
profile disables sleep for its guests while leaving host instrumentation
available. At each planned density, start that many sandboxes, verify
the image and size of each, then keep each guest at a 20% CPU duty
cycle (40% of one vCPU across two allocated vCPUs). The guest reports
CPU time and wall-clock start and finish. Each active probe must
overlap its guest's load window and the measured utilization must
fall within 15–25% of allocated vCPU time. The workload then goes
idle for the same 75-second gap in both modes. Probe the first
finished command after the gap and verify the same in-memory values
on every guest. The observer must count exactly the expected sleeps
and wakes in each mode.

```sh
node density.mjs sleep-off "$RUN_OFF" "results/$RUN_OFF"
node density.mjs sleep-on "$RUN_ON" "results/$RUN_ON"
```

The density knee is the last *tested* count before the first refusal,
failed evidence check, or material increase of the **slowest**
observed command. A timing increase is material when it exceeds both
25% and 50 ms relative to the same mode's one-guest baseline. This
applies to create-to-first-command, active first-command latency, and
first-command latency after the quiet window. The candidate counts
start with the grid in `density.mjs` and refine the first passing/failing interval by halving it. Report the passing count and next failed
count as a bracket. Also report whether first failure was admission,
CPU delivery, sleep capacity or timing. Label runs that hit the
configured end of the sweep. Post-idle numbers combine wake and exec
for sleeping guests. The 20% figure applies during the CPU phase.
Absolute awake and sleep-mode latencies are both required before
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
