import errno
from datetime import datetime
import importlib.util
from io import BytesIO
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
import sys
from types import SimpleNamespace
from unittest.mock import Mock, call, patch


def load(name):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(name + ".py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


host = load("host")
hooks = load("hooks")


class FaultDiagnosticsTest(unittest.TestCase):
    def test_collects_redacted_unit_kernel_and_proxy_entries_from_the_window(self):
        at = 1_797_310_746_000
        credential = "secret-value.example"
        output = json.dumps({"__REALTIME_TIMESTAMP": str(at * 1000), "MESSAGE": f"disk I/O error {credential}"})
        reply = subprocess.CompletedProcess([], 0, stdout=output)
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "proxy-error.log"
            time = datetime.fromtimestamp(at / 1000).strftime("%Y/%m/%d %H:%M:%S")
            log.write_text(f"{time} [error] connection refused while connecting to upstream, {credential}\n")
            with (patch.object(host, "FAULT_PROXY_LOG", log),
                  patch.object(host.subprocess, "run", return_value=reply) as journal):
                result = host.fault_diagnostics(at - 1000, at + 1000)

        sources = {source["source"]: source for source in result["sources"]}
        self.assertEqual(set(sources), {"paperplanes-server", "paperplanes-node", "pilot", "kernel", "proxy"})
        self.assertTrue(all(source["available"] for source in sources.values()))
        self.assertEqual(sources["kernel"]["entries"][0]["kind"], "sqlite-io-error")
        self.assertEqual(sources["proxy"]["entries"][0]["kind"], "upstream-connection-refused")
        self.assertTrue(any("_TRANSPORT=kernel" in invocation.args[0] for invocation in journal.call_args_list))
        self.assertNotIn(credential, json.dumps(result))


class NearFullDiskTest(unittest.TestCase):
    def test_refills_after_the_ci_guest_releases_its_disk_and_runs_a_new_full_hold(self):
        mib = 1024 * 1024
        block = 4096
        elapsed = 0
        allocated = 0
        topups = []

        def sleep(seconds):
            nonlocal elapsed
            elapsed += seconds

        def free_space(_path):
            restored = 1_124_069_376 if elapsed >= 1.25 else 0
            return SimpleNamespace(f_frsize=block, f_bavail=(16_384 * mib + restored - allocated) // block)

        def allocate(_fd, offset, length):
            nonlocal allocated
            self.assertEqual(offset, allocated)
            allocated += length
            topups.append(length)

        with tempfile.TemporaryDirectory() as folder:
            storage = Path(folder)
            with (patch.object(host, 'separate_mount'), patch.object(host, 'command', return_value='/dev/test xfs'),
                  patch.object(host, 'config_for', return_value={'flags': {'--disk-reserve-mib': '1024'}}),
                  patch.object(host.os, 'statvfs', side_effect=free_space),
                  patch.object(host.os, 'fstat', side_effect=lambda _fd: SimpleNamespace(st_size=allocated)),
                  patch.object(host.os, 'posix_fallocate', side_effect=allocate),
                  patch.object(host.time, 'monotonic', side_effect=lambda: elapsed),
                  patch.object(host.time, 'sleep', side_effect=sleep),
                  patch.object(host, 'unix_ms', side_effect=lambda: round(elapsed * 1000))):
                evidence = host.fill_disk(storage, 5, leave_bytes=64 * mib)
            self.assertFalse((storage / '.pp-reliability-fill').exists())

        self.assertTrue(evidence['nearly_full'])
        self.assertEqual(topups[1:], [1_124_069_376])
        self.assertEqual(evidence['active_from_ms'], 1250)
        self.assertEqual(evidence['active_to_ms'], 6250)
        self.assertEqual(evidence['max_available_bytes'], 64 * mib)
        self.assertEqual(evidence['top_ups'][0]['before_bytes'], 1_191_178_240)
        self.assertEqual(evidence['top_ups'][0]['after_bytes'], 64 * mib)


class MemoryPressureTest(unittest.TestCase):
    def test_refills_reclaimed_memory_and_releases_pages_for_new_guest_allocations(self):
        mib = 1024 * 1024
        elapsed = 0
        allocated = 0

        class Pages:
            def __setitem__(self, _slice, _value):
                nonlocal allocated
                allocated += self.size

            def __init__(self, _fd, size):
                self.size = size

            def close(self):
                nonlocal allocated
                allocated -= self.size

        def meminfo(path, _keys):
            if path == '/proc/vmstat':
                return {'oom_kill': 0}
            reclaimed = 512 * mib if elapsed >= 1.25 else 0
            guest_growth = 384 * mib if elapsed >= 2 else 0
            return {'MemTotal': 8192 * 1024, 'MemAvailable': (6144 * mib + reclaimed - guest_growth - allocated) // 1024}

        def sleep(seconds):
            nonlocal elapsed
            elapsed += seconds

        with (patch.object(host, 'values', side_effect=meminfo), patch.object(host, 'pressure', return_value={}),
              patch.object(host, 'config_for', return_value={'flags': {'--memory-reserve-mib': '2048'}}),
              patch.object(host.mmap, 'mmap', Pages), patch.object(host.time, 'monotonic', side_effect=lambda: elapsed),
              patch.object(host.time, 'sleep', side_effect=sleep),
              patch.object(host, 'unix_ms', side_effect=lambda: round(elapsed * 1000))):
            evidence = host.host_memory_pressure(5)

        self.assertTrue(evidence['pressure_observed'])
        self.assertEqual(evidence['active_from_ms'], 1250)
        self.assertEqual(evidence['active_to_ms'], 6250)
        self.assertEqual([row['bytes'] for row in evidence['memory_adjustments']], [512 * mib, 384 * mib])
        self.assertEqual([row['action'] for row in evidence['memory_adjustments']], ['top-up', 'release'])
        self.assertEqual(evidence['host_oom_kill_delta'], 0)
        self.assertEqual(allocated, 0)


class RuntimeIdentityTest(unittest.TestCase):
    def test_compatibility_command_cannot_supply_measured_identity_fields(self):
        with tempfile.NamedTemporaryFile() as executable:
            executable.write(b"measured bytes")
            executable.flush()
            forged = {"node_protocol": "v2-reattach-7", "state_schema": 2,
                      "pid": 99, "binary_sha256": "a" * 64, "file_id": "b" * 64}
            with patch.object(host, "Path", return_value=Path(executable.name)), patch.object(
                host.subprocess, "run", return_value=SimpleNamespace(returncode=0, stdout=json.dumps(forged))
            ):
                with self.assertRaisesRegex(RuntimeError, "measured identity"):
                    host.runtime_process(42)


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

    def test_runner_partition_checks_the_selected_agent_over_control_ssh(self):
        config = {"apply": ["apply"], "restore": ["restore"], "host": "fixture-control",
                  "host_script": "/opt/bench/host.py", "marker_token_file": "/etc/bench-token"}
        context = {"hold_seconds": 0, "markers": [{"role": "parked", "id": "paused"},
                                                  {"role": "agent", "id": "running"}]}
        reply = json.dumps({"sandbox_id": "running", "status": 200, "sha256": "test", "exit_code": 0})
        with patch.object(hooks, "run", side_effect=["", reply, ""]) as run:
            result = hooks.runner_partition(config, context)
        self.assertEqual(result["independent_probe"]["sandbox_id"], "running")
        self.assertIn("host.py marker running /etc/bench-token", run.call_args_list[1].args[0][-1])
        self.assertLessEqual(result["active_from_ms"], result["independent_probe"]["started_ms"])
        self.assertGreaterEqual(result["active_to_ms"], result["independent_probe"]["finished_ms"])
        self.assertFalse(hooks.runner_partition(config, {**context, "markers": []})["applied"])

    def test_successor_version_ordering(self):
        versions = ["v0.1.0-alpha.9", "v0.1.0-alpha.10", "v0.1.0", "v0.1.1-alpha.1"]
        self.assertEqual(sorted(reversed(versions), key=hooks.version_key), versions)

    def test_independent_marker_uses_direct_fixture_loopback(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        token = root / "operate"
        token.write_text("fixture-token\n")
        reply = BytesIO(b'{"stdout":"digest  /root/.paperplanes-reliability-marker","exit_code":0}')
        reply.status = 200
        with patch.object(host, "HTTPConnection") as connect:
            connection = connect.return_value
            connection.getresponse.return_value = reply
            self.assertEqual(host.read_marker("sandbox", token), {
                "sandbox_id": "sandbox", "status": 200, "exit_code": 0, "sha256": "digest",
            })
        connect.assert_called_once_with("127.0.0.1", 8080, timeout=6)
        self.assertEqual(connection.request.call_args.args, ("POST", "/v0/sandboxes/sandbox/exec"))
        self.assertEqual(connection.request.call_args.kwargs["headers"]["Authorization"], "Bearer fixture-token")
        connection.close.assert_called_once()


class FilesystemFaultTest(unittest.TestCase):
    def test_root_fills_ext4_reserve_before_confirming_single_block_enospc(self):
        block = 4096
        reserve = SimpleNamespace(f_bavail=0, f_bfree=3, f_frsize=block)
        free = SimpleNamespace(f_bavail=0, f_bfree=2, f_frsize=block)
        full = SimpleNamespace(f_bavail=0, f_bfree=0, f_frsize=block)
        enospc = OSError(errno.ENOSPC, "no space")
        with patch.object(host.os, "statvfs", side_effect=[reserve, free, full, full], create=True), \
                patch.object(host.os, "fstat", return_value=SimpleNamespace(st_size=0)), \
                patch.object(host.os, "posix_fallocate", side_effect=[enospc, None, None, enospc], create=True) as fill:
            result = host.allocate_until_full(5, host.STATE)
        self.assertIs(result, full)
        self.assertEqual(fill.call_args_list, [
            call(5, 0, 3 * block), call(5, 0, block), call(5, block, 2 * block), call(5, 3 * block, block),
        ])


class SpotHookTest(unittest.TestCase):
    @unittest.skipUnless(sys.platform.startswith("linux"), "Spot consumer requires Linux utilities")
    def test_consumer_fetches_authenticated_notice_and_leaves_sticky_marker(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        consumer = Path(__file__).resolve().parents[2] / "deploy/terraform/aws/host/spot.sh"
        marker = root / "draining"
        verify = ["bash", "-ec", 'PP_SPOT_DRAIN_FILE="$2" bash "$1" >&2; test -s "$2"; '
                  'echo \'{"drain_observed":true}\'', "verify", str(consumer), str(marker)]
        result = hooks.spot({"verify": verify}, 0)
        self.assertTrue(result["notice_observed"])
        self.assertEqual(result["polls"], 1)
        self.assertEqual(json.loads(marker.read_text())["action"], "terminate")
