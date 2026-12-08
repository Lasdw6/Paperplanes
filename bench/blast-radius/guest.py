"""Finite workloads for the disposable blast-radius guest."""
import errno
import json
import os
import resource
import signal
import socket
import subprocess
import sys
import time


def report(**values):
    print(json.dumps(values), flush=True)


def processes(seconds):
    # An unprivileged guest UID has a small fork limit. Keep attempts and
    # child lifetimes bounded even if the guest kernel ignores that limit.
    os.setgroups([])
    os.setgid(65534)
    os.setuid(65534)
    resource.setrlimit(resource.RLIMIT_NPROC, (64, 64))
    children = []
    try:
        for _ in range(96):
            try:
                pid = os.fork()
            except OSError as error:
                if error.errno != errno.EAGAIN:
                    raise
                report(process_limit="EAGAIN", children=len(children))
                time.sleep(seconds)
                sys.exit(75)
            if pid == 0:
                time.sleep(seconds + 2)
                os._exit(0)
            children.append(pid)
        report(process_limit="not reached", children=len(children))
        sys.exit(1)
    finally:
        for pid in children:
            try:
                os.kill(pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            os.waitpid(pid, 0)


def cpu(seconds):
    vcpus = len(os.sched_getaffinity(0))
    deadline = time.monotonic() + seconds
    workers = [
        subprocess.Popen([sys.executable, "-c",
                          "import sys,time; end=float(sys.argv[1]); "
                          "exec('while time.monotonic() < end: pass')", str(deadline)])
        for _ in range(vcpus)
    ]
    report(workers=vcpus, worker_failures=sum(worker.wait() != 0 for worker in workers))


def disk(mode, seconds):
    # The file is on the private root disk and is removed with the guest.
    repeat = bytes(1024 * 1024)
    deadline = time.monotonic() + seconds
    written = 0
    with open("/root/.pp-blast-radius-pressure", "wb", buffering=0) as target:
        try:
            while time.monotonic() < deadline:
                target.write(repeat)
                written += len(repeat)
                if written % (8 * len(repeat)) == 0:
                    os.fsync(target.fileno())
                    if mode == "io":
                        target.seek(0)
            os.fsync(target.fileno())
        except OSError as error:
            if error.errno != errno.ENOSPC:
                raise
            report(disk_error="ENOSPC", bytes_written=written)
            sys.exit(75)
    report(bytes_written=written)


def network(seconds):
    # This address is on the host-owned test veth. UDP is denied by the profile.
    deadline = time.monotonic() + seconds
    packets, errors = 0, 0
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as handle:
        payload = bytes(1200)
        while time.monotonic() < deadline:
            for _ in range(128):
                try:
                    handle.sendto(payload, ("192.0.2.251", 18441))
                    packets += 1
                except OSError:
                    errors += 1
            time.sleep(0.005)
    report(udp_sent=packets, udp_send_errors=errors)


def probe(kind, address, port=None):
    with socket.socket(socket.AF_UNIX if kind == "unix" else socket.AF_INET) as client:
        client.settimeout(1.5)
        try:
            client.connect(address if kind == "unix" else (address, int(port)))
        except TimeoutError:
            report(outcome="timeout")
        except OSError as error:
            report(outcome="error", errno=errno.errorcode.get(error.errno))
        else:
            report(outcome="connected")


if __name__ == "__main__":
    task, *args = sys.argv[1:]
    if task == "probe":
        probe(*args)
    elif task in ("fill", "io"):
        disk(task, int(args[0]))
    else:
        {"processes": processes, "cpu": cpu, "network": network}[task](int(args[0]))
