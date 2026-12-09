#!/usr/bin/env python3
"""Measure snapshot recovery and neighbour latency on disposable nodes."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import math
import os
from pathlib import Path
import subprocess
import threading
import time
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode
from urllib.request import Request, urlopen
from uuid import uuid4


MARKER = "/root/paperplanes-backup-marker"
PAYLOAD = "/root/paperplanes-backup-payload"
TOKEN_VARIABLES = ("PP_BACKUP_BENCH_SOURCE_TOKEN", "PP_BACKUP_BENCH_REPLACEMENT_TOKEN")
HOOK_ENV_VARIABLES = (
    "PATH", "LANG", "LANGUAGE", "LC_ALL", "LC_COLLATE", "LC_CTYPE",
    "LC_MESSAGES", "LC_MONETARY", "LC_NUMERIC", "LC_TIME",
)


class Runtime:
    def __init__(self, url, token, profile, run_id):
        self.url = url.rstrip("/")
        self.token = token
        self.profile = profile
        self.labels = {"bench.node-loss.run": run_id}

    def call(self, method, path, body=None, code=200, timeout=30):
        headers = {"Authorization": f"Bearer {self.token}"}
        if isinstance(body, bytes):
            headers["Content-Type"] = "application/octet-stream"
        elif body is not None:
            headers["Content-Type"] = "application/json"
            body = json.dumps(body).encode()
        try:
            with urlopen(Request(self.url + path, body, headers, method=method),
                         timeout=timeout) as response:
                if response.status != code:
                    raise RuntimeError(f"{method} {path} expected {code}, got {response.status}")
                result = response.read()
                if response.headers.get_content_type() == "application/json":
                    return json.loads(result)
                return result
        except HTTPError as error:
            raise RuntimeError(f"{method} {path} returned HTTP {error.code}") from None

    def create(self):
        return self.call("POST", "/v0/sandboxes",
                         {"profile_id": self.profile, "labels": self.labels}, 201)["id"]

    def delete(self, sandbox):
        self.call("DELETE", f"/v0/sandboxes/{sandbox}", code=204)

    def exec(self, sandbox, *argv):
        result = self.call("POST", f"/v0/sandboxes/{sandbox}/exec",
                           {"argv": argv, "timeout_ms": 120_000}, timeout=125)
        if result["exit_code"] != 0:
            raise RuntimeError(f"{argv[0]} exited {result['exit_code']} in sandbox {sandbox}")
        return result["stdout"]

    def marker(self, sandbox, value=None):
        path = f"/v0/sandboxes/{sandbox}/files?" + urlencode({"path": MARKER})
        if value is None:
            return self.call("GET", path)
        self.call("PUT", path, value, 204)
        self.exec(sandbox, "sync")

    def require_empty(self):
        if self.call("GET", "/v0/sandboxes")["items"]:
            raise RuntimeError("expected an empty disposable runtime")


def clock_ms():
    return time.monotonic_ns() / 1_000_000


def percentiles(values):
    values = sorted(values)
    return {
        "samples": len(values),
        "p50_ms": values[math.ceil(0.50 * len(values)) - 1] if values else None,
        "p99_ms": values[math.ceil(0.99 * len(values)) - 1] if values else None,
    }


def measure(runtime, neighbour, window):
    stop = threading.Event()
    lanes = {"create": [], "exec": []}
    errors = {"create": 0, "exec": 0}

    def lane(name):
        while not stop.is_set():
            started = clock_ms()
            try:
                if name == "create":
                    sandbox = runtime.create()
                    finished = clock_ms()
                    runtime.delete(sandbox)
                else:
                    runtime.exec(neighbour, "true")
                    finished = clock_ms()
                lanes[name].append((finished, finished - started))
            except (RuntimeError, OSError):
                errors[name] += 1
                stop.wait(0.1)

    started = clock_ms()
    with ThreadPoolExecutor(max_workers=2) as workers:
        pending = [workers.submit(lane, name) for name in lanes]
        try:
            result = window()
        finally:
            finished = clock_ms()
            stop.set()
            for worker in pending:
                worker.result()
    stats = {name: {**percentiles([latency for end, latency in samples if end <= finished]),
                    "errors": errors[name]} for name, samples in lanes.items()}
    return result, {"duration_ms": finished - started, **stats}


def capture(runtime, victim, max_seconds):
    requested = clock_ms()
    snapshot = runtime.call("POST", f"/v0/sandboxes/{victim}/snapshots", code=202)
    accepted = clock_ms()
    while snapshot["status"] == "pending" and clock_ms() < requested + max_seconds * 1000:
        time.sleep(0.1)
        snapshot = runtime.call("GET", f"/v0/snapshots/{snapshot['id']}")
    if snapshot["status"] != "complete":
        raise RuntimeError(f"snapshot status {snapshot['status']}, error {snapshot.get('error')}")
    return snapshot, requested, accepted


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n", encoding="utf-8")


def replacement_audit(hook, run_id, timeout):
    env = {name: os.environ[name] for name in HOOK_ENV_VARIABLES if name in os.environ}
    output = subprocess.check_output([str(hook), run_id], text=True, timeout=timeout, env=env)
    return json.loads(output)


def run(args, source, replacement, report):
    victim = neighbour = restored = None
    loss_requested = False
    try:
        source.require_empty()
        victim = source.create()
        neighbour = source.create()
        committed = f"before-capture {report['run_id']}\n".encode()
        source.marker(victim, committed)
        source.exec(victim, "dd", "if=/dev/urandom", f"of={PAYLOAD}", "bs=1M",
                    f"count={args.payload_mib}", "conv=fsync", "status=none")
        digest = source.exec(victim, "sha256sum", PAYLOAD).split()[0]
        _, report["baseline"] = measure(source, neighbour, lambda: time.sleep(args.baseline_seconds))
        (snapshot, capture_started, capture_accepted), report["export"] = measure(
            source, neighbour, lambda: capture(source, victim, args.timeout_seconds))
        report["snapshot"] = snapshot
        source.marker(victim, b"after-capture\n")
        if source.marker(victim) != b"after-capture\n":
            raise RuntimeError("source marker did not advance after capture")

        loss_requested = True
        fault_started = clock_ms()
        audit = replacement_audit(args.replace_hook, report["run_id"], args.timeout_seconds)
        write_json(args.out / "host-replacement-audit.json", audit)
        if (not audit.get("source_identity") or not audit.get("replacement_identity")
                or audit["source_identity"] == audit["replacement_identity"]
                or audit.get("source_storage_destroyed") is not True):
            raise RuntimeError("replacement hook did not identify loss of the source storage")

        try:
            source.call("GET", "/v0/healthz", timeout=3)
        except URLError:
            pass
        else:
            raise RuntimeError("source API still responds after the injected loss")
        replacement.require_empty()
        snapshot_id = snapshot["id"]
        ids = replacement.call("GET", "/v0/snapshots")
        while snapshot_id not in ids["items"] and ids.get("cursor"):
            ids = replacement.call("GET", "/v0/snapshots?" + urlencode({"cursor": ids["cursor"]}))
        if snapshot_id not in ids["items"]:
            raise RuntimeError("replacement node cannot discover the snapshot")
        restore_started = clock_ms()
        sandbox = replacement.call("POST", f"/v0/snapshots/{snapshot_id}/restore",
                                   code=201, timeout=args.timeout_seconds)
        restored = sandbox["id"]
        if restored == victim or sandbox["labels"] != source.labels:
            raise RuntimeError("restored sandbox identity or metadata is incorrect")
        if replacement.marker(restored) != committed:
            raise RuntimeError("restored marker does not match the pre-capture bytes")
        if replacement.exec(restored, "sha256sum", PAYLOAD).split()[0] != digest:
            raise RuntimeError("restored payload checksum differs from the original")
        verified = clock_ms()
        report.update({
            "rpo_ms_bounds": [fault_started - capture_accepted, fault_started - capture_started],
            "rto_ms": verified - fault_started,
            "restore_and_verify_ms": verified - restore_started,
            "restored_sandbox": restored,
            "verified_payload_sha256": digest,
            "acknowledged_post_capture_write_lost": True,
        })
        for name in ("create", "exec"):
            before = report["baseline"][name]
            during = report["export"][name]
            if before["samples"] < args.min_samples or during["samples"] < args.min_samples:
                raise RuntimeError(f"insufficient successful {name} samples")
            report["export"][name]["p99_change_percent"] = 100 * (during["p99_ms"] / before["p99_ms"] - 1)
        if any(report[window][lane]["errors"] for window in ("baseline", "export")
               for lane in ("create", "exec")):
            raise RuntimeError("neighbour exec or create/delete failed during measurement")
        report["result"] = "passed"
    finally:
        if restored is not None:
            replacement.delete(restored)
        if not loss_requested:
            for sandbox in (neighbour, victim):
                if sandbox is not None:
                    source.delete(sandbox)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source-url", required=True)
    parser.add_argument("--replacement-url", required=True)
    parser.add_argument("--replace-hook", type=Path, required=True)
    parser.add_argument("--profile", default="agent")
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--payload-mib", type=int, default=128)
    parser.add_argument("--baseline-seconds", type=int, default=30)
    parser.add_argument("--timeout-seconds", type=int, default=1800)
    parser.add_argument("--min-samples", type=int, default=20)
    parser.add_argument("--approve-node-loss", action="store_true")
    args = parser.parse_args()
    if not args.approve_node_loss or args.source_url.rstrip("/") == args.replacement_url.rstrip("/"):
        parser.error("requires two distinct disposable endpoints and --approve-node-loss")
    if not args.replace_hook.is_absolute() or not os.access(args.replace_hook, os.X_OK):
        parser.error("--replace-hook must be an absolute path to an executable")
    if (not 1 <= args.payload_mib <= 1024 or not 1 <= args.baseline_seconds <= 3600
            or not 10 <= args.timeout_seconds <= 7200 or not 1 <= args.min_samples <= 1000):
        parser.error("payload size, sampling duration, or timeout is out of range")
    tokens = [os.environ.get(name) for name in TOKEN_VARIABLES]
    if not all(tokens):
        parser.error("set both PP_BACKUP_BENCH_*_TOKEN environment variables")
    args.out.mkdir()
    report = {"run_id": str(uuid4()), "profile": args.profile, "payload_mib": args.payload_mib}
    source, replacement = [Runtime(url, token, args.profile, report["run_id"])
                           for url, token in zip((args.source_url, args.replacement_url), tokens)]
    try:
        run(args, source, replacement, report)
    except (ValueError, RuntimeError, OSError, subprocess.SubprocessError) as error:
        report.update(result="failed", error=str(error))
        raise
    finally:
        write_json(args.out / "report.json", report)


if __name__ == "__main__":
    main()
