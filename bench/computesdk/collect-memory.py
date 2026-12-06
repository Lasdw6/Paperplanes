#!/usr/bin/env python3
"""Read memory evidence for one live Paperplanes sandbox on the runtime host."""

import json
from pathlib import Path
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "density"))
from host import CGROUP, UUID, node_diagnostics

MAX_CGROUP_BYTES = 4096


def read_cgroup(path):
    try:
        with path.open("rb") as file:
            data = file.read(MAX_CGROUP_BYTES + 1)
    except (FileNotFoundError, PermissionError, ProcessLookupError):
        return None
    if len(data) > MAX_CGROUP_BYTES:
        raise ValueError(f"{path.name} exceeds the cgroup evidence size limit")
    return data.decode()


def check_log_value(rust_log):
    levels = [
        level.strip().lower()
        for item in rust_log.split(",")
        for target, _, level in [item.partition("=")]
        if target.strip() == "pp_exec_stats"
    ]
    if not levels or "off" in levels or levels[-1] not in {"warn", "info", "debug", "trace"}:
        raise ValueError("set pp_exec_stats=warn or more verbose in the live paperplanes-node RUST_LOG")
    return {"rust_log": rust_log, "pp_exec_stats": levels[-1]}


def live_logging():
    pid = subprocess.check_output(
        ["systemctl", "show", "paperplanes-node.service", "--property=MainPID", "--value"],
        text=True, timeout=2,
    ).strip()
    if not pid.isdecimal() or int(pid) == 0:
        raise ValueError("paperplanes-node has no live systemd MainPID")
    entries = (Path("/proc") / pid / "environ").read_bytes().split(b"\0")
    rust_log = next((item.removeprefix(b"RUST_LOG=") for item in entries if item.startswith(b"RUST_LOG=")), b"")
    return check_log_value(rust_log.decode())


def capture(sandbox_id):
    if not UUID.fullmatch(sandbox_id):
        raise ValueError("expected a sandbox UUID")
    diagnostics = node_diagnostics()
    if diagnostics is None:
        raise ValueError("node diagnostics unavailable")
    instance = next(
        (row for row in diagnostics["instances"] if row["sandbox_id"] == sandbox_id),
        None,
    )
    if instance is None or not UUID.fullmatch(instance["instance_id"]):
        raise ValueError("sandbox has no live VM in node diagnostics")
    group = CGROUP / instance["instance_id"]
    return {
        "numa_node": instance.get("numa_node"),
        **{
            name: read_cgroup(group / name)
            for name in ("memory.events", "memory.peak", "memory.current", "memory.max", "cpuset.mems.effective")
        },
    }


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("usage: collect-memory.py SANDBOX_UUID | --check-log")
    try:
        print(json.dumps(live_logging() if sys.argv[1] == "--check-log" else capture(sys.argv[1])))
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        sys.exit(str(error))
