//! Inspect and prepare developer images from the owner's Xcode installation.

use std::path::PathBuf;

use clap::{Args, Subcommand};
use xdev_device::error::Result;
use xdev_device::images::{
    self, Options,
    diagnostics::{self, Nonce},
};
use xdev_device::version::OsVersion;

use crate::context::Context;

#[derive(Debug, Args)]
pub(crate) struct Command {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Check Developer Mode, lock state, images and services without changing anything
    Status,
    /// List developer images known to both the image mounter and cryptexd
    List,
    #[command(flatten)]
    Diagnostic(Diagnostic),
    /// Mount from a folder or an Xcode archive (archives need 7zz or 7z)
    Mount {
        path: PathBuf,
        /// Require the Cryptex1 image on a capable device from iOS 26.4
        #[arg(long)]
        cryptex: bool,
        /// Allow Apple to receive the ECID, chip and board identifiers and nonce for signing
        #[arg(long)]
        personalize: bool,
    },
    /// Remove the installed developer image, interrupting developer services
    Unmount,
    /// Mount a local image if needed and check again for developer services
    Ensure {
        /// Use Xcode.app, Xcode.xip, `iOS_DDI.dmg` (archives need 7-Zip), `DeviceSupport` or Restore
        #[arg(long)]
        image: Option<PathBuf>,
        /// Look here before the standard Xcode locations
        #[arg(long)]
        cache: Option<PathBuf>,
        /// Allow Apple to receive the ECID, chip and board identifiers and nonce for signing
        #[arg(long)]
        personalize: bool,
    },
    /// Inspect or request Developer Mode on iOS 16 or newer
    Devmode {
        #[command(subcommand)]
        action: Mode,
    },
}

#[derive(Debug, Subcommand)]
enum Diagnostic {
    /// Check signing inputs without printing identifiers, nonces or tickets
    Probe {
        /// Query a cached personalization manifest by image SHA-384 (96 hex digits)
        #[arg(long,value_parser=digest,conflicts_with="handle")]
        digest: Option<[u8; 48]>,
        /// Query the cryptex service with the DDI nonce domain handle
        #[arg(long)]
        handle: Option<u64>,
    },
    /// Check the remote storage mounter bridge
    Bridge,
    /// Regenerate a nonce, which may invalidate signing tickets (requires --yes)
    RollNonce {
        /// Ask the image mounter to roll its cryptex nonce
        #[arg(long, conflicts_with = "handle")]
        cryptex: bool,
        /// Ask cryptexd to roll this DDI nonce domain handle
        #[arg(long)]
        handle: Option<u64>,
    },
}

#[derive(Debug, Subcommand)]
enum Mode {
    /// Check whether Developer Mode is on
    Status,
    /// Show Developer Mode in Settings (requires --yes)
    Reveal,
    /// Request a reboot and confirm on the device afterwards (requires --yes)
    Enable,
}

fn digest(text: &str) -> std::result::Result<[u8; 48], String> {
    if text.len() != 96 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Expected 96 hexadecimal digits.".into());
    }
    text.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            u8::from_str_radix(
                std::str::from_utf8(pair).map_err(|_| "Invalid digest.")?,
                16,
            )
            .map_err(|_| "Invalid digest.".to_owned())
        })
        .collect::<std::result::Result<Vec<_>, _>>()?
        .try_into()
        .map_err(|_| "Expected 48 bytes.".to_owned())
}

fn confirm(ctx: &Context<'_>, action: &Action) -> Result<()> {
    match action {
        Action::Diagnostic(Diagnostic::RollNonce { .. }) => {
            ctx.confirm("Regenerating a nonce may invalidate signing tickets.")
        }
        Action::Devmode {
            action: Mode::Enable,
        } => {
            ctx.note("Enabling Developer Mode restarts the device. Unlock it afterward and confirm on the device.")?;
            ctx.confirm("Restart the device to request Developer Mode.")
        }
        Action::Devmode {
            action: Mode::Reveal,
        } => ctx.confirm("Show Developer Mode in Settings."),
        Action::Unmount => {
            ctx.confirm("Removing the developer image interrupts developer services.")
        }
        _ => Ok(()),
    }
}

