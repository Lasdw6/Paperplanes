#!/usr/bin/env python3
"""Exercise concurrent warm clone adoption within the calibrated cohort."""
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import shlex
import subprocess
import time
from urllib.error import HTTPError
from urllib.request import Request, urlopen
from uuid import uuid4

ROOT = Path.home() / "pp-test"
API = "http://127.0.0.1:18080/v0/sandboxes"
TOOLS = "/usr/local/libexec/paperplanes-bench/reliability/host.py"
LABEL = "bench.reliability.clone-init"
BATCH = str(uuid4())


def request(method, suffix="", data=None):
    token = os.environ["PP_BENCH_ADMIN_TOKEN" if method == "DELETE" else "PP_BENCH_OPERATE_TOKEN"]
    headers = {"Authorization": f"Bearer {token}"}
    if data is not None:
        headers["Content-Type"] = "application/json"
    if method == "POST" and not suffix:
        headers["Idempotency-Key"] = str(uuid4())
    message = Request(API + suffix, data=json.dumps(data).encode() if data is not None else None,
                      headers=headers, method=method)
    try:
        with urlopen(message, timeout=10) as response:
            return response.status, json.loads(response.read()) if response.status != 204 else None
    except HTTPError as response:
        return response.code, None


def instances():
    command = shlex.join(["sudo", "-n", "python3", "-B", TOOLS, "sample"])
    result = subprocess.run(["ssh", "-T", "rel13-metal", command], check=True, timeout=15,
                            capture_output=True, text=True)
    return json.loads(result.stdout)["node_diagnostics"]["instances"]


def inventory():
    status, data = request("GET")
    if status != 200 or not isinstance(data["items"], list):
        raise RuntimeError(f"Inventory unavailable: HTTP {status}")
    return data["items"]


def create():
    status, body = request("POST", data={"profile_id": "agent", "labels": {LABEL: BATCH}})
    if status != 201 or body["labels"].get(LABEL) != BATCH:
        raise RuntimeError(f"Clone create failed: HTTP {status}")
    return body["id"]


def machine_id(sandbox):
    status, body = request("POST", "/" + sandbox + "/exec",
                           {"argv": ["cat", "/etc/machine-id"], "timeout_ms": 5000})
    if status != 200 or body["exit_code"] != 0:
        raise RuntimeError(f"Clone guest initialization not verified: HTTP {status}")
    machine = body["stdout"].strip()
    if len(machine) != 32 or not all(character in "0123456789abcdef" for character in machine):
        raise RuntimeError("Clone machine ID failed format check")
    return machine


def cleanup():
    for sandbox in inventory():
        if sandbox.get("labels", {}).get(LABEL) == BATCH:
            status, _ = request("DELETE", "/" + sandbox["id"])
            if status not in (204, 404):
                raise RuntimeError(f"Clone cleanup failed: HTTP {status}")


def exercise(evidence):
    knee = json.loads((ROOT / "density/report.json").read_text())["knee"]["last_pass"]
    evidence["density_knee"] = knee
    if inventory():
        raise RuntimeError("Clone probe requires an empty dedicated fleet")
    if knee < 2:
        raise RuntimeError("Calibrated load did not permit concurrent clones")
    distinct_machine_ids = set()
    for _ in range(5):
        # Let stock maintenance refill the pool before taking its identity snapshot.
        deadline = time.monotonic() + 25
        available = set()
        while time.monotonic() < deadline:
            available = {vm["instance_id"] for vm in instances() if vm["internal"]}
            if len(available) >= 2:
                break
            time.sleep(0.5)
        width = min(knee, 4, len(available))
        if width < 2:
            raise RuntimeError("Observed stock warm pool did not supply two concurrent clones")
        try:
            with ThreadPoolExecutor(max_workers=width) as workers:
                ids = list(workers.map(lambda _: create(), range(width)))
                machines = list(workers.map(machine_id, ids))
            ownership = {vm["sandbox_id"]: vm["instance_id"] for vm in instances() if not vm["internal"]}
            adopted = {ownership[sandbox] for sandbox in ids if sandbox in ownership}
            reused = len(adopted & available)
            evidence["rounds"].append({"requested": width, "created": len(ids), "warm_adoptions": reused,
                                       "distinct_machine_ids": len(set(machines))})
            if reused != width or len(set(machines)) != width or distinct_machine_ids.intersection(machines):
                raise RuntimeError("Concurrent creates did not each adopt a distinct warm clone with a fresh guest identity")
            distinct_machine_ids.update(machines)
        finally:
            cleanup()
    if inventory():
        raise RuntimeError("Clone workload left inventory behind")


def main():
    evidence = {"method": "same installed fixture and runner, after density and before the soak",
                "rounds": []}
    try:
        exercise(evidence)
    except (OSError, subprocess.SubprocessError, RuntimeError, KeyError, ValueError) as error:
        evidence["error"] = str(error).splitlines()[0]
        passed = False
    else:
        passed = True
    result = {"passed": passed, "evidence": evidence}
    (ROOT / "clone-init.json").write_text(json.dumps(result, indent=2) + "\n")
    print(json.dumps(result))


if __name__ == "__main__":
    main()
