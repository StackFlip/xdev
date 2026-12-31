//! Qualification of `xdev` against the open source apps in `corpus/corpus.toml`.

mod checkout;
mod gate0;
mod gate1;
mod manifest;
mod rehearsal;
mod selection;

use crate::{Host, Result, TaskError, process};
use clap::Subcommand;
use serde_json::Value;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::Duration;

#[derive(Debug, Subcommand)]
pub(crate) enum Task {
    /// Validate the corpus manifest and run the read-only checks of Gate 0
    #[command(args_override_self = true)]
    CorpusGate0(gate0::Args),
    /// Build the corpus apps for Gate 1
    #[command(args_override_self = true)]
    CorpusGate1(gate1::Args),
    /// Rehearse Gates 2 and 3 offline with mock tools
    CorpusRehearsal(rehearsal::Args),
}

pub(crate) fn run(task: Task, host: &Host) -> Result<bool> {
    match task {
        Task::CorpusGate0(args) => gate_result(gate0::run(&args, host)),
        Task::CorpusGate1(args) => gate_result(gate1::run(&args, host)),
        Task::CorpusRehearsal(args) => rehearsal::run(&args, host),
    }
}

fn gate_result(result: Result<bool>) -> Result<bool> {
    match result {
        Err(error) => {
            writeln!(io::stderr(), "{error}")?;
            Ok(false)
        }
        success => success,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    Zero,
    One,
}

fn quoted(s: &str) -> String {
    let q = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let escaped = s
        .replace('\\', "\\\\")
        .replace(q, &format!("\\{q}"))
        .replace('\n', "\\n")
        .replace('\t', "\\t")
        .replace('\r', "\\r");
    format!("{q}{escaped}{q}")
}

fn repr(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(s) => quoted(s),
        Value::Number(n) => n.to_string(),
        Value::Array(v) => format!("[{}]", v.iter().map(repr).collect::<Vec<_>>().join(", ")),
        Value::Object(m) => format!(
            "{{{}}}",
            m.iter()
                .map(|(k, v)| format!("{}: {}", quoted(k), repr(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn string(value: &Value) -> String {
    value.as_str().map_or_else(|| repr(value), String::from)
}

fn get<'a>(v: &'a Value, key: &str) -> &'a Value {
    v.get(key).unwrap_or(&Value::Null)
}

fn code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status
            .code()
            .unwrap_or_else(|| -status.signal().unwrap_or(1))
    }
    #[cfg(not(unix))]
    status.code().unwrap_or(-1)
}

#[derive(Clone)]
struct Xdev<'a> {
    host: &'a Host,
    bin: &'a Path,
    timeout: u64,
    gate: Gate,
}

impl Xdev<'_> {
    fn call(&self, args: &[&str]) -> Result<(i32, Value)> {
        self.at(args, &self.host.directory)
    }
    fn at(&self, args: &[&str], cwd: &Path) -> Result<(i32, Value)> {
        let cmd = format!("{} {}", self.bin.display(), args.join(" "));
        let mut command = Command::new(self.bin);
        command
            .env_clear()
            .envs(&self.host.env)
            .current_dir(cwd)
            .args(args);
        let output =
            process::capture(&mut command, Duration::from_secs(self.timeout)).map_err(|e| {
                if e.0.contains(" timed out after ") {
                    let prefix = if self.gate == Gate::Zero {
                        "command "
                    } else {
                        ""
                    };
                    TaskError::new(format!("{prefix}timed out after {}s: {cmd}", self.timeout))
                } else {
                    e
                }
            })?;
        let rc = code(output.status);
        let raw = output.stdout.trim();
        if raw.is_empty() {
            let stderr = output.stderr.trim();
            let limit = if self.gate == Gate::Zero {
                stderr.len()
            } else {
                300
            };
            return Err(TaskError::new(format!(
                "empty stdout from {cmd} (rc={rc}, stderr={stderr:.limit$})"
            )));
        }
        let value: Value = serde_json::from_str(raw).map_err(|e| {
            let (sep, limit) = if self.gate == Gate::Zero {
                ("\n", 400)
            } else {
                (" | ", 300)
            };
            TaskError::new(format!(
                "invalid JSON from {cmd} (rc={rc}): {e}{sep}stdout={raw:.limit$}"
            ))
        })?;
        if !value.is_object() {
            return Err(TaskError::new(format!("expected JSON object from {cmd}")));
        }
        Ok((rc, value))
    }
}

fn resolve(host: &Host, path: &Path) -> PathBuf {
    let path = match (path.strip_prefix("~"), host.var("HOME")) {
        (Ok(rest), Some(home)) => Path::new(home).join(rest),
        _ => host.directory.join(path),
    };
    // Dry runs can return paths that have not been created yet.
    let mut resolved = PathBuf::new();
    for component in path.components() {
        if component == std::path::Component::ParentDir {
            resolved.pop();
        } else {
            resolved.push(component);
            if let Ok(real) = resolved.canonicalize() {
                resolved = real;
            }
        }
    }
    resolved
}

fn report(path: &Path, contents: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, contents)?;
    Ok(())
}

#[cfg(test)]
#[cfg(unix)]
mod tests;