async fn diagnostic(
    ctx: &Context<'_>,
    session: &mut xdev_device::session::Session,
    action: Diagnostic,
) -> Result<()> {
    match action {
        Diagnostic::Probe { digest, handle } => {
            let probe = if let Some(handle) = handle {
                diagnostics::probe_cryptex(session, handle).await?
            } else {
                diagnostics::probe(session, digest.map(Vec::from)).await?
            };
            ctx.emit(&probe, || {
                let cached = match probe.manifest_cached {
                    Some(true) => " Cached manifest found.",
                    Some(false) => " No cached manifest found.",
                    None => "",
                };
                format!(
                    "{} identifiers, {} nonce bytes.{cached}",
                    probe.identifier_count, probe.nonce_bytes
                )
            })
        }
        Diagnostic::Bridge => {
            let report = Box::pin(diagnostics::bridge(session)).await?;
            ctx.emit(&report, || {
                format!(
                    "{} entries, {} personalized signatures. Developer Mode {}. {} identifiers, {} nonce bytes.",
                    report.mounted_count,
                    report.personalized_signatures,
                    report.developer_mode,
                    report.signing.identifier_count,
                    report.signing.nonce_bytes,
                )
            })
        }
        Diagnostic::RollNonce { cryptex, handle } => {
            let target = handle.map_or(
                if cryptex {
                    Nonce::Cryptex
                } else {
                    Nonce::Personalization
                },
                Nonce::Domain,
            );
            diagnostics::roll_nonce(session, target).await?;
            ctx.emit(&serde_json::json!({"requested":true}), || {
                "Requested a new nonce.".to_owned()
            })
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "CLI process boundary for optional archive decoder discovery"
)]
fn seven_zip() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .flat_map(|dir| [dir.join("7zz"), dir.join("7z")])
        .find(|path| path.is_file())
}

#[expect(
    clippy::disallowed_methods,
    reason = "CLI process boundary for the folder of extracted files"
)]
fn staging() -> PathBuf {
    std::env::temp_dir()
}

async fn developer_mode(
    ctx: &Context<'_>,
    session: &mut xdev_device::session::Session,
    action: Mode,
) -> Result<()> {
    match action {
        Mode::Reveal => {
            use xdev_device::diagnostics::{Control, control};
            let reply = control(session, &Control::Reveal).await?;
            ctx.emit(&reply, || {
                "Check Settings > Privacy & Security > Developer Mode.".into()
            })
        }
        Mode::Status => {
            session.require_version(OsVersion::new(16, 0), "Developer Mode")?;
            let status = Box::pin(images::status(session)).await?;
            ctx.emit(
                &serde_json::json!({"developer_mode":status.developer_mode}),
                || format!("Developer Mode {:?}", status.developer_mode),
            )
        }
        Mode::Enable => {
            Box::pin(images::enable(session)).await?;
            let message =
                "Restart requested. Unlock the device and confirm Developer Mode on its screen.";
            ctx.emit(
                &serde_json::json!({"restart_requested":true,"next":message}),
                || message.to_owned(),
            )
        }
    }
}

