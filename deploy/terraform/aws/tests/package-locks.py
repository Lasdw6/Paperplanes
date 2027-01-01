"""Exercise real APT locks inside the disposable Ubuntu bootstrap fixture."""
import fcntl
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time

if os.geteuid() != 0 or not Path("/.dockerenv").is_file():
    sys.exit("Run this test only inside the disposable Ubuntu bootstrap fixture.")

host = Path(sys.argv[1])
installer = host / "../../../../install/install.sh"


def start(script, package, env):
    # Run the real function without requiring a host, systemd or runtime artifacts.
    function = re.search(r"^install_packages\(\) \{.*?^\}", script.read_text(), re.M | re.S)[0]
    return subprocess.Popen(
        ["bash", "-eu", "-c", function + '\ninstall_packages "$1"', "fixture", package],
        env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
    )


def check_lock(script, lock, action, package, calls, env):
    calls.write_text("")
    with open(lock, "a") as held:
        fcntl.lockf(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
        process = start(script, package, env)
        deadline = time.monotonic() + 30
        while action not in calls.read_text().splitlines() and process.poll() is None:
            assert time.monotonic() < deadline, f"{script.name} never tried apt-get {action}"
            time.sleep(0.05)
        try:
            output, _ = process.communicate(timeout=4)
        except subprocess.TimeoutExpired:
            pass
        else:
            raise AssertionError(f"{script.name} stopped while {lock} was held:\n{output}")
        fcntl.lockf(held, fcntl.LOCK_UN)

    output, _ = process.communicate(timeout=60)
    assert process.returncode == 0, output
    result = subprocess.check_output(["dpkg-query", "-W", "-f=${Status}", package], text=True)
    assert result == "install ok installed", result
    print(f"{script.name} waited for {lock} and installed the package.")


with tempfile.TemporaryDirectory(prefix="paperplanes-apt-") as directory:
    scratch = Path(directory)
    calls = scratch / "calls"
    apt = scratch / "apt-get"
    apt.write_text(
        '#!/bin/bash\nfor arg; do\n'
        '  case "$arg" in update|install) printf "%s\\n" "$arg" >> "$APT_TEST_CALLS"; break;; esac\n'
        'done\nexec /usr/bin/apt-get "$@"\n'
    )
    apt.chmod(0o755)
    env = {**os.environ, "PATH": f"{directory}:{os.environ['PATH']}", "APT_TEST_CALLS": str(calls)}

    cases = [
        (host / "bootstrap.sh", "/var/cache/apt/archives/lock", "install", "ed"),
        (host / "bootstrap.sh", "/var/lib/dpkg/lock-frontend", "install", "hello"),
        (host / "bootstrap.sh", "/var/lib/dpkg/lock", "install", "sl"),
        (installer, "/var/cache/apt/archives/lock", "install", "tree"),
        (installer, "/var/lib/dpkg/lock-frontend", "install", "bc"),
        (installer, "/var/lib/dpkg/lock", "install", "colordiff"),
        (installer, "/var/lib/apt/lists/lock", "update", "units"),
    ]
    for script, lock, action, package in cases:
        check_lock(script, lock, action, package, calls, env)
    for script in (host / "bootstrap.sh", installer):
        calls.write_text("")
        process = start(script, "paperplanes-test-package-does-not-exist", env)
        output, _ = process.communicate(timeout=45)
        assert process.returncode != 0 and "Unable to locate package" in output, output
        assert calls.read_text().splitlines().count("install") == 1
        print(f"{script.name} did not retry an unknown package.")
