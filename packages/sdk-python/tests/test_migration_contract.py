"""Checks for the published migration contract used by the Python SDK."""

import json
import unittest
from pathlib import Path


class MigrationContractTests(unittest.TestCase):
    def test_fixture_matches_default_runtime_concurrency(self):
        root = Path(__file__).resolve().parents[3]
        fixture = root / "contracts" / "sdk-migration" / "v1" / "compatibility.json"
        constraints = json.loads(fixture.read_text(encoding="utf-8"))["runtime_constraints"]
        self.assertEqual(constraints["max_concurrent_guest_operations_per_sandbox"], 4)
