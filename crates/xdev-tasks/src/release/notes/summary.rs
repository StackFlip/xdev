//! Shared rendering and coverage checks for local and generated highlights.

use super::history::{Commit, squash};
use serde::Deserialize;
use std::collections::BTreeSet;

#[derive(Deserialize)]
pub(super) struct Highlight {
    label: String,
    detail: String,
    commits: Vec<usize>,
}

pub(super) fn escape(subject: &str) -> String {
    let mut output = String::new();
    for c in subject.chars() {
        match c {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '@' => output.push_str("@<!-- -->"),
            '\\' | '`' | '*' | '_' | '[' | ']' | '~' => {
                output.push('\\');
                output.push(c);
            }
            _ => output.push(c),
        }
    }
    output
}

// regex-lite's word and whitespace classes are ASCII. Parse the conventional
// prefix with Unicode predicates so international breaking changes still count.
fn conventional(subject: &str) -> Option<(&str, bool, &str)> {
    let end = subject.find(|c: char| !c.is_alphanumeric() && c != '_')?;
    let (kind, mut rest) = subject.split_at(end);
    if kind.is_empty() {
        return None;
    }
    if let Some(scope) = rest.strip_prefix('(') {
        rest = scope.split_once(')')?.1;
    }
    let breaking = rest.starts_with('!');
    Some((
        kind,
        breaking,
        rest.strip_prefix('!').unwrap_or(rest).strip_prefix(':')?,
    ))
}

pub(super) fn local(commits: &[Commit]) -> String {
    let mut items = Vec::new();
    for (index, commit) in commits.iter().enumerate() {
        let Some((kind, breaking, rest)) = conventional(&commit.subject) else {
            continue;
        };
        if (!breaking && kind != "feat") || !rest.starts_with(char::is_whitespace) {
            continue;
        }
        let text = rest.trim_start();
        let detail = squash(text).map_or(text, |(detail, _)| detail);
        if detail.trim().is_empty() {
            continue;
        }
        items.push(Highlight {
            label: if breaking { "Breaking change" } else { "New" }.into(),
            detail: detail.chars().take(240).collect(),
            commits: vec![index + 1],
        });
    }
    items.sort_by(|a, b| a.label.cmp(&b.label));
    render(commits, &items).unwrap_or_default()
}

pub(super) fn render(commits: &[Commit], items: &[Highlight]) -> Option<String> {
    let mut bullets = Vec::new();
    let mut covered = BTreeSet::new();
    for item in items.iter().take(7) {
        if item.commits.is_empty()
            || item
                .commits
                .iter()
                .any(|id| !(1..=commits.len()).contains(id))
        {
            return None;
        }
        let label = item.label.trim().trim_end_matches('.');
        let detail = item.detail.trim();
        if label.is_empty()
            || detail.is_empty()
            || label.chars().count() > 80
            || detail.chars().count() > 240
            || label.contains(['\r', '\n'])
            || detail.contains(['\r', '\n'])
        {
            return None;
        }
        covered.extend(item.commits.iter().copied());
        bullets.push(format!("- **{}.** {}", escape(label), escape(detail)));
    }
    let mut fixes = 0usize;
    let mut speedups = 0usize;
    for (i, commit) in commits.iter().enumerate() {
        if covered.contains(&(i + 1)) {
            continue;
        }
        if let Some((kind, _, _)) = conventional(&commit.subject) {
            if kind.eq_ignore_ascii_case("fix")
                || matches!(kind.to_lowercase().as_str(), "fıx" | "fi\u{307}x")
            {
                fixes += 1;
            }
            if kind.eq_ignore_ascii_case("perf") {
                speedups += 1;
            }
        }
    }
    let count = fixes + speedups;
    if count > 0 {
        let mut kinds = Vec::new();
        if fixes > 0 {
            kinds.push(if count == 1 { "bug fix" } else { "bug fixes" });
        }
        if speedups > 0 {
            kinds.push(if count == 1 {
                "performance improvement"
            } else {
                "performance improvements"
            });
        }
        let kind = kinds.join(" and ");
        bullets.push(if bullets.is_empty() {
            format!("**{count} {kind}.**")
        } else {
            format!("\n### Plus {count} more {kind}.")
        });
    }
    Some(bullets.join("\n"))
}
