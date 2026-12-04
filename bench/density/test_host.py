from contextlib import closing
from pathlib import Path
import sqlite3
from tempfile import TemporaryDirectory
import unittest

from host import ensure_empty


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
