"""Synchronous convenience API for creating and using a sandbox."""

import os
from collections.abc import Mapping, Sequence
from datetime import datetime, timedelta, timezone
from pathlib import Path

from ._protocol import DpopKey, PaperplanesError, epoch, matches
from .client import PaperplanesClient, RuntimeBinding, RuntimeSandbox, SandboxVersion


_EXEC_WITH_CONTEXT = """
if [ -n "$1" ]; then
    CDPATH= cd -- "$1" || exit
fi
shift
while [ "$1" != "--" ]; do
    export "$1" || exit
    shift
done
shift
exec "$@"
"""


def _clients(api_key: str | None, base_url: str | None, runtime_origin: str | None,
             runtime_ca_file: str | None, delete_key: str | None) -> tuple[PaperplanesClient, PaperplanesClient]:
    key = api_key if api_key is not None else os.environ.get("PAPERPLANES_API_KEY")
    if not key:
        raise ValueError("Set api_key or PAPERPLANES_API_KEY")
    origin = runtime_origin if runtime_origin is not None else os.environ.get("PAPERPLANES_RUNTIME_ORIGIN")
    if not origin:
        raise ValueError("Pin the runtime HTTPS origin with runtime_origin or PAPERPLANES_RUNTIME_ORIGIN")
    base = base_url if base_url is not None else os.environ.get("PAPERPLANES_BASE_URL", "https://api.paperplanes.sh/v1")
    ca = runtime_ca_file if runtime_ca_file is not None else os.environ.get("PAPERPLANES_RUNTIME_CA_FILE")
    cleanup_key = delete_key if delete_key is not None else os.environ.get("PAPERPLANES_DELETE_KEY")
    client = PaperplanesClient(api_key=key, base_url=base, runtime_origins={origin: ca})
    cleanup = PaperplanesClient(api_key=cleanup_key, base_url=base) if cleanup_key else client
    return client, cleanup


def _configured_key(key: DpopKey | None) -> DpopKey | None:
    if key is not None:
        return key
    key_file = os.environ.get("PAPERPLANES_DPOP_KEY_FILE")
    return DpopKey.from_pkcs8(Path(key_file).read_bytes()) if key_file else None


class Sandbox:
    """An active sandbox with a direct runtime connection."""

    def __init__(self, client: PaperplanesClient, cleanup: PaperplanesClient, runtime: RuntimeSandbox,
                 *, owned: bool):
        self._client = client
        self._cleanup = cleanup
        self._runtime = runtime
        self._owned = owned
        self._deleted = False

    @property
    def id(self) -> str:
        return self._runtime.binding.sandbox_id

    @property
    def binding(self) -> RuntimeBinding:
        """Return the runtime binding, including the key needed for reconnection."""
        return self._runtime.binding

    @classmethod
    def create(cls, profile_id: str | None = None, *, timeout_seconds: int | None = None,
               api_key: str | None = None, base_url: str | None = None, runtime_origin: str | None = None,
               runtime_ca_file: str | None = None, delete_key: str | None = None,
               operations: Sequence[str] = ("exec", "files:read", "files:write"),
               key: DpopKey | None = None) -> "Sandbox":
        """Create a sandbox that is deleted when its context is closed."""
        client, cleanup = _clients(api_key, base_url, runtime_origin, runtime_ca_file, delete_key)
        profile = profile_id if profile_id is not None else os.environ.get("PAPERPLANES_PROFILE", "agent")
        request: dict = {"profile_id": profile, "access": {"operations": list(operations)}}
        if timeout_seconds is not None:
            request["timeout_seconds"] = timeout_seconds
        created = client.create_sandbox(request, key=_configured_key(key))
        assert created.runtime is not None  # create_sandbox requires a credential when access was requested.
        return cls(client, cleanup, created.runtime, owned=True)

    @classmethod
    def connect(cls, sandbox_id: str, *, api_key: str | None = None, base_url: str | None = None,
                runtime_origin: str | None = None, runtime_ca_file: str | None = None, delete_key: str | None = None,
                operations: Sequence[str] = ("exec", "files:read", "files:write"),
                key: DpopKey | None = None) -> "Sandbox":
        """Connect to an existing sandbox without taking ownership of it."""
        key = _configured_key(key)
        if key is None:
            raise ValueError("Supply the original DPoP key with key or PAPERPLANES_DPOP_KEY_FILE")
        client, cleanup = _clients(api_key, base_url, runtime_origin, runtime_ca_file, delete_key)
        runtime = client.exchange_access(sandbox_id, key, list(operations))
        return cls(client, cleanup, runtime, owned=False)

    def run(self, cmd: str, args: Sequence[str] = (), *, cwd: str | None = None,
            env: Mapping[str, str] | None = None, timeout_ms: int = 30_000) -> dict:
        """Run a guest command and return stdout, stderr, and its exit code."""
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
            argv = ["/bin/sh", "-c", _EXEC_WITH_CONTEXT, "paperplanes", cwd or "", *assignments, "--", *argv]
        return self._runtime.exec(argv, timeout_ms=timeout_ms)

    def read_file(self, path: str) -> bytes:
        return self._runtime.download_file(path)

    def write_file(self, path: str, contents: bytes) -> None:
        self._runtime.upload_file(path, contents)

    def extend(self, seconds: int) -> SandboxVersion:
        """Add seconds to the current lease using its latest strong ETag."""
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
        """Delete the sandbox if this instance created it."""
        if self._owned:
            self.kill()

    def __enter__(self) -> "Sandbox":
        return self

    def __exit__(self, exc_type, exc_value, traceback) -> None:
        self.close()
