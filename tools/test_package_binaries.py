#!/usr/bin/env python3
"""Exercise package contents and rejection boundaries without a Docker stand-in."""

import gzip
import hashlib
import io
from pathlib import Path
import tarfile
import tempfile
import unittest

import package_binaries as packaging


def elf(payload=b"binary payload"):
    # A synthetic ELF64 executable header, not a pretend runnable application.
    header = bytearray(64)
    header[:7] = b"\x7fELF\x02\x01\x01"
    header[16:18] = (2).to_bytes(2, "little")
    header[18:20] = (62).to_bytes(2, "little")
    header[20:24] = (1).to_bytes(4, "little")
    header[52:54] = (64).to_bytes(2, "little")
    return bytes(header) + payload


def copy_archive(entries):
    output = io.BytesIO()
    with tarfile.open(fileobj=output, mode="w", format=tarfile.USTAR_FORMAT) as archive:
        for name, kind, mode, data in entries:
            member = tarfile.TarInfo(name)
            member.type = kind
            member.mode = mode
            member.size = len(data) if kind == tarfile.REGTYPE else 0
            if kind in (tarfile.SYMTYPE, tarfile.LNKTYPE):
                member.linkname = "takeoff"
            archive.addfile(member, io.BytesIO(data) if kind == tarfile.REGTYPE else None)
    return output.getvalue()


class PackageBinariesTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="takeoff-package-test-")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.binaries = {
            "takeoff": packaging.Binary(elf(b"client\x00\xff"), 0o755),
            "takeoffd": packaging.Binary(elf(b"daemon\x00\xfe"), 0o711),
        }

    def test_exact_assets_payload_metadata_checksums_and_determinism(self):
        first = packaging.package_binaries("v1.2.3-rc.1", self.binaries, self.root / "first")
        second = packaging.package_binaries("v1.2.3-rc.1", dict(reversed(list(self.binaries.items()))), self.root / "second")
        expected_names = {
            "takeoff-v1.2.3-rc.1-linux-amd64.tar.gz",
            "takeoffd-v1.2.3-rc.1-linux-amd64.tar.gz",
            "SHA256SUMS",
        }
        self.assertEqual({path.name for path in first.iterdir()}, expected_names)
        expected_checksums = []
        for name in ("takeoff", "takeoffd"):
            filename = f"{name}-v1.2.3-rc.1-linux-amd64.tar.gz"
            data = (first / filename).read_bytes()
            self.assertEqual(data, (second / filename).read_bytes())
            self.assertEqual(data[:4], b"\x1f\x8b\x08\x00")  # No original filename or timestamp.
            self.assertEqual(data[4:8], b"\x00" * 4)
            with tarfile.open(fileobj=io.BytesIO(gzip.decompress(data)), mode="r:") as archive:
                members = archive.getmembers()
                self.assertEqual(len(members), 1)
                member = members[0]
                self.assertEqual(member.name, name)
                self.assertTrue(member.isfile())
                self.assertEqual(member.mode, 0o755)
                self.assertEqual((member.uid, member.gid, member.mtime), (0, 0, 0))
                self.assertEqual((member.uname, member.gname), ("", ""))
                self.assertEqual(member.pax_headers, {})
                self.assertEqual(archive.extractfile(member).read(), self.binaries[name].data)
            expected_checksums.append(f"{hashlib.sha256(data).hexdigest()}  {filename}\n")
        self.assertEqual((first / "SHA256SUMS").read_bytes(), "".join(expected_checksums).encode("ascii"))
        self.assertEqual((first / "SHA256SUMS").read_bytes(), (second / "SHA256SUMS").read_bytes())

    def test_existing_output_is_not_modified_even_when_empty(self):
        for populated in (False, True):
            with self.subTest(populated=populated):
                output = self.root / str(populated)
                output.mkdir()
                if populated:
                    (output / "unrelated").write_bytes(b"do not touch")
                with self.assertRaisesRegex(RuntimeError, "must not already exist"):
                    packaging.package_binaries("v1", self.binaries, output)
                self.assertEqual({path.name for path in output.iterdir()}, {"unrelated"} if populated else set())
                if populated:
                    self.assertEqual((output / "unrelated").read_bytes(), b"do not touch")

    def test_output_rejects_files_symlinks_missing_parents_and_traversal(self):
        existing = self.root / "file"
        existing.write_bytes(b"untouched")
        dangling = self.root / "dangling"
        dangling.symlink_to(self.root / "absent")
        parent_link = self.root / "parent-link"
        parent_link.symlink_to(self.root, target_is_directory=True)
        outputs = (existing, dangling, parent_link / "child", self.root / "missing" / "child", self.root / ".." / "child")
        for output in outputs:
            with self.subTest(output=output):
                with self.assertRaises(RuntimeError):
                    packaging.package_binaries("v1", self.binaries, output)
        self.assertEqual(existing.read_bytes(), b"untouched")
        self.assertTrue(dangling.is_symlink())
        self.assertFalse((self.root / "child").exists())

    def test_unsafe_versions_are_rejected_before_creating_output(self):
        invalid = ("", "1.0", "v", "vnext", "v1/escape", "v1\\escape", "v1\n", "v1:tag", "v1+build", "v1é", "v1" + "a" * 127)
        for version in invalid:
            with self.subTest(version=version):
                with self.assertRaisesRegex(RuntimeError, "Docker-safe ASCII tag"):
                    packaging.package_binaries(version, self.binaries, self.root / "output")
                self.assertFalse((self.root / "output").exists())
        for version in ("v0", "v1.2.3-rc_1", "v1" + "a" * 126):
            with self.subTest(valid_version=version):
                packaging.validate_version(version)

    def test_exact_binary_set_is_required(self):
        for binaries in ({}, {"takeoff": self.binaries["takeoff"]}, {**self.binaries, "other": self.binaries["takeoff"]}):
            with self.subTest(names=list(binaries)):
                with self.assertRaisesRegex(RuntimeError, "exactly takeoff and takeoffd"):
                    packaging.package_binaries("v1", binaries, self.root / "output")
                self.assertFalse((self.root / "output").exists())

    def test_invalid_elf_and_wrong_architecture_are_rejected(self):
        invalid = [(b"not ELF", "complete ELF"), (elf()[:63], "complete ELF")]
        for index, value, message in (
            (0, 0, "complete ELF"),
            (4, 1, "ELF64"),
            (5, 2, "little-endian"),
            (6, 0, "version 1"),
            (7, 9, "OS ABI"),
            (16, 1, "not an ELF executable"),
            (18, 183, "not an amd64"),
            (20, 0, "unsupported ELF version"),
            (52, 32, "invalid ELF64 header size"),
        ):
            data = bytearray(elf())
            data[index] = value
            invalid.append((bytes(data), message))
        for data, message in invalid:
            with self.subTest(message=message, data=data[:24]):
                binaries = {**self.binaries, "takeoffd": packaging.Binary(data, 0o755)}
                with self.assertRaisesRegex(RuntimeError, message):
                    packaging.package_binaries("v1", binaries, self.root / "output")
                self.assertFalse((self.root / "output").exists())

    def test_non_executable_source_is_rejected(self):
        binaries = {**self.binaries, "takeoff": packaging.Binary(elf(), 0o644)}
        with self.assertRaisesRegex(RuntimeError, "not executable"):
            packaging.package_binaries("v1", binaries, self.root / "output")
        self.assertFalse((self.root / "output").exists())

    def test_docker_archive_reads_exact_bytes_without_filesystem_extraction(self):
        binary = self.binaries["takeoff"]
        data = copy_archive([("takeoff", tarfile.REGTYPE, binary.mode, binary.data)])
        self.assertEqual(packaging.read_binary(data, "takeoff"), binary)
        self.assertEqual(list(self.root.iterdir()), [])

    def test_image_metadata_requires_linux_amd64_and_immutable_id(self):
        identifier = "sha256:" + "a" * 64
        metadata = {"Os": "linux", "Architecture": "amd64", "Id": identifier}
        self.assertEqual(packaging.validate_image_metadata(metadata, "runtime:tag"), identifier)
        for os_name, architecture in (("linux", "arm64"), ("windows", "amd64"), ("darwin", "amd64"), ("linux", None)):
            with self.subTest(os=os_name, architecture=architecture):
                with self.assertRaisesRegex(RuntimeError, "must be linux/amd64"):
                    packaging.validate_image_metadata({**metadata, "Os": os_name, "Architecture": architecture}, "runtime:tag")
        for invalid in ("", "runtime:tag", "sha256:" + "a" * 63):
            with self.subTest(identifier=invalid):
                with self.assertRaisesRegex(RuntimeError, "invalid Docker image ID"):
                    packaging.validate_image_metadata({**metadata, "Id": invalid}, "runtime:tag")

    def test_docker_archive_rejects_unsafe_names_links_and_unexpected_entries(self):
        good = ("takeoff", tarfile.REGTYPE, 0o755, elf())
        # Keep the individual archives explicit: no extraction is ever attempted.
        invalid = [[], [good, good], [good, ("extra", tarfile.REGTYPE, 0o755, elf())]]
        invalid.extend([(name, tarfile.REGTYPE, 0o755, elf())] for name in ("/takeoff", "../takeoff", "dir/takeoff", "./takeoff", "takeoff/../takeoff"))
        invalid.extend([("takeoff", kind, 0o755, b"")] for kind in (tarfile.SYMTYPE, tarfile.LNKTYPE, tarfile.DIRTYPE, tarfile.FIFOTYPE))
        invalid.extend(([("takeoff", tarfile.REGTYPE, 0o644, elf())], [("takeoff", tarfile.REGTYPE, 0o755, b"not ELF")]))
        for entries in invalid:
            with self.subTest(entries=[(entry[0], entry[1]) for entry in entries]):
                with self.assertRaises(RuntimeError):
                    packaging.read_binary(copy_archive(entries), "takeoff")
        self.assertEqual(list(self.root.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
