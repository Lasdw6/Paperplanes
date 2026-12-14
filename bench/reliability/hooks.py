#!/usr/bin/env python3
"""Time fault adapters or serve a loopback IMDSv2 Spot notice."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager, nullcontext
from datetime import datetime, timedelta, timezone
import hashlib
from http.client import HTTPConnection, HTTPException
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path, PurePosixPath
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


def monotonic_ms():
    return time.monotonic_ns() // 1_000_000


def run(argv, env=None):
    result = subprocess.run(argv, capture_output=True, text=True, timeout=90, env=env)
    if result.returncode:
        raise RuntimeError(f"{argv[0]} exited {result.returncode}: {result.stderr[-1024:]}")
    return result.stdout


def window(config, hold, verify=None):
    errors = (OSError, RuntimeError, subprocess.SubprocessError, ValueError)
    evidence = {}
    start = None
    try:
        run(config["apply"])
        start = now()
        # Evidence should come from inside the impaired path, while the runner
        # concurrently probes its usual data-plane endpoint.
        if verify or "verify" in config:
            try:
                evidence.update(verify() if verify else json.loads(run(config["verify"])))
            except errors as error:
                evidence["observation_error"] = str(error)
        time.sleep(max(0, hold - (now() - start) / 1000))
    except errors as error:
        evidence["apply_error"] = str(error)
    finally:
        end = now()
        try:
            run(config["restore"])
        except errors as error:
            evidence["restore_error"] = str(error)
    restored = "restore_error" not in evidence
    return {**evidence, "applied": start is not None, "restored": restored,
            "active_from_ms": start, "active_to_ms": end if restored else None,
            "restored_unix_ms": now() if restored else None}


def verify_remote_scripts(host, config, names):
    expected = config.get("remote_script_sha256")
    if expected is None:
        return
    for name in names:
        if not re.fullmatch(r"[0-9a-f]{64}", expected.get(name, "")):
            raise ValueError("Provide a SHA-256 digest for each remote script")
        command = shlex.join(["sudo", "-n", "sha256sum", "--", config[name]])
        output = run(["ssh", "-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "--", host, command])
        if output.split()[0] != expected[name]:
            raise ValueError("Remote hook script does not match its recorded SHA-256")


def runner_partition(config, context):
    marker = next((item for item in context["markers"] if item["role"] == "agent"), None)
    if not marker:
        return {"applied": False, "observation_error": "No eligible running agent marker sentinel"}
    host = config["host"]
    script = config["host_script"]
    token = config["marker_token_file"]
    if (not re.fullmatch(r"[a-zA-Z0-9_.@:-]+", host)
            or not all(PurePosixPath(path).is_absolute() for path in (script, token))):
        raise ValueError("Use the control SSH host and absolute marker helper and token paths")

    verify_remote_scripts(host, config, ["host_script"])

    def verify():
        start = now()
        remote = shlex.join(["sudo", "-n", "python3", "-B", script, "marker", marker["id"], token])
        evidence = json.loads(run(["ssh", "-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "--", host, remote]))
        return {"independent_probe": {**evidence, "started_ms": start, "finished_ms": now(),
                                      "route": "fixture loopback via control SSH"}}

    return window(config, context["hold_seconds"], verify)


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
            elif self.path == "/latest/meta-data/instance-id":
                self.send(200, b"i-00000000000000000")
            else:
                self.send(404)

        def log_message(self, *args):
            pass

    with ThreadingHTTPServer(("127.0.0.1", config.get("port", 0)), Handler) as server:
        evidence = {}
        start = None
        end = None
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            env = {**os.environ, "AWS_EC2_METADATA_SERVICE_ENDPOINT": f"http://127.0.0.1:{server.server_port}"}
            if "verify" in config:
                evidence = json.loads(run(config["verify"], env))
            start = now()
            time.sleep(hold)
            end = now()
        finally:
            server.shutdown()
            worker.join()
            if "restore" in config:
                run(config["restore"])
    return {**evidence, "notice": action, "polls": len(observed), "applied": True,
            "notice_observed": bool(observed) and evidence.get("drain_observed") is True,
            "active_from_ms": start, "active_to_ms": end, "restored": "restore" in config, "restored_unix_ms": now()}


def digest(path):
    with Path(path).open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def version_key(release):
    version = re.fullmatch(r"v([0-9]+)\.([0-9]+)\.([0-9]+)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?", release)
    if not version:
        raise ValueError("Use a versioned runtime release for the upgrade rehearsal")
    prerelease = version[4]
    labels = tuple((0, int(label)) if label.isdigit() else (1, label)
                   for label in prerelease.split(".")) if prerelease else ()
    return tuple(map(int, version.groups()[:3])), prerelease is None, labels


def upgrade_instances(installer, expected):
    mapping = json.loads(run([
        "python3", "-B", str(installer.with_name("upgrade_node.py")), "/etc/paperplanes/node.token",
    ]))
    if mapping.keys() != expected:
        raise ValueError("The node inventory does not match the full upgrade cohort")
    result = {}
    for sandbox, instance in mapping.items():
        cgroup = Path("/sys/fs/cgroup/paperplanes-vms") / instance / "cgroup.procs"
        processes = []
        for pid in cgroup.read_text().split():
            stat = Path("/proc") / pid / "stat"
            comm, fields = stat.read_text().rsplit(") ", 1)
            if comm.endswith("(firecracker"):
                processes.append({"pid": int(pid), "start_ticks": int(fields.split()[19])})
        if len(processes) != 1:
            raise ValueError(f"Expected exactly one Firecracker process for {sandbox}")
        result[sandbox] = {"instance_id": instance, **processes[0]}
    return result


def upgrade_attempt(command, inject):
    env = {**os.environ, "PAPERPLANES_TEST_FAIL_LIVE_UPGRADE": "after-health" if inject else ""}
    started = now()
    requested = monotonic_ms()
    with subprocess.Popen(command, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True) as installer:
        expired = False
        try:
            output, _ = installer.communicate(timeout=120)
        except subprocess.TimeoutExpired:
            expired = True
            installer.terminate()
            output, _ = installer.communicate()
    return {"started_ms": started, "finished_ms": now(), "started_monotonic_ms": requested,
            "finished_monotonic_ms": monotonic_ms(), "exit_code": installer.returncode,
            "timed_out": expired, "output": output[-16_384:]}


UPGRADE_CREDENTIAL_DIR = Path("/etc/paperplanes-bench/credentials")
GUEST_BOOT_ID = re.compile(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}")
BOOT_COMMAND = {"argv": ["cat", "/proc/sys/kernel/random/boot_id"], "timeout_ms": 2000}
UPGRADE_PROBE_TIMEOUT_MS = 30_000


def upgrade_api(config):
    configured_path = config["operate_token_file"]
    token_file = Path(configured_path)
    if (token_file.parent != UPGRADE_CREDENTIAL_DIR or token_file.name not in ("operate", "operate.token")
            or str(token_file) != configured_path or token_file.resolve() != token_file):
        raise ValueError("Provide the protected upgrade credential path under /etc/paperplanes-bench/credentials")
    token = token_file.read_text().strip()
    if not token or "\n" in token or "\r" in token:
        raise ValueError("Invalid local operate credential")
    port = config.get("api_port", 8080)
    if type(port) is not int or not 1 <= port <= 65535:
        raise ValueError("Invalid loopback API port for the upgrade probe")
    def call(sandbox_id, operation, body=None, timeout=5):
        client = HTTPConnection("127.0.0.1", port, timeout=timeout)
        try:
            client.request("POST", f"/v0/sandboxes/{sandbox_id}/{operation}",
                           body=None if body is None else json.dumps(body),
                           headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json"})
            reply = client.getresponse()
            if reply.status != 200:
                raise ValueError(f"Guest {operation} returned HTTP {reply.status} for {sandbox_id}")
            return json.loads(reply.read(16_384))
        finally:
            client.close()

    return call


def checked_guest_boot(reply, sandbox_id):
    boot_id = reply.get("stdout", "").strip()
    if reply.get("exit_code") != 0 or not GUEST_BOOT_ID.fullmatch(boot_id):
        raise ValueError(f"Could not observe guest boot ID for {sandbox_id}")
    return boot_id


class UpgradeProbes:
    def __init__(self, call, sandboxes):
        self.call = call
        self.samples = {sandbox: [] for sandbox in sandboxes}
        self.updated = threading.Condition()
        self.stop = threading.Event()

    def sample(self, sandbox):
        while not self.stop.is_set():
            requested = monotonic_ms()
            try:
                reply = self.call(sandbox, "exec", BOOT_COMMAND, timeout=2)
                boot = checked_guest_boot(reply, sandbox)
            except (OSError, HTTPException, ValueError):
                pass
            else:
                with self.updated:
                    self.samples[sandbox].append({"requested_ms": requested, "completed_ms": monotonic_ms(), "boot_id": boot})
                    self.updated.notify_all()
            self.stop.wait(0.25)

    def wait_after(self, since):
        deadline = since + UPGRADE_PROBE_TIMEOUT_MS
        with self.updated:
            while True:
                boots = {}
                for sandbox, samples in self.samples.items():
                    fresh = next((row for row in reversed(samples)
                                  if since <= row["requested_ms"] and row["completed_ms"] <= deadline), None)
                    if fresh:
                        boots[sandbox] = fresh["boot_id"]
                remaining = deadline - monotonic_ms()
                if len(boots) == len(self.samples) or remaining <= 0:
                    return boots
                self.updated.wait(remaining / 1000)

    def evidence(self):
        with self.updated:
            return {sandbox: list(samples) for sandbox, samples in self.samples.items()}


@contextmanager
def watch_upgrade_guests(config, sandboxes):
    if any(not GUEST_BOOT_ID.fullmatch(guest["id"]) or guest["state"] not in ("running", "paused") for guest in sandboxes):
        raise ValueError("Invalid sandbox in upgrade cohort")
    probes = UpgradeProbes(upgrade_api(config), [guest["id"] for guest in sandboxes])
    paused = []
    try:
        for guest in sandboxes:
            if guest["state"] == "paused":
                sandbox = guest["id"]
                paused.append(sandbox)
                if probes.call(sandbox, "resume").get("state") != "running":
                    raise ValueError(f"Could not resume {sandbox} before upgrade monitoring")
        with ThreadPoolExecutor(max_workers=len(sandboxes)) as pool:
            started = monotonic_ms()
            workers = [pool.submit(probes.sample, sandbox) for sandbox in probes.samples]
            try:
                probes.boots = probes.wait_after(started)
                if len(probes.boots) != len(sandboxes):
                    raise ValueError("Could not probe the complete upgrade cohort before installation")
                yield probes
            finally:
                probes.stop.set()
                for worker in workers:
                    worker.result()
    finally:
        unrestored = []
        for sandbox in paused:
            try:
                if probes.call(sandbox, "pause").get("state") != "paused":
                    unrestored.append(sandbox)
            except (OSError, HTTPException, ValueError):
                unrestored.append(sandbox)
        if unrestored:
            raise ValueError("Could not restore paused state for every monitored upgrade guest")


def upgrade(config, context, after_rollback=None):
    installer = Path(config["installer"])
    artifacts = Path(config["artifacts"])
    checksums = config["checksums_sha256"]
    release = config["release"]
    installed = Path("/usr/local/bin/paperplanes")
    release_file = Path("/var/lib/paperplanes/release")
    handoff_file = Path("/var/lib/paperplanes/node/upgrade-handoff.json")
    completed_file = handoff_file.with_name("upgrade-handoff.completed.json")

    def read_handoff():
        try:
            return json.loads(handoff_file.read_text())
        except FileNotFoundError:
            return json.loads(completed_file.read_text())
    before_version = release_file.read_text().strip()
    before_sha = digest(installed)
    if version_key(release) <= version_key(before_version):
        raise ValueError("Upgrade rehearsal requires a successor release newer than the baseline")
    active = context["active_sandboxes"]
    expected = {vm["id"] for vm in active}
    if (not expected or len(expected) != len(active) or
            not installer.is_absolute() or not artifacts.is_absolute()
            or digest(installer) != config["installer_sha256"] or digest(artifacts / "SHA256SUMS") != checksums):
        raise ValueError("Upgrade needs active work and an independently verified successor installer and artifacts")
    run(["sh", "-ec", 'cd "$1"; sha256sum --check --strict SHA256SUMS', "checksums", str(artifacts)])
    candidate_sha = digest(artifacts / "paperplanes")
    if candidate_sha == before_sha:
        raise ValueError("The successor binary matches the baseline")
    before = upgrade_instances(installer, expected)
    command = [
        "bash", str(installer), "--release", release, "--release-artifacts-dir", str(artifacts),
        "--release-checksums-sha256", checksums, "--sandbox-dir", context["storage_dir"],
    ]
    # The fixed-count fixture supplies its own continuous probes and readiness check.
    monitor = watch_upgrade_guests(config, active) if after_rollback is None else nullcontext()
    with monitor as probes:
        boots_before = probes.boots if probes else None
        rollback = upgrade_attempt(command, inject=True)
        rollback["restored_sha256"] = digest(installed)
        rollback["restored_version"] = release_file.read_text().strip()
        rollback["injected"] = "Injected live upgrade failure after verified reattachment." in rollback["output"]
        if rollback["injected"]:
            rollback["handoff"] = read_handoff()
            rollback["instances"] = upgrade_instances(installer, expected)
            if probes:
                rollback["guest_boot_ids"] = probes.wait_after(rollback["finished_monotonic_ms"])
        rollback_ok = (
            not rollback["timed_out"] and rollback["exit_code"] == 2 and rollback["injected"] and
            rollback["handoff"]["state"] == "rolled_back" and rollback["instances"] == before and
            rollback["restored_sha256"] == before_sha and rollback["restored_version"] == before_version and
            (not probes or rollback["guest_boot_ids"] == boots_before)
        )
        # The fixed-count fixture can require guest command evidence before the
        # successor installer is allowed to start.
        if rollback_ok and after_rollback:
            rollback["guest_probes"] = after_rollback(rollback["finished_ms"])
        forward = upgrade_attempt(command, inject=False) if rollback_ok else None
        after_version = release_file.read_text().strip()
        after_sha = digest(installed)
        after = {}
        boots_after = None
        if forward and forward["exit_code"] == 0:
            forward["handoff"] = read_handoff()
            after = upgrade_instances(installer, expected)
            if probes:
                boots_after = probes.wait_after(forward["finished_monotonic_ms"])
        return {
            "applied": True, "stock_installer": True, "active_from_ms": rollback["started_ms"],
            "active_to_ms": (forward or rollback)["finished_ms"],
            "installed": bool(forward and not forward["timed_out"] and forward["exit_code"] == 0
                              and after_version == release and after_sha == candidate_sha
                              and after == before and forward["handoff"]["state"] == "committed"
                              and (not probes or boots_after == boots_before)),
            "rollback_verified": rollback_ok, "rollback": rollback, "forward": forward,
            "before_version": before_version, "after_version": after_version, "candidate_version": release,
            "before_sha256": before_sha, "after_sha256": after_sha, "candidate_sha256": candidate_sha,
            "installer_sha256": config["installer_sha256"], "checksums_sha256": checksums,
            "active_sandboxes": active, "instances_before": before, "instances_after": after,
            "guest_boot_ids_before": boots_before, "guest_boot_ids_after": boots_after,
            **({"upgrade_probes": probes.evidence()} if probes else {}),
        }


def crash(config, context):
    host = config["host"]
    scripts = [config["host_script"], config["disk_check"]]
    if not re.fullmatch(r"[a-zA-Z0-9_.@:-]+", host) or any(not Path(path).is_absolute() for path in scripts):
        raise ValueError("Provide the dedicated SSH host and absolute installed script paths")
    verify_remote_scripts(host, config, ["host_script", "disk_check"])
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
        end = time.monotonic() + 30 * 60
        while time.monotonic() < end:
            try:
                new_boot = call(host_script, "boot-id", timeout=8)["boot_id"]
                if new_boot != boot:
                    platform_return = now()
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
    return {**result, **armed, "new_boot_id": new_boot, "platform_return_unix_ms": platform_return,
            "runtime_guard_released_unix_ms": now()}


def interrupted(signum, _frame):
    raise SystemExit(128 + signum)


def main():
    signal.signal(signal.SIGTERM, interrupted)
    if hasattr(signal, "SIGHUP"):
        signal.signal(signal.SIGHUP, interrupted)

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("window", "runner", "spot", "crash", "upgrade"))
    parser.add_argument("config", type=Path)
    args = parser.parse_args()
    config = json.loads(args.config.read_text())
    context = json.loads(os.environ["PP_RELIABILITY_CONTEXT"])
    if args.mode == "crash":
        result = crash(config, context)
    elif args.mode == "runner":
        result = runner_partition(config, context)
    elif args.mode == "upgrade":
        result = upgrade(config, context)
    else:
        result = window(config, context["hold_seconds"]) if args.mode == "window" else spot(config, context["hold_seconds"])
    print(json.dumps(result))


if __name__ == "__main__":
    main()
