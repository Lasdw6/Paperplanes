#!/usr/bin/env bash
# Run on the dedicated Linux runtime host as root after installing Docker.
set -euo pipefail

dataset=$(realpath "${1:?pass the pinned Terminal-Bench checkout}")
mapping="${2:?pass the output mapping path}"
suffix="${3:-}"
[[ -z "$suffix" || "$suffix" =~ ^-[a-z0-9]+$ ]]
runtime=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
test "$(git -C "$dataset" rev-parse HEAD)" = 69671fbaac6d67a7ef0dfec016cc38a64ef7a77c
base=/var/lib/paperplanes-sandboxes/base-images
assets=/var/lib/paperplanes/assets
test -d "$base"

scratch=$(mktemp -d)
container=
cleanup() {
    if [[ -n "$container" ]]; then docker rm "$container" >/dev/null; fi
    rm -rf -- "$scratch"
}
trap cleanup EXIT
debugfs -R "dump /sbin/pp-guest $scratch/pp-guest" "$(readlink -f "$assets/agent-rootfs.ext4")"
test -s "$scratch/pp-guest"

# The alpha runtime supports TCP IPv4 egress rules. Resolve the package
# endpoints on the host and pin the same addresses in the guest hosts file.
domains=(deb.debian.org security.debian.org astral.sh releases.astral.sh github.com
         release-assets.githubusercontent.com pypi.org files.pythonhosted.org)
for domain in "${domains[@]}"; do
    getent ahostsv4 "$domain" | awk -v domain="$domain" '$2 == "STREAM" { print $1, domain }' | sort -u
done > "$scratch/hosts"
jq -Rn '[inputs | split(" ")[0]] | unique | [.[] | {host: ., port: 80}, {host: ., port: 443}]' \
    < "$scratch/hosts" > "$scratch/allowlist.json"
echo '{}' > "$scratch/profiles.json"

for task in cancel-async-tasks log-summary-date-ranges; do
    id="agent-tb2-$task$suffix"
    root="$scratch/$task"
    mkdir "$root"
    test ! -e "$assets/$id.ext4"
    test ! -e "/etc/paperplanes/profiles/$id.json"
    image=$(docker build --platform linux/amd64 --quiet "$dataset/$task/environment")
    docker image inspect "$image" --format '{{.Id}} {{.Config.WorkingDir}}' >&2
    docker image inspect "$image" --format '{{json .Config}}' > "$scratch/image.json"
    container=$(docker create "$image" /bin/true)
    docker export "$container" | tar -xf - -C "$root"
    docker rm "$container" >/dev/null
    container=
    install -D -m 0755 "$scratch/pp-guest" "$root/sbin/pp-guest"
    cat "$scratch/hosts" >> "$root/etc/hosts"
    filesystem="$base/$id.ext4"
    truncate -s 10G "$filesystem"
    mkfs.ext4 -q -F -d "$root" "$filesystem"
    chmod 0444 "$filesystem"
    ln -s "$filesystem" "$assets/$id.ext4"
    jq --arg id "$id" --slurpfile allowlist "$scratch/allowlist.json" '
        .id=$id | .start={"mode":"cold"} | .guest.image_ref=$id | .resources.memory_mb=2048 |
        .resources.disk_mb=10240 | .egress.allowlist=$allowlist[0]
    ' "$runtime/profiles/agent.json" > "$scratch/profile.json"
    install -m 0640 -g paperplanes "$scratch/profile.json" "/etc/paperplanes/profiles/$id.json"
    jq --arg task "$task" --arg id "$id" --slurpfile image "$scratch/image.json" '
        .[$task] = {
            profile_id: $id, workdir: $image[0].WorkingDir,
            env: ($image[0].Env | map(index("=") as $i | {key: .[:$i], value: .[$i+1:]}) | from_entries)
        }
    ' "$scratch/profiles.json" > "$scratch/next.json"
    mv "$scratch/next.json" "$scratch/profiles.json"
done
cp "$scratch/profiles.json" "$mapping"
