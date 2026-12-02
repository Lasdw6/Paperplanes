#!/usr/bin/env python3
"""Run deadline, warm-template, pool, and watchdog checks on dedicated metal."""

import argparse
import asyncio
import grp
import json
import os
import signal
from pathlib import Path
import sqlite3
import subprocess
import time
import urllib.error
import urllib.request
import uuid

VOLUME = Path("/var/lib/paperplanes-sandboxes")
STATE = Path("/var/lib/paperplanes/node")
GATE = STATE / "security-recheck-gate"
RELEASE = STATE / "security-recheck-release"
FAIL_NETWORK_DELETE = STATE / "security-recheck-fail-delete"
PROXY = Path("/run/paperplanes-security-recheck.sock")
REAL = "/run/paperplanes-node.sock"
SERVER = "paperplanes-server.service"
NODE = "paperplanes-node.service"
TOKEN = ""


def systemctl(*args):
    subprocess.run(["systemctl", *args], check=True, stdout=subprocess.DEVNULL)


def run_ip(*args):
    return subprocess.check_output(["/usr/sbin/ip", *args], text=True, stderr=subprocess.DEVNULL)


def resources():
    return (
        {path.name for path in (VOLUME / "jails/firecracker").iterdir()},
        {path.name for path in Path("/sys/fs/cgroup/paperplanes-vms").iterdir()
         if path.is_dir()},
        {line.split()[0] for line in run_ip("netns", "list").splitlines()},
        {link["ifname"] for link in json.loads(run_ip("-j", "link", "show"))
         if link["ifname"].startswith("ppv")},
        {row for row in run_ip("tuntap", "show").splitlines() if row.startswith("tap0:")},
        {row for row in subprocess.check_output(
            ["nft", "list", "tables"], text=True
        ).splitlines() if " pp_" in row},
        {pid for name in ("jailer", "firecracker") for pid in subprocess.run(
            ["pgrep", "-x", name], capture_output=True, text=True, check=False
        ).stdout.splitlines()},
    )


def reservation_count():
    with sqlite3.connect("/var/lib/paperplanes/server/runtime.sqlite3") as db:
        return db.execute(
            "SELECT count(*) FROM sandboxes WHERE deleted = 0 AND ready = 0"
        ).fetchone()[0]


def api(path, method="GET", data=None):
    request = urllib.request.Request(
        "http://127.0.0.1:8080/v0" + path,
        method=method,
        data=None if data is None else json.dumps(data).encode(),
        headers={"Authorization": "Bearer " + TOKEN, "Content-Type": "application/json"},
    )
    try:
        with urllib.request.urlopen(request, timeout=100) as reply:
            return reply.status, json.loads(reply.read()) if reply.status != 204 else None
    except urllib.error.HTTPError as error:
        return error.code, json.loads(error.read())


async def until(predicate, seconds=60):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if predicate():
            return
        await asyncio.sleep(0.02)
    raise AssertionError("timed out waiting for lifecycle test")


async def node(message):
    data = json.dumps({"node_protocol_version": "v1", "message": message}).encode()
    token = Path("/etc/paperplanes/node.token").read_text().strip()
    reader, writer = await asyncio.open_unix_connection(REAL)
    try:
        writer.write(
            f"POST /node HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n"
            f"Authorization: Bearer {token}\r\nContent-Type: application/json\r\n"
            f"Content-Length: {len(data)}\r\n\r\n".encode() + data
        )
        await writer.drain()
        payload = await asyncio.wait_for(reader.read(), timeout=20)
        assert payload.startswith(b"HTTP/1.1 200"), "private node response failed"
        return json.loads(payload.split(b"\r\n\r\n", 1)[1])["message"]
    finally:
        writer.close()
        await writer.wait_closed()


