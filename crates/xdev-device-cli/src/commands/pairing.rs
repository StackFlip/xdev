//! Pairing prompts use the controlling terminal, never machine-readable output.

use crate::context::Context;
use clap::{Args, Subcommand, ValueEnum};
use std::fs::{File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::net::SocketAddr;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::PathBuf;
use std::process::{Child, Command as Process, Stdio};
use xdev_device::error::{DeviceError, ErrorCode, Result};
use xdev_device::pairing;
use xdev_device::session::within;

#[derive(Debug, Args)]
pub(crate) struct Command {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Switch {
    On,
    Off,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Request Trust by USB
    Usb {
        /// Organization's supervision certificate in PEM format
        #[arg(long, requires = "key")]
        certificate: Option<PathBuf>,
        /// Organization's private PEM key
        #[arg(long, requires = "certificate")]
        key: Option<PathBuf>,
        /// Absolute OpenSSL 3 executable for supervised CMS signing only
        #[arg(long, requires = "certificate")]
        openssl: Option<PathBuf>,
    },
    /// Pair using the PIN on a device offering wireless lockdown (IP:62078)
    Wireless { endpoint: SocketAddr },
    /// Check for a local usbmuxd pairing record
    Status,
    /// Open a trusted lockdown session
    Validate,
    /// List connected devices with usbmuxd pairing records
    List,
    /// Unpair the device and remove its usbmuxd record
    Remove,
    /// Show or set Wi-Fi sync
    Wifi { state: Option<Switch> },
    /// Browse Apple Bonjour endpoints
    Browse {
        /// Use IPv6 on this numeric interface index
        #[arg(long)]
        interface: Option<u32>,
    },
    /// Pair through trusted USB or a manual pairing IP:PORT
    Remote { endpoint: Option<SocketAddr> },
    /// Verify pairing and read auxiliary metadata over USB or at IP:PORT
    VerifyRemote { endpoint: Option<SocketAddr> },
    /// Delete the local remote pairing record
    DeleteRemote,
    /// Accept device-initiated pairing on iOS 27 or newer
    Host {
        /// Bind to this local interface and port
        #[arg(long, default_value = "127.0.0.1:0")]
        bind: SocketAddr,
    },
}

pub(crate) async fn run(ctx: &Context<'_>, command: Command) -> Result<()> {
    let options = ctx.options();
    match command.action {
        Action::Usb {
            certificate,
            key,
            openssl,
        } => return usb(ctx, certificate, key, openssl).await,
        Action::Wireless { endpoint } => {
            let id = tokio::select! {result=Box::pin(pairing::pair_wireless(options,endpoint,read_pin))=>result?,_=tokio::signal::ctrl_c()=>return Ok(())};
            return paired(ctx, &id);
        }
        Action::Status => {
            let paired = pairing::status(options).await?;
            return ctx.emit(&serde_json::json!({"paired":paired}), || {
                if paired {
                    "Record found."
                } else {
                    "No record."
                }
                .to_owned()
            });
        }
        Action::List => {
            let ids = within(options.timeout, pairing::list(options)).await?;
            return ctx.emit(&ids, || ids.join("\n"));
        }
        Action::Validate => {
            ctx.session().await?.lockdown().await?;
        }
        Action::Remove => {
            ctx.confirm("Remove Trust and the pairing record on this computer.")?;
            pairing::remove(options).await?;
        }
        Action::Wifi { state } => {
            let enabled = pairing::wifi(
                &mut ctx.session().await?,
                state.map(|s| matches!(s, Switch::On)),
            )
            .await?;
            return ctx.emit(&serde_json::json!({"enabled":enabled}), || {
                format!("Wi-Fi sync {}", if enabled { "on" } else { "off" })
            });
        }
        Action::Browse { interface } => {
            let found = pairing::browse(interface, options.timeout).await?;
            return ctx.emit(&found, || {
                found
                    .iter()
                    .map(|e| format!("{}  {}", e.address, e.service))
                    .collect::<Vec<_>>()
                    .join("\n")
            });
        }
        Action::Remote { endpoint } => {
            ctx.note("Unlock the device and approve remote pairing.")?;
            let id = tokio::select! { result=Box::pin(pairing::pair_remote(options,endpoint,read_pin))=>result?, _=tokio::signal::ctrl_c()=>return Ok(()), };
            return paired(ctx, &id);
        }
        Action::VerifyRemote { endpoint } => return verify(ctx, endpoint).await,
        Action::DeleteRemote => {
            ctx.confirm("Delete this computer's remote pairing record.")?;
            pairing::delete(options)?;
        }
        Action::Host { bind } => return host(ctx, bind).await,
    }
    ctx.emit(&serde_json::json!({"ok":true}), || "Done.".to_owned())
}

async fn verify(ctx: &Context<'_>, endpoint: Option<SocketAddr>) -> Result<()> {
    let info = pairing::verify_remote(ctx.options(), endpoint).await?;
    ctx.emit(
        &serde_json::json!({"verified":true,"metadata":info}),
        || {
            format!(
                "Pairing verified. {} preference domains. Web Inspector {}.",
                info.domain_count,
                match info.web_inspector {
                    Some(true) => "on",
                    Some(false) => "off",
                    None => "unknown",
                }
            )
        },
    )
}

fn paired(ctx: &Context<'_>, id: &str) -> Result<()> {
    ctx.emit(&serde_json::json!({"udid":id,"paired":true}), || {
        format!("Paired with {id}.")
    })
}

struct Advertisement(Child);
impl Drop for Advertisement {
    fn drop(&mut self) {
        drop(self.0.kill());
        drop(self.0.wait());
    }
}

fn advertise(port: u16, id: &str, txt: Vec<(String, String)>) -> Result<Advertisement> {
    let child = Process::new("avahi-publish-service")
        .args([id, "_remotepairing-pairable-host._tcp", &port.to_string()])
        .args(txt.into_iter().map(|(key, value)| format!("{key}={value}")))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| {
            DeviceError::new(
                ErrorCode::LocalIo,
                "Install avahi-publish-service to advertise pairing.",
            )
        })?;
    Ok(Advertisement(child))
}

async fn host(ctx: &Context<'_>, bind: SocketAddr) -> Result<()> {
    let options = ctx.options();
    let mut tty = File::options()
        .write(true)
        .open("/dev/tty")
        .map_err(|_| terminal_error())?;
    let display = move |code: String| {
        let result = writeln!(tty, "Enter {code} on the device.");
        async move {
            if result.is_err() {
                std::future::pending::<()>().await;
            }
        }
    };
    ctx.note("Select this computer in Pair a Device.")?;
    tokio::select! {
        result=within(options.timeout,pairing::respond(options,bind,advertise,display))=>paired(ctx,&result?),
        _=tokio::signal::ctrl_c()=>Ok(()),
    }
}

fn terminal_error() -> DeviceError {
    DeviceError::new(
        ErrorCode::LocalIo,
        "Use a controlling terminal for pairing.",
    )
}

struct Echo(File);
impl Drop for Echo {
    fn drop(&mut self) {
        drop(stty(&self.0, "echo"));
    }
}

fn stty(tty: &File, mode: &str) -> Result<()> {
    let input = tty.try_clone().map_err(|_| terminal_error())?;
    let status = Process::new("/bin/stty")
        .arg(mode)
        .stdin(input)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| terminal_error())?;
    if status.success() {
        Ok(())
    } else {
        Err(terminal_error())
    }
}

