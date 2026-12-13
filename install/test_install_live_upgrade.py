import subprocess
import unittest
from pathlib import Path
from unittest.mock import patch
from uuid import uuid4

from upgrade_node import NODE_PROTOCOL_VERSION, node_call, survivors


class UpgradeNodeTests(unittest.TestCase):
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
