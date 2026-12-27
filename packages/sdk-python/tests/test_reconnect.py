import base64
import hashlib
import json
import ssl
import unittest
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from ipaddress import ip_address
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Event, Thread
from time import time

from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.x509.oid import NameOID

from paperplanes import DpopKey, OutcomeUnknownError, PaperplanesClient, PaperplanesError
from test_client import SANDBOX_ID, SANDBOX_PATH, credential, jwt_payload


DATA_PATH = f"/data/v1/sandboxes/{SANDBOX_ID}"
ACCESS_PATH = f"{SANDBOX_PATH}/access-tokens"
API_KEY = "pp_live_fixture.reconnect.secret"
OPS = ["exec", "files:read", "files:write"]


class FixtureHandler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def dispatch(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        status, payload = self.server.reply(self, body)
        if status is None:
            self.close_connection = True
            return
        encoded = payload if isinstance(payload, bytes) else json.dumps(payload).encode()
        self.send_response(status)
        if status == 201:
            self.send_header("ETag", '"1"')
        self.send_header("Content-Length", str(100 if payload == b'{"exit_code":' else len(encoded)))
        self.end_headers()
        if encoded:
            self.wfile.write(encoded)

    do_GET = do_POST = do_PUT = dispatch


class ReconnectTest(unittest.TestCase):
    def server(self, reply, tls=None):
        server = ThreadingHTTPServer(("127.0.0.1", 0), FixtureHandler)
        server.reply = reply
        if tls:
            server.socket = tls.wrap_socket(server.socket, server_side=True)
        thread = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        return f"{'https' if tls else 'http'}://127.0.0.1:{server.server_port}"

    def setup_reconnect(self, old_reply, *, new_reply=None, refresh_reply=None, generation=1, pin_new=True,
                        create=False, lifetime=120):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        directory = Path(temp.name)
        private_key = ec.generate_private_key(ec.SECP256R1())
        name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "127.0.0.1")])
        now = datetime.now(timezone.utc)
        certificate = (x509.CertificateBuilder().subject_name(name).issuer_name(name)
                       .public_key(private_key.public_key()).serial_number(x509.random_serial_number())
                       .not_valid_before(now - timedelta(minutes=1)).not_valid_after(now + timedelta(hours=1))
                       .add_extension(x509.SubjectAlternativeName([x509.IPAddress(ip_address("127.0.0.1"))]), False)
                       .sign(private_key, hashes.SHA256()))
        ca, pem = directory / "cert.pem", directory / "key.pem"
        ca.write_bytes(certificate.public_bytes(serialization.Encoding.PEM))
        pem.write_bytes(private_key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8,
                                                  serialization.NoEncryption()))
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(ca, pem)

        self.key = DpopKey.generate()
        self.control_calls, self.old_calls, self.new_calls = [], [], []
        tokens = {}

        def issue(origin, gen, grant, *, seconds=120, **overrides):
            result = credential(self.key.thumbprint, int(time()) + seconds)
            claims = {**jwt_payload(result["access_token"]), "grant_id": grant, **overrides}
            if gen is not None:
                claims["generation"] = gen
            encoded = base64.urlsafe_b64encode(json.dumps(claims).encode()).rstrip(b"=").decode()
            result.update(origin=origin, access_token=f"stub.{encoded}.stub")
            tokens[result["access_token"]] = origin
            return result

        def data(calls, reply):
            def handle(request, body):
                path = request.path.split("?")[0]
                self.assertTrue(path.startswith(DATA_PATH + "/"))
                if path == DATA_PATH + "/session-challenges":
                    self.assertIsNone(request.headers.get("Authorization"))
                    self.assertEqual(json.loads(body), {"grant_id": "old-grant"})
                else:
                    authorization = request.headers["Authorization"]
                    self.assertTrue(authorization.startswith("DPoP "))
                    token = authorization.removeprefix("DPoP ")
                    origin = f"https://{request.headers['Host']}"
                    self.assertEqual(tokens[token], origin)
                    proof = jwt_payload(request.headers["DPoP"])
                    self.assertEqual(proof["htu"], origin + path)
                    self.assertEqual(proof["htm"], request.command)
                    self.assertEqual(proof["ath"], base64.urlsafe_b64encode(
                        hashlib.sha256(token.encode()).digest()).rstrip(b"=").decode())
                calls.append((request.command, path, body))
                if reply:
                    return reply(request, len(calls))
                if request.command == "GET":
                    return 200, b"new host"
                if request.command == "PUT":
                    return 204, b""
                return 200, {"exit_code": 0, "stdout": "new host"}
            return handle

        self.old = self.server(data(self.old_calls, old_reply), tls)
        self.target = self.server(data(self.new_calls, new_reply), tls)
        def initial():
            return issue(self.old, generation, "old-grant", seconds=lifetime)

        def moved(*, gen=generation + 1, origin=self.target, grant="new-grant", **overrides):
            return issue(origin, gen, grant, **overrides)

        def control(request, body):
            self.assertEqual(request.command, "POST")
            self.assertEqual(request.headers["Authorization"], f"Bearer {API_KEY}")
            header = request.headers["DPoP"].split(".")[0]
            jwk = json.loads(base64.urlsafe_b64decode(header + "=" * (-len(header) % 4)))["jwk"]
            thumbprint = base64.urlsafe_b64encode(hashlib.sha256(
                json.dumps(jwk, sort_keys=True, separators=(",", ":")).encode()).digest()).rstrip(b"=").decode()
            self.assertEqual(thumbprint, self.key.thumbprint)
            self.control_calls.append(request.path)
            if create and request.path == "/v1/sandboxes":
                self.assertEqual(json.loads(body)["access"], {"operations": OPS, "key_thumbprint": self.key.thumbprint})
                return 201, {"id": SANDBOX_ID, "data_origin": self.old, "data": initial()}
            self.assertEqual(request.path, ACCESS_PATH)
            self.assertEqual(json.loads(body), {"operations": OPS})
            if len(self.control_calls) == 1:
                return 200, initial()
            return refresh_reply(initial, moved) if refresh_reply else (200, moved())

        endpoint = self.server(control)
        self.client = PaperplanesClient(api_key=API_KEY, base_url=endpoint + "/v1", allow_insecure_loopback=True,
                                      runtime_origins={origin: str(ca) for origin in
                                                       ([self.old, self.target] if pin_new else [self.old])})
        requested = OPS.copy()
        self.runtime = (self.client.create_sandbox({"profile_id": "agent", "access": {"operations": requested}},
                                                   key=self.key).runtime if create
                        else self.client.exchange_access(SANDBOX_ID, self.key, requested))
        requested.clear()
        return self.runtime

    def test_read_reconnects_on_connection_404_410_and_moved_code(self):
        for status, code in [(None, None), (404, "not_found"), (410, "lease_expired"), (409, "sandbox_moved")]:
            with self.subTest(status=status):
                runtime = self.setup_reconnect(lambda *_: (status, {"code": code}))
                self.assertEqual(runtime.download_file("/fixture"), b"new host")
                binding = runtime.binding
                self.assertEqual((binding.origin, binding.grant_id, binding.generation), (self.target, "new-grant", 2))
                self.assertIs(binding.key, self.key)
                self.assertEqual((len(self.control_calls), len(self.old_calls), len(self.new_calls)), (2, 1, 1))
                self.doCleanups()

    def test_created_handle_reconnects_before_dispatch_when_renewal_fails(self):
        runtime = self.setup_reconnect(lambda *_: (410, {"code": "sandbox_moved"}), create=True, lifetime=3)
        self.assertEqual(runtime.exec(["echo", "fixture"])["stdout"], "new host")
        self.assertEqual([call[1] for call in self.old_calls], [DATA_PATH + "/session-challenges"])
        self.assertEqual([call[1] for call in self.new_calls], [DATA_PATH + "/exec"])
        self.assertEqual(self.control_calls, ["/v1/sandboxes", ACCESS_PATH])

    def test_authenticated_move_response_allows_command_retry(self):
        runtime = self.setup_reconnect(lambda *_: (410, {"code": "sandbox_moved"}))
        self.assertEqual(runtime.exec(["echo", "fixture"])["stdout"], "new host")
        self.assertEqual(self.old_calls, self.new_calls)

    def test_possible_exec_and_upload_effects_are_unknown_after_disconnect(self):
        for operation in ["exec", "upload_file"]:
            with self.subTest(operation=operation):
                runtime = self.setup_reconnect(lambda *_: (200, b'{"exit_code":') if operation == "exec" else (None, b""))
                with self.assertRaises(OutcomeUnknownError) as raised:
                    if operation == "exec":
                        runtime.exec(["change-state"])
                    else:
                        runtime.upload_file("/fixture", b"data")
                error = raised.exception
                self.assertEqual((error.code, error.operation, error.transport), ("outcome_unknown", operation, "connection"))
                self.assertEqual((len(self.control_calls), len(self.old_calls), len(self.new_calls)), (2, 1, 0))
                self.assertEqual(runtime.download_file("/fixture"), b"new host")
                self.doCleanups()

    def test_generic_404_with_a_newer_placement_does_not_replay_write(self):
        runtime = self.setup_reconnect(lambda *_: (404, {"code": "not_found"}))
        with self.assertRaises(OutcomeUnknownError):
            runtime.upload_file("/fixture", b"data")
        self.assertEqual((len(self.old_calls), len(self.new_calls)), (1, 0))
        self.assertEqual(runtime.binding.generation, 2)

    def test_changed_placement_rejects_same_lower_missing_or_invalid_generation_and_wrong_identity(self):
        for overrides in [{"gen": 2}, {"gen": 1}, {"gen": None}, {"gen": True}, {"gen": "3"},
                          {"cnf": {"jkt": "wrong-key"}}, {"sub": "wrong-sandbox"}]:
            with self.subTest(overrides=overrides):
                runtime = self.setup_reconnect(lambda *_: (410, {"code": "sandbox_moved"}), generation=2,
                                               refresh_reply=lambda _, moved: (200, moved(**overrides)))
                with self.assertRaises(PaperplanesError) as raised:
                    runtime.download_file("/fixture")
                self.assertEqual(raised.exception.code, "unexpected_response")
                self.assertEqual(runtime.binding.origin, self.old)
                self.assertEqual(self.new_calls, [])
                self.doCleanups()

    def test_newer_grant_on_same_origin(self):
        runtime = self.setup_reconnect(
            lambda _, count: (410, {"code": "sandbox_moved"}) if count == 1 else (200, b"same host"),
            refresh_reply=lambda _, moved: (200, moved(origin=self.old)),
        )
        self.assertEqual(runtime.download_file("/fixture"), b"same host")
        self.assertEqual((runtime.binding.origin, runtime.binding.grant_id), (self.old, "new-grant"))

    def test_unpinned_destination_is_named_even_if_command_outcome_is_unknown(self):
        runtime = self.setup_reconnect(lambda *_: (None, b""), pin_new=False)
        with self.assertRaises(OutcomeUnknownError) as raised:
            runtime.exec(["change-state"])
        self.assertIn(self.target, str(raised.exception))
        self.assertEqual(raised.exception.reconnect_error.runtime_origin, self.target)
        with self.assertRaises(PaperplanesError) as raised:
            runtime.download_file("/fixture")
        self.assertIn(self.target, str(raised.exception))
        self.assertEqual(self.new_calls, [])

    def test_not_found_is_preserved_when_gone_or_on_unchanged_placement(self):
        for gone in (False, True):
            with self.subTest(gone=gone):
                runtime = self.setup_reconnect(
                    lambda *_: (404, {"code": "not_found"}),
                    refresh_reply=lambda initial, _: (404, {"error": {"code": "not_found"}}) if gone else (200, initial()),
                )
                with self.assertRaises(PaperplanesError) as raised:
                    runtime.download_file("/missing")
                self.assertEqual((raised.exception.code, raised.exception.status), ("not_found", 404))
                self.assertEqual((len(self.control_calls), len(self.old_calls), len(self.new_calls)), (2, 1, 0))
                self.doCleanups()

    def test_late_old_failure_reuses_a_completed_move(self):
        entered = Event(), Event()
        release = Event(), Event()

        def old_reply(_, count):
            entered[count - 1].set()
            self.assertTrue(release[count - 1].wait(5))
            return 410, {"code": "sandbox_moved"}

        runtime = self.setup_reconnect(old_reply)
        with ThreadPoolExecutor(max_workers=2) as pool:
            first = pool.submit(runtime.download_file, "/first")
            self.assertTrue(entered[0].wait(5))
            second = pool.submit(runtime.download_file, "/second")
            self.assertTrue(entered[1].wait(5))
            release[0].set()
            try:
                self.assertEqual(first.result(timeout=5), b"new host")
            finally:
                release[1].set()
            self.assertEqual(second.result(timeout=5), b"new host")
        self.assertEqual((len(self.control_calls), len(self.old_calls), len(self.new_calls)), (2, 2, 2))

    def test_overlapping_failures_share_lookup_and_cannot_follow_second_move(self):
        second_arrived, exchange_arrived, release = Event(), Event(), Event()

        def old_reply(_, count):
            if count == 2:
                second_arrived.set()
            return 410, {"code": "sandbox_moved"}

        def refresh_reply(_, moved):
            exchange_arrived.set()
            self.assertTrue(release.wait(5))
            return 200, moved()

        runtime = self.setup_reconnect(old_reply, new_reply=lambda *_: (410, {"code": "sandbox_moved"}),
                                       refresh_reply=refresh_reply)
        with ThreadPoolExecutor(max_workers=2) as pool:
            first = pool.submit(runtime.download_file, "/first")
            try:
                self.assertTrue(exchange_arrived.wait(5))
                second = pool.submit(runtime.download_file, "/second")
                self.assertTrue(second_arrived.wait(5))
            finally:
                release.set()
            for task in (first, second):
                with self.assertRaises(PaperplanesError) as raised:
                    task.result(timeout=5)
                self.assertEqual(raised.exception.code, "sandbox_moved")
        self.assertEqual((len(self.control_calls), len(self.old_calls), len(self.new_calls)), (2, 2, 2))

    def test_delayed_refresh_cannot_roll_back_newer_explicit_exchange(self):
        exchange_arrived, release = Event(), Event()

        def refresh_reply(_, moved):
            if len(self.control_calls) == 2:
                exchange_arrived.set()
                self.assertTrue(release.wait(5))
                return 200, moved()
            return 200, moved(gen=3, grant="third-grant")

        runtime = self.setup_reconnect(lambda *_: (410, {"code": "sandbox_moved"}), refresh_reply=refresh_reply)
        with ThreadPoolExecutor(max_workers=1) as pool:
            read = pool.submit(runtime.download_file, "/stale")
            try:
                self.assertTrue(exchange_arrived.wait(5))
                newest = self.client.exchange_access(SANDBOX_ID, self.key, OPS)
                self.assertEqual(newest.binding.generation, 3)
                self.assertEqual(newest.download_file("/latest"), b"new host")
            finally:
                release.set()
            with self.assertRaises(PaperplanesError) as raised:
                read.result(timeout=5)
            self.assertEqual(raised.exception.code, "unexpected_response")
        self.assertEqual(runtime.binding.generation, 1)
        self.assertEqual((len(self.control_calls), len(self.new_calls)), (3, 1))
