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

# Children come before their parents so removal can walk the list in order.
directories=("$unit_dir/paperplanes-node.service.d" "$unit_dir/paperplanes-server.service.d"
    /etc/paperplanes/profiles /etc/paperplanes /etc/pilot
    /var/lib/paperplanes/assets /var/lib/paperplanes/node /var/lib/paperplanes/server
    /var/lib/paperplanes "$mount_dir" /run/paperplanes-host)

# Record what is missing before the first change. Removal only deletes from this list.
record_baseline() {
    [[ ! -e "$baseline" ]] || return 0
    local path name missing=() accounts=() groups=()
    for path in "${directories[@]}"; do [[ -e "$path" || -L "$path" ]] || missing+=("$path"); done
    for name in paperplanes paperplanes-build; do getent passwd "$name" >/dev/null || accounts+=("$name"); done
    for name in paperplanes paperplanes-build paperplanes-node; do getent group "$name" >/dev/null || groups+=("$name"); done
    python3 - "$baseline" "$(sysctl -n net.ipv4.ip_forward)" "${missing[*]}" "${accounts[*]}" "${groups[*]}" <<'PY'
import json, os, sys
path, forward, directories, accounts, groups = sys.argv[1:]
data = {"ip_forward": forward, "directories": directories.split(), "accounts": accounts.split(), "groups": groups.split()}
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

# Drop the approved open profiles after a failed guest check. The installer then stages the closed ones.
close_profiles() {
    local path
    stop_runtime
    for path in /etc/paperplanes/profiles/*.json; do managed_ownership release "$path"; done
}

# Customer sandboxes, stopped ones included. The runtime API lists only its own, so this
# reads the same records as the uninstaller, which refuses to run while any are left.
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

remove_runtime() {
    local namespace name family table keyword preserved=0
    stop_runtime
    if [[ -e "$unit_dir/$mount_unit" ]]; then systemctl disable "$mount_unit"; fi
    if systemctl is-active --quiet paperplanes-datacenter-guard.service; then
        systemctl stop paperplanes-datacenter-guard.service
    fi
    if [[ -e "$state/runtime-ownership.json" ]]; then
        if [[ -d /var/lib/paperplanes ]]; then
            bash "$source_dir/install/uninstall.sh" --managed-staging --approved "$(managed_ownership footprint)" ||
                preserved=1
        else
            managed_ownership remove "$(managed_ownership footprint)" || preserved=1
        fi
    fi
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
    fi
    if [[ -e "$baseline" ]]; then
        sysctl -q -w "net.ipv4.ip_forward=$(recorded ip_forward)"
        if recorded directories | grep -Fxq /var/lib/paperplanes; then
            # State the runtime itself creates. Anything else in these folders is kept.
            rm -f -- /var/lib/paperplanes/server/runtime.sqlite3{,-wal,-shm,.lock} \
                /var/lib/paperplanes/installer.lock \
                /var/lib/paperplanes/node/{node.lock,node-boot.json,installer.lock,upgrade-handoff.lock}
        fi
    fi
    # The uninstaller has proved that no sandbox is left before this point. Setup created
    # this filesystem, and these are the folders the runtime itself makes on it.
    if (( preserved == 0 )) && mountpoint -q "$mount_dir"; then
        for name in base-images jails snapshots warm-snapshots retained launch-assets; do
            rm -rf --one-file-system -- "${mount_dir:?}/${name:?}"
        done
    fi
    return "$preserved"
}

hand_back_disk() {
    local path name
    if mountpoint -q "$mount_dir"; then systemctl stop "$mount_unit"; fi
    ! mountpoint -q "$mount_dir" || return 1
    [[ -e "$baseline" ]] || { systemctl daemon-reload; return 0; }
    while read -r path; do
        # /etc/pilot also holds the connection that still has to report this result.
        [[ -n "$path" && -d "$path" && "$path" != /etc/pilot ]] || continue
        rmdir -- "${path:?}" || echo "Kept $path because it holds other files." >&2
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
    close-profiles) close_profiles ;;
    retire-probe) retire_probe ;;
    sandboxes) count_sandboxes ;;
    remove-runtime) remove_runtime ;;
    hand-back-disk) hand_back_disk ;;
    *) exit 2 ;;
esac
