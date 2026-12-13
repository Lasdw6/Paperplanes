#!/usr/bin/env python3
"""Exercise a stock live upgrade or two node restarts on a dedicated metal fixture."""

from __future__ import annotations

import argparse
import concurrent.futures
import http.client
import json
import os
import subprocess
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path
from uuid import uuid4

from hooks import now, upgrade, upgrade_instances

DEFAULT_MAX_COMMAND_GAP_MS = 30_000


def request(url, token, method, path, value=None, timeout=30):
    response = urllib.request.Request(
        url + path, method=method,
        headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json"},
        data=json.dumps(value).encode() if value is not None else None,
    )
    with urllib.request.urlopen(response, timeout=timeout) as reply:
        return json.load(reply) if reply.status != 204 else None


def command(url, token, sandbox, marker):
    start = now()
    try:
        reply = request(url, token, "POST", f"/v0/sandboxes/{sandbox}/exec", {
            "argv": ["sh", "-ec", "cat /proc/sys/kernel/random/boot_id; cat /root/upgrade-marker"],
            "timeout_ms": 2000,
        }, timeout=3)
        boot_id, observed = reply["stdout"].splitlines()
        if reply["exit_code"] == 0 and observed == marker:
            return {"started_ms": start, "finished_ms": now(), "boot_id": boot_id}
        error = "incorrect guest marker or exit status"
    except (OSError, ValueError, KeyError, http.client.HTTPException) as exc:
        error = str(exc)
    return {"started_ms": start, "finished_ms": now(), "error": error}


def command_gap(samples, phase):
    good = [sample for sample in samples if sample.get("boot_id")]
    before = [sample for sample in good if sample["finished_ms"] <= phase["started_ms"]]
    after = [sample for sample in good if sample["started_ms"] >= phase["finished_ms"]]
    if not before or not after:
        raise ValueError("Missing successful command samples bracketing the upgrade phase")
    interval = [sample for sample in good if before[-1]["finished_ms"] <= sample["finished_ms"] <= after[0]["finished_ms"]]
    return max(right["finished_ms"] - left["finished_ms"] for left, right in zip(interval, interval[1:]))


def phase_gaps(samples, rollback, forward):
    # A sample after the successor comes up cannot establish that the old
    # runtime served this guest after rollback.
    return {
        "rollback_max_command_gap_ms": command_gap(
            [row for row in samples if row["finished_ms"] <= forward["started_ms"]], rollback,
        ),
        "forward_max_command_gap_ms": command_gap(
            [row for row in samples if row["started_ms"] >= rollback["finished_ms"]], forward,
        ),
    }


def exceeded_command_gaps(sandboxes, limit, phases=("rollback", "forward")):
    return [
        {"sandbox_id": sandbox, "phase": phase, "gap_ms": vm[phase + "_max_command_gap_ms"]}
        for sandbox, vm in sandboxes.items()
        for phase in phases
        if vm.get(phase + "_max_command_gap_ms", 0) > limit
    ]


def wait_for_commands(sandboxes, since, baseline=None, timeout=30):
    until = time.monotonic() + timeout
    while True:
        observed = {}
        for sandbox, vm in sandboxes.items():
            for row in vm["commands"]:
                if (row["started_ms"] >= since and row.get("boot_id")
                        and (baseline is None or row["boot_id"] == baseline[sandbox]["boot_id"])):
                    observed[sandbox] = row
                    break
        if observed.keys() == sandboxes.keys():
            return observed
        if time.monotonic() >= until:
            raise ValueError("Could not verify guest marker and boot identity for every sandbox in this phase")
        time.sleep(0.25)


def restart_under_load(report, create_sandbox):
    sandboxes = report["sandboxes"]
    phases = report["node_restarts"] = {}
    installer = Path(__file__).resolve().parents[2] / "install" / "install.sh"
    probe_timeout = max(30, report["max_command_gap_ms"] / 1000)
    baseline = wait_for_commands(sandboxes, 0)
    original = upgrade_instances(installer, sandboxes.keys())
    for phase in ("first_restart", "second_restart"):
        if phase == "second_restart":
            added = create_sandbox()
            baseline[added] = wait_for_commands({added: sandboxes[added]}, 0)[added]
        before = upgrade_instances(installer, sandboxes.keys())
        if any(before[id] != identity for id, identity in original.items()):
            raise ValueError("A Firecracker identity changed between the restart attempts")
        wait_for_commands(sandboxes, now(), baseline)
        invocation = node_invocation()
        evidence = phases[phase] = {"before": before, "invocation_before": invocation, "started_ms": now()}
        result = subprocess.run(
            ["systemctl", "restart", "paperplanes-node.service"],
            capture_output=True, text=True, timeout=90,
        )
        evidence.update(finished_ms=now(), exit_code=result.returncode, stderr=result.stderr)
        if result.returncode:
            raise ValueError(f"The node restart failed in {phase}")
        evidence["invocation_after"] = node_invocation()
        if evidence["invocation_after"] == invocation:
            raise ValueError(f"Systemd did not replace the node invocation in {phase}")
        wait_for_commands(sandboxes, evidence["finished_ms"], baseline, timeout=probe_timeout)
        evidence["after"] = upgrade_instances(installer, sandboxes.keys())
        if evidence["after"] != before:
            raise ValueError(f"A Firecracker PID or process start time changed in {phase}")
        for vm in sandboxes.values():
            vm[phase + "_max_command_gap_ms"] = command_gap(vm["commands"], evidence)
    return tuple(phases)