async fn read_pin() -> Result<String> {
    #[cfg(target_os = "linux")]
    const NONBLOCK: i32 = 0x800;
    #[cfg(not(target_os = "linux"))]
    const NONBLOCK: i32 = 4;
    let mut tty = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(NONBLOCK)
        .open("/dev/tty")
        .map_err(|_| terminal_error())?;
    let guard = Echo(tty.try_clone().map_err(|_| terminal_error())?);
    stty(&guard.0, "-echo")?;
    write!(tty, "Device pairing code: ").map_err(|_| terminal_error())?;
    let mut bytes = [0u8; 8];
    loop {
        match tty.read(&mut bytes) {
            Ok(n @ (5 | 7)) if bytes.get(n.saturating_sub(1)) == Some(&b'\n') => {
                writeln!(tty).map_err(|_| terminal_error())?;
                return std::str::from_utf8(&bytes)
                    .map(|s| s.trim_end_matches(['\0', '\n']).to_owned())
                    .map_err(|_| terminal_error());
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            _ => return Err(DeviceError::invalid("Enter six digits.")),
        }
    }
}

async fn usb(
    ctx: &Context<'_>,
    certificate: Option<PathBuf>,
    key: Option<PathBuf>,
    openssl: Option<PathBuf>,
) -> Result<()> {
    let org = certificate
        .zip(key)
        .map(|(certificate, key)| pairing::Supervisor {
            certificate,
            key,
            openssl: openssl.unwrap_or_else(|| PathBuf::from("/usr/bin/openssl")),
        });
    if org.is_some() {
        ctx.confirm("Authorize this computer with the organization's supervision identity.")?;
    }
    ctx.note("Waiting for Trust. Unlock the device and approve the request.")?;
    let id = pairing::pair_usb(ctx.options(), org.as_ref()).await?;
    paired(ctx, &id)
}
#[cfg(test)]
mod tests {
    use clap::Parser as _;
    #[test]
    fn destructive_actions_require_confirmation_before_io() {
        for action in ["remove", "delete-remote"] {
            let inputs = crate::Inputs {
                args: ["x", "pair", action, "--json"]
                    .into_iter()
                    .map(Into::into)
                    .collect(),
                usbmuxd_socket_address: Some("/nonexistent/fake-device.sock".into()),
            };
            let mut out = Vec::new();
            let mut err = Vec::new();
            assert_eq!(crate::run(&inputs, &mut out, &mut err), crate::EXIT_USAGE);
            let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(value["error"]["code"], "confirmation_required");
            assert_eq!(err, Vec::<u8>::new());
        }
    }
    #[test]
    fn arguments() {
        for args in [
            "usb",
            "usb --certificate c --key k",
            "wireless 127.0.0.1:62078",
            "usb --certificate c --key k --openssl /usr/bin/openssl",
            "validate --wireless --udid A --pairing-dir local",
            "remote --usb-network [fe80::1%3]:58783 --udid A --pairing-dir local",
            "validate --usb-network [fe80::1%3]:58783 --udid A --pairing-dir local",
            "validate --wireless=127.0.0.1:1234 --udid A --pairing-dir local",
            "status",
            "validate",
            "list",
            "remove --yes",
            "wifi",
            "wifi on",
            "wifi off",
            "browse --interface 3",
            "remote",
            "remote [fe80::1%2]:1234",
            "host --bind 127.0.0.1:0",
            "verify-remote 127.0.0.1:1234",
            "verify-remote",
            "delete-remote --yes",
            "validate --rsd [fe80::1%3]:123 --udid u",
            "validate --address 127.0.0.1:62078 --udid u",
        ] {
            crate::Cli::try_parse_from(["x", "pair"].into_iter().chain(args.split_whitespace()))
                .unwrap();
        }
        for args in [
            "remote --pin 123456",
            "usb --key k",
            "usb --openssl /bin/openssl",
            "validate --wireless",
            "validate --usb-network [fe80::1%3]:58783 --udid A --pairing-dir local --wireless",
            "validate --address 127.0.0.1:62078",
            "validate --rsd 127.0.0.1:23",
            "validate --wireless --udid A --pairing-dir local --rsd 127.0.0.1:23",
            "validate --address 127.0.0.1:62078 --rsd 127.0.0.1:23",
        ] {
            assert!(
                crate::Cli::try_parse_from(
                    ["x", "pair"].into_iter().chain(args.split_whitespace())
                )
                .is_err()
            );
        }
    }
}
