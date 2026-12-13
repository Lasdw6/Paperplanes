import importlib.util
import json
import sqlite3
import tempfile
import unittest
from pathlib import Path

import sys

spec = importlib.util.spec_from_file_location(
    "upgrade_compat", Path(__file__).with_name("upgrade_compat.py")
)
compat = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = compat
spec.loader.exec_module(compat)


class UpgradeCompatTest(unittest.TestCase):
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
                "#!/bin/sh\nprintf 'paperplanes 0 (runtime API v0, node protocol v2-reattach-2)\\n'\n",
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