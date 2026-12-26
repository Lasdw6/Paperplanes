#!/usr/bin/env bash
# Run this test in an isolated network namespace, for example:
# unshare -Urn bash deploy/terraform/aws/tests/sandbox-internet-lease.sh
set -euo pipefail

host_dir="$(dirname -- "$0")/../host"
scratch="$(mktemp -d)"
trap 'rm -rf -- "$scratch"' EXIT
sed -e "s@/var/lib/paperplanes-bootstrap/sandbox-internet@$scratch/mode@" \
    -e "s@/run/paperplanes-guest-access.lock@$scratch/lock@" \
    -e "s@/usr/local/lib/paperplanes/durable_files.sh@$host_dir/durable_files.sh@" \
    -e 's/^trial_seconds=120$/trial_seconds=3/' "$host_dir/sandbox-internet.sh" > "$scratch/control"
chmod 700 "$scratch/control"
control="$scratch/control"

"$control" close
# Kill the process driving the change after the kernel grants access and
# before any canary or commit, without running a cleanup handler.
status=0
bash -c '"$1" trial; kill -KILL "$$"' fixture "$control" || status=$?
[[ "$status" == 137 && "$(cat "$scratch/mode")" == off ]]
"$control" confirm trial
sleep 4
if "$control" confirm trial; then
    echo 'Interrupted trial still grants access.' >&2
    exit 1
fi
# The empty permit set falls through to both closing rules.
nft -j list table inet paperplanes_guest_access | jq -e '
    [.nftables[] | .set? | select(.name == "open_trial") | (.elem // [])] == [[]]
    and ([.nftables[] | .rule? | select(.chain == "forwarding") | .expr[] | select(has("drop"))] | length == 2)
' >/dev/null

"$control" trial
"$control" commit on
sleep 4
"$control" confirm on
[[ "$(cat "$scratch/mode")" == on ]]
"$control" close
"$control" confirm off

if "$control" trial 1; then
    echo 'Expired approval opened access.' >&2
    exit 1
fi
"$control" confirm off
