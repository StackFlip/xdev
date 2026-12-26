"""Tests for release_notes.py. They use temporary Git repositories and no network."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import release_notes as notes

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

    def test_upgrade_instructions_stay_visible_and_commits_are_folded(self) -> None:
        self.commit("Add a thing")
        self.commit("Plan another thing", "TODO.md")
        result = self.notes(f"# Changelog\n\n## 0.2.0-preview.1\n\n{SECTION}\n## 0.1.0\n\n- Old.\n", "v0.2.0-preview.1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("### Breaking changes\n\n- Old flag is gone.", result.stdout.split("<details>")[0])
        self.assertRegex(result.stdout.split("<details>")[1], r"\n- [0-9a-f]{7,} Add a thing\n")
        self.assertIn("https://github.com/Example/tool/compare/v0.1.0...v0.2.0-preview.1", result.stdout)
        self.assertNotIn("Old.", result.stdout)
        self.assertNotIn("Plan another thing", result.stdout)

    def test_existing_notes_keep_migrations_visible_and_fold_long_lists(self) -> None:
        self.commit("Add snapshots")
        changelog = "## 0.2.0\n\n### Breaking changes\n\n- Upgrade first.\n\n### Added\n\n"
        result = self.notes(changelog + "".join(f"- Feature {n}.\n" for n in range(1, 10)), "0.2.0")
        summary, full = result.stdout.split("<details>")
        self.assertIn("Upgrade first.", summary)
        self.assertIn("Feature 7.", summary)
        self.assertNotIn("Feature 8.", summary)
        self.assertIn("Feature 9.", full)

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
        self.assertIn("/compare/v0.1.0...v0.2.0", self.notes(changelog, "0.2.0").stdout)
        self.assertIn("/compare/v0.2.0-preview.1...v0.2.0-preview.2", self.notes(changelog, "0.2.0-preview.2").stdout)

    def test_no_changelog_is_required(self) -> None:
        self.commit("feat(cli): Show progress (#7)")
        self.commit("fix: Retry downloads")
        self.commit("perf: Start faster")
        self.commit("chore: Update CI")
        result = self.notes("## 0.1.0\n\n- Old.", "0.2.0")
        self.assertEqual(result.returncode, 0, result.stderr)
        summary, details = result.stdout.split("<details>")
        self.assertIn("**v0.2.0** · 4 changes from 1 contributor", summary)
        self.assertIn("Show progress", summary)
        self.assertNotIn("Update CI", summary)
        self.assertNotIn("Old.", summary)
        self.assertIn("Update CI", details)
        self.assertIn("<summary>Full changelog</summary>", details)

    def test_api_failure_falls_back_to_local_history(self) -> None:
        self.commit("fix: Resolve a crash")
        fake = self.root / "gh"
        fake.write_text("#!/bin/sh\nexit 1\n")
        fake.chmod(0o755)
        self.env["PATH"] = str(self.root) + os.pathsep + self.env["PATH"]
        self.env["GH_TOKEN"] = "fake"
        result = self.notes("", "0.2.0", "--github", "--output", "notes.md")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Resolve a crash", (self.root / "notes.md").read_text())
        self.assertNotIn("fake", result.stderr)

    def test_release_range_includes_merged_work_once_and_skips_bots_in_credit(self) -> None:
        self.git("switch", "-c", "develop")
        self.commit("Add a feature")
        self.env["GIT_AUTHOR_NAME"] = "ci[bot]"
        self.commit("Refresh dependencies")
        self.git("switch", "main")
        self.git("merge", "--no-ff", "develop", "-m", "Merge pull request #8 from Example/develop")
        result = self.notes("", "0.2.0")
        self.assertIn("2 changes from 1 contributor", result.stdout)
        self.assertNotIn("Merge pull request", result.stdout)

    def test_highlights_are_limited_and_grounded_in_commits(self) -> None:
        commits = [notes.Commit(str(i), "fix(cli): Fix a crash", "Pat") for i in range(9)]
        items = [{"label": f"Change {i}", "detail": "No crash.", "commits": [i]} for i in range(1, 9)]
        summary = notes.format_summary(commits, items)
        self.assertIn("- **Change 7.** No crash.", summary)
        self.assertNotIn("Change 8", summary)
        self.assertIn("2 more bug fixes", summary)
        for invalid in (0, 10, True, "1"):
            with self.assertRaises(ValueError):
                notes.format_summary(commits, [dict(items[0], commits=[invalid])])

    def test_github_and_model_enrich_the_same_range(self) -> None:
        commits = [
            notes.Commit("abc", "feat: Save snapshots (#7)", "Sam", 7),
            notes.Commit("def", "perf: Cache", "Joe"),
        ]
        pr = {"body": "Save a snapshot\n## Testing\nPrivate details", "author": {"login": "sam", "name": "Sam"}}
        with (
            mock.patch.object(
                notes, "github", side_effect=[{"body": "GitHub list"}, {"data": {"repository": {"pr7": pr}}}]
            ),
            mock.patch.object(
                notes, "summarize", return_value=[{"label": "Snapshots", "detail": "Save one.", "commits": [1]}]
            ) as summary,
            mock.patch.dict(os.environ, {"OPENAI_API_KEY": "fake"}),
        ):
            text = notes.build_notes("0.2.0", "", commits, "v0.1.0", "Example/tool", "abc", True)
        self.assertIn("Save a snapshot", summary.call_args.args[0])
        self.assertNotIn("Private details", summary.call_args.args[0])
        self.assertIn("**Snapshots.** Save one.", text)
        self.assertIn("1 more performance improvement", text)
        self.assertIn("GitHub list", text.split("<details>")[1])

    def test_squash_and_merge_pull_numbers_survive(self) -> None:
        self.commit("feat: One (#5)")
        self.git("switch", "-c", "feature")
        self.commit("Another")
        self.git("switch", "main")
        self.git("merge", "--no-ff", "feature", "-m", "Merge pull request #9 from Example/feature")
        with mock.patch.object(notes, "ROOT", self.root):
            commits = notes.read_commits("v0.1.0", "HEAD")
        self.assertEqual([c.pull for c in commits], [5, 9])

    def test_invalid_model_output_preserves_local_notes(self) -> None:
        commits = [notes.Commit("abc", "feat: Save work", "Pat")]
        with (
            mock.patch.object(notes, "github", return_value={"body": "Full list"}),
            mock.patch.object(notes, "summarize", return_value=[{"commits": [99]}]),
            mock.patch.dict(os.environ, {"OPENAI_API_KEY": "fake"}),
        ):
            text = notes.build_notes("0.2.0", "", commits, "v0.1.0", "Example/tool", "abc", True)
        self.assertIn("Save work", text.split("<details>")[0])
        self.assertIn("Full list", text)

    def test_incomplete_summary_is_discarded(self) -> None:
        with self.assertRaises(ValueError):
            notes.read_highlights({"status": "incomplete", "output": []})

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
