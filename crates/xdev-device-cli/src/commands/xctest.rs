//! Run `XCTest` bundles and `WebDriverAgent`.

use clap::Args;
use xdev_device::error::{DeviceError, ErrorCode, Result};

use crate::context::Context;

/// Arguments of `test`.
#[derive(Debug, Args)]
pub(crate) struct Command {}

pub(crate) async fn run(ctx: &Context<'_>, _command: Command) -> Result<()> {
    ctx.session().await?;
    Err(DeviceError::new(
        ErrorCode::Unimplemented,
        "`test` is not implemented",
    ))
}
