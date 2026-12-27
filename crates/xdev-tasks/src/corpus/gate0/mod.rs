//! Validate the corpus and run the read-only checks in selection order.
mod checks;
mod pins;
use super::{
    Gate, Xdev,
    checkout::{Checkout, Git},
    manifest::{App, Kind, Mode, TIERS},
    selection::{Options, Selection},
};
use crate::{Host, Result, TaskError};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::thread;
use std::time::Instant;

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    #[command(flatten)]
    options: Box<Options>,
    /// Per-command timeout in seconds
    #[arg(long, default_value_t = 20, allow_negative_numbers = true)]
    timeout: i64,
    /// Concurrent shallow clones during --sweep-dir
    #[arg(long, default_value_t = 6, allow_negative_numbers = true)]
    jobs: i64,
    /// Only validate corpus manifest schema
    #[arg(long)]
    validate_only: bool,
    /// Write observed 40-char HEAD SHAs back to corpus.toml
    #[arg(long)]
    write_pins: bool,
    /// Run read-only auxiliary tool checks when declared
    #[arg(long)]
    aux_checks: bool,
}

#[derive(Serialize)]
struct Row<'a> {
    id: &'a str,
    bucket: &'static str,
    tier: i64,
    name: &'a str,
    path: String,
    head_sha: String,
    expected_kind: Kind,
    expected_gate0: Mode,
    detected_kind: String,
    files_hashed: Value,
    fingerprint: String,
    plan: &'static str,
    aux: String,
    status: &'static str,
    elapsed_ms: u128,
    error: Option<String>,
}

impl<'a> Row<'a> {
    fn check(app: &'a App, checkout: Result<Checkout>, xdev: &Xdev<'_>, aux: bool) -> Self {
        let mut row = Self {
            id: &app.id,
            bucket: app.bucket(),
            tier: app.tier,
            name: &app.name,
            path: "-".into(),
            head_sha: String::new(),
            expected_kind: app.kind,
            expected_gate0: app.mode,
            detected_kind: "-".into(),
            files_hashed: Value::from("-"),
            fingerprint: "-".into(),
            plan: "-",
            aux: "-".into(),
            status: "FAIL",
            elapsed_ms: 0,
            error: None,
        };
        match checkout {
            Err(e) => {
                row.detected_kind = "clone_error".into();
                row.error = Some(e.to_string());
            }
            Ok(c) => {
                let start = Instant::now();
                let dir = c.project.unwrap_or_default();
                row.path = dir.display().to_string();
                row.head_sha = c.head;
                let before = dir.join(".xdev").exists();
                if let Err(e) = checks::run(app, &dir, xdev, aux, &mut row) {
                    row.error = Some(e.to_string());
                } else {
                    row.status = "PASS";
                    if !before && dir.join(".xdev").exists() {
                        row.error = Some(format!(
                            "read-only Gate 0 violation: .xdev created inside {}",
                            row.path
                        ));
                    }
                }
                row.elapsed_ms = start.elapsed().as_micros().saturating_add(500) / 1000;
            }
        }
        row
    }
}

fn checkouts<'a>(
    apps: &[&'a App],
    selection: &Selection,
    args: &Args,
    host: &Host,
) -> Result<BTreeMap<&'a str, Result<Checkout>>> {
    let git = Git {
        host,
        timeout: args.options.clone_timeout.try_into().unwrap_or_default(),
    };
    let mut targets = BTreeMap::new();
    let mut pending = Vec::new();
    for &app in apps {
        if let Some(path) = selection.local(&app.id) {
            targets.insert(
                app.id.as_str(),
                Ok(Checkout {
                    project: Some(path.clone()),
                    head: git.head(path),
                }),
            );
        } else {
            pending.push(app);
        }
    }
    if let Some(sweep) = &selection.sweep {
        let jobs = usize::try_from(args.jobs)
            .unwrap_or(1)
            .max(1)
            .min(pending.len());
        let queue = std::sync::Mutex::new(pending.into_iter());
        let worker = || {
            let mut completed = Vec::new();
            for _ in 0..apps.len() {
                let Some(app) = queue.lock().ok().and_then(|mut q| q.next()) else {
                    break;
                };
                completed.push((app.id.as_str(), git.sweep(sweep, app, args.options.pinned)));
            }
            completed
        };
        thread::scope(|scope| -> Result<()> {
            let mut workers = Vec::new();
            for _ in 0..jobs {
                workers.push(scope.spawn(worker));
            }
            for worker in workers {
                targets.extend(
                    worker
                        .join()
                        .map_err(|_| TaskError::new("checkout worker failed"))?,
                );
            }
            Ok(())
        })?;
    }
    Ok(targets)
}

