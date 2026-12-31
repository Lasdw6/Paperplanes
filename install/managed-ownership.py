#!/usr/bin/env python3
"""Durable ownership records for files published by managed runtime staging."""

import argparse
import fcntl
import hashlib
import json
import os
import stat
import sys
import tempfile
from pathlib import Path


JOURNAL = Path("/var/lib/pilot-assess-install/runtime-ownership.json")
MAX_FILES = 1024
MAX_LEDGER_BYTES = 512 * 1024


def record_bytes(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":")).encode()


def sync_directory(path):
    fd = os.open(path, os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def secure_path(path):
    path = Path(path)
    if not path.is_absolute() or path.parent.resolve(strict=True) != path.parent:
        raise ValueError("Expected an absolute path with a real parent directory.")
    for parent in path.parents:
        info = parent.stat()
        if info.st_uid not in (0, os.geteuid()) or info.st_mode & 0o022:
            raise ValueError("The path must stay under protected directories.")
    return path


def postimage(path):
    try:
        info = path.lstat()
    except FileNotFoundError:
        return None
    mode = stat.S_IMODE(info.st_mode)
    # Device numbers can change between boots, so they are not part of the record.
    stamp = {"inode": info.st_ino, "uid": info.st_uid, "gid": info.st_gid, "mode": mode}
    if stat.S_ISLNK(info.st_mode):
        return {**stamp, "kind": "symlink", "target": os.readlink(path)}
    if not stat.S_ISREG(info.st_mode):
        raise ValueError("The staged or installed object has an unexpected type.")
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC), "rb") as handle:
        opened = os.fstat(handle.fileno())
        if opened != info:
            raise ValueError("The object changed while it was opened.")
        digest = hashlib.file_digest(handle, "sha256").hexdigest()
        final = os.fstat(handle.fileno())
        if (final.st_size, final.st_mtime_ns, final.st_ctime_ns) != (opened.st_size, opened.st_mtime_ns, opened.st_ctime_ns):
            raise ValueError("The file changed during verification.")
    return {**stamp, "kind": "file", "sha256": digest}


def changed(path, entry):
    try:
        return postimage(secure_path(path)) != entry["postimage"]
    except (OSError, ValueError):
        return True


