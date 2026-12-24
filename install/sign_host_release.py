#!/usr/bin/env python3
"""Sign a final public release archive using a non-exportable AWS KMS key."""
import argparse
import base64
import hashlib
import json
import re
import subprocess
import tempfile
from pathlib import Path

from release_statement import COMPONENTS, canonical, validate_keys, verify


def sign(component, tag, archive, profile, key_arn, public_key):
    match = re.fullmatch(r"arn:aws(?:-[a-z]+)*:kms:([a-z0-9-]+):[0-9]{12}:key/[a-f0-9-]+", key_arn)
    if not profile or not match:
        raise ValueError("Supply an explicit AWS profile and KMS key ARN")
    keys = validate_keys([base64.b64encode(public_key.read_bytes()).decode()])
    with archive.open("rb") as source:
        sha256 = hashlib.file_digest(source, "sha256").hexdigest()
    statement = canonical(component, tag, sha256)
    with tempfile.TemporaryDirectory() as scratch:
        message = Path(scratch) / "statement.json"
        message.write_bytes(statement)
        signature = subprocess.check_output([
            "aws", "--profile", profile, "--region", match[1], "--no-cli-pager", "kms", "sign",
            "--key-id", key_arn, "--message", f"fileb://{message}", "--message-type", "RAW",
            "--signing-algorithm", "ECDSA_SHA_256", "--query", "Signature", "--output", "text",
        ], text=True, timeout=60).strip()
    proof = {"statement": base64.b64encode(statement).decode(), "signature": signature}
    verify(component, {"tag": tag, "sha256": sha256}, proof, keys)
    return proof


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("component", choices=sorted(COMPONENTS))
    parser.add_argument("tag")
    parser.add_argument("archive", type=Path)
    parser.add_argument("--profile", required=True)
    parser.add_argument("--key-arn", required=True)
    parser.add_argument("--public-key", required=True, type=Path, help="KMS public key in DER SPKI format")
    args = parser.parse_args()
    try:
        print(json.dumps(sign(**vars(args)), separators=(",", ":")))
    except (OSError, subprocess.SubprocessError, ValueError) as error:
        parser.exit(1, f"Could not sign release: {error}\n")


if __name__ == "__main__":
    main()
