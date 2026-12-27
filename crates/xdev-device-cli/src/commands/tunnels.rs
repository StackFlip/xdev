//! Long-running loopback forwards.
use crate::context::Context;
use clap::{Args, Subcommand};
use xdev_device::error::{DeviceError, ErrorCode, Result};
use xdev_device::tunnels::{Forward, services};

#[derive(Debug, Args)]
pub(crate) struct Command {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Discover remote pairing and initial service directory endpoints
    Browse {
        /// Use IPv6 on this numeric interface index
        #[arg(long)]
        interface: Option<u32>,
    },
    /// Show remote service names and ports
    Services,
    /// Show the device identifier, iOS version, directory protocol and services
    Info,
    /// Forward a local TCP port through usbmuxd
    Forward {
        #[arg(value_name="LOCAL:REMOTE",value_parser=parse_ports)]
        ports: (u16, u16),
        /// Select a device by serial number
        #[arg(long, conflicts_with = "udid")]
        serial: Option<String>,
    },
    /// Forward raw tunnel services and expose a loopback HTTP directory
    Serve {
        /// Repeat to forward more than one service or port
        #[arg(value_name="LOCAL:SERVICE",num_args=1..=16)]
        routes: Vec<String>,
        /// HTTP port for GET / (zero picks a free port)
        #[arg(long, default_value_t = 0)]
        status_port: u16,
    },
}

fn parse_ports(text: &str) -> std::result::Result<(u16, u16), String> {
    let (local, remote) = text.split_once(':').ok_or("Use LOCAL:REMOTE.")?;
    let local = local.parse().map_err(|_| "Invalid local port.")?;
    let remote = remote
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
        .ok_or("Invalid remote port.")?;
    Ok((local, remote))
}

pub(crate) async fn run(ctx: &Context<'_>, command: Command) -> Result<()> {
    let mut forwards = Vec::new();
    let mut tasks = tokio::task::JoinSet::new();
    match command.action {
        Action::Forward {
            ports: (local, remote),
            serial,
        } => {
            let mut options = ctx.options().clone();
            if serial.is_some() {
                options.udid = serial;
            }
            forwards.push((
                remote.to_string(),
                Forward::usb(&options, local, remote).await?,
            ));
        }
        Action::Browse { interface } => return browse(ctx, interface).await,
        Action::Info => return info(ctx).await,
        Action::Services => {
            let list = services(&mut ctx.session().await?).await?;
            return ctx.emit(&list, || {
                list.iter()
                    .map(|s| format!("{}  {}", s.port, s.name))
                    .collect::<Vec<_>>()
                    .join("\n")
            });
        }
        Action::Serve {
            routes,
            status_port,
        } => {
            let mut session = ctx.session().await?;
            let list = services(&mut session).await?;
            if session.has_lockdown_provider()
                || list
                    .iter()
                    .any(|s| s.name == "com.apple.mobile.heartbeat.shim.remote")
            {
                let client = session
                    .service::<idevice::heartbeat::HeartbeatClient>()
                    .await?;
                tasks.spawn(xdev_device::tunnels::heartbeat(client));
            }
            for route in routes {
                let (local, name, remote) = resolve(&route, &list)?;
                forwards.push((
                    name.to_owned(),
                    Forward::tunnel(&mut session, local, remote).await?,
                ));
            }
            forwards.push((
                "HTTP".to_owned(),
                Forward::status(status_port, &list).await?,
            ));
        }
    }
    for (target, forward) in forwards {
        let address = forward.address()?;
        ctx.emit(
            &serde_json::json!({"local":address,"target":target}),
            || format!("{address}  {target}"),
        )?;
        tasks.spawn(forward.serve());
    }
    tokio::select! {
        signal=tokio::signal::ctrl_c()=>signal.map_err(|_|DeviceError::protocol("Could not receive Ctrl-C.")),
        done=tasks.join_next()=>done.and_then(std::result::Result::ok).unwrap_or_else(||Err(DeviceError::protocol("Forwarding stopped."))),
    }
}

fn resolve<'a>(
    route: &'a str,
    list: &[xdev_device::tunnels::Service],
) -> Result<(u16, &'a str, u16)> {
    let (local, name) = route
        .split_once(':')
        .ok_or_else(|| DeviceError::invalid("Use LOCAL:SERVICE or LOCAL:PORT."))?;
    let local = local
        .parse()
        .map_err(|_| DeviceError::invalid("Invalid local port."))?;
    let remote = name
        .parse()
        .ok()
        .or_else(|| list.iter().find(|s| s.name == name).map(|s| s.port))
        .ok_or_else(|| {
            DeviceError::new(
                ErrorCode::ServiceUnavailable,
                "Service unavailable. Check Developer Mode and run `xdev-device image ensure`.",
            )
        })?;
    Ok((local, name, remote))
}

async fn browse(ctx: &Context<'_>, interface: Option<u32>) -> Result<()> {
    let mut endpoints = xdev_device::pairing::browse(interface, ctx.options().timeout).await?;
    endpoints.retain(|entry| {
        matches!(
            entry.service.as_str(),
            "_remotepairing._tcp.local" | "_remoted._tcp.local"
        )
    });
    ctx.emit(&endpoints, || {
        endpoints
            .iter()
            .map(|e| format!("{}  {}", e.address, e.service))
            .collect::<Vec<_>>()
            .join("\n")
    })
}

async fn info(ctx: &Context<'_>) -> Result<()> {
    let mut session = ctx.session().await?;
    let list = services(&mut session).await?;
    let protocol = session.tunnel().await?.directory.protocol_version;
    let version = session.version().to_string();
    let id = session.udid();
    ctx.emit(
        &serde_json::json!({"udid":id,"version":version,"protocol":protocol,"services":list}),
        || {
            format!(
                "{id}  iOS {version}  RSD {protocol}  {} services",
                list.len()
            )
        },
    )
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;
    #[test]
    fn arguments() {
        for args in [
            &["services"][..],
            &["info"],
            &["browse"],
            &["browse", "--interface", "3"],
            &["serve", "8000:debug", "0:123", "--status-port", "8123"],
            &["forward", "0:62078", "--serial", "A"],
        ] {
            crate::Cli::try_parse_from(
                ["xdev-device", "tunnel"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
            .unwrap();
        }
        assert!(crate::Cli::try_parse_from(["x", "tunnel", "forward", "123:0"]).is_err());
    }
}
