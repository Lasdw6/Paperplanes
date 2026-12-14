#!/usr/bin/env python3
"""Stream Linux host samples over the runner's SSH session. Read-only."""
import argparse
from contextlib import closing
import errno
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import select
import socket
import sqlite3
import struct
import subprocess
import sys
import time

CGROUP = Path("/sys/fs/cgroup/paperplanes-vms")
SERVICES = ("paperplanes-node", "paperplanes-server")
UUID = re.compile(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}")
MIB = 1024 * 1024


def read(path):
    path = Path(path)
    try:
        return path.read_text()
    except (FileNotFoundError, ProcessLookupError, PermissionError):
        return None
    except OSError as error:
        parts = path.parts
        # An exiting task can lose its mount namespace between open and read.
        if (error.errno == errno.EINVAL and len(parts) > 3 and parts[:2] == ("/", "proc")
                and re.fullmatch(r"[0-9]+", parts[2]) and ".." not in parts):
            return None
        raise


def command(*args):
    return subprocess.check_output(args, text=True, timeout=10).strip()


def ec2_placement():
    def request(method, path, headers):
        with closing(http.client.HTTPConnection("169.254.169.254", timeout=2)) as connection:
            connection.request(method, "/latest/" + path, headers=headers)
            response = connection.getresponse()
            if response.status != 200:
                raise RuntimeError("EC2 instance metadata request failed")
            return response.read(8192).decode().strip()

    token = request("PUT", "api/token", {"X-aws-ec2-metadata-token-ttl-seconds": "60"})
    headers = {"X-aws-ec2-metadata-token": token}
    identity = json.loads(request("GET", "dynamic/instance-identity/document", headers))
    mac = request("GET", "meta-data/mac", headers)
    if not re.fullmatch(r"[0-9a-f]{2}(?::[0-9a-f]{2}){5}", mac):
        raise RuntimeError("Invalid EC2 primary network interface")
    vpc = request("GET", f"meta-data/network/interfaces/macs/{mac}/vpc-id", headers)
    return {"instance_id": identity["instanceId"], "region": identity["region"],
            "availability_zone": identity["availabilityZone"], "private_ip": identity["privateIp"],
            "vpc_id": vpc}


def tcp_rtt(host, port, source):
    # Linux tcp_info stores the smoothed RTT in microseconds after the fixed 68-byte prefix.
    layout = struct.Struct("=68xI")
    socket.inet_pton(socket.AF_INET, host)
    socket.inet_pton(socket.AF_INET, source)
    samples = []
    for _ in range(20):
        with closing(socket.socket(socket.AF_INET, socket.SOCK_STREAM)) as connection:
            connection.settimeout(2)
            connection.bind((source, 0))
            connection.connect((host, port))
            if connection.getsockname()[0] != source or connection.getpeername() != (host, port):
                raise RuntimeError("Unexpected TCP endpoints")
            info = connection.getsockopt(socket.IPPROTO_TCP, socket.TCP_INFO, layout.size)
            rtt_us, = layout.unpack(info)
            samples.append(rtt_us / 1000)
    return samples


class NodeConnection(http.client.HTTPConnection):
    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(self.timeout)
        self.sock.connect("/run/paperplanes-node.sock")
        peer = self.sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize("3i"))
        if struct.unpack("3i", peer)[1] != 0:
            raise OSError("Paperplanes node socket must be owned by root")


def node_diagnostics():
    connection = NodeConnection("localhost", timeout=1.5)
    try:
        token = Path("/etc/paperplanes/node.token").read_text().strip()
        connection.request("POST", "/node", json.dumps({
            "node_protocol_version": "v2", "message": {"operation": "diagnostics"},
        }), {"Authorization": "Bearer " + token, "Content-Type": "application/json"})
        reply = connection.getresponse()
        if reply.status != 200:
            return None
        data = json.loads(reply.read())["message"]
        return data["value"] if data["result"] == "diagnostics" else None
    except (OSError, ValueError, http.client.HTTPException):
        return None
    finally:
        connection.close()


