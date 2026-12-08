# Paperplanes in ComputeSDK Burst TTI and DAX

Use a dedicated Paperplanes host installed with the
[release procedure](../../docs/install.md) and a separate Linux runner. Expose
the loopback API through a TLS reverse proxy on a private network or through
an encrypted tunnel. The runner needs the operate bearer for create and exec
and the admin bearer for cleanup of the temporary sandboxes it creates.

To reproduce the 100-attempt configuration, prepare a profile directory
before installing release `v0.1.0-alpha.2`. Use the bundled headless Node
image and keep the shipped start mode.

```sh
mkdir bench-profiles
cp profiles/*.json bench-profiles/
jq '.id="agent-burst" | .resources.vcpu=2 | .resources.memory_mb=2048 |
    .admission.max_per_node=100' profiles/agent.json > bench-profiles/agent-burst.json
sudo bash install/install.sh --release v0.1.0-alpha.2 \
  --token-config "$token_dir/runtime-tokens.json" \
  --profiles-dir "$PWD/bench-profiles" --max-sandboxes 100
```

Allow at least 400 GiB for the guests' 4 GiB disk budgets, plus the base image
and host reserve. Allocate host memory for the guest reservations, monitor
overhead and host reserve. Profile and fleet slots do not override host
admission.

On the runner, use Node 24.23.0, pnpm 10.33.0 and the pinned upstream
benchmark checkout. `PP_RUNTIME_CHECKOUT` points to this checkout.

```sh
git init benchmarks
cd benchmarks
git fetch --depth 1 https://github.com/computesdk/benchmarks.git \
  5cf32d05b39e97a15072cf1b546dba7117d84a85
git checkout --detach FETCH_HEAD
pnpm install --frozen-lockfile --ignore-scripts
pnpm -r --filter './packages/**' run build
pnpm add -Dw "file:$PP_RUNTIME_CHECKOUT/clients/node" --ignore-scripts
cp "$PP_RUNTIME_CHECKOUT"/bench/computesdk/{paperplanes.ts,evidence.ts,paperplanes-dax.bench.ts,paperplanes-tti.bench.ts} \
  benchmarks/sandbox/
cat >> benchmarks/sandbox/providers.ts <<'TS'

import { paperplanesParticipant } from './paperplanes.js';
providers.push(paperplanesParticipant);
TS
mkdir -p node_modules/@computesdk
ln -s ../.pnpm/@computesdk+provider@2.1.31/node_modules/@computesdk/provider \
  node_modules/@computesdk/provider

export PP_BENCH_URL PP_BENCH_OPERATE_TOKEN PP_BENCH_ADMIN_TOKEN
export PP_BENCH_HOST_COLLECTOR=/path/to/runner-collect-memory
export PP_BENCH_PROFILE=agent-burst
# Set NODE_EXTRA_CA_CERTS to your CA file if the endpoint uses a private CA.
pnpm exec tsx packages/benchsdk-runner/dist/bin.js run \
  benchmarks/sandbox/paperplanes-tti.bench.ts --provider paperplanes \
  --iterations 100 --concurrency 100 --no-ingest
```

Supply the URL and bearer values through your runner's secret store. The
public harness writes `results/burst_tti/latest.json`. The task emits a
sandbox ID in its logs for correlation. Replace those IDs with sample
numbers before publishing traces.

### Managed E2B and Daytona runs

The managed harness uses the official SDKs, the same Burst `node -v` check,
and the [small density workload](../density/workloads.mjs) for the 30-minute
hold. Use a dedicated Linux runner. Keep the SDK installation and output in
scratch space, and supply `E2B_API_KEY` or `DAYTONA_API_KEY` through the
runner's process environment.

```sh
BENCH_DIR=$(mktemp -d)
mkdir -p "$BENCH_DIR/computesdk" "$BENCH_DIR/density"
cp bench/computesdk/managed.mjs "$BENCH_DIR/computesdk/"
cp bench/density/workloads.mjs "$BENCH_DIR/density/"
cd "$BENCH_DIR"
npm install --no-audit --no-fund --save-exact e2b@2.55.0 @daytonaio/sdk@0.240.0

node computesdk/managed.mjs e2b ppbench-e2b-example 10 10 e2b.json
PP_DAYTONA_SMALL_HOLD=1 node computesdk/managed.mjs daytona ppbench-daytona-example 2 10 daytona.json
```