async def check():
    expired = None
    delete_started = asyncio.Event()
    delete_done = asyncio.Event()
    failures = []

    async def proxy(reader, writer):
        nonlocal expired
        child = None
        try:
            header = await reader.readuntil(b"\r\n\r\n")
            fields = header[:-4].split(b"\r\n")
            length = next(
                (int(field.split(b":", 1)[1]) for field in fields[1:]
                 if field.lower().startswith(b"content-length:")),
                0,
            )
            body = await reader.readexactly(length)
            message = json.loads(body)["message"]
            injecting = message["operation"] == "create" and expired is None
            if injecting:
                expired = message["id"]
            if message["operation"] == "create" and message["profile"]["id"] == "agent-warm-failure":
                FAIL_NETWORK_DELETE.write_text("pp-" + uuid.UUID(message["id"]).hex + "\n")
            forwarded = [field for field in fields if not field.lower().startswith(b"connection:")]
            downstream, child = await asyncio.open_unix_connection(REAL)
            child.write(b"\r\n".join(forwarded + [b"Connection: close", b"", b""]) + body)
            await child.drain()
            is_cancel = message["operation"] == "delete" and message["id"] == expired
            if injecting:
                await until(GATE.is_dir)
                writer.write(b"HTTP/1.1 504 Gateway Timeout\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
            else:
                if is_cancel:
                    delete_started.set()
                reply = await asyncio.wait_for(downstream.read(), timeout=90)
                if is_cancel:
                    assert b'"result":"ok"' in reply, "node did not acknowledge terminal cleanup"
                    delete_done.set()
                writer.write(reply)
            await writer.drain()
        except (asyncio.IncompleteReadError, ConnectionResetError, BrokenPipeError):
            pass
        except Exception as error:
            failures.append(type(error).__name__)
        finally:
            if child is not None:
                child.close()
            writer.close()

    service = await asyncio.start_unix_server(proxy, path=PROXY)
    PROXY.chmod(0o660)
    os.chown(PROXY, 0, grp.getgrnam("paperplanes").gr_gid)
    await asyncio.to_thread(systemctl, "start", SERVER)
    await until(lambda: subprocess.run(
        ["curl", "-fsS", "http://127.0.0.1:8080/v0/healthz"],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    ).returncode == 0)

    before = resources()
    assert not any(before) and reservation_count() == 0
    payload = {"profile_id": "agent-warm", "labels": {}}
    first = asyncio.create_task(asyncio.to_thread(api, "/sandboxes", "POST", payload))
    await asyncio.wait_for(delete_started.wait(), timeout=70)
    assert reservation_count() == 1
    assert resources()[0] == {expired}, "temporary template must use the reserved ID"
    blocked, blocked_error = await asyncio.to_thread(api, "/sandboxes", "POST", payload)
    assert blocked == 409 and blocked_error["error"]["details"]["limit"] == 1
    await asyncio.sleep(0.2)
    assert reservation_count() == 1 and not delete_done.is_set() and not first.done()
    RELEASE.touch()
    status, _ = await asyncio.wait_for(first, timeout=25)
    assert status >= 500 and delete_done.is_set()
    assert reservation_count() == 0 and resources() == before

    status, replacement = await asyncio.to_thread(api, "/sandboxes", "POST", payload)
    assert status == 201
    try:
        namespaces = resources()[2]
        assert len(namespaces) == 1
        vmm_pids = resources()[6]
        assert len(vmm_pids) == 1
        namespace_path = f"/proc/{next(iter(vmm_pids))}/ns/net"
        links = json.loads(subprocess.check_output(
            ["nsenter", "--net=" + namespace_path, "/usr/sbin/ip", "-j", "-details",
             "link", "show", "dev", "tap0"], text=True,
        ))
        assert len(links) == 1 and links[0]["ifname"] == "tap0"
        assert links[0]["linkinfo"]["info_data"]["type"] == "tap"
        status, _ = await asyncio.to_thread(api, "/sandboxes", "POST", payload)
        assert status == 409
    finally:
        status, _ = await asyncio.to_thread(api, "/sandboxes/" + replacement["id"], "DELETE")
        assert status == 204 and resources() == before

    # Make cleanup of a newly built temporary template fail persistently.
    failure_payload = {"profile_id": "agent-warm-failure", "labels": {}}
    status, _ = await asyncio.to_thread(api, "/sandboxes", "POST", failure_payload)
    assert status >= 500 and reservation_count() == 1
    bad_netns = FAIL_NETWORK_DELETE.read_text().strip()
    assert bad_netns in resources()[2]
    failed_jail = str(uuid.UUID(bad_netns.removeprefix("pp-")))
    assert resources()[0] == {failed_jail}
    status, _ = await asyncio.to_thread(api, "/sandboxes", "POST", payload)
    assert status == 409
    FAIL_NETWORK_DELETE.unlink()
    await until(lambda: reservation_count() == 0 and resources() == before)

    # Delay a registered cold create inside network setup. Suspend only the
    # scheduler so the node can be tested without a concurrent Delete.
    GATE.rmdir()
    RELEASE.unlink()
    expired_id = str(uuid.uuid4())
    cold_profile = json.loads(Path("/etc/paperplanes/profiles/agent.json").read_text())
    pid = int(subprocess.check_output(["systemctl", "show", SERVER, "-p", "MainPID", "--value"]))
    os.kill(pid, signal.SIGSTOP)
    try:
        deadline = time.monotonic_ns() // 1000 + 3_000_000
        delayed = asyncio.create_task(node({"operation": "create", "id": expired_id,
            "profile": cold_profile, "expires_at_us": deadline}))
        await until(GATE.is_dir)
        assert expired_id in resources()[0] and not resources()[6]
        await asyncio.sleep(max(0, (deadline - time.monotonic_ns() // 1000) / 1_000_000) + 0.1)
        RELEASE.touch()
        result = await asyncio.wait_for(delayed, timeout=20)
        assert result["result"] == "error" and "deadline expired" in result["value"]
        assert resources() == before
    finally:
        RELEASE.touch()
        os.kill(pid, signal.SIGCONT)

    # Start a real VM with an init that never reports readiness. Observe its
    # process exit independently of the subsequent cgroup and network cleanup.
    readiness_id = str(uuid.uuid4())
    cold_profile["guest"]["kernel_args"] = ["init=/usr/bin/sleep", "30"]
    os.kill(pid, signal.SIGSTOP)
    try:
        expiry_us = time.monotonic_ns() // 1000 + 3_000_000
        blocked = asyncio.create_task(node({"operation": "create", "id": readiness_id,
            "profile": cold_profile, "expires_at_us": expiry_us}))
        await until(lambda: readiness_id in resources()[1] and bool(resources()[6]), seconds=2.5)
        await until(lambda: not resources()[6], seconds=5)
        grace_us = time.monotonic_ns() // 1000 - expiry_us
        result = await blocked
        assert result["result"] == "error" and "deadline expired" in result["value"]
        assert 0 <= grace_us < 2_000_000 and resources() == before, grace_us
    finally:
        os.kill(pid, signal.SIGCONT)

    orphan = str(uuid.uuid4())
    profile = json.loads(Path("/etc/paperplanes/profiles/agent-warm.json").read_text())
    pid = int(subprocess.check_output(["systemctl", "show", SERVER, "-p", "MainPID", "--value"]))
    os.kill(pid, signal.SIGSTOP)
    try:
        reply = await node({"operation": "create", "id": orphan, "profile": profile,
                            "expires_at_us": time.monotonic_ns() // 1000 + 30_000_000})
    finally:
        os.kill(pid, signal.SIGCONT)
    assert reply["result"] == "ok"
    orphan_dir = VOLUME / "jails/firecracker" / str(uuid.uuid4())
    orphan_dir.mkdir(mode=0o700)
    await until(lambda: resources() == before, seconds=15)
    assert reservation_count() == 0 and not failures, failures
    service.close()
    await service.wait_closed()
    print(json.dumps({
        "gateway_timeout_injected_during_warm_lookup": True,
        "reservation_held_until_node_ack": True,
        "capacity_before_during_after": [1, 0, 1],
        "remaining_jails_cgroups_netns_veth_taps_nft_tables_processes": [len(items) for items in resources()],
        "guest_tap_observed_and_removed": True,
        "template_cleanup_failure_kept_reservation_until_reaped": True,
        "registered_cold_create_blocked_at_expired_deadline": True,
        "readiness_exit_after_deadline_ms": round(grace_us / 1000, 3),
        "orphan_vm_and_untracked_jail_reaped": True,
    }))


def main():
    wrapper = Path("/usr/local/lib/paperplanes-security-recheck/ip")
    wrapper.parent.mkdir(mode=0o755)
    wrapper.write_text(
        "#!/bin/sh\nset -eu\n"
        f'if [ "$#" -ge 3 ] && [ "$1" = netns ] && [ "$2" = del ] && [ -s "{FAIL_NETWORK_DELETE}" ]; then\n'
        f'  if [ "$3" = "$(cat "{FAIL_NETWORK_DELETE}")" ]; then exit 1; fi\n'
        'fi\n'
        f'if [ "$#" -ge 2 ] && [ "$1" = netns ] && [ "$2" = add ] && mkdir "{GATE}" 2>/dev/null; then\n'
        f'  for i in $(seq 1 1500); do [ ! -e "{RELEASE}" ] || break; sleep 0.02; done\n'
        "fi\nexec /usr/sbin/ip \"$@\"\n"
    )
    wrapper.chmod(0o755)
    node_override = Path("/etc/systemd/system") / (NODE + ".d") / "zz-security-recheck.conf"
    server_override = Path("/etc/systemd/system") / (SERVER + ".d") / "zz-security-recheck.conf"
    server_override.parent.mkdir(exist_ok=True)
    unit = Path("instrumented/install/paperplanes-server.service").read_text()
    command = next(line for line in unit.splitlines() if line.startswith("ExecStart="))
    command = command.replace("$" + "{MAX_SANDBOXES}", "1")
    try:
        systemctl("stop", SERVER, NODE, "paperplanes-node.socket")
        node_override.write_text("[Service]\n"
            'Environment="PATH=/usr/local/lib/paperplanes-security-recheck:'
            '/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"\n')
        server_override.write_text(f"[Service]\nExecStart=\n{command} --node-socket {PROXY}\n")
        systemctl("daemon-reload")
        systemctl("start", NODE)
        asyncio.run(check())
    finally:
        RELEASE.touch()
        systemctl("stop", SERVER, NODE, "paperplanes-node.socket")
        for path in (node_override, server_override, PROXY, RELEASE, FAIL_NETWORK_DELETE, wrapper):
            path.unlink(missing_ok=True)
        if GATE.is_dir():
            GATE.rmdir()
        wrapper.parent.rmdir()
        systemctl("daemon-reload")


async def check_pool(profile):
    await until(lambda: subprocess.run(
        ["curl", "-fsS", "http://127.0.0.1:8080/v0/healthz"],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
    ).returncode == 0, seconds=90)
    paused_pool = resources()
    assert len(paused_pool[0]) == len(paused_pool[1]) == len(paused_pool[2]) == 1
    expired_request = str(uuid.uuid4())
    reply = await node({
        "operation": "create", "id": expired_request, "profile": profile,
        "expires_at_us": time.monotonic_ns() // 1000 - 1,
    })
    assert reply["result"] == "error" and "expired" in reply["value"]
    assert resources() == paused_pool and reservation_count() == 0
    status, created = await asyncio.to_thread(api, "/sandboxes", "POST", {"profile_id": profile["id"]})
    assert status == 201 and created["id"] not in paused_pool[0]
    assert resources() == paused_pool
    status, _ = await asyncio.to_thread(api, "/sandboxes/" + created["id"], "DELETE")
    assert status == 204 and not any(resources())
    print(json.dumps({"expired_request_preserved_paused_pool": True,
                      "next_request_adopted_same_jail_and_namespace": True,
                      "pool_resources_removed_on_delete": True}))



    command = """
import importlib.util
import time
spec = importlib.util.spec_from_file_location("validator", "instrumented/install/validate-metal.py")
validator = importlib.util.module_from_spec(spec)
spec.loader.exec_module(validator)
with validator.isolate_node_restore():
    print("isolated", flush=True)
    time.sleep(600)
"""
    worker = await asyncio.create_subprocess_exec(
        "python3", "-B", "-c", command,
        stdout=asyncio.subprocess.PIPE,
    )
    try:
        assert await asyncio.wait_for(worker.stdout.readline(), timeout=20) == b"isolated\n"
        worker.kill()
        await worker.wait()
        await until(lambda: subprocess.run(
            ["curl", "-fsS", "http://127.0.0.1:8080/v0/healthz"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
        ).returncode == 0, seconds=55)
        print(json.dumps({"watchdog_recovered_api_after_validator_sigkill": True}))
    finally:
        if worker.returncode is None:
            worker.kill()
            await worker.wait()


def run_pool():
    config = Path("/etc/paperplanes/profiles")
    profile = json.loads((config / "agent-warm.json").read_text())
    profile["id"] = "agent-warm-pool"
    profile["start"]["pool_size"] = 1
    pool_file = config / "agent-warm-pool.json"
    try:
        systemctl("stop", SERVER, NODE, "paperplanes-node.socket")
        pool_file.write_text(json.dumps(profile))
        os.chown(pool_file, 0, grp.getgrnam("paperplanes").gr_gid)
        pool_file.chmod(0o640)
        systemctl("start", NODE, SERVER)
        asyncio.run(check_pool(profile))
    finally:
        systemctl("stop", SERVER, NODE, "paperplanes-node.socket")
        pool_file.unlink(missing_ok=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dedicated-metal", action="store_true",
                        help="confirm this host is disposable and reserved for validation")
    parser.add_argument("mode", choices=("lifecycle", "pool"))
    args = parser.parse_args()
    if not args.dedicated_metal or os.geteuid() != 0:
        parser.error("run as root on a dedicated metal validation host")
    if any(resources()) or reservation_count():
        parser.error("the installed validation runtime must have no sandbox resources")
    TOKEN = Path("admin-token").read_text().strip()
    if args.mode == "pool":
        run_pool()
    else:
        main()
