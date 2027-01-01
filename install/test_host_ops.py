import contextlib
import errno
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile
import time
import unittest
from dataclasses import replace
from unittest.mock import Mock, patch
from uuid import uuid4

from jsonschema import Draft202012Validator

from upgrade_compat import NODE_PROTOCOL_REATTACH

spec = importlib.util.spec_from_file_location("host_ops", Path(__file__).with_name("host-ops.py"))
ops = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ops)

PILOT_RESULT = Draft202012Validator(json.loads(
    (Path(__file__).resolve().parents[1] / "contracts/pilot/host-operation-result-v1.schema.json").read_text()
))


class HostOperationsTest(unittest.TestCase):
    @unittest.skipUnless(os.environ.get("PP_TEST_RUNTIME_BINARY"), "set PP_TEST_RUNTIME_BINARY to the built runtime")
    def test_retained_hold_probe_runs_the_built_runtime(self):
        binary = Path(os.environ["PP_TEST_RUNTIME_BINARY"]).resolve(strict=True)
        self.assertTrue(ops.supports_retained_hold(binary))

    @unittest.skipUnless(os.environ.get("PP_TEST_RUNTIME_BINARY"), "set PP_TEST_RUNTIME_BINARY to the built runtime")
    def test_sleep_cutover_probe_and_empty_read_only_inventory(self):
        binary = Path(os.environ["PP_TEST_RUNTIME_BINARY"]).resolve(strict=True)
        self.assertTrue(ops.supports_sleep_cutover(binary))
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            firecracker = root / "firecracker"
            firecracker.touch()
            jails = root / "jails" / "firecracker"
            jails.mkdir(parents=True)
            outcome = subprocess.run([binary, "check-sleep-cutover", root, "--firecracker", firecracker],
                                     capture_output=True, text=True, check=True)
            self.assertEqual(json.loads(outcome.stdout), {})
            self.assertEqual(list(jails.iterdir()), [])

    def test_sleep_verifier_distinguishes_storage_failures_and_transitions(self):
        sleeps = {"fixture": {"verify_bytes": 8 << 30}}
        with patch.object(ops, "sandbox_path", return_value=Path("/fixture")), patch.object(ops, "run") as run:
            for cause, result in (
                (subprocess.TimeoutExpired("verify", 240), ops.RetainedStorageUnavailable),
                (OSError(errno.EIO, "disk"), ops.RetainedStorageUnavailable),
                (subprocess.CalledProcessError(75, "verify", stderr="disk"), ops.RetainedStorageUnavailable),
                (subprocess.CalledProcessError(76, "verify", stderr="transition"), ops.SleepTransition),
                (subprocess.CalledProcessError(1, "verify", stderr="invalid"), ValueError),
            ):
                with self.subTest(cause=cause):
                    run.side_effect = cause
                    with self.assertRaises(result):
                        ops.check_sleep_cohort(verify_data=True, sleepers=sleeps)
                    self.assertGreater(run.call_args.kwargs["timeout"], 240)
        with patch.object(ops, "sandbox_path", side_effect=ops.SandboxMountUnavailable("mount missing")):
            with self.assertRaisesRegex(ops.RetainedStorageUnavailable, "mount missing"):
                ops.check_sleep_cohort(verify_data=True, sleepers=sleeps)

    def test_isolated_reader_reports_damage_only_after_opening_checkpoint(self):
        binary = os.environ.get("PP_TEST_RUNTIME_BINARY")
        if not binary:
            self.skipTest("requires built paperplanes binary")
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            sandbox, instance = str(uuid4()), str(uuid4())
            jail = root / "jails/firecracker" / f"{sandbox}.held-recovery"
            jail.mkdir(parents=True)
            with (patch.object(ops, "BIN", root),
                  patch.object(ops, "sandbox_path", return_value=root)):
                def check():
                    return ops.check_sleep_cohort(verify_data=True, binary=binary,
                                                  isolated=(instance, sandbox))

                with self.assertRaisesRegex(ops.IsolatedCheckUnavailable, "reader exited 1"):
                    check()
                (root / "firecracker").touch()
                with self.assertRaisesRegex(ops.ConfirmedSleeperDamage, "missing sleep.json"):
                    check()

    def test_real_reader_notices_a_changed_byte_without_reading_the_contents(self):
        writer = os.environ.get("PP_TEST_SLEEP_WRITER")
        binary = os.environ.get("PP_TEST_RUNTIME_BINARY")
        if not writer or not binary or os.geteuid() != 0:
            self.skipTest("requires built root sleep fixture")
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        (root / "firecracker").touch()
        (root / "paperplanes").symlink_to(Path(binary).resolve(strict=True))
        self.enterContext(patch.multiple(ops, BIN=root, STATE=root, CONFIG=root, check_offline_archives=Mock(),
                                         sleep_read_rate=Mock(return_value=100 << 20),
                                         sandbox_path=Mock(return_value=root)))
        subprocess.run([writer, "--ignored", "--exact", "firecracker::sleep::cutover::tests::executor_fixture"],
                       env=dict(os.environ, PP_SLEEP_FIXTURE_DIR=str(root), PP_SLEEP_FIXTURE_ID=str(uuid4()),
                                PP_SLEEP_FIXTURE_FIRECRACKER=str(root / "firecracker")), check=True, capture_output=True)
        # As in an upgrade: everything is read once, then only the facts are compared.
        evidence = ops.check_sleep_cohort(verify_data=True)
        work = root / "work" / OPERATION
        ops.save(ops.retained_hold_path(), {"operation": OPERATION, "sleepers": evidence})
        ops.check_held_storage(work, None)
        memory = root / "jails/firecracker" / next(iter(evidence)) / "root/sleep-memory"
        before = memory.stat()
        with memory.open("r+b") as handle:
            first = handle.read(1)
            handle.seek(0)
            handle.write(bytes([first[0] ^ 1]))
        # Even with the old times put back.
        os.utime(memory, ns=(before.st_atime_ns, before.st_mtime_ns))
        self.assertEqual((memory.stat().st_size, memory.stat().st_mtime_ns), (before.st_size, before.st_mtime_ns))
        with self.assertRaisesRegex(ops.RetainedArchiveUncertain, "checkpoint or lease evidence changed"):
            ops.check_held_storage(work, None)
        with self.assertRaises(ValueError):
            ops.check_sleep_cohort(verify_data=True)

    def test_clear_damage_table_with_real_reader(self):
        writer = os.environ.get("PP_TEST_SLEEP_WRITER")
        binary = os.environ.get("PP_TEST_RUNTIME_BINARY")
        if not writer or not binary or os.geteuid() != 0:
            self.skipTest("requires built root sleep fixture")
        cases = [("memory written", "root/sleep-memory", "write"),
                 ("disk truncated", "root/rootfs-upper.ext4", "truncate"),
                 ("disk missing", "root/rootfs-upper.ext4", "missing"),
                 ("disk written", "root/rootfs-upper.ext4", "write"),
                 ("disk metadata changed", "root/rootfs-upper.ext4", "chmod")]
        cases += [(f"{name} {damage}", name, damage)
                  for name in ("sleep.json", "vm.json", "retain.json")
                  for damage in ("missing", "corrupt")]
        cases += [("jail missing", "", "missing"), ("healthy jail", "", "healthy")]
        for label, name, damage in cases:
            with self.subTest(label=label), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                firecracker = root / "firecracker"
                firecracker.touch()
                (root / "paperplanes").symlink_to(Path(binary).resolve(strict=True))
                (root / "status").mkdir()
                sandbox = str(uuid4())

                def run(*args, **kwargs):
                    if args[0] == "systemctl":
                        value = {"ActiveState": "failed", "MainPID": "0", "ControlPID": "0",
                                 "ControlGroup": ""}[args[2].split("=")[1]]
                        return subprocess.CompletedProcess(args, 0, stdout=value + "\n")
                    return subprocess.run(args, check=True, **kwargs)

                with (patch.multiple(ops, BIN=root, ASSETS=root, STATE=root, CONFIG=root, run=run,
                                     sleep_read_rate=Mock(return_value=100 << 20)),
                      patch.object(ops, "sandbox_path", return_value=root),
                      patch.object(ops, "check_offline_archives") as verify_catalog):
                    env = dict(os.environ, PP_SLEEP_FIXTURE_DIR=str(root),
                               PP_SLEEP_FIXTURE_FIRECRACKER=str(firecracker), PP_SLEEP_FIXTURE_ID=sandbox)
                    subprocess.run([writer, "--ignored", "--exact",
                                    "firecracker::sleep::cutover::tests::executor_fixture"],
                                   env=env, check=True, capture_output=True)
                    evidence = ops.check_sleep_cohort(verify_data=True)
                    instance, proof = next(iter(evidence.items()))
                    instances = root / "jails/firecracker"
                    original = instances / instance
                    quarantine = instances / f"{sandbox}.held-recovery"
                    ops.save(ops.retained_hold_path(), {"operation": OPERATION, "sleepers": evidence})
                    if not name and damage == "missing":
                        shutil.rmtree(original)
                        with self.assertRaisesRegex(ops.RetainedArchiveUncertain, "held checkpoint is missing"):
                            ops.clear_orphaned_retained_hold(OPERATION)
                        ops.clear_orphaned_retained_hold(OPERATION, missing_sleepers=[sandbox])
                    else:
                        original.rename(quarantine)
                        if name:
                            path = quarantine / name
                            if damage == "missing":
                                path.unlink()
                            elif damage == "corrupt":
                                path.write_text("corrupt journal")
                            elif damage == "truncate":
                                path.write_bytes(b"")
                            elif damage == "chmod":
                                path.chmod(0o640)
                            else:
                                with path.open("r+b") as handle:
                                    first = handle.read(1)
                                    handle.seek(0)
                                    handle.write(bytes([first[0] ^ 1]))
                            ops.clear_orphaned_retained_hold(OPERATION)
                        else:
                            with self.assertRaisesRegex(ops.RetainedArchiveUncertain, "sleeper is healthy"):
                                ops.clear_orphaned_retained_hold(OPERATION)
                            ops.clear_orphaned_retained_hold(OPERATION, allow_healthy=[sandbox])
                    verify_catalog.assert_called_once()
                    self.assertIsNone(ops.retained_hold_owner())
                    marker = json.loads((quarantine / "held-recovery.json").read_text())
                    self.assertTrue(marker["finding"])
                    if label.startswith("disk"):
                        self.assertIn("writable disk", marker["finding"])
                    self.assertEqual(marker["disk_mib"], proof["disk_mib"])
                    self.assertEqual(marker["lease"], proof["lease"])

    def test_clear_refuses_duplicate_jails_other_holds_and_incapable_readers(self):
        sandbox, instance = str(uuid4()), str(uuid4())
        lease = {"revision": 1, "expires_at_ms": 4_000_000_000_000}
        proof = {instance: {"sandbox_id": sandbox, "lease": lease, "disk_mib": 12,
                            "boot_id": ops.boot_time()[0]}}
        for fault, reason in (("duplicate", "original held jail still exists"),
                              ("other hold", "belongs to a different hold"),
                              ("capability", "install a runtime with held sleeper recovery"),
                              ("unsafe", "unsafe held sleeper quarantine"),
                              ("wrong owner", "unsafe held sleeper quarantine"),
                              ("missing", "a set-aside directory exists"),
                              ("unmatched", "No matching set-aside or missing sleeper")):
            with self.subTest(fault=fault), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                jail = root / "jails/firecracker" / f"{sandbox}.held-recovery"
                jail.mkdir(parents=True)
                if fault == "duplicate":
                    jail.with_name(instance).mkdir()
                if fault == "other hold":
                    ops.save(jail / "held-recovery.json", {"sandbox_id": sandbox, "lease": lease,
                                                          "operation": str(uuid4())})
                if fault == "unsafe":
                    jail.chmod(0o777)
                uid = os.geteuid() + (fault == "wrong owner")
                with (patch.object(ops, "sandbox_path", return_value=root),
                      patch.object(ops.os, "geteuid", return_value=uid),
                      patch.object(ops, "check_sleep_cohort", side_effect=ops.ConfirmedSleeperDamage("damaged journal")),
                      patch.object(ops, "supports_sleep_cutover", return_value=fault != "capability")):
                    with self.assertRaisesRegex(ops.RetainedArchiveUncertain, reason):
                        ops.isolate_held_sleepers(OPERATION, proof, [sandbox] if fault == "missing" else [],
                                                  [str(uuid4())] if fault == "unmatched" else [])

    def test_clear_rechecks_a_recorded_finding_and_requires_approval_for_uncertain_reads(self):
        sandbox, instance = str(uuid4()), str(uuid4())
        lease = {"revision": 1, "expires_at_ms": 4_000_000_000_000}
        proof = {"sandbox_id": sandbox, "lease": lease, "disk_mib": 12,
                 "boot_id": ops.boot_time()[0], "verify_bytes": 1024, "evidence": {}}
        reader_errors = [
            subprocess.CalledProcessError(code, "verify", stderr=detail)
            for code, detail in ((1, "Tokio startup EIO"), (1, "old reader reported damage"),
                                 (2, "unsupported reader option"), (75, "read EIO"),
                                 (76, "sleep transition"), (-9, "killed"), (101, "panic"))
        ] + [subprocess.TimeoutExpired("verify", 30), None]
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            jail = root / "jails/firecracker" / f"{sandbox}.held-recovery"
            jail.mkdir(parents=True)
            receipt = jail / "held-recovery.json"
            ops.save(receipt, {"operation": OPERATION, "sandbox_id": sandbox, "lease": lease,
                               "disk_mib": 12, "finding": "old damage report"})
            previous = receipt.read_bytes()
            with (patch.object(ops, "sandbox_path", return_value=root),
                  patch.object(ops, "supports_sleep_cutover", return_value=True),
                  patch.object(ops, "run") as run):
                for failure in reader_errors:
                    with self.subTest(failure=failure):
                        run.side_effect = failure
                        run.return_value = subprocess.CompletedProcess([], 0, stdout="{}")
                        with self.assertRaisesRegex(ops.RetainedArchiveUncertain, "Retry or use --allow-healthy-sleeper"):
                            ops.isolate_held_sleepers(OPERATION, {instance: proof}, [], [])
                        isolated = ops.isolate_held_sleepers(OPERATION, {instance: proof}, [], [sandbox])
                        self.assertIn("explicit operator approval", isolated[instance][1]["finding"])
                        self.assertEqual(receipt.read_bytes(), previous)
                run.side_effect = subprocess.CalledProcessError(79, "verify", stderr="checkpoint damaged")
                isolated = ops.isolate_held_sleepers(OPERATION, {instance: proof}, [], [])
                self.assertEqual(isolated[instance][1]["finding"], "checkpoint damaged")
                run.side_effect = None
                run.return_value = subprocess.CompletedProcess([], 0, stdout=json.dumps({instance: proof}))
                with self.assertRaisesRegex(ops.RetainedArchiveUncertain, "sleeper is healthy"):
                    ops.isolate_held_sleepers(OPERATION, {instance: proof}, [], [])
                self.assertEqual(receipt.read_bytes(), previous)

    def test_sleep_cutover_requires_recovery_capability(self):
        def command(_binary, _verb, capability, **_kwargs):
            return subprocess.CompletedProcess([], 0, stdout="1" if capability == "--sleep-cutover" else "0")
        with patch.object(ops, "run", side_effect=command):
            self.assertFalse(ops.supports_sleep_cutover(Path("candidate")))

    def test_sleeper_diagnostic_preserves_the_last_line(self):
        failure = subprocess.CalledProcessError(1, "verify", stderr="INFO opening base image\ninstance 7: bad disk\n")
        with (patch.object(ops, "run", side_effect=failure),
              patch.object(ops, "sandbox_path", return_value=Path("/fixture"))):
            with self.assertRaisesRegex(ValueError, "^instance 7: bad disk$"):
                ops.check_sleep_cohort(verify_data=True)

    def test_retained_hold_probe_refuses_protocol_with_blanket_delete_guard(self):
        with patch.object(ops.subprocess, "run") as run:
            for output, supported in (("0\n", False), ("1\n", False), ("2\n", True)):
                with self.subTest(output=output):
                    run.return_value = subprocess.CompletedProcess([], 0, stdout=output)
                    self.assertEqual(ops.supports_retained_hold(Path("paperplanes")), supported)

    def test_shared_inbox_boundaries(self):
        vectors = json.loads(Path(__file__).with_name("host-upgrade-vectors.json").read_text())
        for vector in vectors["inbox_cases"]:
            with self.subTest(vector=vector["name"]):
                request = {**vectors["inbox_base"], **vector["replace"]}
                if "omit" in vector:
                    del request[vector["omit"]]
                if vector["valid"]:
                    self.assertEqual(ops.validate_request(request), request)
                else:
                    with self.assertRaises(ValueError):
                        ops.validate_request(request)

    def test_sandbox_path_explains_missing_install_metadata(self):
        with tempfile.TemporaryDirectory() as folder:
            directory = Path(folder)
            with patch.multiple(ops, RUNTIME=directory, CONFIG=directory):
                with self.assertRaisesRegex(ValueError, "sandbox directory is missing"):
                    ops.sandbox_path()
                (directory / "node.env").write_text("MEMORY_RESERVE_MIB=2048\n")
                with self.assertRaisesRegex(ValueError, "sandbox directory is missing"):
                    ops.sandbox_path()

    def test_unmounted_sandbox_directory_reports_the_mount_failure(self):
        with tempfile.TemporaryDirectory() as folder:
            directory = Path(folder)
            mount = directory / "sandbox"
            mount.mkdir()
            (directory / "sandbox-dir").write_text(str(mount))
            with patch.multiple(ops, RUNTIME=directory, CONFIG=directory, DATABASE=directory / "catalog"):
                with self.assertRaisesRegex(ops.SandboxMountUnavailable, "separately mounted"):
                    ops.sandbox_path()

    def test_uninstall_recognizes_only_the_legacy_base_image_in_the_configured_mount(self):
        with tempfile.TemporaryDirectory() as folder:
            sandbox_dir = Path(folder) / "sandboxes"
            base = sandbox_dir / "base-images" / f"agent-rootfs-{'a' * 64}.ext4"
            base.parent.mkdir(parents=True)
            base.touch()
            link = Path(folder) / "agent-rootfs.ext4"
            link.symlink_to(base)
            source = Path(__file__).with_name("uninstall.sh").resolve()
            command = ["bash", "-c", 'source "$1"; installed_base_matches "$2" "$3"',
                       "bash", source, link]
            self.assertEqual(subprocess.run([*command, sandbox_dir]).returncode, 0)
            self.assertNotEqual(subprocess.run([*command, sandbox_dir.parent]).returncode, 0)

    @unittest.skipUnless(shutil.which("zstd"), "needs zstd")
    def test_unpacked_image_leaves_out_the_zeros(self):
        with tempfile.TemporaryDirectory() as folder:
            source, archive, image = (Path(folder) / name for name in ("source", "archive", "image"))
            with source.open("wb") as output:
                output.write(b"data" * 1024)
                output.truncate(64 * 1024 * 1024)
            subprocess.run(["zstd", "-q", source, "-o", archive], check=True)
            ops.unpack_image(archive, image)
            self.assertEqual(image.read_bytes(), source.read_bytes())
            self.assertLess(image.stat().st_blocks * 512, 8 * 1024 * 1024)

    def test_pinned_release_and_download_are_checked_independently(self):
        with tempfile.TemporaryDirectory() as folder:
            artifact = Path(folder) / "artifact"
            artifact.write_bytes(b"release")
            sha = hashlib.sha256(b"release").hexdigest()
            pin = {"pilot": {"tag": "v1.2.3", "sha256": sha}}
            with patch.object(ops, "local_pins", return_value={"pilot": {"v1.2.3": sha}}):
                ops.check_pins(pin)
                self.assertEqual(ops.check_sha(artifact, sha), sha)
                artifact.write_bytes(b"substituted")
                with self.assertRaisesRegex(ValueError, "Checksum rejected"):
                    ops.check_sha(artifact, sha)
                pin["pilot"]["tag"] = "v1.2.4"
                with self.assertRaisesRegex(ValueError, "missing an approved local pin"):
                    ops.check_pins(pin)

    def test_runtime_rejects_a_different_guest_protocol_before_staging_the_binary(self):
        with tempfile.TemporaryDirectory() as folder:
            work = Path(folder)
            generation = b"5\n"
            manifest = f"{hashlib.sha256(generation).hexdigest()}  guest-protocol\n".encode()
            (work / "agent-rootfs.pp-guest").write_text("4\n")

            def fetch(url, destination):
                name = url.rsplit("/", 1)[1]
                destination.write_bytes({"SHA256SUMS": manifest, "guest-protocol": generation}[name])

            releases = {"runtime": {"tag": "v1.2.3", "sha256": hashlib.sha256(manifest).hexdigest()}}
            with patch.multiple(ops, ASSETS=work, fetch=fetch):
                with self.assertRaisesRegex(ValueError, "Guest protocol mismatch"):
                    ops.stage(work, releases)

