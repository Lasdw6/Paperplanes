#!/usr/bin/env python3
"""Run one AWS CLI command under the workstation lock. Activate only after approval."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import time


def invoke(args, region):
    import msvcrt

    lock_path = Path(os.environ["USERPROFILE"]) / ".t3" / "aws-serial.lock"
    flags = ["--profile", "pprplanes", "--region", region, "--no-cli-pager", "--output", "json"]
    with lock_path.open("a+b") as lock:
        lock.seek(0)
        while True:
            try:
                msvcrt.locking(lock.fileno(), msvcrt.LK_NBLCK, 1)
                break
            except OSError:
                time.sleep(1)
        try:
            result = subprocess.run(
                ["aws", *flags, *args], check=False, capture_output=True, text=True,
                timeout=90,
            )
        finally:
            lock.seek(0)
            msvcrt.locking(lock.fileno(), msvcrt.LK_UNLCK, 1)
    time.sleep(3)
    if result.returncode:
        # Error payloads can contain the account and private resource identifiers.
        raise SystemExit(f"AWS CLI {args[0]}/{args[1]} exited {result.returncode}")
    return result.stdout


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--region", default="us-east-2")
    parser.add_argument("--audit", action="store_true", help="Allow read-only inventory in other regions")
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    if len(command) < 2 or any(word.split("=")[0] in {
        "--profile", "--region", "--endpoint-url", "--no-sign-request", "--no-verify-ssl",
    } for word in command):
        parser.error("supply one AWS CLI service operation and its arguments")
    if args.region != "us-east-2" and not args.audit:
        parser.error("this run is planned for us-east-2")
    if args.audit and not command[1].startswith(("describe-", "get-", "list-")):
        parser.error("cross-region audit commands must be read-only")
    if os.environ.get("BENCH_AWS_GO") != "1":
        parser.error("the parent must approve Phase 2 before AWS access")
    if os.environ.get("BENCH_ONBOARDING_CLEAR") != "1":
        parser.error("wait for the parent to clear the Ohio onboarding window")
    expected = os.environ.get("BENCH_AWS_ACCOUNT", "")
    if len(expected) != 12 or not expected.isdecimal():
        parser.error("set BENCH_AWS_ACCOUNT from the private worklist rules")
    identity = json.loads(invoke(["sts", "get-caller-identity"], args.region))
    if identity.get("Account") != expected:
        raise SystemExit("AWS account check failed")
    print(invoke(command, args.region), end="")


if __name__ == "__main__":
    main()
