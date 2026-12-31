//! Generate notes from local Git history and optional GitHub and `OpenAI` metadata.
//! xtoolbox and xsim keep their own copies of the original script. The release
//! rules should stay the same across the three repositories.

mod changelog;
mod history;
pub(super) mod remote;
mod summary;
#[cfg(test)]
mod tests;

use serde_json::Value;
use std::io::Write;
use std::path::PathBuf;

use crate::{Host, Result};
use history::Commit;

const NOTES_LIMIT: usize = 120_000;
const DETAILS: &str = "<details>\n<summary>Full changelog</summary>";

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    /// Omit to validate CHANGELOG.md only
    version: Option<String>,
    /// Commit to release
    #[arg(long = "ref", default_value = "HEAD")]
    reference: String,
    /// Write to a file instead of stdout
    #[arg(long)]
    output: Option<PathBuf>,
    /// Include GitHub PRs and optional `OpenAI` highlights
    #[arg(long)]
    github: bool,
}

pub(super) fn run(
    args: &Args,
    host: &Host,
    out: &mut impl Write,
    err: &mut impl Write,
    client: impl FnOnce(&str, &str) -> Option<Value>,
) -> Result<bool> {
    if let Err(error) = generate(args, host, out, err, client) {
        writeln!(err, "release notes: {error}")?;
        return Ok(false);
    }
    Ok(true)
}

fn generate(
    args: &Args,
    host: &Host,
    out: &mut impl Write,
    err: &mut impl Write,
    client: impl FnOnce(&str, &str) -> Option<Value>,
) -> Result<()> {
    let version = args
        .version
        .as_deref()
        .map(|v| v.strip_prefix('v').unwrap_or(v));
    let section = changelog::read(&host.directory.join("CHANGELOG.md"), version)?;
    let Some(version) = version else {
        return Ok(());
    };
    let reference = history::git(
        host,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{}^{{commit}}", args.reference),
        ],
    )?;
    let previous = history::previous(host, version, &reference)?;
    let commits = history::commits(host, &previous, &reference)?;
    let repo = history::repository(host)?;
    let release = Release {
        version,
        previous: &previous,
        reference: &reference,
        repo: &repo,
        commits: &commits,
    };
    let notes = release.build(&section, args.github, host, err, client);
    if let Some(path) = &args.output {
        super::write(&host.directory.join(path), notes.as_bytes())?;
    } else {
        out.write_all(notes.as_bytes())?;
    }
    Ok(())
}

struct Release<'a> {
    version: &'a str,
    previous: &'a str,
    reference: &'a str,
    repo: &'a str,
    commits: &'a [Commit],
}

impl Release<'_> {
    fn build(
        &self,
        section: &str,
        online: bool,
        host: &Host,
        err: &mut impl Write,
        client: impl FnOnce(&str, &str) -> Option<Value>,
    ) -> String {
        let mut full = String::new();
        let mut pulls = remote::Pulls::new();
        if online {
            if let Some(body) =
                remote::generated(host, self.repo, self.version, self.reference, self.previous)
            {
                full = body;
            } else {
                writeln!(err, "GitHub notes unavailable. Using the Git history.").ok();
            }
            pulls = remote::pulls(host, self.repo, self.commits, err);
        }
        let (advice, mut summary, changes) = changelog::split(section);
        if summary.is_empty() {
            summary = summary::local(self.commits);
        }
        if online
            && !self.commits.is_empty()
            && let Some(key) = host.var("OPENAI_API_KEY").filter(|key| !key.is_empty())
        {
            if let Some(generated) = remote::summarize(self.commits, &pulls, key, client) {
                summary = generated;
            } else {
                writeln!(err, "Highlights unavailable. Using the local summary.").ok();
            }
        }
        if !advice.is_empty() && !summary.is_empty() {
            summary = format!("### Highlights\n\n{summary}");
        }
        let people = remote::contributors(self.commits, &pulls);
        self.render(people, advice, &summary, changes, &full)
    }

    fn render(
        &self,
        people: usize,
        advice: &str,
        summary: &str,
        changes: &str,
        full: &str,
    ) -> String {
        let count = self.commits.len();
        let plural = |n| if n == 1 { "" } else { "s" };
        let header = format!(
            "**v{}** · {count} change{} from {people} contributor{}",
            self.version,
            plural(count),
            plural(people)
        );
        let range = format!("{}...v{}", self.previous, self.version);
        let link = format!("https://github.com/{}/compare/{range}", self.repo);
        let compare = if full.contains(&link) {
            String::new()
        } else {
            format!("[Compare {range}]({link})")
        };
        let history = self
            .commits
            .iter()
            .map(|c| format!("- {} {}", c.sha, summary::escape(&c.subject)))
            .collect::<Vec<_>>()
            .join("\n");
        let body = join(&[
            &header,
            advice,
            summary,
            DETAILS,
            changes,
            full,
            &history,
            &compare,
            "</details>",
        ]);
        if body.chars().count() > NOTES_LIMIT {
            return join(&[&header, advice, summary, DETAILS, &link, "</details>"]);
        }
        body
    }
}

fn join(parts: &[&str]) -> String {
    parts
        .iter()
        .copied()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
        + "\n"
}
