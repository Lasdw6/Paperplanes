# Stock live upgrades operate on the runtime release and its SQLite state.
# shellcheck shell=bash
# Variables initialized by install.sh.
# shellcheck disable=SC2154

# shellcheck source=deploy/terraform/aws/host/durable_files.sh
source "$(dirname -- "${BASH_SOURCE[0]}")/../deploy/terraform/aws/host/durable_files.sh"

acquire_node_lock() {
    if [[ -n "${node_lock_fd:-}" ]]; then return 0; fi
    exec {node_lock_fd}<>"$data/node/node.lock" || return 1
    if ! flock --nonblock "$node_lock_fd"; then
        release_node_lock
        echo "Drain sandboxes and stop the runtime services and node socket before installing." >&2
        return 1
    fi
}

release_node_lock() {
    if [[ -n "${node_lock_fd:-}" ]]; then
        exec {node_lock_fd}>&- || return 1
        node_lock_fd=
    fi
}

upgrade_journal_entry() {
    local journal="$1" timestamp="$2"
    shift 2
    if [[ -e "$journal" ]]; then cat -- "$journal" || return 1; fi
    printf '%s %s\n' "$timestamp" "$*"
}

upgrade_journal() {
    local timestamp journal="$data/node/upgrade-handoff.journal"
    timestamp="$(date -Is)" || return 1
    durable_write preserve "$journal" upgrade_journal_entry "$journal" "$timestamp" "$@"
}

node_survivors() {
    python3 -B "$source_dir/install/upgrade_node.py" "$config/node.token" "$@"
}

verify_live_compat() {
    python3 -B "$source_dir/install/upgrade_compat.py" "$data" "$sandbox_dir" "$candidate" "$version" "$@"
}

verify_standalone_service() {
    python3 -B "$source_dir/install/upgrade_compat.py" --standalone-service
}

health_ok() {
    local state="${1:-}" deadline=$(( SECONDS + ${health_timeout:-30} )) observed expected
    while (( SECONDS < deadline )); do
        if systemctl is-active --quiet paperplanes-node.service &&
           systemctl is-active --quiet paperplanes-server.service &&
           curl -fsS --max-time 2 http://127.0.0.1:8080/healthz |
               jq -e '.status == "ok"' >/dev/null; then
            if [[ -z "$state" ]]; then
                return 0
            fi
            if expected="$(acknowledged_inventory "$state")" &&
               observed="$(node_survivors --allow-empty)" &&
               jq -ne --argjson current "$observed" --argjson expected "$expected" \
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

acknowledged_inventory() {
    local state="$1"
    jq -ce --arg op "$live_upgrade_operation_id" --arg state "$state" --argjson cohort "$live_upgrade_survivors" '
        select(.version == 4 and .operation_id == $op and .state == $state)
        | select((.survivors | map({key: .sandbox_id, value: .instance_id}) | from_entries) == $cohort)
        | .acknowledged_survivors
        | select(type == "array" and length == (unique | length) and (. - ($cohort | keys)) == [])
        | map({key: ., value: $cohort[.]}) | from_entries
    ' "$handoff"
}

write_handoff_locked() {
    local state="$1" previous="${2:-}" boot
    case "$state" in
        pending|rollback_pending|cold_rollback)
            boot="$(current_boot_id)" || return 1
            # shellcheck disable=SC2016
            durable_write 0600 "$handoff" jq -n --arg op "$live_upgrade_operation_id" --arg boot "$boot" \
                --arg state "$state" --argjson survivors "$live_upgrade_survivors" '
                {version: 4, operation_id: $op, boot_id: $boot, state: $state,
                 survivors: ($survivors | to_entries | map({sandbox_id: .key, instance_id: .value}))}
            ' || return 1
            ;;
        committed|rolled_back|rollback_degraded)
            verify_handoff_state "$handoff" "$previous" || return 1
            # shellcheck disable=SC2016
            durable_write 0600 "$handoff" jq --arg state "$state" '.state = $state' "$handoff" || return 1
            ;;
        *) return 1 ;;
    esac
}

create_upgrade_gate_locked() {
    if [[ ! -L "$upgrade_gate" && -f "$upgrade_gate" ]]; then
        # An existing fence only needs its directory entry. Do not open a path
        # the server could replace after the check.
        sync -- "$state_dir"
        return
    fi
    rm -rf --one-file-system -- "$upgrade_gate" || return 1
    durable_write 0600 "$upgrade_gate" :
}

