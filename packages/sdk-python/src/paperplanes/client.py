"""Synchronous client for Paperplanes' hosted sandbox and direct data APIs."""

import json
import time
from concurrent.futures import Future, TimeoutError as FutureTimeout
from dataclasses import dataclass, replace
from threading import Lock, Thread
from typing import Callable, TypedDict
from urllib.parse import urlencode
from uuid import uuid4

from ._protocol import (
    ETAG, IDENTIFIER, SANDBOX_ID, Credential, DpopKey, OutcomeUnknownError, PaperplanesError, RefusedMoveError, RequestNotSentError, Response, Transport,
    canonical_origin, checked_origin, epoch, json_bytes, matches, pin_for, server_error, unpinned_runtime_error, valid_generation, with_nonce,
)


_IDEMPOTENCY_KEY = r"[!-~]{1,128}"
_DIAGNOSTIC_OPERATION_ID = f"op_{SANDBOX_ID}"
DEFAULT_BASE_URL = "https://api.paperplanes.sh/v1"


class Placement(TypedDict, total=False):
    """Require the host to match every supplied filter."""

    region: str
    zone: str
    host_labels: dict[str, str]


def _validate_placement(placement: object) -> None:
    if not isinstance(placement, dict) or placement.keys() - {"region", "zone", "host_labels"}:
        raise ValueError("placement must be a dictionary with region, zone or host_labels")
    for field in ("region", "zone"):
        if field in placement and not matches(IDENTIFIER, placement[field]):
            raise ValueError(f"placement {field} must be an identifier of 1 to 128 characters")
    if "host_labels" not in placement:
        return
    labels = placement["host_labels"]
    if not isinstance(labels, dict) or len(labels) > 32:
        raise ValueError("placement host_labels must be a dictionary with at most 32 labels")
    for key, value in labels.items():
        if key == "ppr.ignore" or not matches(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,63}", key):
            raise ValueError("Invalid placement label key")
        if not isinstance(value, str) or len(value) > 256:
            raise ValueError("Each placement label value must be a string of at most 256 characters")


def account_locator(api_key: str) -> str | None:
    if matches(r"pp_live_[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+", api_key):
        return api_key.split(".", 1)[0]
    return None


@dataclass(frozen=True, repr=False)
class RuntimeBinding:
    sandbox_id: str
    origin: str
    grant_id: str
    key: DpopKey
    generation: int | None = None


@dataclass(frozen=True, repr=False)
class CreateHandle:
    base_url: str
    account: str
    prepared_at: float
    idempotency_key: str
    body: bytes
    key: DpopKey | None
    operation_id: str | None = None
    resource_id: str | None = None


class CreateRecoveryError(PaperplanesError):
    def __init__(self, handle: CreateHandle, error: PaperplanesError):
        self.handle = handle
        operation_id = error.operation_id or handle.operation_id
        if (operation_id is None or not matches(_DIAGNOSTIC_OPERATION_ID, operation_id)
                or (handle.idempotency_key and handle.idempotency_key.lower() in operation_id.lower())):
            operation_id = None
        super().__init__(error.code, status=error.status, transport=error.transport,
                         runtime_origin=error.runtime_origin, retry_after_ms=error.retry_after_ms,
                         operation_id=operation_id)

    @property
    def resource_id(self) -> str | None:
        """The sandbox ID once a create response or operation confirms it."""
        return self.handle.resource_id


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
    if not matches(SANDBOX_ID, sandbox.get("id")) or etag is None or not matches(ETAG, etag):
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
    state = operation.get("state")
    if (not isinstance(operation_id, str) or response.headers.get("location") != "/v1/" + _operation_path(operation_id)
            or not isinstance(state, str) or not state or state in ("failed", "succeeded")):
        raise PaperplanesError("unexpected_response", status=202)
    return operation_id


def _wait(response: Response, deadline: float) -> None:
    after_ms = response.retry_after_ms
    seconds = after_ms / 1000 if after_ms is not None else 1
    if time.monotonic() + seconds >= deadline:
        raise PaperplanesError("deadline_exceeded")
    if seconds:
        time.sleep(seconds)


