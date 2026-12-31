//! Shallow, optionally sparse Git checkouts shared by both gates.
use super::manifest::{App, valid_sha};
use crate::{Host, Result, TaskError, process};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Checkout {
    pub project: Option<PathBuf>,
    pub head: String,
}

pub(super) struct Git<'a> {
    pub host: &'a Host,
    pub timeout: u64,
}

impl Git<'_> {
    fn run(&self, dir: &Path, seconds: u64, args: &[&str]) -> Result<process::Output> {
        process::capture(
            Command::new("git")
                .env_clear()
                .envs(&self.host.env)
                .env("GIT_TERMINAL_PROMPT", "0")
                .current_dir(dir)
                .args(args),
            Duration::from_secs(seconds),
        )
    }

    fn git(&self, dir: &Path, seconds: u64, args: &[&str]) -> Result<String> {
        let output = self.run(dir, seconds, args)?;
        if !output.status.success() {
            return Err(TaskError::new(format!(
                "git {} failed ({}): {}",
                args.first().copied().unwrap_or_default(),
                super::code(output.status),
                output.stderr.trim()
            )));
        }
        Ok(output.stdout.trim().into())
    }

    pub(super) fn head(&self, dir: &Path) -> String {
        self.git(dir, 10, &["rev-parse", "HEAD"])
            .unwrap_or_default()
    }

    fn fetch(&self, dir: &Path, app: &App) -> Result<()> {
        let mut args = vec!["fetch", "--keep", "--depth=1", "--no-tags"];
        if !app.subdir.is_empty() {
            args.push("--filter=blob:none");
        }
        args.extend(["--", "origin", &app.commit]);
        self.git(dir, self.timeout, &args)?;
        self.git(dir, self.timeout, &["checkout", "--detach", &app.commit])?;
        if self.git(dir, 15, &["rev-parse", "HEAD"])? != app.commit {
            return Err(TaskError::new(format!(
                "checkout did not select the pinned commit {}",
                app.commit
            )));
        }
        Ok(())
    }

    fn sparse(&self, dir: &Path, subdir: &str) -> Result<String> {
        self.git(dir, 60, &["sparse-checkout", "set", "--cone", "--", subdir])
    }

    fn pin(&self, dir: &Path, app: &App) -> Result<()> {
        if !valid_sha(&app.commit) {
            return Err(TaskError::new("expected a 40-character commit SHA"));
        }
        if dir.join(".git").exists() {
            if self.git(dir, 15, &["rev-parse", "HEAD"])? != app.commit {
                if !self
                    .git(dir, self.timeout, &["status", "--porcelain"])?
                    .is_empty()
                {
                    return Err(TaskError::new(
                        "cannot switch pinned commit in a modified checkout",
                    ));
                }
                self.fetch(dir, app)?;
            }
            return Ok(());
        }
        // Publish only a verified pin, so a failed fetch can be retried.
        let tmp = tempfile::tempdir_in(
            dir.parent()
                .ok_or_else(|| TaskError::new("missing checkout parent"))?,
        )?;
        let stage = tmp.path().join("checkout");
        fs::create_dir(&stage)?;
        self.git(&stage, 15, &["init", "--quiet"])?;
        self.git(
            &stage,
            15,
            &["remote", "add", "--", "origin", &app.repository],
        )?;
        if !app.subdir.is_empty() {
            self.sparse(&stage, &app.subdir)?;
        }
        self.fetch(&stage, app)?;
        fs::rename(stage, dir)?;
        Ok(())
    }

    fn clone_head(&self, parent: &Path, repo: &Path, app: &App) -> Result<()> {
        let mut args = vec!["clone", "--depth=1", "--single-branch", "--no-tags"];
        if !app.subdir.is_empty() {
            args.extend(["--filter=blob:none", "--no-checkout"]);
        }
        let destination = repo.to_string_lossy();
        args.extend(["--", &app.repository, &destination]);
        self.git(parent, self.timeout, &args)?;
        if !app.subdir.is_empty()
            && self
                .sparse(repo, &app.subdir)
                .and_then(|_| self.git(repo, self.timeout, &["checkout"]))
                .is_err()
        {
            self.git(repo, self.timeout, &["sparse-checkout", "disable"])?;
            self.git(repo, self.timeout, &["checkout"])?;
        }
        Ok(())
    }

    pub(super) fn sweep(&self, sweep: &Path, app: &App, pinned: bool) -> Result<Checkout> {
        let parent = sweep.join("repos");
        let repo = parent.join(&app.id);
        fs::create_dir_all(&parent)?;
        let project = repo.join(&app.subdir);
        let head = if pinned && !app.commit.is_empty() {
            self.pin(&repo, app)?;
            app.commit.clone()
        } else {
            if !repo.join(".git").exists() {
                self.clone_head(&parent, &repo, app)?;
            }
            if !app.subdir.is_empty() && !project.is_dir() {
                self.git(&repo, self.timeout, &["sparse-checkout", "disable"])?;
            }
            self.git(&repo, 15, &["rev-parse", "HEAD"])?
        };
        Ok(Checkout {
            project: Some(if app.subdir.is_empty() { repo } else { project }),
            head,
        })
    }
}

#[cfg(test)]
mod tests;