def values(path, keys):
    content = read(path)
    if content is None:
        return None
    result = {}
    for line in content.splitlines():
        name, *fields = line.split()
        name = name.rstrip(":")
        if name in keys:
            result[name] = int(fields[0])
    return result


def pressure(path):
    content = read(path)
    if content is None:
        return None
    return {line[0]: int(line[-1].split("=")[1])
            for line in (row.split() for row in content.splitlines())}


def counters(group):
    return {
        "cpu": values(group / "cpu.stat",
                      {"usage_usec", "user_usec", "system_usec", "nr_periods",
                       "nr_throttled", "throttled_usec"}),
        "cpu_max": read(group / "cpu.max"),
        "mem_events": values(group / "memory.events", {"high", "max", "oom", "oom_kill"}),
        "mem_current": int(read(group / "memory.current") or 0),
        "mem_stat": values(group / "memory.stat",
                           {"anon", "file", "kernel", "file_dirty", "file_writeback",
                            "pgfault", "pgmajfault", "pgscan_direct"}),
        "io": read(group / "io.stat"),
        "io_max": read(group / "io.max"),
        "io_psi_us": pressure(group / "io.pressure"),
    }


def firecracker_request(storage, name, path):
    for record in (storage / "jails").glob(f"*/{name}/vm.json"):
        try:
            jail = Path(json.loads(record.read_text())["root"])
            with socket.socket(socket.AF_UNIX) as handle:
                handle.settimeout(0.25)
                handle.connect(str(jail / "api.sock"))
                handle.sendall(f"GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n".encode("ascii"))
                response = http.client.HTTPResponse(handle)
                response.begin()
                if response.status == 200:
                    return json.load(response)
        except (OSError, ValueError, KeyError, http.client.HTTPException):
            continue
    return None


def drive_launch_credit(config):
    # Released runtimes without node diagnostics expose the configured drive
    # bucket through Firecracker. The base bucket masks small or zero grants.
    writes = [drive for drive in (config or {}).get("drives", [])
              if drive.get("drive_id") in ("rootfs", "upper") and drive.get("is_read_only") is False]
    if len(writes) != 1:
        return None
    drive = writes[0]
    bandwidth = (drive.get("rate_limiter") or {}).get("bandwidth") or {}
    size, refill = bandwidth.get("size"), bandwidth.get("refill_time")
    if not isinstance(size, int) or not isinstance(refill, int) or size <= 0 or refill < 100:
        return None
    whole_mib = size // MIB
    exact = refill > 100 and size > 4 * MIB and size % MIB == 0
    return {"source": "firecracker_vm_config", "drive_id": drive["drive_id"],
            "grant_mib": whole_mib if exact else None,
            "grant_upper_bound_mib": whole_mib, "bucket_bytes": size, "refill_ms": refill}


def configured_launch_budget(node):
    def setting(name, value):
        return int(node["flags"].get("--disk-" + name.lower().replace("_", "-"),
                   node["disk_env"].get("PP_NODE_DISK_" + name, value)))

    slots = min(setting("ACTIVE_SANDBOXES", 4), 4096)
    per_sandbox = setting("BURST_CREDIT_MIB", 3072)
    total_rate = setting("BANDWIDTH_MIB_PER_SEC", 500)
    return {"capacity_mib": slots * per_sandbox, "refill_mib_per_second": total_rate / slots,
            "default_sandbox_grant_mib": per_sandbox}


def sandboxes(storage, diagnostics):
    result = {}
    instances = {item["instance_id"]: item for item in (diagnostics or {}).get("instances", [])}
    for group in sorted(CGROUP.iterdir()):
        if not UUID.fullmatch(group.name):
            continue
        pids = (read(group / "cgroup.procs") or "").split()
        rss = []
        for pid in pids:
            record = values(f"/proc/{pid}/status", {"VmRSS", "RssAnon", "RssFile", "RssShmem"})
            if record and "VmRSS" in record:
                rss.append(record)
        if rss:
            state = (firecracker_request(storage, group.name, "/") or {}).get("state")
            instance = instances.get(group.name, {})
            result[instance.get("sandbox_id", group.name)] = {
                **counters(group),
                "state": state,
                "rss_kib": {k: sum(p.get(k, 0) for p in rss)
                            for k in ("VmRSS", "RssAnon", "RssFile", "RssShmem")},
            }
            if state == "Running" and not instance.get("internal"):
                grant = instance.get("disk_credit_mib")
                result[instance.get("sandbox_id", group.name)]["launch_credits"] = (
                    {"source": "node_diagnostics", "grant_mib": grant} if grant is not None
                    else drive_launch_credit(firecracker_request(storage, group.name, "/vm/config")))
    return result


