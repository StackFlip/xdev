//! Offline rehearsal of Gates 2 and 3 with mock tools.

use crate::{Host, Result, TaskError};

#[derive(Debug, clap::Args)]
pub(crate) struct Args {}

pub(crate) fn run(_args: &Args, _host: &Host) -> Result<bool> {
    Err(TaskError::new("not implemented"))
}
