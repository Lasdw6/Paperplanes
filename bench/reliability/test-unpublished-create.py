#!/usr/bin/env python3
"""Kill the API between CreateAndExec readiness and its HTTP response."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import runpy
from time import monotonic
from urllib.error import URLError
from uuid import uuid4

TOOLS = runpy.run_path(str(Path(__file__).with_name("test-kill-vmm.py")))
HOST = TOOLS["HOST"]
ROOT = TOOLS["ROOT"]
execute = TOOLS["execute"]
request = TOOLS["request"]
require = TOOLS["require"]
wait_for = TOOLS["wait_for"]


def run():
    assert require("GET", ROOT, 200)["items"] == [], "run on a dedicated empty fleet"
    storage = HOST["storage_path"]()
    survivor = require("POST", ROOT, 201, {"profile_id": "agent"})["id"]
    survivor_path = ROOT + "/" + survivor
    fresh = []
    victim = {}
    try:
        tag = str(uuid4())
        launch = {"sandbox": {"profile_id": "agent", "labels": {"bench.reliability.create": tag}},
                  "exec": {"argv": ["sleep", "30"], "timeout_ms": 30_000}}

        def ready():
            seen = HOST["sql_inventory"]()["active"]
            for sandbox, row in seen.items():
                if row["ready"] and row["labels"].get("bench.reliability.create") == tag:
                    victim["id"] = sandbox
                    return True
            return False

        with ThreadPoolExecutor(max_workers=1) as pool:
            response = pool.submit(request, "POST", ROOT + "/create-and-exec", launch)
            wait_for(ready, monotonic() + 15)
            assert not response.done(), "create response arrived before injecting the fault"
            # A second exec receives a busy response while the initial exec owns the slot.
            wait_for(lambda: execute(ROOT + "/" + victim["id"], "true")[0] == 409, monotonic() + 5)
            before = HOST["sample"](storage, check=True)
            instance = next(vm["instance_id"] for vm in before["node_diagnostics"]["instances"]
                            if vm["sandbox_id"] == victim["id"])
            started = monotonic()
            HOST["inject"](argparse.Namespace(name="kill-server"), storage)
            try:
                response.result(timeout=5)
            except (ConnectionError, URLError):
                pass
            else:
                raise AssertionError("create received a response after the server was killed")

        def reclaimed():
            after = HOST["sample"](storage, check=True)
            return (victim["id"] not in after["sqlite"]["active"]
                    and instance not in after["jails"]
                    and instance not in after["cgroups"]
                    and survivor in after["sqlite"]["active"]
                    and after["sqlite"]["quick_check"] == ["ok"]
                    and after["services"]["paperplanes-server"] is not None
                    and after["services"]["paperplanes-node"]["pid"]
                    == before["services"]["paperplanes-node"]["pid"])

        cleared = wait_for(reclaimed, started + 30)
        require("GET", ROOT + "/" + victim["id"], 404)
        assert execute(survivor_path, "true")[0] == 200
        for _ in range(3):
            sandbox = require("POST", ROOT, 201, {"profile_id": "agent"})["id"]
            path = ROOT + "/" + sandbox
            fresh.append(path)
            status, body = execute(path, "echo recovered > /tmp/pp-recovery; sync /tmp/pp-recovery")
            assert status == 200 and body["exit_code"] == 0, (status, body)
            require("DELETE", path, 204)
            fresh.remove(path)
        recovered = monotonic()
        assert recovered - started <= 30
        print(json.dumps({"fault": "kill-server-before-create-response", "result": "pass",
                          "resource_cleanup_seconds": round(cleared - started, 3),
                          "recovery_seconds": round(recovered - started, 3)}))
    finally:
        for path in [*fresh, survivor_path, *(ROOT + "/" + id for id in victim.values())]:
            status, body = request("DELETE", path)
            assert status in (204, 404), (path, status, body)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--approve-faults", action="store_true", required=True)
    parser.add_argument("--approve-delete-created", action="store_true", required=True)
    parser.parse_args()
    run()
