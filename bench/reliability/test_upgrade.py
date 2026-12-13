import importlib.util
import unittest
from pathlib import Path
from unittest.mock import patch

import hooks

spec = importlib.util.spec_from_file_location("upgrade_under_load", Path(__file__).with_name("upgrade-under-load.py"))
fixture = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fixture)


def command(start, boot="same-boot"):
    return {"started_ms": start, "finished_ms": start + 1, "boot_id": boot}


class UpgradeUnderLoadTest(unittest.TestCase):
    def test_success_after_forward_cannot_stand_in_for_recovery_after_rollback(self):
        rollback = {"started_ms": 10, "finished_ms": 20}
        forward = {"started_ms": 40, "finished_ms": 50}
        samples = [command(0), command(60)]
        samples[1:1] = [
            {"started_ms": start, "finished_ms": start + 1, "error": "unavailable"}
            for start in (22, 25, 28)
        ]
        with self.assertRaisesRegex(ValueError, "bracketing"):
            fixture.phase_gaps(samples, rollback, forward)
        samples.insert(-1, command(31))
        self.assertEqual(fixture.phase_gaps(samples, rollback, forward), {
            "rollback_max_command_gap_ms": 31,
            "forward_max_command_gap_ms": 29,
        })

    def test_rollback_probe_requires_markers_from_every_original_guest_boot(self):
        baseline = {"one": command(0), "two": command(0)}
        sandboxes = {"one": {"commands": [command(30)]}, "two": {"commands": [command(31, "new-boot")]}}
        with self.assertRaisesRegex(ValueError, "every sandbox"):
            fixture.wait_for_commands(sandboxes, 20, baseline, timeout=0)
        sandboxes["two"]["commands"] = [command(32)]
        self.assertEqual(fixture.wait_for_commands(sandboxes, 20, baseline, timeout=0)["two"], command(32))

    def test_installer_hook_does_not_start_forward_attempt_when_rollback_guest_proof_fails(self):
        before = {"one": {"instance_id": "fixture", "pid": 1, "start_ticks": 10}}
        outputs = [
            {"started_ms": 10, "finished_ms": 20, "exit_code": 2, "timed_out": False,
             "output": "Injected live upgrade failure after verified reattachment."},
            {"started_ms": 30, "finished_ms": 40, "exit_code": 0, "timed_out": False, "output": ""},
        ]
        config = {"installer": "/fixture/install.sh", "artifacts": "/fixture/dist", "checksums_sha256": "sums",
                  "release": "v2.0.0", "installer_sha256": "installer"}
        context = {"active_sandboxes": [{"id": "one", "state": "running"}], "storage_dir": "/fixture/vms"}

        def read(path):
            return '{"state":"rolled_back"}' if path.name.endswith(".json") else "v1.0.0"

        def require_probe(finished):
            self.assertEqual(finished, 20)
            raise ValueError("missing rollback guest evidence")

        with patch.object(Path, "read_text", read), patch.object(
            hooks, "digest", side_effect=["old", "installer", "sums", "new", "old"],
        ), patch.object(hooks, "run"), patch.object(hooks, "upgrade_instances", return_value=before), patch.object(
            hooks, "upgrade_attempt", side_effect=outputs,
        ) as attempts:
            with self.assertRaisesRegex(ValueError, "missing rollback guest evidence"):
                hooks.upgrade(config, context, after_rollback=require_probe)
            self.assertEqual(attempts.call_count, 1)