publish_upgrade_gate() {
    write_handoff_locked "$1" || return 1
    create_upgrade_gate_locked
}

verify_release_state() {
    local state="$1"
    if [[ "$state" == committed || "$state" == rolled_back ]]; then
        acknowledged_inventory "$state" >/dev/null
    elif [[ "$state" == rollback_degraded ]]; then
        [[ -f "$upgrade_degraded" ]] && verify_handoff_state "$handoff" "$state"
    elif [[ -n "$state" ]]; then
        verify_handoff_state "$handoff" "$state"
    fi
}

release_upgrade_gate_locked() {
    local state="$1" attached
    verify_release_state "$state" || return 1
    if [[ "$state" == committed || "$state" == rolled_back ]]; then
        attached="$(acknowledged_inventory "$state")" || return 1
        mark_departed_sandboxes "$attached" || return 1
    fi
    rm -f -- "$upgrade_gate" || return 1
    # The API can accept writes as soon as unlink succeeds. Leave the
    # installed runtime in place even if the post-release check fails.
    sync -- "$state_dir" && verify_release_state "$state"
}

check_upgrade_catalog() {
    local database="$state_dir/runtime.sqlite3"
    python3 -B - "$database" "$live_upgrade_survivors" "${1:-}" <<'PY'
import json
import sqlite3
import sys
from contextlib import closing
from pathlib import Path
from uuid import UUID

source = Path(sys.argv[1])
expected = json.loads(sys.argv[2])
backup = sys.argv[3]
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
    if active != expected.keys():
        raise SystemExit("the runtime catalog and node inventory disagree")
    if backup:
        with closing(sqlite3.connect(backup)) as saved:
            prior.backup(saved)
            if saved.execute("PRAGMA quick_check").fetchall() != [("ok",)]:
                raise SystemExit("the SQLite upgrade backup failed integrity verification")
PY
}

stage_database_backup() {
    local temporary="$1" database="$state_dir/runtime.sqlite3"
    if ! check_upgrade_catalog "$temporary"; then
        rm -f -- "$temporary-journal"
        return 1
    fi
    chown --no-dereference --reference="$database" "$temporary" &&
        chmod --reference="$database" "$temporary"
}

snapshot_database() {
    # The API is stopped. SQLite copies committed state, including WAL frames.
    durable_publish "$upgrade_backup/0" stage_database_backup
}

mark_departed_sandboxes() {
    python3 -B - "$state_dir/runtime.sqlite3" "$live_upgrade_survivors" "$1" <<'PY'
import json
import sqlite3
import sys
from contextlib import closing
from pathlib import Path
from uuid import UUID

database, cohort, attached = sys.argv[1:]
departed = json.loads(cohort).keys() - json.loads(attached).keys()
if departed:
    with closing(sqlite3.connect(Path(database).as_uri() + "?mode=rw", uri=True)) as db:
        db.execute("PRAGMA synchronous=FULL")
        with db:
            db.executemany("""
                UPDATE sandboxes SET dead = 1
                WHERE id = ? AND account_id = 'local' AND deleted = 0 AND ready = 1
            """, [(UUID(id).bytes,) for id in departed])
PY
}

stage_upgrade_path() {
    cp -a --reflink=auto -- "$3" "$1"
}

durable_copy_upgrade_path() {
    durable_publish "$2" stage_upgrade_path "$1"
}

write_backup_paths() {
    local path index saved present
    for index in "${!upgrade_paths[@]}"; do
        path="${upgrade_paths[$index]}"
        saved="$upgrade_backup/$index"
        present=0
        if (( index == 0 )); then
            present=1
        elif [[ -e "$path" || -L "$path" ]]; then
            durable_copy_upgrade_path "$path" "$saved" || return 1
            present=1
        fi
        printf '%s\t%s\n' "$present" "$path" || return 1
    done
}

sync_live_upgrade_paths() {
    local path
    for path in "${upgrade_paths[@]}" "$state_dir/runtime.sqlite3-wal"; do
        if [[ -f "$path" && ! -L "$path" ]]; then sync -- "$path" || return 1; fi
        sync -- "$(dirname -- "$path")" || return 1
    done
}

