import base64
import json
import os
import subprocess
import sys
import unittest
from dataclasses import dataclass, field
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from importlib.metadata import version
from queue import Queue
from threading import Thread
from time import time
from unittest.mock import Mock, call, patch

import paperplanes
from paperplanes import (
    CreateRecoveryError, DpopKey, PaperplanesClient, PaperplanesError, RuntimeBinding, RuntimeSandbox, Sandbox,
)
from paperplanes._protocol import Credential, Response


SANDBOX_ID = "8ae687e8-8c99-4df7-8a50-0ec5a5362dc0"
SANDBOX_PATH = f"/v1/sandboxes/{SANDBOX_ID}"
OPERATION_ID = "op_18b276a8-e1b5-43e7-8e2a-1f863c5f7050"
OPERATION_PATH = f"/v1/operations/{OPERATION_ID}"
CREATE_PATH = "/v1/sandboxes"
ORIGIN = "https://runtime.example.invalid"


@dataclass
class Reply:
    status: int | None
    body: dict | bytes = field(default_factory=dict)
    headers: dict = field(default_factory=dict)


class StubHandler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def handle_request(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        self.server.received.append((self.command, self.path, self.headers, body))
        if self.server.replies.empty():
            self.send_error(500, "Unexpected request")
            return
        reply = self.server.replies.get_nowait()
        if reply.status is None:
            self.close_connection = True
            return
        content = reply.body if isinstance(reply.body, bytes) else json.dumps(reply.body).encode()
        if reply.status == 204:
            content = b""
        self.send_response(reply.status)
        self.send_header("Content-Type", "application/json")
        for name, value in {"Content-Length": str(len(content)), **reply.headers}.items():
            self.send_header(name, value)
        self.end_headers()
        self.wfile.write(content)

    do_GET = do_PATCH = do_POST = do_DELETE = handle_request


def error_reply(status, code):
    return Reply(status, {"error": {"code": code, "message": "Untrusted server diagnostics"}})


def pending(retry_after):
    return Reply(202, {"id": OPERATION_ID, "state": "pending"},
                 {"Location": OPERATION_PATH, "Retry-After": retry_after})


def succeeded():
    return Reply(200, {"id": OPERATION_ID, "state": "succeeded", "resource_id": SANDBOX_ID})


def jwt_payload(token):
    payload = token.split(".")[1]
    return json.loads(base64.urlsafe_b64decode(payload + "=" * (-len(payload) % 4)))


def credential(thumbprint, expires, fractional=0):
    claims = {"sub": SANDBOX_ID, "exp": expires, "cnf": {"jkt": thumbprint}, "grant_id": "stub-grant"}
    payload = base64.urlsafe_b64encode(json.dumps(claims).encode()).rstrip(b"=").decode()
    return {
        "token_type": "DPoP", "access_token": f"stub.{payload}.stub", "origin": ORIGIN,
        "expires_at": datetime.fromtimestamp(expires + fractional, timezone.utc).isoformat(),
    }


class ClientTest(unittest.TestCase):
    def setUp(self):
        server = ThreadingHTTPServer(("127.0.0.1", 0), StubHandler)
        server.replies = Queue()
        server.received = []
        thread = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        self.server = server
        self.client = self.new_client()

    def new_client(self, *, api_key="pp_live_fixture.key.secret", **settings):
        return PaperplanesClient(api_key=api_key, allow_insecure_loopback=True,
                                 base_url=f"http://127.0.0.1:{self.server.server_port}/v1", **settings)

    def queue(self, *replies):
        for reply in replies:
            self.server.replies.put(reply)

    def requests(self):
        return [(method, path) for method, path, _, _ in self.server.received]

    def test_control_redirects_are_never_followed(self):
        other = ThreadingHTTPServer(("127.0.0.1", 0), StubHandler)
        other.replies, other.received = Queue(), []
        thread = Thread(target=other.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(other.server_close)
        self.addCleanup(other.shutdown)
        target = f"http://127.0.0.1:{other.server_port}{SANDBOX_PATH}"
        for status in (301, 302, 303, 307, 308):
            with self.subTest(status=status), self.assertRaises(PaperplanesError) as raised:
                self.queue(Reply(status, {}, {"Location": target}))
                self.client.get_sandbox(SANDBOX_ID)
            self.assertEqual((raised.exception.code, raised.exception.status), ("unexpected_response", status))
        self.assertEqual(self.requests(), [("GET", SANDBOX_PATH)] * 5)
        self.assertEqual(other.received, [])

    def test_sandbox_default_options_allow_file_round_trips(self):
        key = DpopKey.generate()
        token = credential(key.thumbprint, int(time()) + 120)
        client = self.new_client(runtime_origins={ORIGIN: None})
        file_contents = b""

        def serve_files(method, path, deadline, headers, body):
            nonlocal file_contents
            payload = json.loads(self.server.received[-1][3])
            operations = payload.get("access", payload)["operations"]
            required = {"GET": "files:read", "PUT": "files:write"}[method]
            if required not in operations:
                return Response(403, {}, b'{"code":"insufficient_scope"}', False)
            if method == "PUT":
                file_contents = body
                return Response(204, {}, b"", False)
            return Response(200, {}, file_contents, False)

        client._data[ORIGIN].request = Mock(side_effect=serve_files)
        self.queue(Reply(201, {"id": SANDBOX_ID, "data_origin": ORIGIN, "data": token}, {"ETag": '"1"'}))
        with patch.dict(os.environ, {}, clear=True), patch("paperplanes.sandbox.PaperplanesClient", return_value=client):
            options = {"api_key": "pp_live_fixture.key.secret", "runtime_origins": {ORIGIN: None}, "key": key}
            with Sandbox.create("agent", **options) as created:
                try:
                    created.write_file("/tmp/fixture", b"created")
                    self.assertEqual(created.read_file("/tmp/fixture"), b"created")
                    self.queue(Reply(200, token))
                    with Sandbox.connect(created.id, **options) as connected:
                        self.assertEqual(connected.read_file("/tmp/fixture"), b"created")
                        connected.write_file("/tmp/fixture", b"connected")
                        self.assertEqual(connected.read_file("/tmp/fixture"), b"connected")
                finally:
                    self.queue(Reply(204))
        self.assertEqual(self.requests(),
                         [("POST", CREATE_PATH), ("POST", f"{SANDBOX_PATH}/access-tokens"), ("DELETE", SANDBOX_PATH)])

    def test_cursor_pages_preserve_additive_fields_and_states(self):
        sandboxes = {"items": [{"id": SANDBOX_ID, "state": "hibernating"}], "next_cursor": "a+/#", "new": True}
        profiles = {"items": [{"id": "agent", "data_operations": ["exec", "future_operation"]}], "next_cursor": None}
        self.queue(Reply(200, sandboxes), Reply(200, profiles))
        self.assertEqual(self.client.list_sandboxes(limit=1, cursor="a+/#", region="us-east-2",
                                                     state="hibernating", profile="agent", workload="work"), sandboxes)
        self.assertEqual(self.client.list_profiles(cursor="a+/#"), profiles)
        self.assertEqual(self.requests(), [
            ("GET", "/v1/sandboxes?limit=1&cursor=a%2B%2F%23&workload=work&state=hibernating&profile=agent&region=us-east-2"),
            ("GET", "/v1/profiles?cursor=a%2B%2F%23"),
        ])

    def test_operation_lookup_and_poll_allow_new_states(self):
        operation = {"id": OPERATION_ID, "state": "queued", "kind": "new_operation", "additional": {"value": 1}}
        self.queue(Reply(200, operation), Reply(202, operation, {"Location": OPERATION_PATH, "Retry-After": "0"}),
                   Reply(200, operation, {"Retry-After": "0"}), succeeded(),
                   Reply(200, {"id": SANDBOX_ID}, {"ETag": '"2"'}))
        self.assertEqual(self.client.get_operation(OPERATION_ID), operation)
        self.assertEqual(self.client.patch_sandbox(SANDBOX_ID, {"metadata": {}}, etag='"1"').etag, '"2"')

    def test_operation_errors_keep_bounded_diagnostics(self):
        self.queue(Reply(200, {"id": OPERATION_ID, "state": "failed",
                               "error": {"code": "future_error", "message": "untrusted diagnostics"}}))
        self.assertEqual(self.client.get_operation(OPERATION_ID)["error"], {"code": "unexpected_response"})
        self.queue(Reply(200, {"id": OPERATION_ID, "state": "succeeded", "resource_id": "wrong"}))
        with self.assertRaises(PaperplanesError):
            self.client.get_operation(OPERATION_ID)
        self.queue(error_reply(400, "future_error"))
        with self.assertRaises(PaperplanesError) as failure:
            self.client.list_profiles()
        self.assertEqual((failure.exception.code, failure.exception.status), ("unexpected_response", 400))

    def test_exchange_access_uses_dpop_nonce_and_checks_credentials(self):
        key = DpopKey.generate()
        token = credential(key.thumbprint, int(time()) + 60)
        token["expires_at"] = token["expires_at"].replace("+00:00", ".123456789Z")
        client = self.new_client(runtime_origins={ORIGIN: None})
        self.queue(Reply(401, {"error": {"code": "use_dpop_nonce"}}, {"DPoP-Nonce": "retry"}),
                   Reply(200, {**token, "new_field": True}))
        runtime = client.exchange_access(SANDBOX_ID, key, ["exec"])
        self.assertEqual(runtime.binding, RuntimeBinding(SANDBOX_ID, ORIGIN, "stub-grant", key))
        self.assertEqual(self.requests(), [("POST", f"{SANDBOX_PATH}/access-tokens")] * 2)
        _, _, headers, body = self.server.received[-1]
        self.assertEqual(jwt_payload(headers["DPoP"])["nonce"], "retry")
        self.assertEqual(json.loads(body), {"operations": ["exec"]})

        for bad in ({**token, "origin": "https://other.example.invalid"}, {**token, "token_type": "Bearer"},
                    credential(DpopKey.generate().thumbprint, int(time()) + 60)):
            with self.subTest(origin=bad["origin"], token_type=bad["token_type"]):
                self.queue(Reply(200, bad))
                with self.assertRaises(PaperplanesError) as raised:
                    client.exchange_access(SANDBOX_ID, key, ["exec"])
                if bad["origin"] != ORIGIN:
                    self.assertIn("https://other.example.invalid", str(raised.exception))
                    self.assertIn("PAPERPLANES_RUNTIME_ORIGIN", str(raised.exception))

    def test_revision_mismatch_surfaces_stale_etag_without_retry(self):
        self.queue(error_reply(409, "revision_mismatch"))
        with self.assertRaises(PaperplanesError) as raised:
            self.client.patch_sandbox(SANDBOX_ID, {"expires_at": "2029-01-01T00:00:00Z"}, etag='"8"')
        self.assertEqual((raised.exception.code, raised.exception.status), ("revision_mismatch", 409))
        self.assertEqual(self.requests(), [("PATCH", SANDBOX_PATH)])
        self.assertEqual(self.server.received[0][2]["If-Match"], '"8"')

    def test_typed_http_errors_do_not_retry(self):
        for status, code in ((400, "invalid_cursor"), (429, "rate_limited"), (503, "service_unavailable")):
            with self.subTest(code=code):
                self.server.received.clear()
                self.queue(error_reply(status, code))
                with self.assertRaises(PaperplanesError) as raised:
                    self.client.get_sandbox(SANDBOX_ID)
                self.assertEqual((raised.exception.code, raised.exception.status), (code, status))
                self.assertNotIn("Untrusted server diagnostics", str(raised.exception))
                self.assertEqual(self.requests(), [("GET", SANDBOX_PATH)])

    def test_capacity_exhausted_create_can_be_explicitly_replayed(self):
        self.queue(error_reply(503, "capacity_exhausted"), Reply(201, {"id": SANDBOX_ID}, {"ETag": '"1"'}))
        placement = {"region": "east", "zone": "east-1a", "host_labels": {"pool": "fast"}}
        with self.assertRaises(CreateRecoveryError) as raised:
            self.client.create_sandbox({"profile_id": "agent", "placement": placement},
                                       idempotency_key="replay/capacity+1")
        failure = raised.exception
        self.assertEqual((failure.code, failure.status), ("capacity_exhausted", 503))
        self.assertIsNone(failure.handle.operation_id)
        self.assertEqual(self.requests(), [("POST", CREATE_PATH)])
        placement["host_labels"]["pool"] = "slow"
        self.assertEqual(self.client.resume_create(failure.handle).sandbox["id"], SANDBOX_ID)
        self.assertEqual(self.requests(), [("POST", CREATE_PATH), ("POST", CREATE_PATH)])
        for _, _, headers, body in self.server.received:
            self.assertEqual(headers["Idempotency-Key"], "replay/capacity+1")
            self.assertEqual(body, failure.handle.body)
            self.assertEqual(json.loads(body)["placement"], {
                "region": "east", "zone": "east-1a", "host_labels": {"pool": "fast"},
            })

    def test_create_rejects_invalid_placement_before_dispatch(self):
        cases = (
            (None, "placement"),
            ({"host_id": "some-host"}, "placement"),
            ({"region": ""}, "region"),
            ({"zone": "east/1"}, "zone"),
            ({"host_labels": []}, "host_labels"),
            ({"host_labels": {1: "value"}}, "label key"),
            ({"host_labels": {"ppr.ignore": "reserved"}}, "label key"),
            ({"host_labels": {"a" * 65: "value"}}, "label key"),
            ({"host_labels": {"key": 1}}, "label value"),
            ({"host_labels": {"key": "😀" * 257}}, "label value"),
            ({"host_labels": {str(i): "value" for i in range(33)}}, "32 labels"),
        )
        for placement, message in cases:
            with self.subTest(message=message), self.assertRaisesRegex(ValueError, message):
                self.client.create_sandbox({"profile_id": "agent", "placement": placement})
        self.assertEqual(self.requests(), [])

    def test_create_reports_no_eligible_host(self):
        self.queue(error_reply(503, "no_eligible_host"))
        with self.assertRaisesRegex(PaperplanesError, "no_eligible_host") as raised:
            self.client.create_sandbox({"profile_id": "agent", "placement": {"zone": "east-1a"}})
        self.assertEqual((raised.exception.code, raised.exception.status), ("no_eligible_host", 503))
        self.assertEqual(self.requests(), [("POST", CREATE_PATH)])

    def test_polling_honors_retry_after_on_each_pending_response(self):
        self.queue(pending("12"), Reply(200, {"id": OPERATION_ID, "state": "pending"}, {"Retry-After": "23"}),
                   Reply(200, {"id": OPERATION_ID, "state": "reconciling"}, {"Retry-After": "0"}),
                   Reply(200, {"id": OPERATION_ID, "state": "pending"}, {"Retry-After": "invalid"}),
                   succeeded(), Reply(200, {"id": SANDBOX_ID}, {"ETag": '"2"'}))
        with patch("paperplanes.client.time.sleep") as sleep:
            updated = self.client.patch_sandbox(SANDBOX_ID, {"metadata": {}}, etag='"1"')
        self.assertEqual(updated.etag, '"2"')
        self.assertEqual(sleep.call_args_list, [call(12), call(23), call(1)])
        self.assertEqual(self.requests(), [("PATCH", SANDBOX_PATH), *[("GET", OPERATION_PATH)] * 4,
                                           ("GET", SANDBOX_PATH)])

    def test_retry_after_beyond_deadline_fails_without_early_poll(self):
        self.queue(pending("9" * 5000))
        with patch("paperplanes.client.time.sleep") as sleep, self.assertRaises(PaperplanesError) as raised:
            self.new_client(timeout_seconds=3).patch_sandbox(SANDBOX_ID, {"metadata": {}}, etag='"1"')
        self.assertEqual(raised.exception.code, "deadline_exceeded")
        sleep.assert_not_called()
        self.assertEqual(self.requests(), [("PATCH", SANDBOX_PATH)])

    def test_create_retries_once_with_same_body_and_idempotency_key(self):
        self.queue(Reply(None), Reply(201, {"id": SANDBOX_ID}, {"ETag": '"1"'}))
        key = "!" + "/+?~" * 31 + "@@@"
        self.assertEqual(len(key), 128)
        result = self.client.create_sandbox({"profile_id": "agent"}, idempotency_key=key)
        self.assertEqual(result.sandbox["id"], SANDBOX_ID)
        self.assertEqual(self.requests(), [("POST", CREATE_PATH), ("POST", CREATE_PATH)])
        for _, _, headers, body in self.server.received:
            self.assertEqual(headers["Idempotency-Key"], key)
            self.assertEqual(body, b'{"profile_id":"agent"}')

    def test_second_connection_failure_returns_recovery_handle(self):
        self.queue(Reply(None), Reply(None))
        with self.assertRaises(CreateRecoveryError) as raised:
            self.client.create_sandbox({"profile_id": "agent"})
        self.assertEqual(raised.exception.transport, "connection")
        self.assertEqual(self.requests(), [("POST", CREATE_PATH), ("POST", CREATE_PATH)])
        self.assertEqual(raised.exception.handle.idempotency_key, self.server.received[0][2]["Idempotency-Key"])
        self.assertIsNone(raised.exception.resource_id)

    def test_interrupted_create_body_is_a_transport_error_with_status(self):
        self.queue(Reply(201, b'{"id":', {"ETag": '"1"', "Content-Length": "100"}))
        with self.assertRaises(CreateRecoveryError) as raised:
            self.client.create_sandbox({"profile_id": "agent"})
        error = raised.exception
        self.assertEqual((error.code, error.status, error.transport), ("transport_error", 201, "connection"))
        self.assertEqual(self.requests(), [("POST", CREATE_PATH)])

        self.queue(Reply(201, {"id": SANDBOX_ID}, {"ETag": '"1"'}))
        self.assertEqual(self.client.resume_create(error.handle).sandbox["id"], SANDBOX_ID)
        self.assertEqual(self.server.received[0][2]["Idempotency-Key"], self.server.received[1][2]["Idempotency-Key"])

    def test_complete_malformed_create_json_is_an_unexpected_response(self):
        self.queue(Reply(201, b'{"id":', {"ETag": '"1"'}))
        with self.assertRaises(CreateRecoveryError) as raised:
            self.client.create_sandbox({"profile_id": "agent"})
        error = raised.exception
        self.assertEqual((error.code, error.status, error.transport), ("unexpected_response", 201, None))
        self.assertEqual(self.requests(), [("POST", CREATE_PATH)])

    def test_rate_limited_create_polling_returns_the_handle_and_retry_delay(self):
        self.queue(pending("0"), Reply(429, {"error": {"code": "rate_limited"}}, {"Retry-After": "17"}))
        with self.assertRaises(CreateRecoveryError) as raised, patch("paperplanes.client.time.sleep") as sleep:
            self.client.create_sandbox({"profile_id": "agent"})
        error = raised.exception
        self.assertEqual((error.code, error.status, error.retry_after_ms), ("rate_limited", 429, 17_000))
        self.assertEqual(error.operation_id, OPERATION_ID)
        self.assertEqual(error.handle.operation_id, OPERATION_ID)
        self.assertEqual(self.requests(), [("POST", CREATE_PATH), ("GET", OPERATION_PATH)])
        sleep.assert_not_called()

        self.queue(succeeded(), Reply(201, {"id": SANDBOX_ID}, {"ETag": '"1"'}))
        self.assertEqual(self.client.resume_create(error.handle).sandbox["id"], SANDBOX_ID)
        self.assertEqual(self.requests()[-2:], [("GET", OPERATION_PATH), ("POST", CREATE_PATH)])

    def test_sandbox_create_returns_rate_limit_without_retry(self):
        client = self.new_client(runtime_origins={ORIGIN: None})
        self.queue(pending("0"), Reply(429, {"error": {"code": "rate_limited"}}, {"Retry-After": "4"}))
        with patch.dict(os.environ, {}, clear=True), patch("paperplanes.sandbox.PaperplanesClient", return_value=client):
            with self.assertRaises(CreateRecoveryError) as raised, patch("paperplanes.client.time.sleep") as sleep:
                Sandbox.create("agent", api_key="pp_live_fixture.key.secret", runtime_origins={ORIGIN: None})
        error = raised.exception
        self.assertEqual((error.code, error.operation_id, error.retry_after_ms), ("rate_limited", OPERATION_ID, 4_000))
        self.assertEqual(error.handle.operation_id, OPERATION_ID)
        self.assertIsNotNone(error.handle.key)
        self.assertEqual(self.requests(), [("POST", CREATE_PATH), ("GET", OPERATION_PATH)])
        sleep.assert_not_called()

    def test_create_recovery_retains_confirmed_id_when_replay_fails(self):
        self.queue(pending("0"), succeeded(), error_reply(503, "service_unavailable"))
        client = self.new_client(runtime_origins={ORIGIN: None})
        with self.assertRaises(CreateRecoveryError) as raised:
            client.create_sandbox({"profile_id": "agent", "access": {"operations": ["exec"]}},
                                  idempotency_key="fixture-recovery-key")
        failure = raised.exception
        self.assertEqual(failure.resource_id, SANDBOX_ID)
        self.assertEqual(failure.handle.resource_id, SANDBOX_ID)
        self.assertEqual(failure.handle.operation_id, OPERATION_ID)
        self.assertIsNotNone(failure.handle.key)
        self.assertEqual(self.requests(), [("POST", CREATE_PATH), ("GET", OPERATION_PATH), ("POST", CREATE_PATH)])

        self.queue(error_reply(503, "service_unavailable"))
        with self.assertRaises(CreateRecoveryError) as resumed:
            client.resume_create(failure.handle)
        self.assertEqual(resumed.exception.resource_id, SANDBOX_ID)
        self.assertIs(resumed.exception.handle.key, failure.handle.key)

        self.queue(succeeded(), Reply(201, {"id": "00000000-0000-0000-0000-000000000001"}, {"ETag": '"1"'}))
        with self.assertRaises(CreateRecoveryError) as wrong_resource:
            client.resume_create(failure.handle)
        self.assertEqual(wrong_resource.exception.code, "unexpected_response")
        self.assertEqual(wrong_resource.exception.resource_id, SANDBOX_ID)

        self.queue(Reply(204))
        delete_key = "pp_live_fixture.delete.secret"
        self.new_client(api_key=delete_key).delete_sandbox(failure.resource_id)
        self.assertEqual(self.requests()[-1], ("DELETE", SANDBOX_PATH))
        self.assertEqual(self.server.received[-1][2]["Authorization"], f"Bearer {delete_key}")

    def test_create_recovery_exposes_confirmed_id_when_runtime_credential_is_invalid(self):
        self.queue(Reply(201, {"id": SANDBOX_ID, "data_origin": ORIGIN}, {"ETag": '"1"'}))
        client = self.new_client(runtime_origins={ORIGIN: None})
        with self.assertRaises(CreateRecoveryError) as raised:
            client.create_sandbox({"profile_id": "agent", "access": {"operations": ["exec"]}})
        self.assertEqual(raised.exception.code, "unexpected_response")
        self.assertEqual(raised.exception.resource_id, SANDBOX_ID)
        self.assertIsNotNone(raised.exception.handle.key)

    def test_pending_create_replay_polls_first_and_keeps_original_signer(self):
        self.queue(pending("0"), error_reply(503, "service_unavailable"))
        client = self.new_client(runtime_origins={ORIGIN: None})
        with self.assertRaises(CreateRecoveryError) as raised:
            client.create_sandbox({"profile_id": "agent", "access": {"operations": ["exec"]}})
        handle = raised.exception.handle
        self.assertEqual(raised.exception.code, "service_unavailable")
        self.assertEqual(handle.operation_id, OPERATION_ID)

        token = credential(handle.key.thumbprint, int(time()) + 120)
        self.queue(succeeded(), Reply(201, {"id": SANDBOX_ID, "data_origin": ORIGIN, "data": token}, {"ETag": '"1"'}))
        result = client.resume_create(handle)
        self.assertEqual(result.runtime.binding.key.thumbprint, handle.key.thumbprint)
        self.assertEqual(self.requests(), [("POST", CREATE_PATH), ("GET", OPERATION_PATH), ("GET", OPERATION_PATH),
                                           ("POST", CREATE_PATH)])
        first, replay = self.server.received[0], self.server.received[-1]
        self.assertEqual(first[3], replay[3])
        self.assertEqual(first[2]["Idempotency-Key"], replay[2]["Idempotency-Key"])
        first_proof, replay_proof = first[2]["DPoP"], replay[2]["DPoP"]
        self.assertEqual(first_proof.split(".")[0], replay_proof.split(".")[0])
        self.assertNotEqual(jwt_payload(first_proof)["jti"], jwt_payload(replay_proof)["jti"])

    def test_idempotency_key_rejects_non_printable_and_oversized_values(self):
        for key in ("", "bad key", "value\n", "é", "x" * 129):
            with self.subTest(key=key), self.assertRaisesRegex(ValueError, "Invalid idempotency key"):
                self.client.prepare_create({"profile_id": "agent"}, idempotency_key=key)
        self.assertEqual(self.requests(), [])

    def test_credential_compares_expiration_in_integer_seconds(self):
        key = DpopKey.generate()
        expires = int(time()) + 120
        self.assertEqual(Credential.parse(credential(key.thumbprint, expires, 0.25), SANDBOX_ID, key).expires, expires)
        with self.assertRaises(PaperplanesError):
            Credential.parse(credential(key.thumbprint, expires, 1.25), SANDBOX_ID, key)

    def test_create_rejects_vcpu_overrides(self):
        for override in ({"vcpu": 0}, {"vcpu_count": 1.5}, {"resources": {"vcpu": 2}}):
            with self.subTest(override=override), self.assertRaisesRegex(ValueError, "Select vCPUs with profile_id"):
                self.client.prepare_create({"profile_id": "agent", **override})
        self.assertEqual(self.requests(), [])

    def test_guest_backpressure_retries_with_fresh_proofs(self):
        key = DpopKey.generate()
        binding = RuntimeBinding(SANDBOX_ID, ORIGIN, "stub-grant", key)
        token = Credential.parse(credential(key.thumbprint, int(time()) + 120), SANDBOX_ID, key)
        transport = Mock()
        transport.request.side_effect = [
            Response(429, {"retry-after": "2"}, b'{"code":"guest_queue_full"}', False),
            Response(503, {"retry-after": "3"}, b'{"code":"guest_queue_timeout"}', False),
            Response(200, {}, b'{"exit_code":0}', False),
            Response(503, {"retry-after": "0"}, b'{"code":"result_unavailable"}', False),
        ]
        runtime = RuntimeSandbox(binding, transport, token)
        with patch("paperplanes.client.time.sleep") as sleep:
            self.assertEqual(runtime.exec(["true"]), {"exit_code": 0})
            self.assertEqual(sleep.call_args_list, [call(2), call(3)])
            with self.assertRaises(PaperplanesError) as raised:
                runtime.exec(["true"])
            self.assertEqual(raised.exception.code, "result_unavailable")
            self.assertEqual(sleep.call_count, 2)
        self.assertEqual(transport.request.call_count, 4)
        self.assertEqual(len({jwt_payload(item.args[3]["DPoP"])["jti"] for item in transport.request.call_args_list}), 4)

    def test_sleep_and_wake_send_an_empty_post_and_keep_refusal_codes(self):
        key = DpopKey.generate()
        binding = RuntimeBinding(SANDBOX_ID, ORIGIN, "stub-grant", key)
        token = Credential.parse(credential(key.thumbprint, int(time()) + 600), SANDBOX_ID, key)
        transport = Mock()
        transport.request.side_effect = [
            Response(200, {}, b'{"state":"asleep","boot":1}', False),
            Response(200, {}, b'{"state":"awake","boot":1,"started_from_disk":false}', False),
            Response(409, {}, b'{"code":"sandbox_in_use"}', False),
            Response(409, {}, b'{"code":"sleep_unavailable"}', False),
        ]
        runtime = RuntimeSandbox(binding, transport, token)
        self.assertEqual(runtime.sleep(), {"state": "asleep", "boot": 1})
        self.assertFalse(runtime.wake()["started_from_disk"])
        for code in ("sandbox_in_use", "sleep_unavailable"):
            with self.assertRaises(PaperplanesError) as raised:
                runtime.sleep()
            self.assertEqual((raised.exception.code, raised.exception.status), (code, 409))
        self.assertEqual([item.args[:2] for item in transport.request.call_args_list][:2], [
            ("POST", f"/data/v1/sandboxes/{SANDBOX_ID}/sleep"), ("POST", f"/data/v1/sandboxes/{SANDBOX_ID}/wake"),
        ])
        self.assertIsNone(transport.request.call_args.args[4])

    def test_lease_expiry_preserves_the_original_runtime_binding(self):
        key = DpopKey.generate()
        binding = RuntimeBinding(SANDBOX_ID, ORIGIN, "stub-grant", key)
        transport = Mock()
        transport.request.return_value = Response(410, {}, b'{"code":"lease_expired"}', False)
        runtime = RuntimeSandbox(binding, transport)
        with self.assertRaises(PaperplanesError) as raised:
            runtime.exec(["true"])
        self.assertEqual(raised.exception.code, "lease_expired")
        self.assertIs(runtime.binding, binding)
        self.assertIs(runtime.binding.key, key)

    def test_reported_version_matches_package_metadata(self):
        self.assertEqual(paperplanes.__version__, version("paperplanes-sdk"))

    def test_import_works_when_package_metadata_is_unavailable(self):
        result = subprocess.run([sys.executable, "-B", "-c", """
from importlib import metadata
from unittest.mock import patch

with patch.object(metadata, "version", side_effect=metadata.PackageNotFoundError("paperplanes-sdk")):
    import paperplanes
assert paperplanes.__version__ == "0+unknown"
"""], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
