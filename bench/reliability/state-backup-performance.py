#!/usr/bin/env python3
"""Measure state backup against a disposable standalone runtime and S3 namespace."""

import argparse
import importlib.util
import os
from pathlib import Path
import time
from uuid import uuid4


spec = importlib.util.spec_from_file_location("node_loss", Path(__file__).with_name("node-loss.py"))
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)

MIB = 1024 * 1024


def run(args, report):
    runtime = gate.Runtime(args.url, os.environ[gate.TOKEN_VARIABLES[0]], args.profile,
                           report["run_id"])
    runtime.require_empty()
    sandboxes = []
    try:
        victim = runtime.create()
        sandboxes.append(victim)
        neighbour = runtime.create()
        sandboxes.append(neighbour)
        for change_mib in (None, 1, 32):
            size = args.payload_mib if change_mib is None else change_mib
            runtime.exec(victim, "dd", "if=/dev/urandom", f"of={gate.PAYLOAD}",
                         "bs=1M", f"count={size}", "conv=notrunc,fsync", "status=none")
            snapshot, started, accepted = gate.capture(runtime, victim, args.timeout_seconds)
            report["exports"].append({
                "change_mib": change_mib,
                "snapshot": snapshot["id"],
                "uploaded_bytes": snapshot["uploaded_bytes"],
                "capture_ms": accepted - started,
                "elapsed_ms": gate.clock_ms() - started,
            })
            gate.write_json(args.out, report)
            print(report["exports"][-1], flush=True)

        digest = runtime.exec(victim, "sha256sum", gate.PAYLOAD).split()[0]
        _, report["baseline"] = gate.measure(
            runtime, neighbour, lambda: time.sleep(args.baseline_seconds))

        def restore():
            restored = runtime.call("POST", f"/v0/snapshots/{snapshot['id']}/restore",
                                    code=201, timeout=args.timeout_seconds)
            sandboxes.append(restored["id"])
            runtime.exec(restored["id"], "true")
            return restored["id"]

        restored, stats = gate.measure(runtime, neighbour, restore)
        report["restore"] = {
            **stats,
            "payload_mib_s": args.payload_mib * 1000 / stats["duration_ms"],
        }
        if runtime.exec(restored, "sha256sum", gate.PAYLOAD).split()[0] != digest:
            raise RuntimeError("restored payload checksum differs from the source")
        report["verified_payload_sha256"] = digest
        if args.assert_incremental:
            full, small, large = report["exports"]
            if not (small["elapsed_ms"] * 5 < full["elapsed_ms"]
                    and small["elapsed_ms"] < large["elapsed_ms"]
                    and small["uploaded_bytes"] < large["uploaded_bytes"] < full["uploaded_bytes"]):
                raise RuntimeError("incremental export time or upload bytes did not scale")
    finally:
        gate.write_json(args.out, report)
        for sandbox in reversed(sandboxes):
            runtime.delete(sandbox)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", required=True)
    parser.add_argument("--profile", default="agent")
    parser.add_argument("--payload-mib", type=int, default=1024)
    parser.add_argument("--baseline-seconds", type=int, default=30)
    parser.add_argument("--timeout-seconds", type=int, default=1800)
    parser.add_argument("--assert-incremental", action="store_true")
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    if args.payload_mib < 128:
        parser.error("use a payload of at least 128 MiB")
    run(args, {"run_id": str(uuid4()), "payload_bytes": args.payload_mib * MIB, "exports": []})


if __name__ == "__main__":
    main()
