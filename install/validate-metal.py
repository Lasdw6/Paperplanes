#!/usr/bin/env python3
"""Install and exercise the runtime on a fresh, dedicated x86-64 KVM host."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from datetime import datetime, timezone
import hashlib
import http.client
import json
import math
import os
from pathlib import Path
import platform
import secrets
import shutil
import socket
import sqlite3
import statistics
import struct
import subprocess
import tempfile
import time
import urllib.parse
import uuid


STATE = Path("/var/lib/paperplanes-sandboxes")
NODE_SOCKET = "/run/paperplanes-node.sock"
NODE_PROTOCOL_VERSION = "v2"
CGROUPS = Path("/sys/fs/cgroup/paperplanes-vms")
DATABASE = "/var/lib/paperplanes/server/runtime.sqlite3"
LIMIT = 10
RESTORE_WATCHDOG_SECONDS = 45
RESTORE_CLEANUP_SECONDS = 12
RESTORE_WATCHDOG_MARGIN_SECONDS = 5


class NodeConnection(http.client.HTTPConnection):
    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(self.timeout)
        self.sock.connect(NODE_SOCKET)
        peer = self.sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize("3i"))
        if struct.unpack("3i", peer)[1] != 0:
            raise PermissionError("unexpected node socket UID")


def mark(label):
    print(f"{datetime.now(timezone.utc).isoformat()} {label}", flush=True)


def call(method, path, token=None, payload=None, headers=None, local_node=False, timeout=380):
    headers = dict(headers or {})
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if isinstance(payload, dict):
        headers["Content-Type"] = "application/json"
        payload = json.dumps(payload).encode()
    conn = (NodeConnection if local_node else http.client.HTTPConnection)("localhost", 8080, timeout=timeout)
    start = time.monotonic()
    deadline = start + timeout

    def remaining():
        seconds = deadline - time.monotonic()
        if seconds <= 0:
            raise TimeoutError(f"{method} {path} timed out")
        return seconds

    try:
        conn.request(method, path, body=payload, headers=headers)
        conn.sock.settimeout(remaining())
        response = conn.getresponse()
        if conn.sock is not None:
            conn.sock.settimeout(remaining())
        body = response.read()
        remaining()
        if response.getheader("Content-Type", "").partition(";")[0] == "application/json":
            body = json.loads(body)
        return response.status, body, 1000 * (time.monotonic() - start)
    finally:
        conn.close()


def expect(status, result):
    actual, body, milliseconds = result
    if actual != status:
        raise AssertionError(f"expected HTTP {status}, got {actual}: {body!r}")
    return body, milliseconds


def capacity(result, scope, limit, current):
    body, _ = expect(409, result)
    assert body["error"]["code"] == "capacity_exceeded", body
    details = body["error"]["details"].copy()
    if scope == "host" and "resource" in details:
        assert isinstance(details.pop("resource"), str), body
    assert details == {
        "scope": scope, "limit": limit, "current": current,
    }, body


def sandbox_path(sandbox):
    return f"/v0/sandboxes/{sandbox}"


def execute(sandbox, token, argv, timeout=5000):
    return expect(200, call(
        "POST", sandbox_path(sandbox) + "/exec", token,
        {"argv": argv, "timeout_ms": timeout},
    ))


def file_round_trip(sandbox, token):
    path = sandbox_path(sandbox) + "/files?" + urllib.parse.urlencode({"path": "/root/round-trip"})
    data = b"\x00phase-1\r\n\xff"
    expect(204, call("PUT", path, token, data, {"Content-Type": "application/octet-stream"}))
    actual, _ = expect(200, call("GET", path, token))
    assert actual == data
    return path


def report_timing(label, values):
    ordered = sorted(values)
    p95 = ordered[math.ceil(0.95 * len(ordered)) - 1]
    print(f"{label} p50={statistics.median(ordered):.2f} ms p95={p95:.2f} ms n={len(ordered)}", flush=True)


def await_health():
    for _ in range(30):
        try:
            body, _ = expect(200, call("GET", "/v0/healthz"))
            assert body["status"] == "ok"
            return
        except ConnectionError:
            time.sleep(1)
    raise RuntimeError("runtime never reported healthy")


def clock_skew(sandbox, token):
    before = time.time_ns()
    result, _ = execute(sandbox, token, ["date", "+%s%N"])
    after = time.time_ns()
    assert result["exit_code"] == 0, result
    guest = int(result["stdout"])
    skew = abs(guest - (before + after) // 2) / 1e9
    assert skew < 1, f"clock skew {skew:.6f} s"
    return skew


def node(operation, shared, version=NODE_PROTOCOL_VERSION, *, timeout=380, **fields):
    return call(
        "POST", "/node", shared,
        {"node_protocol_version": version, "message": {"operation": operation, **fields}},
        local_node=True, timeout=timeout,
    )


@contextmanager
def isolate_node_restore():
    service = "paperplanes-server.service"
    watchdog = f"paperplanes-validation-recover-{uuid.uuid4().hex}"
    stop_by = time.monotonic() + RESTORE_WATCHDOG_SECONDS - RESTORE_WATCHDOG_MARGIN_SECONDS
    # Let PID 1 own both the stop and the restart. ExecStopPost runs even if
    # the worker dies or the validator disappears and RuntimeMaxSec elapses.
    subprocess.run([
        "systemd-run", "--quiet", "--collect", "--unit", watchdog,
        "--service-type=exec", f"--property=RuntimeMaxSec={RESTORE_WATCHDOG_SECONDS}s",
        f"--property=ExecStopPost=/usr/bin/systemctl start {service}",
        "/bin/sh", "-c", f"/usr/bin/systemctl stop {service} && exec /usr/bin/sleep infinity",
    ], check=True)
    try:
        deadline = time.monotonic() + 15
        while subprocess.check_output(
            ["systemctl", "show", "--property=ActiveState", "--value", service],
            text=True,
        ).strip() != "inactive":
            if time.monotonic() >= deadline:
                raise TimeoutError("API did not stop for the isolated restore")
            time.sleep(0.05)
        yield stop_by
    finally:
        subprocess.run(
            ["systemctl", "stop", watchdog + ".service"], check=False,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        subprocess.run(["systemctl", "start", service], check=True)
        await_health()


def check_snapshot_restore(snapshot, shared):
    # This driver-level restore does not have a scheduler reservation.
    with isolate_node_restore() as cleanup_deadline:
        restore_deadline = cleanup_deadline - RESTORE_CLEANUP_SECONDS
        restored = str(uuid.uuid4())

        def command(operation, deadline=restore_deadline, **fields):
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(f"{operation} exceeded the isolated snapshot test budget")
            return expect(200, node(operation, shared, timeout=remaining, id=restored, **fields))

        try:
            incompatible = json.loads(json.dumps(snapshot))
            incompatible["metadata"]["cpu_model"] = "compatibility-check"
            reply, _ = command("restore", snapshot=incompatible)
            assert "incompatible" in reply["message"].get("value", ""), reply
            reply, _ = command("restore", snapshot=snapshot)
            assert reply["message"]["result"] == "ok", reply
            reply, _ = command("set_paused", paused=False)
            assert reply["message"]["result"] == "ok", reply
            before = time.time_ns()
            reply, _ = command("guest", request={"op": "exec", "argv": ["date", "+%s%N"]})
            after = time.time_ns()
            restored_time = int(reply["message"]["value"]["value"]["stdout"])
            skew = abs(restored_time - (before + after) // 2) / 1e9
            assert skew < 1
            reply, _ = command("guest", request={"op": "read", "path": "/root/round-trip"})
            assert reply["message"]["value"] == {"status": "file", "value": "AHBoYXNlLTENCv8="}, reply
            print(f"Full snapshot restored with its private disk and guest clock skew={skew:.6f} s. CPU mismatch rejected.")
        finally:
            reply, _ = command("delete", deadline=cleanup_deadline)
            assert reply["message"]["result"] == "ok", reply


def check_network(sandbox, token, allowed):
    result, elapsed = execute(
        sandbox, token, ["bash", "-c", "exec 3<>/dev/tcp/1.1.1.1/443"], 3000,
    )
    assert (result["exit_code"] == 0) == allowed, result
    print(f"TCP egress {'allowed' if allowed else 'denied'} in {elapsed:.2f} ms", flush=True)


def check_clean():
    namespaces = subprocess.check_output(["ip", "netns", "list"], text=True)
    links = json.loads(subprocess.check_output(["ip", "-j", "link", "show"], text=True))
    tables = subprocess.check_output(["nft", "list", "tables"], text=True)
    processes = subprocess.run(["pgrep", "-x", "firecracker"], capture_output=True, check=False)
    assert not any(line.startswith("pp-") for line in namespaces.splitlines())
    assert not any(link["ifname"].startswith("ppv") for link in links)
    assert not any(" pp_" in line for line in tables.splitlines())
    assert processes.returncode == 1
    assert subprocess.run(["pgrep", "-x", "jailer"], capture_output=True, check=False).returncode == 1
    assert not list((STATE / "jails" / "firecracker").iterdir())
    assert not list((STATE / "snapshots").iterdir())
    assert not any(path.is_dir() for path in CGROUPS.iterdir())
    print("Cleanup verified: zero jailer/Firecracker processes, cgroups, jails, snapshots, namespaces, TAP/veth pairs or nftables tables.")


def cpu_usage(group):
    return int(dict(row.split() for row in (group / "cpu.stat").read_text().splitlines())["usage_usec"])


def check_disk_cap(disk):
    # Reflink clones may retain holes even when their guest filesystem is full.
    assert disk.stat().st_size == 4 * 1024**3
    assert shutil.disk_usage(disk.parent).free > 0


def resource_limits(vm, peer, read, operate):
    group = CGROUPS / str(uuid.UUID(vm))
    assert (group / "cpu.max").read_text().split() == ["125000", "100000"]
    memory_limit = int((group / "memory.max").read_text())
    assert memory_limit == (1024 + 128 + 64 + 512) * 1024**2
    assert int((group / "memory.high").read_text()) == memory_limit - 128 * 1024**2
    assert (group / "memory.swap.max").read_text().strip() == "0"
    meminfo, elapsed = execute(vm, operate, ["sh", "-c", "head -1 /proc/meminfo"])
    assert 800 * 1024 < int(meminfo["stdout"].split()[1]) <= 1024 * 1024
    pressure, pressure_ms = execute(
        vm, operate,
        ["sh", "-c", """awk 'BEGIN { for (i=0;i<1500000;i++) a[i]=sprintf("%1024s","x") }' || exit 1"""],
        timeout=35_000,
    )
    assert pressure["exit_code"] == 1, pressure
    assert "guest_oom_kills" in pressure and pressure["guest_oom_kills"] >= 1, pressure
    killed, _ = execute(vm, operate, ["sh", "-c", "kill -KILL $$"])
    assert killed["exit_code"] == 137 and "guest_oom_kills" not in killed, killed
    before = cpu_usage(group)
    started = time.monotonic_ns()
    execute(vm, operate, ["sh", "-c", "timeout 4 yes >/dev/null"], timeout=6500)
    wall = (time.monotonic_ns() - started) / 1000
    used = cpu_usage(group) - before
    peak = int((group / "memory.peak").read_text())
    assert 0 < peak <= memory_limit
    assert 0 < used <= wall * 1.15
    print(f"VM cgroup memory.max={memory_limit} bytes, memory.peak={peak} bytes, "
          f"CPU usage={used / 1000:.2f} ms in {wall / 1000:.2f} ms, guest memory query={elapsed:.2f} ms. "
          f"Over-limit guest allocation was OOM-killed in {pressure_ms:.2f} ms.")

    vm_path = sandbox_path(vm)
    start = time.monotonic()
    with ThreadPoolExecutor(max_workers=1) as pool:
        fill = pool.submit(execute, vm, operate,
                           ["dd", "if=/dev/zero", "of=/root/volume-fill", "bs=8M", "status=none", "conv=fsync"], 150_000)
        _, inventory_ms = expect(200, call("GET", "/v0/sandboxes", read))
        other, other_ms = execute(peer, operate, ["sh", "-c", "echo peer-ok"])
        assert other["stdout"].strip() == "peer-ok"
        result, _ = fill.result()
    assert result["exit_code"] != 0 and "No space left on device" in result["stderr"], result
    disk = STATE / "jails" / "firecracker" / str(uuid.UUID(vm)) / "root/rootfs.ext4"
    check_disk_cap(disk)
    _, after_ms = expect(200, call("GET", "/v0/sandboxes", read))
    file_round_trip(peer, operate)
    expect(200, call("POST", vm_path + "/exec", operate, {"argv": ["rm", "-f", "/root/volume-fill"]}))
    print(f"Disk fill stopped at the 4 GiB image after {time.monotonic() - start:.2f} s. "
          f"Peer exec {other_ms:.2f} ms. SQLite inventory during/after fill {inventory_ms:.2f}/{after_ms:.2f} ms.")


def check_guest_isolation(vm, peer, operate, admin):
    path = sandbox_path(vm)
    with ThreadPoolExecutor(max_workers=1) as pool:
        waiting = pool.submit(call, "POST", path + "/exec", operate, {"argv": ["sleep", "90"], "timeout_ms": 100_000})
        deadline = time.monotonic() + 3
        while time.monotonic() < deadline:
            response = call("POST", path + "/exec", operate, {"argv": ["true"]})
            if response[0] == 409:
                break
            time.sleep(0.02)
        else:
            raise AssertionError("guest operation never held the per-VM slot")
        _, peer_ms = execute(peer, operate, ["true"])
        _, delete_ms = expect(204, call("DELETE", path, admin))
        assert delete_ms < 3_000
        assert waiting.result(timeout=6)[0] != 200
    print(f"While a guest request was pending, peer exec took {peer_ms:.2f} ms and same-VM delete {delete_ms:.2f} ms.")


def check_crash_recovery(read, operate, admin):
    service = "paperplanes-node.service"
    pid = int(subprocess.check_output(["systemctl", "show", "--property=MainPID", "--value", service]))
    start = time.monotonic()
    with ThreadPoolExecutor(max_workers=1) as pool:
        creating = pool.submit(call, "POST", "/v0/sandboxes", operate, {"profile_id": "agent"})
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            if any(path.is_dir() for path in CGROUPS.iterdir()):
                break
            time.sleep(0.002)
        else:
            raise AssertionError("create did not reach its VMM cgroup")
        assert not creating.done(), "create completed before the failure was triggered"
        os.kill(pid, 9)
        assert creating.result(timeout=30)[0] != 201
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        new_pid = int(subprocess.check_output(["systemctl", "show", "--property=MainPID", "--value", service]))
        with sqlite3.connect(f"file:{DATABASE}?mode=ro", uri=True) as conn:
            reserved = conn.execute("SELECT count(*) FROM sandboxes WHERE deleted = 0").fetchone()[0]
        if new_pid not in (0, pid) and reserved == 0:
            break
        time.sleep(0.1)
    else:
        raise AssertionError("node restart did not release the reservation")
    check_clean()
    inventory, _ = expect(200, call("GET", "/v0/sandboxes", read))
    assert not inventory["items"]
    created, _ = expect(201, call("POST", "/v0/sandboxes", operate, {"profile_id": "agent"}))
    expect(204, call("DELETE", sandbox_path(created["id"]), admin))
    print(f"SIGKILL during create recovered, passed cleanup, and admitted a replacement in {time.monotonic() - start:.2f} s.")


def validate(tokens):
    read, operate, admin = (tokens[name] for name in ("read", "operate", "admin"))
    shared = Path("/etc/paperplanes/node.token").read_text().strip()
    describe, _ = expect(200, node("describe", shared))
    assert describe["node_protocol_version"] == NODE_PROTOCOL_VERSION
    capabilities = describe["message"]["value"]
    assert capabilities["pause"] and capabilities["snapshots"]
    print(f"Node protocol {NODE_PROTOCOL_VERSION}, Firecracker {capabilities['vmm_version']}, CPU {capabilities['cpu_model']}")
    expect(409, node("describe", shared, version="v0"))
    expect(401, node("describe", "invalid-validation-token"))
    expect(403, call("POST", "/v0/sandboxes", read, {"profile_id": "agent"}))
    expect(400, call("POST", "/v0/sandboxes", operate, {"profile_id": "agent", "labels": {"ppr.ignore": "true"}}))
    oversized, _ = expect(409, call("POST", "/v0/sandboxes", operate, {"profile_id": "agent-oversized-test"}))
    assert oversized["error"]["code"] == "capacity_exceeded" and oversized["error"]["details"]["scope"] == "host"
    run_key = uuid.uuid4().hex

    def create(index):
        return call(
            "POST", "/v0/sandboxes", operate, {"profile_id": "agent"},
            {"Idempotency-Key": f"metal-{run_key}-{index}"},
        )

    mark("Concurrent create batch started")
    with ThreadPoolExecutor(max_workers=LIMIT + 1) as pool:
        results = list(pool.map(create, range(LIMIT + 1)))
    mark("Concurrent create batch completed")
    winners = [(index, *expect(201, result)) for index, result in enumerate(results) if result[0] == 201]
    losers = [result for result in results if result[0] != 201]
    for result in losers:
        capacity(result, "server", LIMIT, LIMIT)
    assert len(winners) == LIMIT and len(losers) == 1
    print("Concurrent create returned ten HTTP 201 and one HTTP 409 capacity_exceeded.")
    report_timing("Create", [elapsed for _, _, elapsed in winners])

    original_index, first, _ = winners[0]
    replay, _ = expect(201, create(original_index))
    assert replay == first
    inventory, _ = expect(200, call("GET", "/v0/sandboxes", read))
    assert len(inventory["items"]) == LIMIT

    timings = []
    for index, (_, vm, _) in enumerate(winners, 1):
        vm_id = vm["id"]
        result, elapsed = execute(vm_id, operate, ["uname", "-a"])
        assert result["exit_code"] == 0 and result["stdout"].startswith("Linux "), result
        if index == 1:
            mark("First successful guest exec")
        path = file_round_trip(vm_id, operate)
        timings.append(elapsed)
        print(f"Sandbox {index:02d} uname -a and binary file round trip passed ({elapsed:.2f} ms exec).")
    report_timing("Exec", timings)

    first_id = first["id"]
    path = sandbox_path(first_id)
    expect(403, call("GET", path + "/files?path=/root/round-trip", read))
    expect(403, call("DELETE", path, operate))
    print("Read token inventory allowed, read token guest access denied, operate token delete denied.")
    result, _ = execute(first_id, operate, ["sh", "-c", "printf output; printf error >&2; exit 7"])
    assert result == {"exit_code": 7, "stdout": "output", "stderr": "error"}, result
    check_network(first_id, operate, allowed=False)

    _, pause_ms = expect(200, call("POST", path + "/pause", operate))
    expect(409, call("POST", path + "/exec", operate, {"argv": ["true"]}))
    time.sleep(1.1)
    _, resume_ms = expect(200, call("POST", path + "/resume", operate))
    skew = clock_skew(first_id, operate)
    print(f"Pause={pause_ms:.2f} ms resume={resume_ms:.2f} ms guest clock skew={skew:.6f} s.")

    snapshot = None
    try:
        expect(200, call("POST", path + "/pause", operate))
        reply, _ = expect(200, node("snapshot", shared, id=first_id))
        assert reply["message"]["result"] == "snapshot", reply
        snapshot = reply["message"]["value"]
        expect(204, call("DELETE", path, admin))
        time.sleep(1.1)
        check_snapshot_restore(snapshot, shared)
    finally:
        if snapshot:
            shutil.rmtree(STATE / "snapshots" / str(uuid.UUID(snapshot["id"])))

    blocked, peer = [vm["id"] for _, vm, _ in winners[1:3]]
    resource_limits(blocked, peer, read, operate)
    check_guest_isolation(blocked, peer, operate, admin)
    for _, vm, _ in winners[2:]:
        expect(204, call("DELETE", sandbox_path(vm["id"]), admin))
    assert expect(201, create(original_index))[0] == first
    print("Admin deleted all ten sandboxes and the original idempotency response replayed after deletion.")

    allowed, _ = expect(201, call("POST", "/v0/sandboxes", operate, {"profile_id": "agent-allow-test"}))
    capacity(
        call("POST", "/v0/sandboxes", operate, {"profile_id": "agent-allow-test"}),
        "profile", 1, 1,
    )
    check_network(allowed["id"], operate, allowed=True)
    expect(204, call("DELETE", sandbox_path(allowed["id"]), admin))
    check_clean()
    check_crash_recovery(read, operate, admin)
    check_clean()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("checkout", type=Path, help="public Paperplanes source checkout")
    parser.add_argument("--reuse-installed", action="store_true", help="rerun on the same dedicated validation host")
    parser.add_argument("--tokens-file", type=Path, help="reuse scoped test tokens from a documented source installation")
    args = parser.parse_args()
    checkout = args.checkout.resolve()
    if os.geteuid() != 0:
        parser.error("run as root on a fresh dedicated host")
    if not args.reuse_installed and not args.tokens_file and Path("/etc/paperplanes").exists():
        parser.error("this harness requires a fresh host")
    if args.reuse_installed or args.tokens_file:
        check_clean()
    print(f"Host kernel {platform.release()} ({platform.machine()})", flush=True)
    tokens = (json.loads(args.tokens_file.read_text()) if args.tokens_file
              else {scope: secrets.token_hex(32) for scope in ("read", "operate", "admin")})
    with tempfile.TemporaryDirectory(prefix="paperplanes-validation-") as tempdir:
        config = Path(tempdir) / "hashes.json"
        config.write_text(json.dumps([
            {"scope": scope, "sha256": hashlib.sha256(token.encode()).hexdigest()}
            for scope, token in tokens.items()
        ]))
        profile_dir = Path(tempdir) / "profiles"
        shutil.copytree(checkout / "profiles", profile_dir)
        agent = json.loads((profile_dir / "agent.json").read_text())
        # This fault-injection run waits for a new jail and expects no idle VMs.
        if not args.tokens_file and agent["start"]["mode"] == "warm":
            agent["start"]["pool_size"] = 0
            (profile_dir / "agent.json").write_text(json.dumps(agent) + "\n")
        agent["id"] = "agent-allow-test"
        agent["admission"]["max_per_node"] = 1
        if agent["start"]["mode"] == "warm":
            agent["start"]["pool_size"] = min(agent["start"].get("pool_size", 1), 1)
        agent["egress"]["allowlist"] = [{"host": "1.1.1.1/32", "port": 443}]
        (profile_dir / "agent-allow-test.json").write_text(json.dumps(agent) + "\n")
        agent["id"] = "agent-oversized-test"
        agent["resources"]["disk_mb"] = 1024 * 1024
        agent["start"] = {"mode": "cold"}
        (profile_dir / "agent-oversized-test.json").write_text(json.dumps(agent) + "\n")
        if args.tokens_file:
            for name in ("agent-allow-test.json", "agent-oversized-test.json"):
                subprocess.run(["install", "-m", "0640", "-g", "paperplanes", profile_dir / name,
                                "/etc/paperplanes/profiles"], check=True)
            Path("/etc/paperplanes/server.env").write_text(f"MAX_SANDBOXES={LIMIT}\n")
            subprocess.run(["systemctl", "restart", "paperplanes-server.service"], check=True)
        else:
            mark("Running the public source installer with a fleet cap of ten")
            subprocess.run([
                "bash", checkout / "install/install.sh", "--token-config", config,
                "--max-sandboxes", str(LIMIT), "--profiles-dir", profile_dir,
                "--network-pool-size", "0",
            ], check=True)
        if args.reuse_installed and not args.tokens_file:
            subprocess.run(["systemctl", "restart", "paperplanes-node.service", "paperplanes-server.service"], check=True)
    await_health()
    mark("Public source installation ready for API calls")
    try:
        validate(tokens)
    finally:
        inventory, _ = expect(200, call("GET", "/v0/sandboxes", tokens["read"]))
        for sandbox in inventory["items"]:
            expect(204, call("DELETE", sandbox_path(sandbox["id"]), tokens["admin"]))


if __name__ == "__main__":
    main()
