import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, call, patch

from paperplanes import (
    CreateHandle, CreateRecoveryError, CreatedSandbox, DpopKey, PaperplanesClient, PaperplanesError, Placement, RuntimeBinding, Sandbox,
    SandboxVersion,
)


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
        self.client.open_runtime.return_value = self.runtime

    def test_create_and_connect_have_different_context_ownership(self):
        with patch("paperplanes.sandbox.PaperplanesClient", side_effect=[self.client, self.cleanup] * 2) as factory:
            with patch.dict(os.environ, {"PAPERPLANES_API_KEY": "pp_live_fixture.work.secret",
                                         "PAPERPLANES_DELETE_KEY": "pp_live_fixture.delete.secret",
                                         "PAPERPLANES_RUNTIME_ORIGIN": ORIGIN,
                                         "PAPERPLANES_PROFILE": "agent-small"}, clear=True):
                with Sandbox.create(timeout_seconds=60) as created:
                    self.assertEqual(created.id, SANDBOX_ID)
                    created.close()
                    self.cleanup.delete_sandbox.assert_not_called()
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

    def test_create_forwards_placement(self):
        placement: Placement = {"region": "east", "zone": "east-1a", "host_labels": {"pool": "fast"}}
        with patch.dict(os.environ, {}, clear=True), patch("paperplanes.sandbox.PaperplanesClient",
                                                           return_value=self.client):
            Sandbox.create("agent", api_key="fixture", runtime_origins={ORIGIN: None}, placement=placement)
        self.client.create_sandbox.assert_called_once_with({
            "profile_id": "agent", "access": {"operations": ["exec", "files:read", "files:write"]},
            "placement": placement,
        }, key=None)

    def test_create_and_connect_honor_explicit_file_scope(self):
        with patch.dict(os.environ, {}, clear=True), patch("paperplanes.sandbox.PaperplanesClient",
                                                           return_value=self.client):
            key = DpopKey.generate()
            options = {"api_key": "fixture", "runtime_origins": {ORIGIN: None}, "key": key}
            Sandbox.create("agent", operations=["files:read"], **options)
            self.client.create_sandbox.assert_called_once_with(
                {"profile_id": "agent", "access": {"operations": ["files:read"]}}, key=key,
            )
            Sandbox.connect(SANDBOX_ID, operations=["files:read"], **options)
            self.client.exchange_access.assert_called_once_with(SANDBOX_ID, key, ["files:read"])

    def test_caller_can_clean_up_when_context_creation_fails(self):
        handle = CreateHandle("https://api.paperplanes.sh/v1", "pp_live_fixture", 0, "attempt", b"{}",
                              DpopKey.generate(), "op_fixture", resource_id=SANDBOX_ID)
        self.client.create_sandbox.side_effect = CreateRecoveryError(handle, PaperplanesError("service_unavailable"))
        with patch.dict(os.environ, {"PAPERPLANES_API_KEY": "pp_live_fixture.work.secret",
                                     "PAPERPLANES_DELETE_KEY": "pp_live_fixture.delete.secret"}, clear=True), patch(
            "paperplanes.sandbox.PaperplanesClient", side_effect=[self.client, self.cleanup],
        ):
            with self.assertRaises(CreateRecoveryError) as failure:
                with Sandbox.create("agent", runtime_origins={ORIGIN: None}):
                    self.fail("The context body must not run after a failed create")
        self.cleanup.delete_sandbox.assert_not_called()
        self.assertEqual(failure.exception.resource_id, SANDBOX_ID)
        self.assertIs(failure.exception.handle, handle)

    def test_environment_work_key_cannot_follow_an_endpoint_override(self):
        with patch.dict(os.environ, {"PAPERPLANES_API_KEY": "pp_live_fixture.work.secret",
                                     "PAPERPLANES_BASE_URL": "https://control.example.invalid/v1"}, clear=True), patch(
            "paperplanes.sandbox.PaperplanesClient",
        ) as factory:
            with self.assertRaisesRegex(ValueError, "api_key"):
                Sandbox.create("agent", base_url="https://other.example.invalid/v1", runtime_origins={ORIGIN: None})
            with self.assertRaisesRegex(ValueError, "base_url"):
                Sandbox.create("agent", api_key="pp_live_example.work.secret", runtime_origins={ORIGIN: None})
            factory.assert_not_called()

    def test_environment_delete_key_does_not_follow_explicit_endpoint(self):
        with patch.dict(os.environ, {"PAPERPLANES_DELETE_KEY": "pp_live_fixture.delete.secret"}, clear=True), patch(
            "paperplanes.sandbox.PaperplanesClient", return_value=self.client,
        ) as factory:
            sandbox = Sandbox.create("agent", api_key="pp_live_fixture.work.secret",
                                     base_url="https://other.example.invalid/v1", runtime_origins={ORIGIN: None})
            sandbox.kill()
            factory.assert_called_once_with(api_key="pp_live_fixture.work.secret",
                                            base_url="https://other.example.invalid/v1", runtime_origins={ORIGIN: None},
                                            ca_file=None)
            self.client.delete_sandbox.assert_called_once_with(SANDBOX_ID)

    def test_delete_key_must_belong_to_the_work_account(self):
        with patch.dict(os.environ, {"PAPERPLANES_API_KEY": "pp_live_fixture.work.secret",
                                     "PAPERPLANES_DELETE_KEY": "pp_live_other.delete.secret"}, clear=True), patch(
            "paperplanes.sandbox.PaperplanesClient",
        ) as factory:
            with self.assertRaisesRegex(ValueError, "different Paperplanes account"):
                Sandbox.create("agent", runtime_origins={ORIGIN: None})
            with self.assertRaisesRegex(ValueError, "different Paperplanes account"):
                Sandbox.create("agent", delete_key="pp_live_other.delete.secret", runtime_origins={ORIGIN: None})
            factory.assert_not_called()

    def test_create_requires_an_explicit_profile(self):
        with patch.dict(os.environ, {"PAPERPLANES_API_KEY": "fixture", "PAPERPLANES_RUNTIME_ORIGIN": ORIGIN},
                        clear=True), patch("paperplanes.sandbox.PaperplanesClient") as factory:
            with self.assertRaisesRegex(ValueError, "PAPERPLANES_PROFILE"):
                Sandbox.create()
            factory.assert_not_called()

    def test_connect_reopens_saved_binding_without_control_requests(self):
        binding = self.runtime.binding
        with patch.dict(os.environ, {"PAPERPLANES_RUNTIME_ORIGIN": "https://ignored.example.invalid"},
                        clear=True), patch("paperplanes.sandbox.PaperplanesClient", return_value=self.client) as factory:
            with Sandbox.connect(SANDBOX_ID, binding=binding, api_key="fixture",
                                 runtime_origins={ORIGIN: "private-ca.pem"}) as connected:
                self.assertIs(connected.get_binding(), binding)
            self.assertEqual(factory.call_args.kwargs["runtime_origins"], {ORIGIN: "private-ca.pem"})
            self.client.open_runtime.assert_called_once_with(binding)
            self.client.exchange_access.assert_not_called()
            self.client.get_sandbox.assert_not_called()
            self.client.delete_sandbox.assert_not_called()
            with self.assertRaisesRegex(ValueError, "different sandbox"):
                Sandbox.connect("some-other-sandbox", binding=binding)
            with self.assertRaisesRegex(ValueError, "exactly one"):
                Sandbox.connect(SANDBOX_ID, binding=binding, key=DpopKey.generate())

    def test_a_listed_address_allows_only_itself_and_its_extra_server(self):
        main = "https://sandboxes.example.com"
        key = DpopKey.generate()

        def allowed(pin, origin, base_url="https://api.example.invalid/v1"):
            options = {"api_key": "fixture", "base_url": base_url, "runtime_origins": {pin: None}}
            binding = RuntimeBinding(SANDBOX_ID, origin, "fixture-grant", key)
            answers = []
            for connect in (lambda: PaperplanesClient(**options).open_runtime(binding),
                            lambda: Sandbox.connect(SANDBOX_ID, binding=binding, **options)):
                try:
                    connect()
                    answers.append(True)
                except (ValueError, PaperplanesError):
                    answers.append(False)
            self.assertEqual(answers[0], answers[1])
            return answers[0]

        with patch.dict(os.environ, {}, clear=True):
            for pin, origin in ((main, main), (main, "https://extra.sandboxes.example.com"),
                                (main + ":8443", "https://extra.sandboxes.example.com:8443"),
                                (main, main + ":443"), (main + ":443", main), (main + "/", main), (main, main + "/"),
                                (main, "https://extra.sandboxes.example.com:443"),
                                (main + ":443", "https://extra.sandboxes.example.com"),
                                (main + "/", "https://extra.sandboxes.example.com"),
                                ("https://[::1]", "https://[::1]:443")):
                self.assertTrue(allowed(pin, origin), (pin, origin))
            for pin, origin in (*((main, origin) for origin in (
                "https://extra-sandboxes.example.com", "https://extrasandboxes.example.com",
                "https://other.sandboxes.example.com", "https://extra.sandboxes.example.com.evil.com",
                "https://evil.com/extra.sandboxes.example.com", "https://extra.sandboxes.example.com@evil.com",
                "https://extra.sandboxes.example.com:8443", "https://extra.sandboxes.example.com//",
                "https://extra.sandboxes.example.com:443.evil.com", "http://extra.sandboxes.example.com",
                "https://extra.sandboxes.example.com.", "https://EXTRA.sandboxes.example.com",
                "https://extra.Sandboxes.example.com", "https://extra.sandboxes.example.com\n",
                "https://extra.extra.sandboxes.example.com", "https://a.extra.sandboxes.example.com",
                "https://extra.example.com", "https://example.com", "https://extra.sandboxesxexample.com")),
                ("https://extra.sandboxes.example.com", main),
                ("https://extra.sandboxes.example.com", "https://extra.extra.sandboxes.example.com"),
                ("https://127.0.0.1", "https://extra.127.0.0.1"), ("https://[::1]", "https://extra.[::1]"),
                ("https://localhost", "https://extra.localhost"),
                ("https://dev.localhost:8443", "https://extra.dev.localhost:8443"),
                ("https://sandboxes.example.com.", "https://extra.sandboxes.example.com."),
            ):
                self.assertFalse(allowed(pin, origin), (pin, origin))
            # The account key belongs to the control API, so that address never becomes a sandbox server.
            extra = "https://extra.sandboxes.example.com"
            for control, origin in ((extra, extra), (extra, extra + ":443"), (extra + ":443", extra)):
                client = PaperplanesClient(api_key="fixture", base_url=control + "/v1", runtime_origins={main: None})
                self.assertIsNone(client._runtime_transport(origin), (control, origin))
            for spelling in ("", "/", ":443"):
                with self.assertRaisesRegex(ValueError, "separate origins"):
                    PaperplanesClient(api_key="fixture", base_url=main + "/v1", runtime_origins={main + spelling: None})

            # Proofs keep the address as the server enrolled it.
            for origin, kept in ((main + ":443", main + ":443"), (extra + "/", extra)):
                client = PaperplanesClient(api_key="fixture", runtime_origins={main: None})
                binding = RuntimeBinding(SANDBOX_ID, origin, "fixture-grant", key)
                self.assertEqual(client.open_runtime(binding).binding.origin, kept)

    def test_connect_names_the_unpinned_origin_without_exchanging_access(self):
        self.client.get_sandbox.return_value = SandboxVersion({"data_origin": ORIGIN}, '"1"')
        with patch.dict(os.environ, {}, clear=True), patch("paperplanes.sandbox.PaperplanesClient",
                                                           return_value=self.client):
            for options in ({"key": DpopKey.generate()}, {"binding": self.runtime.binding}):
                with self.subTest(options=tuple(options)), self.assertRaises(PaperplanesError) as raised:
                    Sandbox.connect(SANDBOX_ID, api_key="fixture", **options)
                self.assertEqual(raised.exception.runtime_origin, ORIGIN)
                self.assertIn(ORIGIN, str(raised.exception))
                self.assertIn("PAPERPLANES_RUNTIME_ORIGIN", str(raised.exception))
            self.client.get_sandbox.assert_called_once_with(SANDBOX_ID)
            self.client.exchange_access.assert_not_called()
            self.client.open_runtime.assert_not_called()

    def test_close_disables_guest_calls_without_deleting(self):
        sandbox = Sandbox(self.client, self.cleanup, self.runtime, owned=True)
        sandbox.close()
        with self.assertRaisesRegex(ValueError, "closed"):
            sandbox.run("true")
        self.runtime.exec.assert_not_called()
        self.cleanup.delete_sandbox.assert_not_called()
        sandbox.kill()
        self.cleanup.delete_sandbox.assert_called_once_with(SANDBOX_ID)

    def test_context_preserves_body_exception_when_deletion_fails(self):
        for body_error in (RuntimeError("body failed"), KeyboardInterrupt()):
            with self.subTest(error=type(body_error)):
                sandbox = Sandbox(self.client, self.cleanup, self.runtime, owned=True)
                self.cleanup.delete_sandbox.side_effect = PaperplanesError("service_unavailable")
                with self.assertLogs("paperplanes.sandbox", level="ERROR") as report:
                    with self.assertRaises(type(body_error)) as raised:
                        with sandbox:
                            raise body_error
                self.assertIs(raised.exception, body_error)
                self.assertIn(SANDBOX_ID, report.output[0])
                self.assertIn("service_unavailable", report.output[0])
                with self.assertRaisesRegex(ValueError, "closed"):
                    sandbox.run("true")

    def test_context_raises_delete_error_with_sandbox_id_after_success(self):
        sandbox = Sandbox(self.client, self.cleanup, self.runtime, owned=True)
        delete_error = PaperplanesError("service_unavailable", status=503)
        self.cleanup.delete_sandbox.side_effect = delete_error
        with self.assertRaises(PaperplanesError) as raised:
            with sandbox:
                pass
        self.assertIs(raised.exception, delete_error)
        self.assertIn(SANDBOX_ID, str(raised.exception))
        self.assertEqual((raised.exception.code, raised.exception.status), ("service_unavailable", 503))
        with self.assertRaisesRegex(ValueError, "closed"):
            sandbox.run("true")

    def test_control_ca_is_used_for_work_and_delete_clients(self):
        work_key = "pp_live_fixture.work.secret"
        delete_key = "pp_live_fixture.delete.secret"
        base_url = "https://control.example.invalid/v1"
        options = {"api_key": work_key, "delete_key": delete_key, "base_url": base_url,
                   "control_ca_file": "control-ca.pem", "runtime_origins": {ORIGIN: "runtime-ca.pem"}}
        for mode in ("create", "connect"):
            with self.subTest(mode=mode), patch.dict(os.environ, {}, clear=True), patch(
                "paperplanes.sandbox.PaperplanesClient", side_effect=[self.client, self.cleanup],
            ) as factory:
                if mode == "create":
                    Sandbox.create("agent", **options)
                else:
                    Sandbox.connect(SANDBOX_ID, binding=self.runtime.binding, **options)
                self.assertEqual(factory.call_args_list, [
                    call(api_key=work_key, base_url=base_url, runtime_origins={ORIGIN: "runtime-ca.pem"},
                         ca_file="control-ca.pem"),
                    call(api_key=delete_key, base_url=base_url, ca_file="control-ca.pem"),
                ])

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

    def test_sleep_and_wake_delegate_until_the_handle_closes(self):
        sandbox = Sandbox(self.client, self.cleanup, self.runtime, owned=False)
        self.runtime.sleep.return_value = {"state": "asleep", "boot": 1}
        self.runtime.wake.return_value = {"state": "awake", "boot": 1, "started_from_disk": False}
        self.assertEqual(sandbox.sleep()["state"], "asleep")
        self.assertEqual(sandbox.wake()["state"], "awake")
        sandbox.close()
        for call_power in (sandbox.sleep, sandbox.wake):
            with self.assertRaises(ValueError):
                call_power()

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
