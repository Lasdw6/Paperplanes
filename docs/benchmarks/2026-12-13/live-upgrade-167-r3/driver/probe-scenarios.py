#!/usr/bin/env python3
"""Exercise live recovery faults against the real node on the disposable fixture."""
from concurrent.futures import ThreadPoolExecutor
import contextlib
import hashlib
import http.client
import importlib.util
import json
import os
from pathlib import Path
import signal
import sqlite3
import subprocess
import sys
import threading
import time
import traceback
import urllib.error
import urllib.request
import uuid

WORK = Path("/srv/upgrade-167-r3")
RAW = WORK / "raw"
SOURCE = WORK / "source"
INSTALLER = SOURCE / "install/install.sh"
NODE_TOKEN = Path("/etc/paperplanes/node.token")
DATA = Path("/var/lib/paperplanes")
STORAGE = Path("/var/lib/paperplanes-sandboxes")
VM_CGROUPS = Path("/sys/fs/cgroup/paperplanes-vms")
STATE = DATA / "server"
NODE_STATE = DATA / "node"
FENCE = STATE / ".paperplanes-upgrade"
DEGRADED = STATE / ".paperplanes-upgrade-degraded"
BACKUP = NODE_STATE / "upgrade-backup"
RUNTIME = Path("/usr/local/bin/paperplanes")
NODE = "paperplanes-node.service"
SOCKET = "paperplanes-node.socket"
SERVER = "paperplanes-server.service"
URL = "http://127.0.0.1:8080"
OPERATE = os.environ["PP_BENCH_OPERATE_TOKEN"]
ADMIN = os.environ["PP_BENCH_ADMIN_TOKEN"]
sys.path.insert(0, str(SOURCE / "install"))
sys.path.insert(0, str(SOURCE / "bench/reliability"))
from upgrade_node import node_call, survivors  # noqa: E402
from hooks import upgrade_instances  # noqa: E402

spec = importlib.util.spec_from_file_location("load_runner", SOURCE / "bench/reliability/upgrade-under-load.py")
runner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(runner)


def run(*args, timeout=90, check=True):
    return subprocess.run(args, text=True, capture_output=True, timeout=timeout, check=check).stdout.strip()


def log_command(name, args, timeout=145):
    with (RAW / f"{name}.log").open("w") as out:
        result = subprocess.run(args, stdout=out, stderr=subprocess.STDOUT, timeout=timeout)
    return result.returncode


def dump(name, evidence):
    out = RAW / f"{name}.json"
    temp = out.with_suffix(".tmp")
    temp.write_text(json.dumps(evidence, indent=2) + "\n")
    temp.replace(out)


