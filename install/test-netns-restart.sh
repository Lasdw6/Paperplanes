#!/usr/bin/env bash
set -euo pipefail

test_binary="$(realpath -- "$1")"
node_binary=""
if [[ $# == 2 ]]; then node_binary="$(realpath -- "$2")"; fi
node_unit="$(dirname -- "${BASH_SOURCE[0]}")/paperplanes-node.service"
fixture="$(mktemp -d /run/pp-netns-restart.XXXXXX)"
unit="pp-netns-restart-${fixture##*.}.service"
unit_path="/run/systemd/system/$unit"
created_cgroup_root=
host_network_pid=
peers=()
cleanup() {
    local status=$?
    if (( status != 0 )); then
        journalctl -u "$unit" --no-pager -n 30 >&2 || :
        tail -60 "$fixture/node.log" >&2 || :
    fi
    systemctl stop "$unit" 2>/dev/null || :
    for pid in "${peers[@]}" "$host_network_pid"; do
        if [[ -n "$pid" ]]; then
            kill "$pid" 2>/dev/null || :
            wait "$pid" 2>/dev/null || :
        fi
    done
    rm -f -- "$unit_path" "$unit_path.d/fixture.conf"
    rmdir -- "$unit_path.d" 2>/dev/null || :
    systemctl daemon-reload || :
    if [[ -n "$created_cgroup_root" ]]; then rmdir -- "$created_cgroup_root" 2>/dev/null || :; fi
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

mkdir -m 0700 "$fixture/names" "$fixture/host-lock" "$fixture/cgroups" "$fixture/sandbox" "$fixture/node-state"
install -m 0755 "$test_binary" "$fixture/recovery-test"
if [[ -n "$node_binary" ]]; then install -m 0755 "$node_binary" "$fixture/node"; fi
instance="$(cat /proc/sys/kernel/random/uuid)"
printf '%s\n' "$instance" >"$fixture/instance"
second="$(cat /proc/sys/kernel/random/uuid)"
printf '%s\n' "$second" >"$fixture/next-instance"
echo prepare >"$fixture/phase"
# "$1" is the argument of the shell running in the fixture network.
# shellcheck disable=SC2016
unshare --net sh -ec 'echo ready >"$1"; exec sleep infinity' sh "$fixture/host-network" &
host_network_pid=$!
wait_for_file "$fixture/host-network"
# Exercise the installed service policy. Replace the production socket
# dependency and executable only, and grant the fixture its own state paths.
sed '/^Requires=paperplanes-node.socket$/d' "$node_unit" >"$unit_path"
mkdir -p "$unit_path.d"
if [[ ! -d /sys/fs/cgroup/paperplanes-vms ]]; then
    mkdir /sys/fs/cgroup/paperplanes-vms
    created_cgroup_root=/sys/fs/cgroup/paperplanes-vms
fi
cat >"$unit_path.d/fixture.conf" <<EOF
[Unit]
StartLimitIntervalSec=0
[Service]
Type=exec
RemainAfterExit=yes
Restart=no
EnvironmentFile=
Environment=PP_NETNS_RESTART_FIXTURE=$fixture
Environment=LC_ALL=C
NetworkNamespacePath=/proc/$host_network_pid/ns/net
ReadWritePaths=$fixture
BindPaths=$fixture/names:/run/netns $fixture/node-state:/var/lib/paperplanes/node
BindReadOnlyPaths=$fixture/host-lock:/run/paperplanes-host $fixture/cgroups:/sys/fs/cgroup/paperplanes-vms
StandardOutput=append:$fixture/node.log
StandardError=inherit
ExecStart=
ExecStart=/bin/bash $fixture/start
EOF
cat >"$fixture/start" <<'SH'
set -eu
fixture=$PP_NETNS_RESTART_FIXTURE
phase=$(cat "$fixture/phase")
case "$phase" in
    no-socket|busy-lock|bad-lock)
        exec "$fixture/node" node --sandbox-dir "$fixture/sandbox" --firecracker "$fixture/firecracker"
        ;;
    no-kvm|bad-version|bad-storage)
        # These paths fail before any KVM ioctl. Isolate the fixture even
        # on CI runners that do not expose a physical KVM device.
        mount -t tmpfs tmpfs /dev
        mknod /dev/null c 1 3
        if [[ "$phase" == no-kvm ]]; then
            touch /dev/kvm
        else
            mknod /dev/kvm c 1 3
        fi
        exec python3 "$fixture/start-node.py"
        ;;
    *)
        if [[ "$phase" == unreadable-firewall ]]; then export PATH="$fixture/unreadable-bin:$PATH"; fi
        if [[ "$phase" == bad-link-dump ]]; then export PATH="$fixture/bad-link-bin:$PATH"; fi
        exec "$fixture/recovery-test" --nocapture --ignored --exact firecracker::reattach_integration::systemd_restart_keeps_the_survivor_network
        ;;
