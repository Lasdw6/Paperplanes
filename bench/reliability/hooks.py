#!/usr/bin/env python3
"""Time fault adapters or serve a loopback IMDSv2 Spot notice."""
import argparse
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import secrets
import signal
import subprocess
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
    try:
        run(config["apply"])
        start = now()
        # Evidence should come from inside the impaired path, while the runner
        # concurrently probes its usual data-plane endpoint.
        evidence = json.loads(run(config["verify"])) if "verify" in config else {}
        time.sleep(max(0, hold - (now() - start) / 1000))
    finally:
        run(config["restore"])
    return {**evidence, "applied": True, "active_from_ms": start, "active_to_ms": now()}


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


def interrupted(signum, _frame):
    raise SystemExit(128 + signum)


def main():
    signal.signal(signal.SIGTERM, interrupted)
    if hasattr(signal, "SIGHUP"):
        signal.signal(signal.SIGHUP, interrupted)

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("window", "spot"))
    parser.add_argument("config", type=Path)
    args = parser.parse_args()
    config = json.loads(args.config.read_text())
    context = json.loads(os.environ["PP_RELIABILITY_CONTEXT"])
    result = window(config, context["hold_seconds"]) if args.mode == "window" else spot(config, context["hold_seconds"])
    print(json.dumps(result))


if __name__ == "__main__":
    main()
