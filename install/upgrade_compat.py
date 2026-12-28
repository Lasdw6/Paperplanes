#!/usr/bin/env python3
"""Decide whether a release can replace the running runtime without draining sandboxes."""

from __future__ import annotations

import hashlib
import json
import re
import sqlite3
import stat
import subprocess
import sys
from contextlib import closing
from dataclasses import dataclass
from pathlib import Path

GUEST_PROTOCOL = re.compile(r"^[1-9][0-9]*$")
DIGEST = re.compile(r"^[0-9a-f]{64}$")
NODE_PROTOCOL = "v2"
NODE_PROTOCOL_REATTACH = "v2-reattach-8"
BINARY = Path("/usr/local/bin/paperplanes")
FIRECRACKER = Path("/usr/local/bin/firecracker")

DRAIN_GUIDANCE = """\
Incompatible live upgrade.

Drain every active sandbox with an approved delete, stop admissions, then upgrade:
  sudo systemctl stop paperplanes-server paperplanes-node.socket paperplanes-node
  sudo install/install.sh --release vNEXT --release-checksums-sha256 DIGEST

Or use Fleet host operations after the node is idle.
"""


@dataclass(frozen=True)
class InstalledRuntime:
    guest_protocol: str
    kernel_sha256: str
    state_schema: int
    node_protocol: str
    firecracker_version: str | None = None


@dataclass(frozen=True)
class ReleaseCompat:
    guest_protocol: str
    kernel_sha256: str
    state_schema: int
    node_protocol: str
    firecracker_version: str

    @classmethod
    def load(cls, path: Path) -> ReleaseCompat:
        payload = json.loads(path.read_text(encoding="utf-8"))
        if not isinstance(payload, dict):
            raise ValueError("upgrade-compat must be a JSON object")
        required = (
            "guest_protocol",
            "kernel_sha256",
            "state_schema",
            "node_protocol",
            "firecracker_version",
        )
        missing = [field for field in required if field not in payload]
        if missing:
            raise ValueError(f"upgrade-compat missing required fields: {', '.join(missing)}")
        guest = str(payload["guest_protocol"])
        kernel = str(payload["kernel_sha256"])
        schema = int(payload["state_schema"])
        node = str(payload["node_protocol"])
        firecracker = str(payload["firecracker_version"])
        if (
            not GUEST_PROTOCOL.fullmatch(guest)
            or not DIGEST.fullmatch(kernel)
            or schema < 1
            or node != NODE_PROTOCOL_REATTACH
            or not firecracker
        ):
            raise ValueError("upgrade-compat has invalid fields")
        return cls(guest, kernel, schema, node, firecracker)


def digest_file(path: Path) -> str:
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def staged_version(binary: Path, *args: str) -> str:
    # Probe the release before stopping either service, as the unprivileged
    # installer account. The executable and its parent are owned by root.
    return subprocess.run(
        ["runuser", "-u", "paperplanes-build", "--", "env", "-i", "PATH=/usr/bin:/bin",
         str(binary), *args],
        capture_output=True, text=True, check=True, timeout=10,
    ).stdout.strip()


def verify_staged_release(build_dir: Path, release: ReleaseCompat, firecracker: str) -> None:
    if digest_file(build_dir / "vmlinux") != release.kernel_sha256:
        raise ValueError("staged kernel digest does not match upgrade-compat.json")
    if (build_dir / "guest-protocol").read_text(encoding="utf-8").strip() != release.guest_protocol:
        raise ValueError("staged guest protocol does not match upgrade-compat.json")
    if firecracker != release.firecracker_version:
        raise ValueError("installer Firecracker version does not match upgrade-compat.json")
    runtime = json.loads(staged_version(build_dir / "paperplanes", "version", "--upgrade-compat"))
    if (not isinstance(runtime, dict) or runtime.get("node_protocol") != release.node_protocol
            or type(runtime.get("state_schema")) is not int or runtime["state_schema"] != release.state_schema):
        raise ValueError("staged runtime executable does not match the reattach protocol and SQLite schema")
    if staged_version(build_dir / "pp-guest", "--protocol-version") != release.guest_protocol:
        raise ValueError("staged guest executable does not match the guest protocol")


def service_process(proc: Path, service: str) -> Path:
    pid = subprocess.run(
        ["systemctl", "show", "--property=MainPID", "--value", service],
        capture_output=True, text=True, check=True, timeout=5,
    ).stdout.strip()
    if not GUEST_PROTOCOL.fullmatch(pid):
        raise ValueError(f"could not identify the running {service}")
    return proc / pid


