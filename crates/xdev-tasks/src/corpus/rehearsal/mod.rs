//! Offline rehearsal of Gates 2 and 3 with mock tools.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::{Host, Result, TaskError, process};
use serde_json::Value;

macro_rules! check {
    ($condition:expr, $($message:tt)*) => {
        if !($condition) {
            return Err(crate::TaskError::new(format!($($message)*)));
        }
    };
}

mod fixtures;
mod gate2;
mod gate3;
mod report;

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    /// Path to xdev binary
    #[arg(long, default_value = "./target/debug/xdev")]
    xdev_bin: PathBuf,
    /// Path to corpus.toml
    #[arg(long, default_value = "corpus/corpus.toml")]
    manifest: PathBuf,
    /// Emit JSON summary to stdout
    #[arg(long)]
    json: bool,
    /// Write JSON summary report to this path
    #[arg(long)]
    report_json: Option<String>,
}

struct Harness {
    binary: PathBuf,
    manifest: PathBuf,
    app: PathBuf,
    root: PathBuf,
}

struct Reply {
    raw: String,
    data: Value,
}

impl Reply {
    fn field(&self, pointer: &str) -> Result<&Value> {
        self.data
            .pointer(pointer)
            .ok_or_else(|| TaskError::new(format!("missing {pointer} in {}", self.data)))
    }

    fn path(&self, pointer: &str) -> Result<&Path> {
        self.field(pointer)?
            .as_str()
            .map(Path::new)
            .ok_or_else(|| TaskError::new(format!("invalid path at {pointer}")))
    }
}

impl Harness {
    fn ok(&self, args: &[&str]) -> Result<Reply> {
        self.invoke(args, true)
    }

    fn rejected(&self, args: &[&str]) -> Result<Reply> {
        self.invoke(args, false)
    }

    fn invoke(&self, args: &[&str], success: bool) -> Result<Reply> {
        let mut command = fixtures::command(&self.root, &self.binary);
        command.args(args).arg("--json");
        let output = process::capture(&mut command, Duration::from_secs(30))?;
        let cmd = format!("{} {} --json", self.binary.display(), args.join(" "));
        if success {
            check!(
                output.status.success(),
                "command failed ({}): {cmd}\nstdout={}\nstderr={}",
                output.status,
                output.stdout,
                output.stderr
            );
        } else {
            check!(
                !output.status.success(),
                "expected non-zero exit for {cmd}, got 0: {}",
                output.stdout
            );
        }
        check!(
            output.stderr.is_empty(),
            "expected empty stderr in --json mode for {cmd}, got: {:?}",
            output.stderr
        );
        let raw = output.stdout.trim().to_owned();
        check!(
            !raw.is_empty(),
            "empty stdout from {cmd} ({})",
            output.status
        );
        let data: Value = serde_json::from_str(&raw).map_err(|e| {
            TaskError::new(format!("invalid JSON from {cmd}: {e}\nstdout={raw:.400}"))
        })?;
        check!(data.is_object(), "expected JSON object from {cmd}");
        Ok(Reply { raw, data })
    }
}

fn read(path: &Path) -> Result<String> {
    const LIMIT: u64 = 4 * 1024 * 1024;
    let mut text = String::new();
    fs::File::open(path)?
        .take(LIMIT + 1)
        .read_to_string(&mut text)?;
    check!(
        text.len() as u64 <= LIMIT,
        "{} exceeds {LIMIT} bytes",
        path.display()
    );
    Ok(text)
}

fn resolve(host: &Host, path: &Path) -> PathBuf {
    if let (Ok(suffix), Some(home)) = (path.strip_prefix("~"), host.var("HOME")) {
        return Path::new(home).join(suffix);
    }
    host.directory.join(path)
}

fn rehearse(args: &Args, host: &Host) -> Result<report::Summary> {
    let binary = resolve(host, &args.xdev_bin);
    check!(
        binary.is_file(),
        "xdev binary not found at {} (build it first or pass --xdev-bin)",
        binary.display()
    );
    let manifest = resolve(host, &args.manifest);
    check!(
        manifest.is_file(),
        "corpus manifest not found at {}",
        manifest.display()
    );
    let start = Instant::now();
    let temp = tempfile::Builder::new().prefix("gates-2-3-").tempdir()?;
    let root = temp.path().canonicalize()?;
    let harness = Harness {
        binary: binary.canonicalize()?,
        manifest: manifest.canonicalize()?,
        app: fixtures::setup(&root)?,
        root,
    };
    let mut results = Vec::new();
    for (gate, checks) in [("gate_2", gate2::CHECKS), ("gate_3", gate3::CHECKS)] {
        for &(name, run) in checks {
            results.push(report::row(gate, name, run, &harness));
        }
    }
    temp.close()?;
    Ok(report::Summary::new(harness, results, start))
}

type Check = (&'static str, fn(&Harness) -> Result<String>);

pub(crate) fn run(args: &Args, host: &Host) -> Result<bool> {
    let summary = rehearse(args, host)?;
    summary.emit(args, host)?;
    Ok(summary.ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrong_answers_and_missing_targets_fail_every_row() {
        let dir = tempfile::tempdir().unwrap();
        let host = Host {
            directory: dir.path().into(),
            env: std::collections::BTreeMap::new(),
        };
        fixtures::write_exec(
            &dir.path().join("wrong"),
            r#"#!/bin/sh
pwd > "${0%/*}/workdir"
echo '{}'
"#,
        )
        .unwrap();
        fs::write(dir.path().join("manifest"), "app = []").unwrap();
        let args = Args {
            xdev_bin: "wrong".into(),
            manifest: "manifest".into(),
            json: true,
            report_json: None,
        };
        let summary = rehearse(&args, &host).unwrap();
        let json = serde_json::to_value(&summary).unwrap();
        assert_eq!(json["failed"], 15);
        assert_eq!(json["results"].as_array().unwrap().len(), 15);
        for row in json["results"].as_array().unwrap() {
            assert_eq!(row["status"], "FAIL");
            assert_ne!(row["detail"].as_str().unwrap(), "");
        }
        assert!(!summary.ok);
        let workdir = fs::read_to_string(dir.path().join("workdir")).unwrap();
        assert!(!Path::new(workdir.trim_end()).exists());
    }

    #[test]
    fn every_command_must_return_one_json_object_with_the_expected_status() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("xdev");
        fixtures::write_exec(
            &binary,
            r#"#!/bin/sh
set -eu
test "$2" = --json
test "$HOME" = "$PWD/home"
test "$USBMUXD_SOCKET_ADDRESS" = "$PWD/absent/usbmuxd"
test ! -e "$USBMUXD_SOCKET_ADDRESS"
case "$1" in
    success) echo '{}' ;;
    rejected) echo '{}'; exit 1 ;;
    noisy) echo '{}'; echo warning >&2 ;;
    empty) exit 0 ;;
    malformed) echo '{}{}' ;;
    array) echo '[]' ;;
esac
"#,
        )
        .unwrap();
        let harness = Harness {
            binary,
            manifest: dir.path().join("manifest"),
            app: dir.path().join("app"),
            root: dir.path().canonicalize().unwrap(),
        };
        harness.ok(&["success"]).unwrap();
        harness.rejected(&["rejected"]).unwrap();
        assert!(harness.rejected(&["success"]).is_err());
        for command in ["rejected", "noisy", "empty", "malformed", "array"] {
            assert!(harness.ok(&[command]).is_err(), "{command}");
        }
    }
}
