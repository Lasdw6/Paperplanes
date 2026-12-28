#!/usr/bin/env bash
# Run as root on an isolated systemd test host. Pass the pp-server lib test binary.
set -euo pipefail

test_binary="$(realpath "$1")"
repo="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
fixture="$(mktemp -d "$repo/.sandbox-type-switch-test.XXXXXXXX")"
pid=
cleanup() {
    if [[ -n "$pid" ]]; then
        kill "$pid" 2>/dev/null || :
        wait "$pid" 2>/dev/null || :
    fi
    rm -rf -- "$fixture"
}
trap cleanup EXIT
mkdir -m 0700 "$fixture/bootstrap" "$fixture/node" "$fixture/netns" "$fixture/lib"
touch "$fixture/lock"
cp -- "$repo/deploy/terraform/aws/host/durable_files.sh" "$fixture/lib/"
helper="$fixture/sandbox-internet"
install -m 0755 "$repo/deploy/terraform/aws/host/sandbox-internet.sh" "$helper"

unshare --net -- sh -ec 'touch "$1"; exec sleep infinity' sh "$fixture/ready" &
pid=$!
for _ in {1..50}; do
    if [[ -f "$fixture/ready" ]]; then break; fi
    sleep .1
done
test -f "$fixture/ready"

unit=(--wait --pipe --collect --service-type=exec
    "--property=NetworkNamespacePath=/proc/$pid/ns/net"
    "--property=TemporaryFileSystem=/usr/local:ro /var/lib:rw /run:rw")
node_mounts="$fixture/node:/var/lib/paperplanes/node $fixture/netns:/run/netns"
helper_mounts="$helper:/usr/local/sbin/paperplanes-sandbox-internet $fixture/lib:/usr/local/lib/paperplanes"
switch_mounts="$fixture/bootstrap:/var/lib/paperplanes-bootstrap $fixture/lock:/run/paperplanes-guest-access.lock"
node_props=()
while IFS= read -r property; do
    node_props+=("--property=$property")
done < <(sed -n -E '/^(UMask|NoNewPrivileges|ProtectSystem|PrivateTmp|ReadWritePaths|CapabilityBoundingSet)=/p' "$repo/install/paperplanes-node.service")

change_switch() {
    local mounts=("--property=BindPaths=$node_mounts $switch_mounts"
        "--property=BindReadOnlyPaths=$helper_mounts")
    systemd-run "${unit[@]}" "${mounts[@]}" /bin/bash /usr/local/sbin/paperplanes-sandbox-internet "$@"
}

probe() {
    local mounts=("--property=BindPaths=$node_mounts" "--property=BindReadOnlyPaths=$helper_mounts $switch_mounts")
    local test_case=node::type_internet::tests::managed_type_switch_under_the_shipped_node_sandbox
    systemd-run "${unit[@]}" "${node_props[@]}" "${mounts[@]}" "--setenv=PP_TEST_MANAGED_TYPE_SWITCH=$1" "$test_binary" --nocapture --ignored --exact "$test_case"
}

change_switch close
probe off
change_switch trial
probe trial
change_switch commit on
probe on
(
    flock -n 9
    probe busy
) 9<"$fixture/lock"
change_switch close
probe off
nsenter --net="/proc/$pid/ns/net" -- nft delete table inet paperplanes_guest_access
probe missing
