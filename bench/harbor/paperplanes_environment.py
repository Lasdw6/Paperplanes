"""Harbor environment for prebuilt Paperplanes task profiles."""

import io
import json
import os
import shlex
import ssl
import tarfile
from pathlib import Path, PurePosixPath
from time import monotonic
from urllib.parse import quote, urlsplit
from uuid import uuid4

import httpx
from harbor.environments.base import BaseEnvironment, ExecResult
from harbor.models.trial.paths import EnvironmentPaths


class PaperplanesEnvironment(BaseEnvironment):
    _client: httpx.AsyncClient | None = None
    _sandbox_id: str | None = None

    @staticmethod
    def type() -> str:
        return "paperplanes"

    def _validate_definition(self):
        with Path(os.environ["PP_HARBOR_PROFILES"]).open(encoding="utf-8") as config:
            profiles = json.load(config)
        if self.environment_name not in profiles:
            raise ValueError(f"No prebuilt Paperplanes profile for {self.environment_name}")
        definition = profiles[self.environment_name]
        self._profile_id = definition["profile_id"]
        self._workdir = definition["workdir"]
        self._image_env = definition.get("env", {})
        if not self._workdir.startswith("/"):
            raise ValueError("Workdir must be an absolute guest path")

    async def _request(self, method: str, path: str = "", *, create=False, **kwargs):
        if self._client is None or (not create and self._sandbox_id is None):
            raise RuntimeError("Paperplanes environment is not running")
        endpoint = "/v0/sandboxes"
        if not create:
            endpoint += "/" + quote(self._sandbox_id, safe="")
        token_name = "PP_BENCH_ADMIN_TOKEN" if method == "DELETE" else "PP_BENCH_OPERATE_TOKEN"
        response = await self._client.request(
            method,
            endpoint + path,
            headers={
                "Authorization": "Bearer " + os.environ[token_name],
                **kwargs.pop("headers", {}),
            },
            **kwargs,
        )
        if not response.is_success and not (method == "DELETE" and response.status_code == 404):
            raise RuntimeError(f"Paperplanes {method} returned HTTP {response.status_code}")
        return response

    async def start(self, force_build: bool) -> None:
        if force_build:
            raise ValueError("Build and register the task image before starting Harbor")
        if self._client is not None:
            raise RuntimeError("Paperplanes environment already started")
        base_url = os.environ["PP_BENCH_URL"]
        url = urlsplit(base_url)
        if url.scheme != "https" and not (
            url.scheme == "http" and url.hostname in {"localhost", "127.0.0.1", "::1"}
        ):
            raise ValueError("Use HTTPS or a loopback tunnel for the runtime API")
        context = ssl.create_default_context(cafile=os.environ.get("PP_BENCH_CA_FILE"))
        self._client = httpx.AsyncClient(base_url=base_url, verify=context, timeout=320)
        started = monotonic()
        try:
            response = await self._request(
                "POST", create=True, json={"profile_id": self._profile_id}
            )
            self._sandbox_id = response.json()["id"]
            self.logger.info("Paperplanes provisioning seconds %.3f", monotonic() - started)
            # Exported container filesystems miss the device aliases Docker adds.
            await self._checked_exec(
                "ln -sfn /proc/self/fd /dev/fd && "
                "ln -sfn /proc/self/fd/0 /dev/stdin && "
                "ln -sfn /proc/self/fd/1 /dev/stdout && "
                "ln -sfn /proc/self/fd/2 /dev/stderr"
            )
            paths = EnvironmentPaths.for_os(self.os)
            result = await self.ensure_dirs(
                [paths.agent_dir, paths.verifier_dir, paths.artifacts_dir], chmod=False
            )
            if result is not None and result.return_code:
                raise RuntimeError("Could not create Harbor output directories")
            await self._upload_environment_dir_after_start()
        except BaseException:
            await self.stop(delete=True)
            raise

    async def stop(self, delete: bool) -> None:
        if self._client is None:
            return
        if delete and self._sandbox_id is not None:
            await self._request("DELETE")
        await self._client.aclose()
        self._client = None
        self._sandbox_id = None

    async def exec(
        self,
        command: str,
        cwd: str | None = None,
        env: dict[str, str] | None = None,
        timeout_sec: int | None = None,
        user: str | int | None = None,
    ) -> ExecResult:
        if self._resolve_user(user) not in (None, "root", 0, "0"):
            raise ValueError("Paperplanes task profiles require a root image")
        variables = {**self._image_env, **(self._merge_env(env) or {})}
        argv = [
            "/usr/bin/env",
            "--",
            *(f"{key}={value}" for key, value in variables.items()),
            "/bin/sh",
            "-c",
            'cd -- "$1" && exec /bin/sh -c "$2"',
            "paperplanes",
            cwd or self._workdir,
            command,
        ]
        response = await self._request(
            "POST",
            "/exec",
            json={"argv": argv, "timeout_ms": min(timeout_sec or 300, 300) * 1000},
        )
        result = response.json()
        return ExecResult(
            return_code=result["exit_code"], stdout=result["stdout"], stderr=result["stderr"]
        )

    async def _checked_exec(self, command: str):
        result = await self.exec(command, cwd="/")
        if result.return_code:
            raise RuntimeError(f"Paperplanes guest file operation exited {result.return_code}")

    async def _put(self, target: str, contents: bytes):
        if len(contents) > 1024 * 1024:
            raise ValueError("Paperplanes guest file API limit is 1 MiB")
        await self._request(
            "PUT",
            "/files",
            params={"path": target},
            content=contents,
            headers={"Content-Type": "application/octet-stream"},
        )

    async def _get(self, source: str) -> bytes:
        response = await self._request("GET", "/files", params={"path": source})
        return response.content

    async def upload_file(self, source_path: Path | str, target_path: str):
        source = Path(source_path)
        parent = shlex.quote(str(PurePosixPath(target_path).parent))
        await self._checked_exec(f"mkdir -p -- {parent}")
        await self._put(target_path, source.read_bytes())
        if source.stat().st_mode & 0o111:
            await self._checked_exec(f"chmod +x -- {shlex.quote(target_path)}")

    async def download_file(self, source_path: str, target_path: Path | str):
        content = await self._get(source_path)
        target = Path(target_path)
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(content)

    async def upload_dir(self, source_dir: Path | str, target_dir: str):
        archive = io.BytesIO()
        with tarfile.open(fileobj=archive, mode="w:gz") as stream:
            stream.add(source_dir, arcname=".")
        tmp = f"/tmp/harbor-{uuid4().hex}.tgz"
        target = shlex.quote(target_dir)
        await self._put(tmp, archive.getvalue())
        try:
            await self._checked_exec(f"mkdir -p -- {target} && tar -xzf {tmp} -C {target}")
        finally:
            await self._checked_exec(f"rm -f -- {tmp}")

    async def download_dir(self, source_dir: str, target_dir: Path | str):
        tmp = f"/tmp/harbor-{uuid4().hex}.tgz"
        try:
            await self._checked_exec(f"tar -czf {tmp} -C {shlex.quote(source_dir)} .")
            contents = await self._get(tmp)
        finally:
            await self._checked_exec(f"rm -f -- {tmp}")
        Path(target_dir).mkdir(parents=True, exist_ok=True)
        with tarfile.open(fileobj=io.BytesIO(contents), mode="r:gz") as stream:
            stream.extractall(target_dir, filter="data")
