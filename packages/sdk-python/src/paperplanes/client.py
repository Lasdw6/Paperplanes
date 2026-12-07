"""Synchronous client for Paperplanes' hosted sandbox and direct data APIs."""

import json
import time
from dataclasses import dataclass, replace
from urllib.parse import urlencode
from uuid import uuid4

from ._protocol import (
    ETAG, IDENTIFIER, SANDBOX_ID, Credential, DpopKey, PaperplanesError, Response, Transport,
    checked_origin, epoch, json_bytes, matches, server_error, with_nonce,
)


_IDEMPOTENCY_KEY = r"[!-~]{1,128}"
_MAX_RETRY_DELAY_SECONDS = 2_147_483_647 / 1000


@dataclass(frozen=True, repr=False)
class RuntimeBinding:
    sandbox_id: str
    origin: str
    grant_id: str
    key: DpopKey


@dataclass(frozen=True, repr=False)
class CreateHandle:
    base_url: str
    account: str
    prepared_at: float
    idempotency_key: str
    body: bytes
    key: DpopKey | None
    operation_id: str | None = None


class CreateRecoveryError(PaperplanesError):
    def __init__(self, handle: CreateHandle, error: PaperplanesError):
        self.handle = handle
        super().__init__(error.code, status=error.status, transport=error.transport)


@dataclass(frozen=True)
class SandboxVersion:
    sandbox: dict
    etag: str


@dataclass(frozen=True)
class CreatedSandbox(SandboxVersion):
    runtime: "RuntimeSandbox | None"


def _version(response: Response, status: int) -> SandboxVersion:
    response.expect(status)
    etag = response.headers.get("etag")
    sandbox = response.json()
    if not matches(SANDBOX_ID, sandbox.get("id")) or not matches(ETAG, etag):
        raise PaperplanesError("unexpected_response", status=status)
    return SandboxVersion(sandbox, etag)


def _sandbox_path(sandbox_id: str) -> str:
    if not matches(SANDBOX_ID, sandbox_id):
        raise ValueError("Invalid sandbox ID")
    return f"sandboxes/{sandbox_id}"


def _operation_path(operation_id: str) -> str:
    if not matches(IDENTIFIER, operation_id):
        raise PaperplanesError("unexpected_response")
    return f"operations/{operation_id}"


def _pending(response: Response) -> str:
    operation = response.json()
    operation_id = operation.get("id")
    if (response.headers.get("location") != "/v1/" + _operation_path(operation_id)
            or operation.get("state") not in ("pending", "reconciling")):
        raise PaperplanesError("unexpected_response", status=202)
    return operation_id


def _wait(response: Response, deadline: float) -> None:
    retry = response.headers.get("retry-after", "1")
    seconds = min(float(retry), _MAX_RETRY_DELAY_SECONDS) if matches(r"[0-9]+", retry) else 1
    if time.monotonic() + seconds >= deadline:
        raise PaperplanesError("deadline_exceeded")
    if seconds:
        time.sleep(seconds)


