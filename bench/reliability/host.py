#!/usr/bin/env python3
"""Read the benchmark host or inject a fault into its dedicated runtime."""
import argparse
from contextlib import closing
from datetime import datetime
import errno
from hashlib import file_digest, sha256
from http.client import HTTPConnection
import json
import mmap
import os
from pathlib import Path
import random
import re
import signal
import socket
import sqlite3
import subprocess
import sys
import time
import tomllib
from urllib.parse import urlparse
from uuid import UUID

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "density"))
from host import CGROUP, SERVICES, UUID as VM_ID, command, config_for, disk_stats, ec2_placement, node_diagnostics, pressure, read, values

STATE = Path("/var/lib/paperplanes/server")
DATABASE = STATE / "runtime.sqlite3"
PROFILE = Path("/etc/paperplanes/profiles/agent.json")
BOOT_ID = Path("/proc/sys/kernel/random/boot_id")
RELEASE = Path("/var/lib/paperplanes/release")
FAULTS = ("kill-node", "kill-server", "kill-vmm", "restart-node", "restart-server",
          "reboot", "full-sandboxes", "near-full-sandboxes", "full-state", "sqlite-read-only",
          "host-memory-pressure", "clock-skew", "restart-pilot", "pilot-loss")
SYSTEMD_UNITS = Path("/etc/systemd/system")
CRASH_UNITS = ("paperplanes-node.socket", "paperplanes-node.service", "paperplanes-server.service")
CRASH_MARKER = Path("/etc/paperplanes/bench-reliability-crash")
FAULT_PROXY_LOG = Path("/var/log/nginx/paperplanes-reliability-error.log")
FAULT_LOG_LIMIT = 200
FAULT_LOG_PATTERNS = {name: re.compile(pattern, re.IGNORECASE) for name, pattern in (
    ("sqlite-io-error", r"SQLITE_IOERR|disk I/O error"),
    ("storage-unavailable", r"storage_unavailable|state storage (?:is )?unavailable"),
    ("filesystem-read-only", r"read.only file ?system|remounting filesystem read-only"),
    ("filesystem-journal-aborted", r"aborting journal|detected aborted journal|journal has aborted"),
    ("block-io-error", r"\b(?:I/O error|Buffer I/O error|blk_update_request|lost async page write)\b"),
    ("upstream-connection-refused", r"connection refused.*upstream"),
    ("upstream-timeout", r"upstream timed out|upstream.*connection timed out"),
    ("upstream-connection-closed", r"upstream prematurely closed connection|connection reset by peer.*upstream"),
    ("service-stopped", r"^(?:Stopped|Stopping|Deactivated successfully)\b"),
    ("service-started", r"^(?:Started|Starting)\b"),
)}


def diagnostic_entry(at_ms, message):
    # The message may contain credentials or network identifiers. Keep the
    # recognized diagnostic and an identity for the original, never its text.
    kind = next((name for name, pattern in FAULT_LOG_PATTERNS.items() if pattern.search(message)), "other")
    return {"at_ms": at_ms, "kind": kind, "message_sha256": sha256(message.encode("utf-8", "replace")).hexdigest()}


def journal_diagnostics(since, until, *filters):
    try:
        result = subprocess.run(["journalctl", "--no-pager", "--quiet", "--output=json", "--output-fields=MESSAGE",
                                 f"--since=@{since / 1000:.3f}", f"--until=@{until / 1000:.3f}",
                                 f"--lines={FAULT_LOG_LIMIT}", *filters],
                                capture_output=True, text=True, errors="replace", timeout=4, check=True)
    except (OSError, subprocess.SubprocessError):
        return {"available": False, "entries": []}
    entries = []
    for line in result.stdout.splitlines():
        try:
            row = json.loads(line)
            at_ms = int(row["__REALTIME_TIMESTAMP"]) // 1000
        except (KeyError, TypeError, ValueError):
            continue
        message = row.get("MESSAGE")
        if isinstance(message, str) and since <= at_ms <= until:
            entries.append(diagnostic_entry(at_ms, message))
    return {"available": True, "entries": entries[-FAULT_LOG_LIMIT:]}


