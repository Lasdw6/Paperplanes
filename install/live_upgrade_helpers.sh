# Stock live upgrades operate on the runtime release and its SQLite state.
# shellcheck shell=bash
# Variables initialized by install.sh.
# shellcheck disable=SC2154

atomic_install() (
    local mode="$1" src="$2" dest="$3" temporary
    temporary="$(mktemp -- "${dest}.XXXXXX")" || exit 1
    trap 'rm -f -- "$temporary"' EXIT
    install -m "$mode" -- "$src" "$temporary" || exit 1
    mv -fT -- "$temporary" "$dest"
)

upgrade_journal() {
    printf '%s %s\n' "$(date -Is)" "$*" >>"$data/node/upgrade-handoff.journal"
}

node_survivors() {
    python3 -B "$source_dir/install/upgrade_node.py" "$config/node.token"
}

verify_live_compat() {
    python3 -B "$source_dir/install/upgrade_compat.py" "$data" "$sandbox_dir" "$candidate" "$version" "$@"
}

verify_standalone_service() {
    python3 -B "$source_dir/install/upgrade_compat.py" --standalone-service
}

health_ok() {
    local deadline=$(( SECONDS + ${health_timeout:-30} ))
    while (( SECONDS < deadline )); do
        if systemctl is-active --quiet paperplanes-node.service &&
           systemctl is-active --quiet paperplanes-server.service &&
           curl -fsS --max-time 2 http://127.0.0.1:8080/healthz |
               jq -e '.status == "ok"' >/dev/null; then
            if [[ -z "$live_upgrade_survivors" ]] ||
               [[ "$(node_survivors)" == "$live_upgrade_survivors" ]]; then
                return 0
            fi
        fi
        sleep 1
    done
    return 1
}

verify_reattach() {
    local state="$1"
    jq -e --arg op "$live_upgrade_operation_id" --arg state "$state" --argjson expected "$live_upgrade_survivors" '
        .version == 3 and .operation_id == $op and .state == $state and
        (.survivors | map({key: .sandbox_id, value: .instance_id}) | from_entries) == $expected and
        (.acknowledged_survivors | type == "array") and
        (.acknowledged_survivors | sort) == ($expected | keys)
    ' "$handoff" >/dev/null
}

write_handoff() {
    local state="$1"
    if [[ "$state" == pending || "$state" == rollback_pending ]]; then
        jq -n --arg op "$live_upgrade_operation_id" --arg boot "$(cat /proc/sys/kernel/random/boot_id)" \
            --arg state "$state" --argjson survivors "$live_upgrade_survivors" '
            {version: 3, operation_id: $op, boot_id: $boot, state: $state,
             survivors: ($survivors | to_entries | map({sandbox_id: .key, instance_id: .value}))}
        ' >"$work/handoff.json" || return 1
    else
        jq --arg state "$state" '.state = $state' "$handoff" >"$work/handoff.json" || return 1
    fi
    atomic_install 0600 "$work/handoff.json" "$handoff" || return 1
    sync -- "$handoff" "$data/node"
}

snapshot_database() {
    # The API is stopped. The SQLite backup API copies the committed state,
    # including any committed WAL frames.
    local database="$state_dir/runtime.sqlite3"
    python3 -B - "$database" "$upgrade_backup/0" "$live_upgrade_survivors" <<'PY'
import json
import sqlite3
import sys
from contextlib import closing
from pathlib import Path
from uuid import UUID

source, backup = map(Path, sys.argv[1:3])
if not source.is_file() or source.is_symlink():
    raise SystemExit("live upgrade requires the stock runtime database")
with closing(sqlite3.connect(source.as_uri() + "?mode=ro", uri=True)) as prior:
    rows = prior.execute("""
        SELECT id, account_id, ready, reclaiming, unpublished_since_ms
        FROM sandboxes WHERE deleted = 0 AND dead = 0
    """).fetchall()
    active = set()
    for sandbox, account, ready, reclaiming, unpublished in rows:
        if account != "local" or ready != 1 or reclaiming or unpublished is not None:
            raise SystemExit("the runtime catalog has unsettled sandbox operations")
        active.add(str(UUID(bytes=sandbox)))
    if active != json.loads(sys.argv[3]).keys():
        raise SystemExit("the runtime catalog and node inventory disagree")
    with closing(sqlite3.connect(backup)) as saved:
        prior.backup(saved)
        if saved.execute("PRAGMA quick_check").fetchall() != [("ok",)]:
            raise SystemExit("the SQLite upgrade backup failed integrity verification")
PY
    chown --reference="$database" "$upgrade_backup/0"
    chmod --reference="$database" "$upgrade_backup/0"
}

backup_upgrade_paths() {
    local path index
    for index in "${!upgrade_paths[@]}"; do
        path="${upgrade_paths[$index]}"
        if (( index != 0 )) && [[ -e "$path" || -L "$path" ]]; then
            cp -a --reflink=auto -- "$path" "$upgrade_backup/$index"
        fi
        printf '%s\n' "$path"
    done >"$upgrade_backup/paths"
}