restore_upgrade_backup() {
    local path saved present prior restored index=0 database="$state_dir/runtime.sqlite3"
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
            durable_copy_upgrade_path "$saved" "$path" || return 1
            if [[ -L "$saved" ]]; then
                [[ -L "$path" ]] || return 1
                prior="$(readlink -- "$saved")" || return 1
                restored="$(readlink -- "$path")" || return 1
            else
                cmp -s -- "$saved" "$path" || return 1
                prior="$(stat -c '%u:%g:%a' -- "$saved")" || return 1
                restored="$(stat -c '%u:%g:%a' -- "$path")" || return 1
            fi
            [[ "$prior" == "$restored" ]] || return 1
        else
            durable_remove "$path" || return 1
            [[ ! -e "$path" && ! -L "$path" ]] || return 1
        fi
        index=$(( index + 1 ))
    done <"$upgrade_backup/paths"
}

start_rollback_locked() {
    publish_upgrade_gate "$1" || return 1
    durable_remove "$upgrade_degraded"
}

publish_degraded_rollback_locked() {
    # Keep the catalog read-only before making the general upgrade fence removable.
    durable_write 0644 "$upgrade_degraded" : || return 1
    write_handoff_locked rollback_degraded "$1"
}

degraded_rollback() {
    systemctl stop paperplanes-server.service paperplanes-node.socket paperplanes-node.service || return 1
    acquire_node_lock || return 1
    with_handoff_lock publish_degraded_rollback_locked "$1" || return 1
    release_node_lock || return 1
    with_handoff_lock release_upgrade_gate_locked rollback_degraded || return 1
    echo "Live upgrade rollback is degraded. Sandboxes were preserved and the API catalog is read-only." >&2
    echo "After correcting the node failure, rerun the installer with --recover. Backup kept at $upgrade_backup." >&2
    systemctl start --no-block paperplanes-server.service || return 1
    upgrade_journal "rollback degraded; catalog read-only; backup retained" || :
    local deadline=$(( SECONDS + ${health_timeout:-30} ))
    while (( SECONDS < deadline )); do
        if curl -sS --max-time 2 http://127.0.0.1:8080/healthz |
            jq -e '.status == "upgrade_recovery_degraded"' >/dev/null; then
            return 0
        fi
        sleep 1
    done
    return 1
}

rollback_live_upgrade() {
    local record state='' boot status
    if record="$(with_handoff_lock begin_rollback_locked)"; then
        upgrade_journal "rollback requested" || :
    else
        status=$?
        if (( status == 2 )); then return 0; fi
        return "$status"
    fi
    boot="$(current_boot_id)" || return 1
    if [[ -n "$record" ]] || (( live_upgrade_swap_started )); then
        systemctl stop paperplanes-server.service || return 1
        systemctl stop paperplanes-node.socket paperplanes-node.service || return 1
        acquire_node_lock || return 1
        if (( live_upgrade_swap_started )); then restore_upgrade_backup || return 1; fi
        if [[ "$live_upgrade_boot_id" == "$boot" ]]; then
            [[ -n "$live_upgrade_survivors" ]] || return 1
            state=rollback_pending
        else
            # A reboot ended every prior VM. Only the restored binary and
            # database may now perform cold startup, with API traffic fenced.
            state=cold_rollback
            live_upgrade_survivors='{}'
        fi
        with_handoff_lock start_rollback_locked "$state" || return 1
        if [[ "$state" == cold_rollback ]]; then live_upgrade_survivors=; fi
    fi
    release_node_lock || return 1
    if ! systemctl start --no-block paperplanes-node.socket paperplanes-node.service paperplanes-server.service; then
        [[ -n "$state" ]] && degraded_rollback "$state"
        return
    fi
    if [[ "$state" == rollback_pending ]]; then
        if ! health_ok rollback_pending; then
            degraded_rollback "$state"
            return
        fi
        with_handoff_lock write_handoff_locked rolled_back rollback_pending || return 1
        state=rolled_back
    else
        if ! health_ok; then
            [[ -n "$state" ]] && degraded_rollback "$state"
            return
        fi
    fi
    with_handoff_lock release_upgrade_gate_locked "$state" || return 1
    upgrade_journal "rollback verified" || :
}

read_recovery_handoff_locked() {
    local path record
    for path in "$handoff" "$data/node/upgrade-handoff.completed.json"; do
        if [[ ! -e "$path" && ! -L "$path" ]]; then continue; fi
        [[ -f "$path" && ! -L "$path" ]] || return 1
        record="$(jq -sc --arg op "$live_upgrade_operation_id" '
            if length != 1 or (.[0] | type != "object") then error("invalid upgrade handoff")
            else .[0] | select(.operation_id == $op) |
                if .version == 4 then . else error("unknown upgrade handoff version") end
            end
        ' "$path")" || return 1
        if [[ -n "$record" ]]; then
            printf '%s\n' "$record"
            return
        fi
    done
    return 0
}

