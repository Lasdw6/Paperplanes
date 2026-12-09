import json
import os
from pathlib import Path
import runpy
import subprocess
import unittest
from unittest.mock import patch


class ReplacementHookTest(unittest.TestCase):
    def test_hook_receives_only_allowed_environment(self):
        benchmark = runpy.run_path(str(Path(__file__).with_name("node-loss.py")))
        audit = {
            "source_identity": "source",
            "replacement_identity": "replacement",
            "source_storage_destroyed": True,
        }
        allowed = {"PATH": "/usr/bin", "LANG": "C.UTF-8", "LC_TIME": "C"}
        env = {
            **allowed,
            "PP_BACKUP_BENCH_SOURCE_TOKEN": "source-token",
            "PP_BACKUP_BENCH_REPLACEMENT_TOKEN": "replacement-token",
            "AWS_SECRET_ACCESS_KEY": "aws-secret",
            "GITHUB_TOKEN": "github-token",
            "HOME": "/home/runner",
            "PYTHONPATH": "/untrusted",
            "LC_UNRELATED": "other",
        }
        with patch.dict(os.environ, env, clear=True), patch.object(
            subprocess, "check_output", return_value=json.dumps(audit)
        ) as hook:
            actual = benchmark["replacement_audit"]("/opt/replace-node", "run-id", 60)

        self.assertEqual(actual, audit)
        hook.assert_called_once_with(
            ["/opt/replace-node", "run-id"], text=True, timeout=60, env=allowed
        )


if __name__ == "__main__":
    unittest.main()
