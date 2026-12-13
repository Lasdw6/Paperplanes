# Stock live upgrades operate on the runtime release and its SQLite state.
# shellcheck shell=bash
# Variables initialized by install.sh.
# shellcheck disable=SC2154

acquire_node_lock() {
    if [[ -n "${node_lock_fd:-}" ]]; then return 0; fi
    exec {node_lock_fd}<>"$data/node/node.lock"
    if ! flock --nonblock "$node_lock_fd"; then
        release_node_lock
        echo "Drain sandboxes and stop the runtime services and node socket before installing." >&2
        return 1
    fi
}

release_node_lock() {
    if [[ -n "${node_lock_fd:-}" ]]; then
        exec {node_lock_fd}>&-
        node_lock_fd=
    fi
}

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
    local deadline=$(( SECONDS + ${health_timeout:-30} )) observed
    while (( SECONDS < deadline )); do
        if systemctl is-active --quiet paperplanes-node.service &&
           systemctl is-active --quiet paperplanes-server.service &&
           curl -fsS --max-time 2 http://127.0.0.1:8080/healthz |
               jq -e '.status == "ok"' >/dev/null; then
            if [[ -z "$live_upgrade_survivors" ]]; then
                return 0
            fi
            if observed="$(node_survivors)" &&
               jq -ne --argjson current "$observed" --argjson expected "$live_upgrade_survivors" \
                   '$current == $expected' >/dev/null; then
                return 0
            fi
        fi
        sleep 1
    done
    return 1
}

current_boot_id() {
    cat /proc/sys/kernel/random/boot_id
}

with_handoff_lock() (
    local handoff_fd
    exec {handoff_fd}<>"$data/node/upgrade-handoff.lock" || exit 1
    flock "$handoff_fd" || exit 1
    "$@"
)

verify_handoff_state() {
    local path="$1" state="$2"
    jq -e --arg op "$live_upgrade_operation_id" --arg state "$state" '
        .version == 4 and .operation_id == $op and .state == $state
    ' "$path" >/dev/null
}

verify_reattach() {
    local state="$1"
    jq -e --arg op "$live_upgrade_operation_id" --arg state "$state" --argjson expected "$live_upgrade_survivors" '
        .version == 4 and .operation_id == $op and .state == $state and
        (.survivors | map({key: .sandbox_id, value: .instance_id}) | from_entries) == $expected and
        (.acknowledged_survivors | type == "array") and
        (.acknowledged_survivors | sort) == ($expected | keys)
    ' "$handoff" >/dev/null
}

write_handoff_locked() {
    local state="$1" previous="${2:-}" boot
    case "$state" in
        pending|rollback_pending|cold_rollback)
            boot="$(current_boot_id)" || return 1
            jq -n --arg op "$live_upgrade_operation_id" --arg boot "$boot" \
                --arg state "$state" --argjson survivors "$live_upgrade_survivors" '
                {version: 4, operation_id: $op, boot_id: $boot, state: $state,
                 survivors: ($survivors | to_entries | map({sandbox_id: .key, instance_id: .value}))}
            ' >"$work/handoff.json" || return 1
            ;;
        committed|rolled_back)
            verify_handoff_state "$handoff" "$previous" || return 1
            jq --arg state "$state" '.state = $state' "$handoff" >"$work/handoff.json" || return 1
            ;;
        *) return 1 ;;
    esac
    atomic_install 0600 "$work/handoff.json" "$handoff" || return 1
    sync -- "$handoff" "$data/node"
}

create_upgrade_gate_locked() {
    if [[ ! -e "$upgrade_gate" ]]; then
        ( set -o noclobber; : >"$upgrade_gate" ) || return 1
    fi
    sync -- "$upgrade_gate" "$state_dir"
}

publish_upgrade_gate() {
    write_handoff_locked "$1" || return 1
    create_upgrade_gate_locked
}

verify_release_state() {
    local state="$1" acknowledged="$2"
    if (( acknowledged )); then
        verify_reattach "$state"
    elif [[ -n "$state" ]]; then
        verify_handoff_state "$handoff" "$state"
    fi
}

release_upgrade_gate_locked() {
    local state="$1" acknowledged="$2"
    verify_release_state "$state" "$acknowledged" || return 1
    rm -f -- "$upgrade_gate" || return 1
    if ! sync -- "$state_dir" || ! verify_release_state "$state" "$acknowledged"; then
        create_upgrade_gate_locked || :
        return 1
    fi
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
    local path index saved present
    for index in "${!upgrade_paths[@]}"; do
        path="${upgrade_paths[$index]}"
        saved="$upgrade_backup/$index"
        present=0
        if (( index == 0 )); then
            present=1
        elif [[ -e "$path" || -L "$path" ]]; then
            cp -a --reflink=auto -- "$path" "$saved"
            present=1
        fi
        if [[ -f "$saved" && ! -L "$saved" ]]; then sync -- "$saved"; fi
        printf '%s\t%s\n' "$present" "$path"
    done >"$upgrade_backup/paths"
    sync -- "$upgrade_backup/paths" "$upgrade_backup" "$data/node"
}

