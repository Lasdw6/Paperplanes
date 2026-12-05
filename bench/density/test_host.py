from contextlib import closing
from pathlib import Path
import sqlite3
from tempfile import TemporaryDirectory
import unittest

from host import MIB, configured_launch_budget, drive_launch_credit, ensure_empty


class LaunchCreditTest(unittest.TestCase):
    def test_drive_capacity_distinguishes_a_grant_from_the_base_bucket(self):
        bandwidth = {"size": 3072 * MIB, "refill_time": 49152}
        config = {"drives": [{"drive_id": "rootfs", "is_read_only": True},
                             {"drive_id": "upper", "is_read_only": False,
                              "rate_limiter": {"bandwidth": bandwidth}}]}
        self.assertEqual(drive_launch_credit(config)["grant_mib"], 3072)
        bandwidth.update(size=4 * MIB, refill_time=128)
        observation = drive_launch_credit(config)
        self.assertIsNone(observation["grant_mib"])
        self.assertEqual(observation["grant_upper_bound_mib"], 4)
        self.assertIsNone(drive_launch_credit({"drives": []}))

    def test_node_budget_uses_effective_flags_before_environment_defaults(self):
        node = {"flags": {"--disk-active-sandboxes": "5"},
                "disk_env": {"PP_NODE_DISK_ACTIVE_SANDBOXES": "4"}}
        self.assertEqual(configured_launch_budget(node), {
            "capacity_mib": 15360, "refill_mib_per_second": 100,
            "default_sandbox_grant_mib": 3072,
        })


class DrainCheckTest(unittest.TestCase):
    def test_only_undeleted_customer_sandboxes_block_preparation(self):
        with TemporaryDirectory() as directory:
            database = Path(directory) / "runtime.sqlite3"
            with closing(sqlite3.connect(database)) as conn, conn:
                conn.execute("CREATE TABLE sandboxes (state TEXT, deleted INTEGER)")
                conn.execute("INSERT INTO sandboxes VALUES ('running', 1)")
            ensure_empty(database)

            for state in ("running", "paused"):
                with self.subTest(state=state):
                    with closing(sqlite3.connect(database)) as conn, conn:
                        conn.execute("INSERT INTO sandboxes VALUES (?, 0)", (state,))
                    with self.assertRaisesRegex(RuntimeError, "Drain this dedicated runtime host"):
                        ensure_empty(database)
                    with closing(sqlite3.connect(database)) as conn, conn:
                        conn.execute("UPDATE sandboxes SET deleted = 1")
