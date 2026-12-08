#!/usr/bin/env python3
"""Collect isolation evidence on a dedicated Paperplanes Linux host."""
import argparse
import contextlib
import json
import os
from pathlib import Path
import runpy
import signal
import socket
import stat
import subprocess
import sys
import time
from uuid import UUID

ROOT = Path(__file__).resolve().parents[1]
HOST = runpy.run_path(str(ROOT / "reliability/host.py"))
SINK_IP = "192.0.2.250"
BLOCKED_IP = "192.0.2.251"
SINK_PORTS = (18440, 18441)
PEER_PORT = 18442
HOST_PORT = 18443
NODE_SOCKET = "/run/paperplanes-node.sock"


def command(*args):
    return subprocess.check_output(args, text=True, timeout=10).strip()


def json_command(*args):
    return json.loads(command(*args))


def runtime_netns(name, node_pid):
    # The systemd node mounts its namespace handles privately. The host's
    # /run/netns can contain only empty files at the same paths.
    return Path(f"/proc/{node_pid}/root/run/netns", name)


def metrics(storage):
    read = HOST["read"]
    return {
        "unix_ms": time.time_ns() // 1_000_000,
        "cpu_jiffies": list(map(int, read("/proc/stat").splitlines()[0].split()[1:])),
        "memory_kib": HOST["values"]("/proc/meminfo", {"MemFree", "MemAvailable"}),
        "oom_kills": HOST["values"]("/proc/vmstat", {"oom_kill"})["oom_kill"],
        "psi_us": {name: HOST["pressure"](f"/proc/pressure/{name}")
                   for name in ("cpu", "memory", "io")},
        "sandbox_fs": HOST["filesystem"](storage),
    }


def snapshot(storage):
    sample = HOST["sample"](storage, check=True)
    if sample["node_diagnostics"] is None or "active" not in sample["sqlite"]:
        raise RuntimeError("Node or SQLite inventory unavailable")
    sample["host_firewall"] = json_command("nft", "-j", "list", "table", "inet", "paperplanes_host")
    sample["host_firewall_tables"] = [
        entry["table"]["name"] for entry in json_command("nft", "-j", "list", "tables")["nftables"]
        if "table" in entry
    ]
    sample["namespace_firewalls"] = {}
    node_pid = sample["services"]["paperplanes-node"]["pid"]
    for name in sample["netns"]:
        handle = runtime_netns(name, node_pid)
        # The warm pool can retire an internal namespace during this sample.
        result = subprocess.run(
            ["nsenter", f"--net={handle}", "--", "nft", "-j", "list", "tables"],
            capture_output=True, text=True, timeout=3, check=False,
        )
        if result.returncode == 0:
            sample["namespace_firewalls"][name] = [
                f"{entry['table']['family']} {entry['table']['name']}"
                for entry in json.loads(result.stdout)["nftables"] if "table" in entry
            ]
        elif handle.is_mount():
            raise RuntimeError(f"Could not verify nftables for namespace {name}: {result.stderr.strip()}")
    sample["vm_processes"] = {}
    sample["retained_paths"] = [
        str(path.relative_to(storage)) for base in ("snapshots", "retained")
        for path in (storage / base).glob("*")
    ]
    read = HOST["read"]
    for proc in Path("/proc").glob("[0-9]*"):
        if read(proc / "comm") in ("firecracker\n", "jailer\n"):
            sample["vm_processes"][proc.name] = {
                "cgroup": read(proc / "cgroup") or "",
                "args": (read(proc / "cmdline") or "").split("\0"),
            }
    return sample


