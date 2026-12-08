import importlib.util
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, call, patch


def load(name):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(name + ".py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


host = load("host")
hooks = load("hooks")


class CrashGuardTest(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.units = root / "systemd"
        self.units.mkdir()
        self.names = ("paperplanes-node.socket", "paperplanes-node.service", "paperplanes-server.service")
        for name in self.names:
            (self.units / name).write_text("original unit")
        self.dropins = [self.units / (name + ".d") / "90-bench-reliability-crash.conf" for name in self.names]
        self.other = self.dropins[1].with_name("storage.conf")
        self.other.parent.mkdir()
        self.other.write_text("existing drop-in")
        self.marker = root / "crash-marker"
        boot = root / "boot-id"
        boot.write_text("old-boot\n")
        self.enterContext(patch.multiple(host, SYSTEMD_UNITS=self.units, CRASH_MARKER=self.marker,
                                        BOOT_ID=boot, os=Mock()))
        self.command = self.enterContext(patch.object(host, "command"))
        self.enterContext(patch.object(host, "sql_inventory", return_value={
            "active": {"sandbox": {"labels": {"bench.reliability.run": "our-run"}}},
        }))

    def test_arm_and_restore_with_installed_unit_files(self):
        self.assertEqual(host.arm_crash("our-run")["old_boot_id"], "old-boot")
        self.assertEqual(self.marker.read_text(), "our-run")
        for dropin in self.dropins:
            self.assertEqual(dropin.read_text(), f"[Unit]\nConditionPathExists=!{self.marker}\n")
        with self.assertRaisesRegex(RuntimeError, "belongs to this run"):
            host.restore_crash("another-run")
        self.assertEqual(host.restore_crash("our-run"), {"restored": True})
        self.assertFalse(self.marker.exists())
        for name, dropin in zip(self.names, self.dropins):
            self.assertEqual((self.units / name).read_text(), "original unit")
            self.assertFalse(dropin.exists())
        self.assertEqual(self.other.read_text(), "existing drop-in")
        self.assertEqual(self.command.call_args_list[-2:], [call("systemctl", "daemon-reload"),
                         call("systemctl", "--no-block", "start", *self.names)])

    def test_partial_arm_rolls_back_its_own_files(self):
        self.dropins[-1].parent.write_text("occupied")
        with self.assertRaises(OSError):
            host.arm_crash("our-run")
        self.assertFalse(self.marker.exists())
        self.assertTrue(all(not dropin.exists() for dropin in self.dropins[:-1]))
        self.assertEqual(self.dropins[-1].parent.read_text(), "occupied")
        self.assertEqual(self.other.read_text(), "existing drop-in")
        self.assertFalse(any(args[0] == "systemd-run" for args, _ in self.command.call_args_list))


class CrashHookTest(unittest.TestCase):
    def setUp(self):
        root = Path(__file__).resolve().parent
        self.config = {"host": "test-host", "host_script": str(root / "host.py"),
                       "disk_check": str(root / "disk-check.py")}
        self.context = {"run_id": "test-run", "boot_id": "old-boot", "markers": [{}]}

    def test_rejected_arm_surfaces_error_without_probing_or_restoring(self):
        reject = subprocess.CalledProcessError(1, "ssh", stderr="Crash drop-ins already exist")
        with patch.object(hooks.subprocess, "run", side_effect=[self.reply(boot_id="old-boot"), reject]) as remote:
            with self.assertRaisesRegex(RuntimeError, "Crash guard or injection failed: Crash drop-ins already exist"):
                hooks.crash(self.config, self.context)
        self.assertEqual(remote.call_count, 2)

    def test_lost_ssh_ack_requires_new_boot_and_restores_guard(self):
        lost = subprocess.CalledProcessError(255, "ssh")
        answers = [self.reply(boot_id="old-boot"), lost, self.reply(boot_id="new-boot"),
                   self.reply(applied=True, disks=[]), self.reply(restored=True)]
        with patch.object(hooks.subprocess, "run", side_effect=answers) as remote:
            self.assertTrue(hooks.crash(self.config, self.context)["applied"])
        self.assertTrue(remote.call_args.args[0][-1].endswith("crash-restore test-run"))

    def test_disk_check_failure_restores_guard_and_preserves_original_error(self):
        disk_error = subprocess.CalledProcessError(1, "disk-check", stderr="disk check failed")
        restore_error = subprocess.CalledProcessError(1, "crash-restore")
        for restore in (self.reply(restored=True), restore_error):
            with self.subTest(restore=restore):
                answers = [self.reply(boot_id="old-boot"), self.reply(old_boot_id="old-boot"),
                           self.reply(boot_id="new-boot"), disk_error, restore]
                with patch.object(hooks.subprocess, "run", side_effect=answers) as remote:
                    with self.assertRaises(subprocess.CalledProcessError) as original:
                        hooks.crash(self.config, self.context)
                self.assertIs(original.exception, disk_error)
                self.assertTrue(remote.call_args.args[0][-1].endswith("crash-restore test-run"))
                if restore is restore_error:
                    self.assertIn("Crash guard restore failed", disk_error.__notes__[0])

    @staticmethod
    def reply(**result):
        return subprocess.CompletedProcess("ssh", 0, stdout=json.dumps(result))


class WindowHookTest(unittest.TestCase):
    def test_observation_error_still_records_injector_restoration(self):
        with patch.object(hooks, "run", side_effect=["", RuntimeError("mount absent"), ""]) as run:
            result = hooks.window({"apply": ["apply"], "verify": ["verify"], "restore": ["restore"]}, 0)
        self.assertEqual(run.call_args_list, [call(["apply"]), call(["verify"]), call(["restore"])])
        self.assertTrue(result["applied"])
        self.assertTrue(result["restored"])
        self.assertEqual(result["observation_error"], "mount absent")
        self.assertGreaterEqual(result["active_to_ms"], result["active_from_ms"])