class Ledger:
    def __init__(self, path):
        self.path = secure_path(path)
        try:
            fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC)
        except FileNotFoundError:
            self.files = {}
            return
        with os.fdopen(fd, "rb") as handle:
            info = os.fstat(handle.fileno())
            if not stat.S_ISREG(info.st_mode) or info.st_uid != os.geteuid() or stat.S_IMODE(info.st_mode) != 0o600:
                raise ValueError("Ownership ledger permissions are invalid.")
            raw = handle.read(MAX_LEDGER_BYTES + 1)
        if len(raw) > MAX_LEDGER_BYTES:
            raise ValueError("Ownership ledger exceeds its size limit.")
        data = json.loads(raw)
        if data.keys() != {"version", "files"} or data["version"] != 1 or not isinstance(data["files"], dict):
            raise ValueError("Ownership ledger has an unsupported format.")
        self.files = data["files"]

    def save(self):
        body = record_bytes({"version": 1, "files": self.files})
        if len(self.files) > MAX_FILES or len(body) > MAX_LEDGER_BYTES:
            raise ValueError("Ownership ledger reached its size limit.")
        fd, name = tempfile.mkstemp(dir=self.path.parent, prefix=".runtime-ownership-")
        try:
            with os.fdopen(fd, "wb") as handle:
                handle.write(body)
                handle.flush()
                os.fsync(handle.fileno())
            os.replace(name, self.path)
            sync_directory(self.path.parent)
        finally:
            Path(name).unlink(missing_ok=True)

    def publish(self, staged, destination):
        staged = secure_path(staged)
        destination = secure_path(destination)
        key = str(destination)
        expected = postimage(staged)
        if expected is None:
            raise ValueError("The staged object is missing.")
        current = postimage(destination)
        previous = self.files.get(key)
        if previous is not None:
            prior_image = previous["postimage"]
            # A stop before the link leaves nothing behind, so a new random secret may replace the recorded one.
            if previous["state"] != "publishing" or current is not None:
                comparable = ("kind", "mode", "uid", "gid", "sha256", "target")
                if any(expected.get(field) != prior_image.get(field) for field in comparable):
                    raise ValueError("The retried object does not match its recorded content.")
                if current != prior_image or previous["state"] not in ("publishing", "owned"):
                    raise ValueError("The installed object changed.")
                if previous["state"] == "publishing":
                    previous["state"] = "owned"
                    self.save()
                return
        elif current is not None:
            raise ValueError("The destination is already owned by another installation or the customer.")
        self.files[key] = {"state": "publishing", "postimage": expected}
        self.save()
        os.link(staged, destination, follow_symlinks=False)
        sync_directory(destination.parent)
        if postimage(destination) != expected:
            raise ValueError("The published object does not match the recorded intent.")
        self.files[key]["state"] = "owned"
        self.save()

    def release(self, destination):
        """Delete one owned, unchanged file and forget it, so approved content can replace it."""
        path = secure_path(destination)
        entry = self.files.get(str(path))
        if entry is None:
            return
        current = postimage(path)
        if current is not None:
            if current != entry["postimage"]:
                raise ValueError("The installed object changed.")
            path.unlink()
            sync_directory(path.parent)
        del self.files[str(path)]
        self.save()

    def published(self, destination):
        """Whether this file was ever put in place, even if someone deleted it since."""
        entry = self.files.get(destination)
        return entry is not None and (entry["state"] != "publishing" or os.path.lexists(destination))

    def remove(self):
        """Delete every owned, unchanged file. Returns the ones kept because someone changed them."""
        preserved = []
        for key, entry in sorted(self.files.items()):
            if key.startswith("/etc/pilot/"):
                # The hosted Pilot reads these when it starts, and it still has to report the
                # removal, even after a restart. The install worker deletes them with that Pilot,
                # and keeps the ones listed here. Tokens never stay.
                if not key.endswith(".token") and os.path.lexists(key) and changed(key, entry):
                    preserved.append(key)
                continue
            try:
                path = secure_path(key)
                current = postimage(path)
            except FileNotFoundError:
                # An earlier attempt also removed the folder.
                current = None
            except (OSError, ValueError):
                preserved.append(key)
                continue
            if current is None:
                if entry["state"] in ("publishing", "removing"):
                    entry["state"] = "removed"
                    self.save()
                continue
            if entry["state"] == "removed" or current != entry["postimage"]:
                preserved.append(key)
                continue
            entry["state"] = "removing"
            self.save()
            path.unlink()
            sync_directory(path.parent)
            entry["state"] = "removed"
            self.save()
        return preserved


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    publish = commands.add_parser("publish")
    publish.add_argument("staged", type=Path)
    publish.add_argument("destination", type=Path)
    release = commands.add_parser("release")
    release.add_argument("destination", type=Path)
    recorded = commands.add_parser("recorded")
    recorded.add_argument("destination")
    commands.add_parser("remove")
    options = parser.parse_args()
    if os.geteuid() != 0:
        parser.error("Run as root through the managed runtime worker.")
    lock_path = secure_path(JOURNAL.with_suffix(".lock"))
    lock = os.open(lock_path, os.O_CREAT | os.O_NOFOLLOW | os.O_CLOEXEC | os.O_RDWR, 0o600)
    try:
        fcntl.flock(lock, fcntl.LOCK_EX)
        ledger = Ledger(JOURNAL)
        if options.command == "publish":
            ledger.publish(options.staged, options.destination)
        if options.command == "release":
            ledger.release(options.destination)
        if options.command == "recorded":
            return 0 if ledger.published(options.destination) else 3
        if options.command == "remove":
            for path in ledger.remove():
                print(path)
    finally:
        os.close(lock)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, TypeError, ValueError, KeyError) as error:
        sys.exit(f"Managed runtime ownership: {error}")
