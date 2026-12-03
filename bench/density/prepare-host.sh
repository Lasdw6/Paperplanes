#!/usr/bin/env bash
# Prepare the selected workload profile and root-owned collector on a dedicated node.
set -euo pipefail

directory="$(cd -- "$(dirname -- "$(readlink -f -- "$0")")" && pwd)"
profile_dir=/etc/paperplanes/profiles
case "${1:-}" in
    idle|small) id=agent-burst ;;
    large) id=agent-dax ;;
    *) echo "Usage: sudo bash bench/density/prepare-host.sh idle|small|large" >&2; exit 2 ;;
esac
if [[ ! -c /dev/kvm || ! -d /sys/fs/cgroup/paperplanes-vms ]]; then
    echo "Install and start the Paperplanes runtime on a Linux KVM host first." >&2
    exit 1
fi
if compgen -G '/sys/fs/cgroup/paperplanes-vms/????????-????-????-????-????????????' >/dev/null; then
    echo "Drain this dedicated runtime host before changing its benchmark profiles." >&2
    exit 1
fi
if [[ ! -e "$profile_dir/$id.json" ]]; then
    if [[ "$id" == agent-burst ]]; then
        scratch="$(mktemp)"
        trap 'rm -f -- "$scratch"' EXIT
        jq '.id="agent-burst" | .resources.vcpu=2 | .resources.memory_mb=2048' \
            "$profile_dir/agent.json" > "$scratch"
        install -m 0640 -g paperplanes "$scratch" "$profile_dir/$id.json"
    else
        bash "$directory/../computesdk/prepare-dax-profile.sh"
    fi
    systemctl restart paperplanes-node paperplanes-server
fi
install -D -m 0755 "$directory/host.py" /usr/local/libexec/paperplanes-density-host.py
