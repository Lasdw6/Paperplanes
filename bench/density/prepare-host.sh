#!/usr/bin/env bash
# Prepare the selected workload profile and root-owned collector on a dedicated node.
set -euo pipefail

directory="$(cd -- "$(dirname -- "$(readlink -f -- "$0")")" && pwd)"
profile_dir=/etc/paperplanes/profiles
case "${1:-}" in
    idle|small) id=agent-burst ;;
    min-idle|min-light)
        case "${2:-}" in
            128|256|512) id="agent-min-$2" ;;
            *) echo 'Supply guest memory in MiB (128, 256 or 512).' >&2; exit 2 ;;
        esac ;;
    large) id=agent-dax ;;
    *) echo "Usage: sudo bash bench/density/prepare-host.sh idle|small|large|min-idle MEMORY|min-light MEMORY" >&2; exit 2 ;;
esac
if [[ ! -c /dev/kvm || ! -d /sys/fs/cgroup/paperplanes-vms ]]; then
    echo "Install and start the Paperplanes runtime on a Linux KVM host first." >&2
    exit 1
fi
# The production node can have paused, internal clones even with an empty API.
python3 "$directory/host.py" --check-empty
if [[ ! -e "$profile_dir/$id.json" ]]; then
    if [[ "$id" == agent-burst || "$id" == agent-min-* ]]; then
        scratch="$(mktemp)"
        trap 'rm -f -- "$scratch"' EXIT
        if [[ "$id" == agent-burst ]]; then
            jq '.id="agent-burst" | .resources.vcpu=2 | .resources.memory_mb=2048' \
                "$profile_dir/agent.json" > "$scratch"
        else
            jq --arg id "$id" --argjson memory "$2" \
                '.id=$id | .resources.vcpu=1 | .resources.memory_mb=$memory | .resources.shm_mb=16' \
                "$profile_dir/agent.json" > "$scratch"
        fi
        install -m 0640 -g paperplanes "$scratch" "$profile_dir/$id.json"
    else
        bash "$directory/../computesdk/prepare-dax-profile.sh"
    fi
    systemctl restart paperplanes-node paperplanes-server
fi
install -D -m 0755 "$directory/host.py" /usr/local/libexec/paperplanes-density-host.py
