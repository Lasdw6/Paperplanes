#!/usr/bin/env bash
set -euo pipefail
hold="$1"
name=pp-rel13-state
state=/var/lib/paperplanes/server
sandbox=/var/lib/paperplanes-sandboxes
findmnt --mountpoint "$state" >/dev/null
findmnt --mountpoint "$sandbox" >/dev/null
source=$(findmnt -n --mountpoint "$state" -o SOURCE)
device="/dev/mapper/$name"
test "$(readlink -f "$source")" = "$(readlink -f "$device")"
test "$(readlink -f "$(findmnt -n --mountpoint "$sandbox" -o SOURCE)")" != "$(readlink -f "$source")"
table=$(dmsetup table "$name")
read -r start_sector sector_count target backing offset <<<"$table"
test "$start_sector" = 0
test "$target" = linear
test "$(printf '%s\n' "$table" | wc -l)" -eq 1
apply() {
  dmsetup suspend --noflush --nolockfs "$name"
  if ! dmsetup reload "$name" --table "$1"; then
    dmsetup resume "$name"
    return 1
  fi
  dmsetup resume "$name"
}
trap 'apply "$table" >&2' EXIT
apply "0 $sector_count error"
start=$(date +%s%3N)
deadline=$((start + hold * 1000))
io_error=false
if ! dd if="$device" of=/dev/null bs=4096 count=1 iflag=direct status=none; then io_error=true; fi
while [ "$(date +%s%3N)" -lt "$deadline" ]; do sleep 0.25; done
apply "$table"
end=$(date +%s%3N)
trap - EXIT
restored=false
if [ "$(dmsetup table "$name")" = "$table" ]; then restored=true; fi
options=$(findmnt -n --mountpoint "$state" -o OPTIONS) || options=unmounted
read_only=false
if [[ ",$options," == *,ro,* || ",$options," == *,emergency_ro,* ]]; then read_only=true; fi
jq -nc --argjson start "$start" --argjson end "$end" --argjson io "$io_error" \
  --argjson ro "$read_only" --argjson restored "$restored" --arg mount "$options" \
  '{applied:true,active_from_ms:$start,active_to_ms:$end,sqlite_io_error:$io,restored:$restored,filesystem_read_only_after_restore:$ro,mount_after_restore:$mount,method:"dedicated device-mapper error target, verified by a direct read during the fault"}'