esac
SH
cat >"$fixture/start-node.py" <<'PY'
import os
import socket

fixture = os.environ["PP_NETNS_RESTART_FIXTURE"]
node = f"{fixture}/node"
path = f"{fixture}/node.sock"
if os.path.exists(path):
    os.unlink(path)
listener = socket.socket(socket.AF_UNIX)
listener.bind(path)
listener.listen()
os.dup2(listener.fileno(), 3, inheritable=True)
os.set_inheritable(3, True)
os.environ.update(LISTEN_PID=str(os.getpid()), LISTEN_FDS="1", LISTEN_FDNAMES="node")
os.execv(node, [
    node, "node", "--sandbox-dir", f"{fixture}/sandbox", "--firecracker", f"{fixture}/firecracker",
    "--jailer", f"{fixture}/firecracker", "--assets", fixture, "--state", f"{fixture}/node-state",
    "--database-dir", fixture, "--token-file", f"{fixture}/node.token",
])
PY
cat >"$fixture/firecracker" <<'SH'
#!/bin/sh
test "$(cat "$PP_NETNS_RESTART_FIXTURE/phase")" != bad-version || exit 3
printf '%s\n' 'Firecracker v1.19.0'
SH
chmod 0755 "$fixture/firecracker"
printf 'fixture-node-token\n' >"$fixture/node.token"
printf 0 >"$fixture/api-mode"
nsenter --net="/proc/$host_network_pid/ns/net" -- sysctl -qw net.ipv4.ip_forward=1
systemctl daemon-reload
systemctl start "$unit"
launch_peer() {
    local id="$1" ready="$2" node_pid network socket peer
    node_pid="$(systemctl show --property=MainPID --value "$unit")"
    network="pp-${id//-/}"
    socket="$fixture/sandbox/jails/firecracker/$id/root/api.sock"
    # The jailer normally moves Firecracker out of the daemon's systemd cgroup.
    # Keep the test peer outside that cgroup and enter the network created by the daemon.
    PP_NETNS_RESTART_FIXTURE="$fixture" nsenter --net="/proc/$node_pid/root/run/netns/$network" -- python3 - "$socket" "$fixture/$ready-peer" "$(cat "$fixture/$ready-uid")" <<'PY' &
import ctypes
import os
import socket
import sys
import time

assert ctypes.CDLL(None).prctl(15, b"firecracker", 0, 0, 0) == 0
mode_fd = os.open(os.path.join(os.environ["PP_NETNS_RESTART_FIXTURE"], "api-mode"), os.O_RDONLY)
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
            if os.pread(mode_fd, 1, 0) == b"1":
                while os.pread(mode_fd, 1, 0) == b"1":
                    time.sleep(0.01)
                continue
            conn.sendall(b'HTTP/1.1 200 OK\r\nContent-Length: 19\r\n\r\n{"state":"Running"}')
PY
    peer=$!
    peers+=("$peer")
    wait_for_file "$fixture/$ready-peer"
    mkdir "$fixture/cgroups/$id"
    printf '%s\n' "$peer" >"$fixture/cgroups/$id/cgroup.procs"
    printf 'populated 1\nfrozen 0\n' >"$fixture/cgroups/$id/cgroup.events"
    awk '{print $22}' "/proc/$peer/stat" >"$fixture/$ready-start"
}

wait_for_file "$fixture/ready"
launch_peer "$instance" ready
for stage in first second; do
    node_pid="$(systemctl show --property=MainPID --value "$unit")"
    # Pin the previous mount namespace inode against reuse across this restart.
    exec {old_mount_fd}<"/proc/$node_pid/ns/mnt"
    echo "$stage" >"$fixture/phase"
    systemctl restart "$unit"
    if [[ "$stage" == first ]]; then
        wait_for_file "$fixture/second-ready"
        launch_peer "$second" second-ready
    else
        wait_for_file "$fixture/passed"
    fi
    test "$(awk '{print $22}' "/proc/${peers[0]}/stat")" = "$(cat "$fixture/ready-start")"
    exec {old_mount_fd}<&-
done
test "$(awk '{print $22}' "/proc/${peers[1]}/stat")" = "$(cat "$fixture/second-ready-start")"
echo "Reattached healthy Internet and Off peers across two installed-unit restarts."

