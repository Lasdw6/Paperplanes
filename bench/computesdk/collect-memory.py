#!/usr/bin/env python3
"""Read memory evidence for one live Paperplanes sandbox on the runtime host."""

import json
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "density"))
from host import CGROUP, UUID, node_diagnostics, read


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
            name: read(group / name)
            for name in ("memory.events", "memory.peak", "memory.current", "memory.max", "cpuset.mems.effective")
        },
    }


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("usage: collect-memory.py SANDBOX_UUID")
    try:
        print(json.dumps(capture(sys.argv[1])))
    except (OSError, ValueError) as error:
        sys.exit(str(error))
