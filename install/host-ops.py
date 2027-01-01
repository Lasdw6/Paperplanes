#!/usr/bin/env python3
"""Execute a pinned host operation received by the local Pilot."""

import errno
import fcntl
import functools
import hashlib
import http.client
import json
import os
import pwd
import re
import shutil
import socket
import sqlite3
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import time
import tomllib
import urllib.request
from contextlib import closing
from pathlib import Path
from uuid import UUID

from release_statement import (
    ARCHIVE_FORMAT, EXECUTOR_BUNDLE, EXECUTOR_FILES, MAX_EXECUTOR_BUNDLE, MAX_KEYS_FILE,
    RUNTIME_ARCHIVE, RUNTIME_FILES, ReleaseError, unpack, validate_keys, verify,
)
from upgrade_compat import (
    NODE_PROTOCOL_REATTACH, ReleaseCompat, firecracker_version, installed_guest_protocol,
    SleepCheckpointRemovalPending, sleep_checkpoint_ids,
)
from upgrade_node import node_call

STATE = Path("/var/lib/paperplanes-host-ops")
EXECUTOR = Path("/usr/local/sbin/paperplanes-host-ops")
EXECUTORS = Path("/usr/local/lib/paperplanes-host-ops")
EXECUTOR_UPDATE = "executor-update.json"
POLICY = Path("/etc/paperplanes-host-ops/releases.json")
RELEASE_KEYS = POLICY.with_name("release-keys.json")
SPOT = Path("/run/paperplanes-spot-draining")
SPOT_LOCK = SPOT.with_suffix(".lock")
RUNTIME = Path("/var/lib/paperplanes")
CONFIG = Path("/etc/paperplanes")
BIN = Path("/usr/local/bin")
ASSETS = RUNTIME / "assets"
DATABASE = RUNTIME / "server/runtime.sqlite3"
HOST_CONFIG = CONFIG / "hosted.json"
LIFECYCLE = Path("/etc/pilot/hosted-lifecycle.token")
HOSTED_NODE = "local-firecracker"
SERVER = "paperplanes-server.service"
NODE = "paperplanes-node.service"
SOCKET = "paperplanes-node.socket"
PILOT = "pilot.service"
PILOT_CONFIG = Path("/etc/pilot/pilot.toml")
PILOT_ENROLLMENT = Path("/etc/pilot/hosted-enrollment.json")
PILOT_SOCKET = Path("/run/pilot/admin.sock")
SYSTEMD = Path("/etc/systemd/system")
SERVICE_LIMIT = Path("/run/systemd/system/paperplanes-host-ops.service.d/sleepers.conf")
PROTOCOL = 2
TERMINAL = {"succeeded", "failed", "rolled_back", "cancelled", "recovery_required"}
TAGS = re.compile(r"v[0-9][A-Za-z0-9.-]{0,78}")
DIGEST = re.compile(r"[0-9a-f]{64}")
IDENTIFIER = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,127}")
OP_ID = re.compile(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}")
MAX_DRAIN_SECONDS = 24 * 60 * 60
DEFAULT_UPGRADE_MS = 2 * 60 * 60 * 1000
SEMVER = re.compile(
    r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    r"(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?"
    r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?"
)
MAX_FORWARD_PILOT_WAIT_SECONDS = 15 * 60
DISK_RESERVE = 64 * 1024 * 1024
OP_ERRORS = (OSError, ValueError, TypeError, RuntimeError, KeyError, sqlite3.Error,
             subprocess.SubprocessError, http.client.HTTPException, tarfile.TarError)


class RetainedArchiveUncertain(RuntimeError):
    """The node is offline and restarting it could change an unverified archive."""


class SleepCutoverBlocked(RetainedArchiveUncertain):
    pass


class DrainProbeFailed(RuntimeError):
    """A repeated failure stops a drain and reopens admission."""

    def __init__(self, reason, counts=None):
        super().__init__(reason)
        self.counts = counts


class SleepTransition(RuntimeError):
    """The power state may settle on the next drain check."""


class RetainedStorageUnavailable(RetainedArchiveUncertain):
    """The archive inventory could not be read and can be retried."""


class SandboxMountUnavailable(ValueError):
    """The configured sandbox filesystem is absent."""


def run(*args, **kwargs):
    return subprocess.run(args, check=True, timeout=kwargs.pop("timeout", 90), **kwargs)


def boot_time():
    return Path("/proc/sys/kernel/random/boot_id").read_text().strip(), time.clock_gettime(time.CLOCK_BOOTTIME)


def forward_pilot_wait_expired(path):
    boot, uptime = boot_time()
    elapsed = 0
    if path.exists():
        previous = json.loads(path.read_text())
        # Carry completed intervals across reboot. Time before the last
        # checkpoint or since this boot counts without reading the wall clock.
        since_checkpoint = uptime - previous["uptime"] if previous["boot"] == boot else uptime
        elapsed = previous["elapsed"] + max(0, since_checkpoint)
    save(path, {"boot": boot, "uptime": uptime, "elapsed": elapsed})
    return elapsed >= MAX_FORWARD_PILOT_WAIT_SECONDS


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


