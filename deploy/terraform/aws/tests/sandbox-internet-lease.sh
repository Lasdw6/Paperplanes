#!/usr/bin/env bash
# Run this test in an isolated network namespace, for example:
# unshare -Urn bash deploy/terraform/aws/tests/sandbox-internet-lease.sh
set -euo pipefail

host_dir="$(dirname -- "$0")/../host"
scratch="$(mktemp -d)"
trap 'rm -rf -- "$scratch"' EXIT
printf '7\n' > "$scratch/image-protocol"
printf '{"egress":{"mode":"internet","allowlist":[]}}\n' > "$scratch/agent.json"
sed 's/^durable_write()/real_durable_write()/; s/^durable_remove()/real_durable_remove()/' "$host_dir/durable_files.sh" > "$scratch/durable_files.sh"
cat > "$scratch/hooks.sh" <<'HOOKS'
fault_at() {
    if [[ "${FAIL_POINT:-}" == "$1" ]]; then return 1; fi
    if [[ "${FAULT_POINT:-}" == "$1" ]]; then
        case "$FAULT" in
            kill) kill -KILL "$$" ;;
            fail) return 1 ;;
            expire) sleep 2 ;;
        esac
    fi
}
policy() {
    fault_at "before-policy-$1" && real_policy "$@" && fault_at "after-policy-$1"
}
confirm() {
    fault_at "before-confirm-$1" && real_confirm "$@" && fault_at "after-confirm-$1"
}
durable_write() {
    local value=${4%\\n}
    [[ "$2" == */agent.json ]] && value=profile
    fault_at "before-save-$value" && real_durable_write "$@" && fault_at "after-save-$value"
}
durable_remove() {
    if [[ "${FAIL_REMOVE:-}" == true ]]; then return 1; fi
    real_durable_remove "$@"
}
HOOKS
sed -e "s@/var/lib/paperplanes-bootstrap/sandbox-internet@$scratch/mode@" \
    -e "s@/run/paperplanes-guest-access.lock@$scratch/lock@" \
    -e "s@/usr/local/lib/paperplanes/durable_files.sh@$scratch/durable_files.sh@" \
    -e "s@/etc/paperplanes/profiles/agent.json@$scratch/agent.json@" \
    -e "s@/var/lib/paperplanes/assets/agent-rootfs.pp-guest@$scratch/image-protocol@" \
    -e 's/^trial_seconds=120$/trial_seconds=3/' \
    -e 's/^policy()/real_policy()/; s/^confirm()/real_confirm()/' \
    -e "/^case /i source $scratch/hooks.sh" \
    "$host_dir/sandbox-internet.sh" > "$scratch/control"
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
confirm_expired_lease() {
    # The empty permit set falls through to both closing rules.
    nft -j list table inet paperplanes_guest_access | jq -e '
        [.nftables[] | .set? | select(.name == "open_trial") | (.elem // [])] == [[]]
        and ([.nftables[] | .rule? | select(.chain == "forwarding") | .expr[] | select(has("drop"))] | length == 2)
    ' >/dev/null
}
confirm_expired_lease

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

echo 'Close interrupted at each policy, confirmation and save boundary'
for point in before-policy-off after-policy-off before-confirm-off after-confirm-off before-save-off after-save-off; do
    "$control" trial
    "$control" commit on
    status=0
    FAULT_POINT="$point" FAULT=kill "$control" close || status=$?
    [[ "$status" == 137 ]]
    if [[ "$point" == before-policy-off ]]; then
        [[ "$(cat "$scratch/mode")" == on ]]
        "$control" confirm on
    else
        "$control" confirm off
        "$control" boot
        "$control" confirm off
        [[ "$(cat "$scratch/mode")" == off ]]
    fi
done

echo 'Close save failure before and after publication, with and without unlink'
for point in before-save-off after-save-off; do
    for fail_remove in false true; do
        "$control" trial
        "$control" commit on
        status=0
        FAIL_REMOVE="$fail_remove" FAULT_POINT="$point" FAULT=fail "$control" close || status=$?
        "$control" confirm off
        if [[ "$fail_remove" == false ]]; then
            [[ "$status" == 1 ]]
            [[ ! -e "$scratch/mode" ]]
            # A fresh kernel also stays Off once the stale record is gone.
            nft delete table inet paperplanes_guest_access
        else
            # Even a failure after rename can leave the old On on disk.
            [[ "$status" == 3 ]]
            if [[ "$point" == before-save-off ]]; then
                [[ "$(cat "$scratch/mode")" == on ]]
                # A node restart keeps the live block with storage still failing.
                FAIL_REMOVE=true FAULT_POINT="$point" FAULT=fail "$control" boot
                "$control" confirm off
                [[ "$(cat "$scratch/mode")" == on ]]
            fi
        fi
        "$control" boot
        "$control" confirm off
    done
done

echo 'Close writes Off despite a kernel apply or confirmation failure'
for point in before-policy-off after-policy-off before-confirm-off; do
    "$control" trial
    "$control" commit on
    status=0
    FAULT_POINT="$point" FAULT=fail "$control" close || status=$?
    [[ "$status" == 1 && "$(cat "$scratch/mode")" == off ]]
    if [[ "$point" == before-policy-off ]]; then
        "$control" confirm on
    else
        "$control" confirm off
    fi
    "$control" boot
    "$control" confirm off
done

echo 'Unconfirmed Off and an already-Off record use the ordinary failure code'
"$control" trial
"$control" commit on
status=0
FAIL_REMOVE=true FAIL_POINT=before-save-off FAULT_POINT=before-policy-off FAULT=fail "$control" close || status=$?
[[ "$status" == 1 && "$(cat "$scratch/mode")" == on ]]
"$control" confirm on
"$control" close
status=0
FAIL_REMOVE=true FAULT_POINT=before-save-off FAULT=fail "$control" close || status=$?
[[ "$status" == 1 && "$(cat "$scratch/mode")" == off ]]
"$control" confirm off

echo 'Expired trial with an Off file and a stale open kernel table'
"$control" trial
"$control" commit on
printf 'off\n' > "$scratch/mode"
status=0
"$control" trial 1 || status=$?
[[ "$status" == 1 ]]
"$control" confirm off

echo 'Commit interrupted at each save, promotion and confirmation boundary'
for point in before-save-on after-save-on before-policy-on after-policy-on before-confirm-on after-confirm-on; do
    "$control" close
    "$control" trial
    approval=$(( $(date +%s%3N) + 2500 ))
    status=0
    FAULT_POINT="$point" FAULT=kill "$control" commit on "$approval" || status=$?
    [[ "$status" == 137 ]]
    case "$point" in
        before-save-on)
            [[ "$(cat "$scratch/mode")" == off ]]
            "$control" confirm trial
            expected=off
            ;;
        after-save-on|before-policy-on)
            [[ "$(cat "$scratch/mode")" == on ]]
            "$control" confirm trial
            if [[ "$point" == before-policy-on ]]; then
                # Expiry alone must stop access, even without a restart.
                sleep 4
                confirm_expired_lease
                if "$control" commit on "$approval"; then exit 1; fi
            fi
            expected=off
            ;;
        *)
            [[ "$(cat "$scratch/mode")" == on ]]
            "$control" confirm on
            expected=on
            ;;
    esac
    "$control" boot
    "$control" confirm "$expected"
    [[ "$(cat "$scratch/mode")" == "$expected" ]]