def node_invocation():
    result = subprocess.run(
        ["systemctl", "show", "--property=InvocationID", "--value", "paperplanes-node.service"],
        check=True, capture_output=True, text=True, timeout=5,
    )
    value = result.stdout.strip()
    if not value or not value.strip("0"):
        raise ValueError("Systemd did not report an active node invocation")
    return value


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--config", type=Path, help="the same JSON config as hooks.py upgrade")
    mode.add_argument("--restart-node", action="store_true", help="restart the node twice and create a guest in between")
    parser.add_argument("--sandboxes", required=True, type=int)
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--approve-delete-created", action="store_true", required=True)
    parser.add_argument("--max-command-gap-ms", type=int, default=DEFAULT_MAX_COMMAND_GAP_MS,
                        help="maximum successful-command gap per sandbox per phase (default: %(default)s)")
    args = parser.parse_args()
    if os.geteuid() != 0 or args.sandboxes < 1 or args.out.exists():
        parser.error("run on a dedicated fixture as root, with a positive sandbox count and a new output path")
    if args.max_command_gap_ms < 1:
        parser.error("--max-command-gap-ms must be positive")
    url = os.environ.get("PP_BENCH_URL", "http://127.0.0.1:8080").rstrip("/")
    operate, admin = os.environ["PP_BENCH_OPERATE_TOKEN"], os.environ["PP_BENCH_ADMIN_TOKEN"]
    if args.config:
        config = json.loads(args.config.read_text())
        storage = Path("/var/lib/paperplanes/sandbox-dir").read_text().strip()
    if request(url, operate, "GET", "/v0/sandboxes")["items"]:
        parser.error("the fixture must start with an empty sandbox inventory")

    run_id = str(uuid4())
    report = {"run_id": run_id, "sandboxes": {}, "passed": False, "max_command_gap_ms": args.max_command_gap_ms}
    stop = threading.Event()

    def probe(sandbox, marker, samples):
        while not stop.is_set():
            samples.append(command(url, operate, sandbox, marker))
            stop.wait(0.25)

    with concurrent.futures.ThreadPoolExecutor(max_workers=args.sandboxes + int(args.restart_node)) as pool:
        def create_sandbox():
            sandbox = request(url, operate, "POST", "/v0/sandboxes", {
                "profile_id": "agent", "labels": {"bench.reliability.run": run_id},
            }, timeout=120)["id"]
            marker = str(uuid4())
            samples = []
            report["sandboxes"][sandbox] = {"commands": samples}
            result = request(url, operate, "POST", f"/v0/sandboxes/{sandbox}/exec", {
                "argv": ["sh", "-ec", f"printf '%s\\n' '{marker}' > /root/upgrade-marker"],
                "timeout_ms": 5000,
            })
            if result["exit_code"] != 0:
                raise ValueError(f"guest marker creation failed for {sandbox}")
            pool.submit(probe, sandbox, marker, samples)
            return sandbox

        try:
            for _ in range(args.sandboxes):
                create_sandbox()
            if args.restart_node:
                phases = restart_under_load(report, create_sandbox)
            else:
                baseline = wait_for_commands(report["sandboxes"], 0)

                def after_rollback(finished_ms):
                    return wait_for_commands(report["sandboxes"], finished_ms, baseline)

                report["upgrade"] = evidence = upgrade(config, {
                    "storage_dir": storage,
                    "active_sandboxes": [{"id": sandbox, "state": "running"} for sandbox in report["sandboxes"]],
                }, after_rollback=after_rollback)
                if not evidence["rollback_verified"] or not evidence["installed"]:
                    raise ValueError("the installer did not prove both rollback and upgrade")
                wait_for_commands(report["sandboxes"], evidence["active_to_ms"], baseline)
                phases = ("rollback", "forward")
                for vm in report["sandboxes"].values():
                    vm.update(phase_gaps(vm["commands"], evidence["rollback"], evidence["forward"]))
            stop.set()
            for vm in report["sandboxes"].values():
                vm["same_guest_boot"] = len({row["boot_id"] for row in vm["commands"] if "boot_id" in row}) == 1
            report["dropped_sandboxes"] = sum(not vm["same_guest_boot"] for vm in report["sandboxes"].values())
            report["command_gap_violations"] = exceeded_command_gaps(report["sandboxes"], args.max_command_gap_ms, phases)
            report["passed"] = report["dropped_sandboxes"] == 0 and not report["command_gap_violations"]
        except (OSError, ValueError, KeyError, RuntimeError, subprocess.SubprocessError) as error:
            report["error"] = str(error)
        finally:
            stop.set()

    report["cleanup_errors"] = {}
    for sandbox in report["sandboxes"]:
        try:
            request(url, admin, "DELETE", f"/v0/sandboxes/{sandbox}")
        except OSError as error:
            report["cleanup_errors"][sandbox] = str(error)
    report["passed"] = report["passed"] and not report["cleanup_errors"]
    with args.out.open("x") as output:
        json.dump(report, output, indent=2)
        output.write("\n")
    print(f"{'PASS' if report['passed'] else 'FAIL'} {args.out}")
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
