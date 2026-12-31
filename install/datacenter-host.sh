#!/usr/bin/env bash
# Host steps of a data center install. Only the root install worker runs this,
# from the source archive whose digest the owner approved.
set -euo pipefail
umask 077

source_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
state=/var/lib/pilot-assess-install
unit_dir=/etc/systemd/system
mount_dir=/var/lib/paperplanes-sandboxes
mount_unit='var-lib-paperplanes\x2dsandboxes.mount'
runtime_units=(paperplanes-node.socket paperplanes-node.service paperplanes-server.service
    paperplanes-datacenter-proxy.service)
baseline="$state/baseline.json"
# shellcheck source=deploy/terraform/aws/host/durable_files.sh
source "$source_dir/deploy/terraform/aws/host/durable_files.sh"
# shellcheck source=install/managed-staging.sh
source "$source_dir/install/managed-staging.sh"

# What the upgrade executor writes by itself, in folders that nothing else uses.
upgrade_dirs=(/var/lib/paperplanes-host-ops /etc/paperplanes-host-ops /usr/local/lib/paperplanes-host-ops)

# Children come before their parents so removal can walk the list in order.
directories=("$unit_dir/paperplanes-node.service.d" "$unit_dir/paperplanes-server.service.d"
    /etc/paperplanes/profiles /etc/paperplanes /etc/pilot
    /var/lib/paperplanes/assets /var/lib/paperplanes/node /var/lib/paperplanes/server
    /var/lib/paperplanes "$mount_dir" /run/paperplanes-host "${upgrade_dirs[@]}")

# Record what is missing before the first change. Removal only deletes from this list.
record_baseline() {
    [[ ! -e "$baseline" ]] || return 0
    local path name missing=() accounts=() groups=()
    for path in "${directories[@]}"; do [[ -e "$path" || -L "$path" ]] || missing+=("$path"); done
    for name in paperplanes paperplanes-build; do getent passwd "$name" >/dev/null || accounts+=("$name"); done
    for name in paperplanes paperplanes-build paperplanes-node; do getent group "$name" >/dev/null || groups+=("$name"); done
    python3 - "$baseline" "$(sysctl -n net.ipv4.ip_forward)" "$(sysctl -n net.ipv4.conf.all.accept_redirects)" \
        "${missing[*]}" "${accounts[*]}" "${groups[*]}" <<'PY'
import json, os, sys
path, forward, redirects, directories, accounts, groups = sys.argv[1:]
data = {"ip_forward": forward, "accept_redirects": redirects, "directories": directories.split(), "accounts": accounts.split(), "groups": groups.split()}
with open(path + ".new", "w") as handle:
    json.dump(data, handle, sort_keys=True)
    handle.flush()
    os.fsync(handle.fileno())
os.rename(path + ".new", path)
os.sync()
PY
}

recorded() {
    python3 -c 'import json,sys; v=json.load(open(sys.argv[1]))[sys.argv[2]]; print("\n".join(v) if isinstance(v,list) else v)' \
        "$baseline" "$1"
}

mount_disk() {
    local uuid="$1" device
    [[ "$uuid" =~ ^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$ ]] || return 1
    device="$(systemd-escape --path --suffix=device "/dev/disk/by-uuid/$uuid")"
    install -d -m 0755 "$mount_dir"
    # The check has no RemainAfterExit, so it runs again before every mount.
    durable_write 0644 "$unit_dir/paperplanes-datacenter-disk.service" printf '%s\n' \
        '[Unit]' 'Description=Check the approved Paperplanes sandbox disk' "Requires=$device" "After=$device" '' \
        '[Service]' 'Type=oneshot' 'ExecStart=/usr/local/bin/pilot datacenter-check-disk-internal' 'TimeoutStartSec=60s'
    # The check runs late in boot. A mount is ordered before local-fs.target by default,
    # which would be a cycle, and systemd breaks a cycle by dropping some boot job.
    durable_write 0644 "$unit_dir/$mount_unit" printf '%s\n' \
        '[Unit]' 'Description=Paperplanes sandbox disk' 'DefaultDependencies=no' \
        'Conflicts=umount.target' 'Before=umount.target' \
        'Requires=paperplanes-datacenter-disk.service' 'After=paperplanes-datacenter-disk.service' '' \
        '[Mount]' "What=/dev/disk/by-uuid/$uuid" "Where=$mount_dir" 'Type=xfs' 'Options=defaults' '' \
        '[Install]' 'WantedBy=multi-user.target'
    systemctl daemon-reload
    systemctl enable "$mount_unit"
    systemctl start "$mount_unit"
}

