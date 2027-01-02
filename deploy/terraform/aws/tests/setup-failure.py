#!/usr/bin/env python3
"""Run the server setup script with failing steps and read the log it leaves.

The script runs in a temporary folder with stand-ins for the system commands. No AWS
command or network request is made. Needs Linux with Bash, jq, Git and OpenSSL.
"""
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import tempfile
import time

MODULE = Path(__file__).resolve().parents[1]
COMMIT = "a" * 40
LAST = re.compile(r'^Setup failed at step "([^"]+)" \(line (\d+|unknown), exit (\d+)\)\.$')

HEX = "0123456789abcdef" * 4
SECRETS = {
    HEX: f"runtime said {HEX} twice",
    "hunter2secret": 'config {"api_token": "hunter2secret", "port": 8080}',
    "s3cr3tvalue": "PP_ADMIN_PASSWORD=s3cr3tvalue",
    "shortbearer": "sent Authorization: Bearer shortbearer",
    "X-Amz-Signature": "GET https://bucket.example.com/key?X-Amz-Credential=abc&X-Amz-Signature=0011",
    "user:pass": "fetch https://user:pass@example.com/file",
    "AKIAIOSFODNN7EXAMPLE": "using AKIAIOSFODNN7EXAMPLE now",
    "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY": "value wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
    "eyJhbGciOiJIUzI1NiJ9": "jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJl",
    "MIIEowIBAAKCAQEA": "-----BEGIN PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END PRIVATE KEY-----",
}


