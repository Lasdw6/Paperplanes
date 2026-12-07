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
