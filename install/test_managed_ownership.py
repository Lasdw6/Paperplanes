import importlib.util
import os
from pathlib import Path
import tempfile
import unittest


SCRIPT = Path(__file__).with_name("managed-ownership.py")
SPEC = importlib.util.spec_from_file_location("managed_ownership", SCRIPT)
MANAGED = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MANAGED)


class ManagedOwnershipTest(unittest.TestCase):
    def setUp(self):
        private = tempfile.TemporaryDirectory(dir=Path.home())
        self.addCleanup(private.cleanup)
        self.directory = Path(private.name)
        self.ledger_file = self.directory / "ledger.json"
        self.staged = self.directory / "staged"
        self.installed = self.directory / "installed"
        self.staged.write_text("original")
        self.ledger = MANAGED.Ledger(self.ledger_file)

    def test_publication_never_overwrites_an_existing_unowned_file(self):
        self.installed.write_text("customer")
        with self.assertRaises(ValueError):
            self.ledger.publish(self.staged, self.installed)
        self.assertEqual(self.installed.read_text(), "customer")
        self.assertFalse(self.ledger_file.exists())

    def test_matching_staged_retry_recovers_durable_intent(self):
        self.ledger.publish(self.staged, self.installed)
        self.ledger.files[str(self.installed)]["state"] = "publishing"
        self.ledger.save()
        retry = self.directory / "retry"
        retry.write_text("original")
        resumed = MANAGED.Ledger(self.ledger_file)
        resumed.publish(retry, self.installed)
        self.assertEqual(resumed.files[str(self.installed)]["state"], "owned")
        self.assertEqual(self.staged.stat().st_ino, self.installed.stat().st_ino)

    def test_changed_retry_never_overwrites_the_original(self):
        self.ledger.publish(self.staged, self.installed)
        self.ledger.files[str(self.installed)]["state"] = "publishing"
        self.ledger.save()
        retry = self.directory / "retry"
        retry.write_text("other")
        with self.assertRaises(ValueError):
            MANAGED.Ledger(self.ledger_file).publish(retry, self.installed)
        self.assertEqual(self.installed.read_text(), "original")

    def test_wrong_footprint_preserves_everything(self):
        self.ledger.publish(self.staged, self.installed)
        with self.assertRaises(ValueError):
            self.ledger.remove("0" * 64)
        self.assertEqual(self.installed.read_text(), "original")

    def test_removal_preserves_customer_changes(self):
        self.ledger.publish(self.staged, self.installed)
        footprint = self.ledger.footprint()
        self.installed.write_text("customer edit")
        self.assertEqual(self.ledger.remove(footprint), [str(self.installed)])
        self.assertEqual(self.installed.read_text(), "customer edit")

    def test_remove_owned_link_without_touching_its_target(self):
        link = self.directory / "staged-link"
        os.symlink(self.staged, link)
        self.ledger.publish(link, self.installed)
        footprint = self.ledger.footprint()
        for _ in range(2):
            self.assertEqual(MANAGED.Ledger(self.ledger_file).remove(footprint), [])
        self.assertFalse(self.installed.is_symlink())
        self.assertEqual(self.staged.read_text(), "original")

    def test_removal_can_continue_after_its_folder_is_gone(self):
        folder = self.directory / "folder"
        folder.mkdir()
        self.ledger.publish(self.staged, folder / "installed")
        footprint = self.ledger.footprint()
        self.assertEqual(self.ledger.remove(footprint), [])
        folder.rmdir()
        self.assertEqual(MANAGED.Ledger(self.ledger_file).remove(footprint), [])

    def test_identical_replacement_is_preserved(self):
        self.ledger.publish(self.staged, self.installed)
        footprint = self.ledger.footprint()
        replacement = self.directory / "replacement"
        replacement.write_text("original")
        os.replace(replacement, self.installed)
        self.assertEqual(self.ledger.remove(footprint), [str(self.installed)])

    def test_interrupted_publication_does_not_allow_different_bytes(self):
        self.ledger.files[str(self.installed)] = {
            "state": "publishing",
            "postimage": MANAGED.postimage(self.staged),
        }
        self.ledger.save()
        retry = self.directory / "retry"
        retry.write_text("different")
        with self.assertRaises(ValueError):
            MANAGED.Ledger(self.ledger_file).publish(retry, self.installed)
        self.assertFalse(self.installed.exists())


    def test_release_allows_replacement_but_keeps_a_changed_file(self):
        staged = self.staged
        installed = self.installed
        staged.write_text("open")
        self.ledger.publish(staged, installed)
        self.ledger.release(installed)
        self.assertFalse(installed.exists())
        staged.unlink()
        staged.write_text("closed")
        self.ledger.publish(staged, installed)
        self.assertEqual(installed.read_text(), "closed")
        installed.write_text("customer edit")
        with self.assertRaisesRegex(ValueError, "changed"):
            self.ledger.release(installed)
        self.assertEqual(installed.read_text(), "customer edit")


if __name__ == "__main__":
    unittest.main()