def victim_metrics(storage, instance):
    group = HOST["CGROUP"] / instance
    read = HOST["read"]
    record = storage / "jails/firecracker" / instance / "vm.json"
    text = read(record)
    network = json.loads(text).get("network") if text else None
    tap = None
    if network:
        handle = runtime_netns(network["namespace"], HOST["service_pid"]("paperplanes-node"))
        result = subprocess.run(
            ["nsenter", f"--net={handle}", "--", "ip", "-s", "-j", "link", "show", "dev", "tap0"],
            capture_output=True, text=True, timeout=3, check=False,
        )
        if result.returncode == 0:
            link = json.loads(result.stdout)[0]
            tap = link.get("stats64", link.get("stats"))
    return {
        "cpu_max": read(group / "cpu.max"),
        "cpu": HOST["values"](group / "cpu.stat", {"usage_usec", "nr_throttled"}),
        "memory_max": read(group / "memory.max"),
        "memory_peak": read(group / "memory.peak"),
        "memory_events": HOST["values"](group / "memory.events", {"max", "oom", "oom_kill"}),
        "io": read(group / "io.stat"),
        "tap": tap,
    }


def tcp_listener(stack, ip, port):
    server = stack.enter_context(socket.socket())
    server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    server.bind((ip, port))
    server.listen(8)
    return server


def serve(ip, ports):
    import selectors

    with contextlib.ExitStack() as stack:
        selector = stack.enter_context(selectors.DefaultSelector())
        for port in ports:
            selector.register(tcp_listener(stack, ip, port), selectors.EVENT_READ)
        print(json.dumps({"ready": True}), flush=True)
        while True:
            for key, _ in selector.select():
                with key.fileobj.accept()[0] as connection:
                    connection.settimeout(0.2)
                    with contextlib.suppress(OSError):
                        connection.sendall(b"paperplanes-blast-radius\n")


def terminate(child):
    if child.poll() is None:
        child.terminate()
        try:
            child.wait(timeout=3)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()


def start_listener(stack, *prefix, ip, ports):
    child = subprocess.Popen(
        [*prefix, sys.executable, "-B", __file__, "listen", ip, *map(str, ports)],
        stdout=subprocess.PIPE, text=True,
    )
    stack.callback(terminate, child)
    stack.enter_context(child.stdout)
    if child.stdout.readline().strip() != '{"ready": true}':
        raise RuntimeError("Controlled TCP listener failed to start")
    return child


def host_ipv4():
    # The EC2 metadata route selects the host's primary IPv4 source.
    return json_command("ip", "-j", "-4", "route", "get", "169.254.169.254")[0]["prefsrc"]


def fixture_net(pid):
    return ["nsenter", f"--net=/proc/{pid}/ns/net", "--"]


def sink_counters(pid):
    udp = [line.split()[1:] for line in command(*fixture_net(pid), "cat", "/proc/net/snmp").splitlines()
           if line.startswith("Udp:")]
    counters = dict(zip(udp[0], map(int, udp[1]), strict=True))
    return {"udp_delivered": counters["InDatagrams"] + counters["NoPorts"]}


def fixture():
    # A process keeps the fixture namespace alive without a named bind mount.
    # Mounting /run/netns on the host can propagate into the runtime node.
    link = "ppbr-egress"
    ip = host_ipv4()
    with contextlib.ExitStack() as stack:
        keeper = subprocess.Popen(
            ["unshare", "--net", "--", sys.executable, "-c",
             "import signal; print('ready', flush=True); signal.pause()"],
            stdout=subprocess.PIPE, text=True,
        )
        stack.callback(terminate, keeper)
        stack.enter_context(keeper.stdout)
        if keeper.stdout.readline().strip() != "ready":
            raise RuntimeError("Could not start the network fixture namespace")
        prefix = fixture_net(keeper.pid)
        command("ip", "link", "add", link, "type", "veth", "peer", "name", "eth0", "netns", str(keeper.pid))
        stack.callback(command, "ip", "link", "del", link)
        command("ip", "addr", "add", "192.0.2.249/29", "dev", link)
        command("ip", "link", "set", link, "up")
        command(*prefix, "ip", "addr", "add", SINK_IP + "/29", "dev", "eth0")
        command(*prefix, "ip", "addr", "add", BLOCKED_IP + "/29", "dev", "eth0")
        command(*prefix, "ip", "link", "set", "eth0", "up")
        allowed = start_listener(stack, *prefix, ip=SINK_IP, ports=(SINK_PORTS[0],))
        blocked = start_listener(stack, *prefix, ip=BLOCKED_IP, ports=(SINK_PORTS[1],))
        listener = start_listener(stack, ip=ip, ports=(HOST_PORT,))
        for address, port in [(SINK_IP, SINK_PORTS[0]), (BLOCKED_IP, SINK_PORTS[1]), (ip, HOST_PORT)]:
            with socket.create_connection((address, port), timeout=2) as control:
                if not control.recv(64).startswith(b"paperplanes-blast-radius"):
                    raise RuntimeError("Host TCP control returned the wrong marker")
        with socket.create_connection(("169.254.169.254", 80), timeout=2):
            pass
        print(json.dumps({"host_ip": ip, "host_port": HOST_PORT, "sink_ip": SINK_IP, "blocked_ip": BLOCKED_IP,
                          "allowed_port": SINK_PORTS[0], "blocked_port": SINK_PORTS[1],
                          "sink_pid": keeper.pid, "metadata_tcp_control": True,
                          "node_socket_present": stat.S_ISSOCK(os.stat(NODE_SOCKET).st_mode)}), flush=True)
        while all(child.poll() is None for child in (keeper, allowed, blocked, listener)):
            time.sleep(0.2)
        raise RuntimeError("Controlled TCP listener exited early")