def config_for(service):
    pid = int(command("systemctl", "show", "-p", "MainPID", "--value", service))
    if not pid:
        raise RuntimeError(f"{service} is not running")
    argv = (read(f"/proc/{pid}/cmdline") or "").rstrip("\0").split("\0")
    env = (read(f"/proc/{pid}/environ") or "").split("\0")
    flags = {}
    for i, arg in enumerate(argv):
        name, _, inline = arg.partition("=")
        if name in {"--max-sandboxes", "--sandbox-dir", "--memory-reserve-mib",
                    "--disk-reserve-mib", "--network-pool-size", "--network-setup-concurrency",
                    "--profiles-dir", "--database", "--disk-active-sandboxes",
                    "--disk-burst-credit-mib", "--disk-bandwidth-mib-per-sec"}:
            flags[name] = inline or argv[i + 1]
    with Path(f"/proc/{pid}/exe").open("rb") as binary:
        digest = hashlib.file_digest(binary, "sha256").hexdigest()
    return {"pid": pid, "flags": flags, "sha256": digest,
            "disk_env": dict(item.split("=", 1) for item in env
                             if item.startswith("PP_NODE_DISK_") and "=" in item)}


def cpu_topology():
    online = set()
    cores = set()
    for row in command("lscpu", "-p=CPU,CORE,SOCKET,ONLINE").splitlines():
        if row.startswith("#"):
            continue
        cpu, core, socket, enabled = row.split(",")
        if enabled == "Y":
            online.add(cpu)
            cores.add((socket, core))
    if not online or any("" in core for core in cores):
        raise RuntimeError("Cannot determine online physical cores with lscpu")
    return {"logical": len(online), "physical": len(cores), "lscpu": command("lscpu")}


def disk_stats(device):
    for line in Path("/proc/diskstats").read_text().splitlines():
        major, minor, _, *stats = line.split()
        if f"{major}:{minor}" == device:
            return [int(field) for field in stats]
    raise RuntimeError(f"No /proc/diskstats row for {device}")


def sample(config, storage, device):
    stat = Path("/proc/stat").read_text().splitlines()
    cpu = [int(field) for field in stat[0].split()[1:9]]
    fds = {}
    for service, data in config.items():
        process = Path(f"/proc/{data['pid']}")
        if not process.exists():
            raise RuntimeError(f"{service} exited during sampling")
        fds[service] = sum(1 for _ in (process / "fd").iterdir())
    statfs = os.statvfs(storage)
    net = {}
    for row in Path("/proc/net/dev").read_text().splitlines()[2:]:
        name, data = row.split(":")
        net[name.strip()] = [int(field) for field in data.split()]
    diagnostics = node_diagnostics()
    return {
        "node_diagnostics": diagnostics,
        "launch_credits": {"configured": configured_launch_budget(config["paperplanes-node"]),
                           "node": (diagnostics or {}).get("launch_credits")},
        "monotonic_ms": time.monotonic_ns() // 1_000_000,
        "unix_ms": time.time_ns() // 1_000_000,
        "psi_us": {key: pressure(f"/proc/pressure/{key}") for key in ("cpu", "memory", "io")},
        "cpu_ticks": cpu,
        "runnable": int(next(row.split()[1] for row in stat if row.startswith("procs_running "))),
        "memory_kib": values("/proc/meminfo", {"MemTotal", "MemAvailable", "SwapTotal", "SwapFree"}),
        "vmstat": values("/proc/vmstat", {"oom_kill", "pgscan_direct", "pswpin", "pswpout"}),
        "diskstats": disk_stats(device),
        "disk_available_bytes": statfs.f_bavail * statfs.f_frsize,
        "network": net,
        "tcp": read("/proc/net/snmp"),
        "file_nr": [int(n) for n in Path("/proc/sys/fs/file-nr").read_text().split()],
        "service_fds": fds,
        "netns": sorted(p.name for p in Path("/run/netns").glob("*")),
        "parent_cgroup": counters(CGROUP),
        "vms": sandboxes(storage, diagnostics),
    }


