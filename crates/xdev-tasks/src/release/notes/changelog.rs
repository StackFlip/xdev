//! Validate every section before selecting the upgrade instructions to display.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;

use crate::{Result, TaskError};

const HEADINGS: [&str; 5] = [
    "Breaking changes",
    "Added",
    "Changed",
    "Fixed",
    "Known issues",
];
const CHANGELOG_BYTES_MAX: u64 = 16 * 1024 * 1024;

pub(super) fn read(path: &Path, version: Option<&str>) -> Result<String> {
    if !path.try_exists()? {
        return Ok(String::new());
    }
    let mut text = String::new();
    std::fs::File::open(path)?
        .take(CHANGELOG_BYTES_MAX + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > CHANGELOG_BYTES_MAX {
        return Err(TaskError::new("CHANGELOG.md exceeds 16 MiB"));
    }
    sections(&text.replace("\r\n", "\n").replace('\r', "\n"), version)
}

fn sections(text: &str, version: Option<&str>) -> Result<String> {
    let mut seen = BTreeSet::new();
    let mut entries = Vec::new();
    let mut current = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if let Some(name) = line
            .trim_end_matches('\n')
            .strip_prefix("## ")
            .filter(|s| !s.is_empty())
        {
            let name = name.trim();
            if !seen.insert(name) {
                return Err(TaskError::new(format!(
                    "CHANGELOG.md has two sections for {name}"
                )));
            }
            if let Some((key, start)) = current {
                entries.push((key, text.get(start..offset).unwrap_or_default()));
            }
            current = Some((name, offset + line.len()));
        }
        offset += line.len();
    }
    if let Some((key, start)) = current {
        entries.push((key, text.get(start..).unwrap_or_default()));
    }
    let mut section = String::new();
    for (key, body) in entries {
        check(key, body.trim())?;
        if version == Some(key) {
            body.trim().clone_into(&mut section);
        }
    }
    Ok(section)
}

fn heading(line: &str) -> Option<&str> {
    line.strip_prefix("### ").filter(|s| !s.is_empty())
}

fn check(version: &str, body: &str) -> Result<()> {
    let error = |why: &str| TaskError::new(format!("CHANGELOG.md, section {version}: {why}"));
    if body.is_empty() {
        return Err(error("is empty"));
    }
    if body.contains('—') {
        return Err(error("write it without em dashes"));
    }
    let mut order = HEADINGS.into_iter();
    if body
        .lines()
        .filter_map(heading)
        .any(|name| !order.any(|h| h == name))
    {
        return Err(error(&format!(
            "use each of these headings at most once, in this order: {}",
            HEADINGS.join(", ")
        )));
    }
    // Check adjacent nonblank lines explicitly. regex-lite has no look-ahead.
    let mut needs_entry = false;
    for line in body.lines().filter(|line| !line.trim().is_empty()) {
        if needs_entry && line.starts_with("### ") {
            return Err(error("has a heading without entries"));
        }
        needs_entry = heading(line).is_some();
    }
    if needs_entry {
        return Err(error("has a heading without entries"));
    }
    let mut previous = false;
    let mut in_code = false;
    for line in body.lines() {
        let fence = line.trim_start().starts_with("```");
        if !in_code
            && !fence
            && previous
            && !line.trim().is_empty()
            && !line.trim_start().starts_with("- ")
        {
            let text = line.trim();
            let quote = if text.contains('\'') && !text.contains('"') {
                '"'
            } else {
                '\''
            };
            let escaped = text
                .replace('\\', "\\\\")
                .replace(quote, &format!("\\{quote}"))
                .replace('\t', "\\t");
            return Err(error(&format!(
                "keep each entry on one line, without wrapping: {quote}{escaped}{quote}"
            )));
        }
        in_code ^= fence;
        previous = !fence && !line.trim().is_empty();
    }
    Ok(())
}

pub(super) fn split(section: &str) -> (&str, String, &str) {
    let mut offset = 0;
    for line in section.split_inclusive('\n') {
        if matches!(
            heading(line.trim_end_matches('\n')),
            Some("Added" | "Changed" | "Fixed")
        ) {
            let (advice, changes) = section.split_at(offset);
            let mut curated = String::new();
            if !changes.contains("```") {
                curated = changes
                    .lines()
                    .filter(|s| s.starts_with("- ") && s.len() > 2)
                    .take(7)
                    .collect::<Vec<_>>()
                    .join("\n");
            }
            return (advice.trim(), curated, changes);
        }
        offset += line.len();
    }
    (section, String::new(), "")
}