def program(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("#!/bin/bash\n" + text, encoding="utf-8")
    path.chmod(0o755)


def prepare(root, **settings):
    """A server on which every step works."""
    tools, files = root / "bin", root / "files"
    for name in ("etc/apt/sources.list.d", "etc/nginx/sites-enabled", "etc/systemd/system", "var/lib",
                 "usr/local/bin", "usr/local/lib/paperplanes"):
        (root / name).mkdir(parents=True)
    (root / "etc/fstab").write_text("")
    (root / "etc/apt/sources.list.d/ubuntu.sources").write_text("URIs: http://archive.ubuntu.com/ubuntu/\n")
    for name in ("durable_files.sh", "ebs-device.sh"):
        shutil.copy(MODULE / "host" / name, root / "usr/local/lib/paperplanes")
    for name in ("apt-get", "systemctl", "mountpoint", "sleep", "sync"):
        program(tools / name, "exit 0\n")
    # The journal holds an ordinary line, every secret, and another ordinary line.
    (files / "journal").parent.mkdir()
    (files / "journal").write_text("\n".join(["node started", *SECRETS.values(), "the node could not open /dev/kvm"]) + "\n")
    program(tools / "journalctl", f'echo "log of $3"\ncat {files}/journal\n')
    program(files / "pilot-linux-x86_64/pilot", "echo --hosted-enrollment-sha256\n")
    subprocess.run(["tar", "-C", files, "-czf", files / "pilot.tar.gz", "pilot-linux-x86_64"], check=True)
    program(tools / "curl", f'cp {files}/pilot.tar.gz "${{!#}}"\n')
    program(files / "installer", f"echo installing\nprintf '#!/bin/bash\\necho --hosted-config\\n' > {tools}/paperplanes\n"
                                 f"chmod +x {tools}/paperplanes\n")
    program(tools / "git", f"""
if [[ "$*" == *"rev-parse HEAD" ]]; then echo {COMMIT}; exit; fi
mkdir -p "${{!#}}/install" "${{!#}}/profiles"
echo '{{"id":"agent"}}' > "${{!#}}/profiles/agent.json"
cp {files}/installer "${{!#}}/install/install.sh"
""")
    config = {
        "spot_log_group": None, "sandbox_gib": 128, "max_sandboxes": 1,
        "runtime": {"tag": "v0.0.1", "commit": COMMIT, "checksums_sha256": "b" * 64},
        "pilot": {"tag": "v0.0.1", "archive_sha256": hashlib.sha256((files / "pilot.tar.gz").read_bytes()).hexdigest()},
    } | settings
    (root / "etc/paperplanes-bootstrap.json").write_text(json.dumps(config))
    script = (MODULE / "host/bootstrap.sh").read_text(encoding="utf-8")
    for folder in ("/etc/", "/var/lib/", "/usr/local/"):
        script = re.sub(rf"(?<![\w.}}]){folder}", f"{root}{folder}", script)
    (root / "bootstrap.sh").write_text(script, encoding="utf-8")
    return tools, files


def start(root):
    return subprocess.Popen(
        ["bash", str(root / "bootstrap.sh")], env={**os.environ, "PATH": f"{root}/bin:{os.environ['PATH']}", "TMPDIR": str(root)},
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, start_new_session=True)


def check_failure(name, step, source, *, message="", status=1, change=None, stop=False, **settings):
    """SOURCE is the start of the line that fails."""
    with tempfile.TemporaryDirectory() as folder:
        root = Path(folder)
        tools, files = prepare(root, **settings)
        if change:
            change(root, tools, files)
        process = start(root)
        if stop:
            while not (root / "waiting").exists():
                assert process.poll() is None, process.communicate()[0]
                time.sleep(0.05)
            os.killpg(process.pid, signal.SIGTERM)
        log = process.communicate(timeout=60)[0]
        assert process.returncode != 0, (name, log)
        assert message in log, (name, log)
        found = LAST.match(log.splitlines()[-1])
        assert found, (name, log)
        assert found[1] == step, (name, found[0])
        if source is not None:
            lines = (MODULE / "host/bootstrap.sh").read_text(encoding="utf-8").splitlines()
            assert lines[int(found[2]) - 1].strip().startswith(source), (name, found[0], lines[int(found[2]) - 1])
            assert int(found[3]) == status, (name, found[0])
        for unit in ("paperplanes-node", "paperplanes-server", "cloud-final"):
            assert f"--- Last log lines of {unit}:\n" in log, (name, log)
        assert log.count("the node could not open /dev/kvm") == 3, (name, log)
        assert "Filesystem" in log and "Mem:" in log, (name, log)
        for secret in (*SECRETS, "b" * 64):
            assert secret not in log, (name, secret)
        for token in (root / "var/lib/paperplanes-bootstrap").glob("*"):
            assert token.read_text().strip() not in log, (name, token.name)
        # Pilot keeps the last 16 KiB, so this report must fit.
        assert len(log[log.index("--- Setup failed"):].encode()) < 14_000, name
        assert not (root / "var/lib/paperplanes-bootstrap/ready").exists()
        assert not list(root.glob("tmp.*")), (name, "the temporary folder is still there")
    print(f"Explained: {name}")


def replace(name, text):
    return lambda root, tools, files: program(tools / name, text)


def main():
    with tempfile.TemporaryDirectory() as folder:
        root = Path(folder)
        prepare(root)
        process = start(root)
        log = process.communicate(timeout=60)[0]
        assert process.returncode == 0 and "Setup failed" not in log, log
        assert (root / "var/lib/paperplanes-bootstrap/ready").exists()
        assert not list(root.glob("tmp.*"))
    print("A setup that works prints no report.")

    check_failure("packages", "install packages", "install_packages ca-certificates",
                  message="Could not install the packages.",
                  change=replace("apt-get", '[[ "$1" == update ]]\n'))
    check_failure("no volume", "prepare the sandbox volume", "fail ",
                  message="volume did not appear", change=replace("mountpoint", "exit 1\n"))
    block = next((path for path in Path("/dev").iterdir() if path.is_block_device()), None)
    if block is None:
        print("Skipped the volume size: this machine has no block device to look at.")
    else:
        def wrong_size(root, tools, files):
            script = root / "bootstrap.sh"
            script.write_text(script.read_text().replace("/dev/nvme*n1", str(block)).replace(
                "| is_sandbox_ebs", "| cat"))
            program(tools / "mountpoint", "exit 1\n")
            program(tools / "lsblk", '[[ "$*" == *MODEL* ]] && echo "Amazon Elastic Block Store" || echo disk\n')
            program(tools / "nvme", "exit 0\n")
            program(tools / "blockdev", "echo 1000\n")
        check_failure("volume size", "prepare the sandbox volume", "fail ",
                      message="has 1000 bytes instead of 137438953472", change=wrong_size)
    check_failure("download", "download Pilot", "curl -fsSL", status=22,
                  message="returned error: 503",
                  change=replace("curl", "echo 'The requested URL returned error: 503' >&2\nexit 22\n"))
    check_failure("altered Pilot", "download Pilot", "fail ",
                  message="does not match its pinned digest", pilot={"tag": "v0.0.1", "archive_sha256": "b" * 64})
    check_failure("clone", "download the runtime", "git -c", status=128,
                  message="could not resolve host",
                  change=replace("git", "echo 'fatal: could not resolve host' >&2\nexit 128\n"))
    check_failure("moved tag", "download the runtime", "fail ", message="does not point to its pinned commit",
                  runtime={"tag": "v0.0.1", "commit": "c" * 40, "checksums_sha256": "b" * 64})
    check_failure("egress mode", "download the runtime", "*) fail", message="Unknown sandbox egress mode.",
                  guest_egress="other")
    check_failure("installer", "install the runtime", 'bash "$stage/runtime/install', status=7,
                  message="no space left",
                  change=lambda root, tools, files: program(files / "installer", "echo 'no space left' >&2\nexit 7\n"))
    check_failure("old runtime", "install the runtime", "fail ",
                  message="has no hosted mode",
                  change=lambda root, tools, files: program(tools / "paperplanes", "exit 0\n") or
                  program(files / "installer", "exit 0\n"))
    check_failure("stopped", "install the runtime", None, stop=True,
                  change=lambda root, tools, files: program(
                      files / "installer", f"touch {root}/waiting\nexec /bin/sleep 30\n"))


if __name__ == "__main__":
    main()
