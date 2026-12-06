#!/usr/bin/env python3
"""Execute a pinned host operation received by the local Pilot."""

import fcntl
import hashlib
import json
import os
import pwd
import re
import shutil
import sqlite3
import stat
import subprocess
import sys
import tempfile
import time
import urllib.request
from contextlib import closing
from pathlib import Path

STATE = Path("/var/lib/paperplanes-host-ops")
POLICY = Path("/etc/paperplanes-host-ops/releases.json")
RUNTIME = Path("/var/lib/paperplanes")
CONFIG = Path("/etc/paperplanes")
BIN = Path("/usr/local/bin")
ASSETS = RUNTIME / "assets"
DATABASE = RUNTIME / "server/runtime.sqlite3"
HOST_CONFIG = CONFIG / "hosted.json"
LIFECYCLE = Path("/etc/pilot/hosted-lifecycle.token")
SERVER = "paperplanes-server.service"
NODE = "paperplanes-node.service"
SOCKET = "paperplanes-node.socket"
PILOT = "pilot.service"
TERMINAL = {"succeeded", "failed", "rolled_back", "recovery_required"}
TAGS = re.compile(r"v[0-9][A-Za-z0-9.-]{0,78}")
DIGEST = re.compile(r"[0-9a-f]{64}")
OP_ID = re.compile(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}")
MAX_DRAIN_SECONDS = 24 * 60 * 60


def run(*args, **kwargs):
    return subprocess.run(args, check=True, timeout=kwargs.pop("timeout", 90), **kwargs)


