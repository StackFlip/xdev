//! The human table and JSON report share the same ordered rows.

use super::{Args, Harness, Host, Result, TaskError};
use serde::Serialize;
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::Instant;

#[derive(Serialize)]
pub(super) struct Row {
    gate: &'static str,
    name: &'static str,
    status: &'static str,
    detail: String,
    elapsed_ms: u128,
}

fn elapsed(start: Instant) -> u128 {
    let ns = start.elapsed().as_nanos();
    let ms = ns / 1_000_000;
    let remainder = ns % 1_000_000;
    ms + u128::from(remainder > 500_000 || (remainder == 500_000 && ms % 2 == 1))
}

pub(super) fn row(
    gate: &'static str,
    name: &'static str,
    run: fn(&Harness) -> Result<String>,
    harness: &Harness,
) -> Row {
    let start = Instant::now();
    let (status, detail) = match run(harness) {
        Ok(detail) => ("PASS", detail),
        Err(error) => ("FAIL", error.to_string()),
    };
    Row {
        gate,
        name,
        status,
        detail,
        elapsed_ms: elapsed(start),
    }
}

#[derive(Serialize)]
pub(super) struct Summary {
    pub(super) ok: bool,
    harness: &'static str,
    xdev_bin: PathBuf,
    manifest: PathBuf,
    total_checks: usize,
    passed: usize,
    failed: usize,
    elapsed_ms: u128,
    results: Vec<Row>,
}

impl Summary {
    pub(super) fn new(harness: Harness, results: Vec<Row>, start: Instant) -> Self {
        let passed = results.iter().filter(|r| r.status == "PASS").count();
        let failed = results.len() - passed;
        Self {
            ok: failed == 0,
            harness: "gates_2_3_hermetic",
            xdev_bin: harness.binary,
            manifest: harness.manifest,
            total_checks: results.len(),
            passed,
            failed,
            elapsed_ms: elapsed(start),
            results,
        }
    }

    pub(super) fn emit(&self, args: &Args, host: &Host) -> Result<()> {
        let json =
            serde_json::to_string_pretty(self).map_err(|e| TaskError::new(e.to_string()))? + "\n";
        if let Some(path) = args.report_json.as_deref().filter(|p| !p.is_empty()) {
            let path = host.directory.join(path);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, &json)?;
        }
        let mut out = io::stdout().lock();
        if args.json {
            out.write_all(json.as_bytes())?;
            return Ok(());
        }
        writeln!(
            out,
            "{:<8} {:<34} {:<6} {:>8}  Detail",
            "Gate", "Check", "Status", "Elapsed"
        )?;
        writeln!(out, "{}", "-".repeat(110))?;
        for r in &self.results {
            writeln!(
                out,
                "{:<8} {:<34.34} {:<6} {:>6}ms  {}",
                r.gate, r.name, r.status, r.elapsed_ms, r.detail
            )?;
        }
        writeln!(
            out,
            "\nGates 2-3 Summary: {}/{} passed, {} failed ({}ms)",
            self.passed, self.total_checks, self.failed, self.elapsed_ms
        )?;
        for r in self.results.iter().filter(|r| r.status == "FAIL") {
            writeln!(io::stderr(), "FAIL {}.{}: {}", r.gate, r.name, r.detail)?;
        }
        Ok(())
    }
}