begin_rollback_locked() {
    local record phase
    record="$(read_recovery_handoff_locked)" || return 1
    if [[ -n "$record" ]]; then
        phase="$(jq -er .state <<<"$record")" || return 1
        case "$phase" in
            committed|rolled_back|cold_rollback)
                if [[ ! -e "$upgrade_gate" && ! -L "$upgrade_gate" ]]; then return 2; fi
                ;;
            pending|rollback_pending|rollback_degraded) ;;
            *) return 1 ;;
        esac
    fi
    if (( live_upgrade_swap_started )); then create_upgrade_gate_locked || return 1; fi
    printf '%s' "$record"
}

remove_upgrade_backup() {
    local retired
    prune_stale_private_directories "$data/node" .upgrade-backup
    retired="$(mktemp -d -- "$data/node/.upgrade-backup.XXXXXX")" || return 1
    if ! mv -fT -- "$upgrade_backup" "$retired"; then
        rmdir -- "$retired"
        return 1
    fi
    # Keep the recovery directory intact until its removal is durable.
    sync -- "$data/node" || return 1
    rm -rf -- "$retired"
}

recover_interrupted_upgrade() {
    if [[ ! -d "$upgrade_backup" && ! -e "$upgrade_gate" ]]; then
        echo "No interrupted live upgrade to recover."
        return 0
    fi
    local record="$upgrade_backup/transaction.json" saved_handoff phase boot
    if [[ ! -f "$record" ]]; then
        if [[ ! -e "$upgrade_gate" && ! -e "$upgrade_backup/swap-ready" && ! -e "$upgrade_backup/paths" ]]; then
            # The transaction intent is written before the first service stop.
            remove_upgrade_backup
            return
        fi
        echo "The live-upgrade recovery record is missing. Backup retained at $upgrade_backup." >&2
        return 1
    fi
    local uuid='^(?!00000000-0000-0000-0000-000000000000$)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
    if ! live_upgrade_operation_id="$(jq -ers --arg uuid "$uuid" 'select(length == 1) | .[0].operation_id | strings | select(test($uuid))' "$record")" ||
       ! live_upgrade_boot_id="$(jq -ers --arg uuid "$uuid" 'select(length == 1) | .[0].boot_id | strings | select(test($uuid))' "$record")"; then
        echo "The live-upgrade recovery record has an invalid operation or boot ID. Backup retained at $upgrade_backup." >&2
        return 1
    fi
    boot="$(current_boot_id | jq -eR --arg uuid "$uuid" 'select(test($uuid))' -r)" || return 1
    saved_handoff="$(with_handoff_lock read_recovery_handoff_locked)" || return 1
    if [[ -n "$saved_handoff" ]]; then
        phase="$(jq -er .state <<<"$saved_handoff")" || return 1
        case "$phase" in
            pending|rollback_pending|committed|rolled_back)
                if ! jq -e --arg boot "$live_upgrade_boot_id" '.boot_id == $boot' <<<"$saved_handoff" >/dev/null; then
                    echo "The live-upgrade recovery record disagrees with the handoff boot ID. Backup retained at $upgrade_backup." >&2
                    return 1
                fi
                ;;
        esac
        if [[ "$live_upgrade_boot_id" == "$boot" ]]; then
            live_upgrade_survivors="$(jq -cer --arg uuid "$uuid" --arg boot "$boot" '
                def valid_uuid: if type == "string" then test($uuid) else false end;
                select(.boot_id == $boot) | .survivors
                | select(type == "array" and all(.[];
                    (.sandbox_id | valid_uuid) and (.instance_id | valid_uuid)
                ))
                | select(length == (map(.sandbox_id) | unique | length)
                    and length == (map(.instance_id) | unique | length))
                | map({key: .sandbox_id, value: .instance_id}) | from_entries
            ' <<<"$saved_handoff")" || return 1
        fi
    fi
    if [[ -f "$upgrade_backup/swap-ready" ]]; then
        if [[ -z "$saved_handoff" ]]; then
            echo "The live-upgrade survivor record is missing. Backup retained at $upgrade_backup." >&2
            return 1
        fi
        live_upgrade_swap_started=1
    fi
    if ! rollback_live_upgrade; then
        echo "Live upgrade recovery failed. Backup kept at $upgrade_backup." >&2
        return 1
    fi
    if [[ -e "$upgrade_degraded" ]]; then
        echo "The node is still degraded: survivors could not be reattached. Backup kept at $upgrade_backup. Fix the node and run --recover again." >&2
        return 3
    fi
    remove_upgrade_backup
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
            if [[ ! -e "$upgrade_degraded" ]]; then remove_upgrade_backup || status=1; fi
            if (( status == 0 )); then status=1; fi
        fi
    elif (( upgrade_backup_created )); then
        remove_upgrade_backup || status=1
    fi
    if [[ -n "$staged_rootfs" ]]; then rm -f -- "$staged_rootfs"; fi
    rm -rf -- "$work"
    exit "$status"
}

