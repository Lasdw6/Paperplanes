#!/usr/bin/env python3
"""Disconnect during a controlled slow copy on a dedicated local runtime."""
import argparse
import json
import os
from pathlib import Path
import runpy
import socket
import struct
from time import monotonic
from urllib.parse import urlsplit

TOOLS = runpy.run_path(str(Path(__file__).with_name("test-kill-vmm.py")))
HOST = TOOLS["HOST"]
ROOT = TOOLS["ROOT"]
execute = TOOLS["execute"]
require = TOOLS["require"]
wait_for = TOOLS["wait_for"]


def run(marker):
    assert require("GET", ROOT, 200)["items"] == [], "run on a dedicated empty fleet"
    url = urlsplit(os.environ["PP_BENCH_URL"])
    assert url.scheme == "http" and url.hostname in ("127.0.0.1", "localhost")
    storage = HOST["storage_path"]()
    before = HOST["sample"](storage, check=True)
    data = json.dumps({"profile_id": "staging"}).encode()
    token = os.environ["PP_BENCH_ADMIN_TOKEN"]
    with socket.create_connection((url.hostname, url.port), timeout=5) as client:
        client.sendall((f"POST {ROOT} HTTP/1.1\r\nHost: {url.netloc}\r\n"
                        f"Authorization: Bearer {token}\r\nContent-Type: application/json\r\n"
                        f"Content-Length: {len(data)}\r\n\r\n").encode() + data)
        wait_for(marker.is_file, monotonic() + 10)
        pid, disk = marker.read_text().splitlines()
        disk = Path(disk)
        assert disk.is_file() and disk.stat().st_size > 0
        instance = disk.parent.parent.name
        row = HOST["sql_inventory"]()["active"][instance]
        assert not row["ready"], "fault must be injected before readiness"
        injected = HOST["sample"](storage, check=True)
        network = injected["jails"][instance]["network"]
        client.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
        started = monotonic()

    def cleared():
        after = HOST["sample"](storage, check=True)
        return (not Path(f"/proc/{pid}").exists()
                and instance not in after["sqlite"]["active"]
                and instance not in after["jails"]
                and instance not in after["cgroups"]
                and network["namespace"] not in after["netns"]
                and network["host_dev"] not in after["host_veths"]
                and all(item["instance_id"] != instance for item in after["node_diagnostics"]["instances"])
                and after["sqlite"]["quick_check"] == ["ok"]
                and all(after["services"][unit]["pid"] == item["pid"]
                        for unit, item in before["services"].items()))

    reaped = wait_for(cleared, started + 10)
    for _ in range(3):
        sandbox = require("POST", ROOT, 201, {"profile_id": "agent"})
        path = ROOT + "/" + sandbox["id"]
        try:
            status, body = execute(path, "echo recovered > /tmp/pp-recovery; sync /tmp/pp-recovery")
            assert status == 200 and body["exit_code"] == 0, (status, body)
        finally:
            require("DELETE", path, 204)
    print(json.dumps({"fault": "disconnect-during-staging", "result": "pass",
                      "cleanup_seconds": round(reaped - started, 3),
                      "recovery_seconds": round(monotonic() - started, 3)}))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--marker", type=Path, required=True)
    parser.add_argument("--approve-faults", action="store_true", required=True)
    parser.add_argument("--approve-delete-created", action="store_true", required=True)
    args = parser.parse_args()
    if args.marker.exists():
        parser.error("remove the marker before starting a fresh regression run")
    run(args.marker)
