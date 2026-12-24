"""Exercise atomic publication and recovery with real old and new executables."""
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import patch

HERE = Path(__file__).parent
SPEC = importlib.util.spec_from_file_location("host_ops", HERE / "host-ops.py")
ops = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(ops)
OPERATION = "11111111-1111-4111-8111-111111111111"
NEXT = "22222222-2222-4222-8222-222222222222"
KEYS = json.loads((HERE / "host-release-statement-vectors.json").read_bytes())["public_keys"]


@unittest.skipUnless(os.geteuid() == 0 and shutil.which("openssl"), "needs root and OpenSSL")
class ExecutorUpdateTests(unittest.TestCase):
    def fixture(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        sbin = root / "sbin"
        sbin.mkdir()
        state = root / "state"
        work = state / "work" / OPERATION
        (work / "executor").mkdir(parents=True)
        (state / "inbox").mkdir()
        (state / "status").mkdir()
        executor = sbin / "paperplanes-host-ops"
        executor.write_text("previous executor\n")
        executors = root / "versions"
        policy = root / "releases.json"
        keys = root / "release-keys.json"
        hosted = root / "hosted.json"
        pilot = sbin / "pilot"
        pilot.write_text("#!/bin/sh\nprintf '2\\n'\n")
        pilot.chmod(0o750)
        pins = {"pilot": {"v2.0.0": "a" * 64}}
        ops.save(policy, pins)
        ops.save(keys, KEYS)
        ops.save(hosted, {"enrollment": {"account_id": "test", "host_id": "test"}})
        ops.save(state / ops.EXECUTOR_UPDATE, OPERATION)
        ops.save(state / "status" / (OPERATION + ".json"), "succeeded")
        result = state / "status" / (OPERATION + ".result.json")
        ops.save(result, {"phase": "succeeded", "executor_update": "pending"})
        self.enterContext(patch.multiple(ops, STATE=state, EXECUTOR=executor, EXECUTORS=executors,
                                          POLICY=policy, RELEASE_KEYS=keys, BIN=sbin))
        for name in ops.EXECUTOR_FILES:
            shutil.copyfile(HERE / name, work / "executor" / name)
        # Keep the candidate's real CLI, imports and self-check, with isolated
        # state paths and fake sandbox services for the second operation.
        entry = work / "executor" / "host-ops.py"
        entry.write_text(entry.read_text().replace('if __name__ == "__main__":', f'''
STATE = Path({str(state)!r})
EXECUTOR = Path({str(executor)!r})
EXECUTORS = Path({str(executors)!r})
POLICY = Path({str(policy)!r})
RELEASE_KEYS = Path({str(keys)!r})
BIN = Path({str(sbin)!r})
HOST_CONFIG = Path({str(hosted)!r})
if sys.argv[1:] != ["--self-check"]:
    from types import SimpleNamespace
    pwd.getpwnam = lambda name: SimpleNamespace(pw_uid=0)
    def stage(work, releases, signed=()):
        (work / "pilot").write_text("staged by the replacement executor")
    version = lambda *_: "1.0.0"
    wait_healthy = lambda *a, **kw: None
    probe_pilot = lambda *a, **kw: True
    enrollment_state = lambda: {{"identity": {{}}}}
    run = lambda *a, **kw: None

if __name__ == "__main__":'''))
        return result, executor, work

    def test_real_candidate_passes_self_check_then_processes_second_upgrade(self):
        result, executor, work = self.fixture()
        ops.poll_inbox()
        self.assertEqual(json.loads(result.read_bytes())["executor_update"], "succeeded")
        self.assertTrue(executor.is_symlink())
        self.assertFalse(work.exists())
        ops.save(ops.STATE / "inbox/request.json",
                 {"id": NEXT, "kind": "upgrade", "protocol": 2, "account_id": "test", "host_id": "test",
                  "releases": {"pilot": {"tag": "v2.0.0", "sha256": "a" * 64}}})
        subprocess.run([executor], check=True, capture_output=True, timeout=10)
        self.assertEqual((ops.BIN / "pilot").read_text(), "staged by the replacement executor")
        self.assertEqual(json.loads((ops.STATE / "status" / (NEXT + ".json")).read_bytes()), "succeeded")

    def test_broken_or_incompatible_candidate_keeps_old_executor(self):
        for broken in ("raise SystemExit(1)", "print(3)"):
            with self.subTest(candidate=broken):
                result, executor, work = self.fixture()
                (work / "executor/host-ops.py").write_text(f"#!/usr/bin/env python3\n{broken}\n")
                ops.poll_inbox()
                self.assertFalse(executor.is_symlink())
                self.assertEqual(executor.read_text(), "previous executor\n")
                self.assertEqual(json.loads(result.read_bytes()), {"phase": "succeeded", "executor_update": "failed"})
                self.assertFalse((ops.STATE / ops.EXECUTOR_UPDATE).exists())

    def test_restarts_at_each_executor_publication_boundary(self):
        for step in ("directory", "copy", "checked", "switch", "result", "work", "pending"):
            with self.subTest(step=step):
                result, executor, work = self.fixture()
                assert_value = 91
                child = os.fork()
                if child == 0:
                    atomic, install, run, save, sync = ops.atomic, ops.install, ops.run, ops.save, ops.sync_directory

                    def cut_after(done, fn, *args, **kwargs):
                        value = fn(*args, **kwargs)
                        if done:
                            os._exit(assert_value)
                        return value

                    try:
                        ops.atomic = lambda path, *a: cut_after(step == "switch" and path == executor, atomic, path, *a)
                        ops.install = lambda path, *a: cut_after(step == "copy" and path.name == "release_statement.py",
                                                                install, path, *a)
                        ops.run = lambda *a, **kw: cut_after(step == "checked" and "--self-check" in a, run, *a, **kw)
                        ops.save = lambda path, *a: cut_after(step == "result" and path == result, save, path, *a)
                        ops.sync_directory = lambda path: cut_after(
                            (step == "directory" and path == ops.EXECUTORS)
                            or (step == "work" and path == work.parent and not work.exists())
                            or (step == "pending" and path == ops.STATE and not (path / ops.EXECUTOR_UPDATE).exists()),
                            sync, path)
                        ops.poll_inbox()
                    finally:
                        os._exit(1)
                _, status = os.waitpid(child, 0)
                self.assertEqual(os.waitstatus_to_exitcode(status), assert_value)
                # After rename, the new process must be able to complete the
                # previous executor's journal. Before rename, the old one can retry.
                if executor.is_symlink():
                    subprocess.run([executor], check=True, capture_output=True, timeout=10)
                else:
                    ops.poll_inbox()
                self.assertTrue(executor.is_symlink())
                self.assertEqual(json.loads(result.read_bytes())["executor_update"], "succeeded")
                self.assertFalse((ops.STATE / ops.EXECUTOR_UPDATE).exists())

    def test_terminal_active_record_is_cleared_before_switching(self):
        _, executor, work = self.fixture()
        active = ops.STATE / "active-v2.json"
        ops.save(active, {"request": {"id": OPERATION, "protocol": 2}, "deadline_ms": 1})
        ops.poll_inbox()
        self.assertFalse(active.exists())
        self.assertTrue(work.exists())
        self.assertFalse(executor.is_symlink())
        ops.poll_inbox()
        self.assertTrue(executor.is_symlink())

    def test_terminal_receipt_is_required_before_switch(self):
        result, executor, _ = self.fixture()
        ops.save(ops.STATE / "status" / (OPERATION + ".json"), "verifying")
        with self.assertRaisesRegex(ValueError, "successful terminal operation"):
            ops.poll_inbox()
        self.assertFalse(executor.is_symlink())
        self.assertEqual(json.loads(result.read_bytes())["executor_update"], "pending")