sync_live_upgrade_paths() {
    local path
    for path in "${upgrade_paths[@]}" "$state_dir/runtime.sqlite3-wal"; do
        if [[ -f "$path" && ! -L "$path" ]]; then sync -- "$path" || return 1; fi
        sync -- "$(dirname -- "$path")" || return 1
    done
}

restore_upgrade_backup() {
    local path saved staged present index=0 database="$state_dir/runtime.sqlite3"
    # Validate the full backup before removing WAL files or replacing anything.
    while IFS=$'\t' read -r present path; do
        saved="$upgrade_backup/$index"
        case "$present" in
            1) [[ -f "$saved" || -L "$saved" ]] || return 1 ;;
            0) [[ ! -e "$saved" && ! -L "$saved" ]] || return 1 ;;
            *) return 1 ;;
        esac
        if (( index == 0 )); then
            [[ "$path" == "$database" && "$present" == 1 && ! -L "$saved" ]] || return 1
        fi
        index=$(( index + 1 ))
    done <"$upgrade_backup/paths"
    (( index >= 5 )) || return 1
    rm -f -- "$database-wal" "$database-shm" "$database-journal" || return 1
    index=0
    while IFS=$'\t' read -r present path; do
        saved="$upgrade_backup/$index"
        if [[ "$present" == 1 ]]; then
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
                sync -- "$path" || return 1
            fi
        else
            rm -f -- "$path" || return 1
            [[ ! -e "$path" && ! -L "$path" ]] || return 1
        fi
        sync -- "$(dirname -- "$path")" || return 1
        index=$(( index + 1 ))
    done <"$upgrade_backup/paths"
}

rollback_live_upgrade() {
    upgrade_journal "rollback requested" || :
    local own_handoff=0 state='' require_ack=0 boot
    boot="$(current_boot_id)" || return 1
    if [[ -n "$live_upgrade_operation_id" && -f "$handoff" ]] &&
       jq -e --arg op "$live_upgrade_operation_id" '.operation_id == $op' "$handoff" >/dev/null; then
        own_handoff=1
    fi
    if (( live_upgrade_swap_started )); then
        with_handoff_lock create_upgrade_gate_locked || return 1
        systemctl stop paperplanes-server.service || return 1
        systemctl stop paperplanes-node.socket paperplanes-node.service || return 1
        acquire_node_lock || return 1
        restore_upgrade_backup || return 1
    fi
    if (( own_handoff || live_upgrade_swap_started )); then
        if [[ "$live_upgrade_boot_id" == "$boot" ]]; then
            [[ -n "$live_upgrade_survivors" ]] || return 1
            state=rollback_pending
            require_ack=$live_upgrade_swap_started
        else
            # A reboot ended every prior VM. Only the restored binary and
            # database may now perform cold startup, with API traffic fenced.
            state=cold_rollback
            live_upgrade_survivors='{}'
        fi
        with_handoff_lock publish_upgrade_gate "$state" || return 1
        if [[ "$state" == cold_rollback ]]; then live_upgrade_survivors=; fi
    fi
    release_node_lock || return 1
    systemctl start --no-block paperplanes-node.socket paperplanes-node.service paperplanes-server.service || return 1
    health_ok || return 1
    if [[ "$state" == rollback_pending ]]; then
        verify_release_state rollback_pending "$require_ack" || return 1
        with_handoff_lock write_handoff_locked rolled_back rollback_pending || return 1
        state=rolled_back
    fi
    with_handoff_lock release_upgrade_gate_locked "$state" "$require_ack" || return 1
    upgrade_journal "rollback verified" || :
}

read_recovery_handoff_locked() {
    local path record
    for path in "$handoff" "$data/node/upgrade-handoff.completed.json"; do
        if [[ -f "$path" ]] &&
           record="$(jq -ce --arg op "$live_upgrade_operation_id" 'select(.version == 4 and .operation_id == $op)' "$path")"; then
            printf '%s\n' "$record"
            return 0
        fi
    done
}