def read_inbox(name):
    try:
        inbox = os.open(STATE / "inbox", os.O_DIRECTORY | os.O_NOFOLLOW)
        try:
            fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=inbox)
        finally:
            os.close(inbox)
    except FileNotFoundError:
        return None
    with os.fdopen(fd, "rb") as source:
        info = os.fstat(source.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_uid != pwd.getpwnam("pilot").pw_uid:
            raise ValueError("Unexpected operation inbox file")
        data = source.read(4097)
    if len(data) > 4096:
        raise ValueError("Operation is too large")
    return json.loads(data)


def read_request():
    request = read_inbox("request.json")
    return None if request is None else validate_request(request)


def validate_request(request):
    required = {"kind", "id", "releases"}
    if isinstance(request, dict) and "protocol" in request:
        if type(request["protocol"]) is not int or request["protocol"] != PROTOCOL:
            raise ValueError("Unsupported host operations protocol")
        required.update(("protocol", "account_id", "host_id"))
        for name in ("account_id", "host_id"):
            if not isinstance(request.get(name), str) or not IDENTIFIER.fullmatch(request[name]):
                raise ValueError(f"Invalid operation {name}")
    if (not isinstance(request, dict) or not required <= request.keys()
            or request.keys() - required - {"not_before_ms", "deadline_ms", "release_statements"}
            or request["kind"] != "upgrade" or not isinstance(request["id"], str)
            or not OP_ID.fullmatch(request["id"])):
        raise ValueError("Invalid host operation")
    for field in ("not_before_ms", "deadline_ms"):
        if field in request and (type(request[field]) is not int or not 0 < request[field] < 2**53):
            raise ValueError(f"Invalid {field}")
    if request.get("not_before_ms", 0) >= request.get("deadline_ms", 2**53):
        raise ValueError("The deadline must follow not-before")
    validate_releases(request["releases"])
    if "release_statements" in request:
        proofs = request["release_statements"]
        if (request.get("protocol") != PROTOCOL or not isinstance(proofs, dict) or not proofs
                or proofs.keys() - request["releases"].keys()):
            raise ValueError("Invalid release statement selection")
        for proof in proofs.values():
            unpack(proof)
    return request


def cancellation_requested(operation):
    try:
        return read_inbox("cancel.json") == operation
    except OP_ERRORS as error:
        print(f"Could not read cancellation for {operation}: {error}", file=sys.stderr)
        return False


def protected_directory(path):
    info = path.stat(follow_symlinks=False)
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
        raise ValueError("Host operations requires a root-owned directory")


def root_json(path, limit):
    protected_directory(path.parent)
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as source:
        info = os.fstat(source.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
            raise ValueError("Host operations policy must be a root-owned regular file")
        data = source.read(limit + 1)
    if len(data) > limit:
        raise ValueError("Host operations policy is too large")
    return json.loads(data)


def local_pins():
    try:
        pins = root_json(POLICY, 65536)
    except FileNotFoundError:
        return {}
    if (not isinstance(pins, dict) or pins.keys() - {"pilot", "runtime"}
            or not all(isinstance(values, dict) for values in pins.values())):
        raise ValueError("Invalid local release pins")
    return pins


def validate_releases(releases):
    if not isinstance(releases, dict) or not releases or releases.keys() - {"pilot", "runtime"}:
        raise ValueError("Invalid release selection")
    for component, pin in releases.items():
        if (not isinstance(pin, dict) or pin.keys() != {"tag", "sha256"}
                or not isinstance(pin["tag"], str) or not TAGS.fullmatch(pin["tag"])
                or not isinstance(pin["sha256"], str) or not DIGEST.fullmatch(pin["sha256"])):
            raise ValueError(f"Invalid {component} release pin")


def check_pins(releases, proofs=None):
    validate_releases(releases)
    policies = local_pins()
    signed = set()
    for component, pin in releases.items():
        if policies.get(component, {}).get(pin["tag"]) == pin["sha256"]:
            continue
        if not proofs or component not in proofs:
            raise ValueError(f"The {component} release is missing an approved local pin")
        try:
            keys = validate_keys(root_json(RELEASE_KEYS, MAX_KEYS_FILE))
        except ReleaseError:
            raise
        except (OSError, ValueError, TypeError) as error:
            raise ReleaseError("release_trust_unavailable") from error
        verify(component, pin, proofs[component], keys)
        signed.add(component)
    return signed


def check_sha(path, expected):
    with path.open("rb") as source:
        digest = hashlib.file_digest(source, "sha256").hexdigest()
    if digest != expected:
        raise ValueError(f"Checksum rejected for {path.name}")
    return digest


def fetch(url, path):
    available = shutil.disk_usage(path.parent).free - DISK_RESERVE
    if available <= 0:
        raise RuntimeError(f"Insufficient disk space for {path.name}")
    run("curl", "--disable", "--fail", "--silent", "--show-error", "--location",
        "--proto", "=https", "--proto-redir", "=https", "--retry", "2",
        "--max-time", "300", "--max-filesize", str(available), "--output", path, url, timeout=360)


def require_space(*allocations):
    by_device = {}
    for directory, size in allocations:
        device = directory.stat().st_dev
        _, needed = by_device.get(device, (directory, DISK_RESERVE))
        by_device[device] = (directory, needed + size)
    for directory, needed in by_device.values():
        if shutil.disk_usage(directory).free < needed:
            raise RuntimeError(f"Insufficient disk space on {directory} (need {needed} free bytes)")


def version(binary, component):
    fields = run(binary, "version", capture_output=True, text=True, timeout=15).stdout.split()
    if len(fields) < 2 or fields[0] != component:
        raise ValueError(f"Could not read the {component} version")
    return fields[1]


def semver_key(value):
    match = SEMVER.fullmatch(value)
    if not match:
        raise ValueError(f"Cannot order release version {value!r}")
    pre = []
    for identifier in match[4].split(".") if match[4] else ():
        if identifier.isdigit():
            if len(identifier) > 1 and identifier.startswith("0"):
                raise ValueError(f"Cannot order release version {value!r}")
            pre.append((0, int(identifier)))
        else:
            pre.append((1, identifier))
    return tuple(map(int, match.groups()[:3])), match[4] is None, pre


def check_no_downgrades(releases, installed):
    for component, pin in releases.items():
        if semver_key(pin["tag"][1:]) < semver_key(installed[component]):
            raise ValueError(f"Downgrade refused for {component}: {installed[component]} to {pin['tag']}")


def installed_versions():
    return {component: version(BIN / binary, binary)
            for component, binary in (("runtime", "paperplanes"), ("pilot", "pilot"))}


def sandbox_path():
    managed = RUNTIME / "sandbox-dir"
    path = managed.read_text().strip() if managed.exists() else None
    node_config = CONFIG / "node.env"
    if node_config.exists():
        configured = next((line.removeprefix("SANDBOX_DIR=") for line in node_config.read_text().splitlines()
                           if line.startswith("SANDBOX_DIR=")), None)
        if path and configured and Path(path) != Path(configured):
            raise ValueError(f"Sandbox directory {path} differs from the node directory {configured}")
        path = path or configured
    if not path:
        raise ValueError("The sandbox directory is missing from the runtime install metadata and node.env")
    directory = Path(path)
    info = directory.stat()
    if info.st_dev == DATABASE.parent.stat().st_dev:
        raise SandboxMountUnavailable(f"{directory}: the runtime needs a separately mounted sandbox filesystem")
    if (not directory.is_absolute() or directory != directory.resolve() or info.st_uid != 0
            or info.st_mode & 0o022 or (directory / "base-images").is_symlink()):
        raise ValueError("The runtime needs a root-owned, separately mounted sandbox filesystem")
    return directory


def check_pilot_protocol(binary):
    try:
        output = run(binary, "host-ops-protocol", capture_output=True, text=True, timeout=15)
    except OP_ERRORS as error:
        raise RuntimeError("Pilot does not support owner-approved host operations protocol 2") from error
    if output.stdout.strip() != str(PROTOCOL):
        raise RuntimeError("Pilot does not support owner-approved host operations protocol 2")


def check_guest_protocol(work):
    expected = (work / "guest-protocol").read_text().strip()
    installed = installed_guest_protocol(ASSETS)
    if not re.fullmatch(r"[1-9][0-9]*", expected) or installed != expected:
        raise ValueError(f"Guest protocol mismatch: release {expected!r}, installed {installed!r}")
    return expected


def unpack_executor(bundle, directory):
    if directory.exists():
        shutil.rmtree(directory)
    directory.mkdir(mode=0o700)
    remaining = set(EXECUTOR_FILES)
    with tarfile.open(bundle, "r:") as package:
        for entry in package:
            if entry.name not in remaining or not entry.isfile() or not 0 < entry.size <= MAX_EXECUTOR_BUNDLE:
                raise ValueError("Unexpected file in host executor bundle")
            with package.extractfile(entry) as source, (directory / entry.name).open("wb") as target:
                shutil.copyfileobj(source, target)
                target.flush()
                os.fsync(target.fileno())
            remaining.remove(entry.name)
    if remaining:
        raise ValueError("Host executor bundle is missing required files")
    sync_directory(directory)
    sync_directory(directory.parent)


def unpack_runtime(work, url, sha256):
    archive = work / "runtime.tar.gz"
    fetch(url + "/" + RUNTIME_ARCHIVE, archive)
    check_sha(archive, sha256)
    names = set(RUNTIME_FILES)
    limits = {"release-keys.json": MAX_KEYS_FILE, EXECUTOR_BUNDLE: MAX_EXECUTOR_BUNDLE}
    seen = set()
    with tarfile.open(archive, "r|gz") as package:
        header = package.next()
        if (header is None or header.name != "host-upgrade-format" or not header.isfile()
                or header.size != len(ARCHIVE_FORMAT)
                or package.extractfile(header).read() != ARCHIVE_FORMAT):
            raise ValueError("Unsupported runtime upgrade archive format")
        for entry in iter(package.next, None):
            if (entry.name not in names | limits.keys() or entry.name in seen or not entry.isfile()
                    or entry.size > limits.get(entry.name, entry.size)):
                raise ValueError(f"Unexpected file in runtime upgrade archive: {entry.name!r}")
            require_space((work, entry.size))
            with package.extractfile(entry) as source, (work / entry.name).open("wb") as target:
                shutil.copyfileobj(source, target)
            seen.add(entry.name)
    archive.unlink()
    if names - seen:
        raise ValueError("Runtime upgrade archive is missing required files")
    if "release-keys.json" in seen:
        validate_keys(json.loads((work / "release-keys.json").read_bytes()))
    if EXECUTOR_BUNDLE in seen:
        unpack_executor(work / EXECUTOR_BUNDLE, work / "executor")


def unpack_image(archive, image):
    # The runtime hashes the whole image after every boot. Without --sparse this
    # writes every zero, and reading them back outlasts the first creates.
    run("zstd", "-qd", "--sparse", archive, "-o", image, timeout=300)


def stage(work, releases, signed=()):
    require_space((work, 0))
    if "pilot" in releases:
        pin = releases["pilot"]
        repo = "https://github.com/Lasdw6/paperplanes-pilot/releases/download"
        archive = work / "pilot.tar.gz"
        fetch(f"{repo}/{pin['tag']}/pilot-linux-x86_64.tar.gz", archive)
        check_sha(archive, pin["sha256"])
        candidate = work / "pilot"
        with tarfile.open(archive, "r:gz") as package:
            member = package.getmember("pilot-linux-x86_64/pilot")
            if not member.isfile():
                raise ValueError("Pilot binary must be a regular file")
            require_space((work, member.size))
        with candidate.open("wb") as out:
            run("tar", "-xOzf", archive, "pilot-linux-x86_64/pilot", stdout=out)
        candidate.chmod(0o700)
        if version(candidate, "pilot") != pin["tag"].removeprefix("v"):
            raise ValueError("Pilot build version did not match the release tag")
        check_pilot_protocol(candidate)
        if (STATE / "signed-releases").exists() and run(
            candidate, "host-ops-signed-releases", capture_output=True, text=True, timeout=15
        ).stdout.strip() != "1":
            raise ValueError("Pilot does not support signed host releases")
        archive.unlink()
    if "runtime" in releases:
        (work / "release-keys.json").unlink(missing_ok=True)
        if (work / "executor").exists():
            shutil.rmtree(work / "executor")
        pin = releases["runtime"]
        repo = f"https://github.com/Lasdw6/Paperplanes/releases/download/{pin['tag']}"
        if "runtime" in signed:
            unpack_runtime(work, repo, pin["sha256"])
        else:
            fetch(f"{repo}/SHA256SUMS", work / "SHA256SUMS")
            check_sha(work / "SHA256SUMS", pin["sha256"])
            lines = (work / "SHA256SUMS").read_text().splitlines()
            for name in RUNTIME_FILES:
                matches = [line.split()[0] for line in lines if line.split()[1:] == [name]]
                if len(matches) != 1 or not DIGEST.fullmatch(matches[0]):
                    raise ValueError(f"Missing release checksum for {name}")
                fetch(f"{repo}/{name}", work / name)
                check_sha(work / name, matches[0])
                if name == "guest-protocol":
                    check_guest_protocol(work)
        expected = check_guest_protocol(work)
        (work / "paperplanes").chmod(0o700)
        manifest = ReleaseCompat.load(work / "upgrade-compat.json")
        if manifest.guest_protocol != expected or manifest.firecracker_version != firecracker_version():
            raise ValueError("Release compatibility does not match the installed guest or Firecracker")
        check_sha(work / "vmlinux", manifest.kernel_sha256)
        compiled = json.loads(run(work / "paperplanes", "version", "--upgrade-compat",
                                  capture_output=True, text=True, timeout=15).stdout)
        if compiled != {"node_protocol": manifest.node_protocol, "state_schema": manifest.state_schema}:
            raise ValueError("Release compatibility does not match the runtime binary")
        if version(work / "paperplanes", "paperplanes") != pin["tag"].removeprefix("v"):
            raise ValueError("Runtime build version did not match the release tag")
        base_images = sandbox_path() / "base-images"
        listing = run("zstd", "-lv", work / "rootfs.ext4.zst",
                      capture_output=True, text=True).stdout
        size = re.search(r"^Decompressed Size:.*\((\d+) B\)", listing, re.MULTILINE)
        if size is None:
            raise ValueError("Cannot determine uncompressed root filesystem size")
        require_space((base_images, int(size[1])))
        with tempfile.TemporaryDirectory(dir=base_images) as build:
            rootfs = Path(build) / "rootfs.ext4"
            unpack_image(work / "rootfs.ext4.zst", rootfs)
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


def open_db(path, mode="ro"):
    return closing(sqlite3.connect(f"{path.as_uri()}?mode={mode}", uri=True, timeout=5))


def retained_archive_entries():
    root = sandbox_path() / "retained"
    try:
        info = root.lstat()
    except FileNotFoundError:
        return {}
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.geteuid() or info.st_mode & 0o022:
        raise ValueError(f"{root}: retained archive directory has unsafe ownership or permissions")
    return {path.name: path for path in sorted(root.iterdir())}


def read_archive_record(path):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.geteuid() or info.st_mode & 0o022:
            raise ValueError(f"{path}: invalid archived ownership record")
        with os.fdopen(fd, encoding="utf-8", closefd=False) as source:
            try:
                return json.load(source)
            except ValueError as error:
                raise ValueError(f"{path}: {error}") from error
    finally:
        os.close(fd)


def retained_hold_path():
    return CONFIG / "retained-cutover.json"


def retained_hold_record():
    path = retained_hold_path()
    try:
        record = read_archive_record(path)
    except FileNotFoundError:
        return None
    if isinstance(record, str):
        record = {"operation": record, "sleepers": {}}
    if (not isinstance(record, dict) or set(record) != {"operation", "sleepers"}
            or not isinstance(record["operation"], str) or not OP_ID.fullmatch(record["operation"])
            or not isinstance(record["sleepers"], dict)):
        raise RetainedArchiveUncertain(f"{path}: invalid retained cutover hold")
    return record


def retained_hold_owner():
    record = retained_hold_record()
    return record["operation"] if record else None


def clear_retained_hold(operation):
    owner = retained_hold_owner()
    if owner is None:
        return
    if owner != operation:
        raise RetainedArchiveUncertain(f"{retained_hold_path()}: held by host operation {owner}")
    retained_hold_path().unlink()
    sync_directory(CONFIG)


def clear_orphaned_retained_hold(operation, *, missing_sleepers=(), allow_healthy=()):
    if not OP_ID.fullmatch(operation):
        raise ValueError("Expected the operation ID printed in the retained cutover hold")
    if any(os.path.lexists(STATE / name) for name in ("active.json", "active-v2.json")):
        raise RuntimeError("Resume or recover the active host operation before clearing its hold")
    work = STATE / "work" / operation
    status = STATE / "status" / f"{operation}.json"
    has_status = os.path.lexists(status)
    phase = json.loads(status.read_text()) if has_status else None
    # In operator recovery, keep the journal and receipt after moving the
    # active record into the operation directory.
    if phase != "recovery_required" and (os.path.lexists(work)
                                         or (has_status and phase not in TERMINAL)):
        raise RuntimeError("Recover the unfinished host operation before clearing its hold")
    owner = retained_hold_owner()
    if owner is None:
        return
    if owner != operation:
        raise RetainedArchiveUncertain(f"{retained_hold_path()}: held by host operation {owner}")
    try:
        release = ReleaseCompat.load(ASSETS / "upgrade-compat.json")
    except FileNotFoundError:
        release = None
    sleepers = retained_hold_record()["sleepers"]
    if sleepers:
        for unit in (SERVER, SOCKET, NODE):
            state = run("systemctl", "show", "--property=ActiveState", "--value", unit,
                        capture_output=True, text=True, timeout=5).stdout.strip()
            if state == "failed":
                def pid(property_name):
                    return run("systemctl", "show", f"--property={property_name}", "--value", unit,
                               capture_output=True, text=True, timeout=5).stdout.strip()
                if all(pid(property_name) == "0" for property_name in ("MainPID", "ControlPID")):
                    group = pid("ControlGroup")
                    if not group:
                        continue
                    events = (Path("/sys/fs/cgroup") / group.lstrip("/") / "cgroup.events")
                    try:
                        population = events.read_text().splitlines()
                    except FileNotFoundError:
                        continue
                    if "populated 0" in population:
                        continue
            if state != "inactive":
                raise RuntimeError(f"Stop {unit} before clearing the held sleeper cohort")
    isolated = isolate_held_sleepers(operation, sleepers, missing_sleepers, allow_healthy) if (
        sleepers or missing_sleepers or allow_healthy) else {}
    check_held_storage(work, release, rollback=True, quarantined=quarantined_archives(operation),
                       isolated={instance: path for instance, (path, _) in isolated.items()})
    for instance, (path, evidence) in isolated.items():
        proof = sleepers[instance]
        path.mkdir(mode=0o700, exist_ok=True)
        sync_directory(path.parent)
        save(path / "held-recovery.json", evidence)
        print(f"{proof['sandbox_id']}: sleeper needs operator recovery at {path}. "
              f"{evidence['finding']}", file=sys.stderr)
    if isolated:
        result = status.with_suffix(".result.json")
        previous = json.loads(result.read_text()) if result.exists() else {"phase": "recovery_required"}
        reasons = [f"{sleepers[id]['sandbox_id']}: quarantined sleeper needs operator recovery at {path}. {evidence['finding']}"
                   for id, (path, evidence) in isolated.items()]
        save(result, {**previous, "reason": summarize_archive_blockers(reasons)}, 0o644)
    clear_retained_hold(operation)


def quarantined_archives(operation):
    sandbox_dir = sandbox_path()
    recovery = sandbox_dir / "retained-recovery"
    quarantine = recovery / operation
    try:
        protected_directory(recovery)
        protected_directory(quarantine)
        entries = list(quarantine.iterdir())
    except FileNotFoundError:
        return set()
    device = sandbox_dir.stat().st_dev
    isolated = set()
    for path in entries:
        sandbox = path.name.removesuffix(".deleting")
        try:
            id = UUID(sandbox)
        except ValueError:
            continue
        if id.int == 0 or str(id) != sandbox:
            continue
        info = path.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.geteuid() or info.st_dev != device:
            raise RetainedArchiveUncertain(f"{path}: invalid quarantined archive")
        isolated.add(sandbox)
    return isolated


def sleeper_recovery_paths(sandbox_dir):
    # A manually isolated sleeper has a distinct name so that normal node
    # startup cannot turn it into a departed jail or discard its checkpoint.
    jails = sandbox_dir / "jails"
    try:
        vmm_dirs = list(jails.iterdir())
    except FileNotFoundError:
        return
    for vmm in vmm_dirs:
        if not vmm.is_dir():
            continue
        for jail in vmm.iterdir():
            sandbox = jail.name.removesuffix(".held-recovery")
            if sandbox != jail.name and OP_ID.fullmatch(sandbox):
                yield sandbox, jail


def disk_lease_evidence(proof, *, rebooted):
    # The format-1 verifier records the journal, owner, lease and writable disk
    # first. Compare those records and their stable file identities across reboot.
    files = proof["evidence"]["files"][:4]
    if len(files) != 4:
        raise RetainedArchiveUncertain(f"{proof['sandbox_id']}: incomplete held disk and lease evidence")
    if rebooted:
        files = [({key: value for key, value in stamp.items() if key != "dev"}, changed)
                 for stamp, changed in files]
    return {key: proof[key] for key in ("sandbox_id", "lease", "disk_mib", "boot_id")}, files


def matches_held_sleeper(observed, expected, *, rebooted):
    if rebooted:
        return disk_lease_evidence(observed, rebooted=True) == disk_lease_evidence(expected, rebooted=True)
    return observed == expected


def describe_sleeper_difference(observed, expected, *, rebooted):
    if rebooted:
        observed_fields, observed_files = disk_lease_evidence(observed, rebooted=True)
        expected_fields, expected_files = disk_lease_evidence(expected, rebooted=True)
    else:
        observed_fields, expected_fields = observed, expected
        observed_files = observed["evidence"]["files"]
        expected_files = expected["evidence"]["files"]
    differences = [name.replace("_", " ") for name in
                   ("sandbox_id", "lease", "disk_mib", "boot_id", "checkpoint_expires_at_ms", "guest_protocol")
                   if observed_fields.get(name) != expected_fields.get(name)]
    files = ("sleep.json", "vm.json", "retain.json", "writable disk", "guest kernel",
             "saved memory", "saved VM state", "base image")
    for index, name in enumerate(files):
        actual = observed_files[index:index + 1]
        saved = expected_files[index:index + 1]
        if actual != saved:
            differences.append(name)
    return ("Differs from the hold in " + ", ".join(differences)) if differences else "Checkpoint evidence differs from the hold"


def isolate_held_sleepers(operation, sleepers, missing_sleepers, allow_healthy):
    root = sandbox_path()
    instances = root / "jails" / (BIN / "firecracker").resolve().name
    missing_sleepers, allow_healthy = set(missing_sleepers), set(allow_healthy)
    unused = missing_sleepers | allow_healthy
    isolated = {}
    for instance, proof in sleepers.items():
        sandbox = proof["sandbox_id"]
        if not OP_ID.fullmatch(instance) or not OP_ID.fullmatch(sandbox):
            raise RetainedArchiveUncertain("held sleeper has an invalid instance or sandbox ID")
        path = instances / f"{sandbox}.held-recovery"
        original = instances / instance
        try:
            info = path.lstat()
        except FileNotFoundError:
            info = None
        missing = sandbox in missing_sleepers
        force = sandbox in allow_healthy
        if info is None and not missing:
            continue
        unused.discard(sandbox)
        if not supports_sleep_cutover(BIN / "paperplanes"):
            raise RetainedArchiveUncertain(f"{sandbox}: install a runtime with held sleeper recovery")
        try:
            original.lstat()
        except FileNotFoundError:
            pass
        else:
            raise RetainedArchiveUncertain(f"{sandbox}: original held jail still exists at {original}")
        if info is not None and (not stat.S_ISDIR(info.st_mode) or info.st_uid != os.geteuid()
                                or info.st_mode & 0o022 or info.st_dev != root.stat().st_dev):
            raise RetainedArchiveUncertain(f"{sandbox}: unsafe held sleeper quarantine at {path}")
        identity = {"sandbox_id": sandbox, "lease": proof["lease"], "operation": operation}
        try:
            marker = read_archive_record(path / "held-recovery.json")
        except FileNotFoundError:
            marker = None
        if marker is not None and any(marker.get(key) != value for key, value in identity.items()):
            raise RetainedArchiveUncertain(f"{sandbox}: quarantine belongs to a different hold")
        if missing:
            if info is not None:
                raise RetainedArchiveUncertain(f"{sandbox}: a set-aside directory exists. Omit --missing-sleeper")
            finding = f"original instance {instance} directory is missing (acknowledged by operator)"
        else:
            try:
                current = check_sleep_cohort(verify_data=True, sleepers={instance: proof},
                                             isolated=(instance, sandbox))
            except (RetainedStorageUnavailable, SleepTransition, IsolatedCheckUnavailable) as error:
                if not force:
                    raise RetainedArchiveUncertain(
                        f"{sandbox}: could not establish damage: {error}. Retry or use "
                        f"--allow-healthy-sleeper {sandbox} to approve quarantine") from error
                finding = f"unverified sleeper set aside with explicit operator approval: {error}"
            except ConfirmedSleeperDamage as error:
                finding = str(error)
            else:
                rebooted = proof["boot_id"] != boot_time()[0]
                if not matches_held_sleeper(current[instance], proof, rebooted=rebooted):
                    finding = describe_sleeper_difference(current[instance], proof, rebooted=rebooted)
                elif force:
                    finding = "healthy sleeper set aside with explicit operator approval"
                else:
                    raise RetainedArchiveUncertain(
                        f"{sandbox}: the set-aside sleeper is healthy. Restore it or use --allow-healthy-sleeper {sandbox}")
        isolated[instance] = path, {**identity, "disk_mib": proof["disk_mib"],
                                    "finding": bounded_reason(finding, 512)}
    if unused:
        raise RetainedArchiveUncertain(f"No matching set-aside or missing sleeper: {', '.join(sorted(unused))}")
    return isolated


def supports_retained_hold(binary):
    result = subprocess.run((binary, "version", "--retained-cutover-hold"),
                            check=False, capture_output=True, text=True, timeout=15)
    return result.returncode == 0 and result.stdout.strip() == "2"


def retained_hold_supported(work):
    if not (work / "paperplanes").is_file():
        return False
    return (supports_retained_hold(BIN / "paperplanes")
            and supports_retained_hold(work / "paperplanes"))


def sleep_blocker(ids, reason, *, online=True):
    details = ", ".join(bounded_reason(value, 64) for value in sorted(ids)[:4])
    remaining = max(0, len(ids) - 4)
    suffix = f" and {remaining} more" if remaining else ""
    # Waking alone is not enough: an upgrade waits for running sandboxes.
    guidance = (" Delete them, or wake them and let them finish. Then start the upgrade again." if online else "")
    return f"{len(ids)} sleeping sandboxes ({details}{suffix}): {reason}.{guidance}"


def supports_sleep_cutover(binary):
    try:
        for capability in ("--sleep-cutover", "--sleep-recovery"):
            output = run(binary, "version", capability, capture_output=True, text=True, timeout=15)
            if output.stdout.strip() != "1":
                return False
        return True
    except subprocess.CalledProcessError:
        return False


def sleep_read_bytes(sleepers):
    # Saved memory of each sleeper, and each base image once.
    memory = images = 0
    bases = set()
    for entry in sleepers.values():
        memory += entry["verify_bytes"]
        evidence = entry.get("evidence")
        files = evidence.get("files", []) if isinstance(evidence, dict) else []
        if len(files) >= 8:
            base = files[7][0]
            memory -= base["size"]
            identity = (base["dev"], base["inode"])
            if identity not in bases:
                images += base["size"]
            bases.add(identity)
    return memory, images


@functools.cache
def sleep_read_rate():
    """Bytes per second to plan with: a quarter of what the node may read from the sandbox disk, and never more than
    one thread can surely hash. Without a limit, count with 125 MiB/s, the slowest gp3 volume. Kept for this process,
    because the node stops later."""
    limit = 125
    try:
        pid = int(run("systemctl", "show", "-P", "MainPID", NODE, capture_output=True, text=True, timeout=15).stdout)
        settings = Path(f"/proc/{pid}/environ").read_bytes().split(b"\0")
        name = b"PP_NODE_DISK_READ_MIB_PER_SEC="
        limit = next((int(line[len(name):]) for line in settings if line.startswith(name)), limit)
    except (OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
        print(f"Planning with {limit} MiB/s, the node's read limit is unknown: {error}", file=sys.stderr)
    return min(max(1, limit) * (1 << 20) // 4, MAX_SLEEP_READ_RATE)


def sleep_read_seconds(sleepers):
    return -(-sum(sleep_read_bytes(sleepers)) // sleep_read_rate())


# Leave ten minutes of the service's 30-minute TimeoutStartSec for the
# catalog backup, migration rehearsal, service start and readiness probes.
# The time to read what is saved is added to both.
SLEEP_CHECK_BUDGET = 20 * 60
SERVICE_RESERVE = 10 * 60
SLEEP_CHECK_OVERHEAD = 64
# The longest planned read of everything that is saved.
MAX_SLEEP_READ = 90 * 60
# One thread reads and hashes. This is a cautious guess until it is measured on a small server.
MAX_SLEEP_READ_RATE = 100 << 20
# Comparing sizes, times and owners reads no contents. The server may be down meanwhile.
SLEEP_METADATA_TIMEOUT = 60
MAX_DRAIN_PROBE_FAILURES = 3


def set_service_limit(seconds):
    """Changes how long this run may take, counted from its start. A drop-in also holds after systemd reloads its
    units, which an upgrade does itself. Time asked for with sd_notify would be lost then."""
    SERVICE_LIMIT.parent.mkdir(parents=True, exist_ok=True)
    SERVICE_LIMIT.write_text(f"[Service]\nTimeoutStartSec={int(seconds)}s\n")
    run("systemctl", "daemon-reload")


def reset_service_limit():
    """Removes a limit that an earlier run left. Not at the end of that run: its normal time may be over by then."""
    if SERVICE_LIMIT.exists():
        SERVICE_LIMIT.unlink()
        run("systemctl", "daemon-reload")


def sleep_check_timeout(sleepers):
    return 60 + sleep_read_seconds(sleepers)


class SleepTickBudgetExhausted(SleepCutoverBlocked):
    def __init__(self, excess_seconds):
        super().__init__("Checkpoint checks no longer fit in this host-operations tick")
        self.excess_seconds = excess_seconds


def check_sleep_budget(sleepers, started, *, reading):
    """Whether the work that is left fits. `reading` is the one full read, before anything stops. Its time is added to
    the service's limit."""
    read = sleep_check_timeout(sleepers)
    if read > MAX_SLEEP_READ:
        memory, images = sleep_read_bytes(sleepers)
        saved = sum(entry["verify_bytes"] > 0 for entry in sleepers.values())
        limit = (MAX_SLEEP_READ - 60) * sleep_read_rate()

        def gib(size):  # rounded up, so that a total just above the limit never looks equal to it
            return f"{-(-size * 10 // (1 << 30)) / 10:.1f} GiB"

        # Waking alone is not enough: an upgrade waits for running sandboxes.
        raise SleepCutoverBlocked(
            f"Too much saved data to check during an upgrade: {gib(memory + images)}, the limit is {gib(limit)}. "
            f"Sleeping sandboxes with saved memory: {saved} ({gib(memory)}). Their images: {gib(images)}. "
            "Delete some of these sandboxes, or wake them and let them finish. Then start the upgrade again.")
    # A fresh tick reserves the full setup allowance. Once the tick is
    # underway, its elapsed time already includes some of that work.
    left = SLEEP_CHECK_BUDGET + read - (time.monotonic() - started)
    excess = SLEEP_CHECK_OVERHEAD // 2 + (read if reading else 0) - left
    if excess > 0:
        raise SleepTickBudgetExhausted(excess)
    if reading:
        set_service_limit(SLEEP_CHECK_BUDGET + read + SERVICE_RESERVE)


class ConfirmedSleeperDamage(ValueError):
    pass


class IsolatedCheckUnavailable(RuntimeError):
    pass


def check_sleep_cohort(*, verify_data, sleepers=None, binary=None, rollback=False, isolated=None):
    args = () if verify_data else ("--metadata-only",)
    if rollback:
        args += ("--rollback",)
    if isolated:
        args += ("--isolated-sleeper", *isolated)
    try:
        output = run(binary or BIN / "paperplanes", "check-sleep-cutover", sandbox_path(),
                     "--firecracker", BIN / "firecracker", *args, capture_output=True, text=True,
                     timeout=sleep_check_timeout(sleepers or {}) if verify_data else SLEEP_METADATA_TIMEOUT)
    except (OSError, SandboxMountUnavailable, subprocess.TimeoutExpired) as error:
        raise RetainedStorageUnavailable(str(error)) from error
    except subprocess.CalledProcessError as error:
        # Older staged readers included tracing on stderr. Their last line
        # is the CLI diagnostic, including the sandbox when available.
        lines = (error.stderr or "").strip().splitlines()
        detail = lines[-1] if lines else str(error)
        if error.returncode == 75:
            raise RetainedStorageUnavailable(detail) from error
        if error.returncode == 76:
            if not isolated and "hosted lease update in progress" in detail:
                raise DrainProbeFailed(detail) from error
            raise SleepTransition(detail) from error
        if isolated:
            # Exit 1 also covers startup failures and readings by older binaries.
            if error.returncode == 79:
                raise ConfirmedSleeperDamage(detail) from error
            raise IsolatedCheckUnavailable(f"checkpoint reader exited {error.returncode}: {detail}") from error
        raise ValueError(detail) from error
    try:
        current = json.loads(output.stdout)
        if isolated and (not isinstance(current, dict) or set(current) != {isolated[0]}
                         or not isinstance(current[isolated[0]], dict)
                         or current[isolated[0]].get("sandbox_id") != isolated[1]
                         or not isinstance(current[isolated[0]].get("evidence"), dict)):
            raise ValueError("invalid set-aside checkpoint evidence")
    except ValueError as error:
        if isolated:
            raise IsolatedCheckUnavailable(str(error)) from error
        raise
    return current


def require_usable_checkpoint_deadlines(sleepers, *, seconds=0, online=True):
    now = int(time.time() * 1000)
    if seconds:
        too_soon = {entry["sandbox_id"] for entry in sleepers.values()
                    if min(entry["checkpoint_expires_at_ms"], entry["lease"]["expires_at_ms"])
                    <= now + seconds * 1000}
        reason = "the saved memory or lease will expire before cutover can finish"
    else:
        too_soon = {entry["sandbox_id"] for entry in sleepers.values()
                    if entry["checkpoint_expires_at_ms"] <= now < entry["lease"]["expires_at_ms"]}
        reason = "the saved memory expired during cutover"
    if too_soon:
        detail = sleep_blocker(too_soon, reason, online=False)
        if seconds:
            raise SleepTransition(detail)
        raise SleepCutoverBlocked(detail)


def upgrade_inventory():
    try:
        inventory = node_call("inventory", CONFIG / "node.token")
        if (not isinstance(inventory["machines"], list) or not isinstance(inventory["untracked_jails"], list)
                or not isinstance(inventory.get("sleeping", {}), dict)):
            raise ValueError("invalid node sandbox inventory")
        return inventory
    except OP_ERRORS as error:
        raise DrainProbeFailed(f"Could not read the drain inventory: {error}") from error


def read_sleep_inventory():
    ids = sleep_checkpoint_ids(sandbox_path(), include_isolated=True)
    inventory = upgrade_inventory()
    reported = inventory.get("sleeping", {})
    return ids, inventory, reported


def require_sleep_compatible(work, release, hold_supported, ids):
    if not ids:
        return
    try:
        if release != ReleaseCompat.load(ASSETS / "upgrade-compat.json"):
            raise ValueError("the release changes the catalog, node protocol, Firecracker or guest assets")
        if not hold_supported or not all(supports_sleep_cutover(binary)
                                         for binary in (BIN / "paperplanes", work / "paperplanes")):
            raise ValueError("both binaries must support the same sleep checkpoint and recovery protocol")
    except OP_ERRORS as error:
        raise SleepCutoverBlocked(sleep_blocker(ids, bounded_reason(str(error), 512))) from error


def recheck_sleep_catalog(sandbox_ids):
    # A delete can finish after the inventory or journal was read.
    with open_db(DATABASE) as db:
        for sandbox in sandbox_ids:
            if not OP_ID.fullmatch(sandbox):
                continue
            if db.execute("""SELECT 1 FROM sandboxes s JOIN hosted_sandboxes h
                             ON s.account_id=h.runtime_account_id AND s.id=h.sandbox_id
                             WHERE s.id=? AND s.ready AND NOT s.dead AND NOT s.deleted AND NOT s.reclaiming
                               AND json_extract(h.summary, '$.state')='running'""",
                          (UUID(sandbox).bytes,)).fetchone() is None:
                raise DrainProbeFailed(f"{sandbox}: the hosted sandbox finished during verification")


def plan_sleep_cutover(work, release, hold_supported, ids, reported_sleep):
    all_ids = ids | reported_sleep.keys()
    if not all_ids:
        return {}
    require_sleep_compatible(work, release, hold_supported, all_ids)
    try:
        if ids != reported_sleep.keys() or any(state in {"sleeping", "waking"} for state in reported_sleep.values()):
            raise SleepTransition("the node is settling a sleep or wake transition")
        if any(state != "asleep" for state in reported_sleep.values()):
            raise ValueError("the node reports a failed checkpoint")
        try:
            sleepers = check_sleep_cohort(verify_data=False)
        except ValueError:
            recheck_sleep_catalog(ids)
            if sleep_checkpoint_ids(sandbox_path(), include_isolated=True) != ids:
                raise SleepTransition("the sleep journals changed during verification")
            raise
        if ids != {entry["sandbox_id"] for entry in sleepers.values()}:
            raise SleepTransition("the validated sleep inventory changed")
        if any(str(entry["guest_protocol"]) != release.guest_protocol for entry in sleepers.values()):
            raise ValueError("the sleeper guest protocol differs from the release")
        require_usable_checkpoint_deadlines(sleepers, seconds=45 + sleep_read_seconds(sleepers))
        return sleepers
    except (SleepTransition, DrainProbeFailed, RetainedStorageUnavailable):
        raise
    except OP_ERRORS as error:
        raise SleepCutoverBlocked(sleep_blocker(all_ids, bounded_reason(str(error), 512))) from error


def check_candidate_sleepers(work, sleepers, *, verify_data):
    """`verify_data` reads everything once, with the new program. That proves that the contents match their checksums
    and that the new program can read them. The installed one only reports the facts of the same files."""
    try:
        installed = check_sleep_cohort(verify_data=False, sleepers=sleepers)
        if installed != sleepers:
            raise SleepTransition("the installed sleep inventory changed")
        candidate = check_sleep_cohort(verify_data=verify_data, sleepers=sleepers, binary=work / "paperplanes")
        if candidate != installed:
            raise ValueError("the staged and installed sleep evidence differs")
    except ValueError:
        recheck_sleep_catalog({entry["sandbox_id"] for entry in sleepers.values()})
        if check_sleep_cohort(verify_data=False) != sleepers:
            raise SleepTransition("the installed sleep inventory changed during checkpoint verification")
        raise


RETAINED_SCHEMA_GUIDANCE = (
    "retaining disks requires the same SQLite schema and node protocol. "
    "Let the final backup finish or configure a working backup bucket. "
    "If the backup is done, enable finished-disk release. "
    "Deleting the sandbox gives up its final state."
)


def check_retained_archive(path, sandbox, disk_mib):
    info = path.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.geteuid() or info.st_mode & 0o022:
        raise ValueError(f"{path}: invalid retained sandbox directory")
    marker_path = path / "retain.json"
    marker = read_archive_record(marker_path)
    if not isinstance(marker, dict):
        raise ValueError(f"{marker_path}: expected a retained disk record")
    lease = marker.get("lease")
    if not isinstance(lease, dict):
        raise ValueError(f"{marker_path}: missing or invalid lease")
    if (type(lease.get("revision")) is not int or not 1 <= lease["revision"] < (1 << 64)
            or type(lease.get("expires_at_ms")) is not int or not 1 <= lease["expires_at_ms"] < (1 << 64)):
        raise ValueError(f"{marker_path}: invalid lease revision or expiry")
    if (marker.get("sandbox_id") != sandbox or type(marker.get("disk_mib")) is not int
            or not disk_mib <= marker["disk_mib"] < (1 << 64)):
        raise ValueError(f"{marker_path}: retained disk does not match the runtime catalog")
    record = read_archive_record(path / "vm.json")
    instance = UUID(record["id"])
    if instance.int == 0 or str(instance) != record["id"]:
        raise ValueError(f"{path}: invalid retained VM instance ID")
    owner = record.get("owner")
    if owner != {"sandbox": sandbox} and not (owner is None and str(instance) == sandbox):
        raise ValueError(f"{path}: VM record belongs to another sandbox")
    config = record["config"]
    size = config["resources"]["disk_mb"]
    if type(size) is not int or size != disk_mib:
        raise ValueError(f"{path}: VM disk size does not match the retained charge")
    root = path / "root"
    if not stat.S_ISDIR(root.lstat().st_mode):
        raise ValueError(f"{root}: invalid retained VM root directory")
    digest = config["image"].get("rootfs_sha256")
    if digest is not None and (not isinstance(digest, str) or not DIGEST.fullmatch(digest)):
        raise ValueError(f"{path}: invalid retained VM image identity")
    writable = root / ("rootfs-upper.ext4" if digest is not None else "rootfs.ext4")
    disk = writable.lstat()
    if not stat.S_ISREG(disk.st_mode) or disk.st_size != disk_mib * 1024 * 1024:
        raise ValueError(f"{writable}: missing or invalid retained writable disk")


def blockers(*, include_node=True, release=None, hold_supported=False, reasons=None, read_errors=None,
             sleepers=None, inventory=None, quarantined=(), isolated_sleepers=(), transient_sleep=False):
    # Use one database snapshot for quota, lease intents and catalog ownership.
    with open_db(DATABASE) as db:
        db.execute("BEGIN")
        db.row_factory = sqlite3.Row
        schema = db.execute("PRAGMA user_version").fetchone()[0]
        allow_retained = (release is not None and release.node_protocol == NODE_PROTOCOL_REATTACH
                          and release.state_schema == schema)
        records = db.execute("""
            SELECT s.id, s.node_id, s.dead, s.ready, s.deleted, s.reclaiming,
                CASE WHEN json_valid(s.labels) THEN json_type(s.labels, '$."ppr.ignore"') IS NOT NULL
                     ELSE 1 END AS protected,
                h.account_id, h.host_id, h.summary, h.expiry_pending, h.expires_at_ms,
                a.disk_mib, l.sandbox_id IS NOT NULL AS pending_lease,
                e.account_id IS NOT NULL AS enrolled
            FROM sandboxes s LEFT JOIN hosted_sandboxes h
                ON h.runtime_account_id = s.account_id AND h.sandbox_id = s.id
            LEFT JOIN hosted_attempts a ON a.runtime_account_id = h.runtime_account_id
                AND a.account_id = h.account_id AND a.host_id = h.host_id AND a.sandbox_id = h.sandbox_id
            LEFT JOIN hosted_lease_changes l ON l.runtime_account_id = h.runtime_account_id
                AND l.account_id = h.account_id AND l.host_id = h.host_id AND l.sandbox_id = h.sandbox_id
            LEFT JOIN hosted_enrollment e ON e.account_id = h.account_id AND e.host_id = h.host_id
            WHERE (s.deleted = 0 AND (s.dead = 0 OR protected))
                OR (h.summary IS NOT NULL AND CASE WHEN json_valid(h.summary)
                    THEN json_extract(h.summary, '$.state') IS NOT 'deleted' ELSE 1 END)
                OR l.sandbox_id IS NOT NULL OR h.expiry_pending != 0
            ORDER BY s.id
        """).fetchall()
        archives = retained_archive_entries()
        active = retained = 0
        active_sandboxes = set()
        planned_sleep = {entry["sandbox_id"]: entry for entry in (sleepers or {}).values()}
        confirmed_sleep = set()

        def note(issue):
            if reasons is not None:
                reasons.append(issue)

        recovery_paths = {sandbox: path for sandbox, path in sleeper_recovery_paths(sandbox_path())
                          if path not in isolated_sleepers}
        retained += len(recovery_paths)
        for sandbox, path in recovery_paths.items():
            note(f"{sandbox}: quarantined sleeper needs operator recovery at {path}")

        for record in records:
            raw_id = record["id"]
            id = UUID(bytes=raw_id) if len(raw_id) == 16 else None
            sandbox = str(id) if id is not None else raw_id.hex()
            if sandbox in recovery_paths:
                continue
            try:
                summary = json.loads(record["summary"]) if record["summary"] is not None else {}
                state = summary.get("state")
            except (AttributeError, ValueError):
                retained += 1
                note(f"{sandbox}: unreadable hosted sandbox summary")
                continue
            if sandbox in planned_sleep:
                proof = planned_sleep[sandbox]
                target = summary.get("target")
                lease = proof["lease"]
                if transient_sleep:
                    if record["dead"] or record["deleted"] or record["reclaiming"] or state != "running":
                        raise DrainProbeFailed(f"{sandbox}: the hosted sandbox is stopping or was deleted")
                    if record["pending_lease"] or record["expiry_pending"]:
                        raise SleepTransition(f"{sandbox}: the hosted lease is changing")
                    if record["expires_at_ms"] != lease["expires_at_ms"]:
                        raise DrainProbeFailed(f"{sandbox}: checkpoint and catalog lease do not agree")
                if (not isinstance(target, dict) or target.get("sandbox_id") != sandbox
                        or target.get("account_id") != record["account_id"]
                        or target.get("host_id") != record["host_id"]
                        or type(target.get("generation")) is not int or target["generation"] < 1
                        or type(summary.get("revision")) is not int or summary["revision"] < lease["revision"]
                        or record["expires_at_ms"] != lease["expires_at_ms"]
                        or record["disk_mib"] != proof["disk_mib"] or record["node_id"] != HOSTED_NODE
                        or not record["ready"] or record["dead"] or record["deleted"] or record["reclaiming"]
                        or record["pending_lease"] or record["expiry_pending"] or record["protected"]
                        or not record["enrolled"] or sandbox in archives or state != "running"
                        or not allow_retained or not hold_supported):
                    raise SleepCutoverBlocked(sleep_blocker(
                        set(planned_sleep), f"sandbox {sandbox} does not match the live hosted catalog", online=False))
                confirmed_sleep.add(sandbox)
                continue
            if (not record["dead"] or record["pending_lease"] or record["expiry_pending"]
                    or state in ("starting", "running", "paused", "snapshotting", "destroying", "stopping")):
                active += 1
                active_sandboxes.add(sandbox)
                note(f"{sandbox}: sandbox or lease is still active or unresolved")
                if archives.pop(sandbox, None) is not None:
                    retained += 1
                continue
            if (not record["protected"] and state in ("stopped", "expired")
                    and record["disk_mib"] == 0):
                continue

            path = archives.pop(sandbox, None)
            try:
                target = summary.get("target") or {}
                generation = target.get("generation")
                if (id is None or id.int == 0 or record["node_id"] != HOSTED_NODE
                        or not record["ready"] or record["deleted"] or record["reclaiming"]
                        or record["protected"] or not record["enrolled"]
                        or state not in ("stopped", "expired") or not record["disk_mib"]
                        or target.get("sandbox_id") != sandbox
                        or target.get("account_id") != record["account_id"]
                        or target.get("host_id") != record["host_id"]
                        or type(generation) is not int or generation < 1):
                    raise ValueError("retained disk has no verified stopped owner and quota")
                if path is None:
                    if sandbox in quarantined:
                        continue
                    raise ValueError("stopped sandbox has a disk charge but no retained archive")
                if not allow_retained:
                    raise ValueError(f"{path}: {RETAINED_SCHEMA_GUIDANCE}")
                if not hold_supported:
                    raise ValueError(f"{path}: the installed and candidate runtimes must both support the retained cutover hold")
                receipt = db.execute("""
                    SELECT outcome FROM hosted_mutations WHERE account_id = ? AND host_id = ?
                    AND purpose = 'disk-release' AND resource_id = ? AND mutation_id = ?
                """, (record["account_id"], record["host_id"], sandbox, str(generation))).fetchone()
                if receipt is not None:
                    outcome = json.loads(receipt["outcome"])
                    if outcome != "Retained":
                        if not isinstance(outcome, dict) or set(outcome) != {"Capture"}:
                            raise ValueError("uncertain disk release receipt")
                        capture = outcome["Capture"]
                        if capture is not None and (not isinstance(capture, str)
                                                    or str(UUID(capture)) != capture or UUID(capture).int == 0):
                            raise ValueError("invalid final capture receipt")
                check_retained_archive(path, sandbox, record["disk_mib"])
            except (OSError, TypeError, ValueError, AttributeError, KeyError) as error:
                retained += 1
                if (read_errors is not None and isinstance(error, OSError)
                        and error.errno not in {errno.ENOENT, errno.ENOTDIR, errno.EISDIR, errno.ELOOP}):
                    read_errors.append(f"{sandbox}: could not read retained archive: {error}")
                else:
                    note(f"{sandbox}: {error}")
    missing_sleep = planned_sleep.keys() - confirmed_sleep
    retained += len(archives)
    if missing_sleep:
        if transient_sleep:
            raise DrainProbeFailed(f"{', '.join(sorted(missing_sleep))}: hosted sandbox left the catalog")
        raise SleepCutoverBlocked(sleep_blocker(
            set(planned_sleep), "sleeping sandbox is missing from the hosted catalog", online=False))
    for path in archives.values():
        note(f"{path}: unidentified retained archive or unfinished archive removal")
    if not include_node:
        return {"active": active, "retained": retained, "untracked": None}
    if inventory is None:
        inventory = node_call("inventory", CONFIG / "node.token")
    machines, untracked = inventory["machines"], inventory["untracked_jails"]
    sleeping = inventory.get("sleeping", {})
    if not isinstance(machines, list) or not isinstance(untracked, list) or not isinstance(sleeping, dict):
        raise ValueError("Could not identify the node's sandbox and untracked jail inventory")
    for machine in machines:
        if not isinstance(machine, str) or machine not in active_sandboxes:
            note(f"{machine}: node still tracks a sandbox")
    unexpected_sleep = sleeping.keys() - planned_sleep.keys()
    missing_sleep = planned_sleep.keys() - sleeping.keys()
    for sandbox in sorted(unexpected_sleep):
        note(f"{sandbox}: node still tracks an unverified sleeping sandbox")
    for sandbox in sorted(missing_sleep):
        note(f"{sandbox}: checkpoint does not match the live node inventory")
    for sandbox in planned_sleep.keys() & sleeping.keys():
        if sleeping[sandbox] != "asleep":
            unexpected_sleep.add(sandbox)
            note(f"{sandbox}: node has an unresolved sleep transition")
    for directory in untracked:
        note(f"{directory}: untracked node jail")
    return {"active": max(active, len(machines) + len(unexpected_sleep)) + len(missing_sleep),
            "retained": retained, "untracked": len(untracked)}


def already_draining():
    with open_db(DATABASE) as db:
        row = db.execute("SELECT draining FROM hosted_enrollment").fetchone()
        if row is None:
            raise RuntimeError("Runtime has no hosted enrollment")
        return bool(row[0])


def admission_after_other_drain(operation):
    with open_db(DATABASE) as db:
        if db.execute("SELECT draining FROM hosted_enrollment").fetchall() != [(1,)]:
            return False
        return db.execute("""
            SELECT NOT EXISTS (
                SELECT 1 FROM hosted_mutations WHERE purpose = 'drain' AND mutation_id = ?
            ) OR EXISTS (
                SELECT 1 FROM hosted_mutations AS ours JOIN hosted_mutations AS later
                USING (account_id, host_id, purpose, resource_id)
                WHERE ours.purpose = 'drain' AND ours.mutation_id IN (?, ?)
                  AND later.rowid > ours.rowid AND later.mutation_id NOT IN (?, ?)
            )
        """, (f"{operation}-drain",) + (f"{operation}-drain", f"{operation}-open") * 2).fetchone()[0]


def teardown_fenced():
    with open_db(DATABASE) as db:
        return db.execute("""
            SELECT EXISTS (
                SELECT 1 FROM admission_control
                WHERE teardown_fence_token IS NOT NULL
                  AND (teardown_destroy_started = 1 OR teardown_fence_expires_at_ms > ?)
            )
        """, (int(time.time() * 1000),)).fetchone()[0]


def managed_files(releases, work=None):
    files = {}
    if "pilot" in releases:
        files[BIN / "pilot"] = 0o755
    if "runtime" in releases:
        files.update({BIN / "paperplanes": 0o755, ASSETS / "linux-x86_64.vmlinux": 0o644,
                      ASSETS / "agent-rootfs.ext4": 0o644, RUNTIME / "release": 0o644,
                      ASSETS / "upgrade-compat.json": 0o644})
        if work is not None and (work / "release-keys.json").is_file():
            files[RELEASE_KEYS] = 0o600
    return files


def preflight_space(work, releases):
    files = managed_files(releases)
    allocations = [(work, sum(file_size(path) for path in files))]
    for path in files:
        new = {"linux-x86_64.vmlinux": "vmlinux", "agent-rootfs.ext4": "rootfs.json"}.get(path.name, path.name)
        allocations.append((path.parent, max(file_size(path), file_size(work / new))))
    if "runtime" in releases:
        size = file_size(DATABASE) + file_size(DATABASE.with_name(DATABASE.name + "-wal"))
        # Quiesced backup, durable rehearsal, SQLite scratch space, and
        # room for a second rehearsal if a previous cutover was interrupted.
        allocations.extend(((work, 5 * size), (DATABASE.parent, 2 * size)))
    require_space(*allocations)


def backup(work, releases):
    preflight_space(work, releases)
    for path in managed_files(releases, work):
        if path.is_symlink():
            atomic(work / f"old-{path.name}", lambda temp: temp.symlink_to(path.readlink()), 0)
        elif path.exists():
            install(work / f"old-{path.name}", path, 0o600)


def file_size(path):
    return path.stat().st_size if path.is_file() and not path.is_symlink() else 0


def prevent_runtime_start():
    # The drop-in survives a reboot halfway through replacing files or SQLite.
    marker = STATE / "runtime-offline"
    for unit in (SERVER, SOCKET, NODE):
        folder = SYSTEMD / f"{unit}.d"
        folder.mkdir(exist_ok=True)
        sync_directory(folder.parent)
        atomic(folder / "host-ops.conf",
               lambda temp: temp.write_text(f"[Unit]\nConditionPathExists=!{marker}\n"), 0o644)
    run("systemctl", "daemon-reload")
    save(marker, True)


def start_runtime():
    (STATE / "runtime-offline").unlink(missing_ok=True)
    sync_directory(STATE)
    run("systemctl", "start", SOCKET, NODE, SERVER, timeout=400)


def install(path, source, mode):
    atomic(path, lambda temp: shutil.copyfile(source, temp), mode)


def service_process(service):
    pid = int(run("systemctl", "show", "--property=MainPID", "--value", service,
                  capture_output=True, text=True, timeout=5).stdout)
    if pid <= 0:
        raise RuntimeError(f"{service} is not running")
    return Path("/proc") / str(pid)


def probe_pilot(identity, reconciled):
    process = service_process(PILOT)
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(5)
        sock.connect(str(PILOT_SOCKET))
        peer = sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize("3i"))
        if struct.unpack("3i", peer)[0] != int(process.name):
            raise RuntimeError("Unexpected Pilot status socket peer")
        sock.sendall(b"status\n")
        sock.shutdown(socket.SHUT_WR)
        with sock.makefile("rb") as response:
            lines = response.read(1024).decode().splitlines()
    return (lines[:3] == [identity["account_id"], identity["pilot_id"], "true"]
            and (not reconciled or lines[4:5] == ["hosted-reconciled"]))


def enrollment_state():
    config = json.loads(HOST_CONFIG.read_text())["enrollment"]
    pilot = json.loads(PILOT_ENROLLMENT.read_text())
    with PILOT_CONFIG.open("rb") as source:
        identity = tomllib.load(source)["identity"]
    pinned = [config[key] for key in ("account_id", "host_id", "data_origin")]
    with open_db(DATABASE) as db:
        rows = db.execute("SELECT account_id, host_id, origin FROM hosted_enrollment").fetchall()
    if (rows != [tuple(pinned)] or identity["account_id"] != pinned[0]
            or [pilot[key] for key in ("account_id", "host_id", "data_origin")] != pinned):
        raise RuntimeError("Hosted enrollment does not agree across the runtime and Pilot")
    args = (service_process(SERVER) / "cmdline").read_bytes().split(b"\0")
    ceiling = int(args[args.index(b"--max-sandboxes") + 1])
    return {"identity": identity, "host": pinned, "server_ceiling": ceiling,
            "pilot_ceiling": pilot["max_sandboxes"], "retained_disk_limit": config["retained_disk_limit_mib"]}


def wait_healthy(releases, baseline, *, rollback=False):
    expected = dict(baseline["versions"])
    if not rollback:
        expected.update({component: pin["tag"].removeprefix("v") for component, pin in releases.items()})
    for component, tag in expected.items():
        binary = "paperplanes" if component == "runtime" else "pilot"
        if version(BIN / binary, binary) != tag:
            raise RuntimeError(f"Installed {component} version does not match {tag}")
    deadline = time.monotonic() + 90
    while time.monotonic() < deadline:
        try:
            run("systemctl", "is-active", "--quiet", SOCKET, timeout=5)
            for service, binary in ((SERVER, "paperplanes"), (NODE, "paperplanes"), (PILOT, "pilot")):
                if not (service_process(service) / "exe").samefile(BIN / binary):
                    raise RuntimeError(f"{service} is not running the installed binary")
            health = local("/healthz")
            recovery = health.get("recovery") or {}
            if (health.get("status") == "ok" and recovery.get("degraded") is False
                    and recovery.get("reconciliation", {}).get("status") == "ok"
                    and local("/hosted/v1/capacity", port=8081, token=LIFECYCLE)
                    and enrollment_state() == baseline["enrollment"]):
                return
        except OP_ERRORS:
            pass
        time.sleep(2)
    raise RuntimeError("Could not verify local service health, enrollment and sandbox ceiling")


def check_database(db, schema=None):
    if db.execute("PRAGMA integrity_check").fetchall() != [("ok",)]:
        raise RuntimeError("SQLite integrity check failed")
    if db.execute("PRAGMA foreign_key_check").fetchone() is not None:
        raise RuntimeError("SQLite foreign key check failed")
    if schema is not None and db.execute("PRAGMA user_version").fetchone()[0] != schema:
        raise RuntimeError("SQLite migration did not reach the release schema")


def backup_database(destination):
    def copy(temp):
        with open_db(DATABASE) as source, closing(sqlite3.connect(temp)) as backup:
            source.backup(backup)
            backup.execute("PRAGMA journal_mode=DELETE")
            check_database(backup)
            if backup.execute("SELECT draining FROM hosted_enrollment").fetchall() != [(1,)]:
                raise RuntimeError("Database backup is missing the hosted drain")
    atomic(destination, copy, 0o600)


def test_migration(work, original):
    def rehearse(copy):
        shutil.copyfile(original, copy)
        run(work / "paperplanes", "check-state", copy, timeout=120)
        with open_db(copy, "rw") as db:
            if db.execute("PRAGMA journal_mode=DELETE").fetchone() != ("delete",):
                raise RuntimeError("Could not checkpoint the rehearsed SQLite migration")
            check_database(db, ReleaseCompat.load(work / "upgrade-compat.json").state_schema)
            if db.execute("SELECT draining FROM hosted_enrollment").fetchall() != [(1,)]:
                raise RuntimeError("SQLite migration did not preserve the hosted drain")
    atomic(work / "migrated-runtime.sqlite3", rehearse, 0o600)


def inspect_schema(db, database):
    header = tuple(db.execute(f"PRAGMA {database}.{field}").fetchone()[0]
                   for field in ("user_version", "application_id", "encoding"))
    objects = db.execute(
        f"SELECT type, name, tbl_name, sql FROM {database}.sqlite_schema ORDER BY type, name"
    ).fetchall()
    return header, objects


def quote_identifier(identifier):
    return '"' + identifier.replace('"', '""') + '"'


def verify_rehearsed_state(live, live_schema, rehearsal):
    if not rehearsal.is_file():
        raise RuntimeError("No durable migration rehearsal is available for rollback")
    live.execute("ATTACH DATABASE ? AS rehearsed", (f"{rehearsal.as_uri()}?mode=ro",))
    if inspect_schema(live, "rehearsed") != live_schema:
        raise RuntimeError("The live SQLite schema differs from the rehearsed migration")
    for kind, table, _, _ in live_schema[1]:
        if kind != "table":
            continue
        quoted = quote_identifier(table)
        columns = [quote_identifier(column[0]) for column in live.execute(
            f"SELECT * FROM main.{quoted} LIMIT 0").description]
        if table == "hosted_mutations":
            columns.append("rowid")  # Drain receipt ordering is meaningful.
        # Compare multiplicities and storage classes too, including on new
        # tables with no primary key or with case-insensitive text columns.
        values = ", ".join(f"typeof({column}), {column} COLLATE BINARY" for column in columns)
        group = ", ".join(str(i) for i in range(1, 2 * len(columns) + 1))

        def rows(database):
            return f"SELECT {values}, count(*) FROM {database}.{quoted} GROUP BY {group}"

        for source, target in (("main", "rehearsed"), ("rehearsed", "main")):
            if live.execute(f"{rows(source)} EXCEPT {rows(target)}").fetchone():
                raise RuntimeError(f"Cannot preserve changed {table} across SQLite schemas")


def restore_database(original):
    # A compatible live database already contains the complete authorization
    # state, including sandbox type internet approvals and closures written
    # after the backup. Across schemas, require the live state to match the
    # migration rehearsal before restoring the older database.
    with open_db(DATABASE) as live:
        check_database(live)
        if live.execute("SELECT draining FROM hosted_enrollment").fetchall() != [(1,)]:
            raise RuntimeError("The live database is missing the hosted drain")
        live.execute("ATTACH DATABASE ? AS original", (f"{original.as_uri()}?mode=ro",))
        live_schema = inspect_schema(live, "main")
        original_schema = inspect_schema(live, "original")
        for table, columns in (
            ("hosted_revocations", "account_id, host_id, kind, subject_id"),
            ("hosted_revocation_receipts", "account_id, host_id, sequence, kind, subject_id, applied_at"),
            ("hosted_signer_set_receipts", "account_id, host_id, version, digest, applied_at"),
        ):
            if live.execute(f"SELECT {columns} FROM original.{table} EXCEPT SELECT {columns} FROM main.{table}").fetchone():
                raise RuntimeError(f"The live database lost durable records from {table}")
        if live.execute("""
            SELECT 1 FROM original.hosted_data_pins AS old LEFT JOIN main.hosted_data_pins AS current
            USING (account_id, host_id)
            WHERE current.fingerprint IS NULL OR current.fingerprint != old.fingerprint
               OR current.last_proof_time < old.last_proof_time
        """).fetchone():
            raise RuntimeError("The live database lost the pinned trust root or proof watermark")
        if live_schema == original_schema:
            return
        verify_rehearsed_state(live, live_schema, original.with_name("migrated-runtime.sqlite3"))

    def prepare(temp):
        shutil.copyfile(original, temp)
        with open_db(temp) as restored:
            check_database(restored)
            if restored.execute("SELECT draining FROM hosted_enrollment").fetchall() != [(1,)]:
                raise RuntimeError("Rollback database is missing the hosted drain")
        shutil.chown(temp, user="paperplanes", group="paperplanes")
        # Preserve any committed WAL writes even if we crash before the rename.
        with open_db(DATABASE, "rw") as live:
            if live.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()[0]:
                raise RuntimeError("The live SQLite database still has a writer")
        for suffix in ("-wal", "-shm"):
            DATABASE.with_name(DATABASE.name + suffix).unlink(missing_ok=True)
        sync_directory(DATABASE.parent)
    atomic(DATABASE, prepare, 0o600)


def bounded_reason(reason, limit=1024):
    return reason if len(reason) <= limit else reason[:limit - 3] + "..."


def archive_blocker_line(reason):
    return bounded_reason(reason.replace("\r", r"\r").replace("\n", r"\n"), 256)


def summarize_archive_blockers(reasons):
    limit = 3
    summary = [archive_blocker_line(reason) for reason in reasons[:limit]]
    if len(reasons) > limit:
        summary.append(f"{len(reasons) - limit} more blockers")
    return "\n".join(summary)


def check_offline_archives(release, *, hold_supported, sleepers=None, quarantined=(),
                           isolated_sleepers=(), transient_sleep=False):
    reasons = []
    read_errors = []
    try:
        counts = blockers(include_node=False, release=release, hold_supported=hold_supported,
                          reasons=reasons, read_errors=read_errors, sleepers=sleepers,
                          quarantined=quarantined, isolated_sleepers=isolated_sleepers,
                          transient_sleep=transient_sleep)
    except (SleepTransition, DrainProbeFailed):
        raise
    except (OSError, SandboxMountUnavailable) as error:
        raise RetainedStorageUnavailable(f"Could not read retained archives before restart: {error}") from error
    except OP_ERRORS as error:
        raise RetainedArchiveUncertain(f"Could not verify retained archives before restart: {error}") from error
    for reason in reasons + read_errors:
        print(f"Retained archive blocker: {archive_blocker_line(reason)}", file=sys.stderr)
    if read_errors:
        # Reserve room for both definite blockers and a read failure.
        details = reasons[:2] + read_errors + reasons[2:]
        raise RetainedStorageUnavailable(summarize_archive_blockers(details))
    if any(counts.values()):
        raise RetainedArchiveUncertain(summarize_archive_blockers(reasons))


def check_held_storage(work, release, *, committing=False, rollback=False, quarantined=(), isolated=None):
    record = retained_hold_record()
    sleepers = record["sleepers"] if record else {}
    enrolled = work / "sleep-cutover.json"
    if enrolled.exists() and (not record or record["operation"] != work.name
                              or json.loads(enrolled.read_text()) != sleepers):
        raise RetainedArchiveUncertain("held sleeper cohort is missing or changed")
    isolated = isolated or {}
    remaining = {id: proof for id, proof in sleepers.items() if id not in isolated}
    if sleepers:
        try:
            # The contents were read before the stop. The same inode, size and times prove that nobody wrote to the files
            # since then. Reading everything here would only keep the server down. A wake checks the memory and VM state
            # again, but not the image and not the writable disk.
            current = check_sleep_cohort(verify_data=False, sleepers=remaining, rollback=rollback)
        except (RetainedStorageUnavailable, SleepTransition, ValueError) as error:
            detail = str(error)
            for instance, expected in remaining.items():
                if instance in detail and instance != expected["sandbox_id"]:
                    detail = detail.replace(instance, f"{expected['sandbox_id']} (instance {instance})", 1)
                    break
            error_type = RetainedStorageUnavailable if isinstance(error, RetainedStorageUnavailable) else RetainedArchiveUncertain
            raise error_type(bounded_reason(detail, 512)) from error
        missing = remaining.keys() - current.keys()
        extra = current.keys() - remaining.keys()
        if missing:
            ids = ", ".join(remaining[id]["sandbox_id"] for id in sorted(missing))
            raise RetainedArchiveUncertain(f"{ids}: held checkpoint is missing")
        if extra:
            ids = ", ".join(current[id]["sandbox_id"] for id in sorted(extra))
            raise RetainedArchiveUncertain(f"{ids}: unexpected sleeper")
        boot = boot_time()[0] if rollback else None
        for id, expected in remaining.items():
            if not matches_held_sleeper(current[id], expected, rebooted=rollback and expected["boot_id"] != boot):
                raise RetainedArchiveUncertain(
                    f"{expected['sandbox_id']}: held checkpoint or lease evidence changed")
        if committing:
            require_usable_checkpoint_deadlines(current, online=False)
    check_offline_archives(release, hold_supported=True, sleepers=sleepers, quarantined=quarantined,
                           isolated_sleepers=isolated.values())


def installed_cutover_release(work):
    installed = ASSETS / "upgrade-compat.json"
    if installed.is_file():
        return ReleaseCompat.load(installed)
    # Old retained-only runtimes may predate the installed compatibility file.
    if (work / "sleep-cutover.json").exists():
        raise RetainedArchiveUncertain("The original sleeper reader's compatibility manifest is missing")
    return ReleaseCompat.load(work / "upgrade-compat.json")


def restore(work, releases, baseline):
    restore_files = {}
    restored = work / "rollback-files-restored"
    if "runtime" in releases and (work / "db-ready").exists():
        prevent_runtime_start()
        run("systemctl", "stop", SERVER, SOCKET, NODE)
        if not restored.exists():
            restore_database(work / "old-runtime.sqlite3")
            restore_files["runtime"] = releases["runtime"]
    if "pilot" in releases and (work / "pilot-ready").exists() and not restored.exists():
        restore_files["pilot"] = releases["pilot"]
    for path, mode in managed_files(restore_files, work).items():
        previous = work / f"old-{path.name}"
        if previous.is_symlink():
            atomic(path, lambda temp: temp.symlink_to(previous.readlink()), mode)
        elif previous.exists():
            install(path, previous, mode)
        else:
            path.unlink(missing_ok=True)
            sync_directory(path.parent)
    if not restored.exists():
        save(restored, True)
    if "runtime" in releases:
        owner = retained_hold_owner()
        if owner is not None and owner != work.name:
            raise RetainedArchiveUncertain(f"{retained_hold_path()}: held by host operation {owner}")
        if owner == work.name or (work / "sleep-cutover.json").exists():
            # The hold can already exist when a cutover stops before db-ready.
            check_held_storage(work, installed_cutover_release(work), rollback=True)
        start_runtime()
    if "pilot" in releases and (work / "pilot-ready").exists():
        run("systemctl", "restart", PILOT)
    wait_healthy(releases, baseline, rollback=True)


def apply(work, releases, baseline, progress, expired, planned_sleepers, started):
    if "runtime" not in releases and expired():
        progress("staging")
        return False
    if "runtime" in releases:
        hold_supported = retained_hold_supported(work)
        prevent_runtime_start()
        run("systemctl", "stop", SERVER)
        release = ReleaseCompat.load(work / "upgrade-compat.json")
        reasons = []
        try:
            counts = blockers(release=release, hold_supported=hold_supported,
                              reasons=reasons, sleepers=planned_sleepers, transient_sleep=True,
                              inventory=upgrade_inventory())
        except (DrainProbeFailed, OSError, subprocess.SubprocessError, RetainedStorageUnavailable) as error:
            start_runtime()
            progress("draining")
            raise DrainProbeFailed(str(error)) from error
        except SleepTransition as error:
            print(f"Runtime cutover is waiting: {error}", file=sys.stderr)
            start_runtime()
            progress("draining")
            return False
        if any(counts.values()) or expired():
            for reason in reasons:
                print(f"Runtime cutover is waiting: {reason}", file=sys.stderr)
            start_runtime()
            progress("draining")
            return False
        run("systemctl", "stop", SOCKET, NODE)
        # The after-stop verification is the last chance to spot a changed
        # checkpoint or a new sleeper before recording the hold.
        sleepers = planned_sleepers
        try:
            if sleepers:
                check_candidate_sleepers(work, sleepers, verify_data=False)
            elif sleep_checkpoint_ids(sandbox_path(), include_isolated=True):
                raise SleepTransition("a sandbox fell asleep during node shutdown")
            check_offline_archives(release, hold_supported=hold_supported, sleepers=sleepers,
                                   transient_sleep=True)
        except (DrainProbeFailed, RetainedStorageUnavailable, SleepCheckpointRemovalPending) as error:
            start_runtime()
            progress("draining")
            raise DrainProbeFailed(str(error)) from error
        except SleepTransition as error:
            print(f"Runtime cutover is waiting: {error}", file=sys.stderr)
            start_runtime()
            progress("draining")
            return False
        preflight_space(work, releases)
        original = work / "old-runtime.sqlite3"
        backup_database(original)
        test_migration(work, original)
        if expired():
            start_runtime()
            progress("draining")
            return False
        if sleepers:
            try:
                check_sleep_budget(sleepers, started, reading=False)
                require_usable_checkpoint_deadlines(sleepers, seconds=45, online=False)
            except SleepTransition as error:
                print(f"Runtime cutover is waiting: {error}", file=sys.stderr)
                start_runtime()
                progress("draining")
                return False
        holding_retained = bool(retained_archive_entries() or sleepers)
        if holding_retained:
            protected_directory(CONFIG)
            if retained_hold_owner() is not None:
                raise RetainedArchiveUncertain(f"{retained_hold_path()}: another retained cutover hold exists")
            hold = {"operation": work.name, "sleepers": sleepers} if sleepers else work.name
            save(retained_hold_path(), hold, 0o644)
            if sleepers:
                save(work / "sleep-cutover.json", sleepers)
        save(work / "db-ready", True)
        install(BIN / "paperplanes", work / "paperplanes", 0o755)
        install(ASSETS / "linux-x86_64.vmlinux", work / "vmlinux", 0o644)
        rootfs = json.loads((work / "rootfs.json").read_text())
        atomic(ASSETS / "agent-rootfs.ext4", lambda temp: temp.symlink_to(rootfs), 0)
        install(ASSETS / "upgrade-compat.json", work / "upgrade-compat.json", 0o644)
        atomic(RUNTIME / "release", lambda temp: temp.write_text(releases["runtime"]["tag"] + "\n"), 0o644)
        if (work / "release-keys.json").is_file():
            install(RELEASE_KEYS, work / "release-keys.json", 0o600)
        if holding_retained:
            if sleepers:
                try:
                    check_held_storage(work, release)
                except RetainedArchiveUncertain as error:
                    # Restore the prior reader before verifying the held data for rollback.
                    raise RuntimeError(str(error)) from error
            else:
                check_held_storage(work, release)
        start_runtime()
    if "pilot" in releases:
        save(work / "pilot-ready", True)
        install(BIN / "pilot", work / "pilot", 0o755)
        run("systemctl", "restart", PILOT)
    progress("verifying")
    wait_healthy(releases, baseline)
    if "runtime" in releases:
        with open_db(DATABASE) as db:
            check_database(db, ReleaseCompat.load(work / "upgrade-compat.json").state_schema)
        if not already_draining():
            raise RuntimeError("Updated runtime lost the hosted drain")
    return True


def execute(request, *, accepted_deadline=None):
    started = time.monotonic()
    operation = request["id"]
    approved = request.get("protocol") == PROTOCOL
    status = STATE / "status" / f"{operation}.json"
    previous = json.loads(status.read_text()) if status.exists() else "queued"
    work = STATE / "work" / operation
    retry_retained_rollback = work / "retry-retained-rollback"
    if previous in TERMINAL and not (previous == "recovery_required" and retry_retained_rollback.exists()):
        if (previous != "recovery_required" and work.exists()
                and not (previous == "succeeded" and (work / "executor").is_dir())):
            shutil.rmtree(work)
        return
    work.mkdir(parents=True, exist_ok=True)
    sync_directory(work.parent)
    intent = work / "intent.json"
    if intent.exists() and json.loads(intent.read_text()) != request:
        raise ValueError("Operation ID already has a different request")
    save(intent, request)
    releases = request["releases"]
    marker = work / "cordon"
    drain_failures = work / "drain-probe-failures"
    final = work / "finish.json"
    prepared = work / "prepared.json"
    cutting_over = work / "cutover"
    waiting_for_pilot = work / "waiting-for-pilot"
    staging_seconds = 0

    def clear_drain_attempt():
        drain_failures.unlink(missing_ok=True)
        sync_directory(work)

    def defer_sleep_verification(reason):
        clear_drain_attempt()
        if approved:
            save(status.with_suffix(".result.json"),
                 {"phase": "draining", "admission": "drained",
                  "blockers": {"active": 1, "retained": 0, "untracked": None},
                  "reason": f"{reason} Checkpoint verification will resume on the next tick."}, 0o644)

    def progress(phase):
        if (request.get("protocol") != PROTOCOL and phase in {"applying", "verifying"}
                and "runtime" not in releases):
            # Older Pilots and Fleet treat these public phases as a placement drain.
            save(cutting_over, phase)
        else:
            save(status, phase, 0o644)

    def interrupted_cutover():
        return cutting_over.exists() or (
            status.exists() and json.loads(status.read_text()) in {"applying", "verifying"})

    def check_target():
        if request.get("protocol") != PROTOCOL:
            return True
        try:
            enrolled = json.loads(HOST_CONFIG.read_text())["enrollment"]
            if all(enrolled[key] == request[key] for key in ("account_id", "host_id")):
                return True
            reason = "host_enrollment_changed"
        except OP_ERRORS as error:
            print(f"Host operation {operation} could not verify its local enrollment: {error}", file=sys.stderr)
            reason = "host_enrollment_unavailable"
        # A replaced enrollment owns its own admission and service state.
        changed_host = ("recovery_required" if marker.exists() or interrupted_cutover()
                        or previous == "rolling_back" else "failed")
        save(status.with_suffix(".result.json"), {"phase": changed_host, "reason": reason}, 0o644)
        progress(changed_host)
        return False

    deadline = request.get("deadline_ms", accepted_deadline)
    def expired():
        cutoff = deadline
        if not approved and cutoff is None and marker.exists():
            cutoff = (json.loads(marker.read_text()) + MAX_DRAIN_SECONDS) * 1000
        return cutoff is not None and time.time() * 1000 >= cutoff

    def finish(phase, reason, counts=None, await_pilot=False):
        result = {"phase": phase, "reason": bounded_reason(reason), "blockers": counts}
        if await_pilot:
            result["await_pilot"] = True
        save(final, result)
        publish()

    def publish(*, resuming=False):
        if not check_target():
            return
        result = json.loads(final.read_text())
        if result["phase"] == "rolling_back":
            recover(result["reason"])
            return
        committed = (work / "committed").exists()
        held_forward = ("runtime" in releases and result["phase"] == "succeeded"
                        and not committed and retained_hold_owner() == operation)
        if held_forward:
            sleepers = retained_hold_record()["sleepers"]
            if sleepers and {entry["boot_id"] for entry in sleepers.values()} != {boot_time()[0]}:
                begin_rollback("host_rebooted_during_sleep_cutover")
                return
        if held_forward and resuming:
            # A clean yield while Pilot reconnects can resume. An interruption
            # during verification must restore the old runtime before releasing disks.
            if not waiting_for_pilot.exists():
                begin_rollback("interrupted_cutover")
                return
            waiting_for_pilot.unlink()
            sync_directory(work)
        await_pilot = result.pop("await_pilot", False) and not committed
        reopened = work / "reopened.json"

        def reopen_pending(error):
            save(status.with_suffix(".result.json"), {**result, "admission": "reopen_pending"}, 0o644)
            print(f"Host operation {operation} is retrying admission reopen: {error}", file=sys.stderr)

        admission = "unchanged"
        needs_reopen = marker.exists()
        if approved and needs_reopen:
            try:
                if reopened.exists():
                    admission = json.loads(reopened.read_text())
                    needs_reopen = False
                elif SPOT.exists() or admission_after_other_drain(operation):
                    admission = "drained"
                    needs_reopen = False
                elif not already_draining():
                    # The open RPC may have committed before its caller lost the reply.
                    admission = "fenced" if teardown_fenced() else "open"
                    needs_reopen = False
            except OP_ERRORS as error:
                reopen_pending(error)
                if held_forward:
                    save(waiting_for_pilot, True)
                return

        if (await_pilot and (not approved or not marker.exists() or needs_reopen or SPOT.exists())
                or approved and needs_reopen):
            baseline = json.loads(prepared.read_text())
            rollback = result["phase"] == "rolled_back"
            if await_pilot and not rollback:
                try:
                    expired_wait = forward_pilot_wait_expired(work / "pilot-wait.json")
                except OP_ERRORS as error:
                    begin_rollback(f"Could not track the forward Pilot wait: {error}")
                    return
                if expired_wait:
                    begin_rollback("pilot_readiness_timeout")
                    return
            if await_pilot:
                try:
                    wait_healthy(releases, baseline, rollback=rollback)
                except OP_ERRORS as error:
                    if rollback:
                        recovery_required(error)
                    else:
                        begin_rollback(str(error))
                    return
            connected = False
            try:
                connected = probe_pilot(baseline["enrollment"]["identity"],
                                        reconciled=approved or not rollback or baseline["reconciled"])
            except OP_ERRORS as error:
                print(f"Host operation {operation} could not check Pilot readiness: {error}", file=sys.stderr)
            if not connected:
                save(status.with_suffix(".result.json"),
                     {**result, "phase": "verifying", "pending_result": result["phase"],
                      "admission": "waiting_for_pilot"}, 0o644)
                if held_forward:
                    save(waiting_for_pilot, True)
                return
            if not approved:
                save(final, result)

        try:
            if "runtime" in releases and result["phase"] in {"succeeded", "rolled_back"}:
                owner = retained_hold_owner()
                if owner is not None and owner != operation:
                    raise RetainedArchiveUncertain(f"{retained_hold_path()}: held by host operation {owner}")
                if (result["phase"] == "succeeded" and not committed
                        and (owner == operation or (work / "sleep-cutover.json").exists())):
                    try:
                        check_held_storage(work, ReleaseCompat.load(work / "upgrade-compat.json"), committing=True)
                    except RetainedArchiveUncertain as error:
                        begin_rollback(str(error))
                        return
                    # Recovery must now finish forward, even if clearing the
                    # hold or reopening admissions is interrupted.
                    save(work / "committed", True)
                clear_retained_hold(operation)
            if needs_reopen:
                fd = os.open(SPOT_LOCK, os.O_CREAT | os.O_NOFOLLOW | os.O_RDWR, 0o600)
                with os.fdopen(fd, "wb") as lock:
                    fcntl.flock(lock, fcntl.LOCK_EX)
                    if not SPOT.exists() and not admission_after_other_drain(operation):
                        cordon(operation, False)
                    if SPOT.exists() or admission_after_other_drain(operation):
                        admission = "drained"
                    elif already_draining():
                        raise RuntimeError("The hosted drain did not reopen")
                    else:
                        admission = "fenced" if teardown_fenced() else "open"
            if approved and marker.exists() and not reopened.exists():
                save(reopened, admission)
        except OP_ERRORS as error:
            reopen_pending(error)
            return
        update_executor = result["phase"] == "succeeded" and (work / "executor").is_dir()
        if update_executor:
            save(STATE / EXECUTOR_UPDATE, operation)
            result["executor_update"] = "pending"
        save(status.with_suffix(".result.json"), {**result, "admission": admission}, 0o644)
        progress(result["phase"])
        if not update_executor:
            shutil.rmtree(work)

    def cancel():
        counts = None
        reasons = []
        if "runtime" in releases:
            release = None
            capable = False
            try:
                manifest = work / "upgrade-compat.json"
                release = ReleaseCompat.load(manifest) if manifest.exists() else None
                capable = retained_hold_supported(work) if release is not None else False
                counts = blockers(release=release, hold_supported=capable, reasons=reasons)
            except OP_ERRORS as error:
                print(f"Host operation {operation} could not count deadline blockers: {error}", file=sys.stderr)
                try:
                    reasons.clear()
                    counts = blockers(include_node=False, release=release,
                                      hold_supported=capable, reasons=reasons)
                except OP_ERRORS as fallback:
                    reasons.append(str(fallback))
        for reason in reasons:
            print(f"Host operation {operation} deadline blocker: {reason}", file=sys.stderr)
        finish("failed", "deadline_expired", counts)

    def recover(reason):
        try:
            if retry_retained_rollback.exists():
                if retained_hold_owner() != operation:
                    raise RetainedArchiveUncertain("The retained hold for the pending rollback is missing or changed")
                if (work / "rollback-files-restored").exists():
                    # Leave restored files alone while the mount is unreadable.
                    check_held_storage(work, installed_cutover_release(work), rollback=True)
            baseline = json.loads(prepared.read_text())
            restore(work, releases, baseline)
        except RetainedStorageUnavailable as error:
            recovery_required(error, retry_rollback=True)
            return
        except OP_ERRORS as error:
            recovery_required(error)
            return
        touched_files = (work / "db-ready").exists() or (work / "pilot-ready").exists()
        finish("rolled_back", reason, await_pilot=touched_files)

    def begin_rollback(reason):
        if (work / "committed").exists():
            return
        save(final, {"phase": "rolling_back", "reason": reason})
        if request.get("protocol") == PROTOCOL:
            progress("rolling_back")
        recover(reason)

    def recovery_required(error, *, retry_rollback=False):
        if retry_rollback:
            save(retry_retained_rollback, True)
            print(f"Host operation {operation} will retry rollback when the retained storage is readable: {error}",
                  file=sys.stderr)
        else:
            if retry_retained_rollback.exists():
                retry_retained_rollback.unlink()
                sync_directory(work)
            print(f"Host operation {operation} needs operator recovery: {error}", file=sys.stderr)
        if "runtime" in releases and (work / "db-ready").exists():
            try:
                prevent_runtime_start()
                run("systemctl", "stop", SERVER)
            except OP_ERRORS as fence_error:
                print(f"Host operation {operation} could not stop the runtime: {fence_error}", file=sys.stderr)
        save(status.with_suffix(".result.json"),
             {"phase": "recovery_required", "reason": bounded_reason(str(error))}, 0o644)
        progress("recovery_required")

    try:
        if not check_target():
            return
        if final.exists():
            publish(resuming=True)
            return
        if (work / "committed").exists():
            finish("succeeded", "verified_by_previous_executor")
            return
        if interrupted_cutover():
            begin_rollback("interrupted_cutover")
            return
        waiting = time.time() * 1000 < request.get("not_before_ms", 0)
        deadline_passed = expired()
        if approved and previous == "queued":
            if cancellation_requested(operation):
                finish("cancelled", "cancelled_before_start")
                return
            if not waiting and not deadline_passed:
                # The persisted phase is the only cancellation cutoff.
                progress("staging")
        if deadline_passed:
            cancel()
            return
        if waiting:
            return
        if SPOT.exists():
            finish("failed", "spot_interruption")
            return
        signed = check_pins(releases, request.get("release_statements"))
        sleep_ids = set()
        if "runtime" in releases and not marker.exists():
            sleep_ids = sleep_checkpoint_ids(sandbox_path(), include_isolated=True)
        if not prepared.exists():
            staging_started = time.monotonic()
            if not approved and previous != "draining":
                progress("staging")
            versions = installed_versions()
            if approved:
                check_no_downgrades(releases, versions)
            try:
                if signed:
                    stage(work, releases, signed)
                else:
                    stage(work, releases)
            except OP_ERRORS as error:
                if not sleep_ids:
                    raise
                finish("failed", sleep_blocker(sleep_ids, bounded_reason(str(error), 512)))
                return
            preflight_space(work, releases)
            enrollment = enrollment_state()
            reconciled = probe_pilot(enrollment["identity"], reconciled=True)
            if not reconciled and (request.get("protocol") == PROTOCOL or "pilot" not in releases):
                raise RuntimeError("Pilot does not report a reconciled hosted session")
            save(prepared, {"enrollment": enrollment, "versions": versions, "reconciled": reconciled})
            staging_seconds = time.monotonic() - staging_started
        if expired():
            cancel()
            return
        if not check_target():
            return
        planned_sleepers = {}
        if "runtime" in releases:
            release = ReleaseCompat.load(work / "upgrade-compat.json")
            hold_supported = retained_hold_supported(work)
            require_sleep_compatible(work, release, hold_supported, sleep_ids)
            if not marker.exists():
                sleep_checkpoint_ids(sandbox_path(), include_isolated=True)
                upgrade_inventory()
                archive_errors = []
                blockers(include_node=False, release=release, hold_supported=hold_supported,
                         read_errors=archive_errors)
                if archive_errors:
                    raise DrainProbeFailed(summarize_archive_blockers(archive_errors))
                if already_draining():
                    raise RuntimeError("The runtime is already drained or has no hosted enrollment")
                save(marker, time.time())
            # Count the attempt before changing admission. Even if the cordon
            # commits just before the executor dies, the next tick sees it.
            failures = json.loads(drain_failures.read_text()) if drain_failures.exists() else 0
            if failures >= MAX_DRAIN_PROBE_FAILURES:
                finish("failed", "Three drain checks failed or were interrupted")
                return
            save(drain_failures, failures + 1)
            progress("draining")
            cordon(operation, True)
            if not already_draining():
                raise RuntimeError("The hosted drain did not persist")
            if expired():
                cancel()
                return
            # Take the only inventory of this drain tick after cordoning.
            reasons = []
            try:
                ids, inventory, reported_sleep = read_sleep_inventory()
                planned_sleepers = plan_sleep_cutover(work, release, hold_supported, ids, reported_sleep)
                archive_errors = []
                counts = blockers(release=release, hold_supported=hold_supported, reasons=reasons,
                                  sleepers=planned_sleepers, inventory=inventory, transient_sleep=True,
                                  read_errors=archive_errors)
                if archive_errors:
                    raise DrainProbeFailed(summarize_archive_blockers(archive_errors), counts)
                if planned_sleepers and not any(counts.values()):
                    try:
                        check_sleep_budget(planned_sleepers, started, reading=True)
                    except SleepTickBudgetExhausted:
                        defer_sleep_verification("Preparation and drain checks used this tick.")
                        return
                    try:
                        check_candidate_sleepers(work, planned_sleepers, verify_data=True)
                    except ValueError as error:
                        raise SleepCutoverBlocked(sleep_blocker(ids, bounded_reason(str(error), 512))) from error
            except SleepTransition as error:
                counts = {"active": 1, "retained": 0, "untracked": None}
                reasons.insert(0, str(error))
            except (RetainedStorageUnavailable, SleepCheckpointRemovalPending,
                    OSError, subprocess.SubprocessError) as error:
                raise DrainProbeFailed(str(error)) from error
            if request.get("protocol") == PROTOCOL:
                result = {"phase": "draining", "blockers": counts, "admission": "drained"}
                if reasons:
                    result["reason"] = bounded_reason(reasons[0])
                save(status.with_suffix(".result.json"), result, 0o644)
            for reason in reasons:
                print(f"Host operation {operation} is waiting: {reason}", file=sys.stderr)
            if any(counts.values()):
                clear_drain_attempt()
                return
        backup(work, releases)
        if expired():
            cancel()
            return
        if not check_target():
            return
        if approved:
            check_no_downgrades(releases, installed_versions())
        if SPOT.exists():
            finish("failed", "spot_interruption")
            return
        if planned_sleepers:
            check_sleep_budget(planned_sleepers, started, reading=False)
        progress("applying")
        if apply(work, releases, json.loads(prepared.read_text()), progress, expired, planned_sleepers, started):
            finish("succeeded", "verified", await_pilot=True)
        else:
            clear_drain_attempt()
            if expired():
                cancel()
    except DrainProbeFailed as error:
        if interrupted_cutover():
            begin_rollback(str(error))
        elif not marker.exists():
            finish("failed", str(error))
        elif drain_failures.exists() and json.loads(drain_failures.read_text()) >= MAX_DRAIN_PROBE_FAILURES:
            finish("failed", str(error))
        elif approved:
            save(status.with_suffix(".result.json"),
                 {"phase": "draining", "admission": "drained",
                  "blockers": error.counts or {"active": 1, "retained": 0, "untracked": None},
                  "reason": bounded_reason(str(error))}, 0o644)
    except SleepCutoverBlocked as error:
        if interrupted_cutover():
            begin_rollback(str(error))
        elif isinstance(error, SleepTickBudgetExhausted) and staging_seconds >= error.excess_seconds:
            defer_sleep_verification("Staging used this tick.")
        else:
            finish("failed", str(error))
    except RetainedArchiveUncertain as error:
        if ((STATE / "runtime-offline").exists()
                and (isinstance(error, RetainedStorageUnavailable) or not (work / "db-ready").exists())):
            begin_rollback(str(error))
        else:
            recovery_required(error)
    except OP_ERRORS as error:
        print(f"Host operation {operation} failed: {error}", file=sys.stderr)
        if final.exists():
            return  # The next timer tick retries publication.
        if interrupted_cutover():
            begin_rollback(str(error))
        else:
            finish("failed", str(error))


def prepare_guided_setup(document):
    if not isinstance(document, dict) or document.keys() != {"passkeys", "release_keys", "releases"}:
        raise ValueError("Invalid guided host operations configuration")
    releases = document["releases"]
    validate_releases(releases)
    if set(releases) != {"pilot", "runtime"} or installed_versions() != {
        component: pin["tag"][1:] for component, pin in releases.items()
    }:
        raise ValueError("Host operations pins must match both installed releases")
    validate_keys(document["release_keys"])
    try:
        already_enabled = (STATE / "signed-releases").stat(follow_symlinks=False)
    except FileNotFoundError:
        already_enabled = None
    if already_enabled is not None:
        protected_directory(STATE)
        if (not stat.S_ISREG(already_enabled.st_mode) or already_enabled.st_uid != 0
                or already_enabled.st_mode & 0o022):
            raise ValueError("Invalid signed releases activation marker")
    if run(BIN / "pilot", "host-ops-signed-releases", capture_output=True, text=True).stdout.strip() != "1":
        raise ValueError("Pilot does not support signed host releases")
    POLICY.parent.mkdir(mode=0o750, exist_ok=True)
    protected_directory(POLICY.parent)
    pilot = pwd.getpwnam("pilot")
    os.chown(POLICY.parent, 0, pilot.pw_gid)
    POLICY.parent.chmod(0o750)
    trust = POLICY.with_name("approval-passkeys.json")
    for path in (trust, RELEASE_KEYS, POLICY):
        if path.exists() or path.is_symlink():
            root_json(path, 65536)

    def write_passkeys(temp):
        temp.write_text(json.dumps(document["passkeys"]))
        os.chown(temp, 0, pilot.pw_gid)

    pins = {component: {pin["tag"]: pin["sha256"]} for component, pin in releases.items()}
    if already_enabled is not None:
        if root_json(trust, 8192) != document["passkeys"] or local_pins() != pins:
            raise ValueError("Guided host operations pins changed after setup")
        validate_keys(root_json(RELEASE_KEYS, MAX_KEYS_FILE))
    else:
        atomic(trust, write_passkeys, 0o640)
        save(RELEASE_KEYS, document["release_keys"])
        save(POLICY, pins)
    run("runuser", "-u", "pilot", "--", BIN / "pilot", "check-fleet-trust", "--trust", trust)


def enable(*, guided=False):
    if not local_pins():
        raise ValueError("Configure an approved release pin before enabling host operations")
    check_pilot_protocol(BIN / "pilot")
    pilot = pwd.getpwnam("pilot")
    STATE.mkdir(mode=0o755, exist_ok=True)
    protected_directory(STATE)
    STATE.chmod(0o755)
    for name, mode in (("inbox", 0o700), ("status", 0o755), ("work", 0o700)):
        directory = STATE / name
        directory.mkdir(mode=mode, exist_ok=True)
        info = directory.stat(follow_symlinks=False)
        if not stat.S_ISDIR(info.st_mode) or info.st_uid not in (0, pilot.pw_uid if name == "inbox" else 0):
            raise ValueError("Invalid host operation directory ownership")
        directory.chmod(mode)
        if name == "inbox":
            os.chown(directory, pilot.pw_uid, pilot.pw_gid)
    marker = STATE / "signed-releases"
    if not guided:
        atomic(STATE / "protocol", lambda path: path.write_text(f"{PROTOCOL}\n"), 0o644)
        run("systemctl", "enable", "--now", "paperplanes-host-ops.timer")
        run("systemctl", "restart", PILOT)
        return
    try:
        run("systemctl", "enable", "--now", "paperplanes-host-ops.timer")
        run("systemctl", "is-active", "--quiet", "paperplanes-host-ops.timer")
        atomic(STATE / "protocol", lambda path: path.write_text(f"{PROTOCOL}\n"), 0o644)
        atomic(marker, lambda path: path.write_text("1\n"), 0o644)
        run("systemctl", "restart", PILOT)
        run("systemctl", "is-active", "--quiet", PILOT)
    except OP_ERRORS:
        marker.unlink(missing_ok=True)
        (STATE / "protocol").unlink(missing_ok=True)
        sync_directory(STATE)
        try:
            run("systemctl", "disable", "--now", "paperplanes-host-ops.timer")
        except OP_ERRORS as error:
            print(f"Could not disable the host operations timer: {error}", file=sys.stderr)
        raise


def executor_update_receipt():
    operation = root_json(STATE / EXECUTOR_UPDATE, 64)
    if not isinstance(operation, str) or not OP_ID.fullmatch(operation):
        raise ValueError("Invalid executor update operation ID")
    status = STATE / "status" / f"{operation}.json"
    result_file = status.with_suffix(".result.json")
    result = root_json(result_file, 4096)
    if root_json(status, 64) != "succeeded" or result["phase"] != "succeeded":
        raise ValueError("Executor update requires a successful terminal operation")
    return operation, result_file, result


def executor_self_check():
    if any((STATE / name).exists() for name in ("active.json", "active-v2.json")):
        raise ValueError("Executor update cannot run during an active operation")
    executor_update_receipt()
    if not local_pins():
        raise ValueError("Executor cannot read local release pins")
    validate_keys(root_json(RELEASE_KEYS, MAX_KEYS_FILE))
    print(PROTOCOL)


def switch_executor(work, candidate):
    protected_directory(EXECUTORS.parent)
    EXECUTORS.mkdir(mode=0o700, exist_ok=True)
    sync_directory(EXECUTORS.parent)
    protected_directory(EXECUTORS)
    protected_directory(EXECUTOR.parent)
    if candidate.parent.exists():
        protected_directory(candidate.parent)
        shutil.rmtree(candidate.parent)
    candidate.parent.mkdir(mode=0o700)
    sync_directory(EXECUTORS)
    for name in EXECUTOR_FILES:
        source = work / "executor" / name
        if not stat.S_ISREG(source.stat(follow_symlinks=False).st_mode):
            raise ValueError("Expected a regular file in the staged executor")
        install(candidate.parent / name, source, 0o750 if name == candidate.name else 0o644)
    check_pilot_protocol(BIN / "pilot")
    reported = run(candidate, "--self-check", capture_output=True, text=True, timeout=15).stdout.strip()
    if reported != str(PROTOCOL):
        raise ValueError("The replacement executor does not support the installed Pilot protocol")
    atomic(EXECUTOR, lambda temp: temp.symlink_to(candidate), 0)


def executor_selected(candidate):
    return EXECUTOR.is_symlink() and EXECUTOR.readlink() == candidate


def complete_executor_update():
    pending = STATE / EXECUTOR_UPDATE
    if not pending.exists():
        return False
    operation, result_file, result = executor_update_receipt()
    work = STATE / "work" / operation
    candidate = EXECUTORS / operation / "host-ops.py"
    if result.get("executor_update") == "pending":
        try:
            if not executor_selected(candidate):
                switch_executor(work, candidate)
            result["executor_update"] = "succeeded"
        except OP_ERRORS as error:
            if executor_selected(candidate):
                # The rename succeeded. Retry publication without reinstalling.
                raise
            print(f"Host operation {operation} executor update failed: {error}", file=sys.stderr)
            result["executor_update"] = "failed"
        save(result_file, result, 0o644)
    if work.exists():
        shutil.rmtree(work)
        sync_directory(work.parent)
    pending.unlink()
    sync_directory(STATE)
    # Never consume the next job from the old executable after a switch.
    return True


def resume_retained_recovery(operation):
    if not OP_ID.fullmatch(operation):
        raise ValueError("Expected the operation ID printed in the retained cutover hold")
    active = STATE / "active.json"
    if active.exists():
        request = json.loads(active.read_text())
    else:
        active = STATE / "active-v2.json"
        if not active.exists():
            raise RuntimeError("No active host operation to resume")
        request = json.loads(active.read_text())["request"]
    status = STATE / "status" / f"{operation}.json"
    work = STATE / "work" / operation
    if (request["id"] != operation or retained_hold_owner() != operation
            or "runtime" not in request["releases"] or not status.exists()
            or json.loads(status.read_text()) != "recovery_required"
            or not (work / "prepared.json").is_file() or (work / "committed").exists()):
        raise RuntimeError("Expected an active, uncommitted retained cutover in recovery_required")
    final = work / "finish.json"
    if not final.exists() or json.loads(final.read_text())["phase"] != "rolling_back":
        save(final, {"phase": "rolling_back", "reason": "operator_resumed_retained_recovery"})
    save(work / "retry-retained-rollback", True)
    poll_inbox()


def poll_inbox():
    reset_service_limit()
    legacy = STATE / "active.json"
    active = STATE / "active-v2.json"
    accepted_deadline = None
    if legacy.exists():
        request = json.loads(legacy.read_text())
        active = legacy
    elif active.exists():
        record = json.loads(active.read_text())
        request, accepted_deadline = record["request"], record["deadline_ms"]
    else:
        owner = retained_hold_owner()
        if owner is not None:
            print(f"{retained_hold_path()}: orphaned hold for {owner}. Verify the archive and catalog, then run "
                  f"sudo paperplanes-host-ops --clear-retained-hold {owner}", file=sys.stderr)
            return
        if complete_executor_update():
            return
        request = read_request()
    if request is None:
        return
    status = STATE / "status" / f"{request['id']}.json"
    if not active.exists():
        if status.exists() and json.loads(status.read_text()) in TERMINAL:
            return
        if request.get("protocol") != PROTOCOL:
            save(status.with_suffix(".result.json"),
                 {"phase": "failed", "reason": "owner_approval_protocol_required",
                  "admission": "unchanged"}, 0o644)
            save(status, "failed", 0o644)
            return
        # The old executable treats active.json as trusted and skips wire validation.
        start = request.get("not_before_ms", int(time.time() * 1000))
        accepted_deadline = request.get("deadline_ms", start + DEFAULT_UPGRADE_MS)
        save(active, {"request": request, "deadline_ms": accepted_deadline})
    execute(request, accepted_deadline=accepted_deadline)
    if status.exists() and json.loads(status.read_text()) in TERMINAL - {"recovery_required"}:
        active.unlink()
        sync_directory(STATE)


if __name__ == "__main__":
    args = sys.argv[1:]
    clear_hold = bool(args) and args[0] == "--clear-retained-hold"
    resume_hold = len(args) == 2 and args[0] == "--resume-retained-recovery"
    operator_recovery = clear_hold or resume_hold
    if os.geteuid() != 0 or (not operator_recovery
            and args not in ([], ["--enable"], ["--enable", "--guided"], ["--self-check"])):
        sys.exit("Usage: sudo paperplanes-host-ops [--enable [--guided] | --clear-retained-hold OPERATION"
                 " | --resume-retained-recovery OPERATION]")
    if clear_hold:
        import argparse
        parser = argparse.ArgumentParser(prog="paperplanes-host-ops --clear-retained-hold")
        parser.add_argument("operation")
        parser.add_argument("--missing-sleeper", action="append", default=[], metavar="SANDBOX")
        parser.add_argument("--allow-healthy-sleeper", action="append", default=[], metavar="SANDBOX")
        clear_args = parser.parse_args(args[1:])
    if args == ["--self-check"]:
        executor_self_check()
    elif args and not operator_recovery:
        guided = "--guided" in args
        if guided:
            data = sys.stdin.buffer.read(16385)
            if len(data) > 16384:
                sys.exit("Guided host operations configuration is too large")
            prepare_guided_setup(json.loads(data))
        enable(guided=guided)
    elif operator_recovery or STATE.is_dir():
        protected_directory(STATE)
        fd = os.open(STATE / "executor.lock", os.O_CREAT | os.O_NOFOLLOW | os.O_WRONLY, 0o600)
        with os.fdopen(fd, "wb") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                if operator_recovery:
                    sys.exit("The host operations executor is still active")
                sys.exit(0)
            if clear_hold:
                clear_orphaned_retained_hold(clear_args.operation, missing_sleepers=clear_args.missing_sleeper,
                                             allow_healthy=clear_args.allow_healthy_sleeper)
            elif resume_hold:
                resume_retained_recovery(args[1])
            else:
                poll_inbox()
