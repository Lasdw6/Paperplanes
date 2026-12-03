#!/usr/bin/env python3
"""Verify fsynced marker data in offline copies of crashed sandbox disks."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
from uuid import UUID


def check(storage, marker):
    id = str(UUID(marker["id"]))
    guest_path = marker["guest_path"]
    if guest_path != "/root/.paperplanes-reliability-marker":
        raise ValueError("Unexpected guest marker path")
    instance = str(UUID(marker["instance_id"]))
    root = storage / "jails/firecracker" / instance / "root"
    disk = root / "rootfs-upper.ext4"
    internal = "/upper" + guest_path
    if not disk.is_file():
        disk = root / "rootfs.ext4"
        internal = guest_path
    result = {"id": id, "before_runtime_start": True, "fsck_ok": False}
    if not disk.is_file() or disk.is_symlink():
        return {**result, "error": "Writable sandbox disk missing"}
    with tempfile.TemporaryDirectory(prefix="pp-reliability-disk-", dir=storage) as tmp:
        copy = Path(tmp) / "disk.ext4"
        output = Path(tmp) / "marker"
        subprocess.run(["cp", "--reflink=auto", "--sparse=always", str(disk), str(copy)], check=True)
        repair = subprocess.run(["e2fsck", "-p", "-E", "journal_only", str(copy)], capture_output=True, text=True)
        verify = subprocess.run(["e2fsck", "-fn", str(copy)], capture_output=True, text=True)
        result.update({"journal_replay_exit": repair.returncode, "fsck_exit": verify.returncode,
                       "fsck_ok": repair.returncode in (0, 1) and verify.returncode == 0})
        subprocess.run(["debugfs", "-R", f"dump {internal} {output}", str(copy)],
                       capture_output=True, check=True)
        if output.is_file():
            result["sha256"] = hashlib.sha256(output.read_bytes()).hexdigest()
        return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("context", type=Path, help="Saved PP_RELIABILITY_CONTEXT from the runner")
    args = parser.parse_args()
    context = json.loads(args.context.read_text())
    state = subprocess.run(["systemctl", "show", "paperplanes-node", "-p", "ActiveState", "--value"],
                           capture_output=True, text=True, check=True).stdout.strip()
    if state != "inactive":
        parser.error("Keep the node inactive after the crash until its disks have been examined")
    boot = Path("/proc/sys/kernel/random/boot_id").read_text().strip()
    if boot == context.get("boot_id") or "boot_id" not in context or os.geteuid() != 0:
        parser.error("Run as root on the new host boot, before starting the node")
    storage = Path(context["storage_dir"])
    print(json.dumps({"applied": True, "disks": [check(storage, marker) for marker in context["markers"]]}))


if __name__ == "__main__":
    main()
