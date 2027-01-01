#!/usr/bin/env python3
"""Run the extra server's own shut-off script against local stand-ins for EC2 metadata and the runtime."""
import base64
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading

SCRIPT = Path(__file__).resolve().parents[1] / "host/extra.sh"
ENROLLMENT = {"account_id": "account-1", "host_id": "extra-1"}


def stamp(**ahead):
    return (datetime.now(timezone.utc) + timedelta(**ahead)).strftime("%Y-%m-%dT%H:%M:%SZ")


class Fake(BaseHTTPRequestHandler):
    tags, blockers, answer = {}, [], None

    def log_message(self, *_):
        pass

    def reply(self, code, body):
        self.send_response(code)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_PUT(self):
        self.reply(200, b"token")

    def do_GET(self):
        if self.path == "/hosted/v1/elastic":
            assert self.headers["Authorization"] == "Bearer secret-value"
            self.reply(200, json.dumps({"boot_id": "boot-1", "state": {"admission": "open", "epoch": 2}}).encode())
            return
        assert self.headers["X-aws-ec2-metadata-token"] == "token"
        value = self.tags.get(self.path.removeprefix("/latest/meta-data/tags/instance/"))
        self.reply(200 if value else 404, (value or "").encode())

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert self.path == "/hosted/v1/elastic/inventory" and self.headers["Authorization"] == "Bearer secret-value"
        assert {key: request[key] for key in ENROLLMENT} == ENROLLMENT and request["epoch"] == 2
        assert request["boot_id"] == "boot-1" and len(request["nonce"]) == 32
        if self.answer is not None:
            self.reply(*self.answer)
            return
        claims = json.dumps({"blockers": [{"reason": reason, "count": 1} for reason in self.blockers], "é": "??>>"},
                            ensure_ascii=False)
        part = base64.urlsafe_b64encode(claims.encode()).rstrip(b"=").decode()
        self.reply(200, json.dumps({"receipt": f"header.{part}.signature"}).encode())


def scenario(tags=None, *, saved=None, joined=True, lost=(), blockers=(), answer=None, runtime=True, action="finish"):
    """Returns whether the server powered off, its output, and its files."""
    Fake.tags, Fake.blockers, Fake.answer = tags or {}, list(blockers), answer
    with tempfile.TemporaryDirectory() as folder, ThreadingHTTPServer(("127.0.0.1", 0), Fake) as server:
        threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True).start()
        root = Path(folder)
        (root / "bin").mkdir()
        calls = root / "calls"
        calls.touch()
        control = root / "bin/systemctl"
        control.write_text(f'#!/bin/sh\necho "$*" >> {calls}\n')
        control.chmod(0o755)
        if saved is not None:
            (root / "var/lib/paperplanes-extra").mkdir(parents=True)
            (root / "var/lib/paperplanes-extra/stop-at").write_text(f"{saved}\n")
        if joined:
            (root / "etc/paperplanes").mkdir(parents=True)
            (root / "etc/paperplanes/hosted.json").write_text(json.dumps({"enrollment": ENROLLMENT}))
            (root / "var/lib/paperplanes-bootstrap").mkdir(parents=True)
            (root / "var/lib/paperplanes-bootstrap/lifecycle").write_text("secret-value\n")
        for name in lost:
            (root / name).unlink()
        address = f"http://127.0.0.1:{server.server_port}"
        result = subprocess.run(["bash", str(SCRIPT), action], capture_output=True, text=True, timeout=30, env={
            "PATH": f"{root / 'bin'}:{os.environ['PATH']}", "PP_EXTRA_ROOT": folder, "PP_EXTRA_RETRY": "0",
            "PP_EXTRA_IMDS": address, "PP_EXTRA_RUNTIME": address if runtime else "http://127.0.0.1:1"})
        server.shutdown()
        files = {str(path.relative_to(root)): path.read_text() for path in root.rglob("*") if path.is_file()}
    assert result.returncode == 0, result
    assert "secret-value" not in result.stdout + result.stderr
    return "poweroff" in files["calls"], result.stdout + result.stderr, files


def main():
    lease, stop = stamp(hours=23, minutes=50), stamp(hours=24)
    good = {"PaperplanesLeaseDeadline": lease, "PaperplanesStopAt": stop}
    off, _, files = scenario(good, action="prepare", joined=False)
    assert not off and "enable --now paperplanes-extra.timer" in files["calls"]
    dropin = files["etc/systemd/system/paperplanes-server.service.d/30-extra.conf"].splitlines()
    assert dropin == ["[Service]", "Environment=PP_HOSTED_ELASTIC=1", f"Environment=PP_HOSTED_LEASE_DEADLINE={lease}",
                      "Environment=PP_HOSTED_RECLAIM_FINISHED=1"]
    expected = int(datetime.strptime(stop, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=timezone.utc).timestamp())
    assert int(files["var/lib/paperplanes-extra/stop-at"]) == expected

    # Without a sound end time the server must not start working.
    for name, tags in {
        "no tags": {}, "no stop": {"PaperplanesLeaseDeadline": lease},
        "not a time": {**good, "PaperplanesStopAt": "tomorrow"},
        "text in a time": {**good, "PaperplanesLeaseDeadline": lease + "\nEnvironment=X=1"},
        "already over": {"PaperplanesLeaseDeadline": stamp(hours=-2), "PaperplanesStopAt": stamp(hours=1)},
        "wrong order": {"PaperplanesLeaseDeadline": stop, "PaperplanesStopAt": lease},
        "too long": {"PaperplanesLeaseDeadline": stamp(hours=80), "PaperplanesStopAt": stamp(hours=81)},
    }.items():
        off, _, files = scenario(tags, action="prepare", joined=False)
        assert off and "var/lib/paperplanes-extra/stop-at" not in files, name

    past = int(datetime.now().timestamp()) - 1
    checks = {
        "before its end": (dict(saved=past + 600), False),
        "empty": (dict(saved=past, blockers=["admission_open"]), True),
        "empty and closed": (dict(saved=past), True),
        "never joined": (dict(saved=past, joined=False), True),
        "settings lost": (dict(saved=past, lost=["etc/paperplanes/hosted.json"]), False),
        "key lost": (dict(saved=past, lost=["var/lib/paperplanes-bootstrap/lifecycle"]), False),
        "end lost": (dict(saved=None), False),
        "end not a time": (dict(saved="x[$(touch wrong)]"), False),
        "protected": (dict(saved=past, blockers=["admission_open", "protected"]), False),
        "backup": (dict(saved=past, blockers=["backup_unfinished"]), False),
        "a new reason": (dict(saved=past, blockers=["added_later"]), False),
        "runtime down": (dict(saved=past, runtime=False), False),
        "runtime error": (dict(saved=past, answer=(500, b"{}")), False),
        "no receipt": (dict(saved=past, answer=(200, b"{}")), False),
        "not a receipt": (dict(saved=past, answer=(200, b'{"receipt":"a.b.c"}')), False),
        "no blockers": (dict(saved=past, answer=(200, b'{"receipt":"a.e30.c"}')), False),
        "empty reply": (dict(saved=past, answer=(200, b"")), False),
    }
    for name, (options, expected) in checks.items():
        off, output, _ = scenario(**options)
        assert off is expected, (name, output)
        assert expected or name == "before its end" or "stays" in output, (name, output)
    print(f"The extra server's shut-off passed {len(checks) + 8} cases.")


if __name__ == "__main__":
    main()
