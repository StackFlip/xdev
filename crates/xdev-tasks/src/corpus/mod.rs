//! Qualification of `xdev` against the open source apps in `corpus/corpus.toml`.

mod rehearsal;

use clap::Subcommand;

use crate::{Host, Result, TaskError};

#[derive(Debug, Subcommand)]
pub(crate) enum Task {
    /// Validate the corpus manifest and run the read-only checks of Gate 0
    CorpusGate0,
    /// Build the corpus apps for Gate 1
    CorpusGate1,
    /// Rehearse Gates 2 and 3 offline with mock tools
    CorpusRehearsal(rehearsal::Args),
}

pub(crate) fn run(task: Task, host: &Host) -> Result<bool> {
    match task {
        Task::CorpusGate0 | Task::CorpusGate1 => Err(TaskError::new("not implemented")),
        Task::CorpusRehearsal(args) => rehearsal::run(&args, host),
    }
}
