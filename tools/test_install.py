#!/usr/bin/env python3
"""Isolated installer tests; curl boundary serves release fixtures, never the network."""
import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
import unittest

INSTALLER = Path(__file__).resolve().parents[1] / "install.sh"


class InstallerTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.bin = self.root / "commands"
        self.bin.mkdir()
        self.destination = self.root / "install with spaces"
        self.destination.mkdir()
        self.existing = self.destination / "takeoff"
        self.existing.write_text("previous installation")
        self.asset = "takeoff-v1.2.3-linux-amd64.tar.gz"
        self.package()
        (self.root / "release.json").write_text(json.dumps({"tag_name": "v1.2.3", "draft": False, "prerelease": False}))
        curl = self.bin / "curl"
        curl.write_text('''#!/usr/bin/env python3
import os, pathlib, shutil, sys
root = pathlib.Path(os.environ["INSTALL_FIXTURE"])
args = sys.argv[1:]
url = args[-1]
with (root / "requests").open("a") as log:
    log.write(url + "\\n")
name = "release.json" if url.endswith("/releases/latest") else url.rsplit("/", 1)[1]
source = root / name
if not source.is_file():
    sys.exit(22)
shutil.copyfile(source, args[args.index("--output") + 1])
''')
        curl.chmod(0o755)
        self.env = {**os.environ, "PATH": f"{self.bin}:{os.environ['PATH']}", "INSTALL_FIXTURE": str(self.root)}

    def package(self, name="takeoff", kind=tarfile.REGTYPE):
        with tarfile.open(self.root / self.asset, "w:gz") as archive:
            member = tarfile.TarInfo(name)
            member.type = kind
            member.linkname = "/tmp/not-a-client"
            member.mode = 0o755
            data = b"#!/bin/sh\nprintf 'fixture-client\\n'\n"
            member.size = len(data) if kind == tarfile.REGTYPE else 0
            archive.addfile(member, io.BytesIO(data) if member.size else None)
        digest = hashlib.sha256((self.root / self.asset).read_bytes()).hexdigest()
        (self.root / "SHA256SUMS").write_text(f"{digest}  {self.asset}\n{'0' * 64}  takeoffd-v1.2.3-linux-amd64.tar.gz\n")

    def run_installer(self, *args):
        # Exercise curl | bash semantics: the installer itself arrives over stdin.
        return subprocess.run(["bash", "-s", "--", "--install-dir", str(self.destination), *args], input=INSTALLER.read_text(), env=self.env, text=True, capture_output=True, timeout=15)

    def assert_preserved(self, result):
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.existing.read_text(), "previous installation")
        self.assertEqual(list(self.destination.iterdir()), [self.existing])

    def test_latest_and_pinned_install_execute_client(self):
        for args in [(), ("--version", "v1.2.3")]:
            with self.subTest(args=args):
                (self.root / "requests").unlink(missing_ok=True)
                result = self.run_installer(*args)
                self.assertEqual(result.returncode, 0, result.stderr)
                output = subprocess.check_output([str(self.existing)], text=True)
                self.assertEqual(output, "fixture-client\n")
                self.assertEqual(self.existing.stat().st_mode & 0o777, 0o755)
                requests = (self.root / "requests").read_text().splitlines()
                self.assertEqual(len(requests), 2 if args else 3)
                self.assertTrue(all(url.startswith("https://src.r2ware.dev/") for url in requests))
                self.assertIn(f"/releases/download/v1.2.3/{self.asset}", requests[-1])

    def test_corrupt_archive_preserves_existing_installation(self):
        with (self.root / self.asset).open("ab") as archive:
            archive.write(b"tampered")
        result = self.run_installer()
        self.assert_preserved(result)
        self.assertIn("checksum mismatch", result.stderr)

    def test_unsafe_archives_preserve_existing_installation(self):
        for name, kind in [("../takeoff", tarfile.REGTYPE), ("takeoff", tarfile.SYMTYPE), ("takeoffd", tarfile.REGTYPE)]:
            with self.subTest(name=name, kind=kind):
                self.package(name, kind)
                self.assert_preserved(self.run_installer())

    def test_missing_or_ambiguous_checksum_preserves_installation(self):
        sums = self.root / "SHA256SUMS"
        original = sums.read_text()
        for text in ["", original + original]:
            sums.write_text(text)
            self.assert_preserved(self.run_installer())

    def test_download_failure_preserves_installation(self):
        (self.root / self.asset).unlink()
        self.assert_preserved(self.run_installer())

    def test_invalid_version_or_latest_metadata_preserves_installation(self):
        for version in ["../escape", "v1/../../escape", "1.2.3"]:
            self.assert_preserved(self.run_installer("--version", version))
        for metadata in [{"tag_name": "../escape"}, {"tag_name": "v1.2.3", "draft": True}, []]:
            (self.root / "release.json").write_text(json.dumps(metadata))
            self.assert_preserved(self.run_installer())


if __name__ == "__main__":
    unittest.main()
