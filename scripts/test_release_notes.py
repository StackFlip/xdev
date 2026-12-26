"""Tests for release_notes.py. They use temporary Git repositories and no network."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().with_name("release_notes.py")
SECTION = "### Breaking changes\n\n- Old flag is gone. Use `--new`.\n\n### Fixed\n\n- A crash.\n"


class ReleaseNotesTest(unittest.TestCase):
    def setUp(self) -> None:
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        (self.root / "tool").mkdir()
        shutil.copy(SCRIPT, self.root / "tool" / SCRIPT.name)
        self.env = {
            "PATH": os.environ["PATH"],
            "HOME": temp.name,
            "GIT_CONFIG_NOSYSTEM": "1",
            "GITHUB_REPOSITORY": "Example/tool",
            **{f"GIT_{role}_{key}": "test" for role in ("AUTHOR", "COMMITTER") for key in ("NAME", "EMAIL")},
        }
        self.git("init", "--quiet", "--initial-branch=main")
        self.commit("First release")
        self.git("tag", "v0.1.0")

    def git(self, *args: str) -> None:
        subprocess.run(["git", *args], cwd=self.root, env=self.env, check=True, capture_output=True)

    def commit(self, subject: str, path: str = "code.txt") -> None:
        with (self.root / path).open("a", encoding="utf-8") as file:
            file.write(subject + "\n")
        self.git("add", path)
        self.git("commit", "--quiet", "-m", subject)

    def notes(self, changelog: str, *args: str) -> subprocess.CompletedProcess[str]:
        (self.root / "CHANGELOG.md").write_text(changelog, encoding="utf-8")
        command = [sys.executable, "-B", str(self.root / "tool" / SCRIPT.name), *args]
        return subprocess.run(command, cwd=self.root, env=self.env, capture_output=True, text=True, check=False)

    def assert_refused(self, changelog: str, message: str, *args: str) -> None:
        result = self.notes(changelog, *args)
        self.assertEqual((result.returncode, result.stdout), (1, ""))
        self.assertIn(message, result.stderr)

    def test_section_comes_first_and_commits_are_folded(self) -> None:
        self.commit("Add a thing")
        self.commit("Plan another thing", "TODO.md")
        result = self.notes(f"# Changelog\n\n## 0.2.0-preview.1\n\n{SECTION}\n## 0.1.0\n\n- Old.\n", "v0.2.0-preview.1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(result.stdout.startswith("### Breaking changes\n\n- Old flag is gone."))
        self.assertRegex(result.stdout, r"<summary>1 commit since v0\.1\.0</summary>\n\n- [0-9a-f]{7,} Add a thing\n")
        self.assertIn("https://github.com/Example/tool/compare/v0.1.0...v0.2.0-preview.1", result.stdout)
        self.assertNotIn("Old.", result.stdout)
        self.assertNotIn("Plan another thing", result.stdout)

    def test_commit_subjects_are_shown_literally(self) -> None:
        self.commit("Import <Expo/Swift.h> for @someone in __init__")
        result = self.notes(f"## 0.2.0\n\n{SECTION}", "0.2.0")
        self.assertIn(r"Import &lt;Expo/Swift.h&gt; for @<!-- -->someone in \_\_init\_\_", result.stdout)

    def test_previous_release(self) -> None:
        self.commit("Preview work")
        self.git("tag", "v0.2.0-preview.1")
        self.git("tag", "image-7")
        self.commit("Final work")
        self.git("tag", "v0.2.0")
        changelog = f"## 0.2.0\n\n{SECTION}\n## 0.2.0-preview.2\n\n{SECTION}"
        self.assertIn("2 commits since v0.1.0<", self.notes(changelog, "0.2.0").stdout)
        self.assertIn("1 commit since v0.2.0-preview.1<", self.notes(changelog, "0.2.0-preview.2").stdout)

    def test_a_release_without_a_section_is_refused(self) -> None:
        self.commit("Work")
        self.assert_refused(f"## 0.1.0\n\n{SECTION}", "no section '## 0.2.0'", "0.2.0")

    def test_unclear_changelogs_are_refused(self) -> None:
        self.assert_refused("## 0.2.0\n\n## 0.1.0\n\n- Old.\n", "is empty")
        self.assert_refused(f"## 0.2.0\n\n{SECTION}\n## 0.2.0\n\n{SECTION}", "two sections")
        self.assert_refused("## 0.2.0\n\n### Fixed\n\n- A.\n\n### Added\n\n- B.\n", "in this order")
        self.assert_refused("## 0.2.0\n\n### Misc\n\n- A.\n", "in this order")
        self.assert_refused("## 0.2.0\n\n### Added\n\n### Fixed\n\n- A.\n", "without entries")
        self.assert_refused("## 0.2.0\n\n### Added\n\n- A long entry\n  that wraps.\n", "on one line")
        self.assert_refused("## 0.2.0\n\n### Added\n\n- One \N{EM DASH} two.\n", "without em dashes")

    def test_code_blocks_keep_their_lines(self) -> None:
        changelog = "## 0.2.0\n\n### Added\n\n- Run:\n\n  ```sh\n  one\n  two\n  ```\n- Next.\n"
        result = self.notes(changelog)
        self.assertEqual((result.returncode, result.stderr), (0, ""))


if __name__ == "__main__":
    unittest.main()
