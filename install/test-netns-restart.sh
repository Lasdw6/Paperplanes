#!/usr/bin/env bash
set -euo pipefail

test_binary="$(realpath -- "$1")"
node_unit="$(dirname -- "${BASH_SOURCE[0]}")/paperplanes-node.service"
fixture="$(mktemp -d /run/pp-netns-restart.XXXXXX)"
unit="pp-netns-restart-${fixture##*.}.service"
host_network_pid=
peer_pid=
cleanup() {
    local status=$?
    if (( status != 0 )); then journalctl -u "$unit" --no-pager -n 80 >&2 || :; fi
    systemctl stop "$unit" 2>/dev/null || :
    for pid in "$peer_pid" "$host_network_pid"; do
        if [[ -n "$pid" ]]; then
            kill "$pid" 2>/dev/null || :
            wait "$pid" 2>/dev/null || :
        fi
    done
    rm -rf -- "$fixture"
}
trap cleanup EXIT

wait_for_file() {
    local deadline=$(( SECONDS + 30 ))
    until [[ -s "$1" ]]; do
        if (( SECONDS >= deadline )); then return 1; fi
        sleep .1
    done
}

mkdir -m 0700 "$fixture/names" "$fixture/host-lock" "$fixture/cgroups"
instance="$(cat /proc/sys/kernel/random/uuid)"
printf '%s\n' "$instance" >"$fixture/instance"
echo prepare >"$fixture/phase"
# "$1" is the argument of the shell running in the fixture network.
# shellcheck disable=SC2016
unshare --net sh -ec 'echo ready >"$1"; exec sleep infinity' sh "$fixture/host-network" &
host_network_pid=$!
wait_for_file "$fixture/host-network"
options=()
while IFS= read -r setting; do options+=(--property="$setting"); done < <(
    sed -n -E '/^(ProtectSystem|PrivateTmp|NoNewPrivileges|CapabilityBoundingSet|UMask)=/p' "$node_unit"
)
systemd-run --unit="$unit" --quiet --collect --remain-after-exit --service-type=exec \
    "${options[@]}" --setenv="PP_NETNS_RESTART_FIXTURE=$fixture" --setenv=LC_ALL=C \
    --property="NetworkNamespacePath=/proc/$host_network_pid/ns/net" \
    --property="ReadWritePaths=$fixture /run/netns /run/paperplanes-host" \
    --property="BindPaths=$fixture/names:/run/netns $fixture/host-lock:/run/paperplanes-host" \
    "$test_binary" --nocapture --ignored --exact firecracker::reattach_integration::systemd_restart_keeps_the_survivor_network
wait_for_file "$fixture/ready"
node_pid="$(systemctl show --property=MainPID --value "$unit")"
# Keep the first mount namespace inode allocated so Linux cannot reuse its ID.
# The restarted service still receives its own, private mount namespace.
exec {old_mount_fd}<"/proc/$node_pid/ns/mnt"
network="pp-${instance//-/}"
socket="$fixture/jails/$instance/root/api.sock"

# The jailer normally moves Firecracker out of the daemon's systemd cgroup.
# Keep the test peer outside that cgroup and enter the network created by the daemon.
nsenter --net="/proc/$node_pid/root/run/netns/$network" -- python3 - "$socket" "$fixture/peer-ready" "$(cat "$fixture/uid")" <<'PY' &
import ctypes
import os
import socket
import sys

assert ctypes.CDLL(None).prctl(15, b"firecracker", 0, 0, 0) == 0
with socket.socket(socket.AF_UNIX) as listener:
    listener.bind(sys.argv[1])
    uid = int(sys.argv[3])
    os.chown(sys.argv[1], uid, -1)
    with open(sys.argv[2], "w") as ready:
        os.setuid(uid)
        listener.listen()
        ready.write("ready\n")
    while True:
        conn, _ = listener.accept()
        with conn:
            conn.recv(4096)
            conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
PY
peer_pid=$!
wait_for_file "$fixture/peer-ready"
mkdir "$fixture/cgroups/$instance"
printf '%s\n' "$peer_pid" >"$fixture/cgroups/$instance/cgroup.procs"
printf 'populated 1\nfrozen 0\n' >"$fixture/cgroups/$instance/cgroup.events"
echo reattach >"$fixture/phase"
systemctl restart "$unit"
wait_for_file "$fixture/passed"
kill -0 "$peer_pid"
exec {old_mount_fd}<&-
echo "Reattached the live peer and its existing TAP after systemd restart."
