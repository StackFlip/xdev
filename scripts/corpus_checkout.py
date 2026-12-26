"""Shallow Git checkouts for the Gate 0 and Gate 1 corpus sweeps."""

import os
from pathlib import Path
import re
import subprocess
import tempfile


def run_git(cmd: list[str], cwd: Path | None, timeout_secs: int) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        cmd, cwd=cwd, env={**os.environ, "GIT_TERMINAL_PROMPT": "0"},
        capture_output=True, text=True, timeout=timeout_secs, check=False,
    )


def git(repo: Path, timeout: int, *args: str) -> str:
    result = run_git(["git", *args], repo, timeout)
    if result.returncode:
        raise RuntimeError(f"git {args[0]} failed ({result.returncode}): {result.stderr.strip()}")
    return result.stdout.strip()


def checkout_pin(repo: Path, sha: str, subdir: str, timeout: int) -> None:
    # Fetch only the selected snapshot. Checking out the default branch first
    # can download a second, unrelated set of large assets.
    # Keep the received pack to avoid recompressing large blobs as loose objects.
    filters = ["--filter=blob:none"] if subdir else []
    git(repo, timeout, "fetch", "--keep", "--depth=1", "--no-tags", *filters, "origin", sha)
    git(repo, timeout, "checkout", "--detach", sha)
    if git(repo, 15, "rev-parse", "HEAD") != sha:
        raise RuntimeError(f"checkout did not select the pinned commit {sha}")


def ensure_pin(repo: Path, url: str, sha: str, subdir: str, timeout: int) -> None:
    if not re.fullmatch(r"[0-9a-f]{40}", sha):
        raise ValueError("expected a 40-character commit SHA")
    if (repo / ".git").exists():
        if git(repo, 15, "rev-parse", "HEAD") != sha:
            if git(repo, timeout, "status", "--porcelain"):
                raise RuntimeError("cannot switch pinned commit in a modified checkout")
            checkout_pin(repo, sha, subdir, timeout)
        return

    # A timeout or unavailable pin must leave the sweep directory ready to retry.
    with tempfile.TemporaryDirectory(dir=repo.parent) as tmp:
        stage = Path(tmp) / "checkout"
        stage.mkdir()
        git(stage, 15, "init", "--quiet")
        git(stage, 15, "remote", "add", "origin", url)
        if subdir:
            git(stage, 60, "sparse-checkout", "set", "--cone", "--", subdir)
        checkout_pin(stage, sha, subdir, timeout)
        stage.rename(repo)


def ensure_swept_checkout(
    app: dict, sweep_dir: Path, clone_timeout: int, pinned: bool = False,
) -> tuple[Path, Path, str]:
    repo_url = app["repository"]
    subdir = app.get("subdir", "")
    repo_dir = sweep_dir / "repos" / app["id"]
    repo_dir.parent.mkdir(parents=True, exist_ok=True)
    sha = app.get("commit", "")
    if pinned and sha:
        ensure_pin(repo_dir, repo_url, sha, subdir, clone_timeout)
        return repo_dir, repo_dir / subdir, sha

    if not (repo_dir / ".git").exists():
        args = ["clone", "--depth=1", "--single-branch", "--no-tags"]
        if subdir:
            args.extend(["--filter=blob:none", "--no-checkout"])
        git(repo_dir.parent, clone_timeout, *args, "--", repo_url, str(repo_dir))
        if subdir:
            try:
                git(repo_dir, 60, "sparse-checkout", "set", "--cone", "--", subdir)
                git(repo_dir, clone_timeout, "checkout")
            except RuntimeError:
                git(repo_dir, clone_timeout, "sparse-checkout", "disable")
                git(repo_dir, clone_timeout, "checkout")

    project = repo_dir / subdir
    if subdir and not project.is_dir():
        git(repo_dir, clone_timeout, "sparse-checkout", "disable")
    return repo_dir, project, git(repo_dir, 15, "rev-parse", "HEAD")
