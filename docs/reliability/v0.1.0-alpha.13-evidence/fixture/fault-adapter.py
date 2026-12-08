#!/usr/bin/env python3
"""Fault adapters that address only the dedicated runner and test host."""
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import time
from urllib.request import urlopen

ROOT = Path.home() / "pp-test"
SSH = ["ssh", "-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "rel13-metal"]
HOST_TOOLS = "/usr/local/libexec/paperplanes-bench/reliability/host.py"


def now_ms():
    return time.time_ns() // 1_000_000


def remote(argv, data=None, timeout=25):
    return subprocess.run([*SSH, shlex.join(argv)], input=data, text=True,
                          capture_output=True, check=True, timeout=timeout).stdout


def unit(action, name):
    subprocess.run(["sudo", "-n", "systemctl", action, name], check=True, timeout=15)


def wait_for(predicate, seconds):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        try:
            if predicate():
                return True
        except (OSError, subprocess.SubprocessError):
            pass
        time.sleep(0.5)
    return False


def pilot_connected():
    command = ["sudo", "-n", "python3", "-c",
               f"import runpy; print(runpy.run_path({HOST_TOOLS!r})['pilot_connected']())"]
    return remote(command).strip() == "True"


def pilot_loss(hold):
    name = "pp-rel13-console.service"
    start = now_ms()
    end = start
    disconnected = False
    continuously_disconnected = False
    try:
        unit("stop", name)
        disconnected = wait_for(lambda: not pilot_connected(), 35)
        start = now_ms()
        continuously_disconnected = disconnected
        deadline = time.monotonic() + hold
        while time.monotonic() < deadline:
            if pilot_connected():
                continuously_disconnected = False
            time.sleep(2)
    finally:
        end = now_ms()
        unit("start", name)
    return {"applied": True, "active_from_ms": start, "active_to_ms": end,
            "control_plane_disconnected": continuously_disconnected,
            "control_plane_reconnected": wait_for(pilot_connected, 30),
            "method": "paused the isolated mTLS v0 gateway on the runner"}


def verify_independent_guest(context):
    sentinels = [item for item in context["markers"] if item["role"] == "agent"]
    for item in sentinels:
        output = remote(["bash", "pp-test/host-check.sh", "marker", item["id"], item["guest_path"]])
        result = json.loads(output)
        if result.get("exit_code") == 0 and result.get("stdout", "").split()[:1] == [item["seed_sha256"]]:
            return True
    return False


def runner_loss(context, hold):
    name = "pp-rel13-tunnel.service"
    start = now_ms()
    verified = False
    try:
        unit("stop", name)
        start = now_ms()
        try:
            with urlopen("http://127.0.0.1:18080/healthz", timeout=2):
                runner_failed = False
        except OSError:
            runner_failed = True
        verified = runner_failed and verify_independent_guest(context)
        time.sleep(max(0, hold - (now_ms() - start) / 1000))
    finally:
        end = now_ms()
        unit("start", name)
    return {"applied": True, "active_from_ms": start, "active_to_ms": end,
            "independent_probe_ok": verified,
            "method": "stopped only the runner API tunnel and authenticated a host-loopback marker read"}


def sqlite_fsync(hold):
    return json.loads(remote(["bash", "pp-test/host-check.sh", "sqlite-fsync", str(hold)],
                             timeout=hold + 50))


def upgrade():
    return {"applied": False, "installed": False, "stock_installer": False,
            "reason": "No newer release candidate staged at run start.",
            "before_version": "v0.1.0-alpha.13"}


def main():
    context = json.loads(os.environ["PP_RELIABILITY_CONTEXT"])
    hold = context["hold_seconds"]
    scenario = sys.argv[1]
    if scenario == "pilot-loss":
        result = pilot_loss(hold)
    elif scenario == "runner-loss":
        result = runner_loss(context, hold)
    elif scenario == "sqlite-fsync":
        result = sqlite_fsync(hold)
    elif scenario == "upgrade":
        result = upgrade()
    else:
        raise ValueError("unknown fixture fault adapter")
    print(json.dumps(result))


if __name__ == "__main__":
    main()
