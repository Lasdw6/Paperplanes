import importlib.util
import hashlib
import json
import sqlite3
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import sys

spec = importlib.util.spec_from_file_location(
    "upgrade_compat", Path(__file__).with_name("upgrade_compat.py")
)
compat = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = compat
spec.loader.exec_module(compat)


class UpgradeCompatTest(unittest.TestCase):
    def test_sleep_checkpoint_blocks_runtime_replacement(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            jail = root / "jails" / "firecracker" / "sandbox"
            jail.mkdir(parents=True)
            marker = jail / "sleep.json"
            for phase in ("capturing", "asleep", "loading", "waking", "failed"):
                with self.subTest(phase=phase):
                    marker.write_text(json.dumps({"phase": phase}))
                    with self.assertRaisesRegex(ValueError, "Wake or delete"):
                        compat.require_no_sleep_checkpoints(root)
            marker.write_text(json.dumps({"phase": "awake"}))
            compat.require_no_sleep_checkpoints(root)

    def test_discarded_jail_markers_are_ignored(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            for name in ("sandbox.deleting", "sandbox.quarantined-1234"):
                jail = root / "jails" / "firecracker" / name
                jail.mkdir(parents=True)
                (jail / "sleep.json").write_text("partial state")
            compat.require_no_sleep_checkpoints(root)

    def test_deleting_jail_checkpoint_guards_match_runtime_reader(self):
        cases = json.loads(Path(__file__).with_name("sleep-deleting-jail-fixtures.json").read_text())
        for case in cases:
            with self.subTest(case=case["name"]), tempfile.TemporaryDirectory() as folder:
                root = Path(folder)
                jail = root / "jails/firecracker/00000000-0000-4000-8000-000000000001.deleting"
                jail.mkdir(parents=True)
                marker = jail / "sleep.json"
                if case["name"] == "symlink to awake":
                    source = root / "journal"
                    source.write_text(case["journal"])
                    marker.symlink_to(source)
                elif case["journal"] is not None:
                    marker.write_text(case["journal"])
                if case["blocked"]:
                    with self.assertRaisesRegex(compat.SleepCheckpointRemovalPending, "removal in progress"):
                        compat.sleep_checkpoint_ids(root, include_isolated=True)
                else:
                    try:
                        sleepers = compat.sleep_checkpoint_ids(root, include_isolated=True)
                    except compat.SleepCheckpointRemovalPending as error:
                        self.fail(f"a deletion directory without a sleep checkpoint should pass: {error}")
                    self.assertEqual(sleepers, set())
                self.assertTrue(jail.exists())

    def test_staged_executables_must_match_the_manifest(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            kernel = root / "vmlinux"
            kernel.write_bytes(b"kernel fixture")
            (root / "guest-protocol").write_text("7\n")
            release = self.release(kernel_sha256=hashlib.sha256(kernel.read_bytes()).hexdigest())

            def executable(name, arguments, answer):
                path = root / name
                path.write_text(f"#!/bin/sh\n[ \"$*\" = '{arguments}' ] || exit 1\nprintf '%s\\n' '{answer}'\n")
                path.chmod(0o755)

            def run_under_test(arguments, **kwargs):
                self.assertEqual(arguments[:7], [
                    "runuser", "-u", "paperplanes-build", "--", "env", "-i", "PATH=/usr/bin:/bin",
                ])
                return run(arguments[7:], **kwargs)

            run = subprocess.run
            with patch.object(compat.subprocess, "run", side_effect=run_under_test):
                for protocol, schema, guest in [
                    ("v2", 8, "7"), (compat.NODE_PROTOCOL_REATTACH, 999, "7"),
                    (compat.NODE_PROTOCOL_REATTACH, 8, "999"),
                    (compat.NODE_PROTOCOL_REATTACH, 8, "7"),
                ]:
                    with self.subTest(protocol=protocol, schema=schema, guest=guest):
                        executable("paperplanes", "version --upgrade-compat", json.dumps({
                            "node_protocol": protocol, "state_schema": schema,
                        }))
                        executable("pp-guest", "--protocol-version", guest)
                        if protocol == release.node_protocol and schema == release.state_schema and guest == release.guest_protocol:
                            compat.verify_staged_release(root, release, "1.12.1")
                        else:
                            with self.assertRaisesRegex(ValueError, "staged .* executable"):
                                compat.verify_staged_release(root, release, "1.12.1")

    def test_effective_hosted_command_is_rejected_without_hosted_leases(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            process = root / "123"
            process.mkdir()
            binary = root / "paperplanes"
            binary.touch()
            (process / "exe").symlink_to(binary)
            self.assertEqual(compat.active_hosted_leases(root / "missing.sqlite3"), 0)
            with patch.object(compat, "BINARY", binary), patch.object(
                compat.subprocess, "run", return_value=subprocess.CompletedProcess([], 0, stdout="123\n"),
            ):
                for arguments in [
                    b"paperplanes\0server\0--hosted-config\0/etc/paperplanes/hosted.json\0",
                    b"paperplanes\0server\0--hosted-config=/etc/paperplanes/hosted.json\0",
                ]:
                    (process / "cmdline").write_bytes(arguments)
                    with self.assertRaisesRegex(ValueError, "hosted configuration"):
                        compat.verify_standalone_service(root)
                (process / "cmdline").write_bytes(b"paperplanes\0server\0")
                (process / "status").write_text("CapEff:\t0000000000000000\n")
                with self.assertRaisesRegex(ValueError, "cannot open jailed network namespaces"):
                    compat.verify_standalone_service(root)
                (process / "status").write_text("CapEff:\t0000000000080000\n")
                compat.verify_standalone_service(root)

    def release(self, **overrides):
        payload = {
            "guest_protocol": "7",
            "kernel_sha256": "a" * 64,
            "state_schema": 8,
            "node_protocol": compat.NODE_PROTOCOL_REATTACH,
            "firecracker_version": "1.12.1",
        }
        payload.update(overrides)
        return compat.ReleaseCompat(**payload)

    def installed(self, **overrides):
        payload = {
            "guest_protocol": "7",
            "kernel_sha256": "a" * 64,
            "state_schema": 8,
            "node_protocol": compat.NODE_PROTOCOL_REATTACH,
            "firecracker_version": "1.12.1",
        }
        payload.update(overrides)
        return compat.InstalledRuntime(**payload)

    def test_matching_release_is_compatible(self):
        ok, reason = compat.live_upgrade_compatible(self.installed(), self.release())
        self.assertTrue(ok)
        self.assertIsNone(reason)

    def test_guest_protocol_mismatch_refuses(self):
        ok, reason = compat.live_upgrade_compatible(
            self.installed(guest_protocol="6"), self.release()
        )
        self.assertFalse(ok)
        self.assertIn("guest protocol", reason)

    def test_state_schema_must_match_exactly(self):
        self.assertFalse(
            compat.live_upgrade_compatible(self.installed(state_schema=7), self.release())[0]
        )

    def test_legacy_runtime_refuses(self):
        ok, reason = compat.live_upgrade_compatible(
            self.installed(node_protocol=compat.NODE_PROTOCOL), self.release()
        )
        self.assertFalse(ok)
        self.assertIn("predates live reattach", reason)

    def test_hosted_leases_refuse(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            db = root / "runtime.sqlite3"
            with sqlite3.connect(db) as connection:
                connection.execute(
                    """
                    CREATE TABLE hosted_sandboxes (
                        account_id TEXT, host_id TEXT, sandbox_id BLOB, runtime_account_id TEXT,
                        expires_at_ms INTEGER, expiry_pending INTEGER, summary TEXT, grant TEXT
                    )
                    """
                )
                connection.execute(
                    """
                    INSERT INTO hosted_sandboxes VALUES (
                        'acct', 'host', X'01', 'runtime', 0, 0, '{"state":"running"}', NULL
                    )
                    """
                )
            self.assertEqual(compat.active_hosted_leases(db), 1)

    def test_release_manifest_requires_all_fields(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "upgrade-compat.json"
            path.write_text(json.dumps({"guest_protocol": "4"}), encoding="utf-8")
            with self.assertRaises(ValueError):
                compat.ReleaseCompat.load(path)

    def test_kernel_mismatch_refuses(self):
        ok, reason = compat.live_upgrade_compatible(
            self.installed(kernel_sha256="b" * 64), self.release()
        )
        self.assertFalse(ok)
        self.assertIn("kernel", reason)

    def test_firecracker_mismatch_refuses(self):
        ok, reason = compat.live_upgrade_compatible(
            self.installed(firecracker_version="1.0.0"), self.release(firecracker_version="1.12.1")
        )
        self.assertFalse(ok)
        self.assertIn("Firecracker", reason)

    def test_previous_firewall_protocol_requires_drain(self):
        with tempfile.TemporaryDirectory() as folder:
            binary = Path(folder) / "paperplanes"
            binary.write_text(
                "#!/bin/sh\nprintf 'paperplanes 0 (runtime API v0, node protocol v2-reattach-7)\n'\n",
                encoding="utf-8",
            )
            binary.chmod(0o755)
            previous = compat.BINARY
            compat.BINARY = binary
            try:
                installed = compat.installed_node_protocol()
            finally:
                compat.BINARY = previous
            self.assertEqual(installed, "v2-reattach-7")
            self.assertEqual(compat.NODE_PROTOCOL_REATTACH, "v2-reattach-8")
            ok, reason = compat.live_upgrade_compatible(self.installed(node_protocol=installed), self.release())
            self.assertFalse(ok)
            self.assertIn("drain before upgrading", reason)

    def test_read_installed_and_release_files(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            assets = root / "assets"
            assets.mkdir()
            (assets / "agent-rootfs.pp-guest").write_text("4\n", encoding="utf-8")
            kernel = assets / "linux-x86_64.vmlinux"
            kernel.write_bytes(b"kernel")
            (root / "node").mkdir()
            db = root / "server" / "runtime.sqlite3"
            db.parent.mkdir(parents=True)
            with sqlite3.connect(db) as connection:
                connection.execute("PRAGMA user_version = 8")
            paperplanes = root / "paperplanes"
            paperplanes.write_text(
                f"#!/bin/sh\nprintf 'paperplanes 0 (runtime API v0, node protocol {compat.NODE_PROTOCOL_REATTACH})\\n'\n",
                encoding="utf-8",
            )
            firecracker = root / "firecracker"
            firecracker.write_text(
                "#!/bin/sh\nprintf 'Firecracker v1.12.1\\n'\n",
                encoding="utf-8",
            )
            paperplanes.chmod(paperplanes.stat().st_mode | 0o111)
            firecracker.chmod(firecracker.stat().st_mode | 0o111)
            previous = compat.BINARY, compat.FIRECRACKER
            compat.BINARY, compat.FIRECRACKER = paperplanes, firecracker
            try:
                installed = compat.read_installed(root, assets, db)
            finally:
                compat.BINARY, compat.FIRECRACKER = previous
            self.assertEqual(installed.guest_protocol, "4")
            self.assertEqual(installed.state_schema, 8)

            compat_path = root / "upgrade-compat.json"
            firecracker = installed.firecracker_version or "1.12.1"
            compat_path.write_text(
                json.dumps(
                    {
                        "guest_protocol": installed.guest_protocol,
                        "kernel_sha256": installed.kernel_sha256,
                        "state_schema": installed.state_schema,
                        "node_protocol": compat.NODE_PROTOCOL_REATTACH,
                        "firecracker_version": firecracker,
                    }
                ),
                encoding="utf-8",
            )
            release = compat.ReleaseCompat.load(compat_path)
            self.assertTrue(compat.live_upgrade_compatible(installed, release)[0])


if __name__ == "__main__":
    unittest.main()
