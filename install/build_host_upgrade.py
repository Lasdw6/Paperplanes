#!/usr/bin/env python3
"""Build the deterministic host-upgrade archive from final release files."""
import argparse
import gzip
import io
import json
from pathlib import Path
import tarfile

from release_statement import (
    ARCHIVE_FORMAT, EXECUTOR_BUNDLE, EXECUTOR_FILES, MAX_EXECUTOR_BUNDLE, MAX_KEYS_FILE,
    RUNTIME_ARCHIVE, RUNTIME_FILES, validate_keys,
)


def add_file(package, name, source, size):
    # TarInfo defaults give every entry a fixed mtime, owner and mode.
    entry = tarfile.TarInfo(name)
    entry.size = size
    package.addfile(entry, source)


def add_bytes(package, name, contents):
    add_file(package, name, io.BytesIO(contents), len(contents))


def build(dist, installer):
    bundle = io.BytesIO()
    with tarfile.open(fileobj=bundle, mode="w", format=tarfile.USTAR_FORMAT) as package:
        for name in EXECUTOR_FILES:
            path = installer / name
            with path.open("rb") as source:
                add_file(package, name, source, path.stat().st_size)
    if bundle.tell() > MAX_EXECUTOR_BUNDLE:
        raise ValueError("The executor bundle exceeds the runtime upgrade format limit")

    rotation_file = installer / "next-release-keys.json"
    rotation = rotation_file.read_bytes() if rotation_file.exists() else None
    if rotation is not None:
        if len(rotation) > MAX_KEYS_FILE:
            raise ValueError("The release key rotation file exceeds the format limit")
        validate_keys(json.loads(rotation))

    with (dist / RUNTIME_ARCHIVE).open("wb") as output:
        with gzip.GzipFile(fileobj=output, mode="wb", filename="", mtime=0, compresslevel=3) as compressed:
            with tarfile.open(fileobj=compressed, mode="w|", format=tarfile.USTAR_FORMAT) as package:
                add_bytes(package, "host-upgrade-format", ARCHIVE_FORMAT)
                for name in RUNTIME_FILES:
                    path = dist / name
                    with path.open("rb") as source:
                        add_file(package, name, source, path.stat().st_size)
                add_bytes(package, EXECUTOR_BUNDLE, bundle.getvalue())
                if rotation is not None:
                    add_bytes(package, "release-keys.json", rotation)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("dist", type=Path)
    args = parser.parse_args()
    build(args.dist, Path(__file__).resolve().parent)