configure_guard() {
    durable_install 0755 "$source_dir/install/datacenter-guard.sh" /usr/local/sbin/paperplanes-datacenter-guard
    # Forwarding turns on only after the closed guard is in place, on every boot.
    durable_write 0644 "$unit_dir/paperplanes-datacenter-guard.service" printf '%s\n' \
        '[Unit]' 'Description=Paperplanes data center guest guard' 'Before=paperplanes-node.service' '' \
        '[Service]' 'Type=oneshot' 'RemainAfterExit=yes' \
        'ExecStart=/usr/local/sbin/paperplanes-datacenter-guard close' \
        'ExecStart=/usr/sbin/sysctl -q -w net.ipv4.ip_forward=1'
    durable_write 0644 "$unit_dir/paperplanes-node.service.d/guard.conf" printf '%s\n' \
        '[Unit]' 'Requires=paperplanes-datacenter-guard.service' 'After=paperplanes-datacenter-guard.service'
    systemctl daemon-reload
    systemctl start paperplanes-datacenter-guard.service
}

start_runtime() {
    systemd-tmpfiles --create /etc/tmpfiles.d/paperplanes.conf
    systemctl daemon-reload
    systemctl enable "${runtime_units[@]}"
    systemctl start "${runtime_units[@]}"
}