def emit(obj):
    print(json.dumps(obj, separators=(",", ":")), flush=True)


def journal(since):
    # Capture the shipped timing/counter targets when logging already emits them.
    # Use the same service selection and plain messages as bench/burst-create.
    args = ["journalctl", "--since", f"@{since}", "--no-pager", "-o", "cat",
            "-g", "pp_(create|exec|exec_stats)|host capacity|network pool|sandbox capacity"]
    for service in SERVICES:
        args.extend(["-u", service])
    with subprocess.Popen(args, text=True, stdout=subprocess.PIPE) as process:
        for line in process.stdout:
            emit({"journal": re.sub(r"\x1b\[[0-9;]*m", "", line.rstrip())})
        if process.wait() not in (0, 1):
            raise RuntimeError("journalctl failed")


def ensure_empty(database):
    # Internal paused clones are not customer sandboxes and have no store row.
    with closing(sqlite3.connect(Path(database).resolve().as_uri() + "?mode=ro", uri=True)) as conn:
        if conn.execute("SELECT 1 FROM sandboxes WHERE deleted = 0 LIMIT 1").fetchone():
            raise RuntimeError("Drain this dedicated runtime host before changing its benchmark profiles")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    operation = parser.add_mutually_exclusive_group(required=True)
    operation.add_argument("--profile")
    operation.add_argument("--check-empty", action="store_true")
    operation.add_argument("--ec2-placement", action="store_true")
    operation.add_argument("--tcp-rtt", nargs=3, metavar=("PEER", "PORT", "SOURCE"))
    parser.add_argument("--interval", type=float, default=2)
    args = parser.parse_args()
    if args.ec2_placement:
        emit(ec2_placement())
        return
    if args.tcp_rtt:
        peer, port, source = args.tcp_rtt
        emit(tcp_rtt(peer, int(port), source))
        return
    if args.check_empty:
        config = config_for("paperplanes-server")
        ensure_empty(config["flags"]["--database"])
        return
    if not re.fullmatch(r"[a-z0-9][a-z0-9-]*", args.profile) or args.interval <= 0:
        parser.error("invalid profile name or interval")
    if not Path("/dev/kvm").exists():
        parser.error("/dev/kvm is unavailable")
    if not CGROUP.exists() or any(not pressure(f"/proc/pressure/{r}") for r in ("cpu", "memory", "io")):
        parser.error("Linux PSI and Paperplanes cgroup v2 are required")
    config = {service: config_for(service) for service in SERVICES}
    node = config["paperplanes-node"]
    storage = Path(node["flags"]["--sandbox-dir"])
    profile_path = Path(node["flags"]["--profiles-dir"], f"{args.profile}.json")
    profile = json.loads(profile_path.read_text())
    device = command("findmnt", "-n", "-o", "MAJ:MIN", "-T", str(storage))
    since = int(time.time())
    service_limits = {service: command("systemctl", "show", "-p", "LimitNOFILE", "--value", service)
                      for service in SERVICES}
    emit({"meta": {
        "host": command("hostname"), "kernel": command("uname", "-r"),
        "cpu": cpu_topology(), "services": config, "profile": profile,
        "mount": command("findmnt", "-n", "-o", "SOURCE,FSTYPE,OPTIONS", "-T", str(storage)),
        "block_major_minor": device, "interval_s": args.interval, "service_fd_limits": service_limits,
    }})
    while True:
        start = time.monotonic()
        emit(sample(config, storage, device))
        remaining = max(0, args.interval - (time.monotonic() - start))
        if select.select([sys.stdin], [], [], remaining)[0] and not sys.stdin.readline():
            break
    journal(since)


if __name__ == "__main__":
    try:
        main()
    except BrokenPipeError:
        sys.exit(1)
