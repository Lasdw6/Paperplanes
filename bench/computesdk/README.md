# Paperplanes in ComputeSDK Burst TTI and DAX

Use a dedicated Paperplanes host installed with the
[release procedure](../../docs/install.md) and a separate Linux runner. Expose
the loopback API through a TLS reverse proxy on a private network or through
an encrypted tunnel. The runner needs the operate bearer for create and exec
and the admin bearer for cleanup of the temporary sandboxes it creates.

To reproduce the 100-attempt configuration, prepare a profile directory
before installing release `v0.1.0-alpha.2`. Use the bundled headless Node
image and keep the shipped start mode and launch concurrency.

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
cp "$PP_RUNTIME_CHECKOUT/bench/computesdk/paperplanes.ts" benchmarks/sandbox/
cat >> benchmarks/sandbox/providers.ts <<'TS'

import { paperplanesParticipant } from './paperplanes.js';
providers.push(paperplanesParticipant);
TS
mkdir -p node_modules/@computesdk
ln -s ../.pnpm/@computesdk+provider@2.1.31/node_modules/@computesdk/provider \
  node_modules/@computesdk/provider

export PP_BENCH_URL PP_BENCH_OPERATE_TOKEN PP_BENCH_ADMIN_TOKEN
export PP_BENCH_PROFILE=agent-burst
# Set NODE_EXTRA_CA_CERTS to your CA file if the endpoint uses a private CA.
pnpm exec tsx packages/benchsdk-runner/dist/bin.js run \
  benchmarks/sandbox/tti.bench.ts --provider paperplanes \
  --iterations 100 --concurrency 100 --no-ingest
```

Supply the URL and bearer values through your runner's secret store. The
public harness writes `results/burst_tti/latest.json`. The task emits a
sandbox ID in its logs for correlation. Replace those IDs with sample
numbers before publishing traces.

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
  benchmarks/sandbox/dax.bench.ts --provider paperplanes \
  --iterations 1 --concurrency 1 --no-ingest
```
