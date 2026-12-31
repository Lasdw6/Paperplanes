#!/usr/bin/env python3
"""Capture private rehearsal evidence and turn it into paid-run time windows."""

import argparse
from datetime import datetime
from hashlib import sha256
import json
from math import ceil, isfinite
from pathlib import Path


STARTS = ("small-cold", "small-warm", "standard-cold", "standard-warm")
CELLS = (*STARTS, "density-off", "density-on", "density-on-125")
DENSITY_COHORTS = {"c8i.2xlarge": 7, "c8i.8xlarge": 11, "c7i.metal-24xl": 16}
HOST_SETUP_SECONDS = 900
SHARED_SETUP_MINUTES = 20
UNSUPPORTED = "not supported yet on this size"


def seconds(value):
    if type(value) not in (float, int) or not isfinite(value) or value <= 0:
        raise ValueError("Dry timeline requires positive measured durations")
    return value


def capture(folder, cell):
    raw = (folder / "raw.jsonl").read_bytes()
    rows = [json.loads(line) for line in raw.splitlines()]
    summary_file = folder / "summary.json"
    summary = json.loads(summary_file.read_bytes())
    config, = (row for row in rows if row["kind"] in ("config", "density-config"))
    if not config.get("rehearsal"):
        raise ValueError("Expected build-box rehearsal output")
    started = datetime.fromisoformat(config.get("startedAt", config.get("scheduledAt"))).timestamp()
    total = seconds(summary_file.stat().st_mtime - started)
    result = {
        "rawSha256": sha256(raw).hexdigest(), "seconds": total,
        "cleanup": summary["sandboxCleanupVerified"], "completed": summary["completed"],
    }
    if cell in STARTS:
        if cell != f'{config["size"]}-{config["startMode"]}':
            raise ValueError("Startup evidence belongs to a different size or start mode")
        sample_starts = {
            row["observed"] for row in rows if row["kind"] == "observed-start" and row["group"] == "serial"
        }
        expected_start = config["startMode"]
        serial = [row for row in rows if row["kind"] == "sample" and row["group"] == "serial"]
        burst, = (row for row in rows if row["kind"] == "burst")
        burst_starts = [
            datetime.fromisoformat(row["startedAt"]).timestamp() for row in rows
            if row["kind"] == "sample" and row["group"] == "burst"
        ]
        wake = [row for row in rows if row["kind"] == "sample" and row["group"] == "sleep" and row.get("sleepProof")]
        if len(serial) < 3 or len(burst_starts) != 100 or not wake or expected_start not in sample_starts:
            raise ValueError(f"{cell} lacks serial, burst, observed startup or memory-wake evidence")
        starts = sorted(datetime.fromisoformat(row["startedAt"]).timestamp() for row in serial)
        serial_seconds = max(right - left for left, right in zip(starts, [*starts[1:], min(burst_starts)], strict=True))
        last_wake_start = datetime.fromisoformat(wake[-1]["startedAt"]).timestamp()
        result.update(serialSeconds=seconds(serial_seconds), burstSeconds=seconds(burst["wallMs"] / 1000),
                      wakeSeconds=seconds(summary_file.stat().st_mtime - last_wake_start),
                      observedStart=expected_start)
    else:
        expected_mode = "sleep-off" if cell == "density-off" else "sleep-on"
        if config["mode"] != expected_mode:
            raise ValueError("Density evidence belongs to a different sleep policy")
        cohorts = [row for row in rows if row["kind"] == "density" and row["idle"]]
        complete_probe = [
            row for row in cohorts if row.get("measured") and all(probe["ok"] for probe in row["idle"])
        ]
        if not complete_probe:
            raise ValueError(f"{cell} has no completed and verified post-idle command")
        first = complete_probe[0]
        before = first.get("schedulerBeforeIdle", {}).get("refusals", {}).get("abort_too_slow", 0)
        after = first.get("schedulerAfterIdle", {}).get("refusals", {}).get("abort_too_slow", 0)
        result.update(cohorts=len(complete_probe), refused=first.get("error", {}).get("code") ==
                      "density_sleep_capacity_limit" and after > before)
    return result


def unsupported_cells(report):
    cells = report["cells"]
    return {
        kind: {"density-sleep-on": UNSUPPORTED}
        for kind in DENSITY_COHORTS
        if cells["density-on-125" if kind == "c8i.2xlarge" else "density-on"].get("refused") is True
    }


def minutes(report):
    if report.get("version") != 1 or set(report.get("cells", {})) != set(CELLS):
        raise ValueError("A complete seven-cell rehearsal timeline is required")
    measurements = report["cells"]
    for name, row in measurements.items():
        digest = row.get("rawSha256", "")
        if len(digest) != 64 or any(character not in "0123456789abcdef" for character in digest):
            raise ValueError(f"{name} is missing its raw evidence digest")
        accepted_refusal = name in ("density-on-125", "density-on") and row.get("refused") is True
        if row.get("cleanup") is not True or (row.get("completed") is not True and not accepted_refusal):
            raise ValueError(f"{name} did not complete the required rehearsal")
    for cell in STARTS:
        if measurements[cell].get("observedStart") != cell.split("-")[1]:
            raise ValueError(f"{cell} has no observed startup matching its requested mode")
    # Scale the measured per-serial ceiling across 100 attempts, retain the full
    # burst and five wake trials, and keep time for setup/evidence outside the timers.
    startup = sum(max(seconds(row["seconds"]), 1.25 * (
        100 * seconds(row["serialSeconds"]) + seconds(row["burstSeconds"]) + 5 * seconds(row["wakeSeconds"])
    )) for row in (measurements[cell] for cell in STARTS))
    skipped = unsupported_cells(report)
    cohort = {
        name: max(100, 1.25 * seconds(measurements[name]["seconds"]) / seconds(measurements[name]["cohorts"]))
        for name in CELLS if name not in STARTS
    }
    approved = {
        kind: ceil((HOST_SETUP_SECONDS + startup + maximum * (cohort["density-off"] + (
            0 if kind in skipped else cohort["density-on-125" if kind == "c8i.2xlarge" else "density-on"]
        ))) / 60)
        for kind, maximum in DENSITY_COHORTS.items()
    }
    if any(window > 120 for window in approved.values()):
        raise ValueError("Dry timeline does not fit the approved two-hour host ceiling")
    return approved


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("timeline", type=Path)
    parser.add_argument("--capture", type=Path,
                        help="Directory with one subdirectory per rehearsal cell containing its raw and summary files")
    args = parser.parse_args()
    try:
        if args.capture:
            report = {"version": 1, "cells": {cell: capture(args.capture / cell, cell) for cell in CELLS}}
            with args.timeline.open("x", encoding="utf-8") as output:
                json.dump(report, output, indent=2)
                output.write("\n")
        else:
            report = json.loads(args.timeline.read_bytes())
        print(json.dumps({"hostMinutes": minutes(report), "unsupportedCells": unsupported_cells(report)}, indent=2))
    except (OSError, KeyError, TypeError, ValueError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