restore_upgrade_backup() {
    local path saved staged index=0 database="$state_dir/runtime.sqlite3"
    rm -f -- "$database-wal" "$database-shm" "$database-journal" || return 1
    while IFS= read -r path; do
        saved="$upgrade_backup/$index"
        if [[ -e "$saved" || -L "$saved" ]]; then
            staged="$(mktemp -- "${path}.rollback.XXXXXX")" || return 1
            if ! cp -a --remove-destination --reflink=auto -- "$saved" "$staged" ||
               ! mv -fT -- "$staged" "$path"; then
                rm -f -- "$staged"
                return 1
            fi
            if [[ -L "$saved" ]]; then
                [[ -L "$path" && "$(readlink -- "$saved")" == "$(readlink -- "$path")" ]] || return 1
            else
                cmp -s -- "$saved" "$path" || return 1
                [[ "$(stat -c '%u:%g:%a' -- "$saved")" == "$(stat -c '%u:%g:%a' -- "$path")" ]] || return 1
            fi
        else
            rm -f -- "$path" || return 1
            [[ ! -e "$path" && ! -L "$path" ]] || return 1
        fi
        index=$(( index + 1 ))
    done <"$upgrade_backup/paths"
}

rollback_live_upgrade() {
    upgrade_journal "rollback requested" || :
    local own_handoff=0
    if [[ -n "$live_upgrade_operation_id" ]] &&
       jq -e --arg op "$live_upgrade_operation_id" '.operation_id == $op' "$handoff" >/dev/null; then
        own_handoff=1
    fi
    if (( live_upgrade_swap_started )); then
        systemctl stop paperplanes-server.service || return 1
        systemctl stop paperplanes-node.socket paperplanes-node.service || return 1
        acquire_node_lock || return 1
        restore_upgrade_backup || return 1
    fi
    if (( own_handoff || live_upgrade_swap_started )); then
        write_handoff rollback_pending || return 1
    fi
    release_node_lock || return 1
    systemctl start --no-block paperplanes-node.socket paperplanes-node.service paperplanes-server.service || return 1
    health_ok || return 1
    if (( live_upgrade_swap_started )); then
        verify_reattach rollback_pending || return 1
    fi
    if (( own_handoff || live_upgrade_swap_started )); then
        # If the old node was never stopped, it may not have written an ack.
        # Its fresh inventory and the running service establish preservation.
        write_handoff rolled_back || return 1
    fi
    upgrade_journal "rollback verified" || return 1
    rm -f -- "$upgrade_gate" || return 1
}

finish_install() {
    local status=$?
    trap - EXIT
    trap '' INT TERM HUP
    if (( live_upgrade_recovery )) && [[ -e "$upgrade_gate" ]]; then
        if ! rollback_live_upgrade; then
            echo "Live upgrade recovery failed. Backup kept at $upgrade_backup." >&2
            upgrade_journal "rollback incomplete; backup retained" || :
            status=1
        else
            rm -rf -- "$upgrade_backup"
            if (( status == 0 )); then status=1; fi
        fi
    elif (( upgrade_backup_created )); then
        rm -rf -- "$upgrade_backup"
    fi
    if [[ -n "$staged_rootfs" ]]; then rm -f -- "$staged_rootfs"; fi
    rm -rf -- "$work"
    exit "$status"
}

prepare_live_upgrade_swap() {
    verify_standalone_service
    mkdir -m 0700 -- "$upgrade_backup"
    upgrade_backup_created=1
    live_upgrade_recovery=1
    # Fence the API and node startup before issuing the first stop.
    ( set -o noclobber; : >"$upgrade_gate" )
    systemctl stop paperplanes-server.service
    live_upgrade_survivors="$(node_survivors)"
    verify_live_compat "$live_upgrade_survivors"
    snapshot_database
    backup_upgrade_paths
    live_upgrade_operation_id="$(cat /proc/sys/kernel/random/uuid)"
    write_handoff pending
    upgrade_journal "quiesced upgrade $live_upgrade_operation_id"
    systemctl stop paperplanes-node.socket paperplanes-node.service
    acquire_node_lock
    live_upgrade_swap_started=1
}

commit_live_upgrade() {
    # Keep the API fenced until both the running node and its atomic
    # acknowledgement prove that every expected sandbox was reattached.
    if ! health_ok || ! verify_reattach pending; then
        echo "Could not verify candidate health and reattachment." >&2
        return 1
    fi
    verify_live_compat
    if [[ "${PAPERPLANES_TEST_FAIL_LIVE_UPGRADE:-}" == after-health ]]; then
        echo "Injected live upgrade failure after verified reattachment." >&2
        exit 2
    fi
    write_handoff committed
    verify_reattach committed
    health_ok
    rm -- "$upgrade_gate"
    live_upgrade_recovery=0
    upgrade_journal "live upgrade committed" || :
}
