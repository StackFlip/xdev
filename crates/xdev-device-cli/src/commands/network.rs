//! Capture packets and simulate network conditions.

use clap::Args;
use xdev_device::error::{DeviceError, ErrorCode, Result};

use crate::context::Context;

/// Arguments of `network`.
#[derive(Debug, Args)]
pub(crate) struct Command {}

pub(crate) async fn run(ctx: &Context<'_>, _command: Command) -> Result<()> {
    ctx.session().await?;
    Err(DeviceError::new(
        ErrorCode::Unimplemented,
        "`network` is not implemented",
    ))
}
