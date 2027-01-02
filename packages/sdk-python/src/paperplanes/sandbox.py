"""Synchronous convenience API for creating and using a sandbox."""

import logging
import os
from collections.abc import Mapping, Sequence
from datetime import datetime, timedelta, timezone

from ._protocol import DpopKey, PaperplanesError, canonical_origin, epoch, matches, pin_for, unpinned_runtime_error
from .client import (
    DEFAULT_BASE_URL, PaperplanesClient, Placement, RuntimeBinding, RuntimeSandbox, SandboxVersion, account_locator,
)


_LOGGER = logging.getLogger(__name__)
_DEFAULT_OPERATIONS = ("exec", "files:read", "files:write")
_EXEC_IN_CWD = 'if [ -n "$1" ]; then CDPATH= cd "$1" || exit; fi; shift; exec "$@"'
_EXEC_COMMAND = 'case "$1" in -*) "$@";; *) exec "$@";; esac'


def _clients(
    api_key: str | None, base_url: str | None, runtime_origins: Mapping[str, str | None] | None,
    delete_key: str | None, *, control_ca_file: str | None,
) -> tuple[PaperplanesClient, PaperplanesClient, dict[str, str | None]]:
    env_base = os.environ.get("PAPERPLANES_BASE_URL", DEFAULT_BASE_URL).removesuffix("/")
    if base_url is None and env_base != DEFAULT_BASE_URL and (api_key is not None or delete_key is not None):
        raise ValueError("Supply base_url with explicit credentials when PAPERPLANES_BASE_URL specifies another endpoint")
    base = base_url.removesuffix("/") if base_url is not None else env_base
    if api_key is None and base != env_base:
        raise ValueError("Supply api_key explicitly for this control endpoint")
    key = api_key if api_key is not None else os.environ.get("PAPERPLANES_API_KEY")
    if not key:
        raise ValueError("Set api_key or PAPERPLANES_API_KEY")
    cleanup_key = delete_key
    if cleanup_key is None and base == env_base:
        cleanup_key = os.environ.get("PAPERPLANES_DELETE_KEY")
    if cleanup_key and cleanup_key != key:
        account = account_locator(key)
        if account is None or account_locator(cleanup_key) != account:
            raise ValueError("The delete key belongs to a different Paperplanes account or its account cannot be verified")

    origin = os.environ.get("PAPERPLANES_RUNTIME_ORIGIN")
    pins = dict(runtime_origins) if runtime_origins is not None else {}
    if runtime_origins is None and origin:
        pins[origin] = os.environ.get("PAPERPLANES_RUNTIME_CA_FILE")
    client = PaperplanesClient(api_key=key, base_url=base, runtime_origins=pins, ca_file=control_ca_file)
    cleanup = client
    if cleanup_key and cleanup_key != key:
        cleanup = PaperplanesClient(api_key=cleanup_key, base_url=base, ca_file=control_ca_file)
    return client, cleanup, pins


