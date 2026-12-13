from pathlib import Path
import re
import subprocess
import tempfile
import unittest


class InstallTest(unittest.TestCase):
    root = Path(__file__).resolve().parents[1]
    helper = root / "deploy/terraform/aws/host/durable_files.sh"

    def test_persistent_writes_use_durable_helpers(self):
        # The remaining direct writes are staging files, advisory locks or
        # publications with their own directory sync (links and backup retirement).
        allowed = {
            "install/install.sh": [
                r'cp -R -- .* "\$build/source"',
                r'install -o .* "\$build/\$file"',
                r'install -m .* "\$candidate/"',
                r'cp --reflink=auto --sparse=always -- "\$rootfs" "\$staged_rootfs"',
                r'ln -- "\$staged_rootfs" "\$base_image"',
                r'ln -sfnT -- "\$base_image" "\$data/assets/agent-rootfs.ext4"',
                r'openssl rand -hex 32 > "\$work/node.token"',
                r'exec \{installer_lock_fd\}<>"\$data/node/installer.lock"',
            ],
            "install/live_upgrade_helpers.sh": [
                r'cp -a --remove-destination --reflink=auto -- "\$src" "\$temporary" \|\| exit 1',
                r'if ! mv -fT -- "\$upgrade_backup" "\$retired"; then',
                r'exec \{node_lock_fd\}<>"\$data/node/node.lock" \|\| return 1',
                r'exec \{handoff_fd\}<>"\$data/node/upgrade-handoff.lock" \|\| exit 1',
            ],
            "deploy/terraform/aws/host/bootstrap.sh": [
                r'jq -n .* > "\$stage/tokens.json"',
            ],
        }
        raw_copy = re.compile(r'(^|[;&|!]\s*|\bthen\s+|\bdo\s+)(?:cp|install(?! -d\b)|ln|mv|tee|touch)\s')
        file_redirect = re.compile(r'(?:^|[\s\d<])>>?\s*"?(\$[\w{][^\s"]*|/[^>\s"]+)')
        for script, exceptions in allowed.items():
            with self.subTest(script=script):
                for command in (self.root / script).read_text().replace("\\\n", " ").splitlines():
                    command = command.strip()
                    if command.startswith("#"):
                        continue
                    target = file_redirect.search(command)
                    if raw_copy.search(command) or (target and not target[1].startswith("/dev/")):
                        self.assertTrue(any(re.fullmatch(pattern, command) for pattern in exceptions), command)

    def test_durable_install_syncs_file_before_replacement_and_directory_after(self):
        with tempfile.TemporaryDirectory() as folder:
            original = Path(folder) / "source"
            destination = Path(folder) / "installed file"
            original.write_bytes(b"candidate")
            script = r'''
source "$1"
target="$3"
failure="$4"
sync() {
    if [[ -d "$2" ]]; then
        [[ "$2" == "$(dirname -- "$target")" ]] || return 91
        [[ "$(cat -- "$target")" == candidate ]] || return 92
        printf 'directory\n'
        [[ "$failure" != directory ]] || return 1
    else
        [[ "$2" != "$target" && "$(dirname -- "$2")" == "$(dirname -- "$target")" ]] || return 93
        [[ "$(cat -- "$2")" == candidate && "$(cat -- "$target")" == previous ]] || return 94
        [[ "$(stat -c %a -- "$2")" == 751 ]] || return 95
        printf 'file\n'
        [[ "$failure" != file ]] || return 1
    fi
    command sync "$1" "$2"
}
durable_install 0751 "$2" "$3"
'''
            for failure, expected, contents, events in [
                ("", 0, b"candidate", ["file", "directory"]),
                ("file", 1, b"previous", ["file"]),
                ("directory", 1, b"candidate", ["file", "directory"]),
            ]:
                with self.subTest(failure=failure):
                    destination.write_bytes(b"previous")
                    result = subprocess.run(
                        ["bash", "-eu", "-c", script, "bash", self.helper, original, destination, failure],
                        check=False, capture_output=True, text=True,
                    )
                    self.assertEqual(result.returncode, expected, result.stderr)
                    self.assertEqual(result.stdout.splitlines(), events)
                    self.assertEqual(destination.read_bytes(), contents)
                    self.assertCountEqual(Path(folder).iterdir(), [original, destination])

    def test_failed_generator_does_not_replace_existing_file(self):
        with tempfile.TemporaryDirectory() as folder:
            destination = Path(folder) / "generated.conf"
            destination.write_text("complete")
            script = ('source "$1"; partial() { printf incomplete; return 1; }; '
                      'durable_write preserve "$2" partial')
            result = subprocess.run(["bash", "-eu", "-c", script, "bash", self.helper, destination], check=False)
            self.assertEqual(result.returncode, 1)
            self.assertEqual(destination.read_text(), "complete")
            self.assertEqual(list(Path(folder).iterdir()), [destination])

    def test_storage_dropins_are_written_on_install_and_upgrade(self):
        source = Path(__file__).with_name("install.sh").resolve()
        with tempfile.TemporaryDirectory() as folder:
            unit_dir = Path(folder)
            node_dropin = unit_dir / "paperplanes-node.service.d" / "storage.conf"
            server_dropin = unit_dir / "paperplanes-server.service.d" / "storage.conf"
            state_dir = "/var/lib/paperplanes/server"
            command = ["bash", "-ec", 'source "$1"; install_storage_dropins "$2" "$3" "$4"',
                       "bash", source, unit_dir]

            subprocess.run([*command, "/var/lib/paperplanes-sandboxes", state_dir], check=True)
            self.assertEqual(node_dropin.read_text(),
                             "[Unit]\nRequiresMountsFor=/var/lib/paperplanes-sandboxes\n\n"
                             "[Service]\nReadWritePaths=/var/lib/paperplanes-sandboxes\n")
            self.assertEqual(server_dropin.read_text(), f"[Unit]\nRequiresMountsFor={state_dir}\n")

            # Older installs already have the node drop-in.
            server_dropin.unlink()
            server_dropin.parent.rmdir()
            subprocess.run([*command, "/mnt/sandboxes", state_dir], check=True)
            self.assertEqual(node_dropin.read_text(),
                             "[Unit]\nRequiresMountsFor=/mnt/sandboxes\n\n"
                             "[Service]\nReadWritePaths=/mnt/sandboxes\n")
            self.assertEqual(server_dropin.read_text(), f"[Unit]\nRequiresMountsFor={state_dir}\n")

    def test_dedicated_ext4_mount_is_verified_inside_retryable_startup(self):
        source = Path(__file__).with_name("install.sh").resolve()
        uuid = "01234567-0123-0123-0123-0123456789ab"
        with tempfile.TemporaryDirectory() as folder:
            unit_dir = Path(folder)
            subprocess.run([
                "bash", "-ec", 'source "$1"; install_storage_dropins "$2" /mnt/sandboxes '
                '/var/lib/paperplanes/server "$3"', "bash", source, unit_dir, uuid,
            ], check=True)
            dropin = (unit_dir / "paperplanes-server.service.d/storage.conf").read_text()
            self.assertIn("RequiresMountsFor=/var/lib/paperplanes\n", dropin)
            self.assertIn("StartLimitIntervalSec=0\n", dropin)
            self.assertIn("TimeoutStartSec=35s\n", dropin)
            self.assertIn("RestartSec=5s\n", dropin)
            self.assertIn(f"ExecStartPre=+/usr/local/sbin/paperplanes-state-mount "
                          f"/var/lib/paperplanes/server {uuid}\n", dropin)
            self.assertIn(f"Environment=PP_STATE_MOUNT_UUID={uuid}\n", dropin)

    def test_mount_job_requires_the_strict_offline_check(self):
        source = Path(__file__).with_name("install.sh").resolve()
        uuid = "01234567-0123-0123-0123-0123456789ab"
        with tempfile.TemporaryDirectory() as folder:
            unit_dir = Path(folder)
            subprocess.run([
                "bash", "-ec", 'source "$1"; install_state_mount_check "$2" /var/lib/paperplanes/server "$3"',
                "bash", source, unit_dir, uuid,
            ], check=True)
            dropin = (unit_dir / "var-lib-paperplanes-server.mount.d/paperplanes-state-fsck.conf").read_text()
            instance = r"paperplanes-state-fsck@dev-disk-by\x2duuid-" + uuid.replace("-", r"\x2d") + ".service"
            self.assertEqual(dropin, f"[Unit]\nRequires={instance}\nAfter={instance}\n")

    def test_recovery_checks_exact_device_and_mount_options(self):
        helper = Path(__file__).with_name("state-mount.sh").resolve()
        script = ('source "$1"; state=/var/lib/paperplanes/server; uuid=test; device_id=253:0; '
                  'verify_mount "$2"; writable_mount')
        cases = {"253:0 ext4 / rw,relatime": True, "253:1 ext4 / rw": False,
                 "253:0 ext4 /dir rw": False, "253:0 xfs / rw": False,
                 "253:0 ext4 / ro,relatime": False, "253:0 ext4 / rw,emergency_ro": False,
                 "253:0 ext4 / rw\n253:1 ext4 / rw": False}
        for record, expected in cases.items():
            with self.subTest(record=record):
                result = subprocess.run(["bash", "-ec", script, "bash", helper, record],
                                        capture_output=True)
                self.assertEqual(result.returncode == 0, expected)

    def test_offline_check_only_accepts_clean_or_corrected_ext4(self):
        helper = Path(__file__).with_name("state-mount.sh").resolve()
        script = ('source "$1"; fsck_status="$2"; '
                  'has_ext4_uuid() { return 0; }; e2fsck() { return "$fsck_status"; }; '
                  'check_filesystem /dev/disk/by-uuid/01234567-0123-0123-0123-0123456789ab')
        for status in (0, 1, 2, 4, 8):
            with self.subTest(status=status):
                result = subprocess.run(["bash", "-ec", script, "bash", helper, str(status)],
                                        capture_output=True)
                self.assertEqual(result.returncode == 0, status in (0, 1))