class PaperplanesClient:
    def __init__(self, *, api_key: str, base_url: str = "https://api.paperplanes.sh/v1",
                 runtime_origins: dict[str, str | None] | None = None, ca_file: str | None = None,
                 timeout_seconds: float = 300, allow_insecure_loopback: bool = False):
        if not matches(r"[!-~]+", api_key):
            raise ValueError("An account API key is required")
        self._api_key = api_key
        self._account = api_key.split(".")[0] if matches(r"pp_live_[\w-]+\.[\w-]+\.[\w-]+", api_key) else None
        self._base_url = base_url.removesuffix("/")
        if not self._base_url.endswith("/v1"):
            raise ValueError("The control base URL must end in /v1")
        self._origin = checked_origin(self._base_url[:-3], insecure_loopback=allow_insecure_loopback)
        if not 0 < timeout_seconds <= 3600:
            raise ValueError("Supply a lifecycle timeout between zero and 3600 seconds")
        self._timeout = timeout_seconds
        self._control = Transport(self._origin, ca_file, control=True)
        self._data = {}
        for origin, ca in (runtime_origins or {}).items():
            checked_origin(origin)
            if origin == self._origin or origin.removesuffix(":443") == self._origin.removesuffix(":443"):
                raise ValueError("The runtime and control API require separate origins")
            self._data[origin] = Transport(origin, ca)
        self._attempts: dict[str, CreateHandle] = {}

    def _send(self, method: str, route: str, deadline: float, *, body: bytes | None = None,
              headers: dict[str, str] | None = None, key: DpopKey | None = None) -> Response:
        path = f"/v1/{route}"
        request_headers = {"Authorization": f"Bearer {self._api_key}", **(headers or {})}
        if body is not None:
            request_headers["Content-Type"] = "application/json"

        def send(nonce):
            if key is not None:
                request_headers["DPoP"] = key.proof(method, self._origin + path.split("?")[0], nonce=nonce)
            return self._control.request(method, path, deadline, request_headers, body)

        return with_nonce(send) if key is not None else send(None)

    def _poll(self, operation_id: str, deadline: float, response: Response | None = None) -> str:
        route = _operation_path(operation_id)
        while True:
            if response is not None:
                _wait(response, deadline)
            response = self._send("GET", route, deadline)
            response.expect(200)
            operation = response.json()
            if operation.get("id") != operation_id:
                raise PaperplanesError("unexpected_response")
            state = operation.get("state")
            if state == "failed":
                raise server_error(operation.get("error"))
            if state == "succeeded" and matches(SANDBOX_ID, operation.get("resource_id")):
                return operation["resource_id"]
            if state not in ("pending", "reconciling"):
                raise PaperplanesError("unexpected_response")

    def prepare_create(self, input: dict, *, idempotency_key: str | None = None,
                       key: DpopKey | None = None) -> CreateHandle:
        if not self._account:
            raise ValueError("Create requires an account API key with an account locator")
        if idempotency_key is not None and not matches(_IDEMPOTENCY_KEY, idempotency_key):
            raise ValueError("Invalid idempotency key")
        body = json.loads(json_bytes(input))
        if not matches(IDENTIFIER, body.get("profile_id")):
            raise ValueError("A profile ID is required")
        if any(field in body for field in ("vcpu", "vcpu_count", "resources")):
            raise ValueError("Select vCPUs with profile_id")
        previous = self._attempts.get(idempotency_key)
        if "access" in body:
            if not self._data:
                raise ValueError("Pin a runtime HTTPS origin before requesting data access")
            if not isinstance(body["access"], dict) or "key_thumbprint" in body["access"]:
                raise ValueError("Pass access operations and let the SDK bind the DPoP key")
            key = key or (previous.key if previous else None) or DpopKey.generate()
            body["access"]["key_thumbprint"] = key.thumbprint
        elif key is not None:
            raise ValueError("Use a DPoP key with a data access request")
        data = json_bytes(body)
        if previous:
            if json.loads(previous.body) != body:
                raise ValueError("The idempotency key belongs to a different create request or signer")
            return previous
        handle = CreateHandle(self._base_url, self._account, time.time(), idempotency_key or str(uuid4()), data, key)
        if idempotency_key is not None:
            self._attempts[idempotency_key] = handle
        return handle

    def create_sandbox(self, input: dict, *, idempotency_key: str | None = None,
                       key: DpopKey | None = None) -> CreatedSandbox:
        return self.resume_create(self.prepare_create(input, idempotency_key=idempotency_key, key=key))

    def resume_create(self, handle: CreateHandle) -> CreatedSandbox:
        if handle.base_url != self._base_url or handle.account != self._account:
            raise ValueError("The create handle belongs to a different account or control endpoint")
        if not matches(_IDEMPOTENCY_KEY, handle.idempotency_key):
            raise ValueError("Invalid idempotency key")
        request = json.loads(handle.body)
        if "access" in request and (not self._data or not handle.key
                                    or request["access"]["key_thumbprint"] != handle.key.thumbprint):
            raise ValueError("Create recovery requires the original key and a pinned runtime origin")
        expires = handle.prepared_at + 86400
        now = time.time()
        if not handle.prepared_at <= now < expires:
            raise PaperplanesError("create_replay_expired")
        deadline = time.monotonic() + min(self._timeout, expires - now)
        recovery = handle

        def post():
            if time.time() >= expires:
                raise PaperplanesError("create_replay_expired")
            return self._send("POST", "sandboxes", deadline, body=handle.body, key=handle.key,
                              headers={"Idempotency-Key": handle.idempotency_key})

        def send() -> Response:
            try:
                return post()
            except PaperplanesError as error:
                if error.transport != "connection" or time.monotonic() >= deadline:
                    raise
                return post()

        try:
            target = self._poll(handle.operation_id, deadline) if handle.operation_id else None
            response = send()
            if response.status == 202:
                operation_id = _pending(response)
                if handle.operation_id and handle.operation_id != operation_id:
                    raise PaperplanesError("unexpected_response", status=202)
                recovery = replace(handle, operation_id=operation_id)
                if handle.idempotency_key in self._attempts:
                    self._attempts[handle.idempotency_key] = recovery
                target = self._poll(operation_id, deadline, response)
                response = send()
            result = _version(response, 201)
            sandbox = result.sandbox
            data = sandbox.pop("data", None)
            if target and target != sandbox["id"]:
                raise PaperplanesError("unexpected_response", status=201)
            runtime = self._connect(sandbox, data, handle.key) if handle.key else None
            return CreatedSandbox(sandbox, result.etag, runtime)
        except PaperplanesError as error:
            if error.code == "capacity_exhausted":
                recovery = replace(recovery, operation_id=None)
                if handle.idempotency_key in self._attempts:
                    self._attempts[handle.idempotency_key] = recovery
            raise CreateRecoveryError(recovery, error) from None

    def get_sandbox(self, sandbox_id: str) -> SandboxVersion:
        result = _version(self._send("GET", _sandbox_path(sandbox_id), time.monotonic() + self._timeout), 200)
        if result.sandbox["id"] != sandbox_id:
            raise PaperplanesError("unexpected_response")
        return result

    def patch_sandbox(self, sandbox_id: str, patch: dict, *, etag: str) -> SandboxVersion:
        if not matches(ETAG, etag):
            raise ValueError("A strong sandbox ETag is required")
        route = _sandbox_path(sandbox_id)
        deadline = time.monotonic() + self._timeout
        response = self._send("PATCH", route, deadline, body=json_bytes(patch), headers={"If-Match": etag})
        if response.status == 202:
            if self._poll(_pending(response), deadline, response) != sandbox_id:
                raise PaperplanesError("unexpected_response")
            response = self._send("GET", route, deadline)
        result = _version(response, 200)
        if result.sandbox["id"] != sandbox_id:
            raise PaperplanesError("unexpected_response")
        return result

    def delete_sandbox(self, sandbox_id: str) -> None:
        deadline = time.monotonic() + self._timeout
        response = self._send("DELETE", _sandbox_path(sandbox_id), deadline)
        if response.status == 202:
            if self._poll(_pending(response), deadline, response) != sandbox_id:
                raise PaperplanesError("unexpected_response")
        else:
            response.expect(204)

    def _connect(self, sandbox: dict, data: object, key: DpopKey) -> "RuntimeSandbox":
        if not isinstance(data, dict) or not isinstance(data.get("origin"), str):
            raise PaperplanesError("unexpected_response")
        origin = data["origin"]
        if origin != sandbox.get("data_origin") or origin not in self._data:
            raise PaperplanesError("unexpected_response")
        token = Credential.parse(data, sandbox["id"], key)
        binding = RuntimeBinding(sandbox["id"], origin, token.grant_id, key)
        return RuntimeSandbox(binding, self._data[origin], token)

    def open_runtime(self, binding: RuntimeBinding) -> "RuntimeSandbox":
        _sandbox_path(binding.sandbox_id)
        if binding.origin not in self._data or not matches(IDENTIFIER, binding.grant_id):
            raise ValueError("The continuation binding requires a pinned origin and a valid grant ID")
        return RuntimeSandbox(binding, self._data[binding.origin])