def sync_directory(path):
    fd = os.open(path, os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def atomic(path, write, mode):
    with tempfile.TemporaryDirectory(dir=path.parent) as stage:
        temp = Path(stage) / path.name
        write(temp)
        if not temp.is_symlink():
            temp.chmod(mode)
            with temp.open("rb") as handle:
                os.fsync(handle.fileno())
        temp.replace(path)
        sync_directory(path.parent)


def save(path, value, mode=0o600):
    atomic(path, lambda temp: temp.write_text(json.dumps(value)), mode)


def read_request():
    try:
        fd = os.open(STATE / "inbox/request.json", os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except FileNotFoundError:
        return None
    with os.fdopen(fd, "rb") as source:
        info = os.fstat(source.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_uid != pwd.getpwnam("pilot").pw_uid:
            raise ValueError("Unexpected operation inbox file")
        data = source.read(4097)
    if len(data) > 4096:
        raise ValueError("Operation is too large")
    request = json.loads(data)
    if (not isinstance(request, dict) or request.keys() != {"kind", "id", "releases"}
            or request["kind"] != "upgrade" or not isinstance(request["id"], str)
            or not OP_ID.fullmatch(request["id"])):
        raise ValueError("Invalid host operation")
    return request


def local_pins():
    info = POLICY.stat(follow_symlinks=False)
    if not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
        raise ValueError("Release pins must be owned by root")
    pins = json.loads(POLICY.read_text())
    if (not isinstance(pins, dict) or pins.keys() - {"pilot", "runtime"}
            or not all(isinstance(values, dict) for values in pins.values())):
        raise ValueError("Invalid local release pins")
    return pins


def check_pins(releases):
    if not isinstance(releases, dict) or not releases or releases.keys() - {"pilot", "runtime"}:
        raise ValueError("Invalid release selection")
    policies = local_pins()
    for component, pin in releases.items():
        if (not isinstance(pin, dict) or pin.keys() != {"tag", "sha256"}
                or not isinstance(pin["tag"], str) or not TAGS.fullmatch(pin["tag"])
                or not isinstance(pin["sha256"], str) or not DIGEST.fullmatch(pin["sha256"])
                or policies.get(component, {}).get(pin["tag"]) != pin["sha256"]):
            raise ValueError(f"The {component} release is missing an approved local pin")


def check_sha(path, expected):
    with path.open("rb") as source:
        digest = hashlib.file_digest(source, "sha256").hexdigest()
    if digest != expected:
        raise ValueError(f"Checksum rejected for {path.name}")
    return digest


def fetch(url, path):
    run("curl", "--disable", "--fail", "--silent", "--show-error", "--location",
        "--proto", "=https", "--proto-redir", "=https", "--retry", "2",
        "--max-time", "300", "--output", path, url, timeout=360)


def sandbox_path():
    managed = RUNTIME / "sandbox-dir"
    path = managed.read_text().strip() if managed.exists() else None
    node_config = CONFIG / "node.env"
    if not path and node_config.exists():
        path = next((line.removeprefix("SANDBOX_DIR=") for line in node_config.read_text().splitlines()
                     if line.startswith("SANDBOX_DIR=")), None)
    if not path:
        raise ValueError("The sandbox directory is missing from the runtime install metadata and node.env")
    directory = Path(path)
    info = directory.stat()
    if (not directory.is_absolute() or directory != directory.resolve() or info.st_uid != 0
            or info.st_mode & 0o022 or info.st_dev == DATABASE.parent.stat().st_dev
            or (directory / "base-images").is_symlink()):
        raise ValueError("The runtime needs a root-owned, separately mounted sandbox filesystem")
    return directory


def stage(work, releases):
    if "pilot" in releases:
        pin = releases["pilot"]
        repo = "https://github.com/Lasdw6/paperplanes-pilot/releases/download"
        archive = work / "pilot.tar.gz"
        fetch(f"{repo}/{pin['tag']}/pilot-linux-x86_64.tar.gz", archive)
        check_sha(archive, pin["sha256"])
        candidate = work / "pilot"
        with candidate.open("wb") as out:
            run("tar", "-xOzf", archive, "pilot-linux-x86_64/pilot", stdout=out)
        candidate.chmod(0o700)
        version = run(candidate, "version", capture_output=True, text=True).stdout.split()
        if version[:2] != ["pilot", pin["tag"].removeprefix("v")]:
            raise ValueError("Pilot build version did not match the release tag")
        archive.unlink()
    if "runtime" in releases:
        pin = releases["runtime"]
        repo = f"https://github.com/Lasdw6/Paperplanes/releases/download/{pin['tag']}"
        fetch(f"{repo}/SHA256SUMS", work / "SHA256SUMS")
        check_sha(work / "SHA256SUMS", pin["sha256"])
        lines = (work / "SHA256SUMS").read_text().splitlines()
        for name in ("guest-protocol", "paperplanes", "vmlinux", "rootfs.ext4.zst"):
            matches = [line.split()[0] for line in lines if line.split()[1:] == [name]]
            if len(matches) != 1 or not DIGEST.fullmatch(matches[0]):
                raise ValueError(f"Missing release checksum for {name}")
            fetch(f"{repo}/{name}", work / name)
            check_sha(work / name, matches[0])
            if name == "guest-protocol":
                expected = (work / name).read_text().strip()
                installed = (ASSETS / "agent-rootfs.pp-guest").read_text().strip()
                if not re.fullmatch(r"[1-9][0-9]*", expected) or installed != expected:
                    raise ValueError(f"Guest protocol mismatch: release {expected!r}, installed {installed!r}")
        (work / "paperplanes").chmod(0o700)
        run(work / "paperplanes", "version", stdout=subprocess.DEVNULL)
        base_images = sandbox_path() / "base-images"
        with tempfile.TemporaryDirectory(dir=base_images) as build:
            rootfs = Path(build) / "rootfs.ext4"
            run("zstd", "-qd", work / "rootfs.ext4.zst", "-o", rootfs, timeout=300)
            rootfs.chmod(0o444)
            with rootfs.open("rb") as source:
                digest = hashlib.file_digest(source, "sha256").hexdigest()
                os.fsync(source.fileno())
            target = base_images / f"agent-rootfs-{digest}.ext4"
            if target.exists():
                if target.is_symlink():
                    raise ValueError("Managed image cannot be a symlink")
                check_sha(target, digest)
            else:
                os.link(rootfs, target)
                sync_directory(base_images)
            save(work / "rootfs.json", str(target))
        (work / "rootfs.ext4.zst").unlink()


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *_args, **_kwargs):
        return None


def local(path, *, port=8080, token=None, body=None):
    headers = {"Authorization": "Bearer " + token.read_text().strip()} if token else {}
    if body is not None:
        headers["Content-Type"] = "application/json"
    request = urllib.request.Request(
        f"http://127.0.0.1:{port}{path}", headers=headers,
        data=json.dumps(body).encode() if body is not None else None,
        method="PUT" if body is not None else "GET",
    )
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect())
    with opener.open(request, timeout=5) as response:
        return json.loads(response.read(65536))


def cordon(operation, draining):
    enrollment = json.loads(HOST_CONFIG.read_text())["enrollment"]
    body = {key: enrollment[key] for key in ("account_id", "host_id")}
    body.update({
        "mutation_id": f"{operation}-{'drain' if draining else 'open'}",
        "draining": draining,
        "budget": {"deadline_ms": int(time.time() * 1000) + 5000, "remaining_ms": 5000},
    })
    result = local("/hosted/v1/drain", port=8081, token=LIFECYCLE, body=body)
    if result.get("draining") is not draining:
        raise RuntimeError("Runtime did not confirm admission state")


def idle():
    with closing(sqlite3.connect(f"{DATABASE.as_uri()}?mode=ro", uri=True, timeout=5)) as db:
        # Include unpublished reservations. Keep any protected row intact.
        return db.execute("""
            SELECT NOT EXISTS (
                SELECT 1 FROM sandboxes WHERE deleted=0 AND
                  (dead=0 OR EXISTS (SELECT 1 FROM json_each(sandboxes.labels) WHERE key='ppr.ignore'))
                UNION ALL
                SELECT 1 FROM hosted_sandboxes WHERE json_extract(summary, '$.state') <> 'deleted'
            )
        """).fetchone()[0]


def already_draining():
    with closing(sqlite3.connect(f"{DATABASE.as_uri()}?mode=ro", uri=True, timeout=5)) as db:
        row = db.execute("SELECT draining FROM hosted_enrollment").fetchone()
        return row is None or bool(row[0])


def managed_files(releases):
    files = {}
    if "pilot" in releases:
        files[BIN / "pilot"] = 0o755
    if "runtime" in releases:
        files.update({BIN / "paperplanes": 0o755, ASSETS / "linux-x86_64.vmlinux": 0o644,
                      ASSETS / "agent-rootfs.ext4": 0, RUNTIME / "release": 0o644})
    return files


def backup(work, releases):
    for path in managed_files(releases):
        if path.is_symlink():
            (work / f"old-{path.name}").symlink_to(path.readlink())
        elif path.exists():
            install(work / f"old-{path.name}", path, 0o600)


def stop_runtime():
    run("systemctl", "stop", SERVER)
    if not idle():
        run("systemctl", "start", SERVER)
        return False
    run("systemctl", "stop", SOCKET, NODE)
    return True


def start_runtime():
    run("systemctl", "start", SOCKET, NODE, SERVER, timeout=400)


def install(path, source, mode):
    atomic(path, lambda temp: shutil.copyfile(source, temp), mode)


def probe_pilot():
    result = run(BIN / "pilot", "status", capture_output=True, text=True, timeout=15)
    return "Console connected" in result.stdout.splitlines()


def wait_healthy(releases):
    for _ in range(30):
        try:
            runtime_ok = "runtime" not in releases or local("/healthz").get("status") == "ok"
            if runtime_ok and ("pilot" not in releases or probe_pilot()):
                return
        except (OSError, ValueError, subprocess.SubprocessError):
            pass
        time.sleep(2)
    raise RuntimeError("The updated services did not become healthy")


def restore(work, releases):
    restore_runtime = "runtime" in releases and (work / "db-ready").exists()
    if restore_runtime:
        run("systemctl", "stop", SERVER, SOCKET, NODE)
        for suffix in ("", "-wal", "-shm"):
            path = DATABASE.with_name(DATABASE.name + suffix)
            original = work / f"old-{path.name}"
            if original.exists():
                atomic(path, lambda temp: shutil.copy2(original, temp), 0o600)
                shutil.chown(path, user="paperplanes", group="paperplanes")
            else:
                path.unlink(missing_ok=True)
    restore_files = releases if restore_runtime else {k: v for k, v in releases.items() if k != "runtime"}
    for path, mode in managed_files(restore_files).items():
        previous = work / f"old-{path.name}"
        if previous.is_symlink():
            atomic(path, lambda temp: temp.symlink_to(previous.readlink()), mode)
        elif previous.exists():
            install(path, previous, mode)
        else:
            path.unlink(missing_ok=True)
    if "runtime" in releases:
        start_runtime()
    if "pilot" in releases:
        run("systemctl", "restart", PILOT)
    wait_healthy(releases)


def apply(work, releases, progress):
    if "runtime" in releases:
        if not stop_runtime():
            progress("draining")
            return False
        for suffix in ("", "-wal", "-shm"):
            path = DATABASE.with_name(DATABASE.name + suffix)
            if path.exists():
                    install(work / f"old-{path.name}", path, 0o600)
        save(work / "db-ready", True)
        install(BIN / "paperplanes", work / "paperplanes", 0o755)
        install(ASSETS / "linux-x86_64.vmlinux", work / "vmlinux", 0o644)
        rootfs = json.loads((work / "rootfs.json").read_text())
        atomic(ASSETS / "agent-rootfs.ext4", lambda temp: temp.symlink_to(rootfs), 0)
        atomic(RUNTIME / "release", lambda temp: temp.write_text(releases["runtime"]["tag"] + "\n"), 0o644)
        start_runtime()
    if "pilot" in releases:
        install(BIN / "pilot", work / "pilot", 0o755)
        run("systemctl", "restart", PILOT)
    progress("verifying")
    wait_healthy(releases)
    save(work / "committed", True)
    return True


def execute(request):
    operation = request["id"]
    status = STATE / "status" / f"{operation}.json"
    previous = json.loads(status.read_text()) if status.exists() else "queued"
    work = STATE / "work" / operation
    if previous in TERMINAL:
        if previous != "recovery_required" and work.exists():
            shutil.rmtree(work)
        return
    work.mkdir(parents=True, exist_ok=True)
    intent = work / "intent.json"
    if intent.exists() and json.loads(intent.read_text()) != request:
        raise ValueError("Operation ID already has a different request")
    save(intent, request)
    releases = request["releases"]

    def progress(phase):
        save(status, phase, 0o644)

    def reopen():
        if "runtime" in releases and (work / "cordon").exists():
            cordon(operation, False)

    try:
        if (work / "committed").exists():
            reopen()
            progress("succeeded")
        elif previous in {"applying", "verifying"}:
            restore(work, releases)
            reopen()
            progress("rolled_back")
        else:
            check_pins(releases)
            if previous in {"staging", "queued"}:
                progress("staging")
                stage(work, releases)
                backup(work, releases)
            if "runtime" in releases:
                progress("draining")
                marker = work / "cordon"
                if not marker.exists():
                    if already_draining():
                        raise RuntimeError("The runtime is already drained or has no hosted enrollment")
                    save(marker, time.time())
                cordon(operation, True)
                if time.time() - json.loads(marker.read_text()) > MAX_DRAIN_SECONDS:
                    raise RuntimeError("Timed out waiting for sandboxes to finish")
                if not idle():
                    return
            progress("applying")
            if not apply(work, releases, progress):
                return
            reopen()
            progress("succeeded")
    except (OSError, ValueError, RuntimeError, KeyError, StopIteration, sqlite3.Error, subprocess.SubprocessError) as error:
        print(f"Host operation {operation} failed: {error}", file=sys.stderr)
        try:
            failure = "failed"
            if (work / "committed").exists():
                # Reopening admissions is retryable. Never restore a DB after
                # an open request may have committed at the runtime.
                return
            if status.exists() and json.loads(status.read_text()) in {"applying", "verifying"}:
                restore(work, releases)
                failure = "rolled_back"
            reopen()
            progress(failure)
        except (OSError, ValueError, RuntimeError, KeyError, subprocess.SubprocessError) as recovery:
            print(f"Host operation {operation} needs operator recovery: {recovery}", file=sys.stderr)
            progress("recovery_required")
            return
    shutil.rmtree(work)


def enable():
    if not local_pins():
        raise ValueError("Configure an approved release pin before enabling host operations")
    pilot = pwd.getpwnam("pilot")
    if STATE.is_symlink():
        raise ValueError("Operation state must be a real directory")
    STATE.mkdir(mode=0o755, exist_ok=True)
    STATE.chmod(0o755)
    for name, mode in (("inbox", 0o700), ("status", 0o755), ("work", 0o700)):
        directory = STATE / name
        directory.mkdir(mode=mode, exist_ok=True)
        if directory.is_symlink():
            raise ValueError("Operation directories must be real directories")
        directory.chmod(mode)
        if name == "inbox":
            os.chown(directory, pilot.pw_uid, pilot.pw_gid)
    run("systemctl", "enable", "--now", "paperplanes-host-ops.timer")
    run("systemctl", "restart", PILOT)


if __name__ == "__main__":
    if os.geteuid() != 0 or sys.argv[1:] not in ([], ["--enable"]):
        sys.exit("Usage: sudo paperplanes-host-ops [--enable]")
    if sys.argv[1:]:
        enable()
    elif STATE.is_dir():
        with (STATE / "executor.lock").open("a") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                sys.exit(0)
            operation = read_request()
            if operation:
                execute(operation)
