#!/usr/bin/env python3
"""Install and exercise the runtime on a fresh, dedicated x86-64 KVM host."""

import argparse
from concurrent.futures import ThreadPoolExecutor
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
import statistics
import subprocess
import tempfile
import time
import urllib.parse
import uuid


STATE = Path("/var/lib/paperplanes/node")
LIMIT = 10


def mark(label):
    print(f"{datetime.now(timezone.utc).isoformat()} {label}", flush=True)


def call(method, path, token=None, payload=None, headers=None, port=8080):
    headers = dict(headers or {})
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if isinstance(payload, dict):
        headers["Content-Type"] = "application/json"
        payload = json.dumps(payload).encode()
    conn = http.client.HTTPConnection("localhost", port, timeout=380)
    start = time.monotonic()
    try:
        conn.request(method, path, body=payload, headers=headers)
        response = conn.getresponse()
        body = response.read()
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
    assert body["error"]["details"] == {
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
            assert body == {"status": "ok"}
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


def node(operation, shared, version="v0", **fields):
    return call(
        "POST", "/node", shared,
        {"node_protocol_version": version, "message": {"operation": operation, **fields}},
        port=8081,
    )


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
    assert not list((STATE / "jails" / "firecracker").iterdir())
    assert not list((STATE / "snapshots").iterdir())
    print("Cleanup verified: zero Firecracker processes, jails, snapshots, namespaces, TAP/veth pairs or nftables tables.")


def validate(tokens):
    read, operate, admin = (tokens[name] for name in ("read", "operate", "admin"))
    shared = Path("/etc/paperplanes/node.token").read_text().strip()
    describe, _ = expect(200, node("describe", shared))
    assert describe["node_protocol_version"] == "v0"
    capabilities = describe["message"]["value"]
    assert capabilities["pause"] and capabilities["snapshots"]
    print(f"Node protocol v0, Firecracker {capabilities['vmm_version']}, CPU {capabilities['cpu_model']}")
    expect(409, node("describe", shared, version="mismatch"))
    expect(401, node("describe", "invalid-validation-token"))
    expect(403, call("POST", "/v0/sandboxes", read, {"profile_id": "agent"}))

    def create(index):
        return call(
            "POST", "/v0/sandboxes", operate, {"profile_id": "agent"},
            {"Idempotency-Key": f"metal-{index}"},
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
    restored = None
    try:
        expect(200, call("POST", path + "/pause", operate))
        reply, _ = expect(200, node("snapshot", shared, id=first_id))
        assert reply["message"]["result"] == "snapshot", reply
        snapshot = reply["message"]["value"]
        expect(204, call("DELETE", path, admin))
        time.sleep(1.1)
        restored = str(uuid.uuid4())
        incompatible = json.loads(json.dumps(snapshot))
        incompatible["metadata"]["cpu_model"] = "compatibility-check"
        reply, _ = expect(200, node("restore", shared, id=restored, snapshot=incompatible))
        assert "incompatible" in reply["message"].get("value", ""), reply
        reply, _ = expect(200, node("restore", shared, id=restored, snapshot=snapshot))
        assert reply["message"]["result"] == "ok", reply
        reply, _ = expect(200, node("set_paused", shared, id=restored, paused=False))
        assert reply["message"]["result"] == "ok", reply
        before = time.time_ns()
        reply, _ = expect(200, node("guest", shared, id=restored, request={"op": "exec", "argv": ["date", "+%s%N"]}))
        after = time.time_ns()
        restored_time = int(reply["message"]["value"]["value"]["stdout"])
        skew = abs(restored_time - (before + after) // 2) / 1e9
        assert skew < 1
        reply, _ = expect(200, node("guest", shared, id=restored, request={"op": "read", "path": "/root/round-trip"}))
        assert reply["message"]["value"] == {"status": "file", "value": "AHBoYXNlLTENCv8="}, reply
        print(f"Full snapshot restored with its private disk and guest clock skew={skew:.6f} s. CPU mismatch rejected.")
    finally:
        if restored:
            reply, _ = expect(200, node("delete", shared, id=restored))
            assert reply["message"]["result"] == "ok", reply
        if snapshot:
            shutil.rmtree(STATE / "snapshots" / str(uuid.UUID(snapshot["id"])))

    for _, vm, _ in winners[1:]:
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("checkout", type=Path, help="public Paperplanes source checkout")
    parser.add_argument("--reuse-installed", action="store_true", help="rerun on the same dedicated validation host")
    args = parser.parse_args()
    checkout = args.checkout.resolve()
    if os.geteuid() != 0:
        parser.error("run as root on a fresh dedicated host")
    if not args.reuse_installed and Path("/etc/paperplanes").exists():
        parser.error("this harness requires a fresh host")
    if args.reuse_installed:
        check_clean()
    print(f"Host kernel {platform.release()} ({platform.machine()})", flush=True)
    tokens = {scope: secrets.token_hex(32) for scope in ("read", "operate", "admin")}
    with tempfile.TemporaryDirectory(prefix="paperplanes-validation-") as tempdir:
        config = Path(tempdir) / "hashes.json"
        config.write_text(json.dumps([
            {"scope": scope, "sha256": hashlib.sha256(token.encode()).hexdigest()}
            for scope, token in tokens.items()
        ]))
        profile_dir = Path(tempdir) / "profiles"
        shutil.copytree(checkout / "profiles", profile_dir)
        agent = json.loads((profile_dir / "agent.json").read_text())
        agent["id"] = "agent-allow-test"
        agent["admission"]["max_per_node"] = 1
        agent["egress"]["allowlist"] = [{"host": "1.1.1.1/32", "port": 443}]
        (profile_dir / "agent-allow-test.json").write_text(json.dumps(agent) + "\n")
        mark("Running the public source installer with a fleet cap of ten")
        subprocess.run([
            "bash", checkout / "install/install.sh", "--token-config", config,
            "--max-sandboxes", str(LIMIT), "--profiles-dir", profile_dir,
        ], check=True)
        if args.reuse_installed:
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
