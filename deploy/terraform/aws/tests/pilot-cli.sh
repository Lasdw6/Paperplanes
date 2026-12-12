#!/usr/bin/env bash
set -euo pipefail

aws_dir=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
version=v0.1.0-alpha.3
archive=pilot-linux-x86_64.tar.gz
curl -fsSL --retry 3 --proto '=https' \
    "https://github.com/Lasdw6/paperplanes-pilot/releases/download/$version/$archive" -o "$work/$archive"
printf '%s  %s\n' e59b45cd3b69cb02b4f9b927ece6bcbd2e0bb4aa30b67588dbe52d4b2d7b378c "$work/$archive" |
    sha256sum --check --strict
tar -xzf "$work/$archive" -C "$work"
export PATH="$work/pilot-linux-x86_64:$PATH"

source "$aws_dir/host/enroll.sh"
printf 'fixture\n' > "$work/operate"
printf 'fixture\n' > "$work/admin"
digest=$(printf '%064d' 0)

# Pilot parses the actual arguments, then stops before touching the host
# because this test runs the binary from a temporary directory.
if output=$(setup_pilot "$work" "$work" "$work/trust.json" "$digest" "$work/authority.der" 2>&1); then
    echo 'Pilot unexpectedly ran setup' >&2
    exit 1
fi
case "$output" in
    *'run setup as root on a Linux host with systemd'*|*'install this Pilot binary at /usr/local/bin/pilot'*) ;;
    *) printf '%s\n' "$output" >&2; exit 1 ;;
esac

if output=$(setup_pilot "$work" "$work" "$work/trust.json" "$digest" "" 2>&1); then
    echo 'Pilot unexpectedly accepted enrollment without an authority key' >&2
    exit 1
fi
grep -q -- '--hosted-authority-key' <<< "$output"
