# PR #167 bare-metal live upgrade and restart retest

**The 16-sandbox live upgrade and fault probes (a), (c), (d) and (e) passed. Every guest in probe (b) survived both plain restarts, SIGKILL and a confirmed 30-second node outage.** The node-only stop failed the 30-second condition because the active socket restarted the node. Stopping the node and socket together produced the full outage. [Restart results and per-guest gaps](#restart-command-gaps) · [Machine-readable summary](summary.json)

## Fixture

Both bundles were built from revision `b17a887fa5c792072e7a10fc19e93a25fc3c7270` on Spot c5.metal in `us-east-2`. The fixture used Ubuntu 24.04 AMI `ami-064e9f551eeaee19a`, KVM, Firecracker and a dedicated 96 GiB XFS volume with reflink. SSM carried the driver and evidence. [Tested revision](https://github.com/Lasdw6/Paperplanes/tree/b17a887fa5c792072e7a10fc19e93a25fc3c7270) · [Host inventory](raw/host.txt)

Bundle A used `v0.0.0`. Bundle B used a local `v0.1.0` edit to the package version and lockfile. Both reported `v2-reattach-7` through `paperplanes version --upgrade-compat`. The runtime checksums differed and the compatibility manifests matched. The baseline used the stock node unit and 16 prepared network slots. [A protocol](raw/bundle-A-runtime-compat.json) · [B protocol](raw/bundle-B-runtime-compat.json) · [Version patch](raw/bundle-B-version-only.patch) · [Installed unit](raw/installed-node-unit.txt)

```sh
python3 -B bench/reliability/upgrade-under-load.py \
  --config /srv/upgrade-167-r3/raw/upgrade-config.json \
  --sandboxes 16 --max-command-gap-ms 30000 \
  --approve-delete-created --out /srv/upgrade-167-r3/raw/upgrade-evidence.json
```

The restart probe creates a fresh cohort after the stock runner commits B and deletes its guests. The first attempt verified all 16 guests across the first restart, with command gaps of 254–258 ms. The create then returned HTTP 409 at the stock `agent` profile's 16-guest limit. The retry starts with 15 guests to leave a slot for the new guest. [First attempt log](raw/probe-driver.log#L13) · [Profile limit](https://github.com/Lasdw6/Paperplanes/blob/b17a887fa5c792072e7a10fc19e93a25fc3c7270/profiles/agent.json#L8) · [Driver](driver/probe-scenarios.py)

Each guest runs a command approximately every 250 ms, with the original streams continuing across all steps. Commands validate the guest boot ID and a marker written inside the guest. The driver compares Firecracker PID, `/proc` start ticks and expected cgroup membership, then cross-checks the node inventory. Gaps measure the longest interval between consecutive successful command completions bracketing each action. [Stock runner](https://github.com/Lasdw6/Paperplanes/blob/b17a887fa5c792072e7a10fc19e93a25fc3c7270/bench/reliability/upgrade-under-load.py) · [AWS and SSM driver](driver/aws-run.py) · [Build and main run](driver/build-and-run.sh)

## Main run command gaps

The injected installer exited 2 and rolled back to A. The forward installer exited 0 and committed B. All 16 guests kept their boot ID, Firecracker PID and process start ticks across both phases. The runner deleted all 16 guests through the API. The largest rollback gap was 3,772 ms and the largest forward gap was 2,519 ms, against a 30,000 ms limit. [Runner measurements](raw/upgrade-evidence.json) · [Node journal](raw/main-systemd.log)

| Sandbox ID | Rollback (ms) | Forward (ms) |
| --- | ---: | ---: |
| `e3036eaa-bdc4-42aa-814f-ee9f895c6834` | 3,772 | 2,517 |
| `5c78818d-4fe4-4535-9449-8d441f03f757` | 3,522 | 2,262 |
| `94673657-bcfb-44e2-8ce4-8878b908b947` | 3,520 | 2,266 |
| `d1136446-6140-4ac2-8cd6-f46876ea3d67` | 3,771 | 2,512 |
| `8535ad65-7c3a-4b2e-8fbb-6b40904fd757` | 3,523 | 2,266 |
| `32c0f8f4-c6c9-40ca-a9f9-b978fd80322a` | 3,520 | 2,512 |
| `12e24780-d36e-4bc2-aabe-fdf45a37aaa1` | 3,770 | 2,512 |
| `405e0f5f-8311-4532-bdeb-e7d0dff4d429` | 3,519 | 2,265 |
| `91e974a9-36c9-465b-8ff5-d368c42fcff0` | 3,521 | 2,263 |
| `b210bfdd-15c8-4448-a2f1-fd7cfcf9b771` | 3,767 | 2,519 |
| `9f03d4e2-cd0c-46ca-8816-e2b756fa2ca5` | 3,768 | 2,511 |
| `d457205d-7f54-45a1-9600-3906f7899970` | 3,522 | 2,265 |
| `347d7f7e-0333-40f4-a8cf-d8cc48c601d8` | 3,521 | 2,264 |
| `e76db1c6-a1a2-42db-aab2-630c12768712` | 3,519 | 2,264 |
| `69d9330a-4709-4392-b63d-af6d31c6f7d6` | 3,517 | 2,264 |
| `d7e6e706-1e5d-47e5-800c-051a8c3d4c4a` | 3,522 | 2,267 |

## Restart command gaps

The replacement built both bundles and passed the 16-guest main run again. Its worst gaps were 3,772 ms during rollback and 2,519 ms during commit. After the runner deleted its guests, probe (b) created 15 new guests. Ordinary admission had already retired the active upgrade handoff before each restart. [Replacement main run](raw/restart-retry/upgrade-evidence.json) · [Restart measurements and command samples](raw/restart-retry/probes.json)

| Step | Result | Command gaps (ms) |
| --- | --- | ---: |
| [First restart](raw/restart-retry/b-systemd.log#L1) | **Pass.** All 15 original guests retained their Firecracker identity and guest boot ID. | 299–305 |
| [Second restart](raw/restart-retry/b-systemd.log#L7) | **Pass.** The 15 original guests and the newly created guest retained their Firecracker identities and guest boot IDs. | 9,657–10,020 |
| [SIGKILL](raw/restart-retry/b-systemd.log#L60) | **Pass.** Systemd restarted the killed node automatically and all 16 guests survived. | 2,258–2,431 |
| [Node-only stop](raw/restart-retry/b-systemd.log#L65) | **Failed to hold the node down.** The socket reactivated it. All 16 guests survived and could exec. | 407–410 |
| [30 s stop with socket](raw/restart-retry/b-systemd.log#L70) | **Pass.** All 16 guests survived the confirmed 30,116 ms stop window and could exec after start. | 30,392–30,657 |

The node-only `systemctl stop` returned 0 and warned that `paperplanes-node.socket` was still active. The node had a new PID at the 255 ms poll. The driver then stopped the node and socket together. The API service also stopped through its socket dependency, and the guest command streams continued issuing requests. Every node-PID poll was zero for at least 30 seconds until the driver started the socket, node and API together. [Systemctl warning](raw/restart-retry/probes.json#L1752) · [Node and socket journal](raw/restart-retry/b-systemd.log#L65) · [Socket unit](https://github.com/Lasdw6/Paperplanes/blob/b17a887fa5c792072e7a10fc19e93a25fc3c7270/install/paperplanes-node.socket#L5) · [API unit dependency](https://github.com/Lasdw6/Paperplanes/blob/b17a887fa5c792072e7a10fc19e93a25fc3c7270/install/paperplanes-server.service#L4)

The second plain restart spent about 9.46 seconds in the node stop phase. The API logged request deadline errors during that interval. All 16 guests resumed exec with their original identities. [Shutdown journal](raw/restart-retry/b-systemd.log#L7)

| Sandbox ID | First restart (ms) | Second restart (ms) | SIGKILL (ms) | Node-only stop (ms) | 30 s stop with socket (ms) |
| --- | ---: | ---: | ---: | ---: | ---: |
| `c3deb985-d454-43ae-9fea-b7df664f8d97` | 305 | 10,016 | 2,259 | 408 | 30,392 |
| `1a47fe6d-3c4a-433b-8117-54ceb9187955` | 304 | 10,016 | 2,263 | 409 | 30,457 |
| `c6114297-af83-4de0-a703-9e9e416b1ff7` | 301 | 10,015 | 2,260 | 408 | 30,431 |
| `5dad7884-56e8-4c02-ba7c-12e381ac93d8` | 301 | 10,014 | 2,262 | 410 | 30,446 |
| `13a6a49e-74e7-42bf-8290-59ab845f30cc` | 299 | 10,015 | 2,261 | 409 | 30,426 |
| `b1044807-2f38-4e32-b036-140722842063` | 301 | 10,016 | 2,263 | 408 | 30,394 |
| `fe4de8b6-399d-4000-96f7-dae148e04a7e` | 303 | 10,014 | 2,261 | 408 | 30,418 |
| `27989e43-ed65-4bc0-9361-8865fa13ef29` | 301 | 10,017 | 2,265 | 409 | 30,430 |
| `b1725f16-1b87-49a6-aab6-5342c01827b4` | 302 | 10,020 | 2,258 | 407 | 30,431 |
| `fc14d960-68e1-43bf-bd41-d43eae662deb` | 299 | 10,018 | 2,261 | 408 | 30,420 |
| `0fb83c19-dcc4-4492-8795-9b5e67d0f98b` | 302 | 10,015 | 2,258 | 408 | 30,410 |
| `f7ccd55b-6fea-4ba6-8005-57fa377e7f22` | 301 | 10,016 | 2,262 | 410 | 30,409 |
| `49f42894-a4cb-4e37-8a5e-57f426d926a4` | 300 | 10,015 | 2,259 | 409 | 30,657 |
| `7f68f781-7fe7-4395-838c-28ebee8757d3` | 299 | 10,015 | 2,264 | 409 | 30,409 |
| `bcdda7b7-f51c-4f0a-960a-adb43d1f91cb` | 299 | 10,016 | 2,261 | 410 | 30,424 |
| `b9a2a6ad-feeb-48b1-9df2-6bbd9b6643ed` (new) | — | 9,657 | 2,431 | 410 | 30,451 |

## Additional regression probes

| Probe | Result | Evidence |
| --- | --- | --- |
| (a) Kill a Firecracker during the swap | **Pass.** The victim's cgroup and jail were removed and its database row was marked dead. B committed. The other 15 kept their guest boot IDs and Firecracker process identities. Their command gaps were 11,797–12,078 ms. | [Measurements](raw/probes.json) · [Node journal](raw/a-systemd.log) |
| (c) Tear down prepared networks on shutdown | **Pass.** All five prepared namespaces, TAP-backed stacks, host veths and associated nftables entries in the pre-stop inventory were gone after a successful node exit. | [Inventories](raw/probes.json) · [Node journal](raw/c-systemd.log) |
| (d) SIGKILL the installer mid-swap, then recover | **Pass.** The installer died after the durable swap marker appeared. `--recover` exited 0, restored A and removed the fence and backup. Both guests retained their boot IDs and Firecracker identities. Their command gaps were 13,029 and 13,037 ms. | [Measurements](raw/probes.json) · [Node journal](raw/d-systemd.log) |
| (e) Degraded mode and second recovery | **Pass.** Removing `CAP_SYS_PTRACE` forced reattachment to fail. While degraded, list and detail returned HTTP 200 with the degraded header. Health and mutations returned HTTP 503. The first explicit `--recover` exited 3 with the fault in place and the guests alive. After the stock capability was restored, the second `--recover` exited 0 and restored exec on both original Firecracker processes and guest boot IDs. Their gaps were 111,376 and 111,377 ms. | [HTTP and process measurements](raw/probes.json) · [Permission error](raw/e-systemd.log#L13) · [Degraded recovery](raw/e-recover-with-fault.log#L1) · [Namespace open](https://github.com/Lasdw6/Paperplanes/blob/b17a887fa5c792072e7a10fc19e93a25fc3c7270/crates/pp-vmm/src/firecracker/socket.rs#L418) |

## AWS cleanup

- EC2 confirmed `i-0994d7b38b45e74ae` terminated. The final describe sequence began at 16:35:07 UTC and found zero nonterminal instances, volumes, security groups, keypairs, ENIs and active Spot requests for `Run=upgrade-167-r3`. The replacement launcher independently rechecked termination and the empty tagged inventory before launching. [First host cleanup](raw/aws-cleanup.json) · [Replacement preflight](raw/restart-retry/aws-cleanup.json)
- EC2 confirmed `i-0a47815f90f09825a` terminated after the launcher canceled its Spot request and requested termination. The final describe sequence began at 17:07:21 UTC and found zero nonterminal instances, volumes, security groups, keypairs, ENIs and active Spot requests for `Run=upgrade-167-r3`. [Replacement cleanup](raw/restart-retry/aws-cleanup.json)
