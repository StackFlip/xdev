//! Manage provisioning, configuration and activation.
use crate::context::Context;
use clap::{Args, Subcommand, ValueEnum};
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use xdev_device::error::{DeviceError, ErrorCode, Result};
use xdev_device::management::{self, Activation, Profile, Provision};

#[derive(Debug, Args)]
pub(crate) struct Command {
    #[command(subcommand)]
    action: Action,
}
#[derive(Debug, Subcommand)]
enum Action {
    /// Manage provisioning profiles
    #[command(subcommand)]
    Provision(ProvisionAction),
    /// Manage configuration profiles and supervision
    Profile(ProfileArgs),
    /// Create a private supervision key and certificate without connecting to a device.
    CreateIdentity {
        organization: String,
        #[arg(short = 'o', long = "output")]
        directory: PathBuf,
    },
    /// Check or change device activation
    #[command(subcommand)]
    Activation(ActivationAction),
    /// Prepare supervision on an unconfigured device with a DER certificate.
    Supervise {
        organization: String,
        certificate: PathBuf,
    },
    /// Erase all content and settings, preserving the data plan.
    Erase,
}
#[derive(Debug, Subcommand)]
enum ProvisionAction {
    /// List provisioning profiles
    List,
    /// Install a provisioning profile (requires --yes)
    Install { file: PathBuf },
    /// Remove a provisioning profile by UUID (requires --yes)
    Remove { uuid: String },
    /// Remove all provisioning profiles (requires --yes)
    Clear,
    /// Save profiles to a new private directory
    Dump {
        #[arg(short = 'o', long = "output")]
        directory: PathBuf,
    },
}
#[derive(Debug, Subcommand)]
enum ActivationAction {
    /// Read activation state
    State,
    /// Send the device handshake and activation data, including identifiers, to Apple.
    Activate {
        #[arg(long, required = true)]
        contact_apple: bool,
    },
    /// Deactivate this device (requires --yes)
    Deactivate,
}
#[derive(Debug, Args)]
struct ProfileArgs {
    /// Directory created by manage create-identity. Use only with a trusted device.
    #[arg(long,conflicts_with_all=["certificate","signer"])]
    identity: Option<PathBuf>,
    /// DER certificate for a supervised operation.
    #[arg(long, requires = "signer")]
    certificate: Option<PathBuf>,
    /// Unix socket of the organization's CMS signer.
    #[arg(long, requires = "certificate")]
    signer: Option<PathBuf>,
    #[command(subcommand)]
    action: ProfileAction,
}
#[derive(Debug, Clone, Copy, ValueEnum)]
enum Toggle {
    On,
    Off,
}
#[derive(Debug, Subcommand)]
enum ProfileAction {
    /// Check the configuration service
    Hello,
    /// Flush pending configuration changes (requires --yes)
    Flush,
    /// Check for a stored profile
    Stored,
    /// List installed configuration profiles
    List,
    /// Install a configuration profile (requires --yes)
    Install { file: PathBuf },
    /// Remove a configuration profile (requires --yes)
    Remove { identifier: String },
    /// Store a configuration profile (requires --yes)
    Store { file: PathBuf },
    /// Read cloud configuration flags
    CloudConfiguration,
    /// Download and apply cloud configuration (requires --yes)
    DownloadCloudConfiguration {
        #[arg(long, required = true)]
        contact_apple: bool,
    },
    /// Turn Wi-Fi on or off (requires --yes)
    SetWifiPower { state: Toggle },
    /// Install a Wi-Fi profile (requires --yes)
    InstallWifiProfile {
        ssid: String,
        #[arg(long, required_unless_present = "open")]
        password_file: Option<PathBuf>,
        #[arg(long, conflicts_with = "password_file")]
        open: bool,
    },
    /// Install an HTTP proxy profile (requires --yes)
    InstallHttpProxy {
        server: String,
        #[arg(value_parser=clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Remove the HTTP proxy profile (requires --yes)
    RemoveHttpProxy,
    /// Install device restrictions (requires --yes)
    InstallRestrictionsProfile {
        #[arg(long)]
        camera: Toggle,
    },
    /// Read device security information
    SecurityInfo,
    /// Set the wallpaper (requires --yes)
    SetWallpaper {
        file: PathBuf,
        #[arg(long,default_value_t=2,value_parser=clap::value_parser!(u8).range(1..=3))]
        screen: u8,
    },
}
pub(super) fn double_confirm(ctx: &Context<'_>, message: &str) -> Result<()> {
    ctx.confirm(message)?;
    let fail = || {
        DeviceError::new(
            ErrorCode::ConfirmationRequired,
            "Select --udid and type the same identifier at the terminal to confirm.",
        )
    };
    let id = ctx
        .options()
        .udid
        .as_deref()
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        .ok_or_else(fail)?;
    ctx.note(&format!(
        "{message} Type the device identifier to continue."
    ))?;
    let tty = std::fs::File::open("/dev/tty").map_err(|_| fail())?;
    let mut line = String::new();
    BufReader::new(tty.take(132))
        .read_line(&mut line)
        .map_err(|_| fail())?;
    if line.trim_end() != id {
        return Err(fail());
    }
    Ok(())
}
fn prepare(args: &ProfileArgs) -> Result<Profile<'_>> {
    Ok(match &args.action {
        ProfileAction::Hello => Profile::Hello,
        ProfileAction::Flush => Profile::Flush,
        ProfileAction::Stored => Profile::Stored,
        ProfileAction::List => Profile::List,
        ProfileAction::Install { file } => Profile::Install(file),
        ProfileAction::Store { file } => Profile::Store(file),
        ProfileAction::Remove { identifier } => Profile::Remove(identifier),
        ProfileAction::CloudConfiguration => Profile::Cloud,
        ProfileAction::DownloadCloudConfiguration { .. } => Profile::Download,
        ProfileAction::SetWifiPower { state } => Profile::Power(matches!(state, Toggle::On)),
        ProfileAction::InstallWifiProfile {
            ssid,
            password_file,
            ..
        } => {
            let secret = password_file
                .as_deref()
                .map(|file| {
                    let data = management::input(file)?;
                    let password = std::str::from_utf8(&data)
                        .map_err(|_| DeviceError::invalid("Provide a UTF-8 password file."))?
                        .trim_end_matches(['\r', '\n']);
                    if password.is_empty() || password.len() > 64 {
                        return Err(DeviceError::invalid("Check the Wi-Fi password file."));
                    }
                    Ok(password.to_owned())
                })
                .transpose()?;
            Profile::Wifi(ssid, secret)
        }
        ProfileAction::InstallHttpProxy { server, port } => Profile::Proxy(server, *port),
        ProfileAction::RemoveHttpProxy => Profile::Remove("org.stackflip.xdev.proxy"),
        ProfileAction::InstallRestrictionsProfile { camera } => {
            Profile::Restrictions(matches!(camera, Toggle::On))
        }
        ProfileAction::SecurityInfo => Profile::Security,
        ProfileAction::SetWallpaper { file, screen } => Profile::Wallpaper(file, *screen),
    })
}
pub(crate) async fn run(ctx: &Context<'_>, command: Command) -> Result<()> {
    let result = match command.action {
        Action::Provision(a) => {
            let op = match &a {
                ProvisionAction::List => Provision::List,
                ProvisionAction::Install { file } => {
                    ctx.confirm("Install this provisioning profile.")?;
                    Provision::Install(file)
                }
                ProvisionAction::Remove { uuid } => {
                    ctx.confirm("Remove this provisioning profile.")?;
                    Provision::Remove(uuid)
                }
                ProvisionAction::Clear => {
                    ctx.confirm("Remove all provisioning profiles.")?;
                    Provision::Clear
                }
                ProvisionAction::Dump { directory } => Provision::Dump(directory),
            };
            management::provision(&mut ctx.session().await?, op).await?
        }
        Action::CreateIdentity {
            organization,
            directory,
        } => {
            management::create_identity(&directory, &organization)?;
            serde_json::json!({"created":true})
        }
        Action::Profile(args) => run_profile(ctx, &args).await?,
        Action::Activation(action) => {
            let (op, consent) = match action {
                ActivationAction::State => (Activation::State, false),
                ActivationAction::Deactivate => {
                    ctx.confirm("Deactivate the device.")?;
                    (Activation::Deactivate, false)
                }
                ActivationAction::Activate { contact_apple } => {
                    let message = "Activation sends the device’s handshake and activation data, which can include device and cellular identifiers, to Apple.";
                    ctx.confirm(message)?;
                    ctx.note(message)?;
                    (Activation::Activate, contact_apple)
                }
            };
            Box::pin(management::activation(
                &mut ctx.session().await?,
                op,
                consent,
            ))
            .await?
        }
        Action::Supervise {
            organization,
            certificate,
        } => {
            ctx.confirm("Enroll this device under the organization's supervision.")?;
            management::supervise(&mut ctx.session().await?, &organization, &certificate).await?
        }
        Action::Erase => {
            double_confirm(ctx, "Erase all content and settings.")?;
            Box::pin(management::profile(
                &mut ctx.session().await?,
                Profile::Erase,
                None,
            ))
            .await?
        }
    };
    ctx.emit(&result, || result.to_string())
}
async fn run_profile(ctx: &Context<'_>, args: &ProfileArgs) -> Result<serde_json::Value> {
    if !matches!(
        args.action,
        ProfileAction::List
            | ProfileAction::Hello
            | ProfileAction::Stored
            | ProfileAction::CloudConfiguration
            | ProfileAction::SecurityInfo
    ) {
        ctx.confirm("Change device configuration.")?;
    }
    let identity = args.certificate.as_deref().zip(args.signer.as_deref());
    if identity.is_some() || args.identity.is_some() {
        ctx.confirm("Authenticate as supervisor and proceed with keybag migration.")?;
    }
    let op = prepare(args)?;
    let mut session = ctx.session().await?;
    let mut response = if let Some(folder) = args.identity.as_deref() {
        Box::pin(management::profile_local(&mut session, op, folder)).await?
    } else {
        Box::pin(management::profile(&mut session, op, identity)).await?
    };
    if matches!(args.action, ProfileAction::List) {
        return response
            .get_mut("identifiers")
            .map(serde_json::Value::take)
            .ok_or_else(|| DeviceError::protocol("Missing profile list."));
    }
    Ok(response)
}
#[cfg(test)]
mod tests {
    use crate::{Cli, Inputs, run};
    use clap::Parser;
    #[test]
    fn arguments() {
        for args in [
            "create-identity org --output folder",
            "profile --identity folder list",
            "provision list",
            "provision install file",
            "provision remove id",
            "provision clear",
            "provision dump --output dir",
            "profile list",
            "profile hello",
            "profile flush",
            "profile stored",
            "profile --certificate cert --signer socket install file",
            "profile install file",
            "profile remove id",
            "profile store file",
            "profile cloud-configuration",
            "profile download-cloud-configuration --contact-apple",
            "profile set-wifi-power on",
            "profile install-wifi-profile name --open",
            "profile install-http-proxy host 80",
            "profile remove-http-proxy",
            "profile install-restrictions-profile --camera off",
            "profile security-info",
            "profile set-wallpaper file",
            "activation state",
            "activation activate --contact-apple",
            "activation deactivate",
            "supervise org cert",
            "erase",
        ] {
            Cli::try_parse_from(
                ["xdev-device", "manage"]
                    .into_iter()
                    .chain(args.split_whitespace()),
            )
            .unwrap();
        }
        assert!(Cli::try_parse_from(["x", "manage", "activation", "activate"]).is_err());
    }
    #[test]
    fn confirmation_precedes_connection() {
        for args in [
            "manage profile --identity folder list",
            "manage provision clear",
            "manage provision install file",
            "manage provision remove id",
            "manage profile remove id",
            "manage activation deactivate",
            "manage activation activate --contact-apple",
            "manage supervise org cert",
            "manage erase",
            "manage erase --yes",
            "backup erase --yes",
            "backup restore folder --yes",
            "recovery restore file --contact-apple --yes",
            "manage profile --certificate cert --signer socket security-info",
            "backup restore folder",
            "backup erase",
            "recovery enter",
            "recovery restore file --contact-apple",
            "recovery exit",
            "recovery restart",
        ] {
            let input = Inputs {
                args: ["x", "--json"]
                    .into_iter()
                    .chain(args.split_whitespace())
                    .map(Into::into)
                    .collect(),
                usbmuxd_socket_address: Some("/nonexistent/never-connect".into()),
            };
            let mut out = Vec::new();
            assert_eq!(run(&input, &mut out, &mut Vec::new()), 2, "{args}");
            assert!(
                String::from_utf8(out)
                    .unwrap()
                    .contains("confirmation_required"),
                "{args}"
            );
        }
    }
}
