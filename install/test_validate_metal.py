import importlib.util
from pathlib import Path
import subprocess
import unittest
from unittest.mock import patch


spec = importlib.util.spec_from_file_location(
    "validate_metal", Path(__file__).with_name("validate-metal.py")
)
validator = importlib.util.module_from_spec(spec)
spec.loader.exec_module(validator)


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
        self.assertEqual(call.call_args.args[3]["node_protocol_version"], "v1")
        self.assertEqual(call.call_args.args[3]["node_protocol_version"], validator.NODE_PROTOCOL_VERSION)


if __name__ == "__main__":
    unittest.main()