net() { nsenter --net="/proc/$host_network_pid/ns/net" -- "$@"; }
first_link="ppv000${instance:0:8}"
second_link="ppv001${second:0:8}"
net nft delete table inet "paperplanes_$first_link"
assert_fenced() {
    net ip -j link show dev "$first_link" | python3 -c 'import json,sys; assert "UP" not in json.load(sys.stdin)[0]["flags"]'
    net ip -j link show dev "$second_link" | python3 -c 'import json,sys; assert "UP" in json.load(sys.stdin)[0]["flags"]'
}

if [[ -n "$node_binary" ]]; then
    for phase in no-socket no-kvm bad-version bad-storage no-socket; do
        net ip link set dev "$first_link" up
        : >"$fixture/node.log"
        echo "$phase" >"$fixture/phase"
        systemctl restart "$unit"
        wait_for_file "$fixture/node.log"
        case "$phase" in
            no-socket) grep -q 'requires paperplanes-node.socket' "$fixture/node.log" ;;
            no-kvm) grep -q '/dev/kvm is required' "$fixture/node.log" ;;
            bad-version) grep -q 'firecracker.*--version' "$fixture/node.log" ;;
            bad-storage) grep -q 'sandbox disks and SQLite require separate filesystems' "$fixture/node.log" ;;
        esac
        assert_fenced
    done
fi

if [[ -n "$node_binary" ]]; then
    (
        flock -x 9
        net ip link set dev "$first_link" up
        : >"$fixture/node.log"
        echo busy-lock >"$fixture/phase"
        systemctl restart "$unit"
        wait_for_file "$fixture/node.log"
        grep -q 'another node holds the host network lock, or a command left over from the previous start' "$fixture/node.log"
        net ip -j link show dev "$first_link" | python3 -c 'import json,sys; assert "UP" in json.load(sys.stdin)[0]["flags"]'
    ) 9<"$fixture/host-lock"

    # Broken lock permissions must not suppress fencing as contention does.
    chmod 0755 "$fixture/host-lock"
    : >"$fixture/node.log"
    echo bad-lock >"$fixture/phase"
    systemctl restart "$unit"
    wait_for_file "$fixture/node.log"
    grep -q 'must be accessible only to root' "$fixture/node.log"
    chmod 0700 "$fixture/host-lock"
    assert_fenced
fi

net ip link set dev "$first_link" up
printf 1 >"$fixture/api-mode"
echo hung-api >"$fixture/phase"
systemctl restart "$unit"
wait_for_file "$fixture/hung-fenced"
printf 0 >"$fixture/api-mode"
assert_fenced

mkdir "$fixture/unreadable-bin"
printf '#!/bin/sh\nexit 1\n' >"$fixture/unreadable-bin/nft"
chmod 0755 "$fixture/unreadable-bin/nft"
net ip link set dev "$first_link" up
echo unreadable-firewall >"$fixture/phase"
systemctl restart "$unit"
wait_for_file "$fixture/unreadable-fenced"

rm -- "$fixture/passed"
echo resume >"$fixture/phase"
systemctl restart "$unit"
wait_for_file "$fixture/passed"
echo "Fenced unguarded links during startup failures and recovered both peers."

# The VM record still says Off. Change the live policy from the surviving
# peer's namespace, where the next node has no old namespace bind mount.
nsenter --net="/proc/${peers[1]}/ns/net" -- nft add rule inet paperplanes egress accept
rm -- "$fixture/passed"
echo off-drift >"$fixture/phase"
systemctl restart "$unit"
wait_for_file "$fixture/passed"
if nsenter --net="/proc/${peers[1]}/ns/net" -- nft list chain inet paperplanes egress | grep -qw accept; then
    echo "Off network retained its unexpected allow rule" >&2
    exit 1
fi

# Disable ip entirely. Enumeration and link-down must still work.
mkdir "$fixture/bad-link-bin"
printf '#!/bin/sh\nexit 1\n' >"$fixture/bad-link-bin/ip"
chmod 0755 "$fixture/bad-link-bin/ip"
net ip link set dev "$first_link" alias ""
unrelated=ppvfff00ffaa00
net ip link add "$unrelated" type veth peer name unrelated
net ip link set dev "$unrelated" up
echo bad-link-dump >"$fixture/phase"
systemctl restart "$unit"
wait_for_file "$fixture/fallback-fenced"
for device in "$first_link" "$second_link"; do
    net ip -j link show dev "$device" | python3 -c 'import json,sys; assert "UP" not in json.load(sys.stdin)[0]["flags"]'
done
net ip -j link show dev "$unrelated" | python3 -c 'import json,sys; assert "UP" in json.load(sys.stdin)[0]["flags"]'
echo "Fenced and repaired changed Off rules, and disabled both managed links without ip."
