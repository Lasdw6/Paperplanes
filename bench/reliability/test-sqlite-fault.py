#!/usr/bin/env python3
"""Exercise an I/O fault on the dedicated SQLite device-mapper volume."""
import argparse
import json
import os
from pathlib import Path
import runpy
from time import monotonic, sleep
from http.client import HTTPException

TOOLS = runpy.run_path(str(Path(__file__).with_name("test-kill-vmm.py")))
HOST = TOOLS["HOST"]
ROOT = TOOLS["ROOT"]
command = HOST["command"]
execute = TOOLS["execute"]
request = TOOLS["request"]
require = TOOLS["require"]


def switch(name, table):
    command("dmsetup", "suspend", "--noflush", "--nolockfs", name)
    try:
        command("dmsetup", "reload", name, "--table", table)
    finally:
        command("dmsetup", "resume", name)


def probe(method, path, data=None, timeout=2):
    try:
        return request(method, path, data, timeout=timeout)
    except (OSError, HTTPException):
        return None, None


def run(name, hold):
    state = HOST["STATE"]
    HOST["separate_mount"](state)
    source = command("findmnt", "-n", "-o", "SOURCE", "-T", str(state))
    assert os.path.samefile(source, Path("/dev/mapper") / name), "only the SQLite mount may be faulted"
    assert not os.path.samefile(source, command("findmnt", "-n", "-o", "SOURCE", "-T",
                                                str(HOST["storage_path"]())))
    table = command("dmsetup", "table", name)
    start, sectors, target, *_ = table.split()
    assert start == "0" and target == "linear" and "\n" not in table
    original_mount = HOST["state_mount"]()
    assert original_mount and original_mount["fstype"] == "ext4" and original_mount["uuid"]
    assert original_mount["writable"], original_mount
    assert require("GET", ROOT, 200)["items"] == [], "run on a dedicated empty fleet"
    survivor = require("POST", ROOT, 201, {"profile_id": "agent"})["id"]
    victim = require("POST", ROOT, 201, {"profile_id": "agent"})["id"]
    paths = [ROOT + "/" + id for id in (survivor, victim)]
    survivor_path = paths[0]
    marker = "echo survived > /tmp/pp-sqlite-survivor; sync /tmp/pp-sqlite-survivor"
    assert execute(survivor_path, marker)[1]["exit_code"] == 0
    result = {"fault": "sqlite-fsync", "result": "fail", "mapper_restored": False,
              "first_writable_mount_seconds": None, "api_recovery_seconds": None}
    try:
        fault_error = None
        try:
            started = monotonic()
            switch(name, f"0 {sectors} error")
            status, body = probe("POST", ROOT, {"profile_id": "agent"})
            if status == 201:
                paths.append(ROOT + "/" + body["id"])
            assert status is None or (status == 503 and body["error"]["code"] == "storage_unavailable"), (status, body)
            result["admission_response"] = status
            result["admission_closed_seconds"] = round(monotonic() - started, 3)
            HOST["inject"](argparse.Namespace(name="kill-vmm", sandbox=[victim]), HOST["storage_path"]())
            sleep(max(0, hold - (monotonic() - started)))
        except Exception as error:
            fault_error = error
            result["fault_observation_error"] = str(error)
        finally:
            switch(name, table)
        restored = monotonic()
        result["mapper_restored"] = command("dmsetup", "table", name) == table
        assert result["mapper_restored"], "original device-mapper table was not restored"
        result["mount_after_mapper_restore"] = HOST["state_mount"]()
        successes = 0
        while monotonic() - restored < 60:
            mount = HOST["state_mount"]()
            if mount and mount["writable"]:
                assert mount["uuid"] == original_mount["uuid"] and mount["fstype"] == "ext4", mount
                if result["first_writable_mount_seconds"] is None:
                    result["first_writable_mount_seconds"] = round(monotonic() - restored, 3)
            health, _ = probe("GET", "/healthz")
            if health != 200:
                successes = 0
                sleep(0.25)
                continue
            assert mount and mount["writable"], "healthy API without its writable SQLite mount"
            status, body = probe("POST", ROOT, {"profile_id": "agent"}, timeout=5)
            if status != 201:
                successes = 0
                sleep(0.25)
                continue
            path = ROOT + "/" + body["id"]
            paths.append(path)
            status, body = execute(path, "echo recovered > /tmp/pp-recovery; sync /tmp/pp-recovery")
            if status == 200 and body["exit_code"] == 0:
                successes += 1
            else:
                successes = 0
            require("DELETE", path, 204)
            paths.remove(path)
            if successes == 3:
                result["api_recovery_seconds"] = round(monotonic() - restored, 3)
                assert result["api_recovery_seconds"] <= 60
                if fault_error:
                    raise fault_error
                assert require("GET", paths[1], 200)["state"] == "dead"
                status, body = execute(survivor_path, "cat /tmp/pp-sqlite-survivor")
                assert status == 200 and body["stdout"] == "survived\n", (status, body)
                result["quick_check"] = HOST["sql_inventory"](True)["quick_check"]
                assert result["quick_check"] == ["ok"]
                result["result"] = "pass"
                return True
        raise AssertionError("SQLite admission did not recover within 60 seconds")
    finally:
        print(json.dumps(result), flush=True)
        for path in reversed(paths):
            status, body = probe("DELETE", path)
            assert status in (None, 204, 503), (status, body)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mapper", required=True)
    parser.add_argument("--hold", type=int, choices=range(5, 121), default=25, metavar="5-120")
    parser.add_argument("--approve-faults", action="store_true", required=True)
    parser.add_argument("--approve-delete-created", action="store_true", required=True)
    args = parser.parse_args()
    raise SystemExit(0 if run(args.mapper, args.hold) else 1)
