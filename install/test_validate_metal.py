import importlib.util
from pathlib import Path
import subprocess
import time
import unittest
from types import SimpleNamespace
from unittest.mock import patch


spec = importlib.util.spec_from_file_location(
    "validate_metal", Path(__file__).with_name("validate-metal.py")
)
validator = importlib.util.module_from_spec(spec)
spec.loader.exec_module(validator)


class HealthTests(unittest.TestCase):
    @patch.object(
        validator, "call",
        return_value=(200, {"status": "ok", "recovery": {"degraded": True}}, 1),
    )
    def test_health_accepts_recovery_details(self, call):
        validator.await_health()
        call.assert_called_once_with("GET", "/v0/healthz")


class SnapshotRecoveryTests(unittest.TestCase):
    @patch.object(validator.subprocess, "check_output", return_value="inactive\n")
    @patch.object(validator, "await_health")
    @patch.object(validator.subprocess, "run")
    def test_systemd_owns_stop_and_recovery_and_validation_failure_restarts_api(self, run, health, state):
        with self.assertRaisesRegex(ValueError, "restore failed"):
            with validator.isolate_node_restore():
                raise ValueError("restore failed")
        arm, finish, start = [call.args[0] for call in run.call_args_list]
        self.assertEqual(arm[0], "systemd-run")
        self.assertIn("--property=RuntimeMaxSec=45s", arm)
        self.assertIn("--property=ExecStopPost=/usr/bin/systemctl start paperplanes-server.service", arm)
        self.assertIn("/usr/bin/systemctl stop paperplanes-server.service", arm[-1])
        watchdog = arm[arm.index("--unit") + 1]
        self.assertEqual(finish, ["systemctl", "stop", watchdog + ".service"])
        self.assertEqual(start, ["systemctl", "start", "paperplanes-server.service"])
        state.assert_called_once()
        health.assert_called_once()

    @patch.object(validator.subprocess, "check_output", return_value="inactive\n")
    @patch.object(validator, "await_health")
    @patch.object(validator.subprocess, "run")
    def test_does_not_enter_restore_when_systemd_cannot_arm_recovery(self, run, health, state):
        run.side_effect = subprocess.CalledProcessError(1, "systemd-run")
        with self.assertRaises(subprocess.CalledProcessError):
            with validator.isolate_node_restore():
                self.fail("entered restore without systemd recovery")
        self.assertEqual(run.call_count, 1)
        state.assert_not_called()
        health.assert_not_called()

    @patch.object(validator, "call")
    def test_private_requests_default_to_the_validated_protocol(self, call):
        validator.node("describe", "test-token")
        self.assertEqual(call.call_args.args[3]["node_protocol_version"], "v2")
        self.assertEqual(call.call_args.args[3]["node_protocol_version"], validator.NODE_PROTOCOL_VERSION)

    @patch.object(validator, "node")
    @patch.object(validator, "isolate_node_restore")
    def test_restore_timeout_still_has_a_separate_cleanup_budget(self, isolated, node):
        isolated.return_value.__enter__.return_value = time.monotonic() + 35
        node.side_effect = [TimeoutError("restore timed out"), (200, {"message": {"result": "ok"}}, 1)]
        with self.assertRaisesRegex(TimeoutError, "restore timed out"):
            validator.check_snapshot_restore({"metadata": {"cpu_model": "test"}}, "test-token")
        restore, delete = node.call_args_list
        self.assertEqual(restore.args[0], "restore")
        self.assertEqual(delete.args[0], "delete")
        self.assertEqual(restore.kwargs["id"], delete.kwargs["id"])
        self.assertGreater(restore.kwargs["timeout"], 0)
        self.assertGreater(delete.kwargs["timeout"], restore.kwargs["timeout"])
        self.assertLessEqual(delete.kwargs["timeout"], 35)


class DiskCapTests(unittest.TestCase):
    def test_full_guest_can_have_a_sparse_capped_host_file(self):
        disk = Path("rootfs.ext4")
        with patch.object(Path, "stat", return_value=SimpleNamespace(st_size=4 * 1024**3, st_blocks=100)):
            with patch.object(validator.shutil, "disk_usage", return_value=SimpleNamespace(free=10)):
                validator.check_disk_cap(disk)
            with patch.object(validator.shutil, "disk_usage", return_value=SimpleNamespace(free=0)):
                with self.assertRaises(AssertionError):
                    validator.check_disk_cap(disk)


if __name__ == "__main__":
    unittest.main()
