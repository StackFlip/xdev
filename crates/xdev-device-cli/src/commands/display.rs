//! Take screenshots, stream the screen, and send input.

use clap::Args;
use xdev_device::error::{DeviceError, ErrorCode, Result};

use crate::context::Context;

/// Arguments of `display`.
#[derive(Debug, Args)]
pub(crate) struct Command {}

pub(crate) async fn run(ctx: &Context<'_>, _command: Command) -> Result<()> {
    ctx.session().await?;
    Err(DeviceError::new(
        ErrorCode::Unimplemented,
        "`display` is not implemented",
    ))
}