pub(crate) async fn run(ctx: &Context<'_>, command: Command) -> Result<()> {
    confirm(ctx, &command.action)?;
    let mut session = ctx.session().await?;
    let explicit = matches!(&command.action, Action::Mount { .. });
    let options = match command.action {
        Action::Diagnostic(action) => return diagnostic(ctx, &mut session, action).await,
        Action::Devmode { action } => {
            return Box::pin(developer_mode(ctx, &mut session, action)).await;
        }
        Action::List => return list(ctx, &mut session).await,
        Action::Status => {
            let status = Box::pin(images::status(&mut session)).await?;
            return ctx.emit(&status, || status.to_string());
        }
        Action::Unmount => {
            Box::pin(images::unmount(&mut session)).await?;
            return ctx.emit(&serde_json::json!({"unmounted":true}), || {
                "Removed the developer image.".to_owned()
            });
        }
        Action::Mount {
            path,
            personalize,
            cryptex,
        } => Options {
            seven_zip: seven_zip(),
            staging: Some(staging()),
            cryptex,
            image: Some(path),
            cache: None,
            personalize,
        },
        Action::Ensure {
            image,
            cache,
            personalize,
        } => Options {
            seven_zip: seven_zip(),
            staging: Some(staging()),
            cryptex: false,
            image,
            cache,
            personalize,
        },
    };
    prepare(ctx, &mut session, &options, explicit).await
}

async fn list(ctx: &Context<'_>, session: &mut xdev_device::session::Session) -> Result<()> {
    let status = Box::pin(images::status(session)).await?;
    let rows = [
        ("Developer", status.developer_mounted),
        ("Personalized", status.personalized_mounted),
        ("Cryptex1", status.cryptex_installed),
    ];
    let entries = rows.map(|(name, state)| serde_json::json!({"name":name,"installed":state}));
    ctx.emit(&entries, || {
        rows.map(|(name, state)| format!("{name}  {state:?}"))
            .join("\n")
    })
}
async fn prepare(
    ctx: &Context<'_>,
    session: &mut xdev_device::session::Session,
    options: &Options,
    explicit: bool,
) -> Result<()> {
    let work = async {
        if explicit {
            Box::pin(images::mount_local(session, options)).await
        } else {
            Box::pin(images::ensure(session, options)).await
        }
    };
    tokio::select! {
        result = Box::pin(work) => {
            let report = result?;
            ctx.emit(&report, || report.to_string())
        }
        Ok(()) = tokio::signal::ctrl_c() => ctx.emit(
            &serde_json::json!({"cancelled":true}),
            || "Interrupted. Check image status before retrying.".into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use crate::{Cli, EXIT_USAGE, Inputs, run};
    use clap::Parser as _;

    #[test]
    fn probe_requires_a_sha384_digest() {
        let good = "ab".repeat(48);
        for digest in [good.as_str(), "00", "not-a-digest"] {
            let parsed = Cli::try_parse_from(["xdev-device", "image", "probe", "--digest", digest]);
            assert_eq!(parsed.is_ok(), digest == good);
        }
    }

    #[test]
    fn actions_and_consent() {
        for args in [
            "status",
            "list",
            "devmode reveal --yes",
            "probe",
            "probe --handle 5",
            "bridge",
            "roll-nonce --yes",
            "roll-nonce --cryptex --yes",
            "roll-nonce --handle 5 --yes",
            "mount Restore --cryptex --personalize",
            "mount Restore --personalize",
            "ensure --image Xcode.xip --personalize",
            "ensure --image iOS_DDI.dmg --personalize",
            "unmount --yes",
            "devmode status",
            "devmode enable --yes",
            "ensure --cache local --image Restore --personalize --json",
        ] {
            Cli::try_parse_from(
                ["xdev-device", "image"]
                    .into_iter()
                    .chain(args.split_whitespace()),
            )
            .unwrap();
        }
        for args in ["unmount", "devmode reveal", "devmode enable", "roll-nonce"] {
            let inputs = Inputs {
                args: ["xdev-device", "image"]
                    .into_iter()
                    .chain(args.split_whitespace())
                    .chain(["--json"])
                    .map(Into::into)
                    .collect(),
                usbmuxd_socket_address: Some("UNIX:/nonexistent/disabled".into()),
            };
            let mut out = Vec::new();
            assert_eq!(run(&inputs, &mut out, &mut Vec::new()), EXIT_USAGE);
            let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(value["error"]["code"], "confirmation_required");
        }
    }
}
