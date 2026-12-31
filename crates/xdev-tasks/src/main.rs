//! Release and corpus tasks for this repository.
//!
//! `just`, CI and the wrappers in `scripts/` start this program. It is never shipped.

#![forbid(unsafe_code)]

mod corpus;
mod process;
mod release;

use std::fmt;
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

/// A failure with a message for the person who ran the task.
#[derive(Debug)]
struct TaskError(String);

impl TaskError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for TaskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TaskError {}

impl From<io::Error> for TaskError {
    fn from(error: io::Error) -> Self {
        Self(error.to_string())
    }
}

type Result<T> = std::result::Result<T, TaskError>;

/// What the process around a task provides, read once at the start.
#[derive(Clone)]
struct Host {
    /// The folder the task was started in. Relative arguments refer to it.
    directory: PathBuf,
    /// All environment variables that are valid Unicode.
    env: std::collections::BTreeMap<String, String>,
}

impl fmt::Debug for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Host")
            .field("directory", &self.directory)
            .finish_non_exhaustive()
    }
}

impl Host {
    fn var(&self, name: &str) -> Option<&str> {
        self.env.get(name).map(String::as_str)
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "xdev-tasks",
    about = "Release and corpus tasks for the xdev repository"
)]
struct Cli {
    #[command(subcommand)]
    task: Task,
}

#[derive(Debug, Subcommand)]
enum Task {
    #[command(flatten)]
    Release(release::Task),
    #[command(flatten)]
    Corpus(corpus::Task),
}

#[expect(
    clippy::disallowed_methods,
    reason = "binary entry point reads the folder and environment once"
)]
fn host() -> Result<Host> {
    Ok(Host {
        directory: std::env::current_dir()?,
        env: std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
            .filter(|(key, _)| !added_by_cargo(key))
            .collect(),
    })
}

/// `cargo run` describes this crate and its toolchain in the environment. The builds that a task
/// starts belong to other projects, which choose their own toolchain.
fn added_by_cargo(key: &str) -> bool {
    matches!(
        key,
        "CARGO"
            | "CARGO_BIN_NAME"
            | "CARGO_CRATE_NAME"
            | "CARGO_PRIMARY_PACKAGE"
            | "RUSTUP_TOOLCHAIN"
            | "RUST_RECURSION_COUNT"
    ) || key.starts_with("CARGO_MANIFEST_")
        || key.starts_with("CARGO_PKG_")
}

/// Runs the task. `false` means that it finished, but its checks did not pass.
fn run(cli: Cli) -> Result<bool> {
    let host = host()?;
    match cli.task {
        Task::Release(task) => release::run(task, &host),
        Task::Corpus(task) => corpus::run(task, &host),
    }
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            // Nothing is left to report to if stderr is closed.
            writeln!(io::stderr(), "xdev-tasks: {error}").ok();
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::added_by_cargo;

    #[test]
    fn keeps_the_settings_of_the_caller() {
        for key in ["RUSTUP_TOOLCHAIN", "CARGO_MANIFEST_DIR", "CARGO_PKG_NAME"] {
            assert!(added_by_cargo(key), "{key}");
        }
        for key in ["PATH", "CARGO_HOME", "CARGO_TARGET_DIR", "CARGO_BUILD_JOBS"] {
            assert!(!added_by_cargo(key), "{key}");
        }
    }
}