def proxy_diagnostics(since, until, log):
    available = False
    entries = []
    for path in (log.with_suffix(log.suffix + ".1"), log):
        try:
            with path.open("rb") as source:
                start = max(0, source.seek(0, os.SEEK_END) - 512 * 1024)
                source.seek(start)
                if start:
                    source.readline()
                raw = source.read(512 * 1024)
        except OSError:
            continue
        available = True
        for line in raw.decode("utf-8", "replace").splitlines():
            try:
                at_ms = int(datetime.strptime(line[:19], "%Y/%m/%d %H:%M:%S").timestamp() * 1000)
            except ValueError:
                continue
            # nginx's error log truncates timestamps to seconds.
            if at_ms <= until and at_ms + 999 >= since:
                entries.append(diagnostic_entry(at_ms, line[20:]))
    return {"available": available, "entries": sorted(entries, key=lambda row: row["at_ms"])[-FAULT_LOG_LIMIT:]}


def fault_diagnostics(since, until):
    if since < 0 or not 0 < until - since <= 3_600_000:
        raise ValueError("Fault diagnostics require a window up to one hour")
    return {"sources": [
        *({"source": name, **journal_diagnostics(since, until, "-u", name + ".service")}
          for name in ("paperplanes-server", "paperplanes-node", "pilot")),
        {"source": "kernel", **journal_diagnostics(since, until, "_TRANSPORT=kernel")},
        {"source": "proxy", **proxy_diagnostics(since, until, FAULT_PROXY_LOG)},
    ]}


def crash_dropin(unit):
    return SYSTEMD_UNITS / f"{unit}.d" / "90-bench-reliability-crash.conf"


def clear_crash_guard(paths):
    for path in paths:
        path.unlink(missing_ok=True)
    if paths:
        command("systemctl", "daemon-reload")
        command("systemctl", "--no-block", "start", *CRASH_UNITS)
    CRASH_MARKER.unlink(missing_ok=True)


def restore_crash(run_id):
    if not CRASH_MARKER.exists() or CRASH_MARKER.read_text() != run_id:
        raise RuntimeError("No crash guard belongs to this run")
    clear_crash_guard([crash_dropin(unit) for unit in CRASH_UNITS])
    return {"restored": True}


def arm_crash(run_id):
    rows = sql_inventory().get("active")
    if not rows or any(row["labels"].get("bench.reliability.run") != run_id or
                       "ppr.ignore" in row["labels"] for row in rows.values()):
        raise RuntimeError("Crash requires a fleet owned entirely by this reliability run")
    paths = [crash_dropin(unit) for unit in CRASH_UNITS]
    if any(path.exists() for path in paths):
        raise RuntimeError("Crash drop-ins already exist")
    boot = BOOT_ID.read_text().strip()
    marker = CRASH_MARKER.open("x")
    created = []
    try:
        with marker:
            marker.write(run_id)
        for path in paths:
            path.parent.mkdir(exist_ok=True)
            with path.open("x") as dropin:
                created.append(path)
                dropin.write(f"[Unit]\nConditionPathExists=!{CRASH_MARKER}\n")
        command("systemctl", "daemon-reload")
        for path in [CRASH_MARKER, CRASH_MARKER.parent, *paths,
                     *(path.parent for path in paths), SYSTEMD_UNITS]:
            fd = os.open(path, os.O_RDONLY)
            try:
                os.fsync(fd)
            finally:
                os.close(fd)
        # The delay lets SSH return the old boot ID before the reset. Existing
        # runtime units stay active and only the crash guard is flushed to disk.
        reset_at = time.time_ns() // 1_000_000 + 3000
        command("systemd-run", "--on-active=3s", "/bin/sh", "-c", "echo b > /proc/sysrq-trigger")
        return {"old_boot_id": boot, "reset_scheduled_unix_ms": reset_at}
    except BaseException as error:
        try:
            clear_crash_guard(created)
        except (OSError, RuntimeError, subprocess.SubprocessError) as cleanup:
            raise RuntimeError(f"{error}; crash guard rollback failed: {cleanup}") from error
        raise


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


