#!/usr/bin/env python3
"""Time fault adapters or serve a loopback IMDSv2 Spot notice."""
import argparse
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import secrets
import shlex
import signal
import subprocess
import sys
import threading
import time


def now():
    return time.time_ns() // 1_000_000


def run(argv, env=None):
    result = subprocess.run(argv, capture_output=True, text=True, timeout=90, env=env)
    if result.returncode:
        raise RuntimeError(f"{argv[0]} exited {result.returncode}: {result.stderr[-1024:]}")
    return result.stdout


def window(config, hold):
    errors = (OSError, RuntimeError, subprocess.SubprocessError, ValueError)
    evidence = {}
    start = None
    try:
        run(config["apply"])
        start = now()
        # Evidence should come from inside the impaired path, while the runner
        # concurrently probes its usual data-plane endpoint.
        if "verify" in config:
            try:
                evidence.update(json.loads(run(config["verify"])))
            except errors as error:
                evidence["observation_error"] = str(error)
        time.sleep(max(0, hold - (now() - start) / 1000))
    except errors as error:
        evidence["apply_error"] = str(error)
    finally:
        try:
            run(config["restore"])
        except errors as error:
            evidence["restore_error"] = str(error)
    restored = "restore_error" not in evidence
    return {**evidence, "applied": start is not None, "restored": restored,
            "active_from_ms": start, "active_to_ms": now() if restored else None}


def spot(config, hold):
    token = secrets.token_hex(16)
    action = {"action": "terminate", "time": (datetime.now(timezone.utc) + timedelta(seconds=120))
              .strftime("%Y-%m-%dT%H:%M:%SZ")}
    response = json.dumps(action).encode()
    observed = []

    class Handler(BaseHTTPRequestHandler):
        def send(self, status, data=b""):
            self.send_response(status)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_PUT(self):
            if self.path == "/latest/api/token" and self.headers.get("X-aws-ec2-metadata-token-ttl-seconds"):
                self.send(200, token.encode())
            else:
                self.send(404)

        def do_GET(self):
            if self.headers.get("X-aws-ec2-metadata-token") != token:
                self.send(401)
            elif self.path == "/latest/meta-data/spot/instance-action":
                observed.append(now())
                self.send(200, response)
            else:
                self.send(404)

        def log_message(self, *args):
            pass

    with ThreadingHTTPServer(("127.0.0.1", config.get("port", 0)), Handler) as server:
        start = now()
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            env = {**os.environ, "AWS_EC2_METADATA_SERVICE_ENDPOINT": f"http://127.0.0.1:{server.server_port}"}
            evidence = json.loads(run(config["verify"], env)) if "verify" in config else {}
            time.sleep(max(0, hold - (now() - start) / 1000))
        finally:
            server.shutdown()
            worker.join()
    return {**evidence, "notice": action, "polls": len(observed), "applied": True,
            "notice_observed": bool(observed) and evidence.get("drain_observed") is True,
            "active_from_ms": start, "active_to_ms": now()}


def crash(config, context):
    host = config["host"]
    scripts = [config["host_script"], config["disk_check"]]
    if not re.fullmatch(r"[a-zA-Z0-9_.@:-]+", host) or any(not Path(path).is_absolute() for path in scripts):
        raise ValueError("Provide the dedicated SSH host and absolute installed script paths")
    ssh = ["ssh", "-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "--", host]

    def call(script, *args, input_text=None, timeout=15):
        remote = shlex.join(["sudo", "-n", "python3", "-B", script, *args])
        result = subprocess.run([*ssh, remote], input=input_text, capture_output=True,
                                text=True, timeout=timeout, check=True)
        return json.loads(result.stdout)

    host_script, disk_check = scripts
    if not context["markers"] or call(host_script, "boot-id")["boot_id"] != context["boot_id"]:
        raise RuntimeError("Crash needs local durable markers and a matching host boot ID")
    run_id = context["run_id"]
    armed = {}
    try:
        armed = call(host_script, "crash-arm", run_id)
    except subprocess.TimeoutExpired:
        # SSH may lose the acknowledgement when the host resets.
        pass
    except subprocess.CalledProcessError as error:
        if error.returncode != 255:
            raise RuntimeError(f"Crash guard or injection failed: {error.stderr.strip()}") from error
    boot = armed.get("old_boot_id", context["boot_id"])
    try:
        end = time.monotonic() + 145
        while time.monotonic() < end:
            try:
                new_boot = call(host_script, "boot-id", timeout=8)["boot_id"]
                if new_boot != boot:
                    break
            except (subprocess.SubprocessError, ValueError, KeyError):
                pass
            time.sleep(2)
        else:
            raise RuntimeError("Host did not return with a different boot ID after crash injection")
        result = call(disk_check, "/dev/stdin", input_text=json.dumps(context), timeout=90)
    finally:
        original = sys.exception()
        try:
            call(host_script, "crash-restore", run_id)
        except Exception as cleanup:
            if original is None:
                raise
            original.add_note(f"Crash guard restore failed: {cleanup}")
    return {**result, **armed, "host_ready_unix_ms": now()}


def interrupted(signum, _frame):
    raise SystemExit(128 + signum)


def main():
    signal.signal(signal.SIGTERM, interrupted)
    if hasattr(signal, "SIGHUP"):
        signal.signal(signal.SIGHUP, interrupted)

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("window", "spot", "crash"))
    parser.add_argument("config", type=Path)
    args = parser.parse_args()
    config = json.loads(args.config.read_text())
    context = json.loads(os.environ["PP_RELIABILITY_CONTEXT"])
    if args.mode == "crash":
        result = crash(config, context)
    else:
        result = window(config, context["hold_seconds"]) if args.mode == "window" else spot(config, context["hold_seconds"])
    print(json.dumps(result))


if __name__ == "__main__":
    main()
