import hashlib
import importlib.util
import json
import os
from pathlib import Path
import signal
import sqlite3
import subprocess
import tempfile
import unittest
from contextlib import closing
from unittest.mock import Mock, patch

spec = importlib.util.spec_from_file_location("host_ops", Path(__file__).with_name("host-ops.py"))
ops = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ops)


class HostOperationsTest(unittest.TestCase):
    def test_sandbox_path_explains_missing_install_metadata(self):
        with tempfile.TemporaryDirectory() as folder:
            directory = Path(folder)
            with patch.multiple(ops, RUNTIME=directory, CONFIG=directory):
                with self.assertRaisesRegex(ValueError, "sandbox directory is missing"):
                    ops.sandbox_path()
                (directory / "node.env").write_text("MEMORY_RESERVE_MIB=2048\n")
                with self.assertRaisesRegex(ValueError, "sandbox directory is missing"):
                    ops.sandbox_path()

    def test_uninstall_recognizes_only_the_legacy_base_image_in_the_configured_mount(self):
        with tempfile.TemporaryDirectory() as folder:
            sandbox_dir = Path(folder) / "sandboxes"
            base = sandbox_dir / "base-images" / f"agent-rootfs-{'a' * 64}.ext4"
            base.parent.mkdir(parents=True)
            base.touch()
            link = Path(folder) / "agent-rootfs.ext4"
            link.symlink_to(base)
            source = Path(__file__).with_name("uninstall.sh").resolve()
            command = ["bash", "-c", 'source "$1"; installed_base_matches "$2" "$3"',
                       "bash", source, link]
            self.assertEqual(subprocess.run([*command, sandbox_dir]).returncode, 0)
            self.assertNotEqual(subprocess.run([*command, sandbox_dir.parent]).returncode, 0)

    def test_runtime_waits_for_unpublished_retained_and_protected_sandboxes(self):
        with tempfile.TemporaryDirectory() as folder:
            db_path = Path(folder) / "runtime.sqlite3"
            with (closing(sqlite3.connect(db_path)) as db,
                  patch.multiple(ops, DATABASE=db_path, node_call=Mock(return_value=EMPTY_NODE))):
                db.executescript("""
                    CREATE TABLE sandboxes (account_id TEXT, id TEXT, deleted INTEGER, dead INTEGER, labels TEXT);
                    CREATE TABLE hosted_sandboxes (runtime_account_id TEXT, sandbox_id TEXT, summary TEXT);
                """)
                self.assertEqual(ops.blockers(), {"active": 0, "retained": 0, "untracked": 0})
                db.execute("INSERT INTO sandboxes VALUES ('a','s',0,0,'{}')")
                db.commit()
                self.assertEqual(ops.blockers()["active"], 1)
                db.execute("UPDATE sandboxes SET dead=1,labels=?", (json.dumps({"ppr.ignore": ""}),))
                db.commit()
                self.assertEqual(ops.blockers()["retained"], 1)
                db.execute("UPDATE sandboxes SET labels='{}'")
                db.execute("INSERT INTO hosted_sandboxes VALUES ('a','s',?)", (json.dumps({"state": "expired"}),))
                db.commit()
                self.assertEqual(ops.blockers()["retained"], 1)

    def test_pinned_release_and_download_are_checked_independently(self):
        with tempfile.TemporaryDirectory() as folder:
            artifact = Path(folder) / "artifact"
            artifact.write_bytes(b"release")
            sha = hashlib.sha256(b"release").hexdigest()
            pin = {"pilot": {"tag": "v1.2.3", "sha256": sha}}
            with patch.object(ops, "local_pins", return_value={"pilot": {"v1.2.3": sha}}):
                ops.check_pins(pin)
                self.assertEqual(ops.check_sha(artifact, sha), sha)
                artifact.write_bytes(b"substituted")
                with self.assertRaisesRegex(ValueError, "Checksum rejected"):
                    ops.check_sha(artifact, sha)
                pin["pilot"]["tag"] = "v1.2.4"
                with self.assertRaisesRegex(ValueError, "missing an approved local pin"):
                    ops.check_pins(pin)

    def test_runtime_rejects_a_different_guest_protocol_before_staging_the_binary(self):
        with tempfile.TemporaryDirectory() as folder:
            work = Path(folder)
            generation = b"5\n"
            manifest = f"{hashlib.sha256(generation).hexdigest()}  guest-protocol\n".encode()
            (work / "agent-rootfs.pp-guest").write_text("4\n")

            def fetch(url, destination):
                name = url.rsplit("/", 1)[1]
                destination.write_bytes({"SHA256SUMS": manifest, "guest-protocol": generation}[name])

            releases = {"runtime": {"tag": "v1.2.3", "sha256": hashlib.sha256(manifest).hexdigest()}}
            with patch.multiple(ops, ASSETS=work, fetch=fetch):
                with self.assertRaisesRegex(ValueError, "Guest protocol mismatch"):
                    ops.stage(work, releases)