Use a fresh run label and set the burst and hold counts to fit available
quota. `PP_E2B_TEMPLATE` selects an existing E2B template with Node and npm.
Daytona uses `daytona-medium` in the shared US region. Setting
`PP_DAYTONA_SMALL_HOLD=1` uses `daytona-small` for hold workers. A hold
count of zero runs Burst and the three serial creates. Set
`PP_MEASURE_MODE=hold` to run the hold and expiry checks or
`PP_MEASURE_MODE=lifecycle` to retry lifecycle on a fresh sandbox.

On teardown the harness deletes its resources and checks its run label via
the provider list API. If a provider leaves a transition pending, repeat
the list and delete calls for that run label until the transition clears.

### Failure evidence

Set `PP_BENCH_HOST_COLLECTOR` to an executable on the runner that passes
one argument, a sandbox UUID or `--check-log`, to `collect-memory.py`
running as root on the runtime host. Use the private SSH path and restrict
the benchmark credential to this read-only helper when possible. For
example, with a configured SSH host alias and permission to run the helper:

```sh
#!/bin/sh
exec ssh -o BatchMode=yes -o ConnectTimeout=2 bench-host \
  sudo -n python3 -B /checkout/bench/computesdk/collect-memory.py "$1"
```

Keep `pp_exec_stats` at warning level on the node for timed runs. For a
systemd override, use `Environment=RUST_LOG=info,pp_exec_stats=warn`. This
keeps guest OOM warnings available while detailed exec sampling stays off.
Before the first timed attempt, both Paperplanes entrypoints check the live
systemd node process and write its effective logging configuration to the
evidence directory. They fail before running if the target cannot emit warnings.
The Paperplanes participant requires this wrapped task context and verifies
the preflight on its first create.

Every Paperplanes result in `latest.json` includes `guest_oom_kills`.
The field is null when the runtime supplied no count. A positive count
fails the attempt even when the command exits zero. Before destroying a
sandbox with a failed or unfinished exec or an incomplete DAX result,
the adapter captures guest `dmesg` and the host cgroup's
`memory.events` and `memory.peak`. The two collectors run independently
with bounded timeouts. The adapter records collection errors and retries
cleanup with a bounded backoff. Capture happens after workload timing ends.
Launch failures without a sandbox have no guest or cgroup to inspect.

Evidence is written to `results/paperplanes-evidence` on the runner,
or to the directory named by `PP_BENCH_EVIDENCE_DIR`. Use a private
directory and review the guest output before publishing it.

