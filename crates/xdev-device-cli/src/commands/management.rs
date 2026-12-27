//! Manage profiles, activation state, and supervision.

use clap::Args;
use xdev_device::error::{DeviceError, ErrorCode, Result};

use crate::context::Context;

/// Arguments of `manage`.
#[derive(Debug, Args)]
pub(crate) struct Command {}

pub(crate) async fn run(ctx: &Context<'_>, _command: Command) -> Result<()> {
    ctx.session().await?;
    Err(DeviceError::new(
        ErrorCode::Unimplemented,
        "`manage` is not implemented",
    ))
}