stop_runtime() {
    local index unit
    for (( index = ${#runtime_units[@]} - 1; index >= 0; index-- )); do
        unit="${runtime_units[index]}"
        if systemctl cat "$unit" >/dev/null 2>&1; then systemctl disable --now "$unit"; fi
    done
}

# Add the executor that upgrades AWS servers too. It takes the owner's passkeys, the release keys
# and the installed versions from the file, and can run again after an interruption.
enable_upgrades() {
    local name path
    for path in "${upgrade_dirs[@]}"; do
        # Removal deletes these folders, so they have to be this install's own.
        recorded directories | grep -Fxq "$path" || { echo "$path does not belong to this install." >&2; return 1; }
    done
    for name in upgrade_compat upgrade_node release_statement; do
        durable_install 0644 "$source_dir/install/$name.py" "/usr/local/sbin/$name.py"
    done
    # After an executor update this is a link that belongs to the executor.
    if [[ ! -L /usr/local/sbin/paperplanes-host-ops ]]; then
        durable_install 0750 "$source_dir/install/host-ops.py" /usr/local/sbin/paperplanes-host-ops
    fi
    for name in service timer; do
        durable_install 0644 "$source_dir/install/paperplanes-host-ops.$name" "$unit_dir/paperplanes-host-ops.$name"
    done
    systemctl daemon-reload
    /usr/local/sbin/paperplanes-host-ops --enable --guided <"$1"
}

# While an upgrade replaces the runtime or its database, nobody can count the sandboxes. An
# unfinished one that only waits for the Console does not matter: the Console may be gone.
stop_upgrades() {
    local ops=/var/lib/paperplanes-host-ops upgrade_lock
    [[ -d "$ops" ]] || return 0
    exec {upgrade_lock}>"$ops/executor.lock"
    if ! flock --wait 5 "$upgrade_lock" || [[ -e "$ops/runtime-offline" ]]; then
        exec {upgrade_lock}>&-
        echo 'An upgrade is replacing the runtime. Removal waits until it is done.' >&2
        return 1
    fi
    systemctl disable --now paperplanes-host-ops.timer
    exec {upgrade_lock}>&-
}

# Drop the approved open profiles after a failed guest check. The installer then stages the closed ones.
close_profiles() {
    local path
    stop_runtime
    for path in /etc/paperplanes/profiles/*.json; do managed_ownership release "$path"; done
}

# Customer sandboxes, stopped ones included. The runtime API lists only its own, so this
# reads the same records as the uninstaller.
count_sandboxes() {
    python3 - /var/lib/paperplanes/server/runtime.sqlite3 <<'PY'
import sqlite3
import sys
from pathlib import Path

path = Path(sys.argv[1])
if not path.exists():
    print(0)
    sys.exit()
with sqlite3.connect(f"{path.as_uri()}?mode=ro", uri=True, timeout=10) as db:
    count = db.execute("""
        SELECT count(*) FROM sandboxes WHERE deleted=0 AND
          (dead=0 OR EXISTS (SELECT 1 FROM json_each(sandboxes.labels) WHERE key='ppr.ignore'))
    """).fetchone()[0]
    if db.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name='hosted_sandboxes'").fetchone():
        count += db.execute("""
            SELECT count(*) FROM hosted_sandboxes WHERE json_extract(summary, '$.state') <> 'deleted'
        """).fetchone()[0]
print(count)
PY
}

retire_probe() {
    managed_ownership release /etc/paperplanes/datacenter-probe.conf
    systemctl reload paperplanes-datacenter-proxy.service
}

# Enter the approved disk. Status 3 means setup never mounted it, so the runtime never wrote to it.
enter_disk() {
    local code=0
    managed_ownership recorded "$unit_dir/$mount_unit" || code=$?
    (( code == 0 )) || return "$code"
    systemctl start "$mount_unit" && cd -- "$mount_dir" || return 1
    on_approved_filesystem "$1" || { echo 'Another filesystem is mounted at the sandbox folder.' >&2; return 1; }
}

# Any process in the group that holds every virtual machine. They outlive a runtime that was killed.
vm_processes() {
    local events=/sys/fs/cgroup/paperplanes-vms/cgroup.events try
    # A virtual machine that is being stopped needs a moment to end.
    for (( try = 0; try < 20; try++ )); do
        [[ -e "$events" ]] || return 1
        ! grep -qx 'populated 0' "$events" || return 1
        sleep 0.5
    done
    return 0
}

# Status 3 means a sandbox is left, and any other failure means this could not find out. A prepared
# sandbox that nobody was given is marked as internal, and the runtime changes the mark before it
# answers a create. Without a process, a prepared one is only files.
nothing_left() {
    local count jail root jails=()
    count="$(count_sandboxes)" || return 1
    (( count == 0 )) || return 3
    if vm_processes; then echo 'A virtual machine is still running. If the runtime cannot start and end it, restart the server.' >&2; return 3; fi
    for root in "$mount_dir" /var/lib/paperplanes/node; do
        [[ -d "$root" ]] || continue
        mapfile -d '' -O "${#jails[@]}" -t jails < <(find "$root" -mindepth 3 -maxdepth 3 -path "$root/jails/*" -print0)
        wait "$!" || return 1
    done
    for jail in "${jails[@]}"; do
        if [[ "$(jq -r .owner "$jail/vm.json" 2>/dev/null)" != internal ]]; then
            echo "A sandbox still has files in $jail." >&2
            return 3
        fi
    done
}

# Stop the runtime, then look again. A create that was already running can finish after the
# last count. Exit status 3 means something is left and 4 that the disk cannot be checked.
# Nothing was deleted, and the runtime runs again so the owner can delete what is left.
drain_runtime() {
    local count code=0
    stop_upgrades || return 1
    count="$(count_sandboxes)"
    if (( count > 0 )); then
        code=3
    else
        enter_disk "$1" || code=$?
        (( code == 0 || code == 3 )) || return 4
        stop_runtime
        code=0
        nothing_left || code=$?
    fi
    (( code > 0 )) || return 0
    if [[ -d /var/lib/paperplanes-host-ops ]]; then systemctl enable --now paperplanes-host-ops.timer || :; fi
    if ! systemctl is-active --quiet paperplanes-server.service; then start_runtime || :; fi
    return "$code"
}

# Runs before the units that mount and check the approved disk are removed.
clear_disk() {
    local name code=0
    enter_disk "$1" || code=$?
    (( code != 3 )) || return 0
    (( code == 0 )) || return 1
    # Setup created this filesystem, and the runtime itself makes these folders on it.
    for name in base-images jails snapshots warm-snapshots retained launch-assets; do
        rm -rf --one-file-system -- "./${name:?}"
    done
    sync -f .
    cd /
}

# Something the owner added since setup, such as Docker, can depend on forwarding. It then
# translates addresses, forwards by rules, has its own bridge or tunnel, or a setting turns
# forwarding on. When this cannot tell, it counts as used. An enabled ufw always has a FORWARD
# chain, so there its own settings and routes decide.
forwarding_in_use() {
    local rules links chains
    rules="$(nft list ruleset)" && links="$(ip -details link show)" || return 0
    chains="$(grep -B 1 'hook forward' <<<"$rules" | grep 'chain ')" || :
    if grep -qs '^ENABLED=yes' /etc/ufw/ufw.conf; then
        chains="$(grep -v 'chain FORWARD {' <<<"$chains")" || :
        ! grep -Eqs '^(-A ufw6?-user-forward |DEFAULT_FORWARD_POLICY="?ACCEPT)' \
            /etc/ufw/{user,user6}.rules /etc/default/ufw || return 0
    fi
    [[ -z "$chains" ]] || return 0
    grep -q 'type nat hook' <<<"$rules" ||
        grep -Eq '^ +(bridge|wireguard|tun) ' <<<"$links" ||
        grep -Eqs '^[[:space:]]*-?net[./]ipv4[./](ip_forward|conf[./][^=[:space:]]+[./]forwarding)[[:space:]]*=[[:space:]]*1' \
            /etc/ufw/sysctl.conf /etc/sysctl.conf /{etc,run,usr/local/lib,usr/lib}/sysctl.d/*.conf
}

restore_forwarding() {
    local redirects
    [[ "$(recorded ip_forward)" == 0 && "$(sysctl -n net.ipv4.ip_forward)" == 1 ]] || return 0
    if forwarding_in_use; then
        echo 'IPv4 forwarding stays on because other software on this server uses it or may use it.'
        return
    fi
    # The kernel changes this one with forwarding. Turning forwarding on left it at 0.
    redirects="$(sysctl -n net.ipv4.conf.all.accept_redirects)"
    if [[ "$redirects" == 0 ]]; then redirects="$(recorded accept_redirects)"; fi
    sysctl -q -w net.ipv4.ip_forward=0 "net.ipv4.conf.all.accept_redirects=$redirects"
}

remove_upgrades() {
    local path unit
    for unit in paperplanes-server.service paperplanes-node.service paperplanes-node.socket; do
        rm -f -- "$unit_dir/$unit.d/host-ops.conf"
        rmdir -- "$unit_dir/$unit.d" 2>/dev/null || :
    done
    for path in "${upgrade_dirs[@]}"; do
        if recorded directories | grep -Fxq "$path"; then rm -rf --one-file-system -- "$path"; fi
    done
}

# Prints what was kept, one item per line.
remove_runtime() {
    local namespace family table keyword
    stop_runtime >&2
    if [[ -e "$unit_dir/$mount_unit" ]]; then systemctl disable "$mount_unit" >&2; fi
    if systemctl is-active --quiet paperplanes-datacenter-guard.service; then
        systemctl stop paperplanes-datacenter-guard.service >&2
    fi
    managed_ownership remove
    clean_managed_staging
    remove_upgrades
    if command -v ip >/dev/null; then
        while read -r namespace _; do
            if [[ "$namespace" =~ ^pp-[[:xdigit:]]{32}$ ]]; then ip netns del "$namespace"; fi
        done < <(ip netns list)
    fi
    if command -v nft >/dev/null; then
        while read -r keyword family table; do
            if [[ "$keyword" == table && ( "$table" =~ ^pp_[[:xdigit:]]{32}$ ||
                "$family:$table" == inet:paperplanes_host || "$family:$table" == inet:paperplanes_guest_access ) ]]; then
                nft delete table "$family" "$table"
            fi
        done < <(nft list tables)
        restore_forwarding
    fi
    if recorded directories | grep -Fxq /var/lib/paperplanes; then
        # State the runtime itself creates. Anything else in these folders is kept.
        rm -f -- /var/lib/paperplanes/server/runtime.sqlite3{,-wal,-shm,.lock} \
            /var/lib/paperplanes/installer.lock \
            /var/lib/paperplanes/node/{node.lock,node-boot.json,installer.lock,upgrade-handoff.lock}
    fi
}

# Prints the folders it kept, one per line.
hand_back_disk() {
    local path name
    if mountpoint -q "$mount_dir"; then systemctl stop "$mount_unit"; fi
    ! mountpoint -q "$mount_dir" || return 1
    while read -r path; do
        # /etc/pilot also holds the connection that still has to report this result.
        [[ -n "$path" && -d "$path" && "$path" != /etc/pilot ]] || continue
        rmdir -- "${path:?}" 2>/dev/null || echo "$path/"
    done < <(recorded directories)
    while read -r name; do
        if [[ -n "$name" ]] && getent passwd "$name" >/dev/null; then userdel "$name"; fi
    done < <(recorded accounts)
    while read -r name; do
        if [[ -n "$name" ]] && getent group "$name" >/dev/null; then groupdel "$name"; fi
    done < <(recorded groups)
    systemctl daemon-reload
}

[[ $EUID == 0 ]] || { echo 'Run through the data center install worker.' >&2; exit 2; }
case "${1:-}" in
    baseline) record_baseline ;;
    mount) mount_disk "$2" ;;
    guard) configure_guard ;;
    start) start_runtime ;;
    enable-upgrades) enable_upgrades "$2" ;;
    close-profiles) close_profiles ;;
    retire-probe) retire_probe ;;
    sandboxes) count_sandboxes ;;
    drain) drain_runtime "$2" ;;
    clear-disk) clear_disk "$2" ;;
    remove-runtime) remove_runtime ;;
    hand-back-disk) hand_back_disk ;;
    *) exit 2 ;;
esac
