"""Bounded release statement wire format and OpenSSL verification."""
import base64
import json
import re
import subprocess
from pathlib import Path
from tempfile import TemporaryDirectory

PURPOSE = "paperplanes.host-release.v1"
TAGS = re.compile(r"v[0-9][A-Za-z0-9.-]{0,78}")
DIGEST = re.compile(r"[0-9a-f]{64}")
COMPONENTS = {"pilot", "runtime"}
# DER SubjectPublicKeyInfo for id-ecPublicKey + prime256v1, uncompressed point.
P256_SPKI = bytes.fromhex("3059301306072a8648ce3d020106082a8648ce3d03010703420004")
MAX_STATEMENT = 256
MAX_SIGNATURE = 72
MAX_KEYS = 8
MAX_KEYS_FILE = 2048

RUNTIME_FILES = ("guest-protocol", "upgrade-compat.json", "paperplanes", "vmlinux", "rootfs.ext4.zst")
RUNTIME_ARCHIVE = "paperplanes-host-upgrade-linux-x86_64.tar.gz"
ARCHIVE_FORMAT = b"1\n"
EXECUTOR_BUNDLE = "host-ops.tar"
EXECUTOR_FILES = ("host-ops.py", "release_statement.py", "upgrade_compat.py", "upgrade_node.py")
MAX_EXECUTOR_BUNDLE = 256 * 1024


class ReleaseError(ValueError):
    pass


def canonical(component, tag, sha256):
    if component not in COMPONENTS or not TAGS.fullmatch(tag) or not DIGEST.fullmatch(sha256):
        raise ValueError("Invalid release statement fields")
    return json.dumps({"purpose": PURPOSE, "component": component, "tag": tag, "sha256": sha256},
                      separators=(",", ":")).encode("ascii")


def decode(value, maximum):
    if not isinstance(value, str) or len(value) > (maximum + 2) // 3 * 4:
        raise ValueError("Release field is too large or is not a string")
    raw = base64.b64decode(value, validate=True)
    if not 0 < len(raw) <= maximum or base64.b64encode(raw).decode() != value:
        raise ValueError("Invalid release base64")
    return raw


def unpack(proof):
    if not isinstance(proof, dict) or proof.keys() != {"statement", "signature"}:
        raise ValueError("Invalid release statement envelope")
    return decode(proof["statement"], MAX_STATEMENT), decode(proof["signature"], MAX_SIGNATURE)


def openssl(*args, **kwargs):
    try:
        return subprocess.run(("openssl", *args), capture_output=True, timeout=5, **kwargs)
    except (OSError, subprocess.SubprocessError) as error:
        raise ReleaseError("release_verifier_unavailable") from error


def validate_keys(values):
    if not isinstance(values, list) or not 1 <= len(values) <= MAX_KEYS:
        raise ValueError("Configure one to eight release public keys")
    keys = []
    for value in values:
        key = decode(value, 91)
        if (len(key) != 91 or not key.startswith(P256_SPKI) or key in keys
                or openssl("pkey", "-pubin", "-inform", "DER", "-pubcheck", "-noout", input=key).returncode):
            raise ValueError("Expected distinct ECDSA P-256 release public keys")
        keys.append(key)
    return keys


def verify(component, pin, proof, keys):
    try:
        statement, signature = unpack(proof)
        if statement != canonical(component, pin["tag"], pin["sha256"]):
            raise ValueError("Release statement does not match the selected release")
    except ValueError as error:
        raise ReleaseError("release_statement_invalid") from error
    with TemporaryDirectory() as directory:
        root = Path(directory)
        (root / "signature").write_bytes(signature)
        for key in keys:
            (root / "key").write_bytes(key)
            if not openssl("dgst", "-sha256", "-keyform", "DER", "-verify", root / "key",
                           "-signature", root / "signature", input=statement).returncode:
                return
    raise ReleaseError("release_signature_invalid")
