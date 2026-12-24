import base64
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import unittest
from unittest.mock import patch

import release_statement as release
from sign_host_release import sign
from build_host_upgrade import build

HERE = Path(__file__).parent
VECTORS = json.loads((HERE / "host-release-statement-vectors.json").read_bytes())
PROOF = VECTORS["message"]["command"]["release_statements"]["pilot"]
PIN = VECTORS["release"]
SPEC = importlib.util.spec_from_file_location("host_ops", HERE / "host-ops.py")
ops = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(ops)


def b64(data):
    return base64.b64encode(data).decode("ascii")


@unittest.skipUnless(shutil.which("openssl"), "needs OpenSSL")
class StatementTests(unittest.TestCase):
    def test_transmitted_bytes_and_key_rotation(self):
        first, second = release.validate_keys(VECTORS["public_keys"])
        release.verify("pilot", PIN, PROOF, [first])
        release.verify("pilot", PIN, VECTORS["rotated"], [first, second])
        altered = {**PROOF, "statement": b64(base64.b64decode(PROOF["statement"]) + b"\n")}
        oversized = {**PROOF, "statement": b64(b"x" * 257)}
        wrong_sig = {**PROOF, "signature": VECTORS["rotated"]["signature"]}
        for proof, keys, reason in (
            (PROOF, [second], "release_signature_invalid"),
            (wrong_sig, [first], "release_signature_invalid"),
            (altered, [first], "release_statement_invalid"),
            (VECTORS["wrong_purpose"], [first], "release_statement_invalid"),
            (VECTORS["wrong_component"], [first], "release_statement_invalid"),
            (oversized, [first], "release_statement_invalid"),
        ):
            with self.subTest(reason=reason, statement=proof["statement"]):
                with self.assertRaisesRegex(ValueError, reason):
                    release.verify("pilot", PIN, proof, keys)
        with self.assertRaisesRegex(ValueError, "release_statement_invalid"):
            release.verify("pilot", {**PIN, "sha256": "a" * 64}, PROOF, [first])
        with patch.object(release.subprocess, "run", side_effect=FileNotFoundError):
            with self.assertRaisesRegex(ValueError, "release_verifier_unavailable"):
                release.verify("pilot", PIN, PROOF, [first])

    def test_fake_kms_signs_the_exact_bytes_and_self_verifies(self):
        with tempfile.TemporaryDirectory() as scratch:
            directory = Path(scratch)
            private_key = directory / "throwaway.pem"
            public_key = directory / "public.der"
            subprocess.run(["openssl", "genpkey", "-algorithm", "EC", "-pkeyopt",
                            "ec_paramgen_curve:P-256", "-out", private_key], check=True)
            subprocess.run(["openssl", "pkey", "-in", private_key, "-pubout", "-outform",
                            "DER", "-out", public_key], check=True)
            aws = directory / "aws"
            aws.write_text("""#!/usr/bin/env python3
import base64, subprocess, sys
from pathlib import Path
args = sys.argv[1:]
assert args[:6] == ['--profile', 'release-test', '--region', 'us-east-1', '--no-cli-pager', 'kms']
assert args[6:9] == ['sign', '--key-id', 'arn:aws:kms:us-east-1:123456789012:key/0123abcd']
assert args[11:15] == ['--message-type', 'RAW', '--signing-algorithm', 'ECDSA_SHA_256']
message = args[10].removeprefix('fileb://')
signature = subprocess.check_output(['openssl', 'dgst', '-sha256', '-sign',
                                     str(Path(__file__).with_name('throwaway.pem')), message])
print(base64.b64encode(signature).decode())
""")
            aws.chmod(0o700)
            archive = directory / "pilot.tar.gz"
            archive.write_bytes(b"fixture archive")
            with patch.dict(os.environ, PATH=f"{directory}{os.pathsep}{os.environ['PATH']}"):
                args = ("pilot", "v1.2.5", archive, "release-test",
                        "arn:aws:kms:us-east-1:123456789012:key/0123abcd", public_key)
                proof = sign(*args)
                self.assertEqual(base64.b64decode(proof["statement"]), release.canonical(
                    "pilot", "v1.2.5", hashlib.sha256(archive.read_bytes()).hexdigest()
                ))
                public_key.write_bytes(base64.b64decode(VECTORS["public_keys"][0]))
                with self.assertRaisesRegex(ValueError, "release_signature_invalid"):
                    sign(*args)

    def test_signed_runtime_archive_extracts_only_expected_regular_files(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            bundle = root / "bundle.tar.gz"
            work = root / "work"
            work.mkdir()
            for unsafe_link in (False, True):
                with tarfile.open(bundle, "w:gz") as package:
                    header = tarfile.TarInfo("host-upgrade-format")
                    header.size = len(ops.ARCHIVE_FORMAT)
                    package.addfile(header, io.BytesIO(ops.ARCHIVE_FORMAT))
                    for name in (*ops.RUNTIME_FILES, "release-keys.json"):
                        contents = (json.dumps(VECTORS["public_keys"]).encode() if name == "release-keys.json"
                                    else b"fixture")
                        member = tarfile.TarInfo(name)
                        if unsafe_link and name == "release-keys.json":
                            member.type = tarfile.SYMTYPE
                            member.linkname = "/etc/passwd"
                            package.addfile(member)
                        else:
                            member.size = len(contents)
                            package.addfile(member, io.BytesIO(contents))
                digest = hashlib.sha256(bundle.read_bytes()).hexdigest()
                with patch.object(ops, "fetch", side_effect=lambda _, target: shutil.copyfile(bundle, target)):
                    if unsafe_link:
                        with self.assertRaisesRegex(ValueError, "Unexpected file"):
                            ops.unpack_runtime(work, "https://fixtures.test", digest)
                    else:
                        ops.unpack_runtime(work, "https://fixtures.test", digest)
                        self.assertEqual(json.loads((work / "release-keys.json").read_bytes()), VECTORS["public_keys"])

    def test_release_build_is_deterministic_and_can_stage_the_executor(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            dist = root / "dist"
            dist.mkdir()
            for name in ops.RUNTIME_FILES:
                (dist / name).write_bytes(name.encode())
            build(dist, HERE)
            archive = dist / ops.RUNTIME_ARCHIVE
            first = archive.read_bytes()
            for name in ops.RUNTIME_FILES:
                os.utime(dist / name, (12345, 12345))
                (dist / name).chmod(0o700)
            build(dist, HERE)
            self.assertEqual(archive.read_bytes(), first)
            work = root / "work"
            work.mkdir()
            digest = hashlib.sha256(first).hexdigest()
            with patch.object(ops, "fetch", side_effect=lambda _, target: shutil.copyfile(archive, target)):
                ops.unpack_runtime(work, "https://fixture.test", digest)
            for name in ops.EXECUTOR_FILES:
                self.assertEqual((work / "executor" / name).read_bytes(), (HERE / name).read_bytes())

    def test_archive_with_newer_format_is_refused_before_extracting_payload(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            bundle = root / "unsupported.tar.gz"
            with tarfile.open(bundle, "w:gz") as archive:
                for name, data in (("host-upgrade-format", b"2\n"), ("paperplanes", b"payload")):
                    entry = tarfile.TarInfo(name)
                    entry.size = len(data)
                    archive.addfile(entry, io.BytesIO(data))
            digest = hashlib.sha256(bundle.read_bytes()).hexdigest()
            with patch.object(ops, "fetch", side_effect=lambda _, target: shutil.copyfile(bundle, target)):
                with self.assertRaisesRegex(ValueError, "Unsupported runtime upgrade archive format"):
                    ops.unpack_runtime(root, "https://fixture.test", digest)
            self.assertFalse((root / "paperplanes").exists())


@unittest.skipUnless(os.geteuid() == 0 and shutil.which("openssl"), "needs root and OpenSSL")
class GuidedExecutorTests(unittest.TestCase):
    def test_guided_setup_places_pins_before_enabling_and_recovers_failed_restart(self):
        from types import SimpleNamespace

        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            policy = root / "config/releases.json"
            release_keys = policy.with_name("release-keys.json")
            trust = policy.with_name("approval-passkeys.json")
            state = root / "state"
            calls = []
            def run(*args, **kwargs):
                calls.append(args)
                if args[:3] == ("systemctl", "enable", "--now"):
                    self.assertEqual(trust.stat().st_mode & 0o777, 0o640)
                    self.assertEqual(release_keys.stat().st_mode & 0o777, 0o600)
                    self.assertEqual(policy.stat().st_mode & 0o777, 0o600)
                if args[:2] == ("systemctl", "restart"):
                    raise subprocess.CalledProcessError(1, args)
                return SimpleNamespace(stdout="1\n")

            pins = {"pilot": PIN, "runtime": {"tag": "v2.3.4", "sha256": "e" * 64}}
            document = {"passkeys": [VECTORS["owner_pin"]], "release_keys": VECTORS["public_keys"], "releases": pins}
            with (patch.multiple(ops, POLICY=policy, RELEASE_KEYS=release_keys, STATE=state,
                                 installed_versions=lambda: {"pilot": "1.2.5", "runtime": "2.3.4"},
                                 run=run),
                  patch.object(ops, "check_pilot_protocol"),
                  patch.object(ops.pwd, "getpwnam", return_value=SimpleNamespace(pw_uid=7, pw_gid=7))):
                ops.prepare_guided_setup(document)
                with self.assertRaisesRegex(ValueError, "must match"):
                    ops.prepare_guided_setup({**document, "releases": {**pins, "pilot": {**PIN, "tag": "v9.9.9"}}})
                with self.assertRaises(subprocess.CalledProcessError):
                    ops.enable(guided=True)
                self.assertFalse((state / "protocol").exists())
                self.assertFalse((state / "signed-releases").exists())
                self.assertIn(("systemctl", "disable", "--now", "paperplanes-host-ops.timer"), calls)
                self.assertLess(next(i for i, args in enumerate(calls) if args[0] == "runuser"),
                                next(i for i, args in enumerate(calls) if args[:2] == ("systemctl", "enable")))
                release_keys.unlink()
                release_keys.symlink_to(trust)
                with self.assertRaises(OSError):
                    ops.prepare_guided_setup(document)