class Sandbox:
    """An active sandbox with a direct runtime connection."""

    def __init__(self, client: PaperplanesClient, cleanup: PaperplanesClient, runtime: RuntimeSandbox,
                 *, owned: bool):
        self._client = client
        self._cleanup = cleanup
        self._runtime = runtime
        self._owned = owned
        self._deleted = False
        self._closed = False

    @property
    def id(self) -> str:
        return self._runtime.binding.sandbox_id

    def get_binding(self) -> RuntimeBinding:
        """Return the runtime binding, including the key needed for reconnection."""
        return self._runtime.binding

    @classmethod
    def create(cls, profile_id: str | None = None, *, timeout_seconds: int | None = None,
               placement: Placement | None = None,
               api_key: str | None = None, base_url: str | None = None,
               runtime_origins: Mapping[str, str | None] | None = None, delete_key: str | None = None,
               operations: Sequence[str] = _DEFAULT_OPERATIONS,
               key: DpopKey | None = None, control_ca_file: str | None = None) -> "Sandbox":
        """Create a sandbox that is deleted on context-manager exit."""
        profile = profile_id if profile_id is not None else os.environ.get("PAPERPLANES_PROFILE")
        if not profile:
            raise ValueError("Set profile_id or PAPERPLANES_PROFILE to an installed profile")
        client, cleanup, pins = _clients(api_key, base_url, runtime_origins, delete_key,
                                         control_ca_file=control_ca_file)
        if not pins:
            raise ValueError("Set runtime_origins or PAPERPLANES_RUNTIME_ORIGIN to your enrolled HTTPS origin")
        request: dict = {"profile_id": profile, "access": {"operations": list(operations)}}
        if timeout_seconds is not None:
            request["timeout_seconds"] = timeout_seconds
        if placement is not None:
            request["placement"] = placement
        created = client.create_sandbox(request, key=key)
        assert created.runtime is not None  # create_sandbox requires a credential when access was requested.
        return cls(client, cleanup, created.runtime, owned=True)

    @classmethod
    def connect(cls, sandbox_id: str, *, api_key: str | None = None, base_url: str | None = None,
                runtime_origins: Mapping[str, str | None] | None = None, delete_key: str | None = None,
                operations: Sequence[str] = _DEFAULT_OPERATIONS, key: DpopKey | None = None,
                binding: RuntimeBinding | None = None, control_ca_file: str | None = None) -> "Sandbox":
        """Connect to an existing sandbox without taking ownership of it."""
        if (key is None) == (binding is None):
            raise ValueError("Supply exactly one of the original DPoP key or saved runtime binding")
        if binding is not None and binding.sandbox_id != sandbox_id:
            raise ValueError("The supplied binding belongs to a different sandbox")
        client, cleanup, pins = _clients(api_key, base_url, runtime_origins, delete_key,
                                         control_ca_file=control_ca_file)
        if binding is not None:
            try:
                listed = pin_for(canonical_origin(binding.origin), map(canonical_origin, pins)) is not None
            except ValueError:
                listed = False
            if not listed:
                raise unpinned_runtime_error(binding.origin)
            runtime = client.open_runtime(binding)
        else:
            assert key is not None
            if not pins:
                # Discover the origin only for diagnostics. Never use it as a pin.
                sandbox = client.get_sandbox(sandbox_id).sandbox
                raise unpinned_runtime_error(sandbox.get("data_origin"))
            runtime = client.exchange_access(sandbox_id, key, list(operations))
        return cls(client, cleanup, runtime, owned=False)

    def run(self, cmd: str, args: Sequence[str] = (), *, cwd: str | None = None,
            env: Mapping[str, str] | None = None, timeout_ms: int = 30_000) -> dict:
        """Run a guest command and return stdout, stderr, and its exit code."""
        self._ensure_open()
        if not isinstance(cmd, str) or not cmd:
            raise ValueError("A guest command is required")
        if isinstance(args, str):
            raise ValueError("Pass command arguments as a sequence of strings")
        argv = [cmd, *args]
        if cwd is not None and (not isinstance(cwd, str) or not cwd or "\0" in cwd):
            raise ValueError("cwd must be a nonempty guest path")
        assignments = []
        for name, value in (env or {}).items():
            if not matches(r"[A-Za-z_][A-Za-z0-9_]*", name) or not isinstance(value, str) or "\0" in value:
                raise ValueError("env must map shell variable names to strings without NUL bytes")
            assignments.append(f"{name}={value}")
        if cwd is not None or assignments:
            directory = cwd if cwd is None or cwd.startswith("/") else "./" + cwd
            command = ["/bin/sh", "-c", _EXEC_COMMAND, "paperplanes", *argv]
            if assignments:
                command = ["env", *assignments, *command]
            argv = ["/bin/sh", "-c", _EXEC_IN_CWD, "paperplanes", directory or "", *command]
        return self._runtime.exec(argv, timeout_ms=timeout_ms)

    def read_file(self, path: str) -> bytes:
        self._ensure_open()
        return self._runtime.download_file(path)

    def write_file(self, path: str, contents: bytes) -> None:
        self._ensure_open()
        self._runtime.upload_file(path, contents)

    def sleep(self) -> dict:
        """Save the sandbox's memory and stop using CPU and memory. Safe to repeat."""
        self._ensure_open()
        return self._runtime.sleep()

    def wake(self) -> dict:
        """Wake the sandbox and wait until it is ready. Any other request wakes it too."""
        self._ensure_open()
        return self._runtime.wake()

    def extend(self, seconds: int) -> SandboxVersion:
        """Add seconds to the current lease using its latest strong ETag."""
        self._ensure_open()
        if type(seconds) is not int or seconds <= 0:
            raise ValueError("Supply a positive number of seconds")
        current = self._client.get_sandbox(self.id)
        try:
            expires_at = datetime.fromtimestamp(epoch(current.sandbox["expires_at"]), timezone.utc)
        except (AttributeError, KeyError, OverflowError, OSError, TypeError, ValueError):
            raise PaperplanesError("unexpected_response") from None
        updated = expires_at + timedelta(seconds=seconds)
        return self._client.patch_sandbox(self.id, {"expires_at": updated.isoformat().replace("+00:00", "Z")},
                                          etag=current.etag)

    def kill(self) -> None:
        """Explicitly delete the sandbox, including a sandbox connected by ID."""
        if not self._deleted:
            self._cleanup.delete_sandbox(self.id)
            self._deleted = True

    def close(self) -> None:
        """Close this local handle without deleting the sandbox."""
        self._closed = True

    def _ensure_open(self) -> None:
        if self._closed:
            raise ValueError("The sandbox handle is closed")

    def __enter__(self) -> "Sandbox":
        self._ensure_open()
        return self

    def __exit__(self, exc_type, exc_value, traceback) -> None:
        try:
            if self._owned:
                self.kill()
        except BaseException as cleanup_error:
            if exc_value is None:
                cleanup_error.args = (f"Failed to delete sandbox {self.id}: {cleanup_error}",)
                raise
            try:
                _LOGGER.error("Failed to delete sandbox %s: %s", self.id, cleanup_error)
            except BaseException:
                # Preserve the body exception even if an application logging handler fails.
                pass
        finally:
            self.close()
