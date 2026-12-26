"""Offline corpus checkout tests using a temporary file:// remote."""

import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from corpus_checkout import ensure_swept_checkout, git


class CheckoutTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.enterContext(patch.dict(os.environ, {
            "PATH": os.environ["PATH"],
            "HOME": str(self.root),
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_ALLOW_PROTOCOL": "file",
        }, clear=True))
        self.source = self.root / "source"
        self.source.mkdir()
        self.sweep = self.root / "sweep"
        self.source_git("init", "--quiet")
        self.source_git("config", "user.name", "Fixture")
        self.source_git("config", "user.email", "fixture@example.invalid")
        self.source_git("config", "uploadpack.allowFilter", "true")
        for name in ["mobile", "other"]:
            directory = self.source / name
            directory.mkdir()
            (directory / "file").write_text("pinned")
        self.pin = self.commit("pinned")
        (self.source / "mobile/file").write_text("latest")
        self.latest = self.commit("latest")
        self.app = {"id": "C01", "repository": self.source.as_uri(), "commit": self.pin}

    def source_git(self, *args):
        return git(self.source, 10, *args)

    def commit(self, message):
        self.source_git("add", ".")
        self.source_git("commit", "-qm", message)
        return self.source_git("rev-parse", "HEAD")

    def checkout(self, pinned=True):
        return ensure_swept_checkout(self.app, self.sweep, 10, pinned)

    def test_fetches_only_pin_and_reuses_it_offline(self):
        repo, project, head = self.checkout()
        self.assertEqual(head, self.pin)
        self.assertEqual((project / "mobile/file").read_text(), "pinned")
        self.assertEqual(git(repo, 10, "rev-list", "--all"), self.pin)
        self.source.rename(self.root / "offline")
        self.assertEqual(self.checkout(), (repo, project, head))

    def test_sparse_pin(self):
        self.app["subdir"] = "mobile"
        repo, project, head = self.checkout()
        self.assertEqual(head, self.pin)
        self.assertEqual((project / "file").read_text(), "pinned")
        self.assertFalse((repo / "other").exists())

    def test_can_pin_an_existing_unpinned_sweep(self):
        self.app["subdir"] = "mobile"
        repo, project, head = self.checkout(False)
        self.assertEqual(head, self.latest)
        self.assertEqual((project / "file").read_text(), "latest")
        self.assertFalse((repo / "other").exists())
        self.assertEqual(self.checkout(), (repo, project, self.pin))
        self.assertEqual((project / "file").read_text(), "pinned")

    def test_pin_change_preserves_local_edits(self):
        repo, project, _ = self.checkout(False)
        edited = project / "mobile/file"
        edited.write_text("local edit")
        with self.assertRaisesRegex(RuntimeError, "modified checkout"):
            self.checkout()
        self.assertEqual(git(repo, 10, "rev-parse", "HEAD"), self.latest)
        self.assertEqual(edited.read_text(), "local edit")

    def test_unavailable_pin_does_not_publish_a_checkout_or_fall_back_to_head(self):
        self.app["commit"] = "a" * 40
        with self.assertRaises(RuntimeError):
            self.checkout()
        self.assertFalse((self.sweep / "repos/C01").exists())
        repo, _, head = self.checkout(False)
        self.assertEqual(head, self.latest)
        with self.assertRaises(RuntimeError):
            self.checkout()
        self.assertEqual(git(repo, 10, "rev-parse", "HEAD"), self.latest)


if __name__ == "__main__":
    unittest.main()
