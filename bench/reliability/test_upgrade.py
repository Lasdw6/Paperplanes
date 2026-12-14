import importlib.util
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import MagicMock, patch

import hooks

spec = importlib.util.spec_from_file_location("upgrade_under_load", Path(__file__).with_name("upgrade-under-load.py"))
fixture = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fixture)


def command(start, boot="same-boot"):
    return {"started_ms": start, "finished_ms": start + 1, "boot_id": boot}


class UpgradeUnderLoadTest(unittest.TestCase):
    def test_upgrade_rejects_unapproved_credential_paths_before_reading(self):
        with patch.object(Path, "read_text") as read:
            for path in ("Bearer fixture", "/tmp/operate", "/etc/paperplanes-bench/credentials/../operate"):
                with self.subTest(path=path), self.assertRaisesRegex(ValueError, "protected upgrade credential path"):
                    hooks.upgrade_api({"operate_token_file": path})
            read.assert_not_called()

    def test_soak_boot_probe_restores_paused_guest_on_success_and_failure(self):
        sandbox = "00000000-0000-4000-8000-000000000001"
        boot = "00000000-0000-4000-8000-000000000002"
        for exit_code in (0, 1):
            with self.subTest(exit_code=exit_code), tempfile.TemporaryDirectory() as folder:
                token_file = Path(folder) / "operate"
                token_file.write_text("fixture\n")
                calls = []

                def reply(method, path, body, headers):
                    self.assertEqual(method, "POST")
                    self.assertEqual(headers["Authorization"], "Bearer fixture")
                    self.assertTrue(path.startswith(f"/v0/sandboxes/{sandbox}/"))
                    calls.append(path.rsplit("/", 1)[-1])
                    if calls[-1] == "exec":
                        self.assertEqual(json.loads(body)["argv"], ["cat", "/proc/sys/kernel/random/boot_id"])

                def response(value):
                    result = io.BytesIO(json.dumps(value).encode())
                    result.status = 200
                    return result

                connection = MagicMock()
                connection.request.side_effect = reply
                connection.getresponse.side_effect = lambda: response({
                    "resume": {"state": "running"}, "exec": {"exit_code": exit_code, "stdout": boot + "\n"},
                    "pause": {"state": "paused"},
                }[calls[-1]])
                config = {"operate_token_file": str(token_file)}
                active = [{"id": sandbox, "state": "paused"}]
                with (patch.object(hooks, "UPGRADE_CREDENTIAL_DIR", token_file.parent),
                      patch.object(hooks, "UPGRADE_PROBE_TIMEOUT_MS", 100),
                      patch.object(hooks, "HTTPConnection", return_value=connection) as localhost):
                    if exit_code:
                        with self.assertRaisesRegex(ValueError, "Could not probe the complete upgrade cohort"), \
                                hooks.watch_upgrade_guests(config, active):
                            self.fail("The monitor started without a successful probe")
                    else:
                        with hooks.watch_upgrade_guests(config, active) as probes:
                            self.assertEqual(probes.boots, {sandbox: boot})
                    self.assertTrue(all(call.args == ("127.0.0.1", 8080) for call in localhost.call_args_list))
                self.assertEqual(calls, ["resume", "exec", "pause"])

    def test_command_gap_limit_applies_to_each_sandbox_in_both_phases(self):
        measurements = {
            "one": {"rollback_max_command_gap_ms": 30_000, "forward_max_command_gap_ms": 30_001},
            "two": {"rollback_max_command_gap_ms": 40_000, "forward_max_command_gap_ms": 29_000},
        }
        self.assertEqual(fixture.DEFAULT_MAX_COMMAND_GAP_MS, 30_000)
        self.assertEqual(fixture.exceeded_command_gaps(measurements, fixture.DEFAULT_MAX_COMMAND_GAP_MS), [
            {"sandbox_id": "one", "phase": "forward", "gap_ms": 30_001},
            {"sandbox_id": "two", "phase": "rollback", "gap_ms": 40_000},
        ])
        self.assertEqual(fixture.exceeded_command_gaps(measurements, 40_000), [])

    def test_fixture_fails_a_successful_upgrade_when_a_gap_exceeds_its_cli_limit(self):
        for limit in (80, 79):
            with self.subTest(limit=limit), tempfile.TemporaryDirectory() as folder:
                config, out = Path(folder) / "config.json", Path(folder) / "evidence.json"
                config.write_text("{}")
                argv = ["upgrade-under-load.py", "--config", str(config), "--out", str(out),
                        "--sandboxes", "1", "--max-command-gap-ms", str(limit), "--approve-delete-created"]
                env = {"PP_BENCH_OPERATE_TOKEN": "fixture", "PP_BENCH_ADMIN_TOKEN": "fixture"}
                read = Path.read_text

                def read_fixture(path, *args, **kwargs):
                    return "/fixture/disks" if path.name == "sandbox-dir" else read(path, *args, **kwargs)

                def request(_url, _token, _method, _path, *_args, **_kwargs):
                    return {"items": [], "id": "one", "exit_code": 0}

                def observations(sandboxes, *_):
                    sandboxes["one"]["commands"].append(command(0))
                    return {"one": command(0)}

                def upgrade(_config, _context, after_rollback):
                    after_rollback(1)
                    return {"installed": True, "rollback_verified": True, "active_to_ms": 2,
                            "rollback": {}, "forward": {}}

                gaps = {"rollback_max_command_gap_ms": 40, "forward_max_command_gap_ms": 80}
                with patch.object(sys, "argv", argv), patch.dict(os.environ, env), patch(
                    "os.geteuid", return_value=0,
                ), patch.object(Path, "read_text", read_fixture), patch.object(
                    fixture, "request", request,
                ), patch.object(fixture, "wait_for_commands", observations), patch.object(
                    fixture, "upgrade", upgrade,
                ), patch.object(fixture, "phase_gaps", return_value=gaps):
                    self.assertEqual(fixture.main(), 0 if limit == 80 else 1)
                report = json.loads(out.read_text())
                self.assertEqual(report["passed"], limit == 80)
                self.assertEqual(len(report["command_gap_violations"]), int(limit < 80))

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

    def test_restart_twice_preserves_pid_start_ticks_and_includes_the_new_guest(self):
        for replace in (False, True):
            with self.subTest(replace=replace):
                report = {"max_command_gap_ms": 30,
                          "sandboxes": {"one": {"commands": [command(0), command(30), command(70)]}}}
                processes = {"one": {"instance_id": "instance-1", "pid": 1, "start_ticks": 10}}
                new = {"two": {"instance_id": "instance-2", "pid": 2, "start_ticks": 20}}
                all_processes = {**processes, **new}
                restarted = {**all_processes, "two": {**new["two"], "start_ticks": 21}} if replace else all_processes

                def create():
                    report["sandboxes"]["two"] = {"commands": [command(42), command(70)]}
                    return "two"

                def observations(sandboxes, *_, **_options):
                    return {id: data["commands"][-1] for id, data in sandboxes.items()}

                result = subprocess.CompletedProcess([], 0, "", "")
                with patch.object(fixture, "wait_for_commands", observations), patch.object(
                    fixture, "now", side_effect=[5, 10, 20, 45, 50, 60],
                ), patch.object(fixture, "node_invocation", side_effect=["A", "B", "B", "C"]), patch.object(
                    fixture, "upgrade_instances", side_effect=[processes, processes, processes, all_processes, restarted],
                ), patch.object(fixture.subprocess, "run", return_value=result) as systemctl:
                    if replace:
                        with self.assertRaisesRegex(ValueError, "process start time changed"):
                            fixture.restart_under_load(report, create)
                    else:
                        phases = fixture.restart_under_load(report, create)
                        self.assertEqual(phases, ("first_restart", "second_restart"))
                        self.assertEqual(fixture.exceeded_command_gaps(report["sandboxes"], 30, phases), [
                            {"sandbox_id": "one", "phase": "second_restart", "gap_ms": 40},
                        ])
                    self.assertEqual(systemctl.call_count, 2)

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

    def test_soak_upgrade_catches_a_guest_reboot_with_the_same_firecracker_process(self):
        before = {"one": {"instance_id": "fixture", "pid": 1, "start_ticks": 10}}
        config = {"installer": "/fixture/install.sh", "artifacts": "/fixture/dist", "checksums_sha256": "sums",
                  "release": "v2.0.0", "installer_sha256": "installer", "operate_token_file": "/fixture/operate"}
        context = {"active_sandboxes": [{"id": "one", "state": "running"}], "storage_dir": "/fixture/vms"}
        original = "00000000-0000-4000-8000-000000000001"
        restarted = "00000000-0000-4000-8000-000000000002"
        for changed in (None, "rollback", "forward", "timeout"):
            with self.subTest(changed=changed):
                phase = "before"

                def attempt(command, inject):
                    nonlocal phase
                    phase = "rollback" if inject else "forward"
                    output = "Injected live upgrade failure after verified reattachment." if inject else ""
                    return {"started_ms": 10, "finished_ms": 20, "exit_code": 2 if inject else 0,
                            "finished_monotonic_ms": 20, "timed_out": False, "output": output}

                def read(path):
                    if path.name.endswith(".json"):
                        return json.dumps({"state": "committed" if phase == "forward" else "rolled_back"})
                    return "v2.0.0" if phase == "forward" else "v1.0.0"

                def digest(path):
                    if str(path).endswith("/bin/paperplanes"):
                        return "new" if phase == "forward" else "old"
                    return {"paperplanes": "new", "install.sh": "installer", "SHA256SUMS": "sums"}[Path(path).name]

                def boots(*_):
                    if changed == "timeout" and phase == "rollback":
                        return {}
                    return {"one": restarted if changed == phase else original}

                observer = MagicMock()
                observer.boots = {"one": original}
                observer.wait_after.side_effect = boots
                observer.evidence.return_value = {"one": []}
                with patch.object(Path, "read_text", read), patch.object(hooks, "digest", digest), patch.object(
                    hooks, "run",
                ), patch.object(hooks, "upgrade_instances", return_value=before), patch.object(
                    hooks, "upgrade_attempt", side_effect=attempt,
                ) as attempts, patch.object(hooks, "watch_upgrade_guests") as watch:
                    watch.return_value.__enter__.return_value = observer
                    evidence = hooks.upgrade(config, context)
                self.assertEqual(evidence["rollback_verified"], changed not in ("rollback", "timeout"))
                self.assertEqual(evidence["installed"], changed is None)
                self.assertEqual(attempts.call_count, 1 if changed in ("rollback", "timeout") else 2)
                self.assertEqual(evidence["guest_boot_ids_before"], {"one": original})

    def test_rollback_barrier_counts_only_complete_probes_inside_its_30_second_window(self):
        probes = hooks.UpgradeProbes(MagicMock(), ["one", "two"])
        probes.samples["one"] = [{"requested_ms": 30_009, "completed_ms": 30_010, "boot_id": "boot"}]
        probes.samples["two"] = [{"requested_ms": 9, "completed_ms": 12, "boot_id": "boot"},
                                 {"requested_ms": 30_009, "completed_ms": 30_011, "boot_id": "boot"}]
        with patch.object(hooks, "monotonic_ms", return_value=30_011):
            self.assertEqual(probes.wait_after(10), {"one": "boot"})
