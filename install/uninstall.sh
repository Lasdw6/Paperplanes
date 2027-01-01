#!/usr/bin/env bash
set -euo pipefail

die() { echo "$*" >&2; exit 1; }
installed_base_matches() {
    local image
    [[ -L "$1" ]] || return 1
    image="$(readlink -e -- "$1")" || return 1
    [[ "${image%/*}" == "$2/base-images" && "${image##*/}" =~ ^agent-rootfs-[a-f0-9]{64}\.ext4$ ]]
}
# Deleted sandboxes whose last backup is not in the backup storage yet.
check_last_backups() {
    local node="$1" sandboxes="$2"
    python3 - "$node/backup-checks/final" "$sandboxes/snapshots" >&2 <<'PY' || return 1
import json
import sys
from pathlib import Path

records, snapshots = map(Path, sys.argv[1:])
names, waiting = {}, []
for path in records.iterdir() if records.is_dir() else []:
    try:
        record = json.loads(path.read_text())
        sandbox = record["manifest"]["source"]["id"]
        if record.get("away"):
            waiting.append(sandbox)
        else:
            names[record["disk"]] = sandbox
    except (OSError, ValueError, KeyError, TypeError):
        pass
for disk in map(str, snapshots.glob("final-*")):
    waiting.append(names.get(disk, f"unknown, {disk}"))
if not waiting:
    sys.exit()
print(f"{len(waiting)} last backups are not stored yet. Uninstalling deletes them for good:")
for sandbox in sorted(waiting):
    print("  sandbox", sandbox)
print('Let the server store them (see "paperplanes final-backups"), or add --discard-last-backups.')
sys.exit(1)
PY
}
[[ "${BASH_SOURCE[0]}" == "$0" ]] || return 0
[[ "${1:-}" == --help ]] && {
    echo 'Usage: sudo paperplanes-uninstall --approved --enrollment-revoked [--discard-last-backups]'
    exit
}
discard_last_backups=false
if [[ $# == 3 && $3 == --discard-last-backups ]]; then
    discard_last_backups=true
    set -- "$1" "$2"
fi
[[ $EUID == 0 && $# == 2 && $1 == --approved && $2 == --enrollment-revoked ]] ||
    die 'Obtain human teardown approval and revoke the host enrollment in Settings before uninstalling.'
for record in /var/lib/pilot-assess-install/{baseline,runtime-ownership}.json; do
    [[ ! -e "$record" ]] || die 'This is a data center install. Remove it from the Console, or with pilot datacenter-remove.'
done

data=/var/lib/paperplanes
config=/etc/paperplanes
bootstrap=/var/lib/paperplanes-bootstrap
default_sandboxes=/var/lib/paperplanes-sandboxes
configured="$(sed -n 's/^SANDBOX_DIR=//p' "$config/node.env" 2>/dev/null || true)"
sandbox_dir="${configured:-$default_sandboxes}"
[[ "$sandbox_dir" =~ ^/[a-zA-Z0-9_./-]+$ && "$(realpath -m -- "$sandbox_dir")" == "$sandbox_dir" ]] ||
    die 'The configured sandbox path is invalid.'
if [[ "$sandbox_dir" != "$default_sandboxes" && -e "$sandbox_dir" ]]; then
    [[ -d "$sandbox_dir" && "$(stat -c %u "$sandbox_dir")" == 0 ]] ||
        die 'The configured sandbox path must be a root-owned directory.'
    if ! { [[ -f "$data/sandbox-dir" && "$(cat "$data/sandbox-dir")" == "$sandbox_dir" ]] ||
           installed_base_matches "$data/assets/agent-rootfs.ext4" "$sandbox_dir"; }; then
        die 'The configured sandbox path is missing its installer record.'
    fi
fi

check_jails() {
    for path in "$sandbox_dir/jails" "$data/node/jails"; do
        if [[ -e "$path" || -L "$path" ]]; then
            [[ -d "$path" && ! -L "$path" ]] || die "Unexpected jail path $path."
            [[ -z "$(find "$path" -mindepth 2 -print -quit)" ]] ||
                die 'Sandboxes still have jails. Use the approved sandbox deletion path and retry.'
        fi
    done
}
check_sandboxes() {
    if [[ -f "$data/server/runtime.sqlite3" ]]; then
        python3 - "$data/server/runtime.sqlite3" <<'PY'
import sqlite3
import sys
from pathlib import Path

with sqlite3.connect(f"{Path(sys.argv[1]).as_uri()}?mode=ro", uri=True) as db:
    active = db.execute("""
        SELECT EXISTS (
            SELECT 1 FROM sandboxes WHERE deleted=0 AND
              (dead=0 OR EXISTS (SELECT 1 FROM json_each(sandboxes.labels) WHERE key='ppr.ignore'))
        )
    """).fetchone()[0]
    hosted = db.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name='hosted_sandboxes'").fetchone()
    if active or (hosted and db.execute("""
        SELECT 1 FROM hosted_sandboxes WHERE json_extract(summary, '$.state') <> 'deleted' LIMIT 1
    """).fetchone()):
        sys.exit("Protected or retained sandboxes remain. Retire them through the authorized operator path first.")
PY
    fi
}
check_sandboxes
"$discard_last_backups" || check_last_backups "$data/node" "$sandbox_dir" || exit 1
if [[ ! -f "$data/server/runtime.sqlite3" ]]; then check_jails; fi

units=(paperplanes-spot.timer paperplanes-spot.service paperplanes-host-ops.timer
    paperplanes-host-ops.service pilot.service paperplanes-server.service
    paperplanes-node.service paperplanes-node.socket)
for unit in "${units[@]}"; do
    if [[ "$unit" == paperplanes-node.service ]]; then check_sandboxes; fi
    if systemctl cat "$unit" >/dev/null 2>&1; then systemctl stop "$unit"; fi
done
check_jails
"$discard_last_backups" || check_last_backups "$data/node" "$sandbox_dir" || exit 1
if command -v ip >/dev/null; then
    namespaces="$(ip netns list)"
    while read -r namespace _; do
        if [[ "$namespace" =~ ^pp-[[:xdigit:]]{32}$ ]]; then ip netns del "$namespace"; fi
    done <<< "$namespaces"
fi
guest_control=/usr/local/sbin/paperplanes-sandbox-internet
owned_guest_control=false
if [[ -f "$guest_control" && ! -L "$guest_control" && "$(stat -c %u -- "$guest_control")" == 0 ]] &&
    grep -Fxq '# Paperplanes managed guest access: kernel trial lease v1' "$guest_control"; then
    owned_guest_control=true
fi
if command -v nft >/dev/null; then
    tables="$(nft list tables)"
    while read -r keyword family table; do
        if [[ "$keyword" == table && ( "$table" =~ ^pp_[[:xdigit:]]{32}$ ||
            "$family:$table" == inet:paperplanes_host ) ]]; then
            nft delete table "$family" "$table"
        elif [[ "$keyword:$family:$table" == table:inet:paperplanes_guest_access ]]; then
            # Older switches have no table comment. Verify their guard rules
            # with the installed helper before removing the legacy table.
            if nft -j list table "$family" "$table" | jq -e '
                any(.nftables[].table?; .comment == "Paperplanes managed guest access")
            ' >/dev/null || { "$owned_guest_control" && "$guest_control" confirm guard; }; then
                nft delete table "$family" "$table"
            fi
        fi
    done <<< "$tables"
fi
if "$owned_guest_control"; then rm -f -- "$guest_control"; fi
if [[ -d "$sandbox_dir" ]]; then
    # Only remove the managed contents from customer-supplied mounts.
    rm -rf --one-file-system -- "$sandbox_dir"/{base-images,jails,snapshots,warm-snapshots,retained}
fi
if [[ -f /etc/paperplanes-bootstrap.json ]] && mountpoint -q "$default_sandboxes"; then
    umount "$default_sandboxes"
fi
if [[ -f /etc/paperplanes-bootstrap.json && -f /etc/fstab ]]; then
    sed -i '\@^[^#[:space:]]\+[[:space:]]\+/var/lib/paperplanes-sandboxes[[:space:]]@d' /etc/fstab
fi
rmdir -- "$default_sandboxes" 2>/dev/null || true

for unit in "${units[@]}"; do
    if systemctl is-enabled --quiet "$unit"; then systemctl disable "$unit"; fi
    rm -f -- "/etc/systemd/system/$unit"
    rm -rf --one-file-system -- "/etc/systemd/system/$unit.d"
done
nginx_config=/etc/nginx/conf.d/paperplanes-data.conf
if [[ -f "$nginx_config" ]]; then
    rm -f -- "$nginx_config"
    if systemctl is-active --quiet nginx; then nginx -t && systemctl reload nginx; fi
fi
rm -rf --one-file-system -- "$data" "$config" "$bootstrap" /etc/pilot /var/lib/pilot /run/pilot \
    /etc/paperplanes-host-ops /var/lib/paperplanes-host-ops /etc/nginx/paperplanes-tls \
    /usr/local/lib/paperplanes /usr/local/lib/paperplanes-host-ops /run/paperplanes-host
rm -f -- /usr/local/bin/{pilot,paperplanes,firecracker,jailer} \
    /usr/local/sbin/{paperplanes-enroll,paperplanes-bootstrap,paperplanes-spot,paperplanes-host-ops} \
    /usr/local/sbin/{upgrade_compat.py,upgrade_node.py,release_statement.py} \
    /usr/local/sbin/paperplanes-state-mount \
    /etc/systemd/system/paperplanes-state-fsck@.service \
    /etc/systemd/system/var-lib-paperplanes-server.mount.d/paperplanes-state-fsck.conf \
    /etc/paperplanes-bootstrap.json /etc/tmpfiles.d/paperplanes.conf \
    /etc/sysctl.d/90-paperplanes-forwarding.conf /run/paperplanes-spot-reported /run/paperplanes-spot-draining /run/paperplanes-spot-draining.lock
systemctl daemon-reload
for user in pilot paperplanes paperplanes-build; do
    if id "$user" >/dev/null 2>&1; then userdel "$user"; fi
done
for group in pilot paperplanes paperplanes-build paperplanes-node; do
    if getent group "$group" >/dev/null; then groupdel "$group"; fi
done
rm -f -- /usr/local/sbin/paperplanes-uninstall
echo 'Paperplanes host files removed. Verify infrastructure teardown separately for provisioned hosts.'
