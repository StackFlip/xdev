//! Command line for the developer services of iPhones and iPads.
//!
//! [`run`] takes everything it needs as arguments, so that another program can offer the same
//! commands (ADR-0005).

#![forbid(unsafe_code)]

mod commands;
mod context;

use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use clap::{CommandFactory as _, FromArgMatches as _, Parser};
use xdev_device::error::{DeviceError, ErrorCode};
use xdev_device::session::ConnectOptions;

use crate::commands::Group;
use crate::context::{Context, Format};

/// Exit code after success.
pub const EXIT_OK: u8 = 0;
/// Exit code after a failure.
pub const EXIT_ERROR: u8 = 1;
/// Exit code after invalid arguments.
pub const EXIT_USAGE: u8 = 2;

const DEFAULT_USBMUXD_SOCKET: &str = "/var/run/usbmuxd";
const TIMEOUT_SECONDS_MAX: u64 = 600;

/// Work with a connected iPhone or iPad
#[derive(Debug, Parser)]
#[command(name = "xdev-device", version, about, arg_required_else_help = true)]
struct Cli {
    /// Wi-Fi sync IP and port (62078). Requires --udid
    #[arg(long, global = true, conflicts_with_all = ["rsd","wireless"],requires="udid")]
    address: Option<std::net::SocketAddr>,
    /// Existing tunnel service directory (IP:PORT). Requires --udid
    #[arg(long, global = true, requires = "udid")]
    rsd: Option<std::net::SocketAddr>,
    /// Open a paired developer tunnel via Bonjour or --wireless=IP:PORT
    #[arg(long,global=true,requires_all=["udid","pairing_dir"],conflicts_with="rsd",num_args=0..=1,require_equals=true,default_missing_value="auto",value_parser=wireless)]
    wireless: Option<xdev_device::session::Network>,
    /// Open a paired tunnel through the initial USB network directory (IPv6:PORT)
    #[arg(long,global=true,requires_all=["udid","pairing_dir"],conflicts_with_all=["wireless","address","rsd"])]
    usb_network: Option<std::net::SocketAddr>,
    /// Request QUIC on iOS 17.0–18.1. Use --quic=17.4 with --wireless or --quic with --usb-network
    #[arg(long, global=true, num_args=0..=1, require_equals=true, default_missing_value="auto", value_name="IOS_VERSION", value_parser=quic)]
    quic: Option<xdev_device::session::TunnelTransport>,
    /// Private folder for wireless pairing records
    #[arg(long, global = true)]
    pairing_dir: Option<PathBuf>,
    /// Device to use; needed when more than one is connected
    #[arg(long, global = true, value_name = "UDID")]
    udid: Option<String>,
    /// Print results as JSON, one value per line
    #[arg(long, global = true)]
    json: bool,
    /// Go ahead with an action that changes or removes something on the device
    #[arg(long, global = true)]
    yes: bool,
    /// Seconds to wait for a connection to the device
    #[arg(long, global = true, value_name = "SECONDS", default_value_t = 15,
          value_parser = clap::value_parser!(u64).range(1..=TIMEOUT_SECONDS_MAX))]
    timeout: u64,
    #[command(subcommand)]
    group: Group,
}

/// What the process gives to the command line.
#[derive(Debug, Clone, Default)]
pub struct Inputs {
    /// Arguments, starting with the program name.
    pub args: Vec<OsString>,
    /// Value of `USBMUXD_SOCKET_ADDRESS`, if set.
    pub usbmuxd_socket_address: Option<String>,
}

/// Runs one command and returns its exit code. Results go to `out`, everything else to `err`.
#[must_use]
pub fn run(inputs: &Inputs, out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    let cli = match Cli::try_parse_from(&inputs.args) {
        Ok(cli) => cli,
        Err(usage)
            if usage.use_stderr()
                && inputs
                    .args
                    .iter()
                    .take_while(|arg| *arg != "--")
                    .any(|arg| arg == "--json") =>
        {
            // Parser errors may quote an argument, including a private URL.
            let error = DeviceError::invalid("Invalid command or arguments.")
                .with_hint("Use --help after the command to check its arguments.");
            return report_failure(&error, Format::Json, out, err);
        }
        Err(usage) => return report_usage(&usage, out, err),
    };
    let format = if cli.json { Format::Json } else { Format::Text };
    let socket = usbmuxd_socket(inputs.usbmuxd_socket_address.as_deref());
    match execute(cli, socket, out, err) {
        Ok(()) => EXIT_OK,
        Err(failure) => report_failure(&failure, format, out, err),
    }
}