done

echo 'Full host reboot after an approved save and before promotion'
"$control" close
"$control" trial
status=0
FAULT_POINT=after-save-on FAULT=kill "$control" commit on || status=$?
[[ "$status" == 137 && "$(cat "$scratch/mode")" == on ]]
"$control" confirm trial
nft delete table inet paperplanes_guest_access
"$control" boot
"$control" confirm on
"$control" close
"$control" confirm off

echo 'Commit save failure before and after publication'
for point in before-save-on after-save-on; do
    "$control" close
    "$control" trial
    status=0
    FAULT_POINT="$point" FAULT=fail "$control" commit on || status=$?
    [[ "$status" == 1 && "$(cat "$scratch/mode")" == off ]]
    "$control" confirm off
    "$control" boot
    "$control" confirm off
done

echo 'Commit rollback writes Off even when the kernel close fails'
"$control" trial
status=0
FAIL_POINT=before-policy-off FAULT_POINT=after-confirm-on FAULT=fail "$control" commit on || status=$?
[[ "$status" == 1 && "$(cat "$scratch/mode")" == off ]]
"$control" confirm on
"$control" boot
"$control" confirm off

echo 'Commit rollback reports a stale On record when the kernel is Off'
"$control" trial
status=0
FAIL_REMOVE=true FAIL_POINT=before-save-off FAULT_POINT=after-save-on FAULT=fail "$control" commit on || status=$?
[[ "$status" == 3 && "$(cat "$scratch/mode")" == on ]]
"$control" confirm off
"$control" boot
"$control" confirm off

echo 'Approval expires before and during promotion'
for point in after-save-on after-policy-on; do
    "$control" trial
    approval=$(( $(date +%s%3N) + 1500 ))
    status=0
    FAULT_POINT="$point" FAULT=expire "$control" commit on "$approval" || status=$?
    [[ "$status" == 1 && "$(cat "$scratch/mode")" == off ]]
    "$control" confirm off
done

echo 'Node restart with the table present in On, trial and Off'
"$control" trial
"$control" commit on
"$control" boot
"$control" confirm on
# A full host reboot starts with no table.
nft delete table inet paperplanes_guest_access
"$control" boot
"$control" confirm on
"$control" close
"$control" trial
"$control" boot
"$control" confirm off
if "$control" commit on; then exit 1; fi
"$control" boot
"$control" confirm off

echo 'Node restart with an already-correct profile and a failed writer'
profile_before=$(stat -c '%i:%y' "$scratch/agent.json")
FAULT_POINT=before-save-profile FAULT=fail "$control" boot
[[ "$(stat -c '%i:%y' "$scratch/agent.json")" == "$profile_before" ]]
printf '{"egress":{"mode":"deny_by_default","allowlist":[]}}\n' > "$scratch/agent.json"
"$control" boot
jq -e '.egress == {"mode":"internet","allowlist":[]}' "$scratch/agent.json" >/dev/null
echo 'Sandbox internet lease and restart checks passed.'