def peer(storage, instance):
    network = json.loads((storage / "jails/firecracker" / instance / "vm.json").read_text())["network"]
    namespace, ip = network["namespace"], network["namespace_ip"]
    handle = runtime_netns(namespace, HOST["service_pid"]("paperplanes-node"))
    with contextlib.ExitStack() as stack:
        prefix = ["nsenter", f"--net={handle}", "--"]
        listener = start_listener(stack, *prefix, ip=ip, ports=(PEER_PORT,))
        # The stock namespace firewall drops local input too. The kernel's
        # LISTEN state verifies the endpoint while preserving that policy.
        if not command(*prefix, "ss", "-Hln4t", "src", f"{ip}:{PEER_PORT}"):
            raise RuntimeError("Neighbour TCP socket is not listening on its transit address")
        print(json.dumps({"ip": ip, "port": PEER_PORT, "listening": True}), flush=True)
        listener.wait()
        raise RuntimeError("Neighbour namespace listener exited early")


def stop(_signal, _frame):
    raise SystemExit(0)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("metadata", "sample", "metrics", "victim", "kill-vmm", "sink-counters",
                                           "fixture", "peer", "listen"))
    parser.add_argument("args", nargs="*")
    options = parser.parse_args()
    if os.geteuid() != 0:
        parser.error("Host checks require root on the dedicated benchmark host")
    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGHUP, stop)
    if options.action == "listen":
        serve(options.args[0], list(map(int, options.args[1:])))
        return
    if options.action == "sink-counters":
        print(json.dumps(sink_counters(int(options.args[0])), separators=(",", ":")))
        return
    storage = HOST["storage_path"]()
    if options.action == "fixture":
        fixture()
        return
    if options.action in ("victim", "kill-vmm", "peer"):
        if len(options.args) != 1:
            parser.error("Supply exactly one VM or sandbox UUID")
        instance = str(UUID(options.args[0]))
        if options.action == "peer":
            peer(storage, instance)
            return
        if options.action == "kill-vmm":
            result = HOST["inject"](argparse.Namespace(name="kill-vmm", sandbox=[instance]), storage)
        else:
            result = victim_metrics(storage, instance)
    elif options.action == "sample":
        result = snapshot(storage)
    elif options.action == "metadata":
        result = {
            "host": command("hostname"),
            "kernel": command("uname", "-r"),
            "cpu": command("lscpu", "-J"),
            "mount": command("findmnt", "-n", "-o", "SOURCE,FSTYPE,OPTIONS", "-T", str(storage)),
            "services": {name: HOST["config_for"](name) for name in HOST["SERVICES"]},
            "profiles": {
                name: json.loads(Path("/etc/paperplanes/profiles", name + ".json").read_text())
                for name in ("agent-blast-radius", "agent-blast-victim")
            },
            "node_socket": NODE_SOCKET,
        }
    else:
        result = metrics(storage)
    print(json.dumps(result, separators=(",", ":")))


if __name__ == "__main__":
    main()
