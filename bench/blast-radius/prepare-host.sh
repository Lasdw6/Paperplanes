#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 1 || $1 != --dedicated-host || $EUID != 0 ]]; then
    echo "Usage: sudo bash bench/blast-radius/prepare-host.sh --dedicated-host" >&2
    exit 2
fi
directory="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
profiles=/etc/paperplanes/profiles
python3 -B "$directory/../density/host.py" --check-empty
scratch="$(mktemp -d)"
trap 'rm -r -- "$scratch"' EXIT

python3 - "$profiles/agent.json" "$scratch" <<'PY'
import json
from pathlib import Path
import sys

profile = json.loads(Path(sys.argv[1]).read_text())
profile["resources"].update(vcpu=2, memory_mb=1024, disk_mb=4096)
profile["admission"]["max_per_node"] = 64
for profile_id, rules in [
    ("agent-blast-radius", []),
    ("agent-blast-victim", [{"host": "192.0.2.250", "port": 18440}]),
]:
    profile["id"] = profile_id
    profile["egress"] = {"mode": "deny_by_default", "allowlist": rules}
    (Path(sys.argv[2]) / (profile_id + ".json")).write_text(json.dumps(profile, indent=2) + "\n")
PY

for path in "$scratch"/*.json; do
    target="$profiles/${path##*/}"
    if [[ -e "$target" ]] && ! cmp -s -- "$path" "$target"; then
        echo "Refusing to replace an existing profile at $target" >&2
        exit 1
    fi
done
for path in "$scratch"/*.json; do
    install -m 0640 -g paperplanes -- "$path" "$profiles/${path##*/}"
done
systemctl restart paperplanes-node paperplanes-server
