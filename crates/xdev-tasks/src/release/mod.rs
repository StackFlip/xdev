//! Release notes, packaging and release metadata.

use clap::Subcommand;

use crate::{Host, Result, TaskError};

#[derive(Debug, Subcommand)]
pub(crate) enum Task {
    /// Check CHANGELOG.md and write the notes of a release
    ReleaseNotes,
}

pub(crate) fn run(task: Task, _host: &Host) -> Result<bool> {
    match task {
        Task::ReleaseNotes => Err(TaskError::new("not implemented")),
    }
}