@dataclass
class _BindingEntry:
    binding: RuntimeBinding


class PaperplanesClient:
    def __init__(self, *, api_key: str, base_url: str = DEFAULT_BASE_URL,
                 runtime_origins: dict[str, str | None] | None = None, ca_file: str | None = None,
                 timeout_seconds: float = 300, allow_insecure_loopback: bool = False):
        if not matches(r"[!-~]+", api_key):
            raise ValueError("An account API key is required")
        self._api_key = api_key
        self._account = account_locator(api_key)
        self._base_url = base_url.removesuffix("/")
        if not self._base_url.endswith("/v1"):
            raise ValueError("The control base URL must end in /v1")
        self._origin = checked_origin(self._base_url[:-3], insecure_loopback=allow_insecure_loopback)
        if not 0 < timeout_seconds <= 3600:
            raise ValueError("Supply a lifecycle timeout between zero and 3600 seconds")
        self._timeout = timeout_seconds
        self._control = Transport(self._origin, ca_file, control=True)
        self._data: dict[str, Transport] = {}
        self._control_origin = canonical_origin(self._origin, insecure_loopback=allow_insecure_loopback)
        self._runtime_cas: dict[str, str | None] = {}
        for value, ca in (runtime_origins or {}).items():
            origin = canonical_origin(value)
            if origin == self._control_origin:
                raise ValueError("The runtime and control API require separate origins")
            self._runtime_cas[origin] = ca
            self._data[origin] = Transport(origin, ca)
        self._attempts: dict[str, CreateHandle] = {}
        self._bindings: dict[str, _BindingEntry] = {}
        self._binding_lock = Lock()

    def _runtime_transport(self, origin: str) -> Transport | None:
        """The connection to an allowed runtime origin, or None for any other address."""
        try:
            origin = canonical_origin(origin)
        except ValueError:
            return None
        transport = self._data.get(origin)
        if transport is None and origin != self._control_origin:
            pin = pin_for(origin, self._runtime_cas)
            if pin is not None:
                transport = self._data.setdefault(origin, Transport(origin, self._runtime_cas[pin]))
        return transport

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
            operation = self._operation(response, operation_id)
            state = operation["state"]
            if state == "failed":
                diagnostic_id = operation_id if matches(_DIAGNOSTIC_OPERATION_ID, operation_id) else None
                raise server_error(operation.get("error"), operation_id=diagnostic_id)
            if state == "succeeded":
                return operation["resource_id"]

    @staticmethod
    def _operation(response: Response, operation_id: str) -> dict:
        response.expect(200)
        operation = response.json()
        state = operation.get("state")
        if (operation.get("id") != operation_id or not isinstance(state, str) or not state
                or (state == "succeeded" and not matches(SANDBOX_ID, operation.get("resource_id")))):
            raise PaperplanesError("unexpected_response", status=response.status)
        if state == "failed":
            operation["error"] = {"code": server_error(operation.get("error")).code}
        return operation

    def prepare_create(self, input: dict, *, idempotency_key: str | None = None,
                       key: DpopKey | None = None) -> CreateHandle:
        if not self._account:
            raise ValueError("Create requires an account API key with an account locator")
        if idempotency_key is not None and not matches(_IDEMPOTENCY_KEY, idempotency_key):
            raise ValueError("Invalid idempotency key")
        if "placement" in input:
            _validate_placement(input["placement"])
        body = json.loads(json_bytes(input))
        if not matches(IDENTIFIER, body.get("profile_id")):
            raise ValueError("A profile ID is required")
        if any(field in body for field in ("vcpu", "vcpu_count", "resources")):
            raise ValueError("Select vCPUs with profile_id")
        previous = self._attempts.get(idempotency_key) if idempotency_key is not None else None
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
        deadline = time.monotonic() + min(self._timeout, expires - now)
        recovery = handle if matches(SANDBOX_ID, handle.resource_id) else replace(handle, resource_id=None)

        def remember(**fields):
            nonlocal recovery
            recovery = replace(recovery, **fields)
            if handle.idempotency_key in self._attempts:
                self._attempts[handle.idempotency_key] = recovery

        def confirm(resource_id: str, *, status: int | None = None):
            if recovery.resource_id is not None and recovery.resource_id != resource_id:
                raise PaperplanesError("unexpected_response", status=status)
            if recovery.resource_id != resource_id:
                remember(resource_id=resource_id)

        def post():
            if time.time() >= expires:
                raise PaperplanesError("create_replay_expired")
            return self._send("POST", "sandboxes", deadline, body=handle.body, key=handle.key,
                              headers={"Idempotency-Key": handle.idempotency_key})

        def send() -> Response:
            try:
                return post()
            except PaperplanesError as error:
                if error.transport != "connection" or error.status is not None or time.monotonic() >= deadline:
                    raise
                return post()

        try:
            if not handle.prepared_at <= now < expires:
                raise PaperplanesError("create_replay_expired")
            if handle.operation_id:
                confirm(self._poll(handle.operation_id, deadline))
            response = send()
            if response.status == 202:
                operation_id = _pending(response)
                if handle.operation_id and handle.operation_id != operation_id:
                    raise PaperplanesError("unexpected_response", status=202)
                remember(operation_id=operation_id)
                confirm(self._poll(operation_id, deadline, response))
                response = send()
            result = _version(response, 201)
            sandbox = result.sandbox
            data = sandbox.pop("data", None)
            confirm(sandbox["id"], status=201)
            runtime = None
            if handle.key:
                if not isinstance(data, dict) or data.get("origin") != sandbox.get("data_origin"):
                    raise PaperplanesError("unexpected_response")
                runtime = self._connect(sandbox["id"], data, handle.key, tuple(request["access"]["operations"]))
            return CreatedSandbox(sandbox, result.etag, runtime)
        except PaperplanesError as error:
            if error.code == "capacity_exhausted" and recovery.resource_id is None:
                remember(operation_id=None)
            raise CreateRecoveryError(recovery, error) from None

    def get_sandbox(self, sandbox_id: str) -> SandboxVersion:
        result = _version(self._send("GET", _sandbox_path(sandbox_id), time.monotonic() + self._timeout), 200)
        if result.sandbox["id"] != sandbox_id:
            raise PaperplanesError("unexpected_response")
        return result

    def list_sandboxes(self, *, limit: int | None = None, cursor: str | None = None,
                       workload: str | None = None, state: str | None = None, profile: str | None = None,
                       region: str | None = None) -> dict:
        """Return one sandbox page. Pass its next_cursor to read the next page."""
        return self._list("sandboxes", limit=limit, cursor=cursor, workload=workload, state=state,
                          profile=profile, region=region)

    def list_profiles(self, *, limit: int | None = None, cursor: str | None = None) -> dict:
        """Return one profile page. Pass its next_cursor to read the next page."""
        return self._list("profiles", limit=limit, cursor=cursor)

    def _list(self, route: str, **query: str | int | None) -> dict:
        params = urlencode({key: value for key, value in query.items() if value is not None})
        response = self._send("GET", f"{route}?{params}", time.monotonic() + self._timeout)
        response.expect(200)
        return response.json()

    def get_operation(self, operation_id: str) -> dict:
        """Look up an operation without waiting for completion."""
        response = self._send("GET", _operation_path(operation_id), time.monotonic() + self._timeout)
        return self._operation(response, operation_id)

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
        with self._binding_lock:
            self._bindings.pop(sandbox_id, None)

    def exchange_access(self, sandbox_id: str, key: DpopKey, operations: list[str]) -> "RuntimeSandbox":
        """Exchange account access for a runtime credential bound to the supplied key."""
        if not self._data:
            raise ValueError("Pin a runtime HTTPS origin before requesting data access")
        scopes = tuple(operations)
        data = self._exchange(sandbox_id, key, scopes, time.monotonic() + self._timeout)
        return self._connect(sandbox_id, data, key, scopes)

    def _exchange(self, sandbox_id: str, key: DpopKey, operations: tuple[str, ...], deadline: float) -> dict:
        route = f"{_sandbox_path(sandbox_id)}/access-tokens"
        response = self._send("POST", route, deadline, body=json_bytes({"operations": operations}), key=key)
        response.expect(200)
        return response.json()

    def _placement(self, sandbox_id: str, data: dict, key: DpopKey) -> "_Placement":
        origin = data.get("origin")
        token = Credential.parse(data, sandbox_id, key)
        if not isinstance(origin, str):
            raise PaperplanesError("unexpected_response")
        try:
            checked_origin(origin)
        except ValueError:
            raise PaperplanesError("unexpected_response") from None
        transport = self._runtime_transport(origin)
        if transport is None:
            reported = origin if self._api_key.lower() not in origin.lower() else None
            error = unpinned_runtime_error(reported)
            raise RefusedMoveError(error.code, runtime_origin=error.runtime_origin)
        entry = self._bindings.get(sandbox_id)
        prior = entry.binding if entry else None
        if prior:
            if prior.key.thumbprint != key.thumbprint:
                raise RefusedMoveError("unexpected_response")
            changed = prior.origin != origin or prior.grant_id != token.grant_id
            previous = prior.generation
            next_generation = token.generation or 1
            if ((previous is not None and next_generation < previous)
                    or (changed and (previous is None or next_generation <= previous))):
                raise RefusedMoveError("unexpected_response")
        generation = token.generation or (prior.generation if prior else None)
        binding = RuntimeBinding(sandbox_id, origin, token.grant_id, key, generation)
        return _Placement(binding, transport, token)

    def _remember_generation(self, entry: _BindingEntry) -> Callable[[RuntimeBinding, int], None]:
        def remember(binding: RuntimeBinding, generation: int) -> None:
            with self._binding_lock:
                current = entry.binding
                if (self._bindings.get(binding.sandbox_id) is not entry or current.origin != binding.origin
                        or current.grant_id != binding.grant_id or current.key.thumbprint != binding.key.thumbprint):
                    return
                if current.generation is not None and current.generation != generation:
                    raise PaperplanesError("unexpected_response")
                entry.binding = replace(current, generation=generation)
        return remember

    def _connect(self, sandbox_id: str, data: dict, key: DpopKey, operations: tuple[str, ...]) -> "RuntimeSandbox":
        def refresh(failed: RuntimeBinding, deadline: float) -> "_Placement | bool | None":
            with self._binding_lock:
                if self._bindings.get(sandbox_id) is not entry:
                    return None
            data = self._exchange(sandbox_id, key, operations, min(deadline, time.monotonic() + self._timeout))
            with self._binding_lock:
                if self._bindings.get(sandbox_id) is not entry:
                    return None
                updated = self._placement(sandbox_id, data, key)
                candidate = updated.binding
                if ((candidate.generation or 1) <= (failed.generation or 1)
                        and candidate.origin == failed.origin and candidate.grant_id == failed.grant_id):
                    return False
                entry.binding = candidate
                return updated

        with self._binding_lock:
            placement = self._placement(sandbox_id, data, key)
            entry = self._bindings.setdefault(sandbox_id, _BindingEntry(placement.binding))
            entry.binding = placement.binding
        return RuntimeSandbox(placement.binding, placement.transport, placement.token, _refresh=refresh,
                              _learn_generation=self._remember_generation(entry))

    def open_runtime(self, binding: RuntimeBinding) -> "RuntimeSandbox":
        _sandbox_path(binding.sandbox_id)
        transport = self._runtime_transport(binding.origin)
        if transport is None:
            origin = binding.origin if self._api_key.lower() not in binding.origin.lower() else None
            pin_error = unpinned_runtime_error(origin)
            if pin_error.runtime_origin:
                raise ValueError(str(pin_error))
            raise ValueError("Pin the customer-verified HTTPS origin in runtime_origins")
        # Proofs name the origin as the server enrolled it, so only a final slash goes.
        binding = replace(binding, origin=binding.origin.removesuffix("/"))
        if not matches(IDENTIFIER, binding.grant_id):
            raise ValueError("The continuation binding requires a valid grant ID")
        if binding.generation is not None and not valid_generation(binding.generation):
            raise ValueError("Invalid placement generation")
        with self._binding_lock:
            entry = self._bindings.get(binding.sandbox_id)
            if entry:
                prior = entry.binding
                if (prior.origin != binding.origin or prior.grant_id != binding.grant_id
                        or prior.key.thumbprint != binding.key.thumbprint
                        or (binding.generation is not None and prior.generation is not None
                            and binding.generation != prior.generation)):
                    raise ValueError("The sandbox already has a different runtime binding")
                binding = replace(binding, generation=prior.generation or binding.generation)
            entry = self._bindings.setdefault(binding.sandbox_id, _BindingEntry(binding))
            entry.binding = binding
        return RuntimeSandbox(binding, transport, _learn_generation=self._remember_generation(entry))


