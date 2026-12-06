import hashlib
import importlib.util
import json
from pathlib import Path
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
            with closing(sqlite3.connect(db_path)) as db, patch.object(ops, "DATABASE", db_path):
                db.executescript("""
                    CREATE TABLE sandboxes (deleted INTEGER, dead INTEGER, labels TEXT);
                    CREATE TABLE hosted_sandboxes (summary TEXT);
                """)
                self.assertTrue(ops.idle())
                db.execute("INSERT INTO sandboxes VALUES (0,0,'{}')")
                db.commit()
                self.assertFalse(ops.idle())
                db.execute("UPDATE sandboxes SET dead=1,labels=?", (json.dumps({"ppr.ignore": ""}),))
                db.commit()
                self.assertFalse(ops.idle())
                db.execute("UPDATE sandboxes SET labels='{}'")
                db.execute("INSERT INTO hosted_sandboxes VALUES (?)", (json.dumps({"state": "expired"}),))
                db.commit()
                self.assertFalse(ops.idle())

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

    def test_failed_apply_restores_previous_files_once_and_reopens_admission(self):
        with tempfile.TemporaryDirectory() as folder:
            state = Path(folder)
            (state / "status").mkdir()
            operation = "00000000-0000-4000-8000-000000000001"
            request = {"id": operation, "kind": "upgrade", "releases": {"runtime": {}}}
            cordon = Mock()
            restore = Mock()
            with patch.multiple(ops, STATE=state, cordon=cordon, restore=restore,
                                check_pins=Mock(), stage=Mock(), backup=Mock(),
                                idle=Mock(return_value=True), already_draining=Mock(return_value=False),
                                apply=Mock(side_effect=RuntimeError("health check failed"))):
                ops.execute(request)
                ops.execute(request)
            self.assertEqual(json.loads((state / "status" / f"{operation}.json").read_text()), "rolled_back")
            restore.assert_called_once()
            self.assertEqual([call.args for call in cordon.call_args_list], [(operation, True), (operation, False)])

    def test_uncertain_reopen_retries_without_restoring_database(self):
        with tempfile.TemporaryDirectory() as folder:
            state = Path(folder)
            (state / "status").mkdir()
            operation = "00000000-0000-4000-8000-000000000002"
            request = {"id": operation, "kind": "upgrade", "releases": {"runtime": {}}}
            work = state / "work" / operation
            work.mkdir(parents=True)
            ops.save(work / "committed", True)
            ops.save(work / "cordon", 0)
            status = state / "status" / f"{operation}.json"
            ops.save(status, "verifying")
            cordon = Mock(side_effect=[OSError("reply lost"), None])
            restore = Mock()
            with patch.multiple(ops, STATE=state, cordon=cordon, restore=restore):
                ops.execute(request)
                self.assertEqual(json.loads(status.read_text()), "verifying")
                ops.execute(request)
                self.assertEqual(json.loads(status.read_text()), "succeeded")
            restore.assert_not_called()
