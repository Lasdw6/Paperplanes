"""Exercise the installer transaction with a running process and mocked service endpoints."""

import json
import os
import shutil
import sqlite3
import subprocess
import tempfile
import unittest
from contextlib import closing
from pathlib import Path
from time import time
from uuid import uuid4


@unittest.skipUnless(shutil.which("jq"), "installer requires jq")
class LiveUpgradeIntegration(unittest.TestCase):
    helpers = Path(__file__).resolve().with_name("live_upgrade_helpers.sh")

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = root = Path(temporary.name)
        self.sandbox = uuid4()
        self.instance = uuid4()
        for folder in ["data/node", "data/server", "data/assets", "work"]:
            (root / folder).mkdir(parents=True)
        self.database = root / "data/server/runtime.sqlite3"
        with closing(sqlite3.connect(self.database)) as db, db:
            db.executescript("""
                PRAGMA user_version = 9;
                CREATE TABLE sandboxes (
                    id BLOB, account_id TEXT, ready INTEGER, reclaiming INTEGER,
                    unpublished_since_ms INTEGER, deleted INTEGER, dead INTEGER
                );
            """)
            db.execute("INSERT INTO sandboxes VALUES (?, 'local', 1, 0, NULL, 0, 0)", (self.sandbox.bytes,))
        (root / "binary").write_bytes(b"old binary")
        (root / "binary").chmod(0o751)
        (root / "data/assets/agent-rootfs.ext4").symlink_to("old-rootfs")
        (root / "data/assets/upgrade-compat.json").write_text("old compatibility")
        self.counter = subprocess.Popen([
            "bash", "-ec", '''
tick() { date +%s%N > "$1.next"; mv -f "$1.next" "$1"; }
tick "$1"
printf 'ready\n'
while :; do sleep .03; tick "$1"; done
''',
            "_", root / "counter",
        ], stdout=subprocess.PIPE, text=True)
        self.addCleanup(self.stop_counter)
        self.assertEqual(self.counter.stdout.readline(), "ready\n")

    def stop_counter(self):
        self.counter.terminate()
        self.counter.wait(timeout=5)
        self.counter.stdout.close()

    def run_transaction(self, failure="", expected=0, interrupted=False, reboot=False, departed=None, degraded=False):
        script = r'''
source "$HELPERS"
data="$ROOT/data"
state_dir="$data/server"
handoff="$data/node/upgrade-handoff.json"
upgrade_gate="$state_dir/.paperplanes-upgrade"
upgrade_degraded="$state_dir/.paperplanes-upgrade-degraded"
upgrade_backup="$data/node/upgrade-backup"
work="$ROOT/work"
staged_rootfs=
live_upgrade_operation_id=
live_upgrade_boot_id=
live_upgrade_survivors=
live_upgrade_recovery=0
live_upgrade_swap_started=0
upgrade_backup_created=0
health_timeout=2
staging_path() {
    local path="$1"
    if [[ "$path" == /proc/self/fd/*/payload ]]; then
        printf '%s/payload\n' "$(readlink -- "${path%/payload}")"
    else
        printf '%s\n' "$path"
    fi
}
sync() {
    command sync "$@" || return 1
    shift
    local path
    for path; do printf 'sync %s\n' "$(staging_path "$path")"; done >> "$ROOT/durability"
}
mv() {
    command mv "$@" || return 1
    if [[ "$1" == -fT ]]; then
        printf 'rename %s %s\n' "$(staging_path "$3")" "$4" >> "$ROOT/durability"
    fi
}
eval "$(declare -f upgrade_journal | sed '1s/upgrade_journal/original_upgrade_journal/')"
upgrade_journal() {
    case "$FAILURE:$*" in
        'journal_commit:live upgrade committed'|'journal_rollback:rollback verified')
            return 1 ;;
        'recover_unattach_journal:rollback degraded;'*)
            # In a degraded recovery, the server must already be starting.
            grep -qx 'start --no-block paperplanes-server.service' "$ROOT/services" || return 2
            touch "$ROOT/degraded-journal-attempted"
            return 1 ;;
    esac
    original_upgrade_journal "$@"
}
upgrade_paths=("$state_dir/runtime.sqlite3" "$ROOT/binary" "$data/assets/agent-rootfs.ext4"
  "$data/assets/upgrade-compat.json" "$data/release" "$ROOT/new-rootfs")
acquire_node_lock() { :; }
release_node_lock() { :; }
verify_live_compat() { :; }
verify_standalone_service() {
    [[ "$FAILURE" != hosted ]] || return 2
}
curl() {
    if [[ -e "$upgrade_degraded" ]]; then
        printf '{"status":"upgrade_recovery_degraded"}'
    elif [[ "$FAILURE" == unattach || "$FAILURE" == recover_unattach* ]]; then
        return 1
    else
        printf '{"status":"ok"}'
    fi
}
node_survivors() {
    [[ "$FAILURE" != inventory ]] || return 1
    [[ -z "$RECOVERY_BOOT" ]] || return 1
    if [[ "$FAILURE" == unknown_before ]] ||
       { [[ "$FAILURE" == unknown_after_stop && -f "$ROOT/services" ]] &&
         grep -q '^stop paperplanes-server.service$' "$ROOT/services"; }; then
        jq -c --arg id "$UNKNOWN_ID" '. + {($id): $id}' <<<"$SURVIVORS"
    elif [[ -f "$ROOT/departed" ]]; then
        jq -c --arg id "$DEPARTED_ID" 'del(.[$id])' <<<"$SURVIVORS"
    else
        printf '%s\n' "$SURVIVORS"
    fi
}
if [[ -n "$RECOVERY_BOOT" ]]; then
    current_boot_id() { printf '%s\n' "$RECOVERY_BOOT"; }
fi
systemctl() {
    printf '%s\n' "$*" >> "$ROOT/services"
    printf 'service %s\n' "$*" >> "$ROOT/durability"
    case "$1" in
        stop)
            if [[ "$FAILURE" == quiesce ]]; then return 7; fi ;;
        start)
            if [[ -f "$handoff" ]] && jq -e '.state == "pending" or .state == "rollback_pending"' "$handoff" >/dev/null &&
               [[ "$FAILURE" != missing_ack || "$(cat "$ROOT/binary")" == 'old binary' ]]; then
                local departed=''
                if [[ -f "$ROOT/departed" ]]; then departed="$DEPARTED_ID"; fi
                durable_write 0600 "$handoff" jq --arg gone "$departed" \
                    '.acknowledged_survivors = [.survivors[].sandbox_id | select(. != $gone)]' "$handoff"
            fi ;;
    esac
}
if [[ "$FAILURE" == recover || "$FAILURE" == recover_unattach* ]]; then
    recover_interrupted_upgrade || exit $?
    exit 0
fi
trap finish_install EXIT
trap 'exit 143' TERM
if [[ "$FAILURE" == gate_order ]]; then
    eval "$(declare -f create_upgrade_gate_locked | sed '1s/create_upgrade_gate_locked/original_create_gate/')"
    create_upgrade_gate_locked() {
        verify_handoff_state "$handoff" pending || return 12
        touch "$ROOT/handoff-before-fence"
        original_create_gate
    }
fi
if [[ "$FAILURE" == kill_before_gate ]]; then
    create_upgrade_gate_locked() {
        kill -KILL "$$"
        return 98
    }
fi
if [[ "$FAILURE" == postgate || "$FAILURE" == late_term || "$FAILURE" == exit_after_release ]]; then
    eval "$(declare -f verify_release_state | sed '1s/verify_release_state/original_verify_state/')"
    verify_release_state() {
        if [[ "$1" == committed && ! -e "$upgrade_gate" ]]; then
            touch "$ROOT/reverified-after-unfencing"
            python3 - "$state_dir/runtime.sqlite3" <<'PY'
import sqlite3, sys
with sqlite3.connect(sys.argv[1]) as db:
    db.execute("INSERT INTO candidate_migration VALUES (123)")
PY
            if [[ "$FAILURE" == late_term ]]; then kill -TERM "$$"; fi
            if [[ "$FAILURE" == postgate ]]; then return 19; fi
        fi
        original_verify_state "$@"
    }
fi
prepare_live_upgrade_swap
durable_write 0755 "$ROOT/binary" printf 'candidate binary'
ln -sfnT candidate-rootfs "$data/assets/agent-rootfs.ext4"
sync -- "$data/assets"
durable_write 0644 "$data/assets/upgrade-compat.json" printf 'candidate compat'
durable_write 0644 "$data/release" :
durable_write 0444 "$ROOT/new-rootfs" :
python3 - "$state_dir/runtime.sqlite3" <<'PY'
import sqlite3, sys
with sqlite3.connect(sys.argv[1]) as db:
    db.execute("PRAGMA user_version=45")
    db.execute("CREATE TABLE candidate_migration (id INTEGER)")
PY
case "$FAILURE" in
    explicit_exit) exit 17 ;;
    term) kill -TERM "$$" ;;
    kill) kill -KILL "$$" ;;
    injection|departed_rollback|journal_rollback) export PAPERPLANES_TEST_FAIL_LIVE_UPGRADE=after-health ;;
esac
if [[ -n "$DEPARTED_ID" ]]; then
    sleep 60 &
    departing=$!
    kill -KILL "$departing"
    wait "$departing" 2>/dev/null || :
    touch "$ROOT/departed"
fi
systemctl start paperplanes-node.service paperplanes-server.service
commit_live_upgrade
if [[ "$FAILURE" == committed_kill ]]; then kill -KILL "$$"; fi
if [[ "$FAILURE" == exit_after_release ]]; then
    live_upgrade_recovery=1
    exit 143
fi
'''
        survivors = {str(self.sandbox): str(self.instance)}
        if departed and departed != self.sandbox:
            survivors[str(departed)] = str(uuid4())
            with closing(sqlite3.connect(self.database)) as db, db:
                db.execute("INSERT INTO sandboxes VALUES (?, 'local', 1, 0, NULL, 0, 0)", (departed.bytes,))
        result = subprocess.run(
            ["bash", "-euo", "pipefail", "-c", script], capture_output=True, text=True, timeout=15,
            env={**os.environ, "ROOT": str(self.root), "HELPERS": str(self.helpers), "FAILURE": failure,
                 "RECOVERY_BOOT": str(uuid4()) if reboot else "",
                 "SURVIVORS": json.dumps(survivors, sort_keys=True),
                 "UNKNOWN_ID": str(uuid4()), "DEPARTED_ID": str(departed) if departed else ""},
        )
        self.assertEqual(result.returncode, expected, result.stderr)
        self.assertIsNone(self.counter.poll())
        self.assertTrue((self.root / "counter").read_text().strip())
        if not interrupted:
            self.assertFalse((self.database.parent / ".paperplanes-upgrade").exists())
            self.assertEqual((self.root / "data/node/upgrade-backup").exists(), degraded)
            self.assertEqual((self.database.parent / ".paperplanes-upgrade-degraded").exists(), degraded)
        return result

    def test_replaces_invalid_existing_upgrade_gates(self):
        gate = self.database.parent / ".paperplanes-upgrade"
        outside = self.root / "outside"
        outside.write_text("outside")
        script = r"""
source "$1"
upgrade_gate="$2"
state_dir="$(dirname -- "$upgrade_gate")"
sync() {
    # Reject opening an unexpected entry even on hosts where sync would fail fast.
    local option="$1" path
    shift
    for path; do
        [[ ! -L "$path" && ( -f "$path" || "$path" == "$state_dir" ) ]] || return 91
    done
    command sync "$option" "$@"
}
create_upgrade_gate_locked
"""
        for entry in ("fifo", "device symlink", "directory"):
            with self.subTest(entry=entry):
                if entry == "fifo":
                    os.mkfifo(gate)
                elif entry == "device symlink":
                    gate.symlink_to("/dev/null")
                else:
                    gate.mkdir()
                    (gate / "outside").symlink_to(outside)
                result = subprocess.run(
                    ["bash", "-eu", "-c", script, "bash", self.helpers, gate],
                    check=False, capture_output=True, timeout=5,
                )
                try:
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertFalse(gate.is_symlink())
                    self.assertTrue(gate.is_file())
                    self.assertEqual(gate.read_bytes(), b"")
                    self.assertEqual(gate.stat().st_mode & 0o777, 0o600)
                    self.assertEqual(outside.read_text(), "outside")
                finally:
                    if gate.is_dir():
                        shutil.rmtree(gate)
                    else:
                        gate.unlink(missing_ok=True)

    @unittest.skipUnless(os.name == "posix" and os.geteuid() == 0, "prunes root-owned directories")
    def test_removing_backup_prunes_only_stale_private_retired_backups(self):
        node_dir = self.root / "data/node"
        old = time() - 600
        stale = node_dir / ".upgrade-backup.stale"
        fresh = node_dir / ".upgrade-backup.fresh"
        public = node_dir / ".upgrade-backup.public"
        link = node_dir / ".upgrade-backup.link"
        unrelated = node_dir / "unrelated"
        backup = node_dir / "upgrade-backup"
        for item in (stale, fresh, public, unrelated, backup):
            item.mkdir(mode=0o700)
            (item / "content").write_text("fixture")
            if item != fresh:
                os.utime(item, (old, old))
        public.chmod(0o755)
        link.symlink_to(unrelated, target_is_directory=True)
        script = 'source "$1"; data="$2"; upgrade_backup="$data/node/upgrade-backup"; remove_upgrade_backup'
        subprocess.run(
            ["bash", "-eu", "-c", script, "bash", self.helpers, node_dir.parent], check=True,
        )
        self.assertFalse(backup.exists())
        self.assertFalse(stale.exists())
        for kept in (fresh, public, link, unrelated):
            with self.subTest(kept=kept.name):
                self.assertEqual((kept / "content").read_text(), "fixture")
        self.assertTrue(link.is_symlink())

    def durable_publications(self, path, symlink=False):
        events = (self.root / "durability").read_text().splitlines()
        published = []
        for index, event in enumerate(events):
            if event.startswith("rename ") and event.endswith(f" {path}"):
                temporary = Path(event.removeprefix("rename ").removesuffix(f" {path}"))
                self.assertEqual(temporary.parent.parent, path.parent)
                if not symlink:
                    self.assertEqual(events[index - 1], f"sync {temporary}")
                self.assertEqual(events[index + 1], f"sync {path.parent}")
                published.append(index + 1)
        self.assertTrue(published, f"{path} was never published")
        return published

    def test_live_upgrade_flushes_markers_and_backups_before_swapping(self):
        self.run_transaction()
        backup = self.root / "data/node/upgrade-backup"
        handoff = self.root / "data/node/upgrade-handoff.json"
        gate = self.database.parent / ".paperplanes-upgrade"
        events = (self.root / "durability").read_text().splitlines()
        intent, = self.durable_publications(backup / "transaction.json")
        server_stop = events.index("service stop paperplanes-server.service")
        self.assertIn(f"sync {backup.parent}", events[intent + 1:server_stop])
        pending, _, committed = self.durable_publications(handoff)
        self.assertLess(pending, self.durable_publications(gate)[0])
        paths, = self.durable_publications(backup / "paths")
        for index in (0, 1, 2, 3):
            saved, = self.durable_publications(backup / str(index), symlink=index == 2)
            self.assertLess(saved, paths)
        ready, = self.durable_publications(backup / "swap-ready")
        candidate, = self.durable_publications(self.root / "binary")
        self.assertLess(paths, ready)
        self.assertLess(ready, candidate)
        self.assertLess(candidate, committed)

    def test_rollback_flushes_restored_files_before_acknowledgement(self):
        self.run_transaction("injection", 2)
        handoff = self.root / "data/node/upgrade-handoff.json"
        _, _, rollback_pending, _, rolled_back = self.durable_publications(handoff)
        for path, symlink in [
            (self.root / "binary", False),
            (self.root / "data/assets/upgrade-compat.json", False),
            (self.root / "data/assets/agent-rootfs.ext4", True),
            (self.database, False),
        ]:
            self.assertLess(self.durable_publications(path, symlink)[-1], rollback_pending)
        self.assertLess(rollback_pending, rolled_back)
        self.assert_prior_restored()

    def assert_prior_restored(self):
        self.assertEqual((self.root / "binary").read_bytes(), b"old binary")
        self.assertEqual((self.root / "binary").stat().st_mode & 0o777, 0o751)
        self.assertEqual(os.readlink(self.root / "data/assets/agent-rootfs.ext4"), "old-rootfs")
        self.assertEqual((self.root / "data/assets/upgrade-compat.json").read_text(), "old compatibility")
        self.assertFalse((self.root / "data/release").exists())
        self.assertFalse((self.root / "new-rootfs").exists())
        with closing(sqlite3.connect(self.database)) as db:
            self.assertEqual(db.execute("PRAGMA quick_check").fetchall(), [("ok",)])
            self.assertEqual(db.execute("PRAGMA user_version").fetchone(), (9,))
            self.assertEqual(db.execute("SELECT id FROM sandboxes").fetchall(), [(self.sandbox.bytes,)])
            self.assertIsNone(db.execute("SELECT name FROM sqlite_master WHERE name='candidate_migration'").fetchone())

    def test_quiesce_failure_restarts_the_existing_services(self):
        self.run_transaction("quiesce", 7)
        self.assertIn("start --no-block", (self.root / "services").read_text())
        self.assert_prior_restored()

    def test_unreadable_inventory_does_not_stop_node(self):
        self.run_transaction("inventory", 1)
        self.assertFalse((self.root / "services").exists())
        self.assert_prior_restored()

    def test_unknown_vm_is_refused_before_stopping_services(self):
        self.run_transaction("unknown_before", 1)
        self.assertFalse((self.root / "services").exists())
        self.assertFalse((self.root / "data/node/upgrade-handoff.json").exists())
        self.assert_prior_restored()

    def test_create_racing_api_shutdown_is_refused_before_publishing_the_handoff(self):
        self.run_transaction("unknown_after_stop", 1)
        services = (self.root / "services").read_text()
        self.assertIn("stop paperplanes-server.service", services)
        self.assertIn("start --no-block", services)
        self.assertNotIn("stop paperplanes-node", services)
        self.assertFalse((self.root / "data/node/upgrade-handoff.json").exists())
        self.assert_prior_restored()

    def test_hosted_service_is_rejected_before_the_recovery_fence_or_quiesce(self):
        self.run_transaction("hosted", 2)
        self.assertFalse((self.root / "services").exists())
        self.assertFalse((self.root / "data/node/upgrade-handoff.json").exists())
        self.assert_prior_restored()

    def test_explicit_exit_restores_every_mutation(self):
        self.run_transaction("explicit_exit", 17)
        self.assert_prior_restored()

    def test_sigterm_restores_every_mutation(self):
        self.run_transaction("term", 143)
        self.assert_prior_restored()

    def test_recover_retries_a_swap_interrupted_by_sigkill(self):
        self.run_transaction("kill", -9, interrupted=True)
        self.assertTrue((self.database.parent / ".paperplanes-upgrade").exists())
        self.assertTrue((self.root / "data/node/upgrade-backup/swap-ready").exists())
        self.run_transaction("recover")
        self.assert_prior_restored()
        self.run_transaction("recover")

    def test_recover_after_reboot_restores_state_without_a_live_cohort(self):
        self.run_transaction("kill", -9, interrupted=True)
        self.run_transaction("recover", reboot=True)
        self.assert_prior_restored()
        handoff = json.loads((self.root / "data/node/upgrade-handoff.json").read_text())
        self.assertEqual(handoff["state"], "cold_rollback")
        self.assertEqual(handoff["survivors"], [])

    def test_recover_rejects_invalid_transaction_ids_before_stopping_or_restoring(self):
        self.run_transaction("kill", -9, interrupted=True)
        backup = self.root / "data/node/upgrade-backup"
        transaction = backup / "transaction.json"
        original = json.loads(transaction.read_text())
        handoff = self.root / "data/node/upgrade-handoff.json"
        prior_handoff = handoff.read_bytes()
        services = self.root / "services"
        prior_services = services.read_bytes()
        for field in ("boot_id", "operation_id"):
            for invalid in (None, "bad-id", "-" * 36, "00000000-0000-0000-0000-000000000000", str(uuid4())):
                with self.subTest(field=field, invalid=invalid):
                    record = dict(original)
                    if invalid is None:
                        del record[field]
                    else:
                        record[field] = invalid
                    transaction.write_text(json.dumps(record))
                    result = self.run_transaction("recover", 1, interrupted=True)
                    self.assertIn("Backup retained", result.stderr)
                    self.assertEqual(services.read_bytes(), prior_services)
                    self.assertEqual(handoff.read_bytes(), prior_handoff)
                    self.assertEqual((self.root / "binary").read_bytes(), b"candidate binary")
                    self.assertTrue((self.database.parent / ".paperplanes-upgrade").exists())
                    self.assertTrue((backup / "swap-ready").exists())

        transaction.write_text(json.dumps(original))
        self.run_transaction("recover")
        self.assert_prior_restored()

    def test_impossible_reattach_leaves_the_restored_catalog_open_read_only(self):
        result = self.run_transaction("unattach", 1, degraded=True)
        self.assertIn("API catalog is read-only", result.stderr)
        self.assert_prior_restored()
        handoff = json.loads((self.root / "data/node/upgrade-handoff.json").read_text())
        self.assertEqual(handoff["state"], "rollback_degraded")
        self.assertEqual(handoff["survivors"][0]["sandbox_id"], str(self.sandbox))

    def test_commit_succeeds_when_the_final_journal_write_fails(self):
        self.run_transaction("journal_commit")
        self.assertEqual((self.root / "binary").read_bytes(), b"candidate binary")

    def test_rollback_finishes_when_the_final_journal_write_fails(self):
        self.run_transaction("journal_rollback", 2)
        self.assert_prior_restored()

    def test_degraded_recovery_starts_read_only_server_when_journal_write_fails(self):
        self.run_transaction("kill", -9, interrupted=True)
        self.run_transaction("recover_unattach_journal", 3, degraded=True)
        self.assertTrue((self.root / "degraded-journal-attempted").exists())

    def test_recover_reaches_degraded_state_and_can_retry_reattachment(self):
        self.run_transaction("kill", -9, interrupted=True)
        self.run_transaction("recover_unattach", 3, degraded=True)
        self.assert_prior_restored()
        self.run_transaction("recover")
        self.assert_prior_restored()
        handoff = json.loads((self.root / "data/node/upgrade-handoff.json").read_text())
        self.assertEqual(handoff["state"], "rolled_back")

    def test_recover_can_resume_if_the_installer_died_before_creating_the_fence(self):
        self.run_transaction("kill_before_gate", -9, interrupted=True)
        self.assertFalse((self.database.parent / ".paperplanes-upgrade").exists())
        self.assertFalse((self.root / "data/node/upgrade-backup/swap-ready").exists())
        self.assertEqual((self.root / "binary").read_bytes(), b"old binary")
        self.run_transaction("recover")
        self.assert_prior_restored()

    def test_recovery_does_not_undo_a_commit_after_traffic_reopens(self):
        self.run_transaction("committed_kill", -9, interrupted=True)
        self.assertFalse((self.database.parent / ".paperplanes-upgrade").exists())
        self.assertTrue((self.root / "data/node/upgrade-backup/swap-ready").exists())
        handoff = self.root / "data/node/upgrade-handoff.json"
        handoff.rename(handoff.with_name("upgrade-handoff.completed.json"))
        self.run_transaction("recover")
        self.assertEqual((self.root / "binary").read_bytes(), b"candidate binary")
        with closing(sqlite3.connect(self.database)) as db:
            self.assertEqual(db.execute("PRAGMA user_version").fetchone(), (45,))

    def test_publishes_the_survivor_handoff_before_fencing(self):
        self.run_transaction("gate_order")
        self.assertTrue((self.root / "handoff-before-fence").exists())

    def test_commit_reverifies_the_handoff_after_unfencing(self):
        self.run_transaction("postgate", 1)
        self.assertTrue((self.root / "reverified-after-unfencing").exists())
        self.assert_installed_writes_preserved()

    def assert_installed_writes_preserved(self):
        self.assertEqual((self.root / "binary").read_bytes(), b"candidate binary")
        with closing(sqlite3.connect(self.database)) as db:
            self.assertEqual(db.execute("SELECT id FROM candidate_migration").fetchall(), [(123,)])

    def test_sigterm_after_gate_release_preserves_the_running_candidate_and_api_writes(self):
        self.run_transaction("late_term")
        self.assertTrue((self.root / "reverified-after-unfencing").exists())
        self.assert_installed_writes_preserved()

    def test_exit_recovery_guard_preserves_the_running_candidate_with_rollback_armed(self):
        self.run_transaction("exit_after_release", 143)
        self.assert_installed_writes_preserved()

    def assert_departed_sandbox(self, departed, state, version, attached):
        handoff = json.loads((self.root / "data/node/upgrade-handoff.json").read_text())
        self.assertEqual(handoff["state"], state)
        self.assertEqual(handoff["acknowledged_survivors"], [str(id) for id in attached])
        self.assertIn(str(departed), [row["sandbox_id"] for row in handoff["survivors"]])
        with closing(sqlite3.connect(self.database)) as db:
            self.assertEqual(db.execute("PRAGMA user_version").fetchone(), (version,))
            self.assertEqual(dict(db.execute("SELECT id, dead FROM sandboxes")),
                             {departed.bytes: 1, **{id.bytes: 0 for id in attached}})

    def test_killed_survivor_is_marked_dead_before_forward_upgrade_reopens_traffic(self):
        departed = uuid4()
        self.run_transaction("departed_forward", departed=departed)
        self.assert_departed_sandbox(departed, "committed", 45, [self.sandbox])

    def test_killed_survivor_is_marked_dead_in_the_restored_sqlite_before_rollback_reopens(self):
        departed = uuid4()
        self.run_transaction("departed_rollback", 2, departed=departed)
        self.assertEqual((self.root / "binary").read_bytes(), b"old binary")
        self.assert_departed_sandbox(departed, "rolled_back", 9, [self.sandbox])

    def test_all_survivors_can_depart_without_wedging_the_api(self):
        self.run_transaction("departed_forward", departed=self.sandbox)
        self.assert_departed_sandbox(self.sandbox, "committed", 45, [])

    def test_health_without_acknowledgement_cannot_commit(self):
        self.run_transaction("missing_ack", 1)
        self.assert_prior_restored()

    def test_injected_failure_after_health_still_rolls_back(self):
        self.assertIn("Injected live upgrade failure", self.run_transaction("injection", 2).stderr)
        self.assert_prior_restored()

    def test_commit_requires_health_and_matching_reattach(self):
        self.run_transaction()
        self.assertEqual((self.root / "binary").read_bytes(), b"candidate binary")
        handoff = json.loads((self.root / "data/node/upgrade-handoff.json").read_text())
        self.assertEqual(handoff["state"], "committed")
        self.assertEqual(handoff["acknowledged_survivors"], [str(self.sandbox)])