/// Runs the device command line inside xdev, keeping the host's error and exit conventions.
/// Pass the entire argument list after the executable name, including web or device.
///
/// # Errors
/// Returns argument, device, or output errors for the host to render.
pub fn run_embedded(
    args: &[String],
    socket: PathBuf,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), DeviceError> {
    let (name, tail) = match args.split_first() {
        Some((group, rest)) if group == "device" => ("xdev device", rest),
        Some((group, _)) if group == "web" => ("xdev", args),
        _ => return Err(DeviceError::invalid("Expected web or device.")),
    };
    let json = tail
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--json");
    let parsed = embedded_command(name)
        .try_get_matches_from(std::iter::once(name).chain(tail.iter().map(String::as_str)))
        .and_then(|mut matches| Cli::from_arg_matches_mut(&mut matches));
    match parsed {
        Ok(cli) => execute(cli, socket, out, err),
        Err(usage) if !usage.use_stderr() => {
            let stream: &mut dyn Write = if json { &mut *err } else { &mut *out };
            write!(stream, "{usage}")
                .map_err(|_| DeviceError::new(ErrorCode::LocalIo, "Could not print help."))
        }
        Err(usage) => {
            let hint = if name == "xdev" {
                "Run `xdev web --help`."
            } else {
                "Run `xdev device --help`."
            };
            // Parser diagnostics may include a private URL or expression.
            Err(
                DeviceError::invalid(format!("Invalid device arguments ({})", usage.kind()))
                    .with_hint(hint),
            )
        }
    }
}

fn embedded_command(name: &'static str) -> clap::Command {
    Cli::command()
        .bin_name(name)
        .mut_arg("udid", |arg| arg.visible_alias("device"))
        .mut_subcommand("web", |web| {
            web.after_help("For Metro and simulator debugging, see xdev debug.")
        })
}

fn execute(
    cli: Cli,
    usbmuxd_socket: PathBuf,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), DeviceError> {
    let format = if cli.json { Format::Json } else { Format::Text };
    if matches!(
        cli.quic,
        Some(xdev_device::session::TunnelTransport::Quic(Some(_)))
    ) && cli.usb_network.is_some()
    {
        return Err(DeviceError::invalid(
            "With --usb-network use --quic without a version. The device reports it.",
        ));
    }
    if cli.quic.is_some() && cli.wireless.is_none() && cli.usb_network.is_none() {
        return Err(DeviceError::invalid(
            "Use --quic with --wireless or --usb-network.",
        ));
    }
    let options = ConnectOptions {
        tunnel_transport: cli.quic.unwrap_or_default(),
        address: cli
            .address
            .map(xdev_device::session::Network::Sync)
            .or(cli.wireless)
            .or_else(|| {
                cli.usb_network
                    .map(xdev_device::session::Network::UsbDirectory)
            }),
        rsd: cli.rsd,
        pairing_dir: cli.pairing_dir,
        usbmuxd_socket,
        udid: cli.udid,
        label: "xdev-device".to_owned(),
        timeout: Duration::from_secs(cli.timeout),
    };
    let ctx = Context::new(options, format, cli.yes, out, err);
    block_on(cli.group.run(&ctx)).map_err(actionable)
}

fn actionable(failure: DeviceError) -> DeviceError {
    if failure.hint().is_some() {
        return failure;
    }
    match failure.code() {
        ErrorCode::ServiceUnavailable => failure.with_hint(
            "Unlock the device and check available services with `xdev-device info services`.",
        ),
        ErrorCode::DeviceSelection => {
            failure.with_hint("Run `xdev-device list` and select a device with --udid.")
        }
        ErrorCode::Timeout | ErrorCode::ConnectionLost => {
            failure.with_hint("Reconnect and unlock the device, then retry.")
        }
        _ => failure,
    }
}

fn block_on(work: impl Future<Output = Result<(), DeviceError>>) -> Result<(), DeviceError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| {
            DeviceError::new(
                ErrorCode::LocalIo,
                format!("could not start the runtime: {err}"),
            )
        })?
        .block_on(Box::pin(work))
}

fn quic(text: &str) -> Result<xdev_device::session::TunnelTransport, String> {
    use xdev_device::{session::TunnelTransport, version::OsVersion};
    if text == "auto" {
        return Ok(TunnelTransport::Quic(None));
    }
    OsVersion::parse(text)
        .map(|v| TunnelTransport::Quic(Some(v)))
        .ok_or_else(|| "Use an iOS version such as --quic=17.4.".to_owned())
}

fn wireless(text: &str) -> Result<xdev_device::session::Network, String> {
    let endpoint = if text == "auto" {
        None
    } else {
        Some(
            text.parse()
                .map_err(|_| "Use --wireless or --wireless=IP:PORT.".to_owned())?,
        )
    };
    Ok(xdev_device::session::Network::Wireless(endpoint))
}