def executable_file_id(binary):
    stat = os.fstat(binary.fileno())
    # The kernel's block-device number can change when the same disk reboots.
    fields = (stat.st_ino, stat.st_size, stat.st_mtime_ns, stat.st_ctime_ns)
    return sha256(repr(fields).encode()).hexdigest()


def runtime_process(pid):
    with Path(f"/proc/{pid}/exe").open("rb") as binary:
        file_id = executable_file_id(binary)
        digest = file_digest(binary, "sha256").hexdigest()
        fd = binary.fileno()
        argv = ["/usr/bin/setpriv", "--no-new-privs", "--", f"/proc/self/fd/{fd}", "version"]
        kwargs = dict(pass_fds=(fd,), user="nobody", group="nogroup", extra_groups=[], cwd="/", env={},
                      capture_output=True, text=True, timeout=5)
        reply = subprocess.run([*argv, "--upgrade-compat"], **kwargs)
        if reply.returncode == 0:
            compat = json.loads(reply.stdout)
            if not isinstance(compat, dict) or {"pid", "file_id", "binary_sha256"} & compat.keys():
                raise RuntimeError("Runtime compatibility output cannot supply measured identity fields")
            if type(compat.get("state_schema")) is not int or compat["state_schema"] < 1:
                raise RuntimeError("Invalid runtime state schema")
        elif "unexpected argument '--upgrade-compat'" in reply.stderr:
            # Older binaries printed the protocol in the plain version command.
            version = subprocess.run(argv, **kwargs, check=True).stdout.strip()
            match = re.fullmatch(r"paperplanes [^ ]+ \(runtime API [^,]+, node protocol ([^)]+)\)", version)
            if not match or match[1].startswith("v2-reattach-"):
                raise RuntimeError("Invalid legacy runtime protocol")
            compat = {"node_protocol": match[1]}
        else:
            reply.check_returncode()
        if not re.fullmatch(r"[0-9A-Za-z.-]{1,64}", compat.get("node_protocol", "")):
            raise RuntimeError("Invalid runtime node protocol")
        if file_id != executable_file_id(binary):
            raise RuntimeError("Runtime executable changed during observation")
        return {"pid": pid, "file_id": file_id, "binary_sha256": digest,
                "node_protocol": compat["node_protocol"], **({"state_schema": compat["state_schema"]}
                                                           if "state_schema" in compat else {})}


def runtime_build():
    release = (read(RELEASE) or "source").strip()
    pids = {name: service_pid(name) for name in SERVICES}
    if not all(pids.values()):
        raise RuntimeError("Both runtime services must be running to observe their build")
    services = {name: runtime_process(pid) for name, pid in pids.items()}
    if any(service_pid(name) != pid for name, pid in pids.items()) or release != (read(RELEASE) or "source").strip():
        raise RuntimeError("Runtime changed during build observation")
    return {"version": release, "services": services}


def vmm_process(pid):
    observed = process(pid)
    stat = read(f"/proc/{pid}/stat")
    if stat:
        comm, fields = stat.rsplit(") ", 1)
        if comm.endswith("(firecracker"):
            observed["start_ticks"] = int(fields.split()[19])
    return observed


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
        groups[group.name] = [vmm_process(pid) for pid in pids
                              if read(f"/proc/{pid}/comm") == "firecracker\n"]
    mounts = set()
    jail_root = str(storage / "jails") + "/"
    for character in (chr(92), " ", chr(9), chr(10)):
        jail_root = jail_root.replace(character, chr(92) + f"{ord(character):03o}")
    vmm_instances = {process["pid"]: instance for instance, group in groups.items() for process in group}
    for pid in {1, node, *vmm_instances} - {0}:
        for line in (read(f"/proc/{pid}/mountinfo") or "").splitlines():
            fields = line.split()
            # Include both a jailer's private mount namespace and host-visible bindings.
            paths = fields[3:5]
            instances = {field.split(jail_root, 1)[1].split("/", 1)[0] for field in paths if jail_root in field}
            if pid in vmm_instances and fields[4] == "/":
                instances.add(vmm_instances[pid])
            for instance in instances:
                mounts.add((pid, instance, *paths))
    netns = sorted(p.name for p in Path("/run/netns").glob("pp-*"))
    host_veths = sorted(p.name for p in Path("/sys/class/net").glob("ppv*"))
    return {"jails": jails, "cgroups": groups, "netns": netns,
            "host_veths": host_veths, "mounts": [
                {"pid": pid, "instance_id": instance if VM_ID.fullmatch(instance) else None,
                 "root": root, "mount_point": mount_point}
                for pid, instance, root, mount_point in sorted(mounts)
            ]}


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


