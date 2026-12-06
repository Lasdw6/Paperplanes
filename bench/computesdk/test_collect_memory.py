import importlib.util
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("collect_memory", Path(__file__).with_name("collect-memory.py"))
memory = importlib.util.module_from_spec(spec)
spec.loader.exec_module(memory)


class CollectMemoryTests(unittest.TestCase):
    def test_uses_the_live_vm_id_and_returns_the_cgroup_files(self):
        sandbox = "11111111-1111-1111-1111-111111111111"
        vm = "22222222-2222-2222-2222-222222222222"
        diagnostics = {"instances": [{"sandbox_id": sandbox, "instance_id": vm, "numa_node": 1}]}
        with TemporaryDirectory() as scratch:
            group = Path(scratch) / vm
            group.mkdir()
            (group / "memory.events").write_bytes(b"oom 1\noom_kill 1\n")
            (group / "memory.peak").write_bytes(b"512\n")
            with patch.object(memory, "CGROUP", Path(scratch)), patch.object(memory, "node_diagnostics", return_value=diagnostics):
                captured = memory.capture(sandbox)
        self.assertEqual(captured["numa_node"], 1)
        self.assertEqual(captured["memory.peak"], "512\n")
        self.assertIn("oom_kill 1", captured["memory.events"])
        with self.assertRaisesRegex(ValueError, "UUID"):
            memory.capture("../unsafe")

    def test_requires_warnings_in_the_live_log_value(self):
        self.assertEqual(memory.check_log_value("info,pp_exec_stats=warn")["pp_exec_stats"], "warn")
        self.assertEqual(memory.check_log_value("pp_exec_stats=debug")["pp_exec_stats"], "debug")
        for rust_log in ("", "info", "pp_exec_stats=error", "pp_exec_stats=off,pp_exec_stats=warn"):
            with self.subTest(rust_log=rust_log), self.assertRaisesRegex(ValueError, "live"):
                memory.check_log_value(rust_log)

    def test_bounds_cgroup_reads(self):
        with TemporaryDirectory() as scratch:
            path = Path(scratch) / "memory.events"
            self.assertIsNone(memory.read_cgroup(path))
            path.write_bytes(b"x" * (memory.MAX_CGROUP_BYTES + 1))
            with self.assertRaisesRegex(ValueError, "size limit"):
                memory.read_cgroup(path)
