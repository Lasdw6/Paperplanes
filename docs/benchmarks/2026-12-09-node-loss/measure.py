#!/usr/bin/env python3
"""Run the AWS cohorts with the node-loss gate's standalone API client."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from datetime import datetime, timezone
import importlib.util
import json
from pathlib import Path
import re
import shlex
import socket
import subprocess
import threading
import time
from urllib.error import URLError

from aws_fixture import Fixture, dump


GATE_PATH = Path(__file__).resolve().parents[3] / "bench/reliability/node-loss.py"
spec = importlib.util.spec_from_file_location("paperplanes_node_loss", GATE_PATH)
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)
MIB = 1024 ** 2
GIB = 1024 ** 3
PAYLOADS = {"1g": 1024, "10g": 10240, "dev": None}
DEFAULT_RATE = 16
RAISED_RATE = 31
VICTIM_PROFILE = "node-loss-warm"
SCHEDULE = 300
STOP_TIMEOUT = 900
BOOT_TIMEOUT = 1500
TRANSFER_TIMEOUT = 1800
MARKER = "/root/node-loss-writes"


def unix_ms():
    return time.time_ns() // 1_000_000


def clock_ms():
    return time.monotonic_ns() / 1_000_000


def utc():
    return datetime.now(timezone.utc).isoformat()


class Runtime(gate.Runtime):
    def call(self, method, path, body=None, code=200, timeout=30):
        attempts = 4 if method == "GET" and path.startswith("/v0/snapshots") else 1
        for attempt in range(attempts):
            try:
                return super().call(method, path, body, code, timeout)
            except OSError:
                if attempt == attempts - 1:
                    raise
                time.sleep(0.5)

    def exec(self, sandbox, *argv):
        result = self.call("POST", f"/v0/sandboxes/{sandbox}/exec",
                           {"argv": argv, "timeout_ms": 300_000}, timeout=310)
        if result["exit_code"] != 0:
            raise RuntimeError(f"{argv[0]} exited {result['exit_code']}: {result.get('stderr', '')[-2000:]}")
        return result["stdout"]


class Host:
    def __init__(self, fixture, name, work, token):
        self.id = fixture.state[name]["id"]
        self.work = work
        self.ssh_key = (work.parent if fixture.state.get("lane") else work) / "ssh"
        self.token = token
        self.name = name
        self.ip = None
        self.tunnel = None
        self.runtime = None

    def describe(self, fixture):
        reservations = fixture.ec2.describe_instances(InstanceIds=[self.id])["Reservations"]
        instance = reservations[0]["Instances"][0]
        if {tag["Key"]: tag["Value"] for tag in instance["Tags"]}.get("PaperplanesNodeLoss") != fixture.name:
            raise RuntimeError(f"fixture tag does not match on {self.id}")
        return instance

    def ssh_args(self):
        return [
            "ssh", "-i", str(self.ssh_key), "-o", "BatchMode=yes", "-o", "ConnectTimeout=4",
            "-o", "StrictHostKeyChecking=accept-new", "-o", f"UserKnownHostsFile={self.work / 'hosts'}",
            "-o", f"HostKeyAlias={self.id}",
        ]

    def remote(self, command, timeout=75):
        result = subprocess.run([*self.ssh_args(), f"ubuntu@{self.ip}", command],
                                capture_output=True, text=True, timeout=timeout)
        if result.returncode:
            raise RuntimeError(f"{self.name} command failed ({result.returncode}): {result.stderr[-3000:]}")
        return result.stdout

    def close(self):
        if self.tunnel is not None:
            self.tunnel.terminate()
            self.tunnel.wait(timeout=5)
            self.tunnel = None

    def connect(self, fixture, requested_ms=None):
        self.close()
        begin = clock_ms() if requested_ms is None else requested_ms
        # Allocation retries contribute to the provisioning metric. Once EC2
        # accepts a new launch, give the instance a full boot timeout.
        limit = clock_ms() + BOOT_TIMEOUT * 1000
        while clock_ms() < limit:
            instance = self.describe(fixture)
            self.ip = instance.get("PublicIpAddress")
            if self.ip:
                try:
                    self.remote("true", timeout=8)
                    break
                except (RuntimeError, subprocess.TimeoutExpired):
                    pass
            time.sleep(4)
        else:
            raise RuntimeError(f"{self.name} SSH did not become ready")
        ssh_ready = clock_ms()
        ssh_ready_unix_ms = unix_ms()
        while clock_ms() < limit:
            try:
                self.remote("test -f /opt/node-loss/ready", timeout=8)
                break
            except (RuntimeError, subprocess.TimeoutExpired):
                time.sleep(8)
        else:
            raise RuntimeError(f"{self.name} runtime installer did not become ready")
        with socket.socket() as local:
            local.bind(("127.0.0.1", 0))
            port = local.getsockname()[1]
        self.tunnel = subprocess.Popen([
            *self.ssh_args(), "-NT", "-o", "ExitOnForwardFailure=yes", "-o", "ServerAliveInterval=2",
            "-o", "ServerAliveCountMax=10", "-L", f"127.0.0.1:{port}:127.0.0.1:8080", f"ubuntu@{self.ip}",
        ], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.url = f"http://127.0.0.1:{port}"
        self.runtime = Runtime(self.url, self.token, VICTIM_PROFILE, "preflight")
        self.wait_healthy(limit)
        ec2_launch_ms = instance["LaunchTime"].timestamp() * 1000
        return {"instance_id": self.id, "instance_type": instance["InstanceType"],
                "purchase_option": instance.get("InstanceLifecycle", "on-demand"),
                "ssh_ready_ms": ssh_ready - begin, "api_ready_ms": clock_ms() - begin,
                "ec2_launch_to_ssh_ready_ms": ssh_ready_unix_ms - ec2_launch_ms,
                "ec2_launch_to_api_ready_ms": unix_ms() - ec2_launch_ms,
                "boot_id": self.remote("cat /proc/sys/kernel/random/boot_id").strip()}

    def wait_healthy(self, limit):
        while clock_ms() < limit:
            try:
                health = self.runtime.call("GET", "/v0/healthz", timeout=2)
                if health.get("status") in ("ok", "healthy", "ready"):
                    return health
            except (RuntimeError, OSError):
                pass
            time.sleep(1)
        raise RuntimeError(f"{self.name} API did not become healthy")

    def configure(self, run_id, prefix, cap, interval=0, on_stop=False):
        self.runtime.require_empty()
        command = (
            r"sed -i '/^PP_BACKUP_\(PREFIX\|MIB_PER_SECOND\|INTERVAL_SECONDS\|ON_STOP\)=/d' "
            "/etc/paperplanes/node.env; "
            f"printf '%s\\n' PP_BACKUP_PREFIX={prefix} PP_BACKUP_MIB_PER_SECOND={cap} "
            f"PP_BACKUP_INTERVAL_SECONDS={interval} PP_BACKUP_ON_STOP={str(on_stop).lower()} "
            ">> /etc/paperplanes/node.env; "
            "systemctl restart paperplanes-node.service paperplanes-server.service"
        )
        self.remote(f"sudo bash -ec {shlex.quote(command)}", timeout=330)
        self.runtime = Runtime(self.url, self.token, VICTIM_PROFILE, run_id)
        self.wait_healthy(clock_ms() + 60_000)
        return self.runtime


def payload(runtime, victim, kind):
    if PAYLOADS[kind] is not None:
        for offset in range(0, PAYLOADS[kind], 1024):
            runtime.exec(victim, "dd", "if=/dev/urandom", f"of={gate.PAYLOAD}", "bs=1M",
                         "count=1024", f"seek={offset}", "conv=notrunc,fsync", "status=none")
        digest = runtime.exec(victim, "sha256sum", gate.PAYLOAD).split()[0]
        return {"bytes": PAYLOADS[kind] * MIB, "sha256": digest}
    runtime.exec(victim, "mkdir", "-p", "/root/workspace")
    runtime.exec(victim, "tar", "-xzf", "/opt/node-loss-dev.tar.gz", "-C", "/root/workspace")
    runtime.exec(victim, "sync")
    return {"bytes": int(runtime.exec(victim, "du", "-sb", "/root/workspace").split()[0]),
            "files": int(runtime.exec(victim, "sh", "-c", "cd /root/workspace; wc -l < .node-loss-checksums"))}


def verify_payload(runtime, victim, kind, expected):
    if kind == "dev":
        runtime.exec(victim, "sh", "-ec", "cd /root/workspace && sha256sum --quiet -c .node-loss-checksums")
        assert int(runtime.exec(victim, "du", "-sb", "/root/workspace").split()[0]) == expected["bytes"]
    else:
        assert runtime.exec(victim, "sha256sum", gate.PAYLOAD).split()[0] == expected["sha256"]


def latency(runtime, neighbour, operation):
    # Both lanes use the same SSH tunnel. The exec lane offers at most 10/s.
    stop = threading.Event()

    def sample(lane):
        records = []
        while not stop.is_set():
            started = clock_ms()
            result = {"start_ms": started - begin}
            try:
                if lane == "create":
                    sandbox = runtime.create()
                    ended = clock_ms()
                    runtime.delete(sandbox)
                else:
                    runtime.exec(neighbour, "true")
                    ended = clock_ms()
                result["latency_ms"] = ended - started
            except (RuntimeError, OSError) as error:
                result["error"] = str(error)
            records.append(result)
            if lane == "exec":
                stop.wait(max(0, 0.1 - (clock_ms() - started) / 1000))
        return records

    begin = clock_ms()
    with ThreadPoolExecutor(max_workers=2) as workers:
        pending = {lane: workers.submit(sample, lane) for lane in ("create", "exec")}
        try:
            value = operation()
        finally:
            duration = clock_ms() - begin
            stop.set()
    results = {}
    for lane, worker in pending.items():
        records = worker.result()
        values = [item["latency_ms"] for item in records if "latency_ms" in item
                  and item["start_ms"] + item["latency_ms"] <= duration]
        results[lane] = {**gate.percentiles(values), "errors": sum("error" in x for x in records),
                         "raw": records}
    return value, {"duration_ms": duration, **results}


def snapshot_details(fixture, prefix, snapshot, estimate_cost=True):
    key = f"{prefix}/v1/manifests/{snapshot['id']}.json"
    response = fixture.s3.get_object(Bucket=fixture.bucket, Key=key)
    assert response["ServerSideEncryption"] == "AES256"
    data = json.load(response["Body"])
    chunks = data["chunks"]
    unique = len({item["sha256"] for item in chunks})
    details = {**snapshot, "manifest_bytes": response["ContentLength"],
               "manifest_last_modified": response["LastModified"].isoformat(),
               "sse": response["ServerSideEncryption"],
               "chunk_references": len(chunks), "unique_chunk_references": unique}
    if not estimate_cost:
        return details
    chunk_bytes = snapshot["uploaded_bytes"]
    puts = chunk_bytes // (4 * MIB) + 3
    # One HEAD per referenced chunk, GET+PUT at registration and release,
    # plus the manifest PUT. Retries, reconciliation and observer API calls
    # are outside this source-derived estimate.
    reads = len(chunks) + 2
    bytes_stored = chunk_bytes + response["ContentLength"]
    return {**details,
            "estimated_s3_puts": puts, "estimated_s3_gets_or_heads": reads,
            "estimated_s3_request_usd": puts * 0.005 / 1000 + reads * 0.0004 / 1000,
            "marginal_storage_bytes": bytes_stored,
            "estimated_s3_storage_usd_per_month": bytes_stored / GIB * 0.023}


def overwrite_payload(runtime, victim, kind, count):
    script = """
