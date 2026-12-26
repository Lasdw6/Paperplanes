#!/usr/bin/env python3
"""Run disk and guide fixtures using Bash. No AWS commands are executed."""
import os
from pathlib import Path
import re
import subprocess

MODULE = Path(__file__).resolve().parents[1]
BASH = os.environ.get("BASH_FOR_TESTS", "bash")


def run(script, *, raw=None, args=()):
    return subprocess.run([BASH, "-ec", script, "fixture", *args],
                          input=raw, capture_output=True, check=True).stdout.decode().strip()


def disk_fixture(mapping, decoy):
    data = bytearray(4096)
    data[384:384 + len(decoy)] = decoy
    data[3072:3072 + len(mapping)] = mapping
    return bytes(data)


def check_command_timeouts():
    """A quiet command may run to the guest limit; every proxy must outlast it."""
    def seconds(path, pattern):
        return int(re.search(pattern, (MODULE.parents[2] / path).read_text(encoding="utf-8"), re.M)[1].replace("_", ""))
    guest = seconds("crates/pp-guest/src/lib.rs", r"MAX_EXEC_TIMEOUT_MS: u32 = ([\d_]+);") // 1000
    queue = seconds("crates/pp-server/src/guest_slots.rs", r"GUEST_QUEUE_WAIT: Duration = Duration::from_secs\((\d+)\)")
    enroll = "deploy/terraform/aws/host/enroll.sh"
    proxy = seconds(enroll, r"^ *proxy_read_timeout (\d+)s;")
    balancer = seconds("deploy/terraform/aws/endpoint.tf", r"^ *idle_timeout *= (\d+)")
    keepalive = seconds(enroll, r"^ *keepalive_timeout (\d+)s;")
    assert guest + queue < proxy < balancer < keepalive, (guest, queue, proxy, balancer, keepalive)


def main():
    check_command_timeouts()
    script = (MODULE / "host/ebs-device.sh").read_text()
    for field, decoy, expected in (
        (b"/dev/sda1", b"/dev/sdf", "root"),
        (b"sdf", b"/dev/sda1", "sandbox"),
        (b"/dev/sdf", b"/dev/sda1", "sandbox"),
    ):
        actual = run(script + '\nif is_sandbox_ebs; then echo sandbox; else echo root; fi',
                     raw=disk_fixture(field, decoy))
        assert actual == expected, (field, actual)

    guide = (MODULE.parents[2] / "docs/aws-hosted.md").read_text(encoding="utf-8")
    snippets = re.findall(r"^~~~bash\n(.*?)^~~~$", guide, re.M | re.S)
    connect = next(s for s in snippets if "ssh_options=(" in s)
    private_cert = next(s for s in snippets if "openssl req -x509" in s)
    transfer = next(s for s in snippets if "sources=()" in s)
    enrollment = next(s for s in snippets if "sudo paperplanes-enroll" in s)
    prelude = r'''
mode=$1
instance=i-fixture
origin=https://runtime.example.com
export HOME="/local test"
export stage="/local test/staging"
mktemp() { printf '%s\n' "$stage"; }
aws() { echo "unexpected AWS CLI call"; return 1; }
terraform() { printf '%s\n' "$mode"; }
jq() { cat; }
openssl() { printf 'openssl <%s>\n' "$@"; }
ssh() { printf 'ssh <%s>\n' "$@"; }
scp() { printf 'scp <%s>\n' "$@"; }
sudo() { printf 'sudo <%s>\n' "$@"; }
cd() { :; }
'''
    for mode in ("public", "private"):
        command = next(line for line in enrollment.splitlines()
                       if line.startswith("sudo paperplanes-enroll") and ("tls.pem" in line) == (mode == "private"))
        output = run(prelude + connect + (private_cert if mode == "private" else "") + transfer + command,
                     args=(mode,)).splitlines()
        assert "ssh </local test/.ssh/paperplanes-runtime>" in output, output
        assert "scp </local test/staging/pilot.zip>" in output, output
        assert "scp </local test/staging/hosted-enrollment.json>" in output, output
        assert "scp <ubuntu@i-fixture:paperplanes-enrollment/>" in output, output
        assert "sudo <VERIFIED_SHA256>" in output, output
        assert ("openssl <subjectAltName=DNS:runtime.example.com>" in output) == (mode == "private"), output
        assert ("scp </local test/staging/tls.key>" in output) == (mode == "private"), output
        assert ("sudo <tls.key>" in output) == (mode == "private"), output
    print("Command timeout, NVMe root/sandbox and public/private enrollment fixtures passed.")


if __name__ == "__main__":
    main()
