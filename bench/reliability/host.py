#!/usr/bin/env python3
"""Read the benchmark host or inject a fault into its dedicated runtime."""
import argparse
import errno
import json
import os
from pathlib import Path
import random
import re
import signal
import sqlite3
import subprocess
import sys
import time
from uuid import UUID

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "density"))
from host import CGROUP, SERVICES, UUID as VM_ID, command, config_for, disk_stats, node_diagnostics, pressure, read, values

STATE = Path("/var/lib/paperplanes/server")
DATABASE = STATE / "runtime.sqlite3"
PROFILE = Path("/etc/paperplanes/profiles/agent.json")
BOOT_ID = Path("/proc/sys/kernel/random/boot_id")
FAULTS = ("kill-node", "kill-server", "kill-vmm", "restart-node", "restart-server",
          "reboot", "full-sandboxes", "full-state", "sqlite-read-only")


def service_pid(service):
    return int(command("systemctl", "show", "-p", "MainPID", "--value", service))


def storage_path():
    config = Path("/etc/paperplanes/node.env").read_text().splitlines()
    return Path(next(line.split("=", 1)[1] for line in config if line.startswith("SANDBOX_DIR=")))


def process(pid):
    rss = values(f"/proc/{pid}/status", {"VmRSS", "RssAnon", "RssFile"})
    try:
        count = len(list(Path(f"/proc/{pid}/fd").iterdir()))
    except (FileNotFoundError, ProcessLookupError):
        count = None
    return {"pid": pid, "fds": count, "rss_kib": rss}


def resources(storage, node):
    jails = {}
    for jail in (storage / "jails/firecracker").glob("*"):
        if not VM_ID.fullmatch(jail.name):
            continue
        info = read(jail / "vm.json")
        record = json.loads(info) if info else {}
        jails[jail.name] = {
            "network": record.get("network"), "slot": record.get("slot"),
            "recorded_disk_limit": record.get("disk_rate_limit"),
        }
    groups = {}
    for group in CGROUP.glob("*"):
        if not VM_ID.fullmatch(group.name):
            continue
        pids = [int(pid) for pid in (read(group / "cgroup.procs") or "").split()]
        groups[group.name] = [process(pid) for pid in pids
                              if read(f"/proc/{pid}/comm") == "firecracker\n"]
    mounts = set()
    for pid in {1, node, *(p["pid"] for group in groups.values() for p in group)} - {0}:
        for line in (read(f"/proc/{pid}/mountinfo") or "").splitlines():
            fields = line.split()
            # Include both a jailer's private mount namespace and host-visible bindings.
            if (pid not in (1, node) and fields[4] == "/") or any(
                (str(storage / "jails") + "/") in field for field in fields[3:5]
            ):
                mounts.add((pid, fields[3], fields[4]))
    netns = sorted(p.name for p in Path("/run/netns").glob("pp-*"))
    host_veths = sorted(p.name for p in Path("/sys/class/net").glob("ppv*"))
    return {"jails": jails, "cgroups": groups, "netns": netns,
            "host_veths": host_veths, "mounts": sorted(mounts)}


def sql_inventory(check=False):
    try:
        with sqlite3.connect(DATABASE.as_uri() + "?mode=ro", uri=True, timeout=2) as db:
            has_dead = any(row[1] == "dead" for row in db.execute("PRAGMA table_info(sandboxes)"))
            active_filter = "deleted = 0 AND dead = 0" if has_dead else "deleted = 0"
            rows = db.execute(f"SELECT id, ready, state, labels, created_at_ms FROM sandboxes WHERE {active_filter}").fetchall()
            retired_filter = "deleted = 1 OR dead = 1" if has_dead else "deleted = 1"
            return {
                "active": {str(UUID(bytes=id)): {"ready": bool(ready), "state": state,
                                               "labels": json.loads(labels), "created_at_ms": created}
                           for id, ready, state, labels, created in rows},
                "tombstones": db.execute(f"SELECT count(*) FROM sandboxes WHERE {retired_filter}").fetchone()[0] if check else None,
                "quick_check": [row[0] for row in db.execute("PRAGMA quick_check")] if check else None,
            }
    except sqlite3.Error as error:
        return {"error": str(error)}


