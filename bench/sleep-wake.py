#!/usr/bin/env python3
"""Measure same-host Firecracker sleep and wake over the standalone runtime API."""

import argparse
import concurrent.futures
import json
import math
import os
import threading
import time
import urllib.request
import uuid


def timed_request(base, token, sandbox, action, body=None):
    path = f"{base}/v0/sandboxes/{sandbox}/{action}"
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(
        path, data=data, headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json"}
    )
    before = time.monotonic()
    with urllib.request.urlopen(request, timeout=180) as response:
        result = json.load(response)
    return result, (time.monotonic() - before) * 1000


def summarize(samples):
    if not samples:
        return {"count": 0}
    ranked = sorted(samples)
    result = {"count": len(ranked)}
    for fraction in (50, 95, 99):
        result[f"p{fraction}"] = round(ranked[math.ceil(len(ranked) * fraction / 100) - 1], 2)
    return result


def sample_neighbour(base, token, sandbox, seconds, stop=None):
    end = time.monotonic() + seconds if seconds is not None else None
    samples = []
    while (stop is None or not stop.is_set()) and (end is None or time.monotonic() < end):
        result, elapsed_ms = timed_request(base, token, sandbox, "exec", {"argv": ["/bin/true"]})
        if result["exit_code"] != 0:
            raise RuntimeError("Neighbour health command failed")
        samples.append(elapsed_ms)
        time.sleep(0.05)
    return samples


def run(args, token):
    base = args.base.rstrip("/")
    request = lambda sandbox, action, body=None: timed_request(base, token, sandbox, action, body)
    baseline = sample_neighbour(base, token, args.neighbour, args.baseline_seconds)
    sleep_times, pause_times, wake_times = [], [], []
    images, neighbour_times = [], []
    expected_memory_bytes = args.memory_mib * 1024 ** 2
    maximum_state_bytes = 16 * 1024 ** 2
    with concurrent.futures.ThreadPoolExecutor(max_workers=len(args.sandbox) + 1) as pool:
        for _ in range(args.rounds):
            sleeping = list(pool.map(lambda sandbox: request(sandbox, "sleep", {}), args.sandbox))
            for result, elapsed_ms in sleeping:
                checkpoint = result["snapshot_bytes"]
                if result["power"] != "asleep" or not (
                    expected_memory_bytes < checkpoint <= expected_memory_bytes + maximum_state_bytes
                ):
                    raise RuntimeError("Sandbox checkpoint does not match the requested VM size")
                sleep_times.append(elapsed_ms)
                pause_times.append(result["pause_ms"])
                images.append(checkpoint)
            stop = threading.Event()
            neighbour = pool.submit(sample_neighbour, base, token, args.neighbour, None, stop)
            try:
                for result, elapsed_ms in pool.map(
                    lambda sandbox: request(sandbox, "wake", {"allow_memory_loss": False}), args.sandbox
                ):
                    if not result["memory_restored"]:
                        raise RuntimeError("Wake did not restore the checkpoint")
                    wake_times.append(elapsed_ms)
            finally:
                stop.set()
            neighbour_times.extend(neighbour.result())
    return {
        "host_label": args.host_label,
        "memory_mib": args.memory_mib,
        "concurrent_wakes": len(args.sandbox),
        "rounds": args.rounds,
        "snapshot_bytes": sorted(images),
        "sleep_request_ms": summarize(sleep_times),
        "paused_capture_ms": summarize(pause_times),
        "wake_request_ms": summarize(wake_times),
        "neighbour_baseline_exec_ms": summarize(baseline),
        "neighbour_during_wake_exec_ms": summarize(neighbour_times),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", required=True, help="Runtime base URL")
    parser.add_argument("--host-label", required=True, help="Instance type and storage configuration")
    parser.add_argument("--memory-mib", type=int, choices=(1024, 2048, 4096), required=True)
    parser.add_argument("--sandbox", type=uuid.UUID, action="append", required=True, help="Repeat for concurrent wakes")
    parser.add_argument("--neighbour", type=uuid.UUID, required=True)
    parser.add_argument("--rounds", type=int, default=30)
    parser.add_argument("--baseline-seconds", type=float, default=10)
    args = parser.parse_args()
    if args.rounds < 1 or args.baseline_seconds <= 0 or len(set(args.sandbox + [args.neighbour])) != len(args.sandbox) + 1:
        parser.error("Use distinct test sandboxes and positive sampling settings")
    token = os.environ.get("PP_BENCH_RUNTIME_TOKEN")
    if not token:
        parser.error("Set PP_BENCH_RUNTIME_TOKEN")
    print(json.dumps(run(args, token), indent=2))


if __name__ == "__main__":
    main()
