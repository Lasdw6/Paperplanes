import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

from paperplanes import CreatedSandbox, DpopKey, RuntimeBinding, Sandbox, SandboxVersion


SANDBOX_ID = "8ae687e8-8c99-4df7-8a50-0ec5a5362dc0"
ORIGIN = "https://runtime.example.invalid"


class SandboxTest(unittest.TestCase):
    def setUp(self):
        self.client = Mock()
        self.cleanup = Mock()
        self.runtime = Mock()
        self.runtime.binding = RuntimeBinding(SANDBOX_ID, ORIGIN, "fixture-grant", Mock())
        self.client.create_sandbox.return_value = CreatedSandbox({"id": SANDBOX_ID}, '"1"', self.runtime)
        self.client.exchange_access.return_value = self.runtime

    def test_create_and_connect_have_different_context_ownership(self):
        with patch("paperplanes.sandbox.PaperplanesClient", side_effect=[self.client, self.cleanup] * 2) as factory:
            with patch.dict(os.environ, {"PAPERPLANES_API_KEY": "fixture",
                                         "PAPERPLANES_DELETE_KEY": "delete-fixture",
                                         "PAPERPLANES_RUNTIME_ORIGIN": ORIGIN,
                                         "PAPERPLANES_PROFILE": "agent-small"}, clear=True):
                with Sandbox.create(timeout_seconds=60) as created:
                    self.assertEqual(created.id, SANDBOX_ID)
                created.close()
                self.cleanup.delete_sandbox.assert_called_once_with(SANDBOX_ID)
                self.client.create_sandbox.assert_called_once_with({
                    "profile_id": "agent-small", "timeout_seconds": 60,
                    "access": {"operations": ["exec", "files:read", "files:write"]},
                }, key=None)
                self.assertEqual(factory.call_args_list[0].kwargs["runtime_origins"], {ORIGIN: None})
                key = DpopKey.generate()
                with Sandbox.connect(SANDBOX_ID, key=key, operations=["exec"]) as connected:
                    self.assertEqual(connected.id, SANDBOX_ID)
                self.cleanup.delete_sandbox.assert_called_once_with(SANDBOX_ID)
                self.client.exchange_access.assert_called_once_with(SANDBOX_ID, key, ["exec"])
                connected.kill()
                self.assertEqual(self.cleanup.delete_sandbox.call_count, 2)

    def test_connect_requires_the_originating_signer(self):
        with patch.dict(os.environ, clear=True):
            with self.assertRaisesRegex(ValueError, "original DPoP key"):
                Sandbox.connect(SANDBOX_ID)

    def test_run_and_file_helpers_delegate_to_runtime(self):
        sandbox = Sandbox(self.client, self.cleanup, self.runtime, owned=False)
        self.runtime.exec.return_value = {"exit_code": 17}
        self.runtime.download_file.return_value = b"hello"
        self.assertEqual(sandbox.run("false", ["literal arg"], timeout_ms=12), {"exit_code": 17})
        self.runtime.exec.assert_called_once_with(["false", "literal arg"], timeout_ms=12)
        self.assertEqual(sandbox.read_file("/tmp/test"), b"hello")
        sandbox.write_file("/tmp/test", b"hello")
        self.runtime.download_file.assert_called_once_with("/tmp/test")
        self.runtime.upload_file.assert_called_once_with("/tmp/test", b"hello")

    def test_extend_uses_latest_etag_and_adds_time(self):
        sandbox = Sandbox(self.client, self.cleanup, self.runtime, owned=False)
        self.client.get_sandbox.return_value = SandboxVersion({"expires_at": "2026-01-01T00:00:00Z"}, '"3"')
        sandbox.extend(45)
        self.client.get_sandbox.assert_called_once_with(SANDBOX_ID)
        self.client.patch_sandbox.assert_called_once_with(
            SANDBOX_ID, {"expires_at": "2026-01-01T00:00:45Z"}, etag='"3"',
        )

    @unittest.skipUnless(Path("/bin/sh").exists(), "Guest command fixture requires /bin/sh")
    def test_cwd_and_env_are_passed_as_literal_arguments(self):
        sandbox = Sandbox(self.client, self.cleanup, self.runtime, owned=False)
        literal = 'a b;$HOME'
        with tempfile.TemporaryDirectory() as root:
            cwd = Path(root).resolve() / "folder with spaces"
            cwd.mkdir()
            sandbox.run("/bin/sh", ["-c", 'printf "%s\\n" "$PWD" "$VALUE" "$1"; exit 7', "_", literal],
                        cwd=str(cwd), env={"VALUE": literal, "remaining": "0"})
            argv = self.runtime.exec.call_args.args[0]
            self.assertEqual(argv[:2], ["/bin/sh", "-c"])
            self.assertNotIn(literal, argv[2])
            self.assertNotIn(str(cwd), argv[2])
            result = subprocess.run(argv, capture_output=True, text=True)
            self.assertEqual(result.returncode, 7, result.stderr)
            self.assertEqual(result.stdout.splitlines(), [str(cwd), literal, literal])