def sha(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def install(label):
    bundle = Path("/srv/paperplanes-" + ("baseline" if label == "A" else "candidate"))
    release = "v0.0.0" if label == "A" else "v0.1.0"
    return ["bash", str(INSTALLER), "--release", release, "--release-artifacts-dir", str(bundle),
            "--release-checksums-sha256", sha(bundle / "SHA256SUMS"), "--sandbox-dir", str(STORAGE)]


def api(method, path, payload=None, token=OPERATE, timeout=6):
    request = urllib.request.Request(URL + path, method=method, headers={
        "Authorization": f"Bearer {token}", "Content-Type": "application/json"},
        data=json.dumps(payload).encode() if payload is not None else None)
    try:
        reply = urllib.request.urlopen(request, timeout=timeout)
    except urllib.error.HTTPError as error:
        reply = error
    with reply:
        body = reply.read()
        try:
            data = json.loads(body) if body else None
        except ValueError:
            data = body.decode(errors="replace")
        return {"status": reply.code, "recovery": reply.headers.get("x-paperplanes-upgrade-recovery"), "body": data}


def until(action, timeout=24):
    end = time.monotonic() + timeout
    last = None
    while time.monotonic() < end:
        try:
            result = action()
            if result:
                return result
        except (OSError, ValueError, http.client.HTTPException, subprocess.SubprocessError) as error:
            last = str(error)
        time.sleep(0.20)
    raise ValueError(f"{action.__name__} did not reach its expected condition: {last}")


def catalog():
    reply = api("GET", "/v0/sandboxes")
    assert reply["status"] == 200, reply
    return {item["id"]: item for item in reply["body"]["items"]}


def healthy():
    reply = api("GET", "/healthz", timeout=2)
    if reply["status"] == 200 and reply["body"].get("status") == "ok" and not FENCE.exists():
        return True


def node_pid():
    return int(run("systemctl", "show", NODE, "-p", "MainPID", "--value"))


def state():
    record = {"fence": FENCE.exists(), "degraded": DEGRADED.exists(), "backup": BACKUP.exists(),
              "installed_release": (DATA / "release").read_text().strip(), "runtime_sha256": sha(RUNTIME),
              "node_pid": node_pid()}
    for name in ("upgrade-handoff.json", "upgrade-handoff.completed.json"):
        path = NODE_STATE / name
        if path.is_file():
            record[name] = json.loads(path.read_text())
    current = record.get("upgrade-handoff.json") or record.get("upgrade-handoff.completed.json") or {}
    record["handoff_state"] = current.get("state")
    return record


def identity(pid):
    command, fields = Path(f"/proc/{pid}/stat").read_text().rsplit(") ", 1)
    assert command.endswith("(firecracker"), command
    return int(fields.split()[19])


def confirm_processes(expected):
    observed = {}
    for sand, vm in expected.items():
        pid = vm["pid"]
        ticks = identity(pid)
        cgroup = VM_CGROUPS / vm["instance_id"] / "cgroup.procs"
        assert ticks == vm["start_ticks"] and str(pid) in cgroup.read_text().split(), (sand, vm, ticks)
        observed[sand] = {**vm, "netns_inode": Path(f"/proc/{pid}/ns/net").stat().st_ino,
                          "tap": json.loads(run("nsenter", "-t", str(pid), "-n", "ip", "-j", "link", "show", "tap0"))[0]["ifname"]}
    return observed


def check_terminal(record, phase, release):
    assert record["handoff_state"] == phase, record
    assert not record["fence"] and not record["degraded"] and not record["backup"], record
    assert record["installed_release"] == release, record


def delete_all():
    for sand in catalog():
        reply = api("DELETE", f"/v0/sandboxes/{sand}", token=ADMIN, timeout=15)
        assert reply["status"] in (200, 204, 404), (sand, reply)
    assert not catalog()


def fresh_baseline(name, record):
    # Prior faults may leave a fenced fixture. Quarantine its state, mirroring
    # round one, after stopping all units and retiring its VM cgroups.
    record["previous"] = state()
    run("systemctl", "stop", SERVER, SOCKET, NODE, timeout=45)
    retired = DATA.with_name(f"paperplanes-retired-r3-{name}")
    DATA.rename(retired)
    jail = STORAGE / "jails"
    for group in VM_CGROUPS.iterdir() if VM_CGROUPS.exists() else ():
        if not group.is_dir():
            continue
        uuid.UUID(group.name)
        (group / "cgroup.kill").write_text("1")
        until(lambda: not (group / "cgroup.procs").read_text().strip(), 6)
        group.rmdir()
    if jail.exists():
        jail.rename(STORAGE / f"retired-r3-{name}-jails")
    record["retired_data"] = str(retired)
    command = install("A") + ["--network-pool-size", "16", "--token-config", str(WORK / "token-hashes.json")]
    code = log_command(f"{name}-fresh-baseline", command, 95)
    record["baseline_install_exit"] = code
    assert code == 0
    until(healthy)
    assert not catalog()
    assert Path("/etc/systemd/system/paperplanes-node.service").read_bytes() == (SOURCE / "install/paperplanes-node.service").read_bytes()


def create(count, name):
    markers = {}
    for _ in range(count):
        reply = api("POST", "/v0/sandboxes", {"profile_id": "agent", "labels": {"bench.upgrade-167-r3": name}}, timeout=35)
        assert reply["status"] in (200, 201), reply
        sand = reply["body"]["id"]
        marker = uuid.uuid4().hex
        result = api("POST", f"/v0/sandboxes/{sand}/exec", {
            "argv": ["sh", "-ec", f"printf '%s\\n' '{marker}' >/root/upgrade-marker"], "timeout_ms": 5000})
        assert result["status"] == 200 and result["body"]["exit_code"] == 0, result
        markers[sand] = marker
    return markers


def boots(markers):
    def read(sand):
        return until(lambda: runner.command(URL, OPERATE, sand, markers[sand]).get("boot_id"))
    with ThreadPoolExecutor(max_workers=max(1, len(markers))) as threads:
        return dict(zip(markers, threads.map(read, markers)))


@contextlib.contextmanager
def sample(markers):
    rows = {sand: [] for sand in markers}
    stopped = threading.Event()

    def probe(sand):
        while not stopped.is_set():
            rows[sand].append(runner.command(URL, OPERATE, sand, markers[sand]))
            stopped.wait(0.25)

    with ThreadPoolExecutor(max_workers=len(markers)) as pool:
        for sand in markers:
            pool.submit(probe, sand)
        try:
            until(lambda: all(any("boot_id" in row for row in stream) for stream in rows.values()))
            yield rows
        finally:
            stopped.set()


def measure(rows, survivors, start, end):
    until(lambda: all(any(row["started_ms"] >= end and "boot_id" in row for row in rows[sand]) for sand in survivors))
    window = {"started_ms": start, "finished_ms": end}
    return {sand: {"max_command_gap_ms": runner.command_gap(list(rows[sand]), window),
                   "boot_ids": sorted({row["boot_id"] for row in rows[sand] if "boot_id" in row})}
            for sand in survivors}


@contextlib.contextmanager
def paused_swap(name, record):
    ready = WORK / f"{name}-paused-pid"
    env_file = WORK / f"{name}-bash-env"
    env_file.write_text(f"""
if [[ "$0" == "{INSTALLER}" && "$BASHPID" == "$$" ]]; then
    trap 'if [[ "$BASH_COMMAND" == release_node_lock && -f "{BACKUP}/swap-ready" ]]; then
        trap - DEBUG
        printf "%s\\n" "$BASHPID" >"{ready}"
        kill -STOP "$BASHPID"
    fi' DEBUG
fi
""")
    with (RAW / f"{name}-installer.log").open("w") as out:
        with subprocess.Popen(install("B"), env={**os.environ, "BASH_ENV": str(env_file)},
                              stdout=out, stderr=subprocess.STDOUT) as installer:
            try:
                def stopped():
                    if installer.poll() is not None:
                        raise RuntimeError(f"Installer exited {installer.returncode} before pause")
                    status = Path(f"/proc/{installer.pid}/status").read_text()
                    return (ready.exists() and ready.read_text().strip() == str(installer.pid)
                            and any(line.split()[1] == "T" for line in status.splitlines() if line.startswith("State:")))
                until(stopped, 55)
                record["mid_swap"] = evidence = state()
                evidence["swap_ready"] = (BACKUP / "swap-ready").is_file()
                evidence["installer_pid"] = installer.pid
                evidence["observed_ms"] = runner.now()
                assert evidence["fence"] and evidence["swap_ready"] and evidence["handoff_state"] == "pending", evidence
                assert evidence["node_pid"] == 0 and evidence["installed_release"] == "v0.1.0", evidence
                assert evidence["runtime_sha256"] == sha(Path("/srv/paperplanes-candidate/paperplanes")), evidence
                assert evidence["runtime_sha256"] != sha(Path("/srv/paperplanes-baseline/paperplanes"))
                yield installer
            finally:
                if installer.poll() is None:
                    installer.send_signal(signal.SIGCONT)
                    try:
                        installer.wait(timeout=85)
                    except subprocess.TimeoutExpired:
                        installer.kill()
                        installer.wait(timeout=10)
                record["installer_exit"] = installer.returncode
                env_file.unlink(missing_ok=True)


def probe_a(record):
    fresh_baseline("a", record)
    markers = create(16, "a")
    record["boot_ids_before"] = old_boots = boots(markers)
    record["firecracker_before"] = before = upgrade_instances(INSTALLER, set(markers))
    victim = next(iter(markers))
    vm = before[victim]
    record["victim"] = {"sandbox_id": victim, **vm}
    survivors = {sand: marker for sand, marker in markers.items() if sand != victim}
    with sample(markers) as rows:
        started = runner.now()
        with paused_swap("a", record) as installer:
            with contextlib.ExitStack() as stack:
                fd = os.pidfd_open(vm["pid"])
                stack.callback(os.close, fd)
                assert identity(vm["pid"]) == vm["start_ticks"]
                record["kill_ms"] = runner.now()
                signal.pidfd_send_signal(fd, signal.SIGKILL)
            until(lambda: not (VM_CGROUPS / vm["instance_id"] / "cgroup.procs").read_text().strip(), 8)
            installer.send_signal(signal.SIGCONT)
            installer.wait(timeout=100)
        ended = runner.now()
        record["after"] = state()
        record["victim_cgroup_removed"] = not (VM_CGROUPS / vm["instance_id"]).exists()
        record["victim_jail_paths_remaining"] = [
            str(path) for path in (STORAGE / "jails").glob(f"*/{vm['instance_id']}")]
        with sqlite3.connect(f"file:{STATE}/runtime.sqlite3?mode=ro", uri=True) as db:
            record["victim_dead"] = db.execute("SELECT dead FROM sandboxes WHERE id = ?", (uuid.UUID(victim).bytes,)).fetchone()
        record["victim_catalog"] = api("GET", f"/v0/sandboxes/{victim}")
        record["command_gaps"] = measure(rows, survivors, started, ended)
        record["firecracker_after"] = upgrade_instances(INSTALLER, set(survivors))
        record["boot_ids_after"] = boots(survivors)
    assert record["installer_exit"] == 0, record["installer_exit"]
    check_terminal(record["after"], "committed", "v0.1.0")
    assert record["victim_dead"] == (1,) and record["victim_cgroup_removed"] and not record["victim_jail_paths_remaining"]
    assert record["boot_ids_after"] == {sand: old_boots[sand] for sand in survivors}
    assert record["firecracker_after"] == {sand: before[sand] for sand in survivors}
    return survivors


def probe_b(record):
    record["committed"] = state()
    check_terminal(record["committed"], "committed", "v0.1.0")
    assert not catalog(), "The main runner should have deleted its guests"
    # The stock agent profile allows 16 guests. Reserve one slot for the create
    # between restart 1 and restart 2.
    markers = create(15, "b")
    record["boot_ids_before"] = expected_boots = boots(markers)
    record["firecracker_before"] = expected_vms = upgrade_instances(INSTALLER, set(markers))
    record["steps"] = steps = {}

    def service_command(result, action, *units):
        command = ["systemctl", action, *units]
        output = subprocess.run(command, text=True, capture_output=True, timeout=45)
        result[action] = {"command": command, "exit": output.returncode,
                          "stdout": output.stdout, "stderr": output.stderr}
        return output.returncode == 0

    def process(vm):
        pid = vm["pid"]
        try:
            ticks = identity(pid)
            cgroup = VM_CGROUPS / vm["instance_id"] / "cgroup.procs"
            return {"pid": pid, "start_ticks": ticks, "in_expected_cgroup": str(pid) in cgroup.read_text().split()}
        except (OSError, AssertionError, ValueError) as error:
            return {"error": str(error)}

    def restart(name, action, rows):
        result = steps[name] = {"passed": False, "before": state()}
        cohort = tuple(markers)
        old_pid = result["before"]["node_pid"]
        result["started_ms"] = start = runner.now()
        try:
            if action == "kill":
                assert old_pid > 1
                fd = os.pidfd_open(old_pid)
                try:
                    assert node_pid() == old_pid
                    signal.pidfd_send_signal(fd, signal.SIGKILL)
                    result["sent_sigkill_to"] = old_pid
                finally:
                    os.close(fd)
                action_ok = True
            elif action in {"stop", "stop-with-socket"}:
                stop_units = (NODE, SOCKET) if action == "stop-with-socket" else (NODE,)
                start_units = (SOCKET, NODE, SERVER) if action == "stop-with-socket" else (NODE,)
                action_ok = service_command(result, "stop", *stop_units)
                stopped = time.monotonic()
                result["node_pids_during_stop"] = paused = []
                while time.monotonic() - stopped < 30:
                    paused.append({"elapsed_ms": round((time.monotonic() - stopped) * 1000), "pid": node_pid()})
                    time.sleep(0.25)
                result["stop_duration_ms"] = round((time.monotonic() - stopped) * 1000)
                action_ok = service_command(result, "start", *start_units) and action_ok and all(row["pid"] == 0 for row in paused)
            else:
                action_ok = service_command(result, "restart", NODE)
            try:
                result["ready"] = until(lambda: node_pid() not in (0, old_pid) and healthy(), 30)
            except ValueError as error:
                result["ready_error"] = str(error)
            result["finished_ms"] = end = runner.now()
            result["after"] = state()

            def bracketed(sand):
                return any(row["started_ms"] >= end and row.get("boot_id") for row in rows[sand])

            with contextlib.suppress(ValueError):
                until(lambda: all(bracketed(sand) for sand in cohort), 12)
            result["guests"] = guests = {}
            for sand in cohort:
                vm = expected_vms[sand]
                observed = process(vm)
                stream = list(rows[sand])
                good_after = [row for row in stream if row["started_ms"] >= end and row.get("boot_id")]
                observed_boots = sorted({row["boot_id"] for row in good_after})
                gap = None
                with contextlib.suppress(ValueError):
                    gap = runner.command_gap(stream, result)
                guests[sand] = {"process": observed, "boot_ids_after": observed_boots, "max_command_gap_ms": gap,
                                "passed": observed_boots == [expected_boots[sand]] and gap is not None
                                and observed.get("start_ticks") == vm["start_ticks"]
                                and observed.get("in_expected_cgroup") is True}
            try:
                result["node_firecracker_inventory"] = upgrade_instances(INSTALLER, set(cohort))
            except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as error:
                result["inventory_error"] = str(error)
            result["passed"] = bool(action_ok and result.get("ready") and all(row["passed"] for row in guests.values())
                                    and result.get("node_firecracker_inventory") == {sand: expected_vms[sand] for sand in cohort})
        except Exception:
            result["error"] = traceback.format_exc()
        finally:
            print(f"b {name}: {'PASS' if result['passed'] else 'FAIL'}", flush=True)

    # Keep the original guest streams running across both restarts, creation,
    # the crash and the whole stop window. Add the new stream before restart 2.
    with sample(markers.copy()) as initial_rows:
        record["command_samples"] = initial_rows
        restart("first_restart", "restart", initial_rows)
        new = create(1, "b-new")
        record["new_sandbox"] = boots(new)
        expected_boots = {**expected_boots, **record["new_sandbox"]}
        markers.update(new)
        known_live = survivors(node_call("inventory", NODE_TOKEN), node_call("diagnostics", NODE_TOKEN))
        inventory = upgrade_instances(INSTALLER, set(known_live))
        expected_vms = {**expected_vms, **{sand: inventory[sand] for sand in new}}
        record["firecracker_before_second"] = expected_vms
        with sample(new) as new_rows:
            initial_rows.update(new_rows)
            restart("second_restart", "restart", initial_rows)
            restart("sigkill", "kill", initial_rows)
            restart("stop_30s_start", "stop", initial_rows)
            if any(row["pid"] for row in steps["stop_30s_start"].get("node_pids_during_stop", [])):
                restart("stop_30s_start_with_socket", "stop-with-socket", initial_rows)
    delete_all()
    assert all(result["passed"] for result in steps.values()), "At least one restart step failed"


def probe_c(record):
    try:
        until(healthy, 6)
        delete_all()
    except (AssertionError, OSError, ValueError):
        fresh_baseline("c", record)
    def prepared_inventory():
        diagnostic = node_call("diagnostics", NODE_TOKEN)
        inventory = diagnostic["network_ownership"]
        return (diagnostic, inventory) if len(inventory["prepared"]) >= 4 else None
    diagnostic, inventory = until(prepared_inventory, 15)
    record["before"] = inventory
    record["instances_before"] = diagnostic["instances"]
    record["catalog_before"] = sorted(catalog())
    assert not record["catalog_before"] and all(item["internal"] for item in record["instances_before"])
    pid = str(node_pid())
    nft_before = run("nft", "list", "ruleset")
    record["prepared_before"] = {}
    for item in inventory["prepared"]:
        namespace, device = item["namespace"], item["host_dev"]
        prefix = ("nsenter", "-t", pid, "-m", "--")
        record["prepared_before"][namespace] = {
            "mount_filesystem": run(*prefix, "stat", "-f", "-c", "%T", f"/run/netns/{namespace}"),
            "tap": json.loads(run(*prefix, "ip", "-j", "-n", namespace, "link", "show", "tap0"))[0]["ifname"],
            "host_dev": device, "host_dev_present": Path(f"/sys/class/net/{device}").exists(),
            "host_nft_entries": [line.strip() for line in nft_before.splitlines() if device in line],
            "namespace_nft_table": "table inet paperplanes" in run(*prefix, "ip", "netns", "exec", namespace, "nft", "list", "tables"),
        }
    assert all(item["mount_filesystem"] == "nsfs" and item["tap"] == "tap0" and item["host_dev_present"]
               and item["host_nft_entries"] and item["namespace_nft_table"] for item in record["prepared_before"].values())
    run("systemctl", "stop", SERVER, SOCKET, NODE, timeout=42)
    record["service_exit"] = run("systemctl", "show", NODE, "-p", "Result", "-p", "ExecMainCode", "-p", "ExecMainStatus", "-p", "ActiveState")
    nft_after = run("nft", "list", "ruleset")
    record["prepared_remaining"] = {namespace: {
        "namespace": Path(f"/run/netns/{namespace}").exists(), "host_dev": Path(f"/sys/class/net/{item['host_dev']}").exists(),
        "host_nft_entries": [line.strip() for line in nft_after.splitlines() if item["host_dev"] in line],
    } for namespace, item in record["prepared_before"].items()}
    assert "Result=success" in record["service_exit"] and "ExecMainStatus=0" in record["service_exit"]
    assert not any(any(pieces.values()) for pieces in record["prepared_remaining"].values())


def probe_d(record):
    fresh_baseline("d", record)
    markers = create(2, "d")
    record["boot_ids_before"] = boots(markers)
    record["firecracker_before"] = upgrade_instances(INSTALLER, set(markers))
    with sample(markers) as rows:
        started = runner.now()
        with paused_swap("d", record) as installer:
            installer.kill()
            installer.wait(timeout=8)
        assert record["installer_exit"] == -signal.SIGKILL
        record["interrupted"] = state()
        record["recover_exit"] = log_command("d-recover", ["bash", str(INSTALLER), "--recover"])
        ended = runner.now()
        record["after"] = state()
        check_terminal(record["after"], "rolled_back", "v0.0.0")
        assert record["recover_exit"] == 0
        record["command_gaps"] = measure(rows, markers, started, ended)
        record["boot_ids_after"] = boots(markers)
        record["firecracker_after"] = upgrade_instances(INSTALLER, set(markers))
    assert record["boot_ids_before"] == record["boot_ids_after"]
    assert record["firecracker_before"] == record["firecracker_after"]
    return markers


def probe_e(record, markers):
    if markers is None:
        fresh_baseline("e", record)
        markers = create(2, "e")
    record["boot_ids_before"] = boots(markers)
    record["firecracker_before"] = vms = upgrade_instances(INSTALLER, set(markers))
    record["tap_before"] = confirm_processes(vms)
    dropin = Path("/etc/systemd/system/paperplanes-node.service.d/90-upgrade-167-r3-test.conf")
    capabilities = run("systemctl", "show", NODE, "-p", "CapabilityBoundingSet", "--value").split()
    capabilities.remove("cap_sys_ptrace")
    assert not dropin.exists()
    with sample(markers) as rows:
        started = runner.now()
        try:
            with paused_swap("e", record) as installer:
                dropin.write_text("[Service]\nCapabilityBoundingSet=\nCapabilityBoundingSet=" + " ".join(capabilities) + "\n")
                record["temporary_unit_override"] = dropin.read_text()
                run("systemctl", "daemon-reload")
                assert "cap_sys_ptrace" not in run("systemctl", "show", NODE, "-p", "CapabilityBoundingSet", "--value")
                installer.send_signal(signal.SIGCONT)
                installer.wait(timeout=115)
            assert record["installer_exit"] != 0
            record["degraded_state"] = state()
            record["recover_with_fault_exit"] = log_command("e-recover-with-fault", ["bash", str(INSTALLER), "--recover"])
            record["degraded_after_recover"] = state()
            for key in ("degraded_state", "degraded_after_recover"):
                observed = record[key]
                assert observed["handoff_state"] == "rollback_degraded" and observed["degraded"] and observed["backup"] and not observed["fence"]
                assert observed["installed_release"] == "v0.0.0"
            sand = next(iter(markers))
            record["degraded_api"] = api_evidence = {
                "health": api("GET", "/healthz"), "list": api("GET", "/v0/sandboxes"),
                "get": api("GET", f"/v0/sandboxes/{sand}"),
                "create": api("POST", "/v0/sandboxes", {"profile_id": "agent"}),
                "delete": api("DELETE", f"/v0/sandboxes/{sand}", token=ADMIN),
                "exec": api("POST", f"/v0/sandboxes/{sand}/exec", {"argv": ["true"], "timeout_ms": 2000}),
            }
            assert api_evidence["health"]["status"] == 503
            assert api_evidence["health"]["body"]["status"] == "upgrade_recovery_degraded"
            assert {item["id"] for item in api_evidence["list"]["body"]["items"]} == set(markers)
            assert all(api_evidence[key]["status"] == 200 and api_evidence[key]["recovery"] == "degraded" for key in ("list", "get"))
            assert all(api_evidence[key]["status"] == 503 and "read-only" in str(api_evidence[key]["body"])
                       for key in ("create", "delete", "exec"))
            record["tap_degraded"] = confirm_processes(vms)
            assert record["tap_degraded"] == record["tap_before"]
        finally:
            if dropin.exists():
                dropin.unlink()
                run("systemctl", "daemon-reload")
            record["recover_after_fix_exit"] = log_command("e-recover-after-fix", ["bash", str(INSTALLER), "--recover"])
            ended = runner.now()
            record["recovered"] = state()
        assert record["recover_after_fix_exit"] == 0
        check_terminal(record["recovered"], "rolled_back", "v0.0.0")
        record["boot_ids_after"] = boots(markers)
        record["firecracker_after"] = upgrade_instances(INSTALLER, set(markers))
        record["command_gaps"] = measure(rows, markers, started, ended)
    assert record["boot_ids_after"] == record["boot_ids_before"]
    assert record["firecracker_after"] == vms
    delete_all()


def main():
    probes = {}

    def invoke(name, function, *args):
        print(f"Starting probe {name}", flush=True)
        cursor = run("journalctl", "-n", "1", "--show-cursor", "--no-pager").rsplit("-- cursor: ", 1)[-1]
        record = {"passed": False}
        probes[name] = record
        try:
            result = function(record, *args)
            record["passed"] = True
            return result
        except Exception:
            record["error"] = traceback.format_exc()
            print(record["error"], flush=True)
            with contextlib.suppress(Exception):
                record["state_at_failure"] = state()
        finally:
            dump("probes", probes)
            for report, filters in (("systemd", ("-u", NODE, "-u", SOCKET, "-u", SERVER)),
                                    ("upgrade-journal", ("-t", "paperplanes-upgrade"))):
                output = run("journalctl", "--after-cursor", cursor, "--no-pager", "-o", "short-iso-precise", *filters, check=False)
                (RAW / f"{name}-{report}.log").write_text(output + "\n")
            print(f"{name}: {'PASS' if record['passed'] else 'FAIL'}", flush=True)

    invoke("b", probe_b)
    if "--restart-only" not in sys.argv[1:]:
        invoke("a", probe_a)
        invoke("c", probe_c)
        d = invoke("d", probe_d)
        invoke("e", probe_e, d)
    return 0 if all(record["passed"] for record in probes.values()) else 1


if __name__ == "__main__":
    sys.exit(main())
