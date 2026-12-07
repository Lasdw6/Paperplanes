#!/usr/bin/env python3
"""Sample only memory and placement counters on the disposable benchmark host."""

import json
from pathlib import Path
import sys
import time

NODES = sorted(Path("/sys/devices/system/node").glob("node[0-9]*"))
CGROUP = Path("/sys/fs/cgroup/paperplanes-vms")
JAILS = Path("/var/lib/paperplanes-sandboxes/jails")
MEMINFO = {"MemTotal", "MemFree", "Inactive(file)", "Dirty", "Writeback"}
VMSTAT = {"nr_free_pages", "pgscan_kswapd", "pgscan_direct", "pgscan_khugepaged",
          "pgsteal_kswapd", "pgsteal_direct", "pgsteal_anon", "pgsteal_file",
          "allocstall", "oom_kill", "numa_miss", "numa_foreign", "pgdemote_direct", "pgdemote_kswapd"}


def read(path):
    try:
        return path.read_text()
    except (FileNotFoundError, ProcessLookupError):
        return ""


def counters(text, allowed=None):
    return {name: int(value) for name, value in (line.split() for line in text.splitlines())
            if allowed is None or name in allowed}


def pressure(path):
    result = {}
    for line in read(path).splitlines():
        kind, *fields = line.split()
        terms = dict(f.split("=", 1) for f in fields)
        result[kind] = [float(terms["avg10"]), int(terms["total"])]
    return result


def nodes():
    for node in NODES:
        mem = {}
        for line in read(node / "meminfo").splitlines():
            label, _, value = line.partition(":")
            name = label.split()[-1]
            if name in MEMINFO:
                mem[name] = int(value.split()[0])
        estimate = mem["MemFree"] + max(0, mem["Inactive(file)"] - mem["Dirty"] - mem["Writeback"])
        yield {
            "node": int(node.name[4:]), "mem_kib": mem, "estimated_available_kib": estimate,
            "vmstat": counters(read(node / "vmstat"), VMSTAT),
            "numastat": counters(read(node / "numastat"), {"numa_miss", "numa_foreign", "local_node", "other_node"}),
        }


def vms():
    for path in JAILS.glob("*/*/vm.json"):
        data = read(path)
        if not data:
            continue
        record = json.loads(data)
        profile = (record["config"].get("placement") or {}).get("profile_id")
        if profile not in {"agent-dax", "agent-dax-24g"}:
            continue
        group = CGROUP / record["id"]
        mems = read(group / "cpuset.mems.effective").strip()
        if not mems:
            continue
        numa = {}
        for line in read(group / "memory.numa_stat").splitlines():
            name, *fields = line.split()
            if name in {"anon", "file"}:
                numa[name] = {key: int(value) for key, value in (field.split("=", 1) for field in fields)}
        current = read(group / "memory.current").strip()
        peak = read(group / "memory.peak").strip()
        yield {
            "id": record["id"], "profile": profile, "node": record.get("numa_node"), "mems": mems,
            "events": counters(read(group / "memory.events")),
            "pressure": pressure(group / "memory.pressure"),
            "memory_current": int(current) if current.isdecimal() else None,
            "memory_peak": int(peak) if peak.isdecimal() else None,
            "numa_bytes": numa,
        }


with Path(sys.argv[1]).open("x", buffering=1) as output:
    while True:
        payload = {"epoch_ms": time.time_ns() // 1_000_000, "host_memory_pressure": pressure(Path("/proc/pressure/memory")),
                   "nodes": list(nodes()), "vms": list(vms())}
        output.write(json.dumps(payload, separators=(",", ":")) + "\n")
        time.sleep(1)
