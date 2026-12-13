#!/usr/bin/env python3
"""Write upgrade-compat.json for a release build directory."""

from __future__ import annotations

import argparse
import hashlib
import json
import re
from pathlib import Path

from upgrade_compat import NODE_PROTOCOL_REATTACH


def schema_version(repo: Path) -> int:
    source = (repo / "crates/pp-store/src/lib.rs").read_text(encoding="utf-8")
    match = re.search(r"const SCHEMA_VERSION: u32 = (\d+);", source)
    if not match:
        raise SystemExit("could not read pp-store schema version")
    return int(match.group(1))


def kernel_digest(path: Path) -> str:
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("dist", type=Path)
    parser.add_argument("kernel", type=Path)
    parser.add_argument("guest_protocol", type=Path)
    parser.add_argument("--repo", type=Path, default=Path(__file__).resolve().parents[1])
    parser.add_argument("--firecracker-version", required=True)
    args = parser.parse_args()
    payload = {
        "guest_protocol": args.guest_protocol.read_text(encoding="utf-8").strip(),
        "kernel_sha256": kernel_digest(args.kernel),
        "state_schema": schema_version(args.repo),
        "node_protocol": NODE_PROTOCOL_REATTACH,
        "firecracker_version": args.firecracker_version,
    }
    (args.dist / "upgrade-compat.json").write_text(
        json.dumps(payload, indent=2) + "\n", encoding="utf-8"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())