#[derive(Serialize)]
struct Summary<'a> {
    ok: bool,
    manifest: &'a std::path::Path,
    total_apps: usize,
    tier_counts: BTreeMap<i64, usize>,
    local_checked: usize,
    local_passed: usize,
    local_failed: usize,
    pins_written: usize,
    results: Vec<Row<'a>>,
}

pub(super) fn run(args: &Args, host: &Host) -> Result<bool> {
    let selection = args.options.load(host, Gate::Zero)?;
    let apps = if args.validate_only {
        vec![]
    } else {
        selection.select(&args.options, Gate::Zero, "")?
    };
    let xdev = Xdev {
        host,
        bin: &selection.bin,
        timeout: args.timeout.try_into().unwrap_or_default(),
        gate: Gate::Zero,
    };
    let mut targets = checkouts(&apps, &selection, args, host)?;
    let mut results = Vec::new();
    for app in apps {
        let target = targets
            .remove(app.id.as_str())
            .ok_or_else(|| TaskError::new("missing checkout result"))?;
        results.push(Row::check(app, target, &xdev, args.aux_checks));
    }
    let pins_written = if args.write_pins {
        pins::write(&selection.manifest, &results)?
    } else {
        0
    };
    let failed = results.iter().filter(|r| r.status != "PASS").count();
    let summary = Summary {
        ok: failed == 0,
        manifest: &selection.manifest,
        total_apps: selection.apps.len(),
        tier_counts: TIERS.into(),
        local_checked: results.len(),
        local_passed: results.len() - failed,
        local_failed: failed,
        pins_written,
        results,
    };
    args.options
        .output(&summary, || markdown(&summary.results), || text(&summary))?;
    Ok(summary.ok)
}

fn markdown(rows: &[Row<'_>]) -> String {
    use std::fmt::Write as _;
    let mut md = String::from(
        "| ID | Name | SHA | Kind | Files | Fingerprint | Plan | Aux | Status | Elapsed ms |\n| :--- | :--- | :--- | :--- | ---: | :--- | :--- | :--- | :---: | ---: |\n",
    );
    for r in rows {
        let sha = if r.head_sha.is_empty() {
            "-"
        } else {
            &r.head_sha
        };
        writeln!(
            md,
            "| `{}` | {} | `{sha:.10}` | `{}` | {} | `{}` | {} | {} | **{}** | {} |",
            r.id,
            r.name,
            r.detected_kind,
            super::string(&r.files_hashed),
            r.fingerprint,
            r.plan,
            r.aux,
            r.status,
            r.elapsed_ms
        )
        .ok();
    }
    md
}

fn text(s: &Summary<'_>) -> Result<()> {
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "corpus manifest OK: {} apps (Tier 1=12, Tier 2=36, Tier 3=24)",
        s.total_apps
    )?;
    if !s.results.is_empty() {
        writeln!(
            out,
            "\n{:<4} {:<24} {:<18} {:>6} {:<12} {:<14} {:<14} {:<6} {:>8}",
            "ID", "Name", "Kind", "Files", "Fingerprint", "Plan", "Aux", "Status", "Elapsed"
        )?;
        writeln!(out, "{}", "-".repeat(116))?;
        for r in &s.results {
            writeln!(
                out,
                "{:<4} {:<24.24} {:<18.18} {:>6} {:<12} {:<14.14} {:<14.14} {:<6} {:>6}ms",
                r.id,
                r.name,
                r.detected_kind,
                super::string(&r.files_hashed),
                r.fingerprint,
                r.plan,
                r.aux,
                r.status,
                r.elapsed_ms
            )?;
        }
        writeln!(
            out,
            "\nSummary: {}/{} passed, {} failed",
            s.local_passed, s.local_checked, s.local_failed
        )?;
        for r in s.results.iter().filter(|r| r.status != "PASS") {
            writeln!(
                io::stderr(),
                "FAIL {} ({}): {}",
                r.id,
                r.name,
                r.error.as_deref().unwrap_or("None")
            )?;
        }
    }
    Ok(())
}