rootfs_base_stamp() {
    local image=$1 stamp
    [[ -f "$image" && ! -L "$image" ]] || return 1
    # Change time catches timestamp restoration and ownership or mode changes.
    stamp="$(stat -c '%u:%a:%d:%i:%s:%y:%z' -- "$image")" || return 1
    [[ "$stamp" == 0:444:* ]] || return 1
    printf '%s\n' "$stamp"
}

verify_rootfs_base() (
    local image=$1 expected=$2 while_serving=${3:-} stamp same fd opened digest
    stamp="$(rootfs_base_stamp "$image")" || return 1
    same="$(stat -c '%u:%a:%d:%i:%s:%y' -- "$image")" || return 1
    exec {fd}<"$image" || return 1
    opened="/proc/$BASHPID/fd/$fd"
    [[ "$(stat -Lc '%u:%a:%d:%i:%s:%y' -- "$opened")" == "$same" ]] || return 1
    digest="$(sha256sum <&"$fd")" || return 1
    [[ "${digest%% *}" == "$expected" ]] || return 1
    if [[ "$(rootfs_base_stamp "$image")" != "$stamp" ]]; then
        # A running node links the image into each new sandbox, which changes only the
        # change time. The old stamp is returned, so the image is hashed once more after
        # the node has stopped.
        [[ -n "$while_serving" && "$(stat -c '%u:%a:%d:%i:%s:%y' -- "$image")" == "$same" ]] || return 1
    fi
    printf '%s\n' "$stamp"
)

validate_rootfs_base() {
    local image=$1 expected=$2 verified_stamp=$3
    # Jailing a VM can change the link count and ctime without changing its contents.
    if [[ -z "$verified_stamp" || "$(rootfs_base_stamp "$image")" != "$verified_stamp" ]]; then
        verify_rootfs_base "$image" "$expected" >/dev/null
    fi
}

prepare_live_upgrade_swap() {
    verify_standalone_service
    live_upgrade_survivors="$(node_survivors)"
    check_upgrade_catalog
    mkdir -m 0700 -- "$upgrade_backup"
    upgrade_backup_created=1
    live_upgrade_operation_id="$(cat /proc/sys/kernel/random/uuid)"
    live_upgrade_boot_id="$(current_boot_id)"
    # shellcheck disable=SC2016
    durable_write 0600 "$upgrade_backup/transaction.json" \
        jq -n --arg op "$live_upgrade_operation_id" --arg boot "$live_upgrade_boot_id" \
        '{operation_id: $op, boot_id: $boot}'
    sync -- "$data/node"
    upgrade_journal "started upgrade $live_upgrade_operation_id"
    live_upgrade_recovery=1
    systemctl stop paperplanes-server.service
    live_upgrade_survivors="$(node_survivors)"
    snapshot_database
    verify_live_compat "$live_upgrade_survivors"
    with_handoff_lock publish_upgrade_gate pending
    durable_write 0600 "$upgrade_backup/paths" write_backup_paths
    upgrade_journal "quiesced upgrade $live_upgrade_operation_id"
    systemctl stop paperplanes-node.socket paperplanes-node.service
    acquire_node_lock
    durable_write 0600 "$upgrade_backup/swap-ready" :
    live_upgrade_swap_started=1
}

commit_live_upgrade() {
    if ! health_ok pending; then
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
    health_ok committed
    trap '' INT TERM HUP
    live_upgrade_recovery=0
    if ! with_handoff_lock release_upgrade_gate_locked committed; then
        live_upgrade_recovery=1
        return 1
    fi
    upgrade_journal "live upgrade committed" || :
}
