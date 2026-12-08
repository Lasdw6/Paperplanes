#!/usr/bin/env python3
"""Run the kill-vmm fault against an empty, dedicated local runtime."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import runpy
from time import monotonic, sleep
from urllib.error import HTTPError
from urllib.request import Request, urlopen

HOST = runpy.run_path(str(Path(__file__).with_name("host.py")))

ROOT = "/v0/sandboxes"


def request(method, path, data=None, *, timeout=40):
    headers = {"Authorization": "Bearer " + os.environ["PP_BENCH_ADMIN_TOKEN"]}
    if data is not None:
        headers["Content-Type"] = "application/json"
    req = Request(os.environ["PP_BENCH_URL"].rstrip("/") + path,
                  data=json.dumps(data).encode() if data is not None else None,
                  headers=headers, method=method)
    try:
        response = urlopen(req, timeout=timeout)
    except HTTPError as error:
        response = error
    with response:
        body = response.read()
        return response.status, json.loads(body) if body else None


def require(method, path, status, data=None):
    actual, body = request(method, path, data)
    assert actual == status, (method, path, actual, body)
    return body


def execute(path, script):
    return request("POST", path + "/exec",
                   {"argv": ["sh", "-c", script], "timeout_ms": 30_000})


def wait_for(predicate, deadline):
    while monotonic() < deadline:
        if predicate():
            return monotonic()
        sleep(0.1)
    raise AssertionError("condition did not become true before deadline")


def run():
    storage = HOST["storage_path"]()
    assert require("GET", ROOT, 200)["items"] == [], "run on a dedicated empty fleet"
    paths = []

    def create():
        sandbox = require("POST", ROOT, 201, {"profile_id": "agent"})
        paths.append(ROOT + "/" + sandbox["id"])
        return paths[-1], sandbox["id"]

    try:
        victim, victim_id = create()
        survivor, survivor_id = create()
        before = HOST["sample"](storage, check=True)
        with ThreadPoolExecutor(max_workers=1) as pool:
            running = pool.submit(execute, victim, "exec sleep 30")
            wait_for(lambda: execute(victim, "true")[0] == 409, monotonic() + 3)
            started = monotonic()
            fault = HOST["inject"](argparse.Namespace(name="kill-vmm", sandbox=[victim_id]), storage)
            status, body = running.result(timeout=8)
            assert status == 410 and body["error"]["code"] == "sandbox_dead", (status, body)

        instance = fault["instance_id"]
        network = before["jails"][instance]["network"]

        def resources_cleared():
            after = HOST["sample"](storage, check=True)
            assert all(
                after["services"][unit]["pid"] == item["pid"]
                for unit, item in before["services"].items()
            ), "service restarted"
            reservation = require("GET", victim, 200)
            return (reservation["state"] == "dead"
                    and instance not in after["jails"]
                    and instance not in after["cgroups"]
                    and network["namespace"] not in after["netns"]
                    and network["namespace"] not in after["taps"]
                    and all(instance not in path for mount in after["mounts"] for path in mount[1:])
                    and network["host_dev"] not in after["host_veths"]
                    and all(vm["instance_id"] != instance for vm in after["node_diagnostics"]["instances"])
                    and victim_id not in after["sqlite"]["active"]
                    and after["sqlite"]["quick_check"] == ["ok"]
                    and survivor_id in after["sqlite"]["active"])

        cleaned = wait_for(resources_cleared, started + 30)
        assert execute(survivor, "true")[0] == 200
        for _ in range(3):
            fresh, _ = create()
            status, body = execute(fresh, "echo recovered > /tmp/pp-recovery; sync /tmp/pp-recovery")
            assert status == 200 and body["exit_code"] == 0, (status, body)
            require("DELETE", fresh, 204)
            paths.remove(fresh)
        recovered = monotonic()
        assert recovered - started <= 60
        print(json.dumps({"fault": "kill-vmm", "result": "pass",
                          "resource_cleanup_seconds": round(cleaned - started, 3),
                          "recovery_seconds": round(recovered - started, 3)}))
    finally:
        for path in reversed(paths):
            require("DELETE", path, 204)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--approve-faults", action="store_true", required=True)
    parser.add_argument("--approve-delete-created", action="store_true", required=True)
    parser.parse_args()
    run()
