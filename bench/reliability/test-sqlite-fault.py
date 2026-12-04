#!/usr/bin/env python3
"""Exercise an I/O fault on the dedicated SQLite device-mapper volume."""
import argparse
import json
import os
from pathlib import Path
import runpy
from time import monotonic, sleep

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
    assert require("GET", ROOT, 200)["items"] == [], "run on a dedicated empty fleet"
    survivor = require("POST", ROOT, 201, {"profile_id": "agent"})["id"]
    victim = require("POST", ROOT, 201, {"profile_id": "agent"})["id"]
    paths = [ROOT + "/" + id for id in (survivor, victim)]
    survivor_path = paths[0]
    health = "/healthz"
    try:
        switched = False
        try:
            started = monotonic()
            switch(name, f"0 {sectors} error")
            switched = True
            result = request("POST", ROOT, {"profile_id": "agent"})
            if result[0] == 201:
                paths.append(ROOT + "/" + result[1]["id"])
            assert result[0] == 503 and result[1]["error"]["code"] == "storage_unavailable", result
            gated = monotonic()
            assert require("GET", health, 503)["status"] == "storage_unavailable"
            status, body = execute(survivor_path, "echo survived")
            assert status == 200 and body["stdout"] == "survived\n", (status, body)
            HOST["inject"](argparse.Namespace(name="kill-vmm", sandbox=[victim]), HOST["storage_path"]())
            sleep(max(0, hold - (monotonic() - started)))
        finally:
            if switched:
                switch(name, table)
        restored = monotonic()
        options = command("findmnt", "-n", "-o", "OPTIONS", "-T", str(state)).split(",")
        read_only = HOST["filesystem"](state)["read_only"] or "emergency_ro" in options
        if read_only:
            print(json.dumps({"fault": "sqlite-fsync", "result": "needs_operator",
                              "admission_closed_seconds": round(gated - started, 3),
                              "filesystem": "read-only after block device restoration"}))
            return False
        successes = 0
        while monotonic() - restored < 60:
            if request("GET", health)[0] != 200:
                sleep(0.25)
                continue
            status, body = request("POST", ROOT, {"profile_id": "agent"})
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
                assert require("GET", paths[1], 200)["state"] == "dead"
                assert HOST["sql_inventory"](True)["quick_check"] == ["ok"]
                print(json.dumps({"fault": "sqlite-fsync", "result": "pass",
                                  "admission_closed_seconds": round(gated - started, 3),
                                  "recovery_seconds": round(monotonic() - restored, 3)}))
                return True
        raise AssertionError("SQLite admission did not recover within 60 seconds")
    finally:
        for path in reversed(paths):
            status, body = request("DELETE", path)
            assert status in (204, 503), (status, body)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mapper", required=True)
    parser.add_argument("--hold", type=int, choices=range(5, 121), default=25, metavar="5-120")
    parser.add_argument("--approve-faults", action="store_true", required=True)
    parser.add_argument("--approve-delete-created", action="store_true", required=True)
    args = parser.parse_args()
    raise SystemExit(0 if run(args.mapper, args.hold) else 1)
