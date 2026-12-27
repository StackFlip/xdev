//! Inspect recovery modes and check local firmware before any transfer.
use super::management::double_confirm;
use crate::context::Context;
use clap::{Args, Subcommand};
use std::path::{Path, PathBuf};
use xdev_device::error::{DeviceError, ErrorCode, Result};
use xdev_device::recovery;

#[derive(Debug, Args)]
pub(crate) struct Command {
    #[command(subcommand)]
    action: Action,
}
#[derive(Debug, Subcommand)]
enum Action {
    /// List Apple devices in recovery or DFU mode on Linux.
    Status,
    /// Reboot the paired device into recovery.
    Enter,
    /// Requires a raw USB transport.
    Exit,
    /// Requires a raw USB transport.
    Restart,
    /// Consult public signing information. This sends the product type to IPSW.me.
    SigningStatus {
        product: String,
        #[arg(long, required = true)]
        contact_ipsw_me: bool,
    },
    /// Check hardware and optionally a local IPSW. Update preserves data by default.
    Preflight {
        ipsw: Option<PathBuf>,
        #[arg(long, requires = "ipsw")]
        erase: bool,
        #[arg(long, requires = "ipsw")]
        contact_ipsw_me: bool,
    },
    /// Check an update. Transfer requires a raw USB transport.
    Update(Firmware),
    /// Check an erase restore. Transfer requires a raw USB transport.
    Restore(Firmware),
}
#[derive(Debug, Args)]
struct Firmware {
    ipsw: PathBuf,
    /// Allow live signing checks once the raw USB transport is available.
    #[arg(long, required = true)]
    contact_apple: bool,
    /// Allow an advisory catalogue lookup and checksum check.
    #[arg(long)]
    contact_ipsw_me: bool,
}
fn unavailable() -> DeviceError {
    DeviceError::new(
        ErrorCode::ServiceUnavailable,
        "Raw USB recovery transport is unavailable. No firmware was sent. Use Finder on macOS for recovery or restore.",
    )
}
pub(crate) async fn run(ctx: &Context<'_>, command: Command) -> Result<()> {
    let erase = matches!(&command.action, Action::Restore(_));
    let result = match command.action {
        Action::Status => {
            serde_json::json!({"devices":recovery::modes(Path::new("/sys/bus/usb/devices"))?})
        }
        Action::Enter => {
            ctx.confirm("Restart the device in recovery mode.")?;
            recovery::enter(&mut ctx.session().await?).await?;
            serde_json::json!({"recovery_requested":true})
        }
        Action::Exit | Action::Restart => {
            ctx.confirm("Reboot the recovery device.")?;
            return Err(unavailable());
        }
        Action::SigningStatus {
            product,
            contact_ipsw_me,
        } => {
            serde_json::json!({"source":"IPSW.me","signed":recovery::signed(&product,contact_ipsw_me)?})
        }
        Action::Preflight {
            ipsw,
            erase,
            contact_ipsw_me,
        } => {
            recovery::preflight(
                &mut ctx.session().await?,
                ipsw.as_deref(),
                erase,
                contact_ipsw_me,
            )
            .await?
        }
        Action::Restore(args) | Action::Update(args) => {
            if erase {
                double_confirm(ctx, "Erase all device data and reinstall iOS.")?;
            } else {
                ctx.confirm("Update iOS and restart the device.")?;
            }
            recovery::preflight(
                &mut ctx.session().await?,
                Some(&args.ipsw),
                erase,
                args.contact_ipsw_me,
            )
            .await?;
            return Err(unavailable());
        }
    };
    ctx.emit(&result, || result.to_string())
}
#[cfg(test)]
mod tests {
    use crate::Cli;
    use clap::Parser;
    #[test]
    fn arguments() {
        for args in [
            "status",
            "enter",
            "exit",
            "restart",
            "signing-status iPad1,1 --contact-ipsw-me",
            "preflight",
            "preflight file --erase",
            "update file --contact-apple",
            "restore file --contact-apple",
        ] {
            Cli::try_parse_from(["x", "recovery"].into_iter().chain(args.split_whitespace()))
                .unwrap();
        }
        assert!(Cli::try_parse_from(["x", "recovery", "signing-status", "iPad1,1"]).is_err());
    }
}
