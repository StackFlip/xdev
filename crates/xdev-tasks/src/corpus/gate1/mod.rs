//! Gate 1 probes the host once and builds selected apps sequentially.
mod checks;
mod probe;
mod stubs;
use super::{
    Gate, Xdev,
    checkout::{Checkout, Git},
    manifest::{App, Kind},
    resolve,
    selection::{Options, Selection},
};
use crate::{Host, Result};
use probe::Probe;
use serde::Serialize;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    #[command(flatten)]
    options: Box<Options>,
    /// Isolated root directory for `XDEV_BUILD_DIR=<build-root>/<ID>`
    #[arg(long, default_value = "/tmp/xdev-corpus-build")]
    build_root: PathBuf,
    /// Comma-separated tier numbers (1, 2, 3)
    #[arg(long, default_value = "")]
    tier: String,
    /// Per-command timeout in seconds
    #[arg(long, default_value_t = 300, allow_negative_numbers = true)]
    timeout: i64,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum Status {
    Pass,
    Quarantine,
    SkipToolchain,
    Fail,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Quarantine => "QUARANTINE",
            Self::SkipToolchain => "SKIP_TOOLCHAIN",
            Self::Fail => "FAIL",
        }
    }
}

type Verdict = (Status, String);

#[derive(Serialize)]
struct Row<'a> {
    id: &'a str,
    bucket: &'static str,
    tier: i64,
    name: &'a str,
    project_kind: Kind,
    path: String,
    head_sha: String,
    build_dir: PathBuf,
    checks: Vec<String>,
    app_bundle: Option<String>,
    status: Status,
    reason: String,
    elapsed_ms: u128,
}

struct Runner<'a> {
    args: &'a Args,
    selection: &'a Selection,
    xdev: Xdev<'a>,
    probe: Probe,
    root: PathBuf,
}

impl Runner<'_> {
    fn checkout(&self, app: &App, skip: bool) -> Result<Checkout> {
        let opts = &self.args.options;
        let git = Git {
            host: self.xdev.host,
            timeout: opts.clone_timeout.try_into().unwrap_or_default(),
        };
        if let Some(dir) = self.selection.local(&app.id) {
            let head = if dir.join(".git").exists()
                || dir.parent().is_some_and(|p| p.join(".git").exists())
            {
                git.head(dir)
            } else {
                String::new()
            };
            return Ok(Checkout {
                project: Some(dir.clone()),
                head,
            });
        }
        if let Some(sweep) = &self.selection.sweep {
            let repo = sweep.join("repos").join(&app.id);
            if repo.join(".git").exists() && (skip || !opts.pinned) {
                let head = git.head(&repo);
                let dir = if app.subdir.is_empty() {
                    repo
                } else {
                    repo.join(&app.subdir)
                };
                return Ok(Checkout {
                    project: dir.is_dir().then_some(dir),
                    head,
                });
            }
            if !skip {
                return git.sweep(sweep, app, opts.pinned);
            }
        }
        Ok(Checkout::default())
    }

    fn execute<'a>(&self, app: &'a App) -> Row<'a> {
        let skip = self.probe.skip(app.kind);
        let checkout = self.checkout(app, skip.is_some());
        let start = Instant::now();
        let build_dir = resolve(self.xdev.host, &self.root.join(&app.id));
        let mut row = Row {
            id: &app.id,
            bucket: app.bucket(),
            tier: app.tier,
            name: &app.name,
            project_kind: app.kind,
            path: "-".into(),
            head_sha: String::new(),
            build_dir,
            checks: vec![],
            app_bundle: None,
            status: Status::Fail,
            reason: String::new(),
            elapsed_ms: 0,
        };
        let checkout = match checkout {
            Err(e) => {
                row.reason = format!("clone error: {e}");
                return row;
            }
            Ok(c) => c,
        };
        row.head_sha = checkout.head;
        let project = checkout.project.as_deref();
        if let Some(path) = project {
            row.path = path.display().to_string();
        }
        if let Some(reason) = skip {
            row.status = Status::SkipToolchain;
            row.reason = reason;
        } else if !row.build_dir.starts_with(&self.root) {
            row.reason = format!(
                "build directory escaped build root: {}",
                row.build_dir.display()
            );
        } else {
            let had = project.is_some_and(|p| p.join(".xdev").exists());
            let host = self.app_host(&row.build_dir);
            let xdev = Xdev {
                host: &host,
                ..self.xdev.clone()
            };
            (row.status, row.reason) = checks::run(app, project, &xdev, &self.probe, &mut row)
                .unwrap_or_else(|e| (Status::Fail, e.to_string()));
            if !had && project.is_some_and(|p| p.join(".xdev").exists()) {
                row.status = Status::Fail;
                row.reason = format!("isolation violation: .xdev created inside {}", row.path);
            }
        }
        row.elapsed_ms = start.elapsed().as_micros().saturating_add(500) / 1000;
        row
    }

    fn app_host(&self, dir: &Path) -> Host {
        let mut host = self.xdev.host.clone();
        host.env
            .insert("XDEV_BUILD_DIR".into(), dir.display().to_string());
        if let Some(parent) = self.probe.swift().and_then(|s| Path::new(s).parent()) {
            let parent = parent.to_string_lossy();
            let path = host.var("PATH").unwrap_or_default();
            if !path.split(':').any(|p| p == parent) {
                let joined = if path.is_empty() {
                    parent.into_owned()
                } else {
                    format!("{parent}:{path}")
                };
                host.env.insert("PATH".into(), joined);
            }
        }
        host
    }
}

