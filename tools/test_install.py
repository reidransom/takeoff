#!/usr/bin/env python3
"""Exercise piped sh installation with real archive and checksum fixtures."""

import hashlib
import io
import os
from pathlib import Path
import platform
import shutil
import subprocess
import tarfile
import tempfile
import unittest


INSTALLER = Path(__file__).resolve().parents[1] / "install.sh"
TAG = "v1.2.3"
FILENAME = "takeoff-" + TAG + "-linux-amd64.tar.gz"
PAYLOAD = b"#!/bin/sh\nexit 23\n"


def package(entries):
    result = io.BytesIO()
    with tarfile.open(fileobj=result, mode="w:gz") as archive:
        for name, kind, payload in entries:
            member = tarfile.TarInfo(name)
            member.type = kind
            member.mode = 0o755
            member.linkname = "outside"
            member.size = len(payload) if kind == tarfile.REGTYPE else 0
            archive.addfile(member, io.BytesIO(payload) if kind == tarfile.REGTYPE else None)
    return result.getvalue()


@unittest.skipUnless(platform.system() == "Linux" and platform.machine() in ("x86_64", "amd64")
                     and shutil.which("sh"), "installer supports Linux/amd64 with sh")
class InstallerTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="takeoff-installer-test-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.remote = self.root / "remote"
        self.assets = self.remote / "reidransom/takeoff/releases/download" / TAG
        self.assets.mkdir(parents=True)
        self.metadata = self.remote / "reidransom/takeoff/releases/latest"
        self.metadata.write_text("https://github.com/reidransom/takeoff/releases/tag/" + TAG)
        self.write_package(package([("takeoff", tarfile.REGTYPE, PAYLOAD)]))
        self.bin = self.root / "bin"
        self.bin.mkdir()
        # Only replace the network boundary; archives, hashes, sh and installation are real.
        curl = self.bin / "curl"
        curl.write_text('''#!/bin/sh
set -eu
output=
write_out=
url=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --output) output=$2; shift 2 ;;
        --write-out) write_out=$2; shift 2 ;;
        --proto|--proto-redir) shift 2 ;;
        https://*) url=$1; shift ;;
        *) shift ;;
    esac
done
source=$INSTALL_TEST_REMOTE/${url#https://github.com/}
[ -f "$source" ] || exit 22
if [ -n "$write_out" ]; then cat "$source"; else cp "$source" "$output"; fi
''')
        curl.chmod(0o755)
        # An isolated PATH proves that installation never invokes Python (or jq).
        for tool in ("sh", "uname", "mktemp", "tar", "gzip", "sha256sum",
                     "mkdir", "chmod", "mv", "rm", "cat", "cp"):
            (self.bin / tool).symlink_to(shutil.which(tool))
        self.home = self.root / "home"
        self.home.mkdir()
        self.work = self.root / "tmp"
        self.work.mkdir()
        self.env = dict(os.environ, HOME=str(self.home), TMPDIR=str(self.work),
                        PATH=str(self.bin),
                        INSTALL_TEST_REMOTE=str(self.remote))
        self.destination = self.home / ".local/bin/takeoff"
        self.destination.parent.mkdir(parents=True)
        self.destination.write_bytes(b"old executable")
        self.destination.chmod(0o755)

    def write_package(self, data):
        (self.assets / FILENAME).write_bytes(data)
        (self.assets / "SHA256SUMS").write_text(hashlib.sha256(data).hexdigest() + "  " + FILENAME + "\n")

    def run_installer(self, *args):
        return subprocess.run(["sh", "-s", "--", *args], input=INSTALLER.read_bytes(),
                              env=self.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=20)

    def assert_preserved(self, result):
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertEqual(self.destination.read_bytes(), b"old executable")
        self.assertEqual(self.destination.stat().st_mode & 0o777, 0o755)
        self.assertEqual(set(self.destination.parent.iterdir()), {self.destination})
        self.assertEqual(list(self.work.iterdir()), [])

    def test_latest_replaces_existing_client_and_installs_executable_permissions(self):
        result = self.run_installer()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.destination.read_bytes(), PAYLOAD)
        self.assertEqual(self.destination.stat().st_mode & 0o777, 0o755)
        self.assertEqual(subprocess.run([str(self.destination)]).returncode, 23)
        self.assertEqual(list(self.work.iterdir()), [])

    def test_pinned_version_works_without_latest_metadata_and_in_directory_with_spaces(self):
        self.metadata.unlink()
        destination = self.root / "custom directory"
        result = self.run_installer("--version", TAG, "--install-dir", str(destination))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((destination / "takeoff").read_bytes(), PAYLOAD)
        self.assertEqual(subprocess.run([str(destination / "takeoff")]).returncode, 23)
        self.assertEqual(self.destination.read_bytes(), b"old executable")

    def test_corrupted_download_preserves_installed_client(self):
        with (self.assets / FILENAME).open("ab") as archive:
            archive.write(b"corruption")
        self.assert_preserved(self.run_installer())

    def test_missing_duplicate_or_malformed_checksum_preserves_installed_client(self):
        checksum = (self.assets / "SHA256SUMS").read_text()
        for content in ("", checksum + checksum, "not-a-hash  " + FILENAME + "\n"):
            with self.subTest(content=content):
                (self.assets / "SHA256SUMS").write_text(content)
                self.assert_preserved(self.run_installer())

    def test_unsafe_or_invalid_archives_preserve_installed_client(self):
        valid = ("takeoff", tarfile.REGTYPE, PAYLOAD)
        entries = [
            [("../outside", tarfile.REGTYPE, PAYLOAD)],
            [("/takeoff", tarfile.REGTYPE, PAYLOAD)],
            [("takeoff", tarfile.SYMTYPE, b"")],
            [("takeoff", tarfile.LNKTYPE, b"")],
            [("takeoff", tarfile.DIRTYPE, b"")],
            [("takeoff", tarfile.REGTYPE, b"")],
            [valid, ("other", tarfile.REGTYPE, PAYLOAD)],
            [valid, valid],
        ]
        for members in entries:
            with self.subTest(members=members):
                self.write_package(package(members))
                self.assert_preserved(self.run_installer())
        self.write_package(b"not a gzip archive")
        self.assert_preserved(self.run_installer())
        self.assertFalse((self.root / "outside").exists())

    def test_missing_release_asset_preserves_installed_client(self):
        for filename in (FILENAME, "SHA256SUMS"):
            with self.subTest(filename=filename):
                path = self.assets / filename
                content = path.read_bytes()
                path.unlink()
                self.assert_preserved(self.run_installer())
                path.write_bytes(content)

    def test_invalid_tags_and_latest_redirects_preserve_installed_client(self):
        for tag in ("../v1", "v1/other", "v1;id", "1.2.3", "v1" + "x" * 127):
            with self.subTest(tag=tag):
                self.assert_preserved(self.run_installer("--version", tag))
        for metadata in ("", "https://github.com/reidransom/takeoff/releases/latest",
                         "https://github.com/another/repo/releases/tag/v1",
                         "https://github.com/reidransom/takeoff/releases/tag/../v1"):
            with self.subTest(metadata=metadata):
                self.metadata.write_text(metadata)
                self.assert_preserved(self.run_installer())


if __name__ == "__main__":
    unittest.main()
