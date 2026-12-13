#!/usr/bin/env python3
"""Read and validate the root node socket's live-upgrade inventory."""

from __future__ import annotations

import http.client
import json
import socket
import struct
import sys
from pathlib import Path
from uuid import UUID

NODE_SOCKET = Path("/run/paperplanes-node.sock")
NODE_PROTOCOL_VERSION = "v2"


def node_call(operation: str, token_file: Path) -> dict:
    token = token_file.read_text(encoding="utf-8").strip()
    body = json.dumps({
        "node_protocol_version": NODE_PROTOCOL_VERSION,
        "message": {"operation": operation},
    }).encode()
    request = (
        f"POST /node HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\n"
        f"Content-Type: application/json\r\nContent-Length: {len(body)}\r\nConnection: close\r\n\r\n"
    ).encode() + body
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(10)
        sock.connect(str(NODE_SOCKET))
        peer = sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize("3i"))
        if struct.unpack("3i", peer)[1] != 0:
            raise PermissionError("unexpected node socket owner")
        sock.sendall(request)
        with http.client.HTTPResponse(sock) as response:
            response.begin()
            if response.status != 200:
                raise ValueError(f"node returned HTTP {response.status} for {operation}")
            envelope = json.load(response)
    if envelope["node_protocol_version"] != NODE_PROTOCOL_VERSION:
        raise ValueError("unexpected node protocol")
    message = envelope["message"]
    if message["result"] != operation or not isinstance(message["value"], dict):
        raise ValueError(f"invalid node {operation} reply")
    return message["value"]


def uuid(value: str) -> str:
    if not isinstance(value, str) or str(UUID(value)) != value or UUID(value).int == 0:
        raise ValueError("invalid sandbox or instance ID")
    return value


def survivors(inventory: dict, diagnostics: dict, *, allow_empty: bool = False) -> dict[str, str]:
    machines = inventory["machines"]
    if not isinstance(machines, list) or (not allow_empty and not machines):
        raise ValueError("live upgrade requires a nonempty node inventory")
    expected = {uuid(id) for id in machines}
    if len(expected) != len(machines) or inventory["untracked_jails"] != []:
        raise ValueError("ambiguous node inventory")
    mapping = {}
    logical_ids = set()
    physical = set()
    instances = diagnostics["instances"]
    if not isinstance(instances, list):
        raise ValueError("invalid node instances")
    for instance in instances:
        logical = uuid(instance["sandbox_id"])
        instance_id = uuid(instance["instance_id"])
        internal = instance["internal"]
        if type(internal) is not bool or instance_id in physical or logical in logical_ids:
            raise ValueError("ambiguous node instance identity")
        logical_ids.add(logical)
        physical.add(instance_id)
        if not internal:
            mapping[logical] = instance_id
    if expected != mapping.keys():
        raise ValueError("node inventory and diagnostics disagree")
    return mapping


def main(argv: list[str]) -> int:
    if len(argv) not in (2, 3) or (len(argv) == 3 and argv[2] != "--allow-empty"):
        raise SystemExit("Usage: upgrade_node.py NODE_TOKEN_FILE [--allow-empty]")
    token_file = Path(argv[1])
    try:
        print(json.dumps(survivors(node_call("inventory", token_file),
                                   node_call("diagnostics", token_file),
                                   allow_empty=len(argv) == 3), sort_keys=True))
    except (OSError, ValueError, TypeError, KeyError, http.client.HTTPException) as error:
        print(f"Could not verify live node inventory: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
