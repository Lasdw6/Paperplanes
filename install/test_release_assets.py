import hashlib
import os
from pathlib import Path
import subprocess
import shutil
import tarfile
import tempfile
import unittest


@unittest.skipUnless(os.name == "posix", "release publisher uses Bash on Linux")
class ReleaseAssetsTest(unittest.TestCase):
    def check(self, swapped):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            draft = root / "draft"
            draft.mkdir()
            artifact = b"attested executable"
            (draft / "paperplanes").write_bytes(b"replacement executable" if swapped else artifact)
            (draft / "SHA256SUMS").write_text(hashlib.sha256(artifact).hexdigest() + "  paperplanes\n")
            gh = root / "gh"
            gh.write_text('''#!/bin/bash
set -eu
case "$1 $2" in
  'release download') cp "$DRAFT"/* "${@: -1}/" ;;
  'attestation verify') printf '%s\\n' "$(basename "$3")" >> "$VERIFIED" ;;
  *) exit 2 ;;
esac
''')
            gh.chmod(0o755)
            commit = "1" * 40
            verified = root / "verified"
            shutil.copytree(draft, root / "download")
            return subprocess.run(["bash", str(Path(__file__).with_name("verify-release-assets.sh")),
                                   str(root / "download"), "test/runtime", "v1.0.0", commit, "-", "paperplanes"],
                                  env={**os.environ, "PATH": str(root) + ":" + os.environ["PATH"],
                                       "DRAFT": str(draft), "VERIFIED": str(verified)},
                                  capture_output=True, text=True), verified.read_text().splitlines() if verified.exists() else []

    def test_attests_all_expected_downloaded_assets(self):
        result, verified = self.check(False)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertCountEqual(verified, ["SHA256SUMS", "paperplanes"])

    def test_refuses_a_replaced_binary_with_the_original_manifest(self):
        result, _ = self.check(True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("FAILED", result.stdout)


@unittest.skipUnless(os.name == "posix", "release files are built on Linux")
class DatacenterSourceTest(unittest.TestCase):
    FILES = ("install/install.sh", "install/datacenter-guard.sh", "install/datacenter-hosted.sh", "images/manifest.json")

    def build(self, root, files):
        repository, output = root / "repository", root / "output"
        output.mkdir()
        git = ["git", "-C", str(repository), "-c", "user.name=test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"]
        for name in files:
            (repository / name).parent.mkdir(parents=True, exist_ok=True)
            (repository / name).write_text(name)
        for command in (["init", "-q"], ["add", "-A"], ["commit", "-q", "-m", "release"]):
            subprocess.run(git + command, check=True)
        (repository / "not-in-the-commit").write_text("left out")
        script = Path(__file__).with_name("build-datacenter-source.sh")
        result = subprocess.run(["bash", str(script), "HEAD", str(output)], cwd=repository, capture_output=True, text=True)
        return result, output / "paperplanes-datacenter-source.tar.gz"

    def test_holds_only_the_commit_without_a_top_folder(self):
        with tempfile.TemporaryDirectory() as temporary:
            result, archive = self.build(Path(temporary), self.FILES)
            self.assertEqual(result.returncode, 0, result.stderr)
            with tarfile.open(archive) as source:
                self.assertCountEqual([entry.name for entry in source if entry.isfile()], self.FILES)

    def test_refuses_a_commit_without_a_file_that_setup_needs(self):
        for missing in self.FILES:
            with self.subTest(missing=missing), tempfile.TemporaryDirectory() as temporary:
                result, _ = self.build(Path(temporary), [name for name in self.FILES if name != missing])
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(missing, result.stderr)
