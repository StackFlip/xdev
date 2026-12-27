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

// Python's decimal digit class includes non-ASCII digits. Normalize decimal
// blocks before parsing the GitHub number (Rust integer parsing is ASCII only).
fn number(text: &str) -> Option<u64> {
    if text.is_empty() {
        return None;
    }
    text.chars().try_fold(0u64, |n, c| {
        let digit = c.to_digit(10).or_else(|| {
            const ZEROES: &[u32] = &[
                0x660, 0x6f0, 0x7c0, 0x966, 0x9e6, 0xa66, 0xae6, 0xb66, 0xbe6, 0xc66, 0xce6, 0xd66,
                0xde6, 0xe50, 0xed0, 0xf20, 0x1040, 0x1090, 0x17e0, 0x1810, 0x1946, 0x19d0, 0x1a80,
                0x1a90, 0x1b50, 0x1bb0, 0x1c40, 0x1c50, 0xa620, 0xa8d0, 0xa900, 0xa9d0, 0xa9f0,
                0xaa50, 0xabf0, 0xff10, 0x104a0, 0x10d30, 0x10d40, 0x11066, 0x110f0, 0x11136,
                0x111d0, 0x112f0, 0x11450, 0x114d0, 0x11650, 0x116c0, 0x116d0, 0x116da, 0x11730,
                0x118e0, 0x11950, 0x11bf0, 0x11c50, 0x11d50, 0x11da0, 0x11de0, 0x11f50, 0x16130,
                0x16a60, 0x16ac0, 0x16b50, 0x16d70, 0x1ccf0, 0x1d7ce, 0x1d7d8, 0x1d7e2, 0x1d7ec,
                0x1d7f6, 0x1e140, 0x1e2f0, 0x1e4f0, 0x1e5f1, 0x1e950, 0x1fbf0,
            ];
            ZEROES
                .iter()
                .find_map(|zero| u32::from(c).checked_sub(*zero).filter(|d| *d < 10))
        })?;
        n.checked_mul(10)?.checked_add(u64::from(digit))
    })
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
