import hashlib
import json
from pathlib import Path
import tempfile
import unittest

import generate as fixture


class FixtureTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.base = Path(self.temp.name)
        self.root = self.base / "public"
        self.expected = self.base / "expected.json"

    def generate(self, revision="A"):
        return fixture.generate(self.root, revision, self.expected)

    def test_boundaries_digests_aliases_and_public_inventory(self):
        actual = self.generate()
        for path, label, size in (
            ("assets/boundaries/site-exact-16m.bin", b"takeoff-site-boundary\n", 16777216),
            ("assets/cdn/exact-16m.bin", b"takeoff-cdn-boundary\n", 16777216),
            ("assets/cdn/multipart.bin", b"takeoff-multipart-A\n", 16777217),
        ):
            expected = hashlib.sha256((label * (size // len(label) + 1))[:size]).hexdigest()
            self.assertEqual(actual[path]["size"], size)
            self.assertEqual(actual[path]["sha256"], expected)
        self.assertNotEqual(actual["assets/boundaries/site-exact-16m.bin"]["sha256"], actual["assets/cdn/exact-16m.bin"]["sha256"])
        self.assertEqual(actual["assets/site/duplicate-a.txt"], actual["assets/site/duplicate-b.txt"])
        for alias in ("assets/cdn/aliases/small.bin", "assets/cdn/renamed-small.bin"):
            self.assertEqual(actual["assets/cdn/small.bin"], actual[alias])
        self.assertEqual(actual["assets/site/empty.txt"]["size"], 0)
        self.assertEqual(len(actual), 24)
        self.assertEqual(set(fixture.scan(self.root)), set(actual))
        self.assertFalse(any(p.startswith(".") or p.endswith((".py", ".toml")) for p in actual))
        self.assertEqual(json.loads(self.expected.read_text())["files"], actual)

    def test_revision_transitions_are_deterministic_and_rename_reuses_bytes(self):
        first = self.generate()
        changed = self.generate("B")
        self.assertEqual(set(changed) - set(first), {"new.html"})
        self.assertEqual(set(first) - set(changed), {"obsolete.html"})
        differences = {p for p in first.keys() & changed.keys() if first[p] != changed[p]}
        self.assertEqual(differences, {"index.html", "assets/site/data.json", "downloads.html", "assets/cdn/small.bin", "assets/cdn/aliases/small.bin", "assets/cdn/renamed-small.bin", "assets/cdn/multipart.bin"})
        renamed = self.generate("rename")
        self.assertNotIn("assets/site/duplicate-b.txt", renamed)
        self.assertEqual(renamed["assets/site/duplicate-renamed.txt"], first["assets/site/duplicate-b.txt"])
        self.assertEqual(first, self.generate("A"))
        self.assertEqual(first, self.generate("A"))

    def test_refuses_edits_unowned_entries_and_special_files_without_changes(self):
        self.generate()
        sentinel = self.root / "index.html"
        sentinel.write_text("user edit")
        with self.assertRaises(ValueError):
            self.generate("B")
        self.assertEqual(sentinel.read_text(), "user edit")
        sentinel.write_bytes(fixture.contents("A")["index.html"])
        for name in ("private-token.txt", "unexpected-directory"):
            entry = self.root / name
            entry.mkdir() if "directory" in name else entry.write_text("keep")
            with self.assertRaises(ValueError):
                self.generate()
            self.assertTrue(entry.exists())
            entry.rmdir() if entry.is_dir() else entry.unlink()
        import os
        fifo = self.root / "pipe"
        os.mkfifo(fifo)
        with self.assertRaises(ValueError):
            self.generate()
        self.assertTrue(fifo.exists())

    def test_rejects_root_ancestor_and_nested_symlinks_and_public_inventory(self):
        self.generate()
        linked = self.base / "linked"
        linked.symlink_to(self.root, target_is_directory=True)
        for destination in (linked, linked / "child"):
            with self.assertRaises(ValueError):
                fixture.generate(destination, "A", self.expected)
        with self.assertRaises(ValueError):
            fixture.generate(self.root, "A", self.root / "inventory.json")
        link = self.root / "assets/site/link"
        link.symlink_to(self.expected)
        with self.assertRaises(ValueError):
            self.generate()
        self.assertTrue(link.is_symlink())

    def test_clean_checkout_adoption_requires_all_small_files(self):
        expected = self.generate()
        for file in self.root.rglob("*.bin"):
            file.unlink()
        self.assertEqual(self.generate(), expected)
        (self.root / "about.html").unlink()
        with self.assertRaises(ValueError):
            self.generate()
        unowned = self.base / "empty"
        unowned.mkdir()
        with self.assertRaises(ValueError):
            fixture.generate(unowned, "A", self.expected)


if __name__ == "__main__":
    unittest.main()