import os
from pathlib import Path
import sys

kind, synthetic_path, count = sys.argv[1:]
remaining = int(count)
if kind == 'dev':
    files = sorted(path for path in Path('/root/workspace/target').rglob('*')
                   if not path.is_symlink() and path.is_file())
    files.sort(key=lambda path: path.stat().st_size, reverse=True)
else:
    files = [Path(synthetic_path)]

for path in files:
    if not remaining:
        break
    changed = min(remaining, path.stat().st_size)
    if not changed:
        continue
    with path.open('r+b', buffering=0) as file:
        while changed:
            block = os.urandom(min(changed, 1024 ** 2))
            written = file.write(block)
            if written != len(block):
                raise OSError(f'short write in {path}')
            changed -= written
            remaining -= written
        os.fsync(file.fileno())
if remaining:
    raise ValueError(f'payload has {remaining} fewer writable bytes than requested')
"""
    runtime.exec(victim, "python3", "-c", script, kind, gate.PAYLOAD, str(count))


def manual(work, host, run_id, kind, cap, destination, churn_percent=0):
    prefix = f"benchmark/{run_id}/manual-{cap}"
    runtime = host.configure(run_id, prefix, cap)
    victim = runtime.create()
    neighbour_runtime = Runtime(host.url, host.token, "agent", run_id)
    neighbour = neighbour_runtime.create()
    try:
        result = {"kind": kind, "configured_cap_mib_s": cap, "payload": payload(runtime, victim, kind)}
        _, result["baseline"] = latency(neighbour_runtime, neighbour, lambda: time.sleep(60))
        dump(destination, result)
        phases = ["full"]
        if cap == DEFAULT_RATE:
            phases.append("incremental")
            if churn_percent:
                phases.append("churn")
        for label in phases:
            changed_bytes = None
            if label == "incremental":
                runtime.exec(victim, "dd", "if=/dev/urandom", "of=/root/node-loss-small-change",
                             "bs=1M", "count=1", "conv=fsync", "status=none")
                changed_bytes = MIB
            elif label == "churn":
                changed_bytes = result["payload"]["bytes"] * churn_percent // 100
                overwrite_payload(runtime, victim, kind, changed_bytes)
            (snapshot, begin, accepted), stats = latency(
                neighbour_runtime, neighbour, lambda: gate.capture(runtime, victim, TRANSFER_TIMEOUT),
            )
            data = snapshot_details(Fixture(work), prefix, snapshot, estimate_cost=not churn_percent)
            data["observed_ms"] = stats["duration_ms"]
            data["capture_ack_ms"] = accepted - begin
            data["uploaded_mib_s"] = snapshot["uploaded_bytes"] / MIB / (stats["duration_ms"] / 1000)
            result[label] = {"snapshot": data, "neighbours": stats}
            if churn_percent and changed_bytes is not None:
                result[label]["guest_bytes_written"] = changed_bytes
            dump(destination, result)
            print(f"{run_id} manual {cap} {label} {data['observed_ms'] / 1000:.2f}s", flush=True)
    finally:
        neighbour_runtime.delete(neighbour)
        runtime.delete(victim)


def wait_for_manifest(runtime, victim, after_ms, timeout=TRANSFER_TIMEOUT):
    seen = set()
    expires = clock_ms() + timeout * 1000
    while clock_ms() < expires:
        ids = runtime.call("GET", "/v0/snapshots")
        for snapshot_id in ids["items"]:
            if snapshot_id in seen:
                continue
            snapshot = runtime.call("GET", f"/v0/snapshots/{snapshot_id}")
            if snapshot["source"]["id"] == victim and snapshot["captured_at_ms"] >= after_ms:
                return snapshot
            seen.add(snapshot_id)
        if ids.get("cursor"):
            raise RuntimeError("unexpected pagination in a fresh recovery prefix")
        time.sleep(1)
    raise RuntimeError("no committed snapshot after payload preparation or stop")


def append_marker(runtime, victim, sequence):
    # Fixed-width, append-only logical writes. Sync the file before acknowledging success.
    command = f"printf '%08d\\n' {sequence} >> {MARKER}; sync -f {MARKER}"
    started = unix_ms()
    runtime.exec(victim, "sh", "-ec", command)
    return {"sequence": sequence, "requested_unix_ms": started, "ack_unix_ms": unix_ms()}


def observe_loss(source):
    limit = clock_ms() + STOP_TIMEOUT * 1000
    last_up = clock_ms()
    while clock_ms() < limit:
        try:
            source.call("GET", "/v0/healthz", timeout=1)
            last_up = clock_ms()
        except (OSError, URLError):
            return last_up, clock_ms()
        time.sleep(0.25)
    raise RuntimeError("source API still responded after abrupt stop")


def recover(work, source, replacement, run_id, kind, mode, destination, schedule_dwell, terminate, retry,
            restore_cleanup=None):
    scheduled = mode == "scheduled"
    restore_load = restore_cleanup is not None
    prefix = f"benchmark/{run_id}/{mode}{retry}"
    replace_runtime = replacement.configure(run_id, prefix, DEFAULT_RATE)
    runtime = source.configure(run_id, prefix, DEFAULT_RATE, SCHEDULE if scheduled else 0, not scheduled)
    report = {"kind": kind, "mode": mode, "prefix": prefix, "source": source.id, "replacement": replacement.id,
              "configured_interval_seconds": SCHEDULE if scheduled else 0,
              "configured_on_stop": not scheduled, "scheduled_post_commit_dwell_s": schedule_dwell}
    if restore_load:
        neighbour_runtime = Runtime(replacement.url, replacement.token, "agent", run_id)
        neighbour = neighbour_runtime.create()
        restore_cleanup.callback(neighbour_runtime.delete, neighbour)
        _, report["restore_baseline"] = latency(neighbour_runtime, neighbour, lambda: time.sleep(60))
    source_time_begin = unix_ms()
    source_ms = int(source.remote("date +%s%3N").strip())
    source_time_end = unix_ms()
    report["source_clock_offset_bounds_ms"] = [source_ms - source_time_end, source_ms - source_time_begin]

    victim = runtime.create()
    report["payload"] = payload(runtime, victim, kind)
    writes = [append_marker(runtime, victim, 1)]
    report["writes"] = writes
    if scheduled:
        with ThreadPoolExecutor(max_workers=1) as workers:
            pending = workers.submit(wait_for_manifest, runtime, victim, writes[0]["ack_unix_ms"] + max(
                0, report["source_clock_offset_bounds_ms"][1]))
            delay_until = None
            while delay_until is None or clock_ms() < delay_until:
                if pending.done() and delay_until is None:
                    pending.result()
                    delay_until = clock_ms() + schedule_dwell * 1000
                    if schedule_dwell == 0:
                        break
                writes.append(append_marker(runtime, victim, len(writes) + 1))
                time.sleep(4)
            committed = pending.result()
    else:
        for n in range(2, 4):
            writes.append(append_marker(runtime, victim, n))
        report["delete_requested_unix_ms"] = unix_ms()
        runtime.delete(victim)
        report["delete_ack_unix_ms"] = unix_ms()
        committed = wait_for_manifest(runtime, victim, 0)
    report["first_eligible_snapshot"] = committed
    dump(destination, report)

    fixture = Fixture(work)
    source_instance = source.describe(fixture)
    report["source_purchase_option"] = source_instance.get("InstanceLifecycle", "on-demand")
    assert source.id != replacement.id
    if not scheduled:
        sentinel = Runtime(source.url, source.token, "agent", run_id)
        sentinel_id = sentinel.create()
        sentinel.exec(sentinel_id, "true")
        report["running_source_sentinel_at_fault"] = sentinel_id
    report["replacement_healthy_before_fault"] = replace_runtime.call("GET", "/v0/healthz", timeout=2)
    report["source_healthy_before_fault"] = runtime.call("GET", "/v0/healthz", timeout=2)
    report["fault_requested_utc"] = utc()
    fault_start = clock_ms()
    fault_unix = unix_ms()
    with ThreadPoolExecutor(max_workers=1) as probe:
        down = probe.submit(observe_loss, runtime)
        if terminate:
            stop = fixture.ec2.terminate_instances(InstanceIds=[source.id], Force=True, SkipOsShutdown=True)
            report["fault_aws_method"] = "TerminateInstances"
            report["fault_aws_states"] = stop["TerminatingInstances"]
        else:
            stop = fixture.ec2.stop_instances(InstanceIds=[source.id], Force=True, SkipOsShutdown=True)
            report["fault_aws_method"] = "StopInstances"
            report["fault_aws_states"] = stop["StoppingInstances"]
        report["fault_aws_response_ms"] = clock_ms() - fault_start
        report["fault_aws_request_id"] = stop["ResponseMetadata"]["RequestId"]
        last_up, first_down = down.result()
    report["fault_requested_unix_ms"] = fault_unix
    report["host_api_loss_bounds_ms_from_fault_request"] = [last_up - fault_start, first_down - fault_start]
    dump(destination, report)
    discovered = replace_runtime.call("GET", "/v0/snapshots")
    assert not discovered.get("cursor")
    candidates = [replace_runtime.call("GET", f"/v0/snapshots/{id_}") for id_ in discovered["items"]]
    snapshot = max((item for item in candidates if item["source"]["id"] == victim),
                   key=lambda item: item["captured_at_ms"])

    def restore():
        restore_start = clock_ms()
        restored = replace_runtime.call("POST", f"/v0/snapshots/{snapshot['id']}/restore",
                                        code=201, timeout=TRANSFER_TIMEOUT)
        api_ready = clock_ms()
        replace_runtime.exec(restored["id"], "true")
        return restored, restore_start, api_ready, clock_ms()

    if restore_load:
        times, report["restore_neighbours"] = latency(neighbour_runtime, neighbour, restore)
        restore_cleanup.close()
        dump(destination, report)
    else:
        times = restore()
    restored, restore_start, api_ready, exec_ready = times
    assert restored["id"] != victim and restored["labels"] == runtime.labels
    sequence = int(replace_runtime.exec(restored["id"], "tail", "-1", MARKER))
    assert 1 <= sequence <= len(writes)
    verify_payload(replace_runtime, restored["id"], kind, report["payload"])
    verified = clock_ms()
    report["snapshot"] = snapshot_details(fixture, prefix, snapshot, estimate_cost=not restore_load)
    report.update({
        "rto_fault_request_to_running_ms": api_ready - fault_start,
        "rto_fault_request_to_exec_ms": exec_ready - fault_start,
        "rto_first_failed_probe_to_exec_ms": exec_ready - first_down,
        "restore_api_ms": api_ready - restore_start,
        "rto_fault_request_to_verified_ms": verified - fault_start,
        "restored_marker_sequence": sequence,
        "lost_acknowledged_marker_writes": len(writes) - sequence,
        "lost_acknowledged_marker_bytes": (len(writes) - sequence) * 9,
        "lost_acknowledged_marker_span_ms": writes[-1]["ack_unix_ms"] - writes[sequence - 1]["ack_unix_ms"],
        "restored_marker_age_at_fault_ms": fault_unix - writes[sequence - 1]["ack_unix_ms"],
        "payload_integrity_verified": True,
    })
    replace_runtime.delete(restored["id"])
    dump(destination, report)
    if not terminate:
        fixture.ec2.get_waiter("instance_stopped").wait(InstanceIds=[source.id],
                                                       WaiterConfig={"Delay": 5, "MaxAttempts": 180})
    report["source_state_verified"] = source.describe(fixture)["State"]["Name"]
    expected = ("shutting-down", "terminated") if terminate else ("stopped",)
    if report["source_state_verified"] not in expected:
        raise RuntimeError(f"AWS did not confirm the requested source fault: {report['source_state_verified']}")
    spot_request = source_instance.get("SpotInstanceRequestId")
    if terminate and spot_request:
        fixture.ec2.cancel_spot_instance_requests(SpotInstanceRequestIds=[spot_request])
    dump(destination, report)
    print(f"{run_id} {mode} RTO {report['rto_fault_request_to_exec_ms'] / 1000:.2f}s, "
          f"{report['lost_acknowledged_marker_bytes']} acknowledged bytes lost", flush=True)


def launch_after_loss(work, source):
    fixture = Fixture(work)
    source.describe(fixture)
    requested = clock_ms()
    fixture.ec2.start_instances(InstanceIds=[source.id])
    boot = source.connect(fixture, requested)
    for sandbox in source.runtime.call("GET", "/v0/sandboxes")["items"]:
        if not sandbox["labels"].get("bench.node-loss.run"):
            raise RuntimeError("refusing to remove a sandbox outside the fixture")
        source.runtime.delete(sandbox["id"])
    return boot


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("work", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--payloads", choices=PAYLOADS, nargs="+", default=("1g", "10g", "dev"))
    parser.add_argument("--trials", type=int, default=3)
    parser.add_argument("--start-trial", type=int, default=1)
    parser.add_argument("--label", default="", help="Suffix for a fresh prefix after a failed attempt")
    parser.add_argument("--new-boot", action="store_true", help="Start an already stopped fixture source before running")
    parser.add_argument("--terminate-source", action="store_true",
                        help="Terminate rather than stop the source and launch the next source from scratch")
    parser.add_argument("--spot-fallback", action="store_true",
                        help="Use same-type one-time Spot capacity if an On-Demand source cannot launch")
    parser.add_argument("--resume", action="store_true", help="Reuse completed measurements with the same label")
    parser.add_argument("--churn-percent", type=int, choices=range(0, 101), default=0,
                        metavar="PERCENT", help="Measure another incremental export after overwriting payload bytes")
    parser.add_argument("--restore-load", action="store_true", help="Sample co-located latency on the replacement")
    parser.add_argument("--scheduled-only", action="store_true", help="Measure only the periodic recovery policy")
    parser.add_argument("--default-export-rate-only", action="store_true", help="Skip full export at the raised rate")
    args = parser.parse_args()
    if not re.fullmatch(r"[a-z0-9-]{0,32}", args.label) or args.trials < 1 or args.start_trial < 1:
        parser.error("use positive trial numbers and a label of up to 32 lowercase letters, digits or hyphens")
    args.output.mkdir(exist_ok=True, parents=True)
    fixture = Fixture(args.work)
    source, replacement = [Host(fixture, name, args.work, token)
                           for name, token in zip(("source", "replacement"), fixture.state["tokens"])]
    with ExitStack() as cleanup:
        cleanup.callback(source.close)
        cleanup.callback(replacement.close)
        source_state = source.describe(fixture)["State"]["Name"]
        source_requested = None
        if args.resume and args.terminate_source and source_state in ("stopping", "stopped", "shutting-down", "terminated"):
            source_requested = clock_ms()
            fixture.rotate_source(args.spot_fallback)
            source = Host(fixture, "source", args.work, fixture.state["tokens"][0])
            cleanup.callback(source.close)
        boot = launch_after_loss(args.work, source) if args.new_boot else source.connect(fixture, source_requested)
        replace_boot = replacement.connect(fixture)
        for host in (source, replacement):
            provenance = host.remote(
                "uname -a; findmnt /var/lib/paperplanes-sandboxes; "
                f"cat /opt/node-loss/dist/SHA256SUMS; cat /etc/paperplanes/profiles/{VICTIM_PROFILE}.json; "
                "sha256sum /usr/local/bin/paperplanes; /usr/local/bin/firecracker --version"
            )
            lane = fixture.state.get("lane")
            suffix = f"-{lane}" if lane else ""
            dump(args.output / f"{host.name}{suffix}-provenance.json", {
                "instance_id": host.id, "info": provenance,
                "initial_boot": boot if host is source else replace_boot,
            })
        schedule = [(trial, kind) for trial in range(args.start_trial, args.start_trial + args.trials)
                    for kind in args.payloads]
        for slot, (trial, kind) in enumerate(schedule):
            run_id = f"{kind}-{trial}{args.label}"
            caps = (DEFAULT_RATE,) if args.default_export_rate_only else (DEFAULT_RATE, RAISED_RATE)
            if trial % 2 == 0:
                caps = caps[::-1]
            for cap in caps:
                destination = args.output / f"{run_id}-manual-{cap}.json"
                final_phase = "full"
                if cap == DEFAULT_RATE:
                    final_phase = "churn" if args.churn_percent else "incremental"
                completed = (args.resume and destination.exists()
                             and final_phase in json.loads(destination.read_text(encoding="utf-8")))
                if not completed:
                    retry = ""
                    if args.resume and destination.exists():
                        stamp = str(unix_ms())
                        destination.rename(destination.with_name(f"incomplete-{stamp}-{destination.name}"))
                        retry = f"-retry-{stamp}"
                    manual(args.work, source, run_id + retry, kind, cap, destination, args.churn_percent)
            modes = ("scheduled",) if args.scheduled_only else ("scheduled", "on-stop")
            for mode in modes:
                result_path = args.output / f"{run_id}-{mode}.json"
                retry = ""
                if args.resume and result_path.exists():
                    if json.loads(result_path.read_text(encoding="utf-8")).get(
                        "source_state_verified"
                    ) in ("stopped", "shutting-down", "terminated"):
                        continue
                    stamp = str(unix_ms())
                    result_path.rename(result_path.with_name(f"incomplete-{stamp}-{result_path.name}"))
                    retry = f"-retry-{stamp}"
                with ExitStack() as restore_cleanup:
                    recover(args.work, source, replacement, run_id, kind, mode, result_path,
                            (0, 60, 120)[(trial - 1) % 3] if mode == "scheduled" else 0, args.terminate_source, retry,
                            restore_cleanup if args.restore_load else None)
                if mode != modes[-1] or slot < len(schedule) - 1:
                    if args.terminate_source:
                        source.close()
                        fixture = Fixture(args.work)
                        requested = clock_ms()
                        fixture.rotate_source(args.spot_fallback)
                        source = Host(fixture, "source", args.work, fixture.state["tokens"][0])
                        cleanup.callback(source.close)
                        next_boot = source.connect(fixture, requested)
                    else:
                        next_boot = launch_after_loss(args.work, source)
                    dump(args.output / f"{run_id}-{mode}-ec2-boot.json", next_boot)


if __name__ == "__main__":
    main()
