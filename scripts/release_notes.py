#!/usr/bin/env python3
"""Write the notes of a GitHub release from CHANGELOG.md and the commits since the previous release.

The section of the version in CHANGELOG.md comes first. The full list of commits is folded below it.
The same file is used in xtoolbox, xsim and xdev; change all three together.
"""

from __future__ import annotations

import argparse
import html
import os
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
HEADINGS = ("Breaking changes", "Added", "Changed", "Fixed", "Known issues")
# Planning notes only. Commits that touch nothing else say nothing about the product.
UNLISTED_PATHS = (":(exclude)TODO.md",)


class NotesError(Exception):
    """A problem that must stop the release, with a message for the person who makes it."""


def read_sections(changelog: str) -> dict[str, str]:
    """Return the text below each `## <version>` heading."""
    parts = re.split(r"^## (.+)$", changelog, flags=re.MULTILINE)
    sections: dict[str, str] = {}
    for version, body in zip(parts[1::2], parts[2::2], strict=True):
        if version.strip() in sections:
            raise NotesError(f"CHANGELOG.md has two sections for {version.strip()}")
        sections[version.strip()] = body.strip()
    return sections


def check_section(version: str, body: str) -> None:
    """Refuse a section that would not read well on GitHub."""
    where = f"CHANGELOG.md, section {version}"
    if not body:
        raise NotesError(f"{where}: is empty")
    if "\N{EM DASH}" in body:
        raise NotesError(f"{where}: write it without em dashes")
    headings = re.findall(r"^### (.+)$", body, flags=re.MULTILINE)
    if headings != [name for name in HEADINGS if name in headings]:
        raise NotesError(f"{where}: use each of these headings at most once, in this order: {', '.join(HEADINGS)}")
    if re.search(r"^### .+\s*(?=^### |\Z)", body, flags=re.MULTILINE):
        raise NotesError(f"{where}: has a heading without entries")
    previous, in_code = "", False
    for line in body.splitlines():
        is_fence = line.lstrip().startswith("```")
        # GitHub shows every line break of release notes, so a wrapped entry would break mid-sentence.
        if not (in_code or is_fence or line.lstrip().startswith("- ")) and line.strip() and previous.strip():
            raise NotesError(f"{where}: keep each entry on one line, without wrapping: {line.strip()!r}")
        in_code ^= is_fence
        previous = "" if is_fence else line


def git(*args: str) -> str:
    result = subprocess.run(["git", *args], cwd=ROOT, capture_output=True, text=True, check=False)
    if result.returncode != 0:
        raise NotesError(f"git {' '.join(args)}: {result.stderr.strip()}")
    return result.stdout.strip()


def previous_tag(version: str, ref: str) -> str:
    """Return the release before `ref`. A stable release follows the last stable one, if there is one."""
    describe = ("describe", "--tags", "--abbrev=0", "--match", "v[0-9]*")
    if "-" not in version:
        try:
            return git(*describe, "--exclude", "*-*", f"{ref}^")
        except NotesError:
            pass
    return git(*describe, f"{ref}^")


def escape(subject: str) -> str:
    """Show a commit subject as it was written: no HTML, no formatting and no notified accounts."""
    text = html.escape(re.sub(r"([\\`*_\[\]~])", r"\\\1", subject), quote=False)
    return text.replace("@", "@<!-- -->")


def read_commits(previous: str, ref: str) -> list[str]:
    log = git("log", "--no-merges", "--format=%h %s", f"{previous}..{ref}", "--", ".", *UNLISTED_PATHS)
    commits = (line.partition(" ") for line in log.splitlines())
    return [f"- {sha} {escape(subject)}" for sha, _, subject in commits]


def build_notes(version: str, section: str, commits: list[str], previous: str, repository: str) -> str:
    link = f"https://github.com/{repository}/compare/{previous}...v{version}"
    count = f"{len(commits)} commit{'' if len(commits) == 1 else 's'}"
    folded = [f"<details>\n<summary>{count} since {previous}</summary>", "\n".join(commits), "</details>"]
    return "\n\n".join([section, *(folded if commits else []), f"**Full changelog**: {link}"]) + "\n"


def repository_name() -> str:
    name = os.environ.get("GITHUB_REPOSITORY")
    if name:
        return name
    match = re.search(r"github\.com[:/](.+?)(?:\.git)?$", git("remote", "get-url", "origin"))
    if not match:
        raise NotesError("cannot tell the GitHub repository; set GITHUB_REPOSITORY to owner/name")
    return match.group(1)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version", nargs="?", help="version to write notes for; without it, only check CHANGELOG.md")
    parser.add_argument("--ref", default="HEAD", help="commit that is released (default: HEAD)")
    parser.add_argument("--output", type=Path, help="file to write (default: print the notes)")
    args = parser.parse_args()
    try:
        sections = read_sections((ROOT / "CHANGELOG.md").read_text(encoding="utf-8"))
        for name, body in sections.items():
            check_section(name, body)
        if args.version is None:
            return 0
        version = args.version.removeprefix("v")
        if version not in sections:
            raise NotesError(f"CHANGELOG.md has no section '## {version}'; write what changes for users first")
        previous = previous_tag(version, args.ref)
        commits = read_commits(previous, args.ref)
        notes = build_notes(version, sections[version], commits, previous, repository_name())
    except (NotesError, OSError) as error:
        print(f"release notes: {error}", file=sys.stderr)
        return 1
    if args.output:
        args.output.write_text(notes, encoding="utf-8")
    else:
        sys.stdout.write(notes)
    return 0


if __name__ == "__main__":
    sys.exit(main())