def verify_standalone_service(proc: Path = Path("/proc")) -> None:
    process = service_process(proc, "paperplanes-server.service")
    args = (process / "cmdline").read_bytes().split(b"\0")
    if (process / "exe").resolve(strict=True) != BINARY.resolve(strict=True) or args[1:2] != [b"server"]:
        raise ValueError("live upgrade requires the stock standalone API service")
    if any(arg == b"--hosted-config" or arg.startswith(b"--hosted-config=") for arg in args[2:]):
        raise ValueError("the running API service uses a hosted configuration; drain before upgrading")
    node = service_process(proc, "paperplanes-node.service")
    status = (node / "status").read_text()
    caps = re.search(r"^CapEff:\s*([0-9a-f]+)$", status, re.MULTILINE)
    if not caps or not (int(caps[1], 16) & (1 << 19)):  # CAP_SYS_PTRACE
        raise ValueError("the node service cannot open jailed network namespaces; install the stock node unit")


def installed_kernel_digest(assets: Path) -> str:
    path = assets / "linux-x86_64.vmlinux"
    if not path.is_file():
        raise ValueError("installed kernel asset is missing")
    return digest_file(path)


class SleepCheckpointRemovalPending(ValueError):
    """A node-owned jail removal can finish on the next drain check."""


def sleep_checkpoint_ids(sandbox_dir: Path, *, include_isolated=False) -> set[str]:
    # Path.glob can suppress unreadable directories and falsely report no checkpoints.
    try:
        vmm_dirs = list((sandbox_dir / "jails").iterdir())
    except FileNotFoundError:
        sandbox_dir.stat()
        return set()
    sleepers = set()
    for vmm_dir in vmm_dirs:
        if not vmm_dir.is_dir():
            continue
        for jail in vmm_dir.iterdir():
            if jail.name.endswith(".held-recovery"):
                sandbox = jail.name.removesuffix(".held-recovery")
                raise ValueError(f"{sandbox}: quarantined sleeper at {jail} needs operator recovery. "
                                 "Preserve the disk, move the quarantine out of the instances directory, "
                                 "and resolve the sandbox in the control plane. See docs/hosted-runtime.md.")
            deleting = jail.name.endswith(".deleting")
            isolated = deleting or ".quarantined-" in jail.name
            if isolated and not include_isolated:
                continue
            marker = jail / "sleep.json"
            try:
                if deleting and not stat.S_ISREG(marker.lstat().st_mode):
                    journal = None
                else:
                    journal = json.loads(marker.read_text(encoding="utf-8"))
            except (FileNotFoundError, NotADirectoryError):
                continue
            except ValueError:
                journal = None
            # Node startup retries tombstone removal. Only an awake marker
            # proves there is no sleeper checkpoint to preserve.
            if not isinstance(journal, dict) or journal.get("phase") != "awake":
                if deleting:
                    raise SleepCheckpointRemovalPending(f"Sleeping jail removal in progress: {jail}")
                if isolated:
                    raise ValueError(
                        f"Unresolved sleep checkpoint in {jail}. Preserve the needed disk and move "
                        "the isolated jail out of the instances directory. See docs/sleep-wake.md."
                    )
                sleepers.add(str(journal.get("id", jail.name)) if isinstance(journal, dict) else jail.name)
    return sleepers


def require_no_sleep_checkpoints(sandbox_dir: Path) -> None:
    if sleep_checkpoint_ids(sandbox_dir):
        raise ValueError("Wake or delete sleeping sandboxes before replacing the runtime")


def verify_survivor_assets(sandbox_dir: Path, survivors: dict[str, str], release: ReleaseCompat) -> None:
    kernels = {}
    for instance in survivors.values():
        jail = sandbox_dir / "jails" / "firecracker" / instance
        record = json.loads((jail / "vm.json").read_text(encoding="utf-8"))
        if record["id"] != instance or str(record["config"]["image"]["agent_protocol"]) != release.guest_protocol:
            raise ValueError(f"guest protocol or identity mismatch for live instance {instance}")
        if (jail / "retain.json").exists():
            raise ValueError(f"live instance {instance} has retained or hosted lease state")
        path = jail / "root" / "vmlinux"
        metadata = path.stat()
        key = (metadata.st_dev, metadata.st_ino)
        if key not in kernels:
            kernels[key] = digest_file(path)
        if kernels[key] != release.kernel_sha256:
            raise ValueError(f"kernel digest mismatch for live instance {instance}")


def installed_guest_protocol(assets: Path) -> str:
    path = assets / "agent-rootfs.pp-guest"
    if not path.is_file():
        raise ValueError("installed guest protocol marker is missing")
    value = path.read_text(encoding="utf-8").strip()
    if not GUEST_PROTOCOL.fullmatch(value):
        raise ValueError("installed guest protocol marker is invalid")
    return value


def installed_state_schema(database: Path) -> int:
    if not database.is_file():
        return 0
    with closing(sqlite3.connect(f"{database.resolve().as_uri()}?mode=ro", uri=True, timeout=5)) as db:
        row = db.execute("PRAGMA user_version").fetchone()
    return int(row[0])


