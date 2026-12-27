import json
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch
from uuid import uuid4

from upgrade_node import NODE_PROTOCOL_VERSION, node_call, survivors


class UpgradeNodeTests(unittest.TestCase):
    def test_documented_drain_install_passes_only_the_documented_arguments(self):
        root = Path(__file__).resolve().parents[1]
        docs = (root / "docs/install.md").read_text()
        upgrade = docs.split("## Upgrade a standalone runtime\n", 1)[1]
        self.assertIn("sudo systemctl stop paperplanes-server paperplanes-node.socket paperplanes-node\n", upgrade)
        block = upgrade.split("Run this command for either path.\n\n~~~bash\n", 1)[1].split("\n~~~", 1)[0]
        command = 'sudo() { printf "%s\\n" "$@"; }\n' + block
        result = subprocess.run(["bash", "-eu", "-c", command], check=True, capture_output=True, text=True,
                                env={**os.environ, "checksums_sha256": "d" * 64})
        args = result.stdout.splitlines()
        self.assertEqual(args[:3], ["bash", "install/install.sh", "--release"])
        self.assertRegex(args[3], r"^v[0-9]+\.[0-9]+\.[0-9]+(?:-[a-zA-Z0-9.-]+)?$")
        self.assertEqual(args[4:], ["--release-checksums-sha256", "d" * 64])

    @unittest.skipUnless(shutil.which("jq"), "the documented fixture uses jq")
    def test_documented_metal_run_builds_config_and_passes_fixture_arguments(self):
        root = Path(__file__).resolve().parents[1]
        docs = (root / "bench/reliability/README.md").read_text()
        commands = "ARTIFACTS=" + docs.split("\nARTIFACTS=", 1)[1].split("\n~~~", 1)[0]
        with tempfile.TemporaryDirectory() as folder:
            work = Path(folder)
            (work / "install").mkdir()
            (work / "install/install.sh").write_text("# fixture")
            (work / "SHA256SUMS").write_text("fixture digests")
            commands = commands.replace("/srv/paperplanes-candidate", str(work), 1)
            result = subprocess.run(
                ["bash", "-euo", "pipefail", "-c", 'sudo() { printf "%s\\n" "$@"; }\n' + commands],
                cwd=work, check=True, text=True, capture_output=True,
                env={**os.environ, "NEXT_RELEASE": "v2.0.0"},
            )
            self.assertEqual(json.loads((work / "upgrade-config.json").read_text())["release"], "v2.0.0")
            self.assertEqual(result.stdout.splitlines(), [
                "--preserve-env=PP_BENCH_OPERATE_TOKEN,PP_BENCH_ADMIN_TOKEN", "python3", "-B",
                "bench/reliability/upgrade-under-load.py", "--config", "upgrade-config.json", "--sandboxes", "16",
                "--out", "upgrade-evidence.json", "--approve-delete-created",
            ])

    def test_installers_parse(self):
        directory = Path(__file__).parent
        for script in ["install.sh", "live_upgrade_helpers.sh"]:
            subprocess.run(["bash", "-n", directory / script], check=True)
        subprocess.run(["bash", directory / "install.sh", "--help"], check=True, capture_output=True)

    def test_http_response_envelope(self):
        with patch("upgrade_node.socket.socket") as socket, patch("upgrade_node.http.client.HTTPResponse") as http, \
                patch("upgrade_node.json.load") as load, patch.object(Path, "read_text", return_value="token"):
            sock = socket.return_value.__enter__.return_value
            sock.getsockopt.return_value = bytes(12)
            response = http.return_value.__enter__.return_value
            response.status = 200
            payload = {"machines": [str(uuid4())], "untracked_jails": []}
            load.return_value = {
                "node_protocol_version": NODE_PROTOCOL_VERSION,
                "message": {"result": "inventory", "value": payload},
            }
            self.assertEqual(node_call("inventory", Path("unused")), payload)
            del load.return_value["message"]["result"]
            with self.assertRaises(KeyError):
                node_call("inventory", Path("unused"))

    def test_warm_adopted_sandbox_identity(self):
        logical, physical, internal = (str(uuid4()) for _ in range(3))
        inventory = {"machines": [logical], "untracked_jails": []}
        diagnostics = {"instances": [
            {"sandbox_id": logical, "instance_id": physical, "internal": False},
            {"sandbox_id": internal, "instance_id": internal, "internal": True},
        ]}
        self.assertEqual(survivors(inventory, diagnostics), {logical: physical})
        for invalid in [
            {"machines": []}, {"machines": [logical, logical]}, {"machines": [str(uuid4())]},
            {"machines": [{"id": logical}]}, {"machines": [logical], "untracked_jails": [physical]},
        ]:
            with self.subTest(invalid=invalid), self.assertRaises((KeyError, ValueError)):
                survivors({**inventory, **invalid}, diagnostics)
        diagnostics["instances"][1]["instance_id"] = physical
        with self.assertRaises(ValueError):
            survivors(inventory, diagnostics)

    def test_post_handoff_inventory_can_be_empty_without_accepting_unknown_vms(self):
        inventory = {"machines": [], "untracked_jails": []}
        self.assertEqual(survivors(inventory, {"instances": []}, allow_empty=True), {})
        with self.assertRaises(ValueError):
            survivors(inventory, {"instances": []})
        with self.assertRaises(ValueError):
            survivors({**inventory, "untracked_jails": [str(uuid4())]}, {"instances": []},
                      allow_empty=True)