def state_mount():
    result = subprocess.run([
        "findmnt", "--kernel", "--json", "--mountpoint", str(STATE),
        "--output", "SOURCE,UUID,FSTYPE,OPTIONS",
    ], capture_output=True, text=True, timeout=3)
    if result.returncode == 1:
        return None
    result.check_returncode()
    mounts = json.loads(result.stdout)["filesystems"]
    if len(mounts) != 1:
        return None
    mount = mounts[0]
    options = set(mount["options"].split(","))
    return {**mount, "writable": "rw" in options and not {"ro", "emergency_ro"} & options}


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
    services = {name: process(pid) if pid else None for name, pid in pids.items()}
    for name, pid in pids.items():
        if pid:
            try:
                with Path(f"/proc/{pid}/exe").open("rb") as binary:
                    services[name]["file_id"] = executable_file_id(binary)
            except (FileNotFoundError, ProcessLookupError):
                pass  # The next sample will observe the replacement generation.
    if services[SERVICES[0]]:
        services[SERVICES[0]]["ready"] = diagnostics is not None and "file_id" in services[SERVICES[0]]
    if services[SERVICES[1]]:
        services[SERVICES[1]]["ready"] = services[SERVICES[1]]["fds"] is not None and "file_id" in services[SERVICES[1]]
    try:
        pilot = service_pid("pilot.service")
    except subprocess.SubprocessError:
        pilot = 0
    if pilot:
        services["pilot"] = {**process(pilot), "ready": pilot_connected()}
    return {
        "unix_ms": time.time_ns() // 1_000_000,
        "boot_id": BOOT_ID.read_text().strip(),
        "services": services,
        "psi_us": {name: pressure(f"/proc/pressure/{name}") for name in ("cpu", "memory", "io")},
        "memory_kib": values("/proc/meminfo", {"MemTotal", "MemAvailable", "SwapFree"}),
        "oom_kills": values("/proc/vmstat", {"oom_kill"}),
        "file_nr": (read("/proc/sys/fs/file-nr") or "").split(),
        "conntrack": {name: read(f"/proc/sys/net/netfilter/nf_conntrack_{name}") for name in ("count", "max")},
        "sandbox_fs": filesystem(storage),
        "state_fs": filesystem(STATE),
        "state_mount": state_mount(),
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


def unix_ms():
    return time.time_ns() // 1_000_000


def read_marker(sandbox_id, token_file):
    guest_path = "/root/.paperplanes-reliability-marker"
    evidence = {"sandbox_id": sandbox_id}
    with closing(HTTPConnection("127.0.0.1", 8080, timeout=6)) as connection:
        connection.request("POST", f"/v0/sandboxes/{sandbox_id}/exec",
                           body=json.dumps({"argv": ["sha256sum", guest_path], "timeout_ms": 4000}),
                           headers={"Content-Type": "application/json",
                                    "Authorization": "Bearer " + token_file.read_text().strip()})
        with connection.getresponse() as response:
            evidence["status"] = response.status
            if response.status != 200:
                return evidence
            body = json.load(response)
            return {**evidence, "exit_code": body.get("exit_code"),
                    "sha256": body["stdout"].split()[0] if body.get("stdout") else None}


def allocate_until_full(fd, path):
    stat = os.statvfs(path)
    block = stat.f_frsize
    # Root can allocate ext4's reserved blocks. Back off for filesystem
    # metadata and concurrent writes until a single block fails.
    blocks = max(stat.f_bfree, 1)
    size = os.fstat(fd).st_size
    while True:
        try:
            os.posix_fallocate(fd, size, blocks * block)
        except OSError as error:
            if error.errno != errno.ENOSPC:
                raise
            if blocks == 1:
                return os.statvfs(path)
            blocks //= 2
        else:
            size += blocks * block
            blocks = max(os.statvfs(path).f_bfree, 1)


def hold_near_full(fd, path, seconds, leave_bytes, reserve):
    samples = []
    top_ups = []

    def observe():
        stat = os.statvfs(path)
        available = stat.f_bavail * stat.f_frsize
        samples.append({"time_ms": unix_ms(), "available_bytes": available})
        return available

    first = 0
    maximum = observe()
    end = time.monotonic() + seconds
    deadline = end + 30
    slack = 1024 * 1024
    while time.monotonic() < min(end, deadline):
        time.sleep(min(0.25, max(0, min(end, deadline) - time.monotonic())))
        available = observe()
        maximum = max(maximum, available)
        if available > leave_bytes + slack:
            before_sample = len(samples) - 1
            amount = available - leave_bytes
            os.posix_fallocate(fd, os.fstat(fd).st_size, amount)
            remaining = observe()
            top_ups.append({"before_sample": before_sample, "before_bytes": available,
                            "allocated_bytes": amount, "after_bytes": remaining})
            maximum = max(maximum, remaining)
            if maximum >= reserve:
                # Keep the breach in evidence and measure a fresh contiguous hold.
                first = len(samples) - 1
                maximum = remaining
                end = time.monotonic() + seconds

    initial = samples[first]["available_bytes"]
    return {"active_from_ms": samples[first]["time_ms"], "active_to_ms": samples[-1]["time_ms"],
            "available_bytes": initial, "max_available_bytes": maximum, "reserve_bytes": reserve,
            "near_full_samples": samples, "near_full_start_sample": first, "top_ups": top_ups,
            "nearly_full": time.monotonic() >= end and 0 < initial <= leave_bytes and maximum < reserve}


def fill_disk(path, seconds, leave_bytes=0):
    separate_mount(path)
    mount = command("findmnt", "-n", "-o", "SOURCE,FSTYPE", "--mountpoint", str(path))
    if path == STATE and mount.split()[-1] != "ext4":
        raise RuntimeError("The dedicated state filesystem must be ext4")
    reserve = (int(config_for("paperplanes-node")["flags"]["--disk-reserve-mib"]) * 1024 * 1024
               if leave_bytes else 0)
    filler = path / ".pp-reliability-fill"
    fd = os.open(filler, os.O_CREAT | os.O_EXCL | os.O_RDWR, 0o600)
    try:
        if leave_bytes:
            stat = os.statvfs(path)
            free = stat.f_bavail * stat.f_frsize
            if free <= leave_bytes:
                raise RuntimeError("The sandbox volume was already nearly full")
            os.posix_fallocate(fd, 0, free - leave_bytes)
            return {**hold_near_full(fd, path, seconds, leave_bytes, reserve), "mount": mount}
        full = allocate_until_full(fd, path)
        started = unix_ms()
        end = time.monotonic() + seconds
        probes = 1
        refills = 0
        while time.monotonic() < end:
            time.sleep(min(0.25, max(0, end - time.monotonic())))
            try:
                os.posix_fallocate(fd, os.fstat(fd).st_size, full.f_frsize)
            except OSError as error:
                if error.errno != errno.ENOSPC:
                    raise
                probes += 1
            else:
                refills += 1
                full = allocate_until_full(fd, path)
                started = unix_ms()
                probes = 1
        final = os.statvfs(path)
        ended = unix_ms()
        return {"active_from_ms": started, "active_to_ms": ended,
                "mount": mount, "block_size": full.f_frsize,
                "initial_free_blocks": full.f_bfree, "initial_available_blocks": full.f_bavail,
                "final_free_blocks": final.f_bfree, "final_available_blocks": final.f_bavail,
                "enospc_probes": probes, "allocation_recoveries_during_hold": refills,
                "enospc": probes > 1 and ended - started >= min(5000, seconds * 1000)}
    finally:
        os.close(fd)
        filler.unlink()


def host_memory_pressure(seconds):
    mib = 1024 * 1024
    chunk = 32 * mib
    available = lambda: values("/proc/meminfo", {"MemAvailable"})["MemAvailable"] * 1024
    oom = lambda: values("/proc/vmstat", {"oom_kill"})["oom_kill"]
    reserve = int(config_for("paperplanes-node")["flags"]["--memory-reserve-mib"]) * mib
    target = min(4 * 1024 * mib, reserve - 128 * mib)
    before = available()
    if target < 1536 * mib or before < target + 512 * mib or before > 64 * 1024 * mib:
        raise RuntimeError("Host cannot be pressured inside the benchmark memory bounds")
    maximum_chunks = (values("/proc/meminfo", {"MemTotal"})["MemTotal"] * 1024 - target) // chunk
    oom_before = oom()
    allocations = []
    samples = []
    adjustments = []
    slack = 64 * mib
    safety_floor = 768 * mib

    def tune(current):
        initial = len(allocations)
        if current > target + slack:
            while current > target and len(allocations) < maximum_chunks:
                pages = mmap.mmap(-1, chunk)
                allocations.append(pages)
                pages[::4096] = b"\x01" * (chunk // 4096)
                current = available()
        elif current < target - slack:
            while allocations and current < target:
                allocations.pop().close()
                current = available()
        return (len(allocations) - initial) * chunk

    def observe():
        current = available()
        samples.append({"time_ms": unix_ms(), "available_bytes": current, "oom_kills": oom()})
        return current

    try:
        initial_allocated = tune(before)
        first = 0
        highest_available = observe()
        safety_breached = highest_available < safety_floor
        end = time.monotonic() + seconds
        deadline = end + 30
        memory_psi_before = pressure("/proc/pressure/memory")
        while not safety_breached and samples[-1]["oom_kills"] == oom_before and time.monotonic() < min(end, deadline):
            time.sleep(min(0.25, max(0, min(end, deadline) - time.monotonic())))
            current = observe()
            before_sample = len(samples) - 1
            safety_breached = current < safety_floor
            if safety_breached or samples[-1]["oom_kills"] != oom_before:
                break
            change = tune(current)
            remaining = current
            if change:
                remaining = observe()
                safety_breached |= remaining < safety_floor
                adjustments.append({"before_sample": before_sample, "action": "top-up" if change > 0 else "release",
                                    "bytes": abs(change), "before_bytes": current, "after_bytes": remaining})
            if highest_available >= reserve or current >= reserve:
                first = len(samples) - 1
                highest_available = remaining
                end = time.monotonic() + seconds
            else:
                highest_available = max(highest_available, current, remaining)
        oom_delta = oom() - oom_before
        return {"active_from_ms": samples[first]["time_ms"], "active_to_ms": samples[-1]["time_ms"],
                "allocated_bytes": len(allocations) * chunk, "initial_allocated_bytes": initial_allocated,
                "target_bytes": target,
                "before_available_bytes": before, "min_available_bytes": min(row["available_bytes"] for row in samples),
                "max_available_bytes": highest_available, "reserve_bytes": reserve,
                "pressure_observed": not safety_breached and oom_delta == 0 and time.monotonic() >= end and
                0 < highest_available < reserve,
                "host_oom_kill_delta": oom_delta, "memory_oom_kills_before": oom_before,
                "memory_samples": samples, "memory_start_sample": first, "memory_adjustments": adjustments,
                "memory_psi_before": memory_psi_before, "memory_psi_after": pressure("/proc/pressure/memory")}
    finally:
        for pages in allocations:
            pages.close()


def clock_skew(seconds):
    sync_services = [unit for unit in ("systemd-timesyncd", "chrony", "chronyd")
                     if subprocess.run(["systemctl", "is-active", "--quiet", unit]).returncode == 0]
    active = []
    observed = None
    try:
        for unit in sync_services:
            command("systemctl", "stop", unit)
            active.append(unit)
        baseline = time.time()
        reference = time.monotonic()
        reference_time = lambda: baseline + time.monotonic() - reference
        time.clock_settime(time.CLOCK_REALTIME, baseline + 120)
        started = round(reference_time() * 1000)
        time.sleep(seconds)
        observed = round((time.time() - reference_time()) * 1000)
    finally:
        try:
            if "reference" in locals():
                time.clock_settime(time.CLOCK_REALTIME, reference_time())
        finally:
            for unit in active:
                command("systemctl", "start", unit)
    return {"active_from_ms": started, "active_to_ms": unix_ms(), "observed_offset_ms": observed,
            "restored_offset_ms": round((time.time() - reference_time()) * 1000)}


def pilot_connected():
    try:
        with socket.socket(socket.AF_UNIX) as connection:
            connection.settimeout(2)
            connection.connect("/run/pilot/admin.sock")
            connection.sendall(b"status\n")
            connection.shutdown(socket.SHUT_WR)
            with connection.makefile("rb") as status:
                return status.read(1024).splitlines()[2] == b"true"
    except (OSError, IndexError):
        return False


def pilot_build():
    pid = service_pid("pilot.service")
    if not pid:
        raise RuntimeError("Pilot must be running to observe its build")
    with Path(f"/proc/{pid}/exe").open("rb") as binary:
        digest = file_digest(binary, "sha256").hexdigest()
        fd = binary.fileno()
        version = subprocess.run(["/usr/bin/setpriv", "--no-new-privs", "--", f"/proc/self/fd/{fd}", "version"],
                                 pass_fds=(fd,),
                                 user="pilot", group="pilot", extra_groups=[], cwd="/", env={},
                                 capture_output=True, text=True, timeout=5, check=True).stdout.strip()
    match = re.fullmatch(r"pilot (\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)", version)
    if not match:
        raise RuntimeError("Unexpected version from the running Pilot executable")
    return {"version": "v" + match[1], "binary_sha256": digest}


def wait_pilot(connected, seconds):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if pilot_connected() is connected:
            return True
        time.sleep(0.25)
    return False


def pilot_fault(name, seconds):
    if not pilot_connected():
        raise RuntimeError("Pilot must be connected before fault injection")
    old_pid = service_pid("pilot.service")
    if name == "restart-pilot":
        try:
            command("systemctl", "stop", "pilot.service")
            disconnected = not pilot_connected()
            start = unix_ms()
            time.sleep(seconds)
            end = unix_ms()
        finally:
            command("systemctl", "start", "pilot.service")
    else:
        # Scope this to the installed Pilot's UID and its configured gateway IPs.
        config = tomllib.loads(Path("/etc/pilot/pilot.toml").read_text())
        gateway = urlparse(config["console"]["url"])
        if gateway.scheme != "wss" or gateway.hostname != "pilot.paperplanes.sh":
            raise RuntimeError("Expected a TLS connection to the Pilot gateway hostname")
        port = gateway.port or 443
        uid = int(command("id", "-u", "pilot"))
        addresses = {("ip6" if family == socket.AF_INET6 else "ip", address[0])
                     for family, _, _, _, address in socket.getaddrinfo(gateway.hostname, port, type=socket.SOCK_STREAM)}
        if not addresses:
            raise RuntimeError("No gateway IPs resolved")
        table = f"pp_rel_{os.getpid()}"
        rules = [f"create table inet {table}",
                 f"add chain inet {table} output {{ type filter hook output priority -10; policy accept; }}"]
        rules += [f"add rule inet {table} output meta skuid {uid} {family} daddr {address} tcp dport {port} reject with tcp reset"
                  for family, address in sorted(addresses)]
        subprocess.run(["nft", "-f", "-"], input="\n".join(rules) + "\n", text=True, timeout=10, check=True)
        try:
            disconnected = wait_pilot(False, 35)
            start = unix_ms()
            deadline = time.monotonic() + seconds
            while time.monotonic() < deadline:
                if pilot_connected():
                    disconnected = False
                time.sleep(0.25)
            end = unix_ms()
            disconnected = disconnected and not pilot_connected()
        finally:
            command("nft", "delete", "table", "inet", table)
    return {"active_from_ms": start, "active_to_ms": end, "control_plane_disconnected": disconnected,
            "control_plane_reconnected": wait_pilot(True, 30), "old_pid": old_pid,
            "new_pid": service_pid("pilot.service")}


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
        boot = BOOT_ID.read_text().strip()
        reset_at = time.time_ns() // 1_000_000 + 2000
        command("systemd-run", "--on-active=2s", "systemctl", "reboot")
        return {"old_boot_id": boot, "reset_scheduled_unix_ms": reset_at}
    if name in ("full-sandboxes", "full-state"):
        return fill_disk(storage if name == "full-sandboxes" else STATE, args.hold)
    if name == "near-full-sandboxes":
        return fill_disk(storage, args.hold, leave_bytes=64 * 1024 * 1024)
    if name == "host-memory-pressure":
        return host_memory_pressure(args.hold)
    if name == "clock-skew":
        return clock_skew(args.hold)
    if name in ("restart-pilot", "pilot-loss"):
        return pilot_fault(name, args.hold)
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
    sub.add_parser("ec2-placement")
    sub.add_parser("pilot-build")
    sub.add_parser("runtime-build")
    sub.add_parser("sample").add_argument("--check", action="store_true")
    sub.add_parser("generation").add_argument("service", choices=(*SERVICES, "pilot"))
    for action in ("crash-arm", "crash-restore"):
        sub.add_parser(action).add_argument("run_id", type=lambda value: str(UUID(value)))
    sub.add_parser("boot-id")
    sub.add_parser("package-status")
    diagnostics = sub.add_parser("fault-diagnostics")
    diagnostics.add_argument("since", type=int)
    diagnostics.add_argument("until", type=int)
    marker = sub.add_parser("marker")
    marker.add_argument("sandbox_id", type=lambda value: str(UUID(value)))
    marker.add_argument("token_file", type=Path)
    fault = sub.add_parser("fault")
    fault.add_argument("name", choices=FAULTS)
    fault.add_argument("--hold", type=int, default=20, choices=range(5, 121), metavar="5..120")
    fault.add_argument("--sandbox", action="append", default=[])
    args = parser.parse_args()
    if os.geteuid() != 0:
        parser.error("Run the collector as root on the dedicated benchmark host")
    if args.action == "package-status":
        result = json.loads(command("bash", str(Path(__file__).with_name("packages.sh")), "status"))
    elif args.action == "fault-diagnostics":
        result = fault_diagnostics(args.since, args.until)
    elif args.action == "marker":
        result = read_marker(args.sandbox_id, args.token_file)
    elif args.action in ("crash-arm", "crash-restore", "boot-id"):
        if args.action == "boot-id":
            result = {"boot_id": BOOT_ID.read_text().strip()}
        else:
            result = arm_crash(args.run_id) if args.action == "crash-arm" else restore_crash(args.run_id)
    elif args.action == "pilot-build":
        result = pilot_build()
    elif args.action == "runtime-build":
        result = runtime_build()
    elif args.action == "ec2-placement":
        result = ec2_placement()
    elif args.action == "metadata":
        storage = storage_path()
        try:
            pilot_pid = service_pid("pilot.service")
        except subprocess.SubprocessError:
            pilot_pid = 0
        pilot_digest = None
        if pilot_pid:
            with Path(f"/proc/{pilot_pid}/exe").open("rb") as binary:
                pilot_digest = file_digest(binary, "sha256").hexdigest()
        result = {"host": command("hostname"), "kernel": command("uname", "-r"),
                  "helper_sha256": sha256(Path(__file__).read_bytes()).hexdigest(), "pilot_sha256": pilot_digest,
                  "services": {name: config_for(name) for name in SERVICES},
                  "profile": json.loads(PROFILE.read_text()),
                  "mount": command("findmnt", "-n", "-o", "SOURCE,FSTYPE,OPTIONS", "-T", str(storage))}
    elif args.action == "sample":
        result = sample(storage_path(), args.check)
    elif args.action == "generation":
        pid = service_pid("pilot.service" if args.service == "pilot" else args.service)
        result = {"pid": pid, "unix_ms": time.time_ns() // 1_000_000}
    else:
        result = {"applied": True, **inject(args, storage_path())}
    print(json.dumps(result, separators=(",", ":")))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
        sys.exit(str(error))