recover_interrupted_upgrade() {
    if [[ ! -d "$upgrade_backup" && ! -e "$upgrade_gate" ]]; then
        echo "No interrupted live upgrade to recover."
        return 0
    fi
    local record="$upgrade_backup/transaction.json" saved_handoff phase boot recovery_work
    if [[ ! -f "$record" ]]; then
        if [[ ! -e "$upgrade_gate" && ! -e "$upgrade_backup/swap-ready" && ! -e "$upgrade_backup/paths" ]]; then
            # The transaction intent is written before the first service stop.
            rm -rf -- "$upgrade_backup"
            return 0
        fi
        echo "The live-upgrade recovery record is missing. Backup retained at $upgrade_backup." >&2
        return 1
    fi
    live_upgrade_operation_id="$(jq -er '.operation_id | select(test("^[0-9a-f-]{36}$"))' "$record")"
    live_upgrade_boot_id="$(jq -er '.boot_id | select(test("^[0-9a-f-]{36}$"))' "$record")"
    boot="$(current_boot_id)"
    saved_handoff="$(with_handoff_lock read_recovery_handoff_locked)"
    if [[ -n "$saved_handoff" ]]; then
        phase="$(jq -er .state <<<"$saved_handoff")"
        if [[ ! -e "$upgrade_gate" && ( "$phase" == committed || "$phase" == rolled_back || "$phase" == cold_rollback ) ]]; then
            # The installer finished releasing traffic. Never restore an
            # older database over work admitted after completion.
            rm -rf -- "$upgrade_backup"
            return 0
        fi
        if [[ "$live_upgrade_boot_id" == "$boot" ]]; then
            live_upgrade_survivors="$(jq -cer '[.survivors[] | {key: .sandbox_id, value: .instance_id}] | from_entries' <<<"$saved_handoff")"
        fi
    fi
    if [[ -f "$upgrade_backup/swap-ready" ]]; then
        if [[ "$live_upgrade_boot_id" == "$boot" && -z "$saved_handoff" ]]; then
            echo "The live-upgrade survivor record is missing. Backup retained at $upgrade_backup." >&2
            return 1
        fi
        live_upgrade_swap_started=1
    fi
    recovery_work="$(mktemp -d)"
    if ! (
        trap 'rm -rf -- "$recovery_work"' EXIT
        work="$recovery_work" rollback_live_upgrade
    ); then
        echo "Live upgrade recovery failed. Backup kept at $upgrade_backup." >&2
        return 1
    fi
    rm -rf -- "$upgrade_backup"
}

finish_install() {
    local status=$?
    trap - EXIT
    trap '' INT TERM HUP
    if (( live_upgrade_recovery )); then
        if [[ -f "$upgrade_backup/swap-ready" ]]; then live_upgrade_swap_started=1; fi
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
    live_upgrade_operation_id="$(cat /proc/sys/kernel/random/uuid)"
    live_upgrade_boot_id="$(current_boot_id)"
    jq -n --arg op "$live_upgrade_operation_id" --arg boot "$live_upgrade_boot_id" \
        '{operation_id: $op, boot_id: $boot}' >"$work/transaction.json"
    atomic_install 0600 "$work/transaction.json" "$upgrade_backup/transaction.json"
    sync -- "$upgrade_backup/transaction.json" "$upgrade_backup" "$data/node"
    upgrade_journal "started upgrade $live_upgrade_operation_id"
    live_upgrade_recovery=1
    systemctl stop paperplanes-server.service
    live_upgrade_survivors="$(node_survivors)"
    with_handoff_lock publish_upgrade_gate pending
    verify_live_compat "$live_upgrade_survivors"
    snapshot_database
    backup_upgrade_paths
    upgrade_journal "quiesced upgrade $live_upgrade_operation_id"
    systemctl stop paperplanes-node.socket paperplanes-node.service
    acquire_node_lock
    : >"$upgrade_backup/swap-ready"
    sync -- "$upgrade_backup/swap-ready" "$upgrade_backup"
    live_upgrade_swap_started=1
}

commit_live_upgrade() {
    if ! health_ok || ! verify_reattach pending; then
        echo "Could not verify candidate health and reattachment." >&2
        return 1
    fi
    verify_live_compat
    if [[ "${PAPERPLANES_TEST_FAIL_LIVE_UPGRADE:-}" == after-health ]]; then
        echo "Injected live upgrade failure after verified reattachment." >&2
        exit 2
    fi
    # Do not make a committed handoff durable ahead of its filesystem writes.
    sync_live_upgrade_paths
    with_handoff_lock write_handoff_locked committed pending
    health_ok
    with_handoff_lock release_upgrade_gate_locked committed 1
    live_upgrade_recovery=0
    upgrade_journal "live upgrade committed" || :
}
