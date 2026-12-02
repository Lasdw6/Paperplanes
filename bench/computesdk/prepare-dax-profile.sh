#!/usr/bin/env bash
# Run as root on a dedicated runtime host after the released install.
set -euo pipefail

base=/var/lib/paperplanes-sandboxes/base-images
assets=/var/lib/paperplanes/assets
profiles=/etc/paperplanes/profiles
suffix="${1:-}"
[[ -z "$suffix" || "$suffix" =~ ^-[a-z0-9]+$ ]]
id="agent-dax$suffix"
image="$base/$id.ext4"
test ! -e "$image"
test ! -e "$assets/$id.ext4"
test ! -e "$profiles/$id.json"

scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
domains=(deb.debian.org security.debian.org github.com api.github.com codeload.github.com
         release-assets.githubusercontent.com objects.githubusercontent.com raw.githubusercontent.com
         registry.npmjs.org registry.npmjs.com pkg.pr.new nodejs.org)
for domain in "${domains[@]}"; do
    getent ahostsv4 "$domain" | awk -v domain="$domain" '$2 == "STREAM" { print $1, domain }' | sort -u
done > "$scratch/addresses"
jq -Rn '[inputs | split(" ")[0]] | unique | [.[] | {host: ., port: 80}, {host: ., port: 443}]' \
    < "$scratch/addresses" > "$scratch/allowlist.json"

cp --reflink=always "$(readlink -f "$assets/agent-rootfs.ext4")" "$image"
chmod 0600 "$image"
truncate -s 20G "$image"
resize2fs "$image"
printf '127.0.0.1 localhost\n' > "$scratch/hosts"
cat "$scratch/addresses" >> "$scratch/hosts"
if debugfs -R 'stat /etc/hosts' "$image" 2>/dev/null | grep -q '^Inode:'; then
    debugfs -w -R 'rm /etc/hosts' "$image"
fi
debugfs -w -R "write $scratch/hosts /etc/hosts" "$image"
chmod 0444 "$image"
ln -s "$image" "$assets/$id.ext4"

jq --arg id "$id" --slurpfile allowlist "$scratch/allowlist.json" '
    .id=$id | .guest.image_ref=$id | .resources.vcpu=8 |
    .resources.memory_mb=16384 | .resources.disk_mb=20480 |
    .start={mode: "cold"} | .egress.allowlist=$allowlist[0]
' "$profiles/agent.json" > "$scratch/profile.json"
install -m 0640 -g paperplanes "$scratch/profile.json" "$profiles/$id.json"