fn usbmuxd_socket(address: Option<&str>) -> PathBuf {
    let address = address.map(str::trim).filter(|text| !text.is_empty());
    let path = address.unwrap_or(DEFAULT_USBMUXD_SOCKET);
    let path = path
        .strip_prefix("UNIX:")
        .or_else(|| path.strip_prefix("unix:"))
        .unwrap_or(path);
    PathBuf::from(path)
}

fn report_usage(usage: &clap::Error, out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    let (written, code) = if usage.use_stderr() {
        (write!(err, "{usage}"), EXIT_USAGE)
    } else {
        (write!(out, "{usage}"), EXIT_OK)
    };
    match written {
        Ok(()) => code,
        Err(_) => EXIT_ERROR,
    }
}

fn report_failure(
    failure: &DeviceError,
    format: Format,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    let written = match format {
        Format::Text => writeln!(err, "error: {failure}"),
        Format::Json => {
            let value = serde_json::json!({
                "error": {
                    "code": failure.code(),
                    "message": failure.message(),
                    "hint": failure.hint(),
                }
            });
            writeln!(out, "{value}")
        }
    };
    match (written, failure.code()) {
        (Ok(()), ErrorCode::InvalidArgument | ErrorCode::ConfirmationRequired) => EXIT_USAGE,
        _ => EXIT_ERROR,
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    fn invoke(args: &[&str], socket: &str) -> (u8, String, String) {
        let inputs = Inputs {
            args: std::iter::once("xdev-device")
                .chain(args.iter().copied())
                .map(OsString::from)
                .collect(),
            usbmuxd_socket_address: Some(socket.to_owned()),
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(&inputs, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn quic_is_explicit_and_scoped_to_paired_routes() {
        use xdev_device::session::TunnelTransport;
        let parse = |addr: &str, transport: &str| {
            Cli::try_parse_from([
                "xdev-device",
                "--udid",
                "A",
                "--pairing-dir",
                "unused",
                addr,
                transport,
                "tunnel",
                "info",
            ])
        };
        let wifi = parse("--wireless", "--quic=17.4").unwrap();
        assert!(
            matches!(wifi.quic, Some(TunnelTransport::Quic(Some(version))) if version.to_string() == "17.4")
        );
        let usb = parse("--usb-network=[fe80::1%3]:58783", "--quic").unwrap();
        assert!(matches!(usb.quic, Some(TunnelTransport::Quic(None))));
        assert!(parse("--wireless", "--quic=unknown").is_err());
        assert_ne!(invoke(&["--quic", "tunnel", "info"], "unused").0, EXIT_OK);
    }

    #[test]
    fn arguments_are_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn json_failures_are_one_json_value_on_standard_output() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket = format!("UNIX:{}", dir.path().join("absent.sock").display());
        let (code, out, err) = invoke(&["list", "--json"], &socket);
        assert_eq!(code, EXIT_ERROR);
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["error"]["code"], "usbmuxd_unreachable");
        assert!(err.is_empty(), "{err}");
        let (code, out, err) = invoke(&["list"], &socket);
        assert_eq!(code, EXIT_ERROR);
        assert!(out.is_empty(), "{out}");
        assert!(err.contains("hint:"), "{err}");
    }

    #[test]
    fn json_syntax_failure_does_not_quote_input() {
        let (code, out, err) = invoke(
            &["--json", "info", "battery", "--interval", "private"],
            "unused",
        );
        assert_eq!(code, EXIT_USAGE);
        assert_eq!(err, "");
        assert!(!out.contains("private"));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&out).unwrap()["error"]["code"],
            "invalid_argument"
        );
    }
    #[test]
    fn usage_errors_and_help_have_their_own_exit_codes() {
        assert_eq!(invoke(&["nonsense"], "unused").0, EXIT_USAGE);
        let (code, out, _) = invoke(&["--help"], "unused");
        assert_eq!(code, EXIT_OK);
        assert!(out.contains("Inspect Safari"), "{out}");
    }
}

#[cfg(test)]
mod embedded_tests {
    use super::*;

    #[test]
    fn embedded_help_uses_the_invoked_name() {
        for (args, usage) in [
            ("web --help", "xdev web"),
            ("device web --help", "xdev device web"),
        ] {
            let args: Vec<_> = args.split_whitespace().map(String::from).collect();
            let mut out = vec![];
            run_embedded(&args, PathBuf::new(), &mut out, &mut vec![]).unwrap();
            let help = String::from_utf8(out).unwrap();
            assert!(
                help.contains(usage) && help.contains("xdev debug"),
                "{help}"
            );
            assert!(!help.contains("xdev-device"));
        }
    }
}
