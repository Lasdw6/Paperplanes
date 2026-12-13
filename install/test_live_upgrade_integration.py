"""Exercise the installer transaction with a running process and mocked service endpoints."""

import json
import os
import shlex
import shutil
import sqlite3
import subprocess
import tempfile
import unittest
from pathlib import Path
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
        with sqlite3.connect(self.database) as db:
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

    def run_transaction(self, failure="", expected=0):
        script = r'''
source "$HELPERS"
data="$ROOT/data"
state_dir="$data/server"
handoff="$data/node/upgrade-handoff.json"
upgrade_gate="$state_dir/.paperplanes-upgrade"
upgrade_backup="$data/node/upgrade-backup"
work="$ROOT/work"
staged_rootfs=
live_upgrade_operation_id=
live_upgrade_survivors=
live_upgrade_recovery=0
live_upgrade_swap_started=0
upgrade_backup_created=0
health_timeout=2
upgrade_paths=("$state_dir/runtime.sqlite3" "$ROOT/binary" "$data/assets/agent-rootfs.ext4"
  "$data/assets/upgrade-compat.json" "$data/release" "$ROOT/new-rootfs")
trap finish_install EXIT
trap 'exit 143' TERM
acquire_node_lock() { :; }
release_node_lock() { :; }
verify_live_compat() { :; }
verify_standalone_service() {
    [[ "$FAILURE" != hosted ]] || return 2
}
curl() { printf '{"status":"ok"}'; }
node_survivors() {
    [[ "$FAILURE" != inventory ]] || return 1
    printf '%s\n' "$SURVIVORS"
}
systemctl() {
    printf '%s\n' "$*" >> "$ROOT/services"
    case "$1" in
        stop)
            if [[ "$FAILURE" == quiesce ]]; then return 7; fi ;;
        start)
            if [[ -e "$handoff" ]] && [[ "$FAILURE" != missing_ack || "$(cat "$ROOT/binary")" == 'old binary' ]]; then
                jq '.acknowledged_survivors = [.survivors[].sandbox_id]' "$handoff" > "$work/acked"
                mv -- "$work/acked" "$handoff"
            fi ;;
    esac
}
prepare_live_upgrade_swap
printf 'candidate binary' > "$ROOT/binary"
chmod 0755 "$ROOT/binary"
ln -sfn candidate-rootfs "$data/assets/agent-rootfs.ext4"
printf 'candidate compat' > "$data/assets/upgrade-compat.json"
touch "$data/release" "$ROOT/new-rootfs"
python3 - "$state_dir/runtime.sqlite3" <<'PY'
import sqlite3, sys
with sqlite3.connect(sys.argv[1]) as db:
    db.execute("PRAGMA user_version=45")
    db.execute("CREATE TABLE candidate_migration (id INTEGER)")
PY
case "$FAILURE" in
    explicit_exit) exit 17 ;;
    term) kill -TERM "$$" ;;
    injection) export PAPERPLANES_TEST_FAIL_LIVE_UPGRADE=after-health ;;
esac
systemctl start paperplanes-node.service paperplanes-server.service
commit_live_upgrade
'''
        result = subprocess.run(
            ["bash", "-euo", "pipefail", "-c", script], capture_output=True, text=True, timeout=15,
            env={**os.environ, "ROOT": str(self.root), "HELPERS": str(self.helpers), "FAILURE": failure,
                 "SURVIVORS": json.dumps({str(self.sandbox): str(self.instance)}, sort_keys=True)},
        )
        self.assertEqual(result.returncode, expected, result.stderr)
        self.assertIsNone(self.counter.poll())
        self.assertTrue((self.root / "counter").read_text().strip())
        self.assertFalse((self.database.parent / ".paperplanes-upgrade").exists())
        self.assertFalse((self.root / "data/node/upgrade-backup").exists())
        return result

    def assert_prior_restored(self):
        self.assertEqual((self.root / "binary").read_bytes(), b"old binary")
        self.assertEqual((self.root / "binary").stat().st_mode & 0o777, 0o751)
        self.assertEqual(os.readlink(self.root / "data/assets/agent-rootfs.ext4"), "old-rootfs")
        self.assertEqual((self.root / "data/assets/upgrade-compat.json").read_text(), "old compatibility")
        self.assertFalse((self.root / "data/release").exists())
        self.assertFalse((self.root / "new-rootfs").exists())
        with sqlite3.connect(self.database) as db:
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
        self.assertNotIn("stop paperplanes-node", (self.root / "services").read_text())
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
