#!/usr/bin/env bash
set -euo pipefail

die() { echo "Paperplanes state mount: $*" >&2; exit 1; }

has_ext4_uuid() {
    [[ -b "$1" ]] && [[ "$(blkid -p -s UUID -o value "$1")" == "$2" ]] &&
        [[ "$(blkid -p -s TYPE -o value "$1")" == ext4 ]]
}

# Bypass libblkid's cache. If udev missed publication, only re-trigger the
# mapper that has the configured ext4 UUID. A raw backing device is never used.
refresh_uuid_link() {
    local candidate matches=()
    for candidate in /dev/dm-*; do
        if has_ext4_uuid "$candidate" "$uuid"; then
            matches+=("$candidate")
        fi
    done
    (( ${#matches[@]} == 1 )) || die "waiting for a unique mapper with UUID $uuid"
    udevadm trigger --action=change --settle -- "/sys/class/block/${matches[0]##*/}"
    [[ "$link" -ef "${matches[0]}" ]] || die "udev has not published UUID $uuid for ${matches[0]}"
    echo "Paperplanes state mount: refreshed UUID $uuid for ${matches[0]}"
}

mount_record() {
    # The API sandbox can bind-mount the directory beneath an absent mount.
    findmnt --task 1 --raw --noheadings --mountpoint "$state" --output MAJ:MIN,FSTYPE,FSROOT,OPTIONS
}

verify_mount() {
    [[ "$1" != *$'\n'* ]] || die "stacked mounts at $state"
    read -r mounted_id filesystem fsroot options <<<"$1"
    [[ "$mounted_id" == "$device_id" && "$filesystem" == ext4 && "$fsroot" == / ]] ||
        die "unexpected filesystem at $state (expected ext4 UUID $uuid)"
}

writable_mount() {
    [[ ",$options," == *,rw,* && ",$options," != *,ro,* && ",$options," != *,emergency_ro,* ]]
}

check_filesystem() {
    [[ $# == 1 && "$1" =~ ^/dev/disk/by-uuid/[0-9a-f-]{36}$ ]] || die "expected an ext4 UUID device path"
    has_ext4_uuid "$1" "${1##*/}" || die "cannot verify ext4 filesystem on $1"
    local status=0
    e2fsck -p "$1" || status=$?
    # e2fsck status 1 means it corrected the filesystem successfully.
    (( status == 0 || status == 1 )) || die "offline ext4 check failed on $1 (status $status)"
}

main() {
    if [[ "${1:-}" == check ]]; then
        shift
        check_filesystem "$@"
        return
    fi
    [[ $# == 2 && "$1" == /* && "$2" =~ ^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$ ]] ||
        die "expected a mount path and an ext4 filesystem UUID"
    local state="$1" uuid="$2" link="/dev/disk/by-uuid/$2"
    local mount_unit device device_id what record mounted_id filesystem fsroot options
    mount_unit="$(systemd-escape --path --suffix=mount "$state")"
    [[ -b "$link" ]] || refresh_uuid_link
    device="$(readlink -e -- "$link")"
    has_ext4_uuid "$device" "$uuid" || die "cannot verify ext4 UUID $uuid on $device"
    device_id="$(cat -- "/sys/class/block/${device##*/}/dev")"
    what="$(systemctl show --property=What --value "$mount_unit")"
    [[ "$what" == "$link" || ( -b "$what" && "$what" -ef "$device" ) ]] ||
        die "$mount_unit must use $link (check /etc/fstab and run systemctl daemon-reload)"

    if record="$(mount_record)"; then
        verify_mount "$record"
        if writable_mount; then return; fi
        echo "Paperplanes state mount: unmounting read-only $state before journal recovery"
        systemctl stop "$mount_unit"
    fi
    # Systemd runs the offline check as part of the mount transaction. A
    # check in progress is joined, never interrupted by this helper.
    if record="$(mount_record)"; then die "$state is still mounted ($record)"; fi
    systemctl start "$mount_unit"
    record="$(mount_record)" || die "missing mount at $state"
    verify_mount "$record"
    writable_mount || die "$state is not writable"
    echo "Paperplanes state mount: verified writable ext4 UUID $uuid at $state"
}

[[ "${BASH_SOURCE[0]}" != "$0" ]] || main "$@"
