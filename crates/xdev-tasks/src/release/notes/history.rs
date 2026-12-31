//! Resolve immutable Git ranges, preserving squash and merge PR associations.

use std::collections::BTreeMap;
use std::process::Command;
use std::time::Duration;

use crate::{Host, Result, TaskError, process};

#[derive(Debug, Clone)]
pub(super) struct Commit {
    pub sha: String,
    pub subject: String,
    pub author: String,
    pub pull: Option<u64>,
}

pub(super) fn git(host: &Host, args: &[&str]) -> Result<String> {
    let mut command = Command::new("git");
    command
        .current_dir(&host.directory)
        .env_clear()
        .envs(&host.env)
        .env_remove("OPENAI_API_KEY")
        .env_remove("GH_TOKEN")
        .args(args);
    let output = process::capture(&mut command, Duration::from_secs(30))?;
    if !output.status.success() {
        return Err(TaskError::new(format!(
            "git {}: {}",
            args.join(" "),
            output.stderr.trim()
        )));
    }
    Ok(output.stdout.trim().to_owned())
}

pub(super) fn repository(host: &Host) -> Result<String> {
    if let Some(name) = host
        .var("GITHUB_REPOSITORY")
        .filter(|name| !name.is_empty())
    {
        return Ok(name.to_owned());
    }
    let origin = git(host, &["remote", "get-url", "origin"])?;
    let name = origin
        .split_once("github.com:")
        .or_else(|| origin.split_once("github.com/"))
        .map(|(_, suffix)| suffix)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            TaskError::new("cannot tell the GitHub repository; set GITHUB_REPOSITORY to owner/name")
        })?;
    Ok(name.strip_suffix(".git").unwrap_or(name).to_owned())
}

pub(super) fn previous(host: &Host, version: &str, reference: &str) -> Result<String> {
    let parent = format!("{reference}^");
    let mut args = vec!["describe", "--tags", "--abbrev=0", "--match", "v[0-9]*"];
    if !version.contains('-') {
        let mut stable = args.clone();
        stable.extend(["--exclude", "*-*", &parent]);
        if let Ok(tag) = git(host, &stable) {
            return Ok(tag);
        }
    }
    args.push(&parent);
    git(host, &args)
}

/// GitHub writes pull request numbers with ASCII digits only.
fn number(text: &str) -> Option<u64> {
    text.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| text.parse().ok())?
}

pub(super) fn squash(subject: &str) -> Option<(&str, u64)> {
    let (detail, id) = subject.strip_suffix(')')?.rsplit_once("(#")?;
    Some((detail.trim_end(), number(id)?))
}

fn merged(line: &str) -> Option<(&str, u64)> {
    let (parents, subject) = line.split_once('\x1f')?;
    let (id, branch) = subject
        .strip_prefix("Merge pull request #")?
        .split_once(" from ")?;
    if branch
        .strip_suffix("/develop")
        .is_some_and(|owner| !owner.is_empty() && !owner.contains(char::is_whitespace))
    {
        return None;
    }
    let mut parents = parents.split_whitespace();
    let tip = parents.nth(1)?;
    if parents.next().is_some() {
        return None;
    }
    Some((tip, number(id)?))
}

pub(super) fn commits(host: &Host, previous: &str, reference: &str) -> Result<Vec<Commit>> {
    let range = format!("{previous}..{reference}");
    let merges = git(host, &["log", "--merges", "--format=%P%x1f%s", &range])?;
    let pulls: BTreeMap<_, _> = merges.lines().filter_map(merged).collect();
    let log = git(
        host,
        &[
            "log",
            "--reverse",
            "--no-merges",
            "--format=%H%x1f%aN%x1f%s",
            &range,
            "--",
            ".",
            ":(exclude)TODO.md",
        ],
    )?;
    let mut commits = Vec::new();
    for line in log.lines() {
        let invalid = || TaskError::new("malformed Git log entry");
        let (sha, rest) = line.split_once('\x1f').ok_or_else(invalid)?;
        let (author, subject) = rest.split_once('\x1f').ok_or_else(invalid)?;
        let pull = squash(subject)
            .map(|(_, id)| id)
            .or_else(|| pulls.get(sha).copied());
        commits.push(Commit {
            sha: sha.chars().take(10).collect(),
            subject: subject.into(),
            author: author.into(),
            pull,
        });
    }
    Ok(commits)
}