def active_hosted_leases(database: Path) -> int:
    if not database.is_file():
        return 0
    with closing(sqlite3.connect(f"{database.resolve().as_uri()}?mode=ro", uri=True, timeout=5)) as db:
        exists = db.execute(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'hosted_sandboxes')"
        ).fetchone()
        if not exists[0]:
            return 0
        return db.execute("""
            SELECT count(*) FROM hosted_sandboxes
            WHERE json_extract(summary, '$.state') IN ('starting', 'running', 'paused', 'snapshotting', 'destroying', 'stopping')
        """).fetchone()[0]


def firecracker_version(*, required: bool = True) -> str | None:
    if not FIRECRACKER.is_file():
        if required:
            raise ValueError("installed Firecracker binary is missing")
        return None
    output = subprocess.run(
        [str(FIRECRACKER), "--version"], capture_output=True, text=True, check=False
    )
    for line in output.stdout.splitlines():
        parts = line.split()
        if len(parts) >= 2 and parts[0] == "Firecracker":
            return parts[1]
    if required:
        raise ValueError("could not read installed Firecracker version")
    return None


def installed_node_protocol() -> str:
    if not BINARY.is_file():
        return NODE_PROTOCOL
    output = subprocess.run(
        [str(BINARY), "version"], capture_output=True, text=True, check=False
    )
    if output.returncode == 0:
        protocol = re.fullmatch(
            rf"paperplanes [^\r\n]+ \(runtime API [^,]+, node protocol ({re.escape(NODE_PROTOCOL)}(?:-reattach-[0-9]+)?)\)",
            output.stdout.strip(),
        )
        if protocol:
            return protocol.group(1)
    raise ValueError("could not determine installed node protocol")


def read_installed(
    runtime: Path,
    assets: Path | None = None,
    database: Path | None = None,
) -> InstalledRuntime:
    assets = assets or runtime / "assets"
    database = database or runtime / "server" / "runtime.sqlite3"
    return InstalledRuntime(
        guest_protocol=installed_guest_protocol(assets),
        kernel_sha256=installed_kernel_digest(assets),
        state_schema=installed_state_schema(database),
        node_protocol=installed_node_protocol(),
        firecracker_version=firecracker_version(),
    )


def live_upgrade_compatible(installed: InstalledRuntime, release: ReleaseCompat) -> tuple[bool, str | None]:
    if installed.node_protocol == NODE_PROTOCOL:
        return False, "installed runtime predates live reattach; drain before upgrading"
    if installed.node_protocol != NODE_PROTOCOL_REATTACH or installed.node_protocol != release.node_protocol:
        return False, (
            f"node protocol mismatch (installed {installed.node_protocol}, release {release.node_protocol}); "
            "drain before upgrading"
        )
    if installed.guest_protocol != release.guest_protocol:
        return (
            False,
            f"guest protocol mismatch (installed {installed.guest_protocol}, release {release.guest_protocol})",
        )
    if installed.kernel_sha256 != release.kernel_sha256:
        return False, "kernel asset changed; running sandboxes need the same guest kernel ABI"
    if installed.state_schema != release.state_schema:
        return (
            False,
            f"SQLite schema {installed.state_schema} must exactly match release schema {release.state_schema}",
        )
    if installed.firecracker_version != release.firecracker_version:
        return False, "running sandboxes require the same Firecracker version as the release bundle"
    return True, None


def main(argv: list[str]) -> int:
    if argv[1:] == ["--standalone-service"]:
        try:
            verify_standalone_service()
        except (OSError, ValueError, subprocess.SubprocessError) as error:
            print(f"{DRAIN_GUIDANCE}\n{error}", file=sys.stderr)
            return 2
        return 0
    if len(argv) not in (5, 6):
        raise SystemExit("Usage: upgrade_compat.py DATA SANDBOX_DIR BUILD FIRECRACKER_VERSION [SURVIVORS_JSON]")
    data, sandbox_dir, build = map(Path, argv[1:4])
    database = data / "server" / "runtime.sqlite3"
    try:
        require_no_sleep_checkpoints(sandbox_dir)
        release = ReleaseCompat.load(build / "upgrade-compat.json")
        if ReleaseCompat.load(data / "assets" / "upgrade-compat.json") != release:
            raise ValueError("installed and candidate compatibility manifests differ")
        verify_staged_release(build, release, argv[4])
        compatible, reason = live_upgrade_compatible(read_installed(data), release)
        if not compatible:
            raise ValueError(reason)
        if active_hosted_leases(database):
            raise ValueError("active hosted leases require a drain")
        if len(argv) == 6:
            verify_survivor_assets(sandbox_dir, json.loads(argv[5]), release)
    except (OSError, ValueError, TypeError, KeyError, sqlite3.Error, subprocess.SubprocessError) as error:
        print(f"{DRAIN_GUIDANCE}\n{error}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