@dataclass(eq=False)
class _Placement:
    binding: RuntimeBinding
    transport: Transport
    token: Credential | None
    renewing: Future[Credential] | None = None
    quiet_until: float = 0


@dataclass(eq=False)
class _RefreshAttempt:
    placement: _Placement
    result: Future[bool]


def _can_reconnect(error: PaperplanesError) -> bool:
    return (error.code in ("sandbox_moved", "deadline_exceeded") or error.status in (404, 410)
            or (error.code == "transport_error" and error.transport != "aborted"))


_RUNTIME_OVERHEAD_SECONDS = 60
_RENEWAL_SECONDS = 30
# The runtime waits up to 150 seconds for a sleep, and 30 for a wake.
_SLEEP_SECONDS = 180
_WAKE_SECONDS = 60
_LOOKUP_WAIT_SECONDS = 10
_LOOKUP_BUDGET_SECONDS = 30
_MISSING_LOOKUP_WAIT_SECONDS = 2
_LOOKUP_COOLDOWN_SECONDS = 30


def _missing_reply(error: PaperplanesError) -> bool:
    return ((error.status == 404 and error.code not in ("sandbox_moved", "transport_error"))
            or (error.status == 410 and error.code == "lease_expired"))


class RuntimeSandbox:
    def __init__(self, binding: RuntimeBinding, transport: Transport, token: Credential | None = None, *,
                 _refresh: Callable[[RuntimeBinding, float], _Placement | bool | None] | None = None,
                 _learn_generation: Callable[[RuntimeBinding, int], None] | None = None):
        self._placement = _Placement(binding, transport, token)
        self._refresh = _refresh
        self._learn_generation = _learn_generation
        self._attempt: _RefreshAttempt | None = None
        self._lock = Lock()

    @property
    def binding(self) -> RuntimeBinding:
        return self._placement.binding

    def _snapshot(self) -> tuple[_Placement, _RefreshAttempt | None]:
        with self._lock:
            return self._placement, self._attempt

    def renew(self) -> None:
        deadline = time.monotonic() + _RENEWAL_SECONDS
        placement, seen = self._snapshot()
        try:
            self._renew(placement, deadline)
        except PaperplanesError as error:
            if not self._reconnect(placement, seen, error):
                raise

    def _renew(self, placement: _Placement, deadline: float) -> Credential:
        with self._lock:
            renewal = placement.renewing
            if renewal is None:
                renewal = placement.renewing = Future()
                try:
                    Thread(target=self._renew_shared, args=(placement, renewal), daemon=True).start()
                except RuntimeError:
                    placement.renewing = None
                    raise PaperplanesError("transport_error") from None
        try:
            return renewal.result(timeout=max(0, deadline - time.monotonic()))
        except FutureTimeout:
            raise PaperplanesError("deadline_exceeded") from None

    def _renew_shared(self, placement: _Placement, renewal: Future[Credential]) -> None:
        try:
            token = self._renew_once(placement, time.monotonic() + _RENEWAL_SECONDS)
            binding = placement.binding
            if binding.generation is None and token.generation is not None:
                if self._learn_generation:
                    self._learn_generation(binding, token.generation)
                placement.binding = replace(binding, generation=token.generation)
        except BaseException as error:
            renewal.set_exception(error)
        else:
            placement.token = token
            renewal.set_result(token)
        finally:
            with self._lock:
                placement.renewing = None

    @staticmethod
    def _renew_once(placement: _Placement, deadline: float) -> Credential:
        binding, transport = placement.binding, placement.transport
        prefix = f"/data/v1/sandboxes/{binding.sandbox_id}"
        body = json_bytes({"grant_id": binding.grant_id})
        headers = {"Content-Type": "application/json"}
        response = transport.request("POST", f"{prefix}/session-challenges", deadline, headers, body)
        response.expect(200, 201)
        challenge = response.json()
        nonce = challenge.get("nonce")
        try:
            if (not matches(r"[A-Za-z0-9_-]+", nonce) or response.headers.get("dpop-nonce") != nonce
                    or epoch(challenge["expires_at"]) <= time.time()):
                raise ValueError()
        except (AttributeError, KeyError, ValueError, TypeError, OverflowError):
            raise PaperplanesError("unexpected_response") from None
        path = f"{prefix}/sessions"
        headers["DPoP"] = binding.key.proof("POST", binding.origin + path, nonce=nonce)
        response = transport.request("POST", path, deadline, headers, body)
        response.expect(200, 201)
        token = Credential.parse(response.json(), binding.sandbox_id, binding.key)
        if token.grant_id != binding.grant_id or (binding.generation is not None and (token.generation or 1) != binding.generation):
            raise PaperplanesError("unexpected_response")
        return token

    def _reconnect(self, placement: _Placement, seen: _RefreshAttempt | None, failure: PaperplanesError,
                   *, file_read: bool = False) -> bool:
        refresh = self._refresh
        if refresh is None or not _can_reconnect(failure):
            return False
        missing = _missing_reply(failure)
        deadline = time.monotonic() + (_MISSING_LOOKUP_WAIT_SECONDS if missing else _LOOKUP_WAIT_SECONDS)
        try:
            while True:
                with self._lock:
                    if file_read and missing and placement.quiet_until > time.monotonic():
                        return False
                    attempt = self._attempt
                    if attempt is None:
                        if time.monotonic() >= deadline:
                            raise FutureTimeout()
                        attempt = self._attempt = _RefreshAttempt(placement, Future())
                        try:
                            Thread(target=self._lookup, args=(refresh, attempt), daemon=True).start()
                        except RuntimeError:
                            self._attempt = None
                            failure.reconnect_error = PaperplanesError("transport_error")
                            attempt.result.set_exception(failure.reconnect_error)
                            return False
                        break
                    if attempt is not seen and attempt.placement is placement:
                        break
                # A lookup that predates the send may finish, but this call needs its own observation.
                try:
                    attempt.result.result(timeout=max(0, deadline - time.monotonic()))
                except PaperplanesError:
                    pass
            return attempt.result.result(timeout=max(0, deadline - time.monotonic()))
        except RefusedMoveError:
            raise
        except (PaperplanesError, FutureTimeout) as error:
            with self._lock:
                placement.quiet_until = time.monotonic() + _LOOKUP_COOLDOWN_SECONDS
            failure.reconnect_error = error if isinstance(error, PaperplanesError) else PaperplanesError("deadline_exceeded")
            return False

    def _lookup(self, refresh: Callable[[RuntimeBinding, float], _Placement | bool | None],
                attempt: _RefreshAttempt) -> None:
        try:
            updated = refresh(attempt.placement.binding, time.monotonic() + _LOOKUP_BUDGET_SECONDS)
        except BaseException as error:
            with self._lock:
                if not isinstance(error, RefusedMoveError):
                    attempt.placement.quiet_until = time.monotonic() + _LOOKUP_COOLDOWN_SECONDS
                self._attempt = None
                attempt.result.set_exception(error)
        else:
            with self._lock:
                if isinstance(updated, _Placement):
                    self._placement = updated
                elif updated is False:
                    attempt.placement.quiet_until = time.monotonic() + _LOOKUP_COOLDOWN_SECONDS
                self._attempt = None
                attempt.result.set_result(isinstance(updated, _Placement))

    def _request(self, method: str, route: str, expected: int, *, path: str | None = None,
                 body: bytes | None = None, content_type: str | None = None, guest_seconds: float = 0) -> Response:
        deadline = time.monotonic() + guest_seconds + _RUNTIME_OVERHEAD_SECONDS
        placement, seen = self._snapshot()
        retries = 0
        refreshed = False
        # Repeating a sleep or wake is harmless, so only these two report an unknown outcome.
        mutation = "exec" if route == "exec" else "upload_file" if method == "PUT" else None
        while True:
            binding, transport = placement.binding, placement.transport
            endpoint = f"/data/v1/sandboxes/{binding.sandbox_id}/{route}"
            target = endpoint if path is None else endpoint + "?" + urlencode({"path": path})
            sent = False
            with self._lock:
                seen = self._attempt
            try:
                token = placement.token
                if not token or token.expires <= time.time() + max(5, guest_seconds):
                    token = self._renew(placement, min(deadline, time.monotonic() + _RENEWAL_SECONDS))
                headers = {"Authorization": f"DPoP {token.token}"}
                if content_type is not None:
                    headers["Content-Type"] = content_type

                def send(nonce):
                    nonlocal sent, seen
                    headers["DPoP"] = binding.key.proof(method, binding.origin + endpoint, token=token.token, nonce=nonce)
                    with self._lock:
                        seen = self._attempt
                        sent = True
                    return transport.request(method, target, deadline, headers, body)

                response = with_nonce(send)
                if response.status == expected:
                    return response
                error = response.error()
                retry_after = response.headers.get("retry-after")
                if ((response.status, error.code) not in {(429, "guest_queue_full"), (503, "guest_queue_timeout")}
                        or retries >= 3 or retry_after is None or not matches(r"[0-9]+", retry_after)):
                    raise error
                wait = float(retry_after)
                if time.monotonic() + wait >= deadline:
                    raise error
                retries += 1
                time.sleep(wait)
            except PaperplanesError as error:
                sent = sent and not isinstance(error, RequestNotSentError)
                uncertain = sent and error.code == "transport_error"
                rejected_before_dispatch = error.status == 410 and error.code == "sandbox_moved"
                try:
                    moved = not refreshed and self._reconnect(placement, seen, error, file_read=method == "GET" and sent)
                except RefusedMoveError as refusal:
                    if mutation and sent and not rejected_before_dispatch:
                        raise OutcomeUnknownError(mutation, error, refusal) from None
                    raise
                if mutation and (uncertain or (moved and sent and not rejected_before_dispatch)):
                    raise OutcomeUnknownError(mutation, error, error.reconnect_error) from None
                if not moved or time.monotonic() >= deadline:
                    raise
                refreshed = True
                placement = self._placement

    def exec(self, argv: list[str], *, timeout_ms: int = 30_000) -> dict:
        """Run a command. New guests include timed_out when the exit code is 124."""
        if not isinstance(argv, list) or not argv or not all(isinstance(arg, str) for arg in argv):
            raise ValueError("Supply a nonempty argv list")
        if type(timeout_ms) is not int or not 1 <= timeout_ms <= 300_000:
            raise ValueError("Command timeout must be between 1 and 300000 milliseconds")
        body = json_bytes({"argv": argv, "timeout_ms": timeout_ms})
        return self._request("POST", "exec", 200, body=body, content_type="application/json",
                             guest_seconds=timeout_ms / 1000).json()

    def sleep(self) -> dict:
        """Save the sandbox's memory and stop using CPU and memory. Safe to repeat."""
        return self._request("POST", "sleep", 200, guest_seconds=_SLEEP_SECONDS).json()

    def wake(self) -> dict:
        """Wake the sandbox and wait until it is ready. Safe to repeat.

        If started_from_disk is true, this call started the sandbox from disk and
        programs that were running before are gone.
        """
        return self._request("POST", "wake", 200, guest_seconds=_WAKE_SECONDS).json()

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