EMPTY_NODE = {"machines": [], "untracked_jails": []}
OLD = b"old"
NEW = b"new"
PIN = {"tag": "v1.2.3", "sha256": "a" * 64}
OPERATION = "00000000-0000-4000-8000-000000000001"
MIGRATIONS = Path(__file__).resolve().parents[1] / "crates/pp-store/migrations"
AUTHORIZATION_TABLES = {
    "sandboxes", "hosted_enrollment", "hosted_attempts", "hosted_sandboxes",
    "hosted_mutations", "hosted_lease_changes", "hosted_data_pins", "hosted_signers",
    "hosted_signer_set_receipts", "hosted_proofs", "hosted_challenges",
    "hosted_revocations", "hosted_revocation_receipts", "admission_control", "backup_retirements",
    "hosted_type_versions", "hosted_types", "hosted_sandbox_types", "hosted_type_restores",
    "hosted_placement_orders",
}
CATALOG_TABLES = {
    "templates", "profiles", "nodes", "profile_sleep_policies", "sandbox_sleep_policies",
    "hosted_type_profiles",
}


class CutoverTest(unittest.TestCase):
    def setUp(self):
        save = ops.save

        def validate_published_result(path, value, mode=0o600):
            if path.name.endswith(".result.json"):
                PILOT_RESULT.validate(value)
            save(path, value, mode)

        self.enterContext(patch.object(ops, "save", side_effect=validate_published_result))
        directory = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.state = directory / "state"
        self.sandboxes = directory / "sandbox-disks"
        (self.sandboxes / "retained").mkdir(parents=True)
        for name in ("status", "inbox", "work"):
            (self.state / name).mkdir(parents=True)
        db_path = directory / "runtime.sqlite3"
        self.manifest = {"guest_protocol": "4", "kernel_sha256": "a" * 64, "state_schema": 9,
                         "node_protocol": NODE_PROTOCOL_REATTACH, "firecracker_version": "1"}
        self.systemctl = Mock()
        self.healthy = Mock()
        self.real_migration = ops.test_migration
        self.real_hold_probe = ops.supports_retained_hold
        self.real_read_rate = ops.sleep_read_rate.__wrapped__
        self.real_cohort = ops.check_sleep_cohort
        self.migration = Mock(side_effect=self.migrate)
        self.cordon = Mock(side_effect=self.set_drain)
        self.host_config = directory / "hosted.json"
        self.host_config.write_text(json.dumps({"enrollment": {"account_id": "a", "host_id": "h"}}))
        self.enterContext(patch.multiple(
            ops, STATE=self.state, CONFIG=directory, HOST_CONFIG=self.host_config, DATABASE=db_path, RUNTIME=directory, BIN=directory, ASSETS=directory,
            SYSTEMD=directory, SPOT=directory / "spot", SPOT_LOCK=directory / "spot.lock",
            SERVICE_LIMIT=directory / "run/host-ops.service.d/sleepers.conf",
            sandbox_path=Mock(return_value=self.sandboxes),
            check_pins=Mock(return_value=set()), stage=self.stage, supports_retained_hold=Mock(return_value=True),
            enrollment_state=Mock(return_value={"identity": {}}), version=Mock(return_value="1.0.0"),
            node_call=Mock(return_value=EMPTY_NODE), probe_pilot=Mock(return_value=True),
            sleep_read_rate=Mock(return_value=125 * (1 << 20) // 4),
            run=self.systemctl, wait_healthy=self.healthy, test_migration=self.migration, cordon=self.cordon,
        ))
        self.enterContext(patch.object(ops.shutil, "chown"))
        self.enterContext(patch.object(ops, "protected_directory"))
        for path in (directory / "paperplanes", directory / "pilot", directory / "release"):
            path.write_bytes(OLD)
        with ops.open_db(db_path, "rwc") as db:
            db.execute("PRAGMA journal_mode=WAL")
            for migration in sorted(MIGRATIONS.glob("*.sql")):
                db.executescript(migration.read_text())
            db.executescript("""
                PRAGMA foreign_keys=ON;
                INSERT INTO templates VALUES ('a','agent','image','kernel');
                INSERT INTO profiles VALUES ('a','agent','agent','{}');
                INSERT INTO nodes VALUES ('a','node','v2');
                INSERT INTO hosted_enrollment (account_id, host_id, origin) VALUES ('a','h','https://example.test');
                INSERT INTO hosted_data_pins (account_id, host_id, fingerprint) VALUES ('a','h',X'01');
                PRAGMA user_version=9;
            """)
        self.request = {"id": OPERATION, "kind": "upgrade", "releases": {"runtime": PIN}}
        self.status = self.state / "status" / f"{OPERATION}.json"
        self.result = self.status.with_suffix(".result.json")
        self.runtime = directory / "paperplanes"

    def stage(self, work, releases):
        if "runtime" in releases:
            for artifact in ("paperplanes", "vmlinux"):
                (work / artifact).write_bytes(NEW)
            ops.save(work / "rootfs.json", str(work.parent.parent / "new-rootfs"))
            ops.save(work / "upgrade-compat.json", self.manifest)
        if "pilot" in releases:
            (work / "pilot").write_bytes(NEW)

    def set_drain(self, operation, draining):
        mutation = f"{operation}-{'drain' if draining else 'open'}"
        with ops.open_db(ops.DATABASE, "rw") as db, db:
            if db.execute("""
                INSERT INTO hosted_mutations VALUES ('a','h','drain','',?,X'00',?)
                ON CONFLICT DO NOTHING
            """, (mutation, json.dumps({"draining": draining}))).rowcount:
                db.execute("UPDATE hosted_enrollment SET draining=?", (draining,))

    def insert_sandbox(self, db, name, *, dead=False, state=None):
        db.execute("""
            INSERT INTO sandboxes (account_id,id,profile_id,template_id,node_id,state,labels,created_at_ms,dead)
            VALUES ('a',?,'agent','agent','node','running','{}',0,?)
        """, (name.encode(), dead))
        if state:
            db.execute("""
                INSERT INTO hosted_sandboxes (account_id,host_id,sandbox_id,runtime_account_id,expires_at_ms,summary)
                VALUES ('a','h',?,'a',1000,?)
            """, (name.encode(), json.dumps({"state": state, "revision": 0, "target": {"generation": 1}})))

    def test_only_unreleased_finished_disks_block_a_drained_upgrade(self):
        with ops.open_db(ops.DATABASE, "rw") as db, db:
            for name, state in (("released", "expired"), ("retained", "stopped"), ("live", "running")):
                self.insert_sandbox(db, name, dead=state != "running", state=state)
                db.execute("UPDATE hosted_sandboxes SET summary=json_set(summary, '$.target.sandbox_id', ?) WHERE sandbox_id=?",
                           (name, name.encode()))
            for name in ("released", "live"):
                db.execute("INSERT INTO hosted_attempts VALUES ('a','h',?,? ,X'','a',?,0,'{}')",
                           (name, name, name.encode()))
        self.assertEqual(ops.blockers(include_node=False), {"active": 1, "retained": 1, "untracked": None})

    def migrate(self, _, original):
        with ops.open_db(original) as db:
            ops.check_database(db, self.manifest["state_schema"])
            self.assertEqual(db.execute("SELECT draining FROM hosted_enrollment").fetchone(), (1,))

    def simulate_runtime_migration(self, sql=""):
        self.manifest["state_schema"] = 10
        self.migration.side_effect = self.real_migration

        def migrate(path):
            with ops.open_db(path, "rw") as db:
                db.executescript(f"BEGIN IMMEDIATE; {sql} PRAGMA user_version=10; COMMIT;")

        def command(*args, **_):
            if args[1] == "check-state":
                migrate(args[2])
            elif args[:3] == ("systemctl", "start", ops.SOCKET) and self.runtime.read_bytes() == NEW:
                migrate(ops.DATABASE)

        self.systemctl.side_effect = command

    def execute(self):
        ops.execute(self.request)

    def phase(self):
        return json.loads(self.status.read_text()) if self.status.exists() else "queued"

    def seed_retained_disk(self):
        sandbox = uuid4()
        capture = uuid4()
        schema = max(int(path.name.split("_", 1)[0]) for path in MIGRATIONS.glob("*.sql"))
        self.manifest["state_schema"] = schema
        summary = {
            "state": "stopped", "revision": 2,
            "target": {"account_id": "a", "host_id": "h", "sandbox_id": str(sandbox), "generation": 1},
        }
        with ops.open_db(ops.DATABASE, "rw") as db, db:
            db.execute(f"PRAGMA user_version={schema}")
            db.execute("INSERT OR IGNORE INTO nodes VALUES ('a',?,'v2')", (ops.HOSTED_NODE,))
            db.execute("""
                INSERT INTO sandboxes (account_id,id,profile_id,template_id,node_id,state,labels,created_at_ms,dead,ready)
                VALUES ('a',?,'agent','agent',?,'running','{}',0,1,1)
            """, (sandbox.bytes, ops.HOSTED_NODE))
            db.execute("""
                INSERT INTO hosted_sandboxes (account_id,host_id,sandbox_id,runtime_account_id,expires_at_ms,summary)
                VALUES ('a','h',?,'a',1000,?)
            """, (sandbox.bytes, json.dumps(summary)))
            db.execute("INSERT INTO hosted_attempts VALUES ('a','h',?,?,X'00','a',?,1,'{}')",
                       (str(sandbox), str(sandbox), sandbox.bytes))
            db.execute("INSERT INTO hosted_mutations VALUES ('a','h','disk-release',?,'1',X'',?)",
                       (str(sandbox), json.dumps({"Capture": str(capture)})))
        archive = self.sandboxes / "retained" / str(sandbox)
        root = archive / "root"
        root.mkdir(parents=True)
        ops.save(archive / "retain.json", {
            "sandbox_id": str(sandbox), "disk_mib": 5, "lease": {"revision": 1, "expires_at_ms": 1000},
        })
        ops.save(archive / "vm.json", {
            "id": str(uuid4()), "owner": {"sandbox": str(sandbox)},
            "config": {"resources": {"disk_mb": 1}, "image": {"rootfs_sha256": "a" * 64}},
        })
        with (root / "rootfs-upper.ext4").open("wb") as disk:
            disk.write(b"retained data")
            disk.truncate(1024 * 1024)
        return sandbox, archive

    def retained_state(self, sandbox, archive):
        with ops.open_db(ops.DATABASE) as db:
            catalog = tuple(db.execute(
                f"SELECT * FROM {table} WHERE sandbox_id=?", (sandbox.bytes,)
            ).fetchone() for table in ("hosted_sandboxes", "hosted_attempts"))
            charge = db.execute("SELECT disk_mib FROM hosted_attempts WHERE sandbox_id=?",
                                (sandbox.bytes,)).fetchone()
            receipt = db.execute("SELECT outcome FROM hosted_mutations WHERE purpose='disk-release' AND resource_id=?",
                                 (str(sandbox),)).fetchone()
        writable = archive / "root" / "rootfs-upper.ext4"
        return (catalog, charge, receipt, (archive / "retain.json").read_bytes(),
                (archive / "vm.json").read_bytes(), writable.stat().st_ino, writable.read_bytes())

    def release_manifest(self, **changes):
        manifest = self.state / "fixture-compat.json"
        ops.save(manifest, {**self.manifest, **changes})
        return ops.ReleaseCompat.load(manifest)

    def test_old_to_new_upgrade_preserves_stopped_disk_quota_owner_and_owed_capture(self):
        sandbox, archive = self.seed_retained_disk()
        before = self.retained_state(sandbox, archive)
        self.execute()
        self.assertEqual(self.phase(), "succeeded")
        self.assertEqual(self.runtime.read_bytes(), NEW)
        self.assertEqual(self.retained_state(sandbox, archive), before)
        self.assertFalse(ops.already_draining())

    def test_new_to_old_rollback_preserves_live_retained_state(self):
        sandbox, archive = self.seed_retained_disk()
        before = self.retained_state(sandbox, archive)
        replacement = json.dumps({"Capture": str(uuid4())})

        def verify(*_, rollback=False):
            if not rollback:
                self.assertEqual(self.runtime.read_bytes(), NEW)
                self.assertEqual(self.retained_state(sandbox, archive), before)
                with ops.open_db(ops.DATABASE, "rw") as db, db:
                    db.execute("UPDATE hosted_mutations SET outcome=? WHERE purpose='disk-release'",
                               (replacement,))
                raise RuntimeError("fixture rejects the new runtime")

        self.healthy.side_effect = verify
        self.execute()
        self.assertEqual(self.phase(), "rolled_back")
        self.assertEqual(self.runtime.read_bytes(), OLD)
        expected = (*before[:2], (replacement,), *before[3:])
        self.assertEqual(self.retained_state(sandbox, archive), expected)

    @unittest.skipUnless(hasattr(os, "fork"), "requires an isolated executor process")
    def test_killed_cutover_reopens_the_old_runtime_with_the_same_retained_disk(self):
        sandbox, archive = self.seed_retained_disk()
        before = self.retained_state(sandbox, archive)
        install = ops.install
        child = os.fork()
        if child == 0:
            def install_then_kill(path, source, mode):
                install(path, source, mode)
                if path == self.runtime and path.read_bytes() == NEW:
                    os.kill(os.getpid(), signal.SIGKILL)
            try:
                with patch.object(ops, "install", side_effect=install_then_kill):
                    self.execute()
            finally:
                os._exit(1)
        _, status = os.waitpid(child, 0)
        self.assertEqual(os.waitstatus_to_exitcode(status), -signal.SIGKILL)
        self.assertEqual(self.phase(), "applying")
        self.assertEqual(self.runtime.read_bytes(), NEW)
        self.assertTrue((self.state / "work" / OPERATION / "db-ready").exists())
        self.execute()
        self.assertEqual(self.phase(), "rolled_back")
        self.assertEqual(self.runtime.read_bytes(), OLD)
        self.assertEqual(self.retained_state(sandbox, archive), before)

    def test_unidentified_archived_directory_blocks_cutover_and_names_the_path(self):
        path = self.sandboxes / "retained" / str(uuid4())
        path.mkdir()
        self.request.update(protocol=2, account_id="a", host_id="h")
        self.execute()
        self.assertEqual(self.phase(), "draining")
        result = json.loads(self.result.read_text())
        self.assertEqual(result["blockers"], {"active": 0, "retained": 1, "untracked": 0})
        self.assertIn(str(path), result["reason"])
        self.assertTrue(path.is_dir())
        self.systemctl.assert_not_called()

    def test_an_unresolved_lease_blocks_even_with_a_stopped_archive(self):
        sandbox, archive = self.seed_retained_disk()
        with ops.open_db(ops.DATABASE, "rw") as db, db:
            db.execute("INSERT INTO hosted_lease_changes VALUES ('a','h',?,'a','{}')", (sandbox.bytes,))
        reasons = []
        self.assertEqual(ops.blockers(hold_supported=True, release=self.release_manifest(), reasons=reasons)["active"], 1)
        self.assertIn(str(sandbox), " ".join(reasons))
        self.execute()
        self.assertEqual(self.phase(), "draining")
        self.systemctl.assert_not_called()
        self.assertTrue(archive.is_dir())

    def test_retaining_disks_requires_matching_catalog_schema_and_node_protocol(self):
        _, archive = self.seed_retained_disk()
        current = self.release_manifest()
        for release in (replace(current, state_schema=current.state_schema + 1),
                        replace(current, node_protocol="v2")):
            with self.subTest(release=release):
                reasons = []
                self.assertEqual(ops.blockers(hold_supported=True, release=release, reasons=reasons)["retained"], 1)
                self.assertIn(str(archive), reasons[0])
                self.assertIn("same SQLite schema and node protocol", reasons[0])

    def test_retained_archive_must_match_its_vm_owner_and_disk_size(self):
        sandbox, archive = self.seed_retained_disk()
        release = self.release_manifest()
        self.assertEqual(ops.blockers(hold_supported=True, release=release)["retained"], 0)
        vm = json.loads((archive / "vm.json").read_text())
        ops.save(archive / "vm.json", {**vm, "owner": {"sandbox": str(uuid4())}})
        reasons = []
        self.assertEqual(ops.blockers(hold_supported=True, release=release, reasons=reasons)["retained"], 1)
        self.assertIn(str(sandbox), reasons[0])
        self.assertIn("another sandbox", reasons[0])
        ops.save(archive / "vm.json", vm)
        (archive / "root" / "rootfs-upper.ext4").write_bytes(b"truncated")
        reasons = []
        self.assertEqual(ops.blockers(hold_supported=True, release=release, reasons=reasons)["retained"], 1)
        self.assertIn("invalid retained writable disk", reasons[0])

    def test_an_archive_deletion_receipt_before_cutover_restarts_untouched_runtime(self):
        _, archive = self.seed_retained_disk()
        tombstone = archive.with_suffix(".delete.json")

        def changed_archive(*args, **kwargs):
            if args == ("systemctl", "stop", ops.SOCKET, ops.NODE):
                tombstone.write_bytes((archive / "retain.json").read_bytes())

        self.systemctl.side_effect = changed_archive
        self.execute()
        self.assertEqual(self.phase(), "rolled_back")
        self.assertIn(str(tombstone), json.loads(self.result.read_text())["reason"])
        self.assertFalse((self.state / "runtime-offline").exists())
        self.assertEqual(self.runtime.read_bytes(), OLD)
        self.assertTrue(tombstone.exists())
        self.assertTrue(archive.is_dir())
        self.assertTrue(any(call.args[:2] == ("systemctl", "start")
                            for call in self.systemctl.call_args_list))

    def test_rollback_stays_offline_if_deletion_is_partly_finished_after_cutover(self):
        _, archive = self.seed_retained_disk()
        tombstone = archive.with_suffix(".delete.json")

        def fail_after_delete(*_, rollback=False):
            self.assertFalse(rollback)
            self.assertEqual(ops.retained_hold_owner(), OPERATION)
            tombstone.write_bytes((archive / "retain.json").read_bytes())
            archive.rename(archive.with_suffix(".deleting"))
            raise RuntimeError("candidate verification failed")

        self.healthy.side_effect = fail_after_delete
        self.execute()
        self.assertEqual(self.phase(), "recovery_required")
        self.assertIn(str(tombstone), json.loads(self.result.read_text())["reason"])
        self.assertTrue((self.state / "runtime-offline").exists())
        self.assertEqual(ops.retained_hold_owner(), OPERATION)
        self.assertTrue(tombstone.exists())
        self.assertEqual(sum(call.args[:2] == ("systemctl", "start")
                             for call in self.systemctl.call_args_list), 1)

    def test_archive_change_after_replacing_files_keeps_restart_fenced(self):
        _, archive = self.seed_retained_disk()
        tombstone = archive.with_suffix(".delete.json")
        install = ops.install

        def install_then_change_archive(path, source, mode):
            install(path, source, mode)
            if path == self.runtime and path.read_bytes() == NEW:
                tombstone.write_bytes((archive / "retain.json").read_bytes())

        with patch.object(ops, "install", side_effect=install_then_change_archive):
            self.execute()
        self.assertEqual(self.phase(), "recovery_required")
        self.assertEqual(self.runtime.read_bytes(), NEW)
        self.assertEqual(ops.retained_hold_owner(), OPERATION)
        self.assertTrue((self.state / "runtime-offline").exists())
        self.assertIn(str(tombstone), json.loads(self.result.read_text())["reason"])
        self.assertFalse(any(call.args[:2] == ("systemctl", "start")
                             for call in self.systemctl.call_args_list))

    def test_retained_recovery_can_clear_hold_after_archiving_the_active_record(self):
        sandbox, archive = self.seed_retained_disk()
        before = self.retained_state(sandbox, archive)
        self.request.update(protocol=2, account_id="a", host_id="h")
        inbox = self.state / "inbox/request.json"
        inbox.write_text(json.dumps(self.request))
        self.healthy.side_effect = RuntimeError("verification failed")
        with (patch.object(ops, "read_request", return_value=self.request),
              patch.object(ops, "restore", side_effect=RuntimeError("rollback failed"))):
            ops.poll_inbox()

        active = self.state / "active-v2.json"
        work = self.state / "work" / OPERATION
        self.assertEqual(self.phase(), "recovery_required")
        self.assertIn("rollback failed", self.result.read_text())
        self.assertTrue((self.state / "runtime-offline").exists())
        self.assertEqual(ops.retained_hold_owner(), OPERATION)
        self.assertEqual(self.runtime.read_bytes(), NEW)
        with self.assertRaisesRegex(RuntimeError, "active host operation"):
            ops.clear_orphaned_retained_hold(OPERATION)

        # Simulate the operator repairing the binary and checking the still
        # drained catalog before making the runtime startable.
        self.runtime.write_bytes(OLD)
        with ops.open_db(ops.DATABASE) as db:
            ops.check_database(db, self.manifest["state_schema"])
        self.assertTrue(ops.already_draining())
        self.assertEqual(self.retained_state(sandbox, archive), before)
        inbox.rename(work / "inbox-request.json")
        active.rename(work / active.name)
        ops.clear_orphaned_retained_hold(OPERATION)
        self.assertIsNone(ops.retained_hold_owner())
        self.assertTrue((work / active.name).exists())
        self.assertEqual(self.phase(), "recovery_required")
        self.assertTrue((self.state / "runtime-offline").exists())

    def test_unfinished_work_without_an_active_record_keeps_its_hold(self):
        ops.save(ops.retained_hold_path(), OPERATION, 0o644)
        work = self.state / "work" / OPERATION
        work.mkdir()
        ops.save(self.status, "verifying", 0o644)
        with self.assertRaisesRegex(RuntimeError, "unfinished host operation"):
            ops.clear_orphaned_retained_hold(OPERATION)
        self.assertEqual(ops.retained_hold_owner(), OPERATION)

    def test_cutover_refuses_retained_disks_when_either_binary_lacks_the_hold(self):
        self.seed_retained_disk()
        for unsupported in (OLD, NEW):
            with self.subTest(unsupported=unsupported):
                ops.supports_retained_hold.side_effect = lambda path: path.read_bytes() != unsupported
                self.execute()
                self.assertEqual(self.phase(), "draining")
                self.assertEqual(self.runtime.read_bytes(), OLD)
                self.assertIsNone(ops.retained_hold_owner())

    @unittest.skipUnless(hasattr(os, "fork"), "requires an isolated executor process")
    def test_sigkill_with_success_pending_but_before_commit_restores_the_old_runtime(self):
        sandbox, archive = self.seed_retained_disk()
        before = self.retained_state(sandbox, archive)
        save = ops.save

        def kill_after_verification(path, value, mode=0o600):
            save(path, value, mode)
            if path.name == "finish.json" and value["phase"] == "succeeded":
                self.assertEqual(ops.retained_hold_owner(), OPERATION)
                os.kill(os.getpid(), signal.SIGKILL)

        child = os.fork()
        if child == 0:
            try:
                with patch.object(ops, "save", side_effect=kill_after_verification):
                    self.execute()
            finally:
                os._exit(1)
        _, status = os.waitpid(child, 0)
        self.assertEqual(os.waitstatus_to_exitcode(status), -signal.SIGKILL)
        self.assertEqual(self.runtime.read_bytes(), NEW)
        self.assertEqual(ops.retained_hold_owner(), OPERATION)
        self.assertFalse((self.state / "work" / OPERATION / "committed").exists())
        self.execute()
        self.assertEqual(self.phase(), "rolled_back")
        self.assertEqual(self.runtime.read_bytes(), OLD)
        self.assertEqual(self.retained_state(sandbox, archive), before)
        self.assertIsNone(ops.retained_hold_owner())

    def test_retained_cutover_keeps_its_hold_across_a_clean_wait_for_pilot(self):
        sandbox, archive = self.seed_retained_disk()
        before = self.retained_state(sandbox, archive)
        ops.probe_pilot.side_effect = [True, False, True]
        self.execute()
        self.assertEqual(json.loads(self.result.read_text())["admission"], "waiting_for_pilot")
        self.assertEqual(ops.retained_hold_owner(), OPERATION)
        self.assertEqual(self.retained_state(sandbox, archive), before)
        self.execute()
        self.assertEqual(self.phase(), "succeeded")
        self.assertEqual(self.runtime.read_bytes(), NEW)
        self.assertEqual(self.retained_state(sandbox, archive), before)
        self.assertIsNone(ops.retained_hold_owner())

    def test_retained_cutover_retries_a_transient_admission_check(self):
        sandbox, archive = self.seed_retained_disk()
        before = self.retained_state(sandbox, archive)
        self.request.update(protocol=2, account_id="a", host_id="h")
        with patch.object(ops, "admission_after_other_drain",
                          side_effect=ops.sqlite3.OperationalError("database is locked")):
            self.execute()

        work = self.state / "work" / OPERATION
        self.assertEqual(json.loads(self.result.read_text())["admission"], "reopen_pending")
        self.assertEqual(self.runtime.read_bytes(), NEW)
        self.assertTrue((work / "waiting-for-pilot").is_file())
        self.assertFalse((work / "committed").exists())
        self.assertEqual(ops.retained_hold_owner(), OPERATION)
        self.assertTrue(ops.already_draining())

        with patch.object(ops, "restore", side_effect=AssertionError("rolled back a verified upgrade")):
            self.execute()
        self.assertEqual(self.phase(), "succeeded")
        self.assertEqual(self.runtime.read_bytes(), NEW)
        self.assertEqual(self.retained_state(sandbox, archive), before)
        self.assertIsNone(ops.retained_hold_owner())
        self.assertFalse(ops.already_draining())

    @unittest.skipUnless(hasattr(os, "fork"), "requires an isolated executor process")
    def test_sigkill_during_resumed_retained_verification_restores_the_old_runtime(self):
        sandbox, archive = self.seed_retained_disk()
        before = self.retained_state(sandbox, archive)
        ops.probe_pilot.side_effect = [True, False]
        self.execute()
        self.assertEqual(json.loads(self.result.read_text())["admission"], "waiting_for_pilot")
        ops.probe_pilot.side_effect = None

        def kill_during_verification(*_, rollback=False):
            self.assertFalse(rollback)
            os.kill(os.getpid(), signal.SIGKILL)

        child = os.fork()
        if child == 0:
            try:
                self.healthy.side_effect = kill_during_verification
                self.execute()
            finally:
                os._exit(1)
        _, status = os.waitpid(child, 0)
        self.assertEqual(os.waitstatus_to_exitcode(status), -signal.SIGKILL)
        self.assertEqual(ops.retained_hold_owner(), OPERATION)
        self.execute()
        self.assertEqual(self.phase(), "rolled_back")
        self.assertEqual(self.runtime.read_bytes(), OLD)
        self.assertEqual(self.retained_state(sandbox, archive), before)
        self.assertIsNone(ops.retained_hold_owner())

    @unittest.skipUnless(hasattr(os, "fork"), "requires an isolated executor process")
    def test_sigkill_after_commit_finishes_forward_before_reopening(self):
        sandbox, archive = self.seed_retained_disk()
        before = self.retained_state(sandbox, archive)
        save = ops.save

        def kill_after_commit(path, value, mode=0o600):
            save(path, value, mode)
            if path.name == "committed":
                self.assertEqual(ops.retained_hold_owner(), OPERATION)
                os.kill(os.getpid(), signal.SIGKILL)

        child = os.fork()
        if child == 0:
            try:
                with patch.object(ops, "save", side_effect=kill_after_commit):
                    self.execute()
            finally:
                os._exit(1)
        _, status = os.waitpid(child, 0)
        self.assertEqual(os.waitstatus_to_exitcode(status), -signal.SIGKILL)
        self.assertEqual(ops.retained_hold_owner(), OPERATION)
        self.assertTrue(ops.already_draining())
        with patch.object(ops, "restore", side_effect=AssertionError("attempted post-commit rollback")):
            self.execute()
        self.assertEqual(self.phase(), "succeeded")
        self.assertEqual(self.runtime.read_bytes(), NEW)
        self.assertEqual(self.retained_state(sandbox, archive), before)
        self.assertIsNone(ops.retained_hold_owner())

    def test_orphaned_hold_is_visible_and_can_only_be_cleared_with_its_operation_id(self):
        ops.save(ops.retained_hold_path(), OPERATION, 0o644)
        with patch.object(ops, "read_request", side_effect=AssertionError("started a new operation")), patch("sys.stderr") as stderr:
            ops.poll_inbox()
            self.assertIn(OPERATION, "".join(call.args[0] for call in stderr.write.call_args_list))
        with self.assertRaises(ops.RetainedArchiveUncertain):
            ops.clear_orphaned_retained_hold(str(uuid4()))
        self.assertEqual(ops.retained_hold_owner(), OPERATION)
        active = self.state / "active-v2.json"
        ops.save(active, {})
        with self.assertRaisesRegex(RuntimeError, "active host operation"):
            ops.clear_orphaned_retained_hold(OPERATION)
        active.unlink()
        ops.clear_orphaned_retained_hold(OPERATION)
        self.assertIsNone(ops.retained_hold_owner())

    def test_retained_cutover_refuses_inconsistent_catalog_archive_and_node_inventory(self):
        cases = [
            ("missing archive", None, "stopped sandbox has a disk charge but no retained archive"),
            ("expiry pending", "UPDATE hosted_sandboxes SET expiry_pending=1", "lease is still active or unresolved"),
            ("protected", """UPDATE sandboxes SET labels='{"ppr.ignore":"true"}'""", "no verified stopped owner"),
            ("not ready", "UPDATE sandboxes SET ready=0", "no verified stopped owner"),
            ("deleted", """UPDATE sandboxes SET deleted=1;
                        UPDATE hosted_sandboxes SET summary=json_set(summary,'$.state','stopped')""",
             "no verified stopped owner"),
            ("reclaiming", "UPDATE sandboxes SET reclaiming=1", "no verified stopped owner"),
            ("wrong target", "UPDATE hosted_sandboxes SET summary=json_set(summary,'$.target.sandbox_id','another')",
             "no verified stopped owner"),
            ("wrong marker", None, "retained disk does not match the runtime catalog"),
            ("null lease", None, "missing or invalid lease"),
            ("missing lease", None, "missing or invalid lease"),
            ("malformed expiry", None, "invalid lease revision or expiry"),
            ("unknown receipt", "UPDATE hosted_mutations SET outcome='{}'", "uncertain disk release receipt"),
            ("running machine", None, "node still tracks a sandbox"),
            ("untracked jail", None, "untracked node jail"),
        ]
        for case, sql, reason in cases:
            with self.subTest(case=case):
                sandbox, archive = self.seed_retained_disk()
                if sql:
                    with ops.open_db(ops.DATABASE, "rw") as db, db:
                        db.executescript(sql)
                marker_path = archive / "retain.json"
                if case == "missing archive":
                    shutil.rmtree(archive)
                elif case in {"wrong marker", "null lease", "missing lease", "malformed expiry"}:
                    marker = json.loads(marker_path.read_text())
                    if case == "wrong marker":
                        marker["sandbox_id"] = str(uuid4())
                    elif case == "null lease":
                        marker["lease"] = None
                    elif case == "missing lease":
                        del marker["lease"]
                    else:
                        marker["lease"]["expires_at_ms"] = "not an integer"
                    ops.save(marker_path, marker)
                inventory = dict(EMPTY_NODE)
                if case == "running machine":
                    inventory["machines"] = [str(uuid4())]
                if case == "untracked jail":
                    inventory["untracked_jails"] = ["untracked"]
                reasons = []
                with patch.object(ops, "node_call", return_value=inventory):
                    counts = ops.blockers(release=self.release_manifest(), hold_supported=True, reasons=reasons)
                with ops.open_db(ops.DATABASE, "rw") as db, db:
                    db.execute("DELETE FROM hosted_mutations")
                    db.execute("DELETE FROM hosted_attempts")
                    db.execute("DELETE FROM hosted_sandboxes")
                    db.execute("DELETE FROM sandboxes")
                if archive.exists():
                    shutil.rmtree(archive)

                self.assertTrue(any(counts.values()))
                self.assertIn(reason, "\n".join(reasons))
                if case in {"wrong marker", "null lease", "missing lease", "malformed expiry"}:
                    self.assertIn(str(marker_path), reasons[0])

    def test_a_different_valid_marker_expiry_does_not_override_verified_ownership(self):
        _, archive = self.seed_retained_disk()
        marker = archive / "retain.json"
        record = json.loads(marker.read_text())
        record["lease"]["expires_at_ms"] += 1000
        ops.save(marker, record)
        self.assertEqual(ops.blockers(release=self.release_manifest(), hold_supported=True)["retained"], 0)

    def test_all_runtime_tables_have_a_rollback_classification(self):
        with ops.open_db(ops.DATABASE) as db:
            tables = {name for name, in db.execute("SELECT name FROM sqlite_schema WHERE type='table'")}
        self.assertEqual(tables, AUTHORIZATION_TABLES | CATALOG_TABLES)

    def test_schema_rollback_keeps_sandbox_type_approval_and_closure(self):
        self.set_drain(OPERATION, True)
        original = self.state / "backup.sqlite3"
        rehearsal = self.state / "migrated-runtime.sqlite3"
        same_schema = self.state / "same-schema.sqlite3"
        ops.backup_database(original)
        with ops.open_db(original, "rw") as db, db:
            db.executescript("""
                DROP TABLE hosted_type_restores;
                DROP TABLE hosted_type_profiles;
                DROP TABLE hosted_sandbox_types;
                DROP TABLE hosted_types;
                DROP TABLE hosted_type_versions;
                PRAGMA user_version=13;
            """)
        with ops.open_db(ops.DATABASE, "rw") as db, db:
            db.executescript("""
                INSERT INTO hosted_type_versions VALUES ('a','agent','r1','agent','{}',0,0);
                INSERT INTO hosted_types VALUES ('a','agent',1,'r1',1,1,0);
                PRAGMA user_version=14;
            """)
        ops.backup_database(rehearsal)
        ops.backup_database(same_schema)
        for table, column in (("hosted_type_versions", "internet_authorized_version"),
                              ("hosted_types", "internet_closed_version")):
            with self.subTest(table=table):
                with ops.open_db(ops.DATABASE, "rw") as db, db:
                    db.execute(f"UPDATE {table} SET {column}=1")
                ops.restore_database(same_schema)
                with self.assertRaisesRegex(RuntimeError, f"Cannot preserve changed {table}"):
                    ops.restore_database(original)
                with ops.open_db(ops.DATABASE, "rw") as db, db:
                    self.assertEqual(db.execute(f"SELECT {column} FROM {table}").fetchone(), (1,))
                    db.execute(f"UPDATE {table} SET {column}=0")

    def stage_executor(self, work, releases):
        self.stage(work, releases)
        (work / "executor").mkdir()

    def test_success_keeps_the_executor_payload_and_records_pending_publication(self):
        self.request.update(protocol=2, account_id="a", host_id="h")
        with patch.object(ops, "stage", side_effect=self.stage_executor):
            self.execute()
        self.assertEqual(self.phase(), "succeeded")
        self.assertEqual(json.loads(self.result.read_bytes())["executor_update"], "pending")
        self.assertEqual(json.loads((self.state / ops.EXECUTOR_UPDATE).read_bytes()), OPERATION)
        self.assertTrue((self.state / "work" / OPERATION / "executor").is_dir())

    def test_executor_update_completion_publishes_a_pilot_result(self):
        self.request.update(protocol=2, account_id="a", host_id="h")
        with patch.object(ops, "stage", side_effect=self.stage_executor):
            self.execute()
        result = json.loads(self.result.read_bytes())
        self.assertEqual(result["executor_update"], "pending")
        with (patch.object(ops, "executor_update_receipt", return_value=(OPERATION, self.result, result)),
              patch.object(ops, "switch_executor", side_effect=RuntimeError("candidate self-check failed")),
              patch.object(ops, "executor_selected", return_value=False)):
            self.assertTrue(ops.complete_executor_update())
        self.assertEqual(json.loads(self.result.read_bytes())["executor_update"], "failed")

    def write_sleeper(self):
        journal = self.sandboxes / "jails" / "firecracker" / OPERATION / "sleep.json"
        journal.parent.mkdir(parents=True)
        ops.save(journal, {"phase": "asleep"})

    def test_sleeper_refuses_cutover_before_runtime_changes(self):
        self.write_sleeper()
        self.execute()
        self.assertEqual(self.runtime.read_bytes(), OLD)
        self.assertEqual(self.phase(), "failed")
        self.migration.assert_not_called()

    def test_rollback_with_sleeper_and_unreadable_mount(self):
        self.request.update(protocol=2, account_id="a", host_id="h")

        def health(*_, rollback=False):
            if not rollback:
                self.assertIsNone(ops.retained_hold_owner())
                self.write_sleeper()
                ops.sandbox_path.side_effect = PermissionError("sandbox mount unavailable")
                raise RuntimeError("injected health failure")

        self.healthy.side_effect = health
        self.execute()
        self.assertEqual(self.runtime.read_bytes(), OLD)
        self.assertEqual(self.phase(), "rolled_back")
        self.assertEqual(sum(call.args[:2] == ("systemctl", "start")
                             for call in self.systemctl.call_args_list), 2)
        self.assertFalse((self.state / "runtime-offline").exists())
        self.assertFalse(ops.already_draining())

    def test_unverified_sleeping_node_inventory_refuses_cutover_before_drain(self):
        sandbox = str(uuid4())
        ops.node_call.return_value = {**EMPTY_NODE, "sleeping": {sandbox: "asleep"}}
        self.request.update(protocol=2, account_id="a", host_id="h")
        self.execute()
        self.assertEqual(self.phase(), "failed")
        result = json.loads(self.result.read_bytes())
        self.assertIn("1 sleeping sandboxes", result["reason"])
        self.assertIn(sandbox, result["reason"])
        self.assertFalse(ops.already_draining())
        self.systemctl.assert_not_called()

    def seed_sleeping_sandbox(self):
        sandbox, archive = self.seed_retained_disk()
        instance = uuid4()
        jail = self.sandboxes / "jails" / "firecracker" / str(instance)
        jail.parent.mkdir(parents=True, exist_ok=True)
        archive.rename(jail)
        ops.save(jail / "sleep.json", {"phase": "asleep", "id": str(sandbox)})
        with ops.open_db(ops.DATABASE, "rw") as db, db:
            db.execute("UPDATE sandboxes SET dead=0 WHERE id=?", (sandbox.bytes,))
            db.execute("UPDATE hosted_sandboxes SET summary=json_set(summary, '$.state', 'running') WHERE sandbox_id=?",
                       (sandbox.bytes,))
            db.execute("DELETE FROM hosted_mutations WHERE purpose='disk-release' AND resource_id=?", (str(sandbox),))
        ops.save(ops.ASSETS / "upgrade-compat.json", self.manifest)
        ops.node_call.return_value = {**EMPTY_NODE, "sleeping": {str(sandbox): "asleep"}}
        future = int(time.time() * 1000) + 3_600_000
        with ops.open_db(ops.DATABASE, "rw") as db, db:
            db.execute("UPDATE hosted_sandboxes SET expires_at_ms=? WHERE sandbox_id=?",
                       (future, sandbox.bytes))
        proof = {str(instance): {
            "sandbox_id": str(sandbox), "lease": {"revision": 1, "expires_at_ms": future},
            "disk_mib": 1, "checkpoint_expires_at_ms": future,
            "boot_id": ops.boot_time()[0], "guest_protocol": 4, "verify_bytes": 1024,
            "evidence": "same checkpoint",
        }}
        self.enterContext(patch.object(ops, "supports_sleep_cutover", return_value=True))
        self.enterContext(patch.object(ops, "check_sleep_cohort", return_value=proof))
        self.request.update(protocol=2, account_id="a", host_id="h")
        return sandbox, jail, proof

    def test_runtime_upgrade_counts_a_create_admitted_before_cordon(self):
        self.request.update(protocol=2, account_id="a", host_id="h")
        admitted = False

        def drain(operation, draining):
            nonlocal admitted
            if draining and not admitted:
                with ops.open_db(ops.DATABASE, "rw") as db, db:
                    self.insert_sandbox(db, "newly admitted")
                ops.node_call.return_value = {**EMPTY_NODE, "machines": ["newly admitted"]}
                admitted = True
            self.set_drain(operation, draining)

        self.cordon.side_effect = drain
        self.execute()
        self.assertEqual(self.phase(), "draining")
        self.assertEqual(json.loads(self.result.read_bytes())["blockers"]["active"], 1)
        self.systemctl.assert_not_called()

    def test_a_power_transition_after_preflight_keeps_the_upgrade_draining(self):
        sandbox, _, _ = self.seed_sleeping_sandbox()

        def drain(operation, draining):
            self.set_drain(operation, draining)
            if draining:
                ops.node_call.return_value = {**EMPTY_NODE, "sleeping": {str(sandbox): "waking"}}

        self.cordon.side_effect = drain
        self.execute()
        self.assertEqual(self.phase(), "draining")
        self.assertGreater(json.loads(self.result.read_bytes())["blockers"]["active"], 0)
        self.systemctl.assert_not_called()

    def test_sleep_upgrade_waits_for_a_checkpoint_near_expiry(self):
        _, _, proof = self.seed_sleeping_sandbox()
        next(iter(proof.values()))["checkpoint_expires_at_ms"] = int(time.time() * 1000) + 15_000
        self.execute()
        self.assertEqual(self.phase(), "draining")
        self.assertIn("will expire", json.loads(self.result.read_bytes())["reason"])
        self.systemctl.assert_not_called()

    def test_isolated_checkpoint_distinguishes_deletion_from_operator_recovery(self):
        _, jail, _ = self.seed_sleeping_sandbox()
        for suffix, reason in (
            (".deleting", "removal in progress"),
            (f".quarantined-{uuid4()}", "isolated jail out of the instances directory"),
        ):
            with self.subTest(suffix=suffix):
                isolated = jail.with_name(jail.name + suffix)
                jail.rename(isolated)
                with self.assertRaisesRegex(ValueError, reason) as error:
                    ops.read_sleep_inventory()
                self.assertIn(str(isolated), str(error.exception))
                if suffix == ".deleting":
                    self.execute()
                    self.assertEqual(self.phase(), "failed")
                    self.cordon.assert_not_called()
                    self.systemctl.assert_not_called()
                isolated.rename(jail)

    def test_checkpoint_removal_arriving_after_cordon_reopens_admission(self):
        _, jail, _ = self.seed_sleeping_sandbox()

        def drain(operation, draining):
            self.set_drain(operation, draining)
            if draining and jail.exists():
                jail.rename(jail.with_suffix(".deleting"))

        self.cordon.side_effect = drain
        for phase in ("draining", "draining", "failed"):
            self.execute()
            self.assertEqual(self.phase(), phase)
        self.assertFalse(ops.already_draining())
        self.systemctl.assert_not_called()

    def test_stopped_catalog_with_reported_sleeper_reopens_admission(self):
        sandbox, _, _ = self.seed_sleeping_sandbox()
        self.request.update(protocol=2, account_id="a", host_id="h")
        with ops.open_db(ops.DATABASE, "rw") as db, db:
            db.execute("UPDATE sandboxes SET dead=1 WHERE id=?", (sandbox.bytes,))
            db.execute("UPDATE hosted_sandboxes SET summary=json_set(summary,'$.state','stopped')")
        for phase in ("draining", "draining", "failed"):
            self.execute()
            self.assertEqual(self.phase(), phase)
            self.assertEqual(ops.already_draining(), phase == "draining")
        self.assertIn(str(sandbox), self.result.read_text())
        self.systemctl.assert_not_called()

    def test_three_killed_drain_reads_reopen_admission(self):
        def interrupt():
            os.kill(os.getpid(), signal.SIGKILL)

        self.assert_three_drain_interruptions_reopen(
            patch.object(ops, "read_sleep_inventory", side_effect=interrupt))

    def test_three_kills_after_cordon_commits_reopen_admission(self):
        def drain(operation, draining):
            self.set_drain(operation, draining)
            if draining:
                os.kill(os.getpid(), signal.SIGKILL)

        self.assert_three_drain_interruptions_reopen(patch.object(self.cordon, "side_effect", drain))

    def assert_three_drain_interruptions_reopen(self, fault):
        work = self.state / "work" / OPERATION
        attempt = work / "drain-probe-failures"
        with fault:
            for count in range(1, 4):
                pid = os.fork()
                if pid == 0:
                    try:
                        self.execute()
                    finally:
                        os._exit(1)
                _, status = os.waitpid(pid, 0)
                self.assertEqual(os.waitstatus_to_exitcode(status), -signal.SIGKILL)
                self.assertTrue(attempt.is_file(), "record the attempt before closing admission")
                self.assertEqual(json.loads(attempt.read_text()), count)
                self.assertTrue(ops.already_draining())
        with patch.object(ops, "read_sleep_inventory") as read:
            self.execute()
            read.assert_not_called()
        self.assertEqual(self.phase(), "failed")
        self.assertFalse(ops.already_draining())

    def test_one_unreadable_archive_prevents_cordon(self):
        _, archive = self.seed_retained_disk()
        self.request.update(protocol=2, account_id="a", host_id="h")
        read = ops.read_archive_record

        def fail(path):
            if path == archive / "retain.json":
                raise OSError(errno.EIO, "archive marker EIO")
            return read(path)

        with patch.object(ops, "read_archive_record", side_effect=fail):
            self.execute()
        self.assertEqual(self.phase(), "failed")
        self.assertIn("archive marker EIO", self.result.read_text())
        self.cordon.assert_not_called()

    def test_online_apply_probe_errors_count_toward_reopening_admission(self):
        read = ops.upgrade_inventory

        def fail_after_stop():
            if (self.state / "runtime-offline").exists():
                raise OSError(errno.EIO, "online probe EIO")
            return read()

        with patch.object(ops, "upgrade_inventory", side_effect=fail_after_stop):
            self.assert_apply_probe_failure("online probe EIO")

    def test_offline_apply_probe_errors_count_toward_reopening_admission(self):
        with patch.object(ops, "check_offline_archives",
                          side_effect=ops.RetainedStorageUnavailable("offline probe EIO")):
            self.assert_apply_probe_failure("offline probe EIO")

    def assert_apply_probe_failure(self, reason):
        self.request.update(protocol=2, account_id="a", host_id="h")
        for phase in ("draining", "draining", "failed"):
            self.execute()
            self.assertEqual(self.phase(), phase)
            self.assertEqual(ops.already_draining(), phase == "draining")
            self.assertFalse((self.state / "runtime-offline").exists())
            self.assertIn(reason, self.result.read_text())
        self.assertEqual(self.runtime.read_bytes(), OLD)

    def test_broken_node_fails_before_closing_admission(self):
        self.request.update(protocol=2, account_id="a", host_id="h")
        ops.node_call.side_effect = ValueError("node returned HTTP 500")
        self.execute()
        self.assertEqual(self.phase(), "failed")
        self.assertIn("HTTP 500", json.loads(self.result.read_text())["reason"])
        self.assertEqual(ops.node_call.call_count, 1)
        self.cordon.assert_not_called()
        self.systemctl.assert_not_called()

    def test_drain_caps_consecutive_inventory_failures(self):
        self.request.update(protocol=2, account_id="a", host_id="h")
        self.cordon.side_effect = self.set_drain
        ops.node_call.side_effect = [EMPTY_NODE, ValueError("node returned HTTP 500"),
                                     ValueError("node returned HTTP 500"), ValueError("node returned HTTP 500")]
        for tick in range(3):
            self.execute()
            self.assertEqual(ops.node_call.call_count, tick + 2)
        self.assertEqual(self.phase(), "failed")
        self.assertFalse(ops.already_draining())
        self.assertIn("HTTP 500", json.loads(self.result.read_text())["reason"])
        self.systemctl.assert_not_called()

    def test_archive_eio_fails_before_closing_admission(self):
        self.request.update(protocol=2, account_id="a", host_id="h")
        with patch.object(ops, "retained_archive_entries", side_effect=OSError(errno.EIO, "retained directory")):
            self.execute()
        self.assertEqual(self.phase(), "failed")
        self.assertIn("retained directory", json.loads(self.result.read_text())["reason"])
        self.cordon.assert_not_called()

    def test_quarantined_sleeper_blocks_an_upgrade_without_closing_admission(self):
        self.request.update(protocol=2, account_id="a", host_id="h")
        sandbox = uuid4()
        path = self.sandboxes / "jails" / "firecracker" / f"{sandbox}.held-recovery"
        path.mkdir(parents=True)
        ops.save(path / "sleep.json", {"id": str(sandbox), "phase": "asleep"})
        self.execute()
        self.assertEqual(self.phase(), "failed")
        reason = json.loads(self.result.read_text())["reason"]
        self.assertIn(str(sandbox), reason)
        self.assertIn("move the quarantine out", reason)
        self.cordon.assert_not_called()

    def test_tick_budget_accounts_for_elapsed_work(self):
        now = time.monotonic()
        pair = {"fixture": {"sandbox_id": "fixture", "verify_bytes": (7 << 30) - (64 << 20)}}
        ops.check_sleep_budget(pair, now - 1160, reading=True)
        with self.assertRaisesRegex(ops.SleepCutoverBlocked, "no longer fit"):
            ops.check_sleep_budget(pair, now - 1180, reading=True)
        ops.check_sleep_budget(pair, now - 1180, reading=False)

    def test_elapsed_backup_budget_refuses_cutover_before_stopping_services(self):
        _, _, proof = self.seed_sleeping_sandbox()
        next(iter(proof.values()))["verify_bytes"] = 5 << 30
        tick = 0
        def backup(*_):
            nonlocal tick
            tick = 1180 + ops.sleep_check_timeout(proof)
        with (patch.object(ops.time, "monotonic", side_effect=lambda: tick),
              patch.object(ops, "backup", side_effect=backup)):
            self.execute()
        self.assertEqual(self.phase(), "failed")
        self.assertFalse(ops.already_draining())
        self.assertIn("no longer fit", json.loads(self.result.read_text())["reason"])
        self.assertEqual([item.args for item in self.systemctl.call_args_list], [("systemctl", "daemon-reload")])

    def test_slow_staging_gives_checkpoint_verification_a_fresh_tick(self):
        _, _, proof = self.seed_sleeping_sandbox()
        next(iter(proof.values()))["verify_bytes"] = 13 << 29
        self.request.update(protocol=2, account_id="a", host_id="h")
        tick = 0

        def slow_stage(work, releases):
            nonlocal tick
            self.stage(work, releases)
            tick += 1180

        with (patch.object(ops.time, "monotonic", side_effect=lambda: tick),
              patch.object(ops, "stage", side_effect=slow_stage) as stage):
            self.execute()
            self.assertEqual(self.phase(), "draining")
            self.assertIn("verification will resume", self.result.read_text())
            self.systemctl.assert_not_called()
            self.assertFalse(any(call.kwargs["verify_data"] for call in ops.check_sleep_cohort.call_args_list))
            self.execute()
            self.assertEqual(self.phase(), "succeeded")
            stage.assert_called_once()

    def test_slow_successful_drain_probe_gives_seven_gib_cohort_a_fresh_tick(self):
        _, _, proof = self.seed_sleeping_sandbox()
        next(iter(proof.values()))["verify_bytes"] = 7 << 30
        self.request.update(protocol=2, account_id="a", host_id="h")
        tick = 0
        read = ops.read_sleep_inventory

        def read_inventory():
            nonlocal tick
            result = read()
            tick = 1180
            return result

        with (patch.object(ops.time, "monotonic", side_effect=lambda: tick),
              patch.object(ops, "read_sleep_inventory", side_effect=read_inventory) as read_probe):
            self.execute()
            self.assertEqual(self.phase(), "draining")
            self.assertIn("verification will resume", self.result.read_text())
            self.assertFalse((self.state / "work" / OPERATION / "drain-probe-failures").exists())
            self.assertTrue(ops.already_draining())
            self.systemctl.assert_not_called()
            self.assertFalse(any(call.kwargs["verify_data"] for call in ops.check_sleep_cohort.call_args_list))
            self.execute()
            self.assertEqual(self.phase(), "succeeded")
            self.assertEqual(read_probe.call_count, 2)

    def test_shared_base_is_budgeted_once(self):
        base = {"dev": 1, "inode": 5, "size": 512 << 20}
        evidence = {"files": [[{}]] * 7 + [[base]]}
        sleepers = {id: {"verify_bytes": 1 << 30, "evidence": evidence} for id in ("a", "b")}
        self.assertEqual(ops.sleep_read_seconds(sleepers), 50)  # 1,536 MiB at a quarter of 125 MiB/s

    def test_too_much_saved_memory_says_how_much_and_what_to_do(self):
        files = [[{}]] * 7 + [[{"dev": 1, "inode": 5, "size": 4 << 30}]]
        sleepers = {id: {"verify_bytes": (5 << 30) + 43008, "evidence": {"files": files}} for id in range(160)}
        sleepers["after-reboot"] = {"verify_bytes": 0, "evidence": {"files": files[:4]}}
        with self.assertRaises(ops.SleepCutoverBlocked) as refused:
            ops.check_sleep_budget(sleepers, time.monotonic(), reading=True)
        self.assertEqual(str(refused.exception), (
            "Too much saved data to check during an upgrade: 164.1 GiB, the limit is 163.0 GiB. "
            "Sleeping sandboxes with saved memory: 160 (160.1 GiB). Their images: 4.0 GiB. "
            "Delete some of these sandboxes, or wake them and let them finish. Then start the upgrade again."))
        del sleepers[0], sleepers[1]
        ops.check_sleep_budget(sleepers, time.monotonic(), reading=True)

    def test_the_service_gets_the_time_to_read_what_is_saved_and_the_next_run_starts_without_it(self):
        sleepers = {"fixture": {"sandbox_id": "fixture", "verify_bytes": 100 << 30}}
        ops.check_sleep_budget(sleepers, time.monotonic() - 100, reading=True)
        read = ops.sleep_check_timeout(sleepers)
        self.assertGreater(read, 50 * 60)
        # systemd counts from the start of the service, so the time that has passed changes nothing.
        self.assertEqual(ops.SERVICE_LIMIT.read_text(), f"[Service]\nTimeoutStartSec={30 * 60 + read}s\n")
        self.systemctl.assert_called_once_with("systemctl", "daemon-reload")
        ops.check_sleep_budget(sleepers, time.monotonic() - 100 - read, reading=False)
        self.systemctl.assert_called_once()
        ops.poll_inbox()
        self.assertFalse(ops.SERVICE_LIMIT.exists())
        self.assertEqual(self.systemctl.call_count, 2)
        ops.poll_inbox()
        self.assertEqual(self.systemctl.call_count, 2)

    def test_comparing_facts_has_its_own_short_limit(self):
        sleepers = {"fixture": {"sandbox_id": "fixture", "verify_bytes": 100 << 30}}
        self.systemctl.return_value = Mock(stdout="{}")
        for verify_data, expected in ((False, 60), (True, ops.sleep_check_timeout(sleepers))):
            with self.subTest(verify_data=verify_data):
                self.real_cohort(verify_data=verify_data, sleepers=sleepers)
                self.assertEqual(self.systemctl.call_args.kwargs["timeout"], expected)

    def test_the_read_is_planned_with_a_quarter_of_the_nodes_limit_up_to_a_fixed_rate(self):
        for setting, expected in (("1000", 100), ("200", 50), ("125", 31.25), (None, 31.25)):
            env = {} if setting is None else {"PP_NODE_DISK_READ_MIB_PER_SEC": setting}
            node = subprocess.Popen(["/bin/sleep", "60"], env=env)
            self.addCleanup(node.wait)
            self.addCleanup(node.kill)
            with self.subTest(setting=setting), patch.object(ops, "run", return_value=Mock(stdout=f"{node.pid}\n")):
                # Until the exec, a new process shows the environment of this one.
                while Path(f"/proc/{node.pid}/comm").read_text() != "sleep\n":
                    time.sleep(0.01)
                self.assertEqual(self.real_read_rate(), expected * (1 << 20))

    def test_saved_data_is_read_once_by_the_new_program_before_anything_stops(self):
        _, _, proof = self.seed_sleeping_sandbox()
        reads = []

        def verify(*, verify_data, binary=None, **_):
            if verify_data:
                reads.append((binary, self.runtime.read_bytes(), list(self.systemctl.call_args_list)))
                self.assertTrue(ops.SERVICE_LIMIT.exists())
            return proof

        ops.check_sleep_cohort.side_effect = verify
        self.execute()
        self.assertEqual(self.phase(), "succeeded")
        self.assertEqual(len(reads), 1)
        binary, installed, commands = reads[0]
        self.assertEqual(binary, self.state / "work" / OPERATION / "paperplanes")
        self.assertEqual(installed, OLD)
        self.assertFalse([call for call in commands if "stop" in call.args])

    def test_sleep_verification_does_not_exceed_the_service_budget(self):
        _, _, proof = self.seed_sleeping_sandbox()
        next(iter(proof.values()))["verify_bytes"] = 40 << 30
        self.enterContext(patch.object(ops, "MAX_SLEEP_READ", 20 * 60))
        self.execute()
        self.assertEqual(self.phase(), "failed")
        self.assertIn("Too much saved data", json.loads(self.result.read_text())["reason"])
        self.systemctl.assert_not_called()

    def test_power_change_during_installed_full_check_waits(self):
        _, _, evidence = self.seed_sleeping_sandbox()
        woke = False

        def verify(*, verify_data, **_):
            nonlocal woke
            if verify_data:
                woke = True
                raise ValueError("checkpoint disappeared during the installed reader check")
            return {} if woke else evidence

        ops.check_sleep_cohort.side_effect = verify
        self.execute()
        self.assertEqual(self.phase(), "draining")
        self.assertIn("installed sleep inventory changed", json.loads(self.result.read_text())["reason"])
        self.assertEqual([item.args for item in self.systemctl.call_args_list], [("systemctl", "daemon-reload")])

    def test_a_delete_finishing_during_verification_returns_to_the_drain(self):
        sandbox, _, proof = self.seed_sleeping_sandbox()

        def verify(*, verify_data, **_):
            if not verify_data:
                return proof
            with ops.open_db(ops.DATABASE, "rw") as db, db:
                db.execute("UPDATE sandboxes SET deleted=1, dead=1 WHERE id=?", (sandbox.bytes,))
            raise ValueError("writable disk disappeared")

        ops.check_sleep_cohort.side_effect = verify
        self.execute()
        self.assertEqual(self.phase(), "draining")
        self.assertIn(str(sandbox), json.loads(self.result.read_text())["reason"])
        self.assertEqual([item.args for item in self.systemctl.call_args_list], [("systemctl", "daemon-reload")])

    def test_sleep_lease_renewal_while_reading_is_a_drain_blocker(self):
        sandbox, _, _ = self.seed_sleeping_sandbox()
        with ops.open_db(ops.DATABASE, "rw") as db, db:
            db.execute("UPDATE hosted_sandboxes SET expires_at_ms=expires_at_ms+1 WHERE sandbox_id=?",
                       (sandbox.bytes,))
        for _ in range(3):
            self.execute()
        self.assertEqual(self.phase(), "failed")
        self.assertFalse(ops.already_draining())
        self.assertIn("catalog lease", json.loads(self.result.read_text())["reason"])
        self.systemctl.assert_not_called()

    def test_late_sleep_at_node_shutdown_blocks_the_swap(self):
        self.request.update(protocol=2, account_id="a", host_id="h")
        sandbox = uuid4()
        jail = self.sandboxes / "jails" / "firecracker" / str(sandbox)

        def command(*args, **_):
            if args[:2] == ("systemctl", "stop") and ops.NODE in args:
                jail.mkdir(parents=True)
                ops.save(jail / "sleep.json", {"id": str(sandbox), "phase": "asleep"})

        self.systemctl.side_effect = command
        self.execute()
        self.assertEqual(self.phase(), "draining")
        self.assertEqual(self.runtime.read_bytes(), OLD)
        self.assertFalse(ops.retained_hold_path().exists())
        self.migration.assert_not_called()

    def test_checkpoint_metadata_is_rechecked_after_the_node_stops(self):
        _, _, proof = self.seed_sleeping_sandbox()

        def command(*args, **_):
            if args[:2] == ("systemctl", "stop") and ops.NODE in args:
                ops.check_sleep_cohort.return_value = {
                    id: {**entry, "evidence": "changed after shutdown"} for id, entry in proof.items()
                }

        self.systemctl.side_effect = command
        self.execute()
        self.assertEqual(self.phase(), "draining")
        self.assertEqual(self.runtime.read_bytes(), OLD)
        self.assertFalse(ops.retained_hold_path().exists())
        self.migration.assert_not_called()

    def test_held_candidate_disagreement_is_rolled_back_with_the_old_reader(self):
        _, _, proof = self.seed_sleeping_sandbox()

        def verify(*, rollback=False, **_):
            if ops.retained_hold_owner() and self.runtime.read_bytes() == NEW:
                raise ValueError("candidate reader no longer recognizes the held checkpoint")
            if rollback:
                self.assertEqual(self.runtime.read_bytes(), OLD)
            return proof

        ops.check_sleep_cohort.side_effect = verify
        self.execute()
        self.assertEqual(self.phase(), "rolled_back")
        self.assertIsNone(ops.retained_hold_owner())
        self.assertEqual(self.runtime.read_bytes(), OLD)

    def test_reboot_comparison_refuses_a_replaced_inode_or_lease(self):
        sandbox, _, proof = self.seed_sleeping_sandbox()
        instance, expected = next(iter(proof.items()))
        file_stamp = {"dev": 1, "inode": 20, "size": 50, "changed": [10, 11]}
        expected["evidence"] = {"files": [[file_stamp.copy(), [12, 13]] for _ in range(4)]}
        expected["boot_id"] = str(uuid4())
        ops.save(ops.retained_hold_path(), {"operation": OPERATION, "sleepers": proof})
        for tamper in ("inode", "lease"):
            with self.subTest(tamper=tamper):
                current = json.loads(json.dumps(proof))
                current[instance]["evidence"]["files"][3][0]["dev"] = 8
                if tamper == "inode":
                    current[instance]["evidence"]["files"][3][0]["inode"] += 1
                else:
                    current[instance]["lease"]["revision"] += 1
                ops.check_sleep_cohort.return_value = current
                with self.assertRaisesRegex(ops.RetainedArchiveUncertain, str(sandbox)):
                    ops.check_held_storage(self.state / "work" / OPERATION, self.release_manifest(), rollback=True)

    def test_operator_clear_still_checks_each_remaining_sleeper(self):
        _, _, proof = self.seed_sleeping_sandbox()
        isolated_id = str(uuid4())
        isolated = {isolated_id: self.sandboxes / f"{uuid4()}.held-recovery"}
        held = {**proof, isolated_id: {**next(iter(proof.values())), "sandbox_id": str(uuid4())}}
        ops.save(ops.retained_hold_path(), {"operation": OPERATION, "sleepers": held})
        work = self.state / "work" / OPERATION
        work.mkdir()
        ops.save(work / "sleep-cutover.json", held)
        ops.check_sleep_cohort.return_value = {
            instance: {**entry, "evidence": "a different checkpoint"} for instance, entry in proof.items()
        }
        with self.assertRaisesRegex(ops.RetainedArchiveUncertain, "checkpoint or lease evidence changed"):
            ops.check_held_storage(work, None, rollback=True, isolated=isolated)
        ops.check_sleep_cohort.assert_called_once_with(verify_data=False, sleepers=proof, rollback=True)
        self.assertEqual(ops.retained_hold_owner(), OPERATION)

    def test_checkpoint_that_expires_during_pilot_wait_prevents_commit(self):
        _, _, proof = self.seed_sleeping_sandbox()
        start = time.time()
        entry = next(iter(proof.values()))
        entry["checkpoint_expires_at_ms"] = int((start + 120) * 1000)
        now = start
        self.enterContext(patch.object(ops.time, "time", side_effect=lambda: now))

        def probe(*_, **__):
            nonlocal now
            if self.runtime.read_bytes() == NEW:
                now = start + 121
            return True

        ops.probe_pilot.side_effect = probe
        self.execute()
        self.assertEqual(self.phase(), "rolled_back")
        self.assertIn("saved memory expired", json.loads(self.result.read_text())["reason"])
        self.assertEqual(self.runtime.read_bytes(), OLD)

    def test_held_sleep_verifier_timeout_retries_with_original_reader(self):
        _, _, proof = self.seed_sleeping_sandbox()
        original = ops.check_sleep_cohort
        fail = True

        def verify(**kwargs):
            if ops.retained_hold_owner() and fail:
                raise ops.RetainedStorageUnavailable("injected sleep verifier timeout")
            return proof

        original.side_effect = verify
        restored = self.enterContext(patch.object(ops, "restore_database", wraps=ops.restore_database))
        self.execute()
        self.assertEqual(self.phase(), "recovery_required")
        self.assertEqual(self.runtime.read_bytes(), OLD)
        work = self.state / "work" / OPERATION
        self.assertTrue((work / "retry-retained-rollback").exists())
        self.assertIn("timeout", json.loads(self.result.read_bytes())["reason"])
        fail = False
        self.execute()
        self.assertEqual(self.phase(), "rolled_back")
        self.assertIsNone(ops.retained_hold_owner())
        restored.assert_called_once()

    def run_executor_sleep_fixture(self, case):
        # Run as root inside "unshare --mount --propagation private". Supply
        # the pp-vmm test binary, a separately built compatible runtime, and a
        # staged reader that advertises format 1 but rejects the journal.
        # PP_TEST_SLEEP_KVM_DIR selects an isolated warm-pool KVM fixture.
        if os.environ.get("PP_TEST_SLEEP_REQUIRE_KVM"):
            required = ["PP_TEST_SLEEP_KVM_DIR", "PP_WARM_POOL_TEST_JAILER",
                        "PP_WARM_POOL_TEST_FIRECRACKER", "PP_TEST_SLEEP_WRITER",
                        "PP_TEST_RUNTIME_BINARY", "PP_TEST_SLEEP_CANDIDATE"]
            if case in {"disagree", "post-swap"}:
                required.append("PP_TEST_SLEEP_INCOMPATIBLE")
            missing = [key for key in required if not os.environ.get(key)]
            if missing:
                self.skipTest("SKIPPED KVM: missing dedicated fixture settings " + ", ".join(missing))
            if not os.access("/dev/kvm", os.R_OK | os.W_OK):
                self.skipTest("SKIPPED KVM: /dev/kvm is unavailable to the fixture")
        if not os.environ.get("PP_TEST_SLEEP_WRITER"):
            self.skipTest("SKIPPED root fixture: set PP_TEST_SLEEP_WRITER to the built pp-vmm test binary")
        self.assertEqual(os.geteuid(), 0)
        fixture = os.environ["PP_TEST_SLEEP_WRITER"]
        node_candidate = os.environ.get("PP_SLEEP_CUTOVER_PEER_TEST_BINARY", fixture)
        installed = Path(os.environ["PP_TEST_RUNTIME_BINARY"]).resolve(strict=True)
        candidate_key = ("PP_TEST_SLEEP_INCOMPATIBLE" if case == "disagree"
                         else "PP_TEST_SLEEP_CANDIDATE")
        candidate = Path(os.environ[candidate_key]).resolve(strict=True)
        self.assertNotEqual(installed.read_bytes(), candidate.read_bytes())
        # The KVM fixture supplies a dedicated volume with the real Firecracker
        # executable, kernel and base image. Otherwise use real journal writing
        # and node recovery with small deterministic checkpoint files.
        kvm_root = os.environ.get("PP_TEST_SLEEP_KVM_DIR")
        if kvm_root:
            self.sandboxes = Path(kvm_root) / "s"
            ops.sandbox_path.return_value = self.sandboxes
            firecracker = Path(os.environ["PP_WARM_POOL_TEST_FIRECRACKER"])
            (ops.BIN / "firecracker").symlink_to(firecracker)
            fixture_test = ("firecracker::warm::metal_tests::"
                            "hosted_sleep_cutover_preserves_memory_across_runtime_binaries")
        else:
            firecracker = ops.BIN / "firecracker"
            firecracker.touch()
            fixture_test = "firecracker::sleep::cutover::tests::executor_fixture"

        sandbox, retained = self.seed_retained_disk()
        # This test-owned directory has no running node or other owner.
        shutil.rmtree(retained)
        env = dict(os.environ, PP_SLEEP_FIXTURE_DIR=str(self.sandboxes),
                   PP_SLEEP_FIXTURE_FIRECRACKER=str(firecracker.resolve()), PP_SLEEP_FIXTURE_ID=str(sandbox))
        if kvm_root:
            env.update(PP_WARM_POOL_TEST_DIR=kvm_root, PP_SLEEP_CUTOVER_TEST_ID=str(sandbox))

        def run_node(*, held=False, rebooted=False):
            node_env = env.copy()
            if kvm_root:
                node_env["PP_SLEEP_CUTOVER_TEST_STEP"] = "held-executor" if held else "park-executor"
            if held:
                node_env["PP_ADDITIONAL_RETAINED_CUTOVER_HOLD"] = str(ops.retained_hold_path())
                if rebooted:
                    node_env["PP_SLEEP_FIXTURE_REBOOTED"] = "1"
            node = node_candidate if held and not rebooted else fixture
            result = subprocess.run([node, "--exact", fixture_test, "--ignored", "--nocapture"],
                                    check=False, capture_output=True, text=True, env=node_env, timeout=180)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn("1 passed", result.stdout)

        run_node()
        shutil.copyfile(installed, self.runtime)
        self.runtime.chmod(0o755)
        result = subprocess.run([self.runtime, "check-sleep-cutover", self.sandboxes,
                                 "--firecracker", firecracker], capture_output=True, text=True, check=True)
        evidence = json.loads(result.stdout)
        self.assertEqual(len(evidence), 1)
        instance, proof = next(iter(evidence.items()))
        self.assertEqual(proof["sandbox_id"], str(sandbox))
        jail = self.sandboxes / "jails" / firecracker.resolve().name / instance
        self.manifest["guest_protocol"] = str(proof["guest_protocol"])
        ops.save(ops.ASSETS / "upgrade-compat.json", self.manifest)
        with ops.open_db(ops.DATABASE, "rw") as db, db:
            db.execute("UPDATE sandboxes SET dead=0 WHERE id=?", (sandbox.bytes,))
            db.execute("""UPDATE hosted_sandboxes SET expires_at_ms=?, summary=json_set(summary, '$.state', 'running')
                          WHERE sandbox_id=?""", (proof["lease"]["expires_at_ms"], sandbox.bytes))
            db.execute("UPDATE hosted_attempts SET disk_mib=? WHERE sandbox_id=?",
                       (proof["disk_mib"], sandbox.bytes))
            db.execute("DELETE FROM hosted_mutations WHERE purpose='disk-release'")
        self.request.update(protocol=2, account_id="a", host_id="h")
        ops.node_call.return_value = {**EMPTY_NODE, "sleeping": {str(sandbox): "asleep"}}
        self.enterContext(patch.object(ops, "supports_retained_hold", self.real_hold_probe))

        def stage(work, releases):
            self.stage(work, releases)
            shutil.copyfile(candidate, work / "paperplanes")
            (work / "paperplanes").chmod(0o755)

        self.enterContext(patch.object(ops, "stage", stage))
        if case == "post-swap":
            install = ops.install
            incompatible = Path(os.environ["PP_TEST_SLEEP_INCOMPATIBLE"])

            def replace_after_preflight(path, source, mode):
                install(path, incompatible if path == self.runtime and source.name == "paperplanes" else source, mode)

            self.enterContext(patch.object(ops, "install", replace_after_preflight))
        checked = []

        def command(*args, **kwargs):
            if args[0] == "systemctl":
                if args[:3] == ("systemctl", "start", ops.SOCKET):
                    self.assertEqual(ops.retained_hold_record(), {"operation": OPERATION, "sleepers": evidence})
                    rebooted = ops.boot_time()[0] != proof["boot_id"]
                    run_node(held=True, rebooted=rebooted)
                    checked.append(rebooted)
                return subprocess.CompletedProcess(args, 0, stdout="inactive\n")
            return subprocess.run(args, check=True, **kwargs)

        self.systemctl.side_effect = command
        original = {file: file.read_bytes() for file in (jail / "sleep.json", jail / "retain.json", jail / "vm.json")}
        if case in {"reboot", "resume", "clear-reboot", "isolate"}:
            ops.probe_pilot.side_effect = lambda *_a, **_kw: self.runtime.read_bytes() == installed.read_bytes()
        self.execute()

        if case in {"reboot", "resume", "clear-reboot"}:
            self.assertEqual(self.phase(), "verifying")
            self.assertEqual(checked, [False])
            work = self.state / "work" / OPERATION
            self.assertTrue((work / "waiting-for-pilot").exists())
            # The runner starts this test in a private mount namespace.
            self.assertNotEqual(os.readlink("/proc/self/ns/mnt"), os.readlink("/proc/1/ns/mnt"))
            boot_id = Path("/proc/sys/kernel/random/boot_id")
            kernel = Path("/proc/sys/kernel/osrelease")
            cpuinfo = Path("/proc/cpuinfo")
            old_kernel = kernel.read_text()
            old_cpuinfo = cpuinfo.read_text()
            changed_cpuinfo = old_cpuinfo.replace("microcode", "old_microcode") + "\nmicrocode: 0x1111\n"
            mounts = [(boot_id, str(uuid4()) + "\n"), (kernel, "6.19.123-held-recovery-fixture\n"),
                      (cpuinfo, changed_cpuinfo)]
            # Represent the old volume's device number in the recorded proof.
            # The real disk still has the inode and file stamps from the writer.
            for stamp, _ in proof["evidence"]["files"][:4]:
                stamp["dev"] ^= 1
            ops.save(ops.retained_hold_path(), {"operation": OPERATION, "sleepers": evidence}, 0o644)
            ops.save(work / "sleep-cutover.json", evidence)
            with contextlib.ExitStack() as cleanup:
                for target, data in mounts:
                    replacement = ops.STATE / f"test-{target.name}"
                    replacement.write_text(data)
                    subprocess.run(["mount", "--bind", replacement, target], check=True)
                    cleanup.callback(subprocess.run, ["umount", target], check=True)
                self.assertNotEqual(ops.boot_time()[0], proof["boot_id"])
                self.assertNotEqual(kernel.read_text(), old_kernel)
                self.assertNotEqual(cpuinfo.read_text(), old_cpuinfo)
                if case == "clear-reboot":
                    ops.save(self.status, "recovery_required")
                    ops.clear_orphaned_retained_hold(OPERATION)
                    self.assertIsNone(ops.retained_hold_owner())
                elif case == "resume":
                    ops.save(self.status, "recovery_required")
                    ops.save(self.state / "active-v2.json", {"request": self.request, "deadline_ms": 2**60})
                    ops.resume_retained_recovery(OPERATION)
                else:
                    self.execute()
                if case != "clear-reboot":
                    self.assertEqual(self.phase(), "rolled_back")
                    self.assertEqual(checked, [False, True])
                if kvm_root:
                    with subprocess.Popen([fixture, "--exact", fixture_test, "--ignored", "--nocapture"],
                                          env=dict(env, PP_SLEEP_CUTOVER_TEST_STEP="confirm-executor"),
                                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True) as reader:
                        output, _ = reader.communicate(timeout=180)
                        self.assertEqual(reader.returncode, 0, output)
        elif case == "post-swap":
            self.assertEqual(self.phase(), "rolled_back")
            self.assertIn("checkpoint reader", json.loads(self.result.read_bytes())["reason"])
            self.assertEqual(checked, [False])
        elif case == "isolate":
            self.assertEqual(self.phase(), "verifying")
            memory = jail / "root" / "sleep-memory"
            with memory.open("r+b") as handle:
                first = handle.read(1)
                assert first
                handle.seek(0)
                handle.write(bytes([first[0] ^ 1]))
            ops.probe_pilot.return_value = True
            ops.probe_pilot.side_effect = None
            self.execute()
            self.assertEqual(self.phase(), "recovery_required")
            self.assertIsNotNone(ops.retained_hold_owner())
            isolated = jail.with_name(f"{sandbox}.held-recovery")
            jail.rename(isolated)
            with patch.object(ops, "run", return_value=subprocess.CompletedProcess([], 0, stdout="active\n")):
                with self.assertRaisesRegex(RuntimeError, "before clearing the held sleeper cohort"):
                    ops.clear_orphaned_retained_hold(OPERATION)
            self.assertIsNotNone(ops.retained_hold_owner())
            ops.clear_orphaned_retained_hold(OPERATION)
            self.assertIsNone(ops.retained_hold_owner())
            self.assertIn(str(sandbox), json.loads(self.result.read_text())["reason"])
            self.assertIn("needs operator recovery", json.loads(self.result.read_text())["reason"])
            self.assertEqual(json.loads((isolated / "held-recovery.json").read_text())["lease"], proof["lease"])
            with ops.open_db(ops.DATABASE) as db:
                self.assertEqual(db.execute("SELECT disk_mib FROM hosted_attempts WHERE sandbox_id=?",
                                            (sandbox.bytes,)).fetchone(), (proof["disk_mib"],))
            reasons = []
            counts = ops.blockers(include_node=False, reasons=reasons)
            self.assertGreater(counts["retained"], 0)
            self.assertTrue(any("quarantined sleeper" in reason for reason in reasons))
            if kvm_root:
                # Only this deliberately damaged, disposable test guest.
                shutil.rmtree(isolated)
            return
        elif case == "disagree":
            self.assertEqual(self.phase(), "failed")
            self.assertIn("checkpoint reader", json.loads(self.result.read_bytes())["reason"])
            self.assertFalse(any(call.args[0] == "systemctl" for call in self.systemctl.call_args_list))
            self.assertEqual(checked, [])
        else:
            self.assertEqual(self.phase(), "succeeded")
            self.assertEqual(checked, [False])

        self.assertEqual(self.runtime.read_bytes(),
                         (candidate if case in {"compatible", "clear-reboot"} else installed).read_bytes())
        self.assertIsNone(ops.retained_hold_owner())
        if case != "clear-reboot":
            self.assertFalse(ops.already_draining())
        for file, content in original.items():
            self.assertEqual(file.read_bytes(), content)
        if kvm_root:
            # Parent owns this isolated Firecracker fixture. Wake and remove
            # the test guest in its real boot after asserting rollback.
            result = subprocess.run([fixture, "--exact", fixture_test, "--ignored", "--nocapture"],
                                    env=dict(env, PP_SLEEP_CUTOVER_TEST_STEP="unhold"),
                                    capture_output=True, text=True, timeout=180)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_executor_preserves_the_real_sleeper_with_two_runtime_readers(self):
        self.run_executor_sleep_fixture("compatible")

    def test_executor_rejects_a_real_incompatible_staged_reader_before_hold(self):
        self.run_executor_sleep_fixture("disagree")

    def test_executor_rolls_back_a_real_held_checkpoint_after_reboot_while_waiting_for_pilot(self):
        self.run_executor_sleep_fixture("reboot")

    def test_executor_rolls_back_when_the_installed_candidate_disagrees_post_swap(self):
        self.run_executor_sleep_fixture("post-swap")

    def test_executor_resumes_rollback_after_reboot_in_operator_recovery(self):
        self.run_executor_sleep_fixture("resume")

    def test_executor_can_clear_a_healthy_hold_after_reboot(self):
        self.run_executor_sleep_fixture("clear-reboot")

    def test_executor_can_clear_a_damaged_sleeper_with_its_disk_charge_preserved(self):
        self.run_executor_sleep_fixture("isolate")

    def test_sleeping_cutover_preserves_the_checkpoint_and_lease(self):
        sandbox, jail, proof = self.seed_sleeping_sandbox()
        before = self.retained_state(sandbox, jail)
        journal = (jail / "sleep.json").read_bytes()

        def health(*_, **__):
            self.assertEqual(ops.retained_hold_record(), {"operation": OPERATION, "sleepers": proof})
            self.assertEqual(self.retained_state(sandbox, jail), before)

        self.healthy.side_effect = health
        self.execute()
        self.assertEqual(self.phase(), "succeeded")
        self.assertEqual(self.runtime.read_bytes(), NEW)
        self.assertIsNone(ops.retained_hold_owner())
        self.assertFalse(ops.already_draining())
        self.assertEqual(self.retained_state(sandbox, jail), before)
        self.assertEqual((jail / "sleep.json").read_bytes(), journal)

    def test_sleeping_cutover_rolls_back_without_replacing_the_checkpoint(self):
        sandbox, jail, proof = self.seed_sleeping_sandbox()
        before = self.retained_state(sandbox, jail)
        journal = (jail / "sleep.json").read_bytes()

        def health(*_, rollback=False):
            self.assertEqual(ops.retained_hold_record(), {"operation": OPERATION, "sleepers": proof})
            if not rollback:
                raise RuntimeError("candidate failed")

        self.healthy.side_effect = health
        self.execute()
        self.assertEqual(self.phase(), "rolled_back")
        self.assertEqual(self.runtime.read_bytes(), OLD)
        self.assertIsNone(ops.retained_hold_owner())
        self.assertEqual(self.retained_state(sandbox, jail), before)
        self.assertEqual((jail / "sleep.json").read_bytes(), journal)

    def test_sleep_cutover_refuses_either_unsupported_binary_before_drain(self):
        sandbox, _, _ = self.seed_sleeping_sandbox()
        for unsupported in (OLD, NEW):
            with self.subTest(unsupported=unsupported):
                ops.supports_sleep_cutover.side_effect = lambda binary: binary.read_bytes() != unsupported
                self.execute()
                result = json.loads(self.result.read_bytes())
                self.assertEqual(result["phase"], "failed")
                self.assertIn(str(sandbox), result["reason"])
                self.assertIn("both binaries", result["reason"])
                self.assertFalse(ops.already_draining())
                self.systemctl.assert_not_called()
                self.status.unlink()
                self.result.unlink()

    def test_sleeping_cutover_reverifies_after_the_candidate_reports_healthy(self):
        sandbox, jail, proof = self.seed_sleeping_sandbox()

        def probe(*_, **__):
            if self.runtime.read_bytes() == NEW:
                altered = {instance: {**record, "evidence": "changed checkpoint"}
                           for instance, record in proof.items()}
                ops.check_sleep_cohort.return_value = altered
            return True

        ops.probe_pilot.side_effect = probe
        self.execute()
        self.assertEqual(self.phase(), "recovery_required")
        self.assertEqual(self.runtime.read_bytes(), OLD)
        self.assertEqual(ops.retained_hold_owner(), OPERATION)
        self.assertIn(str(sandbox), json.loads(self.result.read_bytes())["reason"])
        self.assertTrue((jail / "sleep.json").exists())
        self.assertTrue((self.state / "runtime-offline").exists())

    @unittest.skipUnless(hasattr(os, "fork"), "requires an isolated executor process")
    def test_sleep_cutover_interruption_rolls_back_with_the_same_sleeper(self):
        self.run_sleep_cutover_interruption(committed=False)

    @unittest.skipUnless(hasattr(os, "fork"), "requires an isolated executor process")
    def test_sleep_cutover_interruption_after_commit_keeps_the_candidate_and_the_sleeper(self):
        self.run_sleep_cutover_interruption(committed=True)

    def run_sleep_cutover_interruption(self, *, committed):
        sandbox, jail, proof = self.seed_sleeping_sandbox()
        before = self.retained_state(sandbox, jail)
        journal = (jail / "sleep.json").read_bytes()
        saved = ops.save
        installed = ops.install
        child = os.fork()
        if child == 0:
            def save(path, value, mode=0o600):
                saved(path, value, mode)
                if committed and path.name == "committed":
                    os.kill(os.getpid(), signal.SIGKILL)

            def install(path, source, mode):
                installed(path, source, mode)
                if not committed and path == self.runtime and path.read_bytes() == NEW:
                    os.kill(os.getpid(), signal.SIGKILL)

            try:
                with (patch.object(ops, "save", side_effect=save),
                      patch.object(ops, "install", side_effect=install)):
                    self.execute()
            finally:
                os._exit(1)

        _, status = os.waitpid(child, 0)
        self.assertEqual(os.waitstatus_to_exitcode(status), -signal.SIGKILL)
        self.assertEqual(ops.retained_hold_record(), {"operation": OPERATION, "sleepers": proof})
        self.assertEqual(self.runtime.read_bytes(), NEW)
        self.execute()
        self.assertEqual(self.phase(), "succeeded" if committed else "rolled_back")
        self.assertEqual(self.runtime.read_bytes(), NEW if committed else OLD)
        self.assertIsNone(ops.retained_hold_owner())
        self.assertFalse(ops.already_draining())
        self.assertEqual(self.retained_state(sandbox, jail), before)
        self.assertEqual((jail / "sleep.json").read_bytes(), journal)

    def test_sleep_blocker_lists_the_count_and_only_four_ids(self):
        ids = [str(uuid4()) for _ in range(9)]
        ops.node_call.return_value = {**EMPTY_NODE, "sleeping": {sandbox: "asleep" for sandbox in ids}}
        self.execute()
        reason = json.loads(self.result.read_bytes())["reason"]
        self.assertIn("9 sleeping sandboxes", reason)
        self.assertIn("and 5 more", reason)
        self.assertEqual(sum(sandbox in reason for sandbox in ids), 4)
        self.systemctl.assert_not_called()

    def test_sleeping_cutover_refuses_to_commit_with_a_missing_hold(self):
        sandbox, jail, _ = self.seed_sleeping_sandbox()

        def probe(*_, **__):
            if self.runtime.read_bytes() == NEW:
                ops.retained_hold_path().unlink(missing_ok=True)
            return True

        ops.probe_pilot.side_effect = probe
        self.execute()
        self.assertEqual(self.phase(), "recovery_required")
        self.assertEqual(self.runtime.read_bytes(), OLD)
        self.assertIn("held sleeper cohort is missing", json.loads(self.result.read_bytes())["reason"])
        self.assertTrue((self.state / "runtime-offline").exists())
        self.assertEqual(json.loads((jail / "sleep.json").read_bytes())["id"], str(sandbox))
        self.assertFalse((self.state / "work" / OPERATION / "committed").exists())


    def test_unreadable_mount_during_preflight_reopens_without_stopping_runtime(self):
        self.request.update(protocol=2, account_id="a", host_id="h")
        ops.sandbox_path.side_effect = PermissionError("sandbox mount unavailable")
        self.execute()
        self.assertEqual(self.phase(), "failed")
        self.assertEqual(self.runtime.read_bytes(), OLD)
        self.assertFalse(ops.already_draining())
        self.migration.assert_not_called()
        self.systemctl.assert_not_called()

    def test_unreadable_sleep_checkpoints_reopen_without_stopping_runtime(self):
        self.request.update(protocol=2, account_id="a", host_id="h")
        iterdir = Path.iterdir

        def read_directory(path):
            if path == self.sandboxes / "jails":
                raise PermissionError("sandbox mount unavailable")
            return iterdir(path)

        with patch.object(Path, "iterdir", read_directory):
            self.execute()
        self.assertEqual(self.phase(), "failed")
        self.assertEqual(self.runtime.read_bytes(), OLD)
        self.assertFalse(ops.already_draining())
        self.migration.assert_not_called()
        self.systemctl.assert_not_called()

    def test_unreadable_mount_after_stopping_restarts_the_untouched_runtime(self):
        self.request.update(protocol=2, account_id="a", host_id="h")

        def sandbox_path():
            if ("systemctl", "stop", ops.SOCKET, ops.NODE) in [
                    call.args for call in self.systemctl.call_args_list]:
                raise PermissionError("sandbox mount unavailable")
            return self.sandboxes

        ops.sandbox_path.side_effect = sandbox_path
        self.execute()
        self.assertEqual(self.phase(), "rolled_back")
        self.assertEqual(self.runtime.read_bytes(), OLD)
        self.assertIsNone(ops.retained_hold_owner())
        self.assertFalse((self.state / "runtime-offline").exists())
        self.assertFalse(ops.already_draining())
        self.migration.assert_not_called()
        self.systemctl.assert_any_call("systemctl", "start", ops.SOCKET, ops.NODE, ops.SERVER, timeout=400)

    def test_held_rollback_retries_when_the_retained_mount_returns(self):
        sandbox, archive = self.seed_retained_disk()
        before = self.retained_state(sandbox, archive)
        self.request.update(protocol=2, account_id="a", host_id="h")

        def health(*_, rollback=False):
            if not rollback:
                self.assertEqual(ops.retained_hold_owner(), OPERATION)
                ops.sandbox_path.side_effect = PermissionError("sandbox mount unavailable: " + "x" * 2000)
                raise RuntimeError("injected candidate health failure")

        self.healthy.side_effect = health
        with patch.object(ops, "read_request", return_value=self.request):
            ops.poll_inbox()

        active = self.state / "active-v2.json"
        work = self.state / "work" / OPERATION
        self.assertEqual(self.runtime.read_bytes(), OLD)
        self.assertEqual(self.phase(), "recovery_required")
        result = json.loads(self.result.read_bytes())
        self.assertEqual(result["phase"], "recovery_required")
        self.assertIn("sandbox mount unavailable", result["reason"])
        self.assertEqual(len(result["reason"]), 1024)
        self.assertTrue(result["reason"].endswith("..."))
        self.assertTrue(active.exists())
        self.assertTrue((work / "retry-retained-rollback").exists())
        self.assertTrue((self.state / "runtime-offline").exists())
        self.assertEqual(ops.retained_hold_owner(), OPERATION)
        self.assertTrue(ops.already_draining())
        self.assertFalse(any(call.args[:2] == ("systemctl", "stop") and ops.PILOT in call.args
                             for call in self.systemctl.call_args_list))

        ops.sandbox_path.side_effect = ops.SandboxMountUnavailable("sandbox filesystem is not mounted")
        with patch.object(ops, "restore", side_effect=AssertionError("rewrote files while the mount was unreadable")):
            ops.poll_inbox()
        self.assertEqual(self.phase(), "recovery_required")
        self.assertEqual(sum(call.args[:2] == ("systemctl", "start")
                             for call in self.systemctl.call_args_list), 1)

        ops.sandbox_path.side_effect = None
        ops.poll_inbox()
        self.assertEqual(self.phase(), "rolled_back")
        self.assertEqual(self.runtime.read_bytes(), OLD)
        self.assertFalse((self.state / "runtime-offline").exists())
        self.assertFalse(ops.already_draining())
        self.assertIsNone(ops.retained_hold_owner())
        self.assertFalse(active.exists())
        self.assertFalse(work.exists())
        self.assertEqual(self.retained_state(sandbox, archive), before)

    def test_archive_file_io_error_after_file_replacement_retries_rollback(self):
        self.assert_archive_io_retries(while_verifying=False)

    def test_archive_file_io_error_during_rollback_retries_rollback(self):
        self.assert_archive_io_retries(while_verifying=True)

    def assert_archive_io_retries(self, *, while_verifying):
        sandbox, archive = self.seed_retained_disk()
        before = self.retained_state(sandbox, archive)
        self.request.update(protocol=2, account_id="a", host_id="h")
        install, read = ops.install, ops.read_archive_record
        unavailable = False

        def install_candidate(path, source, mode):
            nonlocal unavailable
            install(path, source, mode)
            if not while_verifying and path == self.runtime and path.read_bytes() == NEW:
                unavailable = True

        def health(*_, rollback=False):
            nonlocal unavailable
            if while_verifying and not rollback:
                unavailable = True
                raise RuntimeError("injected candidate verification failure")

        def read_archive(path):
            if unavailable and path == archive / "retain.json":
                raise OSError(errno.EIO, "retained marker read error", str(path))
            return read(path)

        self.healthy.side_effect = health
        with (patch.object(ops, "install", side_effect=install_candidate),
              patch.object(ops, "read_archive_record", side_effect=read_archive)):
            with patch.object(ops, "read_request", return_value=self.request):
                ops.poll_inbox()
            self.assertEqual(self.phase(), "recovery_required")
            self.assertEqual(self.runtime.read_bytes(), OLD)
            result = json.loads(self.result.read_bytes())
            self.assertEqual(result["phase"], "recovery_required")
            self.assertIn(str(archive / "retain.json"), result["reason"])
            self.assertIn("retained marker read error", result["reason"])
            self.assertTrue((self.state / "runtime-offline").exists())
            self.assertEqual(ops.retained_hold_owner(), OPERATION)
            ops.poll_inbox()
            self.assertEqual(self.phase(), "recovery_required")
            unavailable = False
            ops.poll_inbox()

        self.assertEqual(self.phase(), "rolled_back")
        self.assertFalse(ops.already_draining())
        self.assertIsNone(ops.retained_hold_owner())
        self.assertFalse((self.state / "runtime-offline").exists())
        self.assertEqual(self.retained_state(sandbox, archive), before)

    def test_rollback_reports_a_definite_blocker_alongside_a_persistent_read_error(self):
        _, unreadable = self.seed_retained_disk()
        invalid = [self.seed_retained_disk()[1] for _ in range(4)]
        self.request.update(protocol=2, account_id="a", host_id="h")
        read = ops.read_archive_record
        unavailable = False

        def health(*_, rollback=False):
            nonlocal unavailable
            if not rollback:
                unavailable = True
                for archive in invalid:
                    (archive / "retain.json").write_text("corrupt")
                raise RuntimeError("candidate verification failed")

        def read_marker(path):
            if unavailable and path == unreadable / "retain.json":
                raise OSError(errno.EIO, "retained marker read error", str(path))
            return read(path)

        self.healthy.side_effect = health
        with (patch.object(ops, "read_request", return_value=self.request),
              patch.object(ops, "read_archive_record", side_effect=read_marker)):
            ops.poll_inbox()
            for _ in range(2):
                result = json.loads(self.result.read_bytes())
                self.assertEqual(result["phase"], "recovery_required")
                self.assertEqual(sum(str(archive / "retain.json") in result["reason"] for archive in invalid), 2)
                self.assertIn(str(unreadable / "retain.json"), result["reason"])
                self.assertIn("retained marker read error", result["reason"])
                self.assertIn("2 more blockers", result["reason"])
                self.assertTrue((self.state / "work" / OPERATION / "retry-retained-rollback").exists())
                ops.poll_inbox()

    def test_missing_symlink_and_directory_markers_are_permanent_blockers(self):
        _, archive = self.seed_retained_disk()
        release = self.release_manifest()
        marker = archive / "retain.json"
        original = marker.read_bytes()
        alternate = archive / "saved-marker"
        alternate.write_bytes(original)
        marker.unlink()
        for kind in ("missing", "symlink", "directory", "eisdir"):
            with self.subTest(kind=kind):
                if kind == "symlink":
                    marker.symlink_to(alternate)
                elif kind == "directory":
                    marker.mkdir()
                read = ops.read_archive_record

                def read_marker(path):
                    if kind == "eisdir" and path == marker:
                        raise IsADirectoryError(errno.EISDIR, "Is a directory", str(marker))
                    return read(path)

                with patch.object(ops, "read_archive_record", side_effect=read_marker):
                    with self.assertRaises(ops.RetainedArchiveUncertain) as error:
                        ops.check_offline_archives(release, hold_supported=True)
                self.assertNotIsInstance(error.exception, ops.RetainedStorageUnavailable)
                self.assertIn(str(marker), str(error.exception))
                if kind == "symlink":
                    marker.unlink()
                elif kind == "directory":
                    marker.rmdir()

    def test_read_error_while_draining_is_a_bounded_wait(self):
        _, archive = self.seed_retained_disk()
        self.request.update(protocol=2, account_id="a", host_id="h")
        read = ops.read_archive_record

        def read_marker(path):
            if path == archive / "retain.json" and ops.already_draining():
                raise OSError(errno.EIO, "cannot read marker: " + "x" * 1600, str(path))
            return read(path)

        with patch.object(ops, "read_archive_record", side_effect=read_marker):
            self.execute()
            result = json.loads(self.result.read_bytes())
            self.assertEqual(result["phase"], "draining")
            self.assertEqual(result["blockers"]["retained"], 1)
            self.assertIn("cannot read marker", result["reason"])
            self.assertTrue(result["reason"].endswith("..."))
            self.execute()
            self.assertEqual(self.phase(), "draining")
            self.execute()
        self.assertEqual(self.phase(), "failed")
        self.assertFalse(ops.already_draining())
        self.systemctl.assert_not_called()

    def test_archive_reason_limits_each_blocker_before_joining_the_result(self):
        _, archive = self.seed_retained_disk()
        with (patch.object(ops, "check_retained_archive", side_effect=ValueError("metadata\n" + "x" * 1600)),
              contextlib.redirect_stderr(io.StringIO()) as journal):
            with self.assertRaises(ops.RetainedArchiveUncertain) as error:
                ops.check_offline_archives(self.release_manifest(), hold_supported=True)
        self.assertEqual(len(str(error.exception)), 256)
        self.assertEqual(len(journal.getvalue().splitlines()), 1)
        self.assertEqual(len(journal.getvalue().rstrip()), len("Retained archive blocker: ") + 256)
        self.assertIn(archive.name, str(error.exception))
        self.assertTrue(str(error.exception).endswith("..."))

    def test_terminal_rollback_reason_is_bounded(self):
        def health(*_, rollback=False):
            if not rollback:
                raise RuntimeError("candidate failed: " + "x" * 1600)

        self.healthy.side_effect = health
        self.execute()
        result = json.loads(self.result.read_bytes())
        self.assertEqual(result["phase"], "rolled_back")
        self.assertIn("candidate failed: ", result["reason"])
        self.assertEqual(len(result["reason"]), 1024)
        self.assertTrue(result["reason"].endswith("..."))

    def fail_cutover_with_corrupt_retained_archive(self, archive):
        self.request.update(protocol=2, account_id="a", host_id="h")
        inbox = self.state / "inbox/request.json"
        inbox.write_text(json.dumps(self.request))
        install = ops.install

        def corrupt_after_install(path, source, mode):
            install(path, source, mode)
            if path == self.runtime and path.read_bytes() == NEW:
                (archive / "retain.json").write_text("corrupt")

        with (patch.object(ops, "read_request", return_value=self.request),
              patch.object(ops, "install", side_effect=corrupt_after_install)):
            ops.poll_inbox()
        self.assertEqual(self.phase(), "recovery_required")
        self.assertIn(str(archive / "retain.json"), self.result.read_text())
        self.assertEqual(ops.retained_hold_owner(), OPERATION)
        self.assertTrue((self.state / "runtime-offline").exists())
        self.assertFalse(any(call.args[:2] == ("systemctl", "start")
                             for call in self.systemctl.call_args_list))
        return inbox

    def test_one_command_resumes_after_a_corrupt_archive_is_repaired(self):
        sandbox, archive = self.seed_retained_disk()
        before = self.retained_state(sandbox, archive)
        self.fail_cutover_with_corrupt_retained_archive(archive)
        ops.poll_inbox()
        self.assertEqual(self.phase(), "recovery_required")
        with self.assertRaisesRegex(RuntimeError, "active, uncommitted retained cutover"):
            ops.resume_retained_recovery(str(uuid4()))
        (archive / "retain.json").write_bytes(before[3])
        ops.resume_retained_recovery(OPERATION)
        self.assertEqual(self.phase(), "rolled_back")
        self.assertEqual(self.runtime.read_bytes(), OLD)
        self.assertEqual(self.retained_state(sandbox, archive), before)
        self.assertIsNone(ops.retained_hold_owner())
        self.assertFalse((self.state / "runtime-offline").exists())
        self.assertFalse(ops.already_draining())
        self.assertFalse((self.state / "active-v2.json").exists())

    def test_resume_refuses_a_different_hold_phase_or_committed_cutover(self):
        self.request.update(protocol=2, account_id="a", host_id="h")
        work = self.state / "work" / OPERATION
        work.mkdir()
        ops.save(work / "prepared.json", {})
        ops.save(work / "finish.json", {"phase": "succeeded", "reason": "verified"})
        before = (work / "finish.json").read_bytes()
        ops.save(self.state / "active-v2.json", {"request": self.request, "deadline_ms": 1})

        for guard in ("hold owner", "required phase", "committed"):
            with self.subTest(guard=guard):
                owner = str(uuid4()) if guard == "hold owner" else OPERATION
                phase = "verifying" if guard == "required phase" else "recovery_required"
                ops.save(ops.retained_hold_path(), owner, 0o644)
                ops.save(self.status, phase, 0o644)
                if guard == "committed":
                    ops.save(work / "committed", True)
                with patch.object(ops, "poll_inbox") as resume:
                    with self.assertRaisesRegex(RuntimeError, "active, uncommitted retained cutover"):
                        ops.resume_retained_recovery(OPERATION)
                resume.assert_not_called()
                self.assertEqual((work / "finish.json").read_bytes(), before)
                self.assertFalse((work / "retry-retained-rollback").exists())
                self.assertEqual(ops.retained_hold_owner(), owner)

    def test_clear_sleeper_hold_refuses_units_with_live_processes(self):
        _, _, proof = self.seed_sleeping_sandbox()
        ops.save(ops.retained_hold_path(), {"operation": OPERATION, "sleepers": proof})

        def unit_state(*args, **_):
            key = args[2]
            value = ("inactive" if key == "--property=ActiveState" else
                     "" if key == "--property=ControlGroup" else "0")
            if args[-1] == unit:
                value = properties.get(key, value)
            return subprocess.CompletedProcess(args, 0, stdout=value + "\n")

        self.systemctl.side_effect = unit_state
        active = {"--property=ActiveState": "active"}
        for unit, properties in (
            (ops.SERVER, active),
            (ops.SOCKET, active),
            (ops.NODE, active),
            (ops.NODE, {"--property=ActiveState": "failed", "--property=MainPID": "42"}),
            (ops.NODE, {"--property=ActiveState": "failed", "--property=ControlPID": "42"}),
            (ops.NODE, {"--property=ActiveState": "failed", "--property=ControlGroup": "/fixture"}),
        ):
            with self.subTest(unit=unit, properties=properties):
                read_text = Path.read_text

                def read(path, *args, **kwargs):
                    if path.name == "cgroup.events":
                        return "populated 1\n"
                    return read_text(path, *args, **kwargs)

                with patch.object(Path, "read_text", read):
                    with self.assertRaisesRegex(RuntimeError, f"Stop {unit}"):
                        ops.clear_orphaned_retained_hold(OPERATION)
                self.assertEqual(ops.retained_hold_owner(), OPERATION)

    def test_clear_sleeper_hold_records_disk_recovery_before_unfencing(self):
        sandbox, jail, proof = self.seed_sleeping_sandbox()
        quarantine = jail.with_name(f"{sandbox}.held-recovery")
        jail.rename(quarantine)
        ops.save(ops.retained_hold_path(), {"operation": OPERATION, "sleepers": proof})
        instance, entry = next(iter(proof.items()))
        self.systemctl.return_value = subprocess.CompletedProcess([], 0, stdout="inactive")
        clear = ops.clear_retained_hold

        def clear_with_receipt(operation):
            receipt = quarantine / "held-recovery.json"
            self.assertTrue(receipt.is_file(), "write the recovery receipt before clearing the hold")
            marker = json.loads(receipt.read_text())
            self.assertEqual(marker["operation"], operation)
            self.assertEqual(marker["lease"], entry["lease"])
            self.assertEqual(marker["disk_mib"], entry["disk_mib"])
            self.assertEqual(ops.retained_hold_owner(), operation)
            clear(operation)

        ops.check_sleep_cohort.side_effect = ops.ConfirmedSleeperDamage("damaged checkpoint")
        with (patch.object(ops, "check_held_storage") as check,
              patch.object(ops, "clear_retained_hold", side_effect=clear_with_receipt)):
            ops.clear_orphaned_retained_hold(OPERATION)
        self.assertEqual(check.call_args.kwargs["isolated"], {instance: quarantine})
        self.assertFalse(ops.retained_hold_path().exists())

    def test_clear_hold_rechecks_every_archive_after_quarantine(self):
        archives = sorted(self.seed_retained_disk()[1] for _ in range(5))
        for archive in archives:
            (archive / "retain.json").write_text("corrupt")
        ops.save(ops.ASSETS / "upgrade-compat.json", self.manifest)
        ops.save(ops.retained_hold_path(), OPERATION, 0o644)
        ops.save(self.status, "recovery_required", 0o644)
        work = self.state / "work" / OPERATION
        work.mkdir()
        quarantine = self.sandboxes / "retained-recovery" / OPERATION
        quarantine.mkdir(parents=True)

        with contextlib.redirect_stderr(io.StringIO()) as journal:
            with self.assertRaises(ops.RetainedArchiveUncertain) as error:
                ops.clear_orphaned_retained_hold(OPERATION)
        summary = str(error.exception)
        self.assertIn("2 more blockers", summary)
        messages = journal.getvalue().splitlines()
        self.assertEqual(len(messages), 5)
        for archive in archives:
            self.assertTrue(any(str(archive) in line for line in messages))
        for archive in archives[:3]:
            self.assertIn(str(archive), summary)
            archive.rename(quarantine / archive.name)

        with self.assertRaises(ops.RetainedArchiveUncertain) as error:
            ops.clear_orphaned_retained_hold(OPERATION)
        for archive in archives[3:]:
            self.assertIn(str(archive), str(error.exception))
        self.assertEqual(ops.retained_hold_owner(), OPERATION)

        for archive in archives[3:]:
            archive.rename(quarantine / archive.name)
        ops.clear_orphaned_retained_hold(OPERATION)
        self.assertIsNone(ops.retained_hold_owner())
        self.assertEqual(len(list(quarantine.iterdir())), 5)

    def test_unrepairable_archive_is_moved_aside_before_clearing_hold_and_starting(self):
        sandbox, damaged = self.seed_retained_disk()
        healthy_id, healthy_archive = self.seed_retained_disk()
        before = self.retained_state(healthy_id, healthy_archive)
        inbox = self.fail_cutover_with_corrupt_retained_archive(damaged)
        active = self.state / "active-v2.json"
        work = self.state / "work" / OPERATION
        with self.assertRaisesRegex(RuntimeError, "active host operation"):
            ops.clear_orphaned_retained_hold(OPERATION)

        # The documented operator route preserves the old binary, journal and
        # catalog, and removes only the damaged archive from the node's scan.
        self.runtime.write_bytes(OLD)
        moved = self.sandboxes / "retained-recovery" / OPERATION / damaged.name
        moved.parent.mkdir(parents=True)
        damaged.rename(moved)
        inbox.rename(work / "inbox-request.json")
        active.rename(work / active.name)
        ops.clear_orphaned_retained_hold(OPERATION)

        def start(*args, **_):
            if args[:2] == ("systemctl", "start"):
                self.assertIsNone(ops.retained_hold_owner())
                self.assertFalse((self.state / "runtime-offline").exists())
                self.assertFalse(damaged.exists())
                self.assertEqual((moved / "retain.json").read_text(), "corrupt")
                self.assertTrue(ops.already_draining())

        self.systemctl.side_effect = start
        ops.start_runtime()
        self.systemctl.assert_any_call("systemctl", "start", ops.SOCKET, ops.NODE, ops.SERVER, timeout=400)
        self.assertTrue((work / active.name).exists())
        self.assertEqual(self.phase(), "recovery_required")
        self.assertEqual(self.retained_state(healthy_id, healthy_archive), before)
        with ops.open_db(ops.DATABASE) as db:
            self.assertIsNotNone(db.execute("SELECT summary FROM hosted_sandboxes WHERE sandbox_id=?",
                                           (sandbox.bytes,)).fetchone())

    def test_archive_changes_before_commit_block_cutover_and_bound_the_result(self):
        _, archive = self.seed_retained_disk()
        self.request.update(protocol=2, account_id="a", host_id="h")

        def probe(*_, **__):
            if self.runtime.read_bytes() == NEW:
                for index in range(10):
                    (archive.parent / f"unexpected-{index}").mkdir(exist_ok=True)
            return True

        ops.probe_pilot.side_effect = probe
        self.execute()
        work = self.state / "work" / OPERATION
        self.assertFalse((work / "committed").exists())
        self.assertEqual(self.phase(), "recovery_required")
        self.assertEqual(self.runtime.read_bytes(), OLD)
        self.assertEqual(ops.retained_hold_owner(), OPERATION)
        reason = json.loads(self.result.read_text())["reason"]
        for index in range(3):
            self.assertIn(f"unexpected-{index}", reason)
        self.assertNotIn("unexpected-3", reason)
        self.assertIn("7 more blockers", reason)
        self.assertLess(len(reason), 1024)

    def test_held_rollback_before_file_replacement_still_verifies_the_mount(self):
        sandbox, archive = self.seed_retained_disk()
        before = self.retained_state(sandbox, archive)
        self.request.update(protocol=2, account_id="a", host_id="h")
        save = ops.save

        def interrupt_after_hold(path, value, mode=0o600):
            save(path, value, mode)
            if path == ops.retained_hold_path():
                ops.sandbox_path.side_effect = PermissionError("sandbox mount unavailable")
                raise RuntimeError("interrupted before file replacement")

        with (patch.object(ops, "read_request", return_value=self.request),
              patch.object(ops, "save", side_effect=interrupt_after_hold)):
            ops.poll_inbox()

        work = self.state / "work" / OPERATION
        self.assertFalse((work / "db-ready").exists())
        self.assertEqual(self.phase(), "recovery_required")
        self.assertEqual(self.runtime.read_bytes(), OLD)
        self.assertEqual(ops.retained_hold_owner(), OPERATION)
        self.assertTrue((self.state / "runtime-offline").exists())
        self.assertFalse(any(call.args[:2] == ("systemctl", "start")
                             for call in self.systemctl.call_args_list))

        ops.sandbox_path.side_effect = None
        ops.poll_inbox()
        self.assertEqual(self.phase(), "rolled_back")
        self.assertIsNone(ops.retained_hold_owner())
        self.assertFalse(ops.already_draining())
        self.assertEqual(self.retained_state(sandbox, archive), before)

    def test_rollback_discards_the_staged_executor(self):
        self.request.update(protocol=2, account_id="a", host_id="h")

        def healthy(*_, rollback=False):
            if not rollback:
                raise RuntimeError("fixture failed health check")

        self.healthy.side_effect = healthy
        with patch.object(ops, "stage", side_effect=self.stage_executor):
            self.execute()
        self.assertEqual(self.phase(), "rolled_back")
        self.assertFalse((self.state / ops.EXECUTOR_UPDATE).exists())
        self.assertFalse((self.state / "work" / OPERATION).exists())

    def test_runtime_waits_for_unpublished_retained_and_protected_sandboxes(self):
        self.assertEqual(ops.blockers(), {"active": 0, "retained": 0, "untracked": 0})
        with ops.open_db(ops.DATABASE, "rw") as db, db:
            self.insert_sandbox(db, "unpublished")
            db.execute("UPDATE sandboxes SET ready=0")
        self.assertEqual(ops.blockers()["active"], 1)
        with ops.open_db(ops.DATABASE, "rw") as db, db:
            db.execute("UPDATE sandboxes SET dead=1,labels=?", (json.dumps({"ppr.ignore": ""}),))
        self.assertEqual(ops.blockers()["retained"], 1)

    def test_same_schema_rollback_preserves_each_live_authorization_table(self):
        self.set_drain(OPERATION, True)
        with ops.open_db(ops.DATABASE, "rw") as db, db:
            self.insert_sandbox(db, "sandbox", state="running")
            db.executescript("""
                INSERT INTO hosted_signers VALUES ('a','h','retired','{"kty":"EC"}',1);
                INSERT INTO hosted_signer_set_receipts VALUES ('a','h',1,X'01','before');
                INSERT INTO hosted_challenges VALUES ('a','h',CAST('sandbox' AS BLOB),1,'g','binding','nonce',1000);
            """)
        original = self.state / "backup.sqlite3"
        ops.backup_database(original)
        with ops.open_db(ops.DATABASE, "rw") as db:
            db.executescript("""
                BEGIN IMMEDIATE;
                UPDATE hosted_signers SET active=0 WHERE kid='retired';
                INSERT INTO hosted_signers VALUES ('a','h','current','{"kty":"EC"}',1);
                INSERT INTO hosted_signer_set_receipts VALUES ('a','h',2,X'02','later');
                UPDATE hosted_data_pins SET last_proof_time=12;
                DELETE FROM hosted_challenges;
                INSERT INTO hosted_proofs VALUES ('a','h','binding','used-jti',1000);
                INSERT INTO hosted_revocations VALUES ('a','h','account_key','key');
                INSERT INTO hosted_revocations VALUES ('a','h','binding','binding');
                INSERT INTO hosted_revocation_receipts VALUES ('a','h',1,'account_key','key','later');
                INSERT INTO hosted_attempts VALUES ('a','h','attempt','op',X'01','a',NULL,0,'{"state":"fenced_no_effect"}');
                INSERT INTO hosted_mutations VALUES ('a','h','delete','sandbox','delete-op',X'01','{"state":"deleted"}');
                INSERT INTO hosted_mutations VALUES ('a','h','boot-confirmation','h','required',X'','true');
                INSERT INTO hosted_type_versions (
                    account_id, type_id, revision, catalog_id, spec, created_at_ms, internet_authorized_version)
                    VALUES ('a','alias','revision','catalog-alias','{}',1,1);
                INSERT INTO hosted_types (
                    account_id, type_id, version, revision, active, baseline, internet_closed_version)
                    VALUES ('a','alias',1,'revision',1,0,1);
                INSERT INTO hosted_sandbox_types VALUES ('a',CAST('sandbox' AS BLOB),'alias','revision');
                INSERT INTO hosted_type_restores VALUES ('a',CAST('sandbox' AS BLOB),X'01',
                    'alias','revision','revision');
                INSERT INTO hosted_placement_orders
                    (runtime_account_id,account_id,host_id,sandbox_id,generation,disposition)
                    VALUES ('a','a','h',CAST('sandbox' AS BLOB),2,'deleted');

                UPDATE sandboxes SET dead=1, deleted=1 WHERE id=CAST('sandbox' AS BLOB);
                UPDATE hosted_sandboxes SET expires_at_ms=10, expiry_pending=1,
                    summary=json_set(summary,'$.target.generation',2) WHERE sandbox_id=CAST('sandbox' AS BLOB);
                INSERT INTO hosted_lease_changes VALUES ('a','h',CAST('sandbox' AS BLOB),'a','{"expires_at_ms":10}');
                INSERT INTO backup_retirements (runtime_account_id, account_id, sandbox_id, generation, expiry_ms)
                    VALUES ('a','a',CAST('sandbox' AS BLOB),2,10);
                UPDATE admission_control SET teardown_fence_token=X'01', teardown_fence_operation_id='teardown',
                    teardown_fence_expires_at_ms=500, teardown_destroy_started=1;
                COMMIT;
            """)
            expected = {table: db.execute(f"SELECT * FROM {table} ORDER BY rowid").fetchall()
                        for table in AUTHORIZATION_TABLES}
        inode = ops.DATABASE.stat().st_ino
        ops.restore_database(original)
        self.assertEqual(ops.DATABASE.stat().st_ino, inode)
        with ops.open_db(ops.DATABASE) as live, ops.open_db(original) as old:
            for table, rows in expected.items():
                with self.subTest(table=table):
                    query = f"SELECT * FROM {table} ORDER BY rowid"
                    self.assertEqual(live.execute(query).fetchall(), rows)
                    if table != "hosted_enrollment":
                        self.assertNotEqual(old.execute(query).fetchall(), rows)

    def test_changed_schema_with_unproven_state_stays_fenced(self):
        self.simulate_runtime_migration()

        def health(_, __, rollback=False):
            if rollback:
                self.fail("rollback must not start the old runtime with an unproven database")
            with ops.open_db(ops.DATABASE, "rw") as db, db:
                db.execute("UPDATE hosted_data_pins SET last_proof_time=10")
                db.execute("PRAGMA user_version=10")
            raise RuntimeError("health check failed")

        self.healthy.side_effect = health
        self.execute()
        self.assertEqual(self.phase(), "recovery_required")
        self.assertIn("Cannot preserve changed hosted_data_pins", self.result.read_text())
        self.assertTrue(ops.already_draining())
        self.assertTrue((self.state / "runtime-offline").exists())
        with ops.open_db(ops.DATABASE) as db:
            self.assertEqual(db.execute("SELECT last_proof_time FROM hosted_data_pins").fetchone(), (10,))

    def test_changed_table_definition_without_rehearsal_cannot_roll_back(self):
        self.set_drain(OPERATION, True)
        original = self.state / "backup.sqlite3"
        ops.backup_database(original)
        with ops.open_db(ops.DATABASE, "rw") as db, db:
            db.execute("ALTER TABLE hosted_signers ADD COLUMN disabled INTEGER DEFAULT 1")
        with self.assertRaisesRegex(RuntimeError, "No durable migration rehearsal"):
            ops.restore_database(original)
        self.assertTrue(ops.already_draining())

    def test_untouched_added_column_rolls_back_using_durable_rehearsal(self):
        self.simulate_runtime_migration("ALTER TABLE hosted_signers ADD COLUMN reviewed INTEGER DEFAULT 0;")
        self.healthy.side_effect = [RuntimeError("health check failed"), None, None]
        self.execute()
        self.assertEqual(self.phase(), "rolled_back")
        self.assertEqual(self.runtime.read_bytes(), OLD)
        with ops.open_db(ops.DATABASE) as db:
            ops.check_database(db, 9)
            self.assertNotIn("reviewed", [column[1] for column in db.execute("PRAGMA table_info(hosted_signers)")])

    def test_signer_retirement_after_added_column_stays_fenced(self):
        with ops.open_db(ops.DATABASE, "rw") as db, db:
            db.execute("INSERT INTO hosted_signers VALUES ('a','h','retired','{}',1)")
        self.simulate_runtime_migration("ALTER TABLE hosted_signers ADD COLUMN reviewed INTEGER DEFAULT 0;")

        def fail_verification(_, __, rollback=False):
            self.assertFalse(rollback)
            with ops.open_db(ops.DATABASE, "rw") as db, db:
                db.execute("UPDATE hosted_signers SET active=0 WHERE kid='retired'")
            raise RuntimeError("health check failed")

        self.healthy.side_effect = fail_verification
        self.execute()
        self.assertEqual(self.phase(), "recovery_required")
        self.assertIn("Cannot preserve changed hosted_signers", self.result.read_text())
        self.assertTrue(ops.already_draining())
        with ops.open_db(ops.DATABASE) as db:
            self.assertEqual(db.execute("SELECT active FROM hosted_signers").fetchone(), (0,))

    def test_revocation_after_added_table_stays_fenced(self):
        self.simulate_runtime_migration("CREATE TABLE extra (value TEXT COLLATE NOCASE);")

        def fail_verification(_, __, rollback=False):
            self.assertFalse(rollback)
            with ops.open_db(ops.DATABASE, "rw") as db, db:
                db.execute("INSERT INTO hosted_revocations VALUES ('a','h','account_key','disabled')")
            raise RuntimeError("health check failed")

        self.healthy.side_effect = fail_verification
        self.execute()
        self.assertEqual(self.phase(), "recovery_required")
        self.assertIn("Cannot preserve changed hosted_revocations", self.result.read_text())
        self.assertTrue(ops.already_draining())

    def test_rehearsal_comparison_preserves_duplicate_counts_and_text_case(self):
        self.set_drain(OPERATION, True)
        original = self.state / "backup.sqlite3"
        rehearsal = self.state / "migrated-runtime.sqlite3"
        ops.backup_database(original)
        with ops.open_db(ops.DATABASE, "rw") as db:
            db.executescript("CREATE TABLE extra (value TEXT COLLATE NOCASE); INSERT INTO extra VALUES ('a'), ('a');")
        ops.backup_database(rehearsal)
        for change in ("DELETE FROM extra WHERE rowid=1", "UPDATE extra SET value='A' WHERE rowid=2"):
            with self.subTest(change=change):
                with ops.open_db(ops.DATABASE, "rw") as db, db:
                    db.execute(change)
                with self.assertRaisesRegex(RuntimeError, "Cannot preserve changed extra"):
                    ops.restore_database(original)
                with ops.open_db(ops.DATABASE, "rw") as db, db:
                    db.execute("DELETE FROM extra")
                    db.execute("INSERT INTO extra VALUES ('a'), ('a')")

    def test_reopen_does_not_clear_new_teardown_fence(self):
        def health(_, __, rollback=False):
            if not rollback:
                with ops.open_db(ops.DATABASE, "rw") as db, db:
                    db.execute("""UPDATE admission_control SET teardown_fence_token=X'01',
                               teardown_fence_operation_id='teardown', teardown_destroy_started=1""")
                raise RuntimeError("health check failed")

        self.healthy.side_effect = health
        self.execute()
        self.assertEqual(self.phase(), "rolled_back")
        self.assertFalse(ops.already_draining())
        self.assertTrue(ops.teardown_fenced())
        self.assertEqual(json.loads(self.result.read_text())["admission"], "fenced")

    def test_spot_notice_keeps_admission_drained_and_prevents_cutover(self):
        self.request.update(protocol=2, account_id="a", host_id="h")
        with ops.open_db(ops.DATABASE, "rw") as db, db:
            self.insert_sandbox(db, "running")
        self.execute()
        self.assertEqual(self.phase(), "draining")
        self.assertTrue(ops.already_draining())

        ops.SPOT.touch()
        self.set_drain("aws-spot", True)
        self.cordon.reset_mock()
        self.execute()
        self.assertEqual(self.phase(), "failed")
        self.assertEqual(json.loads(self.result.read_text())["reason"], "spot_interruption")
        self.assertEqual(json.loads(self.result.read_text())["admission"], "drained")
        self.cordon.assert_not_called()
        self.systemctl.assert_not_called()
        self.assertTrue(ops.already_draining())

    def test_reopen_lost_reply_then_independent_drain_is_terminal(self):
        def lost_reply(operation, draining):
            self.set_drain(operation, draining)
            if not draining:
                self.set_drain("independent", True)
                raise OSError("reply lost")

        with patch.object(ops, "cordon", side_effect=lost_reply):
            self.execute()
        self.assertEqual(self.phase(), "verifying")
        self.cordon.reset_mock()
        self.execute()
        self.cordon.assert_not_called()
        self.assertEqual(self.phase(), "succeeded")
        self.assertTrue(ops.already_draining())
        self.assertEqual(json.loads(self.result.read_text())["admission"], "drained")

    def kill_executor(self):
        pid = os.fork()
        if pid == 0:
            try:
                self.execute()
            finally:
                os._exit(1)
        _, status = os.waitpid(pid, 0)
        self.assertEqual(os.waitstatus_to_exitcode(status), -signal.SIGKILL)

    def test_sigkill_during_pilot_wait_after_forward_or_rollback(self):
        save = ops.save
        for rollback in (False, True):
            with self.subTest(rollback=rollback):
                self.status.unlink(missing_ok=True)
                self.result.unlink(missing_ok=True)
                with ops.open_db(ops.DATABASE, "rw") as db, db:
                    db.execute("DELETE FROM hosted_mutations")
                    db.execute("UPDATE hosted_enrollment SET draining=0")

                def kill_after_save(path, value, mode=0o600):
                    save(path, value, mode)
                    if path == self.result and value.get("admission") == "waiting_for_pilot":
                        os.kill(os.getpid(), signal.SIGKILL)

                def health(_, __, rollback=False):
                    if fail_forward and not rollback:
                        raise RuntimeError("local health failed")

                fail_forward = rollback
                self.healthy.side_effect = health
                with (patch.object(ops, "save", side_effect=kill_after_save),
                      patch.object(ops, "probe_pilot", side_effect=[True, False])):
                    self.kill_executor()
                self.assertTrue(ops.already_draining())
                self.assertEqual(json.loads(self.result.read_text())["admission"], "waiting_for_pilot")
                self.systemctl.reset_mock()
                with patch.object(ops, "restore") as restore:
                    with patch.object(ops, "probe_pilot", return_value=False):
                        self.execute()
                        self.assertTrue(ops.already_draining())
                    self.execute()
                    restore.assert_not_called()
                self.systemctl.assert_not_called()
                self.assertEqual(self.phase(), "rolled_back" if rollback else "succeeded")
                self.assertFalse(ops.already_draining())

    def test_forward_pilot_timeout_rolls_back_and_reopens_when_old_pilot_connects(self):
        self.request["releases"]["pilot"] = PIN
        clock = Mock(return_value=("boot", 10))
        old_pilot = lambda *_args, **_kwargs: (ops.BIN / "pilot").read_bytes() == OLD
        with patch.object(ops, "boot_time", clock), patch.object(ops, "probe_pilot", side_effect=old_pilot):
            self.execute()
            self.assertTrue(ops.already_draining())
            clock.return_value = ("boot", 10 + ops.MAX_FORWARD_PILOT_WAIT_SECONDS)
            self.execute()
        self.assertEqual(self.phase(), "rolled_back")
        self.assertEqual((ops.BIN / "pilot").read_bytes(), OLD)
        self.assertEqual(json.loads(self.result.read_text())["reason"], "pilot_readiness_timeout")
        self.assertFalse(ops.already_draining())

    def test_forward_wait_survives_reboot_and_rollback_waits_through_console_outage(self):
        clock = Mock(return_value=("first-boot", 10))
        limit = ops.MAX_FORWARD_PILOT_WAIT_SECONDS
        self.request["releases"]["pilot"] = PIN
        with (patch.object(ops, "boot_time", clock),
              patch.object(ops, "probe_pilot", side_effect=[True, False, False, False, False, True])):
            self.execute()
            clock.return_value = ("first-boot", 10 + limit - 5)
            with patch.object(ops.time, "time", return_value=0):
                self.execute()
            self.assertEqual((ops.BIN / "pilot").read_bytes(), NEW)
            clock.return_value = ("second-boot", 5)
            self.execute()
            self.assertEqual((ops.BIN / "pilot").read_bytes(), OLD)
            self.assertEqual(self.runtime.read_bytes(), OLD)
            self.assertFalse((self.state / "runtime-offline").exists())
            self.assertEqual(json.loads(self.result.read_text())["pending_result"], "rolled_back")
            self.assertTrue(ops.already_draining())
            clock.return_value = ("second-boot", limit * 4)
            self.systemctl.reset_mock()
            self.execute()
            self.assertEqual(json.loads(self.result.read_text())["admission"], "waiting_for_pilot")
            self.assertTrue(ops.already_draining())
            self.assertFalse((self.state / "runtime-offline").exists())
            self.execute()
            self.systemctl.assert_not_called()
        self.assertEqual(self.phase(), "rolled_back")
        self.assertFalse(ops.already_draining())

    def test_sigkill_at_forward_pilot_limit_resumes_persisted_rollback(self):
        clock = Mock(return_value=("boot", 1))
        save = ops.save

        def kill_after_rollback_intent(path, value, mode=0o600):
            save(path, value, mode)
            if path.name == "finish.json" and value.get("phase") == "rolling_back":
                os.kill(os.getpid(), signal.SIGKILL)

        with patch.object(ops, "boot_time", clock):
            with patch.object(ops, "probe_pilot", side_effect=[True, False]):
                self.execute()
            clock.return_value = ("boot", 1 + ops.MAX_FORWARD_PILOT_WAIT_SECONDS)
            with patch.object(ops, "save", side_effect=kill_after_rollback_intent):
                self.kill_executor()
            self.assertEqual(self.runtime.read_bytes(), NEW)
            self.assertTrue(ops.already_draining())
            self.execute()
        self.assertEqual(self.phase(), "rolled_back")
        self.assertEqual(json.loads(self.result.read_text())["reason"], "pilot_readiness_timeout")
        self.assertFalse(ops.already_draining())

    def test_sigkill_after_rollback_database_check_repeats_safely_for_both_variants(self):
        restore = ops.restore_database
        for schema in (9, 10):
            with self.subTest(schema=schema):
                self.status.unlink(missing_ok=True)
                self.result.unlink(missing_ok=True)
                with ops.open_db(ops.DATABASE, "rw") as db, db:
                    db.execute("DELETE FROM hosted_mutations")
                    db.execute("UPDATE hosted_enrollment SET draining=0")
                if schema == 10:
                    self.simulate_runtime_migration()

                def health(_, __, rollback=False):
                    if not rollback:
                        with ops.open_db(ops.DATABASE, "rw") as db:
                            db.execute(f"PRAGMA user_version={schema}")
                        raise RuntimeError("local health failed")

                def kill_after_restore(original):
                    restore(original)
                    os.kill(os.getpid(), signal.SIGKILL)

                self.healthy.side_effect = health
                with patch.object(ops, "restore_database", side_effect=kill_after_restore):
                    self.kill_executor()
                self.assertTrue(ops.already_draining())
                self.execute()
                self.assertEqual(self.phase(), "rolled_back")
                self.assertFalse(ops.already_draining())
                with ops.open_db(ops.DATABASE) as db:
                    ops.check_database(db, 9)

    def test_old_command_format_and_pilot_only_does_not_drain(self):
        self.request["releases"] = {"pilot": PIN}
        inbox = self.state / "inbox/request.json"
        inbox.write_text(json.dumps(self.request))
        with patch.object(ops.pwd, "getpwnam", return_value=Mock(pw_uid=os.getuid())):
            self.assertEqual(ops.read_request(), self.request)
            inbox.write_text(json.dumps({**self.request, "not_before_ms": 1000, "deadline_ms": 2000}))
            self.assertEqual(ops.read_request()["deadline_ms"], 2000)
            inbox.write_text(json.dumps({**self.request, "not_before_ms": 2000, "deadline_ms": 1000}))
            with self.assertRaisesRegex(ValueError, "must follow"):
                ops.read_request()
        self.execute()
        self.assertEqual(self.phase(), "succeeded")
        self.assertEqual(self.runtime.read_bytes(), OLD)
        self.cordon.assert_not_called()
        self.systemctl.assert_called_once_with("systemctl", "restart", ops.PILOT)

    def test_waits_until_not_before(self):
        self.request.update(not_before_ms=2000, deadline_ms=4000)
        with patch.object(ops.time, "time", return_value=1):
            self.execute()
        self.assertEqual(self.phase(), "queued")
        self.assertFalse(ops.already_draining())
        with patch.object(ops.time, "time", return_value=2):
            self.execute()
        self.assertEqual(self.phase(), "succeeded")

    def test_deadline_reopens_and_reports_active_and_retained_without_deleting(self):
        with ops.open_db(ops.DATABASE, "rw") as db, db:
            self.insert_sandbox(db, "running")
            self.insert_sandbox(db, "retained", dead=True, state="expired")
        self.request["deadline_ms"] = 2000
        with patch.object(ops.time, "time", return_value=1):
            self.execute()
        self.assertEqual(self.phase(), "draining")
        self.assertTrue(ops.already_draining())
        self.systemctl.assert_not_called()
        with patch.object(ops.time, "time", return_value=2):
            self.execute()
        expected = {"active": 1, "retained": 1, "untracked": 0}
        result = json.loads(self.result.read_text())
        self.assertEqual(result["phase"], "failed")
        self.assertEqual(result["blockers"], expected)
        self.assertEqual(result["admission"], "open")
        self.assertEqual(result["reason"], "deadline_expired")
        self.assertEqual(ops.blockers(), expected)
        self.assertFalse(ops.already_draining())

    def test_schema_upgrade_deadline_names_the_archive_and_recovery_options(self):
        sandbox, archive = self.seed_retained_disk()
        before = self.retained_state(sandbox, archive)
        self.manifest["state_schema"] = 10
        now = ops.time.time()
        self.request.update(protocol=2, account_id="a", host_id="h",
                            deadline_ms=int(now * 1000) + 10_000)
        self.execute()
        self.assertEqual(self.phase(), "draining")
        with (patch.object(ops.time, "time", return_value=now + 11),
              contextlib.redirect_stderr(io.StringIO()) as journal):
            self.execute()
        self.assertEqual(self.phase(), "failed")
        result = json.loads(self.result.read_text())
        self.assertEqual(result["blockers"]["retained"], 1)
        self.assertEqual(result["reason"], "deadline_expired")
        self.assertIn(str(archive), journal.getvalue())
        self.assertIn("working backup bucket", journal.getvalue())
        self.assertIn("enable finished-disk release", journal.getvalue())
        self.assertIn("gives up its final state", journal.getvalue())
        self.assertEqual(self.retained_state(sandbox, archive), before)
        self.assertEqual(self.runtime.read_bytes(), OLD)

    def test_retained_record_blocks_cutover_and_persisted_request_survives_inbox_loss(self):
        with ops.open_db(ops.DATABASE, "rw") as db, db:
            self.insert_sandbox(db, "retained", dead=True, state="expired")
        self.request.update(protocol=2, account_id="a", host_id="h", deadline_ms=2000)
        with patch.object(ops, "read_request", return_value=self.request), patch.object(ops.time, "time", return_value=1):
            ops.poll_inbox()
        self.assertEqual(self.phase(), "draining")
        self.systemctl.assert_not_called()
        with patch.object(ops, "read_request", return_value=None), patch.object(ops.time, "time", return_value=2):
            ops.poll_inbox()
        self.assertEqual(self.phase(), "failed")
        self.assertFalse(ops.already_draining())
        self.assertEqual(ops.blockers()["retained"], 1)
        self.assertFalse((self.state / "active.json").exists())

    def test_old_pilot_cannot_start_an_unsigned_operation(self):
        with patch.object(ops, "read_request", return_value=self.request):
            ops.poll_inbox()
        self.assertEqual(self.phase(), "failed")
        self.assertEqual(json.loads(self.result.read_text())["reason"], "owner_approval_protocol_required")
        self.assertFalse((self.state / "active.json").exists())
        self.cordon.assert_not_called()
        self.systemctl.assert_not_called()

    def test_cancel_is_persisted_before_a_scheduled_start(self):
        self.request.update(protocol=2, account_id="a", host_id="h", not_before_ms=2000, deadline_ms=5000)
        ops.save(self.state / "inbox/cancel.json", OPERATION)
        with patch.object(ops, "read_request", return_value=self.request), patch.object(ops.pwd, "getpwnam",
                return_value=Mock(pw_uid=os.getuid())), patch.object(ops.time, "time", return_value=3):
            ops.poll_inbox()
            ops.poll_inbox()
        self.assertEqual(self.phase(), "cancelled")
        self.assertEqual(json.loads(self.result.read_text())["admission"], "unchanged")
        self.cordon.assert_not_called()
        self.systemctl.assert_not_called()

    def test_cancellation_after_staging_cannot_abort_the_upgrade(self):
        self.request.update(protocol=2, account_id="a", host_id="h", not_before_ms=2000, deadline_ms=5000)
        ops.save(self.status, "staging")
        ops.save(self.state / "inbox/cancel.json", OPERATION)
        with patch.object(ops.pwd, "getpwnam", return_value=Mock(pw_uid=os.getuid())), \
                patch.object(ops.time, "time", return_value=3):
            self.execute()
        self.assertEqual(self.phase(), "succeeded")
        self.systemctl.assert_called()

    def test_a_scheduled_upgrade_cannot_cut_over_a_new_enrollment(self):
        self.request.update(protocol=2, account_id="a", host_id="h", not_before_ms=2000)
        for key in ("account_id", "host_id"):
            with self.subTest(key=key):
                replacement = {"account_id": "a", "host_id": "h", key: "new"}
                self.host_config.write_text(json.dumps({"enrollment": replacement}))
                self.status.unlink(missing_ok=True)
                self.execute()
                self.assertEqual(self.phase(), "failed")
                self.assertEqual(json.loads(self.result.read_text())["reason"], "host_enrollment_changed")
        self.cordon.assert_not_called()
        self.systemctl.assert_not_called()

    def test_cancel_immediate_job_and_do_not_recreate_active_record(self):
        self.request.update(protocol=2, account_id="a", host_id="h")
        ops.save(self.state / "inbox/cancel.json", OPERATION)
        with patch.object(ops, "read_request", return_value=self.request), patch.object(
                ops.pwd, "getpwnam", return_value=Mock(pw_uid=os.getuid())):
            ops.poll_inbox()
            self.assertEqual(self.phase(), "cancelled")
            with patch.object(ops, "save", wraps=ops.save) as save:
                ops.poll_inbox()
                save.assert_not_called()
        self.cordon.assert_not_called()
        self.systemctl.assert_not_called()

    def test_cancellation_has_the_same_cutoff_before_and_after_restart(self):
        self.request.update(protocol=2, account_id="a", host_id="h")
        save = ops.save

        def insert_cancel(path, value, *args):
            save(path, value, *args)
            if path == self.status and value == "staging":
                save(self.state / "inbox/cancel.json", OPERATION)

        with patch.object(ops, "save", side_effect=insert_cancel), patch.object(
                ops.pwd, "getpwnam", return_value=Mock(pw_uid=os.getuid())):
            self.execute()
        self.assertEqual(self.phase(), "succeeded")

    def test_protocol_two_active_record_is_invisible_to_legacy_executor(self):
        self.request.update(protocol=2, account_id="a", host_id="h", not_before_ms=2000)
        inbox = self.state / "inbox/request.json"
        ops.save(inbox, self.request)
        with patch.object(ops.pwd, "getpwnam", return_value=Mock(pw_uid=os.getuid())), \
                patch.object(ops.time, "time", return_value=1):
            ops.poll_inbox()
            self.assertFalse((self.state / "active.json").exists())
            self.assertEqual(json.loads((self.state / "active-v2.json").read_text()),
                             {"request": self.request, "deadline_ms": 7_202_000})
            # The legacy reader rejects these v2-only inbox fields. Its trusted active path must stay absent.
            self.assertTrue(set(json.loads(inbox.read_text())) - {
                "kind", "id", "releases", "not_before_ms", "deadline_ms"})
            ops.save(self.state / "inbox/cancel.json", OPERATION)
            # Simulate interruption after the terminal receipt but before removal of the active record.
            ops.execute(self.request)
            self.assertEqual(self.phase(), "cancelled")
            self.assertFalse((self.state / "active.json").exists())
            self.assertTrue((self.state / "active-v2.json").exists())
            ops.poll_inbox()
            self.assertFalse((self.state / "active-v2.json").exists())
        self.cordon.assert_not_called()

    def test_deadline_is_persisted_atomically_with_immediate_pilot_only_acceptance(self):
        self.request.update(protocol=2, account_id="a", host_id="h", releases={"pilot": PIN})
        # Crash between accepting the job and recording any progress.
        with patch.object(ops.time, "time", return_value=10), patch.object(
                ops, "read_request", return_value=self.request), patch.object(
                ops, "execute", side_effect=KeyboardInterrupt):
            with self.assertRaises(KeyboardInterrupt):
                ops.poll_inbox()
        record = self.state / "active-v2.json"
        self.assertEqual(json.loads(record.read_text()), {
            "request": self.request, "deadline_ms": 7_210_000,
        })
        with patch.object(ops.time, "time", return_value=7210):
            ops.poll_inbox()
        self.assertEqual(json.loads(self.result.read_text())["reason"], "deadline_expired")
        self.systemctl.assert_not_called()

    def test_scheduled_default_deadline_reopens_without_deleting_a_retained_sandbox(self):
        self.request.update(protocol=2, account_id="a", host_id="h", not_before_ms=20_000)
        with ops.open_db(ops.DATABASE, "rw") as db, db:
            self.insert_sandbox(db, "retained", dead=True, state="expired")
        with patch.object(ops.time, "time", return_value=10), patch.object(
                ops, "read_request", return_value=self.request):
            ops.poll_inbox()
        self.assertEqual(json.loads((self.state / "active-v2.json").read_text())["deadline_ms"], 7_220_000)
        with patch.object(ops.time, "time", return_value=21):
            ops.poll_inbox()
        self.assertEqual(self.phase(), "draining")
        with patch.object(ops.time, "time", return_value=7220):
            ops.poll_inbox()
        self.assertEqual(json.loads(self.result.read_text())["reason"], "deadline_expired")
        self.assertFalse(ops.already_draining())
        self.assertEqual(ops.blockers()["retained"], 1)

    def test_retry_reopen_checks_reconciliation_again_after_failed_rpc(self):
        self.request.update(protocol=2, account_id="a", host_id="h")

        def fail_reopen(operation, draining):
            if not draining:
                raise OSError("open failed before commit")
            self.set_drain(operation, True)

        with patch.object(ops, "cordon", side_effect=fail_reopen):
            self.execute()
        self.assertEqual(json.loads(self.result.read_text())["admission"], "reopen_pending")
        self.assertTrue(ops.already_draining())
        ops.probe_pilot.return_value = False
        self.cordon.reset_mock()
        self.execute()
        self.cordon.assert_not_called()
        self.assertTrue(ops.already_draining())
        self.assertEqual(json.loads(self.result.read_text())["admission"], "waiting_for_pilot")
        ops.probe_pilot.return_value = True
        self.execute()
        self.assertEqual(self.phase(), "succeeded")
        self.assertFalse(ops.already_draining())

    def test_observed_open_after_lost_reply_does_not_reopen_again(self):
        self.request.update(protocol=2, account_id="a", host_id="h")

        def lost_reply(operation, draining):
            self.set_drain(operation, draining)
            if not draining:
                raise OSError("open committed but reply was lost")

        with patch.object(ops, "cordon", side_effect=lost_reply):
            self.execute()
        self.assertEqual(json.loads(self.result.read_text())["admission"], "reopen_pending")
        self.assertFalse(ops.already_draining())
        ops.probe_pilot.reset_mock()
        ops.probe_pilot.return_value = False
        self.cordon.reset_mock()
        self.execute()
        ops.probe_pilot.assert_not_called()
        self.cordon.assert_not_called()
        self.assertEqual(self.phase(), "succeeded")

    def test_pinned_downgrade_is_refused_before_staging(self):
        self.request.update(protocol=2, account_id="a", host_id="h",
                            releases={"pilot": {"tag": "v1.0.0-alpha.9", "sha256": "a" * 64}})
        ops.version.return_value = "1.0.0-alpha.10"
        with patch.object(ops, "stage") as stage:
            self.execute()
        stage.assert_not_called()
        self.assertIn("Downgrade refused for pilot", json.loads(self.result.read_text())["reason"])
        self.systemctl.assert_not_called()
        self.assertLess(ops.semver_key("1.0.0-rc.10"), ops.semver_key("1.0.0"))
        self.assertGreater(ops.semver_key("1.10.0"), ops.semver_key("1.9.1"))

    def test_old_target_pilot_is_rejected_before_cutover(self):
        with patch.object(ops, "run", return_value=Mock(stdout="1\n")):
            with self.assertRaisesRegex(RuntimeError, "owner-approved host operations protocol 2"):
                ops.check_pilot_protocol("old-pilot")
        with patch.object(ops, "run", return_value=Mock(stdout="2\n")):
            ops.check_pilot_protocol("new-pilot")

    def test_disk_full_fails_before_draining(self):
        with patch.object(ops.shutil, "disk_usage", return_value=Mock(free=4096)):
            self.execute()
        self.assertEqual(self.phase(), "failed")
        self.assertIn("Insufficient disk space", self.result.read_text())
        self.systemctl.assert_not_called()
        self.cordon.assert_not_called()

    def test_failed_migration_restarts_old_runtime_and_reopens(self):
        def fail_probe(*args, **kwargs):
            if len(args) >= 3 and args[1] == "check-state":
                self.assertNotEqual(args[2], ops.DATABASE)
                with ops.open_db(args[2], "rw") as db:
                    db.execute("PRAGMA user_version=10")
                raise subprocess.CalledProcessError(1, "check-state")
        self.systemctl.side_effect = fail_probe
        with (patch.object(ops, "test_migration", self.real_migration),
              patch.object(ops, "probe_pilot", side_effect=[True, False])):
            self.execute()
        self.assertEqual(self.phase(), "rolled_back")
        self.assertEqual(self.runtime.read_bytes(), OLD)
        with ops.open_db(ops.DATABASE) as db:
            ops.check_database(db, 9)
        self.assertFalse(ops.already_draining())

    def test_failed_verification_rolls_back_and_keeps_new_revocations(self):
        def health(_, __, rollback=False):
            if rollback:
                return
            with ops.open_db(ops.DATABASE, "rw") as db, db:
                db.execute("INSERT INTO hosted_revocations VALUES ('a','h','grant','g')")
                db.execute("INSERT INTO hosted_revocations VALUES ('a','h','grant','local')")
                db.execute("INSERT INTO hosted_revocation_receipts VALUES ('a','h',1,'grant','g','now')")
            raise RuntimeError("health check failed")

        self.healthy.side_effect = health
        self.execute()
        self.execute()
        self.assertEqual(self.phase(), "rolled_back")
        self.assertEqual(self.runtime.read_bytes(), OLD)
        with ops.open_db(ops.DATABASE) as db:
            ops.check_database(db, 9)
            self.assertEqual(db.execute("SELECT max(sequence) FROM hosted_revocation_receipts").fetchone(), (1,))
            self.assertEqual(db.execute("SELECT count(*) FROM hosted_revocations").fetchone(), (2,))
        self.assertFalse(ops.already_draining())

    def test_failed_restore_stays_fenced(self):
        self.healthy.side_effect = RuntimeError("health check failed")
        with patch.object(ops, "restore_database", side_effect=OSError("restore failed")):
            self.execute()
        self.assertEqual(self.phase(), "recovery_required")
        self.assertTrue(ops.already_draining())
        self.assertTrue((self.state / "runtime-offline").exists())

    def test_uncertain_reopen_retries_without_restoring(self):
        def lost_reply(operation, draining):
            self.set_drain(operation, draining)
            if not draining:
                raise OSError("reply lost")

        with patch.object(ops, "cordon", side_effect=lost_reply):
            self.execute()
        self.assertEqual(self.phase(), "verifying")
        self.assertIn("reopen_pending", self.result.read_text())
        with patch.object(ops, "restore") as restore:
            self.execute()
            restore.assert_not_called()
        self.assertEqual(self.phase(), "succeeded")

    def test_sigkill_resume_or_rollback_at_each_persisted_phase(self):
        cases = (
            ("intent.json", None, "succeeded"),
            (self.status.name, "staging", "succeeded"),
            ("prepared.json", None, "succeeded"),
            (self.status.name, "draining", "succeeded"),
            ("cordon", None, "succeeded"),
            (self.status.name, "applying", "rolled_back"),
            ("runtime-offline", True, "rolled_back"),
            ("db-ready", True, "rolled_back"),
            (self.status.name, "verifying", "rolled_back"),
            ("finish.json", None, "succeeded"),
            (self.result.name, None, "succeeded"),
            (self.status.name, "succeeded", "succeeded"),
        )
        save = ops.save
        for filename, expected, recovered in cases:
            with self.subTest(filename=filename, expected=expected):
                if self.status.exists():
                    self.status.unlink()
                self.result.unlink(missing_ok=True)
                self.runtime.write_bytes(OLD)
                with ops.open_db(ops.DATABASE, "rw") as db, db:
                    db.execute("UPDATE hosted_enrollment SET draining=0")
                    db.execute("DELETE FROM hosted_mutations")

                def kill_after_save(path, value, mode=0o600):
                    save(path, value, mode)
                    if path.name == filename and (expected is None or value == expected):
                        os.kill(os.getpid(), signal.SIGKILL)

                with patch.object(ops, "save", side_effect=kill_after_save):
                    self.kill_executor()
                self.execute()
                self.assertEqual(self.phase(), recovered)
                self.assertEqual(self.runtime.read_bytes(), NEW if recovered == "succeeded" else OLD)
                self.assertFalse(ops.already_draining())
