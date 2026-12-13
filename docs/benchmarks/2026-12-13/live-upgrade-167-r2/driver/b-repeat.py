#!/usr/bin/env python3
"""Repeat the restart probe without a prior Firecracker death."""
from concurrent.futures import ThreadPoolExecutor
import contextlib
from pathlib import Path
import runpy
import subprocess
import traceback

work = Path(__file__).resolve().parent
probes = runpy.run_path(str(work / "probe-scenarios.py"))
globals().update({name: probes[name] for name in (
    "RAW", "NODE", "SERVER", "INSTALLER", "RUNNER", "OPERATE", "URL",
    "log_command", "install", "dump", "run", "state", "fresh_baseline", "create",
    "boots", "upgrade_instances", "sample", "measure", "until", "healthy",
    "identity", "catalog", "check_terminal", "delete_all",
) if name in probes})
runner = probes["runner"]


def restart(name, record, markers, expected_processes):
    result = record[name] = {"before": state()}
    with sample(markers) as samples:
        start = runner.now()
        systemctl = subprocess.run(["systemctl", "restart", NODE], text=True, capture_output=True, timeout=45)
        end = runner.now()
        result["systemctl"] = {"exit": systemctl.returncode, "stdout": systemctl.stdout, "stderr": systemctl.stderr,
                               "started_ms": start, "finished_ms": end}
        with contextlib.suppress(ValueError):
            result["ready"] = until(healthy, 24)
        result["after"] = state()
        result["catalog"] = catalog() if result.get("ready") else None

        def observe(sandbox):
            vm = expected_processes[sandbox]
            sample = runner.command(URL, OPERATE, sandbox, markers[sandbox])
            try:
                same_process = identity(vm["pid"]) == vm["start_ticks"]
            except (OSError, AssertionError, ValueError):
                same_process = False
            return {"same_firecracker_process": same_process, **sample}

        with ThreadPoolExecutor(max_workers=len(markers)) as threads:
            result["guests"] = dict(zip(markers, threads.map(observe, markers)))
        live = {sandbox for sandbox, row in result["guests"].items() if "boot_id" in row}
        if live:
            result["command_gaps"] = measure(samples, live, start, end)
        result["command_samples"] = {sand: list(rows) for sand, rows in samples.items()}
    dump("b-repeat", record)
    return result


def main():
    record = {"passed": False}
    cursor = run("journalctl", "-n", "1", "--show-cursor", "--no-pager").rsplit("-- cursor: ", 1)[-1]
    try:
        fresh_baseline("b-repeat", record)
        markers = create(15, "b-repeat")
        record["forward_exit"] = log_command("b-repeat-forward-install", install("B"))
        assert record["forward_exit"] == 0
        record["committed"] = state()
        check_terminal(record["committed"], "committed", "v0.1.0")
        record["boot_ids_before"] = old_boots = boots(markers)
        record["firecracker_before"] = before = upgrade_instances(INSTALLER, set(markers))
        first = restart("first_restart", record, markers, before)
        assert first.get("ready"), "The node did not automatically return to service after the first restart"
        surviving = {sand: marker for sand, marker in markers.items() if "boot_id" in first["guests"][sand]}
        fresh = create(1, "b-repeat-new")
        record["new_sandbox"] = new_boots = boots(fresh)
        combined = {**surviving, **fresh}
        record["firecracker_before_second"] = before_second = upgrade_instances(INSTALLER, set(combined))
        second = restart("second_restart", record, combined, before_second)
        record["passed"] = (
            first["systemctl"]["exit"] == 0 and second["systemctl"]["exit"] == 0
            and {sand: row.get("boot_id") for sand, row in first["guests"].items()} == old_boots
            and {sand: row.get("boot_id") for sand, row in second["guests"].items()} == {**old_boots, **new_boots}
            and all(row["same_firecracker_process"] for observation in (first, second) for row in observation["guests"].values())
        )
        if second.get("ready"):
            delete_all()
    except Exception:
        record["error"] = traceback.format_exc()
        print(record["error"], flush=True)
    finally:
        dump("b-repeat", record)
        for report, filters in (("systemd", ("-u", NODE, "-u", SERVER)), ("upgrade-journal", ("-t", "paperplanes-upgrade"))):
            output = run("journalctl", "--after-cursor", cursor, "--no-pager", "-o", "short-iso-precise", *filters, check=False)
            (RAW / f"b-repeat-{report}.log").write_text(output + "\n")
    print(f"b repeat: {'PASS' if record['passed'] else 'FAIL'}", flush=True)
    return 0 if record["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
