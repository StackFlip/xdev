//! One module per command group. Each owns its arguments and its output.

pub(crate) mod accessibility;
pub(crate) mod apps;
pub(crate) mod backup;
#[cfg(test)]
mod contract;
pub(crate) mod crash;
pub(crate) mod debugger;
pub(crate) mod diagnostics;
pub(crate) mod display;
pub(crate) mod files;
pub(crate) mod images;
pub(crate) mod location;
pub(crate) mod logs;
pub(crate) mod management;
pub(crate) mod network;
pub(crate) mod pairing;
pub(crate) mod profiling;
pub(crate) mod recovery;
pub(crate) mod tunnels;
pub(crate) mod web_inspector;
pub(crate) mod xctest;

use clap::Subcommand;
use xdev_device::error::Result;

use crate::context::Context;

/// Command groups.
#[derive(Debug, Subcommand)]
pub(crate) enum Group {
    /// Print the local package version without connecting to a device
    Version,
    /// List the devices connected to this computer
    List,
    /// Inspect Safari tabs and inspectable web views
    #[command(name = "web")]
    WebInspector(web_inspector::Command),
    /// Check and mount developer images from your own Xcode installation
    #[command(name = "image")]
    Images(images::Command),
    /// Pair with a device over USB or the network
    #[command(name = "pair")]
    Pairing(pairing::Command),
    /// Open tunnels and forward ports for other programs
    #[command(name = "tunnel")]
    Tunnels(tunnels::Command),
    /// List, install, remove, and launch apps, and open links
    #[command(name = "app")]
    Apps(apps::Command),
    /// Read and change files in the media folder and app containers
    #[command(name = "file")]
    Files(files::Command),
    /// List, fetch, and remove crash reports
    #[command(name = "crash")]
    Crash(crash::Command),
    /// Show the system log and watch notifications
    #[command(name = "log")]
    Logs(logs::Command),
    /// Show device information, battery state, and diagnostics
    #[command(name = "info")]
    Diagnostics(diagnostics::Command),
    /// Capture packets and simulate network conditions
    #[command(name = "network")]
    Network(network::Command),
    /// Simulate a location
    #[command(name = "location")]
    Location(location::Command),
    /// Take screenshots, stream the screen, and send input
    #[command(name = "display")]
    Display(display::Command),
    /// List processes and record performance data
    #[command(name = "profile")]
    Profiling(profiling::Command),
    /// Audit accessibility and change its settings
    #[command(name = "accessibility")]
    Accessibility(accessibility::Command),
    /// Run test bundles on the device
    #[command(name = "test")]
    Xctest(xctest::Command),
    /// Serve an app to LLDB
    #[command(name = "debug")]
    Debugger(debugger::Command),
    /// Manage profiles, activation state, and supervision
    #[command(name = "manage")]
    Management(management::Command),
    /// Back up and restore user data
    #[command(name = "backup")]
    Backup(backup::Command),
    /// Use recovery mode and restore the system
    #[command(name = "recovery")]
    Recovery(recovery::Command),
}

impl Group {
    /// Runs the command. Every future is boxed, because the clients make them large.
    pub(crate) async fn run(self, ctx: &Context<'_>) -> Result<()> {
        match self {
            Self::Version => {
                let version = env!("CARGO_PKG_VERSION");
                ctx.emit(&serde_json::json!({"version":version}), || {
                    version.to_owned()
                })
            }
            Self::List => list(ctx).await,
            Self::WebInspector(command) => Box::pin(web_inspector::run(ctx, command)).await,
            Self::Images(command) => Box::pin(images::run(ctx, command)).await,
            Self::Pairing(command) => Box::pin(pairing::run(ctx, command)).await,
            Self::Tunnels(command) => Box::pin(tunnels::run(ctx, command)).await,
            Self::Apps(command) => Box::pin(apps::run(ctx, command)).await,
            Self::Files(command) => Box::pin(files::run(ctx, command)).await,
            Self::Crash(command) => Box::pin(crash::run(ctx, command)).await,
            Self::Logs(command) => Box::pin(logs::run(ctx, command)).await,
            Self::Diagnostics(command) => Box::pin(diagnostics::run(ctx, command)).await,
            Self::Network(command) => Box::pin(network::run(ctx, command)).await,
            Self::Location(command) => Box::pin(location::run(ctx, command)).await,
            Self::Display(command) => Box::pin(display::run(ctx, command)).await,
            Self::Profiling(command) => Box::pin(profiling::run(ctx, command)).await,
            Self::Accessibility(command) => Box::pin(accessibility::run(ctx, command)).await,
            Self::Xctest(command) => Box::pin(xctest::run(ctx, command)).await,
            Self::Debugger(command) => Box::pin(debugger::run(ctx, command)).await,
            Self::Management(command) => Box::pin(management::run(ctx, command)).await,
            Self::Backup(command) => Box::pin(backup::run(ctx, command)).await,
            Self::Recovery(command) => Box::pin(recovery::run(ctx, command)).await,
        }
    }
}

async fn list(ctx: &Context<'_>) -> Result<()> {
    let mut devices = xdev_device::session::list_devices(ctx.options()).await?;
    if let Some(udid) = &ctx.options().udid {
        devices.retain(|device| xdev_device::session::same_udid(&device.udid, udid));
    }
    ctx.emit(&devices, || {
        if devices.is_empty() {
            return "no devices connected".to_owned();
        }
        let line = |device: &xdev_device::session::AttachedDevice| {
            let link = match device.link {
                xdev_device::session::Link::Usb => "USB",
                xdev_device::session::Link::Network => "network",
            };
            format!("{}  {link}", device.udid)
        };
        devices.iter().map(line).collect::<Vec<_>>().join("\n")
    })
}

/// Preserve the keys of services that return a dictionary instead of an array.
fn list_rows(value: serde_json::Value) -> Result<serde_json::Value> {
    use serde_json::{Value, json};
    match value {
        Value::Array(_) => Ok(value),
        Value::Object(entries) => Ok(Value::Array(
            entries
                .into_iter()
                .map(|(key, entry)| json!({"key":key,"value":entry}))
                .collect(),
        )),
        _ => Err(xdev_device::error::DeviceError::protocol(
            "Expected a list or keyed entries from the device.",
        )),
    }
}