EMPTY_NODE = {"machines": [], "untracked_jails": []}
OLD = b"old"
NEW = b"new"
PIN = {"tag": "v1.2.3", "sha256": "a" * 64}
OPERATION = "00000000-0000-4000-8000-000000000001"


class CutoverTest(unittest.TestCase):
    def setUp(self):
        directory = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.state = directory / "state"
        for name in ("status", "inbox", "work"):
            (self.state / name).mkdir(parents=True)
        db_path = directory / "runtime.sqlite3"
        self.manifest = {"guest_protocol": "4", "kernel_sha256": "a" * 64, "state_schema": 9,
                         "node_protocol": "v2-reattach-7", "firecracker_version": "1"}
        self.systemctl = Mock()
        self.healthy = Mock()
        self.real_migration = ops.test_migration
        self.migration = Mock(side_effect=self.migrate)
        self.cordon = Mock(side_effect=self.set_drain)
        self.enterContext(patch.multiple(
            ops, STATE=self.state, DATABASE=db_path, RUNTIME=directory, BIN=directory, ASSETS=directory,
            SYSTEMD=directory, check_pins=Mock(), stage=self.stage,
            enrollment_state=Mock(return_value={"identity": {}}), version=Mock(return_value="1.0.0"),
            node_call=Mock(return_value=EMPTY_NODE), probe_pilot=Mock(return_value=True),
            run=self.systemctl, wait_healthy=self.healthy, test_migration=self.migration, cordon=self.cordon,
        ))
        self.enterContext(patch.object(ops.shutil, "chown"))
        for path in (directory / "paperplanes", directory / "pilot", directory / "release"):
            path.write_bytes(OLD)
        with ops.open_db(db_path, "rwc") as db:
            db.executescript("""
                PRAGMA journal_mode=WAL;
                CREATE TABLE sandboxes (account_id TEXT, id TEXT, deleted INTEGER, dead INTEGER, labels TEXT);
                CREATE TABLE hosted_sandboxes (runtime_account_id TEXT, sandbox_id TEXT, summary TEXT);
                CREATE TABLE hosted_enrollment (draining INTEGER);
                INSERT INTO hosted_enrollment VALUES (0);
                CREATE TABLE hosted_revocations (
                    account_id TEXT, host_id TEXT, kind TEXT, subject_id TEXT,
                    PRIMARY KEY (account_id, host_id, kind, subject_id)
                );
                CREATE TABLE hosted_revocation_receipts (
                    account_id TEXT, host_id TEXT, sequence INTEGER, kind TEXT, subject_id TEXT, applied_at TEXT,
                    PRIMARY KEY (account_id, host_id, sequence)
                );
                PRAGMA user_version=9;
            """)
        self.request = {"id": OPERATION, "kind": "upgrade", "releases": {"runtime": PIN}}
        self.status = self.state / "status" / f"{OPERATION}.json"
        self.result = self.status.with_suffix(".result.json")
        self.runtime = directory / "paperplanes"

    def stage(self, work, releases):
        if "runtime" in releases:
            for artifact in ("paperplanes", "vmlinux"):
                (work / artifact).write_bytes(NEW)
            ops.save(work / "rootfs.json", str(work.parent.parent / "new-rootfs"))
            ops.save(work / "upgrade-compat.json", self.manifest)
        if "pilot" in releases:
            (work / "pilot").write_bytes(NEW)

    def set_drain(self, _, draining):
        with ops.open_db(ops.DATABASE, "rw") as db, db:
            db.execute("UPDATE hosted_enrollment SET draining=?", (draining,))

    def migrate(self, _, original):
        with ops.open_db(original) as db:
            ops.check_database(db, 9)
            self.assertEqual(db.execute("SELECT draining FROM hosted_enrollment").fetchone(), (1,))

    def execute(self):
        ops.execute(self.request)

    def phase(self):
        return json.loads(self.status.read_text()) if self.status.exists() else "queued"

    def test_old_command_format_and_pilot_only_does_not_drain(self):
        self.request["releases"] = {"pilot": PIN}
        inbox = self.state / "inbox/request.json"
        inbox.write_text(json.dumps(self.request))
        with patch.object(ops.pwd, "getpwnam", return_value=Mock(pw_uid=os.getuid())):
            self.assertEqual(ops.read_request(), self.request)
            inbox.write_text(json.dumps({**self.request, "not_before_ms": 1000, "deadline_ms": 2000}))
            self.assertEqual(ops.read_request()["deadline_ms"], 2000)
            inbox.write_text(json.dumps({**self.request, "not_before_ms": 2000, "deadline_ms": 1000}))
            with self.assertRaisesRegex(ValueError, "must follow"):
                ops.read_request()
        self.execute()
        self.assertEqual(self.phase(), "succeeded")
        self.assertEqual(self.runtime.read_bytes(), OLD)
        self.cordon.assert_not_called()
        self.systemctl.assert_called_once_with("systemctl", "restart", ops.PILOT)

    def test_waits_until_not_before(self):
        self.request.update(not_before_ms=2000, deadline_ms=4000)
        with patch.object(ops.time, "time", return_value=1):
            self.execute()
        self.assertEqual(self.phase(), "queued")
        self.assertFalse(ops.already_draining())
        with patch.object(ops.time, "time", return_value=2):
            self.execute()
        self.assertEqual(self.phase(), "succeeded")

    def test_deadline_reopens_and_reports_active_and_retained_without_deleting(self):
        with ops.open_db(ops.DATABASE, "rw") as db, db:
            db.execute("INSERT INTO sandboxes VALUES ('a','running',0,0,'{}'), ('a','retained',0,1,'{}')")
            db.execute("""INSERT INTO hosted_sandboxes VALUES ('a','retained','{"state":"expired"}')""")
        self.request["deadline_ms"] = 2000
        with patch.object(ops.time, "time", return_value=1):
            self.execute()
        self.assertEqual(self.phase(), "draining")
        self.assertTrue(ops.already_draining())
        self.systemctl.assert_not_called()
        with patch.object(ops.time, "time", return_value=2):
            self.execute()
        expected = {"active": 1, "retained": 1, "untracked": 0}
        self.assertEqual(json.loads(self.result.read_text()),
                         {"phase": "failed", "reason": "deadline_expired", "blockers": expected, "admission": "open"})
        self.assertEqual(ops.blockers(), expected)
        self.assertFalse(ops.already_draining())

    def test_retained_record_blocks_cutover_and_persisted_request_survives_inbox_loss(self):
        with ops.open_db(ops.DATABASE, "rw") as db, db:
            db.execute("INSERT INTO sandboxes VALUES ('a','retained',0,1,'{}')")
            db.execute("""INSERT INTO hosted_sandboxes VALUES ('a','retained','{"state":"expired"}')""")
        self.request["deadline_ms"] = 2000
        with patch.object(ops, "read_request", return_value=self.request), patch.object(ops.time, "time", return_value=1):
            ops.poll_inbox()
        self.assertEqual(self.phase(), "draining")
        self.systemctl.assert_not_called()
        with patch.object(ops, "read_request", return_value=None), patch.object(ops.time, "time", return_value=2):
            ops.poll_inbox()
        self.assertEqual(self.phase(), "failed")
        self.assertFalse(ops.already_draining())
        self.assertEqual(ops.blockers()["retained"], 1)
        self.assertFalse((self.state / "active.json").exists())

    def test_disk_full_fails_before_draining(self):
        with patch.object(ops.shutil, "disk_usage", return_value=Mock(free=4096)):
            self.execute()
        self.assertEqual(self.phase(), "failed")
        self.assertIn("Insufficient disk space", self.result.read_text())
        self.systemctl.assert_not_called()
        self.cordon.assert_not_called()

    def test_failed_migration_restarts_old_runtime_and_reopens(self):
        def fail_probe(*args, **kwargs):
            if len(args) >= 3 and args[1] == "check-state":
                self.assertNotEqual(args[2], ops.DATABASE)
                with ops.open_db(args[2], "rw") as db:
                    db.execute("PRAGMA user_version=10")
                raise subprocess.CalledProcessError(1, "check-state")
        self.systemctl.side_effect = fail_probe
        with patch.object(ops, "test_migration", self.real_migration):
            self.execute()
        self.assertEqual(self.phase(), "rolled_back")
        self.assertEqual(self.runtime.read_bytes(), OLD)
        with ops.open_db(ops.DATABASE) as db:
            ops.check_database(db, 9)
        self.assertFalse(ops.already_draining())

    def test_failed_verification_rolls_back_and_keeps_new_revocations(self):
        def health(_, __, rollback=False):
            if rollback:
                return
            with ops.open_db(ops.DATABASE, "rw") as db, db:
                db.execute("INSERT INTO hosted_revocations VALUES ('a','h','grant','g')")
                db.execute("INSERT INTO hosted_revocations VALUES ('a','h','grant','local')")
                db.execute("INSERT INTO hosted_revocation_receipts VALUES ('a','h',1,'grant','g','now')")
                db.execute("PRAGMA user_version=10")
            raise RuntimeError("health check failed")

        self.healthy.side_effect = health
        self.execute()
        self.execute()
        self.assertEqual(self.phase(), "rolled_back")
        self.assertEqual(self.runtime.read_bytes(), OLD)
        with ops.open_db(ops.DATABASE) as db:
            ops.check_database(db, 9)
            self.assertEqual(db.execute("SELECT max(sequence) FROM hosted_revocation_receipts").fetchone(), (1,))
            self.assertEqual(db.execute("SELECT count(*) FROM hosted_revocations").fetchone(), (2,))
        self.assertFalse(ops.already_draining())

    def test_failed_restore_stays_fenced(self):
        self.healthy.side_effect = RuntimeError("health check failed")
        with patch.object(ops, "restore_database", side_effect=OSError("restore failed")):
            self.execute()
        self.assertEqual(self.phase(), "recovery_required")
        self.assertTrue(ops.already_draining())
        self.assertTrue((self.state / "runtime-offline").exists())

    def test_uncertain_reopen_retries_without_restoring(self):
        def lost_reply(operation, draining):
            self.set_drain(operation, draining)
            if not draining:
                raise OSError("reply lost")

        with patch.object(ops, "cordon", side_effect=lost_reply):
            self.execute()
        self.assertEqual(self.phase(), "verifying")
        self.assertIn("reopen_pending", self.result.read_text())
        with patch.object(ops, "restore") as restore:
            self.execute()
            restore.assert_not_called()
        self.assertEqual(self.phase(), "succeeded")

    def test_sigkill_resume_or_rollback_at_each_persisted_phase(self):
        cases = (
            ("intent.json", None, "succeeded"),
            (self.status.name, "staging", "succeeded"),
            ("prepared.json", None, "succeeded"),
            (self.status.name, "draining", "succeeded"),
            ("cordon", None, "succeeded"),
            (self.status.name, "applying", "rolled_back"),
            ("runtime-offline", True, "rolled_back"),
            ("db-ready", True, "rolled_back"),
            (self.status.name, "verifying", "rolled_back"),
            ("finish.json", None, "succeeded"),
            (self.result.name, None, "succeeded"),
            (self.status.name, "succeeded", "succeeded"),
        )
        save = ops.save
        for filename, expected, recovered in cases:
            with self.subTest(filename=filename, expected=expected):
                if self.status.exists():
                    self.status.unlink()
                self.result.unlink(missing_ok=True)
                self.runtime.write_bytes(OLD)
                self.set_drain(OPERATION, False)

                def kill_after_save(path, value, mode=0o600):
                    save(path, value, mode)
                    if path.name == filename and (expected is None or value == expected):
                        os.kill(os.getpid(), signal.SIGKILL)

                with patch.object(ops, "save", side_effect=kill_after_save):
                    pid = os.fork()
                    if pid == 0:
                        try:
                            self.execute()
                        finally:
                            os._exit(1)
                    _, status = os.waitpid(pid, 0)
                self.assertEqual(os.waitstatus_to_exitcode(status), -signal.SIGKILL)
                self.execute()
                self.assertEqual(self.phase(), recovered)
                self.assertEqual(self.runtime.read_bytes(), NEW if recovered == "succeeded" else OLD)
                self.assertFalse(ops.already_draining())
