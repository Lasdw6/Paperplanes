from pathlib import Path
import subprocess
import tempfile
import unittest


class InstallTest(unittest.TestCase):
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