class RuntimeSandbox:
    def __init__(self, binding: RuntimeBinding, transport: Transport, token: Credential | None = None):
        self.binding = binding
        self._transport = transport
        self._token = token

    def _path(self, route: str) -> str:
        return f"/data/v1/sandboxes/{self.binding.sandbox_id}/{route}"

    def renew(self) -> None:
        self._renew(time.monotonic() + 30)

    def _renew(self, deadline: float) -> None:
        body = json_bytes({"grant_id": self.binding.grant_id})
        headers = {"Content-Type": "application/json"}
        response = self._transport.request("POST", self._path("session-challenges"), deadline, headers, body)
        response.expect(200, 201)
        challenge = response.json()
        nonce = challenge.get("nonce")
        try:
            if (not matches(r"[A-Za-z0-9_-]+", nonce) or response.headers.get("dpop-nonce") != nonce
                    or epoch(challenge["expires_at"]) <= time.time()):
                raise ValueError()
        except (AttributeError, KeyError, ValueError, TypeError, OverflowError):
            raise PaperplanesError("unexpected_response") from None
        path = self._path("sessions")
        headers["DPoP"] = self.binding.key.proof("POST", self.binding.origin + path, nonce=nonce)
        response = self._transport.request("POST", path, deadline, headers, body)
        response.expect(200, 201)
        token = Credential.parse(response.json(), self.binding.sandbox_id, self.binding.key)
        if token.grant_id != self.binding.grant_id:
            raise PaperplanesError("unexpected_response")
        self._token = token

    def _request(self, method: str, route: str, expected: int, *, path: str | None = None,
                 body: bytes | None = None, content_type: str | None = None, guest_seconds: float = 0) -> Response:
        deadline = time.monotonic() + guest_seconds + 60
        endpoint = self._path(route)
        target = endpoint if path is None else endpoint + "?" + urlencode({"path": path})
        retries = 0
        while True:
            if not self._token or self._token.expires <= time.time() + max(5, guest_seconds):
                self._renew(min(deadline, time.monotonic() + 30))
            token = self._token.token
            headers = {"Authorization": f"DPoP {token}"}
            if content_type is not None:
                headers["Content-Type"] = content_type

            def send(nonce):
                headers["DPoP"] = self.binding.key.proof(method, self.binding.origin + endpoint, token=token, nonce=nonce)
                return self._transport.request(method, target, deadline, headers, body)

            response = with_nonce(send)
            if response.status == expected:
                return response
            error = response.error()
            retry_after = response.headers.get("retry-after")
            if ((response.status, error.code) not in {(429, "guest_queue_full"), (503, "guest_queue_timeout")}
                    or retries >= 3 or not matches(r"[0-9]+", retry_after)):
                raise error
            wait = float(retry_after)
            if time.monotonic() + wait >= deadline:
                raise error
            retries += 1
            time.sleep(wait)

    def exec(self, argv: list[str], *, timeout_ms: int = 30_000) -> dict:
        if not isinstance(argv, list) or not argv or not all(isinstance(arg, str) for arg in argv):
            raise ValueError("Supply a nonempty argv list")
        if type(timeout_ms) is not int or not 1 <= timeout_ms <= 300_000:
            raise ValueError("Command timeout must be between 1 and 300000 milliseconds")
        body = json_bytes({"argv": argv, "timeout_ms": timeout_ms})
        return self._request("POST", "exec", 200, body=body, content_type="application/json",
                             guest_seconds=timeout_ms / 1000).json()

    def upload_file(self, path: str, contents: bytes) -> None:
        if not isinstance(contents, bytes) or len(contents) > 1024 * 1024:
            raise ValueError("File contents must be bytes up to 1 MiB")
        self._request("PUT", "files", 204, path=self._file_path(path), body=contents,
                      content_type="application/octet-stream")

    def download_file(self, path: str) -> bytes:
        return self._request("GET", "files", 200, path=self._file_path(path)).body

    @staticmethod
    def _file_path(path: str) -> str:
        if not isinstance(path, str) or not path.startswith("/") or "\0" in path:
            raise ValueError("File transfers require an absolute guest path")
        return path