The adapter shares the runtime's Node HTTP client across ComputeSDK
iterations. It negotiates HTTP/2 when the TLS proxy offers it and falls
back to pooled HTTP/1.1. Enable HTTP/2 on the proxy's client-facing
listener and record negotiated ALPN and connection reuse alongside the
runner spans. See [HTTP transport settings](../../docs/architecture.md#http-latency-diagnostics).

For latency diagnosis, set `PP_BENCH_TRACE_HTTP=1` and capture stderr. The
adapter prints request start, socket send, response headers and body completion
for create and first exec. Join each `paperplanes_burst_http` row to the node
and server `pp_create` phases by sandbox ID. Compare durations within each
process because the runner and node use different monotonic clocks.

To repeat with a different CPU, memory or disk allocation, copy the
released `agent.json` to a new profile ID. Set
`resources.vcpu`, `resources.memory_mb`, `resources.disk_mb` and
`admission.max_per_node` before registering it. Restart both services
after the existing sandboxes are gone, set `PP_BENCH_PROFILE` to the new
ID and repeat the same 100-attempt command. Copy the previous
`latest.json` first because the harness overwrites it.

DAX uses the same registry entry. On the dedicated runtime host, prepare a
separate headless profile with the upstream 8 vCPU and 16 GiB target,
20 GiB disk and access to the public package sources and OpenCode checkout.
The script creates a separate root filesystem from the released image,
pins the package endpoint IPv4 addresses, and registers a cold-start
profile. The customized image lacks the clone initialization metadata
that warm starts require.
Restart both services after the TTI run and after its sandboxes are gone.

```sh
sudo bash bench/computesdk/prepare-dax-profile.sh
sudo systemctl restart paperplanes-node paperplanes-server
```

On an existing host, pass a fresh suffix such as `-r2` when rebuilding
the DAX profile and set `PP_BENCH_PROFILE` to the resulting ID.

```sh
export PP_BENCH_PROFILE=agent-dax
pnpm exec tsx packages/benchsdk-runner/dist/bin.js run \
  benchmarks/sandbox/paperplanes-dax.bench.ts --provider paperplanes \
  --iterations 1 --concurrency 1 --no-ingest
```

### Diagnosing DAX phase times

Keep the upstream command and timers for the comparable run. Run diagnostics
in a separate fresh sandbox so the benchmark's caches stay cold. The
[pinned DAX script](https://github.com/computesdk/benchmarks/blob/5cf32d05b39e97a15072cf1b546dba7117d84a85/benchmarks/scripts/dax-benchmark.sh)
always updates the APT indexes, then installs the declared packages. Use
separate timed exec calls for the index update and install to see what
remains after the bundled image supplies the tools.

- Set `RUST_LOG=info,pp_exec_stats=debug` on the node for the diagnostic
  run. Correlate `pp_create`, `pp_exec` and `pp_exec_stats` by sandbox ID.
  Exec events include guest block write and Ethernet byte deltas, cgroup
  CPU use and throttling, vCPU thread CPU time, memory.high and memory.max
  events, host direct reclaim scans, and I/O pressure time. The end-of-exec
  memory snapshot reports peak and current charges plus anonymous, kernel,
  file, dirty and writeback bytes. Subtract vCPU CPU time from cgroup CPU
  time to estimate other CPU usage. Pair a fall in host reclaim with the
  guest's `pgscan_direct` and typecheck wall time.
  Guest counters describe the whole VM during the exec and are guest-reported.
  The original DAX run executes all phases in a single call. For phase
  attribution, run each upstream step as a separate diagnostic exec on the
  same fresh sandbox, preserving the same workspace and environment.
- Use `GIT_TRACE2_PERF=1` for the pinned shallow fetch and time checkout
  separately. The reported 352,624,640 bytes came from `du` after checkout.
  Compare the fetch's RX bytes and elapsed time with a controlled TCP
  download to `/dev/null` from an allowed endpoint and the same download
  directly on the host. Record link MTU and `ethtool -k` on the guest,
  namespace TAP, both veth endpoints and the physical uplink. Take
  `ip -s link` and `nstat -asz TcpRetransSegs TcpExtTCPRcvCoalesce`
  readings before and after each transfer. Check that allowed downloads
  complete and a fresh connection to a non-allowlisted endpoint is blocked.
- Compare host and guest `/proc/cpuinfo` flags for AVX2, BMI2 and other
  features used by the toolchain. The runtime supplies eight vCPUs for DAX
  and leaves Firecracker's optional CPU template unset. The host quota is
  8.25 CPU-seconds per second for the whole VM, including device emulation.
  Look for cgroup throttling and memory.high events during install and
  typecheck before attributing time to either limit.

The network path uses a virtio-net TAP, a veth pair, stateful forwarding and
masquerade in the namespace and host. The upstream 6.1 guest config builds
virtio-net in. Firecracker configures TAP checksum and segmentation offloads
from the negotiated virtio features. The runtime requests software GRO on the
veth interfaces and the bundled guest requests it on eth0. The routed sandbox
path uses a 1500-byte MTU so a jumbo-capable uplink can still serve peers reached
over standard Ethernet paths. NAT and egress filtering apply to the same
routed traffic.
[Guest kernel config](https://github.com/firecracker-microvm/firecracker/blob/v1.14.1/resources/guest_configs/microvm-kernel-ci-x86_64-6.1.config) ·
[Firecracker virtio-net device](https://github.com/firecracker-microvm/firecracker/blob/v1.14.1/src/vmm/src/devices/virtio/net/device.rs)

Firecracker v1.14.1 supports the `Async` block engine on hosts with
io_uring support, starting at Linux 5.10.51. Upstream measured higher
parallel uncached I/O throughput on NVMe and documents additional CPU
use and device setup latency. Test `PP_NODE_DISK_IO_ENGINE=Async` on a
dedicated node and compare against the default `Sync` with repeated cold
checkouts on the same storage. Verify the selected engine in the drive
attachment event or Firecracker's `GET /vm/config`. Capture deltas in completed
reads, writes, flushes and their timings from guest `/proc/diskstats`.
Use `findmnt -o TARGET,FSTYPE,OPTIONS` to confirm the mount and
`/sys/block/vd*/queue/{scheduler,nr_requests,write_cache}` and
`/sys/block/vd*/mq/*/nr_tags` to record the active scheduler and queue depth.
The pinned release exposes a single queue per drive with 256 descriptors.
The writable ext4 upper and overlay mounts use `noatime`. Ext4 keeps its
default journal commit interval and barriers. `Writeback` honors guest
flushes with either engine.
[Firecracker block I/O engine](https://github.com/firecracker-microvm/firecracker/blob/v1.14.1/docs/api_requests/block-io-engine.md) ·
[Firecracker block caching](https://github.com/firecracker-microvm/firecracker/blob/v1.14.1/docs/api_requests/block-caching.md)