def filesystem(path):
    stat = os.statvfs(path)
    device = command("findmnt", "-n", "-o", "MAJ:MIN", "-T", str(path))
    return {"available_bytes": stat.f_bavail * stat.f_frsize, "free_inodes": stat.f_favail,
            "read_only": bool(stat.f_flag & os.ST_RDONLY), "device": device,
            "diskstats": disk_stats(device)}


def tap_inventory(names, node_pid):
    result = {}
    for name in names:
        try:
            namespace = ["nsenter", f"--mount=/proc/{node_pid}/ns/mnt", "--"] if node_pid else []
            links = subprocess.check_output(
                [*namespace, "ip", "-n", name, "-j", "link", "show", "dev", "tap0"],
                stderr=subprocess.DEVNULL, text=True, timeout=3,
            )
            result[name] = bool(json.loads(links))
        except (OSError, subprocess.SubprocessError):
            result[name] = False
    return result


def sample(storage, check=False):
    pids = {service: service_pid(service) for service in SERVICES}
    diagnostics = node_diagnostics() if pids[SERVICES[0]] else None
    diagnostic_time = time.monotonic_ns() // 1_000_000
    inventory = resources(storage, pids[SERVICES[0]])
    return {
        "unix_ms": time.time_ns() // 1_000_000,
        "boot_id": BOOT_ID.read_text().strip(),
        "services": {name: process(pid) if pid else None for name, pid in pids.items()},
        "psi_us": {name: pressure(f"/proc/pressure/{name}") for name in ("cpu", "memory", "io")},
        "memory_kib": values("/proc/meminfo", {"MemTotal", "MemAvailable", "SwapFree"}),
        "oom_kills": values("/proc/vmstat", {"oom_kill"}),
        "file_nr": (read("/proc/sys/fs/file-nr") or "").split(),
        "conntrack": {name: read(f"/proc/sys/net/netfilter/nf_conntrack_{name}") for name in ("count", "max")},
        "sandbox_fs": filesystem(storage),
        "state_fs": filesystem(STATE),
        "sqlite": sql_inventory(check),
        "node_diagnostics": diagnostics,
        "diagnostic_monotonic_ms": diagnostic_time,
        "taps": tap_inventory(inventory["netns"], pids[SERVICES[0]]) if check else None,
        **inventory,
    }


def separate_mount(path):
    if Path(command("findmnt", "-n", "-o", "TARGET", "-T", str(path))) != path:
        raise ValueError(f"{path} must itself be a dedicated mountpoint")
    if os.stat(path).st_dev == os.stat(path.parent).st_dev:
        raise ValueError(f"{path} shares its parent filesystem")


def fill_disk(path, seconds):
    separate_mount(path)
    filler = path / ".pp-reliability-fill"
    fd = os.open(filler, os.O_CREAT | os.O_EXCL | os.O_RDWR, 0o600)
    try:
        try:
            stat = os.statvfs(path)
            os.posix_fallocate(fd, 0, max(stat.f_bavail * stat.f_frsize, 1))
        except OSError as error:
            if error.errno != errno.ENOSPC:
                raise
        # The large allocation can fail atomically. Reduce until even one
        # filesystem block fails, leaving any privileged reserve observable.
        block = os.statvfs(path).f_frsize
        remaining = os.statvfs(path).f_bavail
        while remaining:
            try:
                os.posix_fallocate(fd, os.fstat(fd).st_size, remaining * block)
                remaining = os.statvfs(path).f_bavail
            except OSError as error:
                if error.errno != errno.ENOSPC:
                    raise
                remaining //= 2
        try:
            os.posix_fallocate(fd, os.fstat(fd).st_size, block)
        except OSError as error:
            if error.errno != errno.ENOSPC:
                raise
        else:
            raise RuntimeError("Probe allocation succeeded after disk fill")
        started = time.time_ns() // 1_000_000
        free = os.statvfs(path).f_bavail * block
        time.sleep(seconds)
        return {"active_from_ms": started, "active_to_ms": time.time_ns() // 1_000_000,
                "available_bytes": free, "enospc": True}
    finally:
        os.close(fd)
        filler.unlink()


