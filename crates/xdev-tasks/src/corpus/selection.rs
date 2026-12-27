use super::{
    Gate,
    manifest::{self, App},
    quoted, report, resolve,
};
use crate::{Host, Result, TaskError};
use std::collections::BTreeSet;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, clap::Args)]
pub(super) struct Options {
    /// Path to corpus.toml
    #[arg(long, default_value = "corpus/corpus.toml")]
    pub manifest: PathBuf,
    /// Path to xdev binary
    #[arg(long, default_value = "./target/debug/xdev")]
    pub xdev_bin: PathBuf,
    /// Ephemeral checkout directory for swept repos
    #[arg(long, default_value = "")]
    pub sweep_dir: String,
    /// Comma-separated corpus IDs
    #[arg(long, default_value = "")]
    pub ids: String,
    /// Comma-separated bucket letters A..I
    #[arg(long, default_value = "")]
    pub bucket: String,
    /// Map a corpus ID to a local checkout as ID=PATH (repeatable)
    #[arg(long)]
    pub local: Vec<String>,
    /// Per-repo clone timeout in seconds
    #[arg(long, default_value_t = 180, allow_negative_numbers = true)]
    pub clone_timeout: i64,
    /// Checkout pinned commit SHAs when present
    #[arg(long)]
    pub pinned: bool,
    /// Write full JSON summary report to path
    #[arg(long, default_value = "")]
    pub report_json: String,
    /// Write Markdown table report to path
    #[arg(long, default_value = "")]
    pub report_md: String,
    /// Emit JSON summary to stdout
    #[arg(long)]
    pub json: bool,
}

pub(super) struct Selection {
    pub manifest: PathBuf,
    pub apps: Vec<App>,
    pub bin: PathBuf,
    pub sweep: Option<PathBuf>,
    locals: Vec<(String, PathBuf)>,
}

fn filter(raw: &str) -> BTreeSet<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_uppercase)
        .collect()
}

fn check_bin(path: &Path) -> Result<()> {
    if !path.is_file() {
        return Err(TaskError::new(format!(
            "xdev binary not found at {} (build it first or pass --xdev-bin)",
            path.display()
        )));
    }
    Ok(())
}

impl Options {
    pub(super) fn load(&self, host: &Host, gate: Gate) -> Result<Selection> {
        let path = |p: &Path| {
            if gate == Gate::One {
                resolve(host, p)
            } else {
                p.components()
                    .filter(|c| *c != std::path::Component::CurDir)
                    .collect()
            }
        };
        let manifest = path(&self.manifest);
        let apps = manifest::parse(&manifest::read(&manifest)?, gate)?;
        let bin = path(&self.xdev_bin);
        if gate == Gate::One {
            check_bin(&bin)?;
        }
        let mut locals: Vec<(String, PathBuf)> = Vec::new();
        for item in &self.local {
            let (id, dir) = item
                .split_once('=')
                .ok_or_else(|| TaskError::new(format!("expected ID=PATH, got {}", quoted(item))))?;
            let mut id = id.trim().to_owned();
            if gate == Gate::One {
                id = id.to_uppercase();
            }
            if id.is_empty() || dir.is_empty() {
                return Err(TaskError::new(format!(
                    "expected non-empty ID=PATH, got {}",
                    quoted(item)
                )));
            }
            if !apps.iter().any(|a| a.id == id) {
                return Err(TaskError::new(format!(
                    "unknown corpus ID passed to --local: {id}"
                )));
            }
            let path = resolve(host, Path::new(dir));
            if let Some((_, existing)) = locals.iter_mut().find(|(key, _)| *key == id) {
                *existing = path;
            } else {
                locals.push((id, path));
            }
        }
        let sweep = (!self.sweep_dir.is_empty()).then(|| resolve(host, Path::new(&self.sweep_dir)));
        Ok(Selection {
            manifest,
            apps,
            bin,
            sweep,
            locals,
        })
    }

    pub(super) fn output(
        &self,
        summary: &impl serde::Serialize,
        markdown: impl FnOnce() -> String,
        text: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        if self.json || !self.report_json.is_empty() {
            let json = serde_json::to_string_pretty(summary)
                .map_err(|e| TaskError::new(e.to_string()))?
                + "\n";
            if !self.report_json.is_empty() {
                report(Path::new(&self.report_json), &json)?;
            }
            if self.json {
                write!(io::stdout(), "{json}")?;
            }
        }
        if !self.report_md.is_empty() {
            report(Path::new(&self.report_md), &markdown())?;
        }
        if !self.json {
            text()?;
        }
        Ok(())
    }
}

impl Selection {
    pub(super) fn local(&self, id: &str) -> Option<&PathBuf> {
        self.locals
            .iter()
            .find(|(key, _)| key == id)
            .map(|(_, path)| path)
    }

    pub(super) fn select(&self, opts: &Options, gate: Gate, tier: &str) -> Result<Vec<&App>> {
        let ids = filter(&opts.ids);
        let unknown: Vec<_> = ids
            .iter()
            .filter(|id| !self.apps.iter().any(|app| app.id == **id))
            .cloned()
            .collect();
        if let Some(first) = unknown.first() {
            return Err(TaskError::new(match gate {
                Gate::Zero => format!("unknown corpus ID in --ids: {first}"),
                Gate::One => format!("unknown corpus ID(s) in --ids: {}", unknown.join(", ")),
            }));
        }
        let mut tiers = Vec::new();
        for t in tier.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if !matches!(t, "1" | "2" | "3") {
                return Err(TaskError::new(format!(
                    "invalid tier in --tier: {} (expected 1, 2, or 3)",
                    quoted(t)
                )));
            }
            tiers.push(t);
        }
        let buckets = filter(&opts.bucket);
        let matches = |a: &App| {
            (ids.is_empty() || ids.contains(&a.id))
                && (tiers.is_empty() || tiers.contains(&a.tier.to_string().as_str()))
                && (buckets.is_empty() || buckets.contains(a.bucket()))
        };
        let lookup = |id: &str| self.apps.iter().rev().find(|a| a.id == id);
        let selected: Vec<_> = if self.sweep.is_some()
            || gate == Gate::One && (!ids.is_empty() || !tiers.is_empty() || !buckets.is_empty())
        {
            self.apps
                .iter()
                .filter(|a| matches(a))
                .filter_map(|a| lookup(&a.id))
                .collect()
        } else {
            self.locals
                .iter()
                .filter_map(|(id, _)| lookup(id))
                .filter(|a| matches(a))
                .collect()
        };
        if !selected.is_empty() {
            check_bin(&self.bin)?;
        }
        for app in &selected {
            if app.id.contains('/') || matches!(app.id.as_str(), "." | "..") {
                return Err(TaskError::new(format!("invalid checkout ID: {}", app.id)));
            }
        }
        Ok(selected)
    }
}