#[derive(Serialize)]
struct Summary<'a> {
    ok: bool,
    gate: &'static str,
    manifest: &'a Path,
    build_root: &'a Path,
    probe: &'a Probe,
    checked: usize,
    counts: std::collections::BTreeMap<&'static str, usize>,
    results: Vec<Row<'a>>,
}

pub(super) fn run(args: &Args, host: &Host) -> Result<bool> {
    let selection = args.options.load(host, Gate::One)?;
    let apps = selection.select(&args.options, Gate::One, &args.tier)?;
    let xdev = Xdev {
        host,
        bin: &selection.bin,
        timeout: args.timeout.try_into().unwrap_or_default(),
        gate: Gate::One,
    };
    let probe = probe::probe(&xdev)?;
    let runner = Runner {
        args,
        selection: &selection,
        xdev,
        probe,
        root: resolve(host, &args.build_root),
    };
    let results: Vec<_> = apps.into_iter().map(|app| runner.execute(app)).collect();
    let counts = [
        Status::Pass,
        Status::Quarantine,
        Status::SkipToolchain,
        Status::Fail,
    ]
    .map(|status| {
        (
            status.label(),
            results.iter().filter(|r| r.status == status).count(),
        )
    });
    let summary = Summary {
        ok: results.iter().all(|r| r.status != Status::Fail),
        gate: "gate_1",
        manifest: &selection.manifest,
        build_root: &runner.root,
        probe: &runner.probe,
        checked: results.len(),
        counts: counts.into(),
        results,
    };
    args.options
        .output(&summary, || markdown(&summary.results), || text(&summary))?;
    Ok(summary.ok)
}

fn markdown(rows: &[Row<'_>]) -> String {
    use std::fmt::Write as _;
    let mut md = String::from(
        "| ID | Name | Kind | Tier | Status | Checks | Reason | Elapsed ms |\n| :--- | :--- | :--- | :---: | :---: | :--- | :--- | ---: |\n",
    );
    for r in rows {
        let checks = if r.checks.is_empty() {
            "-".into()
        } else {
            r.checks.join(", ")
        };
        let reason = if r.reason.is_empty() {
            "-".into()
        } else {
            r.reason.replace('|', "/")
        };
        writeln!(
            md,
            "| `{}` | {} | `{}` | {} | **{}** | {checks} | {reason} | {} |",
            r.id,
            r.name,
            r.project_kind.name(),
            r.tier,
            r.status.label(),
            r.elapsed_ms
        )
        .ok();
    }
    md
}

fn text(s: &Summary<'_>) -> Result<()> {
    let mut out = io::stdout().lock();
    let has = |name: &str| if s.probe.has(name) { "yes" } else { "no" };
    writeln!(
        out,
        "Gate 1 toolchain probe: swift={}, darwin_sdk={}, swbuild={}, flutter={}, gradle={}, cargo_ios={}, dotnet={}",
        has("has_swift"),
        has("has_darwin_sdk"),
        has("has_swbuild"),
        has("has_flutter"),
        has("has_gradle"),
        has("has_rust_ios_target"),
        has("has_dotnet")
    )?;
    if !s.results.is_empty() {
        writeln!(
            out,
            "\n{:<4} {:<26} {:<20} {:<14} Reason",
            "ID", "Name", "Kind", "Status"
        )?;
        writeln!(out, "{}", "-".repeat(108))?;
        for r in &s.results {
            writeln!(
                out,
                "{:<4} {:<26.26} {:<20.20} {:<14} {:.42}",
                r.id,
                r.name,
                r.project_kind.name(),
                r.status.label(),
                r.reason
            )?;
        }
    }
    write!(out, "\nGate 1 Summary: checked={}", s.checked)?;
    for key in ["PASS", "QUARANTINE", "SKIP_TOOLCHAIN", "FAIL"] {
        write!(
            out,
            " {key}={}",
            s.counts.get(key).copied().unwrap_or_default()
        )?;
    }
    writeln!(out)?;
    for r in s.results.iter().filter(|r| r.status == Status::Fail) {
        writeln!(io::stderr(), "FAIL {} ({}): {}", r.id, r.name, r.reason)?;
    }
    Ok(())
}