def inject(args, storage):
    name = args.name
    if name in ("kill-node", "kill-server", "restart-node", "restart-server"):
        service = "paperplanes-" + name.split("-")[1]
        pid = service_pid(service)
        if not pid:
            raise ValueError(f"{service} was already down")
        if name.startswith("kill"):
            if not hasattr(os, "pidfd_open"):
                raise RuntimeError("Process faults require pidfd support")
            with_pidfd = os.pidfd_open(pid)
            try:
                if service_pid(service) != pid:
                    raise RuntimeError("Service PID changed before the fault")
                signal.pidfd_send_signal(with_pidfd, signal.SIGKILL)
            finally:
                os.close(with_pidfd)
        else:
            command("systemctl", "--no-block", "restart", service)
        return {"service": service, "old_pid": pid}
    if name == "kill-vmm":
        live = resources(storage, service_pid(SERVICES[0]))["cgroups"]
        instances = (node_diagnostics() or {}).get("instances", [])
        eligible = [(item["sandbox_id"], item["instance_id"], p["pid"])
                    for item in instances if not item["internal"] and item["sandbox_id"] in args.sandbox
                    for p in live.get(item["instance_id"], [])]
        if not eligible:
            raise ValueError("No acknowledged benchmark VMM was available")
        id, instance, pid = random.choice(eligible)
        fd = os.pidfd_open(pid)
        try:
            group = (read(f"/proc/{pid}/cgroup") or "").splitlines()
            if read(f"/proc/{pid}/comm") != "firecracker\n" or f"0::/paperplanes-vms/{instance}" not in group:
                raise RuntimeError("Selected VMM left its sandbox cgroup")
            signal.pidfd_send_signal(fd, signal.SIGKILL)
        finally:
            os.close(fd)
        return {"victim": id, "instance_id": instance, "pid": pid}
    if name == "reboot":
        command("systemd-run", "--on-active=2s", "systemctl", "reboot")
        return {"old_boot_id": BOOT_ID.read_text().strip()}
    if name in ("full-sandboxes", "full-state"):
        return fill_disk(storage if name == "full-sandboxes" else STATE, args.hold)
    separate_mount(STATE)
    command("mount", "-o", "remount,ro", str(STATE))
    try:
        started = time.time_ns() // 1_000_000
        if not os.statvfs(STATE).f_flag & os.ST_RDONLY:
            raise RuntimeError("State filesystem writable after read-only remount")
        time.sleep(args.hold)
        return {"active_from_ms": started, "active_to_ms": time.time_ns() // 1_000_000,
                "read_only": True}
    finally:
        command("mount", "-o", "remount,rw", str(STATE))


def interrupted(signum, _frame):
    raise SystemExit(128 + signum)


def main():
    signal.signal(signal.SIGTERM, interrupted)
    if hasattr(signal, "SIGHUP"):
        signal.signal(signal.SIGHUP, interrupted)

    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    sub.add_parser("metadata")
    sub.add_parser("sample").add_argument("--check", action="store_true")
    fault = sub.add_parser("fault")
    fault.add_argument("name", choices=FAULTS)
    fault.add_argument("--hold", type=int, default=20, choices=range(5, 121), metavar="5..120")
    fault.add_argument("--sandbox", action="append", default=[])
    args = parser.parse_args()
    if os.geteuid() != 0:
        parser.error("Run the collector as root on the dedicated benchmark host")
    storage = storage_path()
    if args.action == "metadata":
        result = {"host": command("hostname"), "kernel": command("uname", "-r"),
                  "services": {name: config_for(name) for name in SERVICES},
                  "profile": json.loads(PROFILE.read_text()),
                  "mount": command("findmnt", "-n", "-o", "SOURCE,FSTYPE,OPTIONS", "-T", str(storage))}
    elif args.action == "sample":
        result = sample(storage, args.check)
    else:
        result = inject(args, storage)
    print(json.dumps(result, separators=(",", ":")))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
        sys.exit(str(error))
