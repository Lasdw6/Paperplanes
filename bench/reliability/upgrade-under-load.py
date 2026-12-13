#!/usr/bin/env python3
"""Exercise a stock live upgrade and injected rollback on a dedicated metal fixture."""

from __future__ import annotations

import argparse
import concurrent.futures
import http.client
import json
import os
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path
from uuid import uuid4

from hooks import now, upgrade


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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", required=True, type=Path, help="the same JSON config as hooks.py upgrade")
    parser.add_argument("--sandboxes", required=True, type=int)
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--approve-delete-created", action="store_true", required=True)
    args = parser.parse_args()
    if os.geteuid() != 0 or args.sandboxes < 1 or args.out.exists():
        parser.error("run on a dedicated fixture as root, with a positive sandbox count and a new output path")
    url = os.environ.get("PP_BENCH_URL", "http://127.0.0.1:8080").rstrip("/")
    operate, admin = os.environ["PP_BENCH_OPERATE_TOKEN"], os.environ["PP_BENCH_ADMIN_TOKEN"]
    config = json.loads(args.config.read_text())
    storage = Path("/var/lib/paperplanes/sandbox-dir").read_text().strip()
    if request(url, operate, "GET", "/v0/sandboxes")["items"]:
        parser.error("the fixture must start with an empty sandbox inventory")

    run_id = str(uuid4())
    report = {"run_id": run_id, "sandboxes": {}, "passed": False}
    stop = threading.Event()

    def probe(sandbox, marker, samples):
        while not stop.is_set():
            samples.append(command(url, operate, sandbox, marker))
            stop.wait(0.25)

    with concurrent.futures.ThreadPoolExecutor(max_workers=args.sandboxes) as pool:
        try:
            for _ in range(args.sandboxes):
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
            until = time.monotonic() + 30
            while not all(any(row.get("boot_id") for row in vm["commands"]) for vm in report["sandboxes"].values()):
                if time.monotonic() >= until:
                    raise ValueError("Could not establish successful pre-upgrade command samples")
                time.sleep(0.25)
            report["upgrade"] = evidence = upgrade(config, {
                "storage_dir": storage,
                "active_sandboxes": [{"id": sandbox, "state": "running"} for sandbox in report["sandboxes"]],
            })
            if not evidence["rollback_verified"] or not evidence["installed"]:
                raise ValueError("the installer did not prove both rollback and upgrade")
            until = time.monotonic() + 30
            while not all(any(row.get("boot_id") and row["started_ms"] >= evidence["active_to_ms"]
                              for row in vm["commands"]) for vm in report["sandboxes"].values()):
                if time.monotonic() >= until:
                    raise ValueError("Could not verify post-upgrade command success for all sandboxes")
                time.sleep(0.25)
            stop.set()
            for vm in report["sandboxes"].values():
                vm["same_guest_boot"] = len({row["boot_id"] for row in vm["commands"] if "boot_id" in row}) == 1
                for phase in ("rollback", "forward"):
                    vm[phase + "_max_command_gap_ms"] = command_gap(vm["commands"], evidence[phase])
            report["dropped_sandboxes"] = sum(not vm["same_guest_boot"] for vm in report["sandboxes"].values())
            report["passed"] = report["dropped_sandboxes"] == 0
        except (OSError, ValueError, KeyError, RuntimeError) as error:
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
