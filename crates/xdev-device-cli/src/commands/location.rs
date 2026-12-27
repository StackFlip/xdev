//! Hold or replay simulated locations.
use crate::context::Context;
use clap::{Args, Subcommand};
use std::path::PathBuf;
use xdev_device::{
    error::{DeviceError, Result},
    location::{self, Point},
};

#[derive(Debug, Args)]
pub(crate) struct Command {
    #[command(subcommand)]
    action: Action,
}
#[derive(Debug, Subcommand)]
enum Action {
    /// Hold a fixed location until Ctrl-C or the time limit
    Set {
        /// Seconds to hold the fix. Omit to wait for Ctrl-C
        #[arg(long,value_parser=clap::value_parser!(u64).range(1..=86400))]
        duration: Option<u64>,
        #[arg(allow_negative_numbers = true)]
        lat: f64,
        #[arg(allow_negative_numbers = true)]
        lon: f64,
    },
    /// Stop location simulation
    Clear,
    /// Follow GPX times, using --interval seconds where timestamps are absent
    Play {
        gpx: PathBuf,
        #[arg(long, default_value = "1")]
        /// Playback multiplier. Use 2 for double speed
        speed: f64,
        #[arg(long, default_value = "1")]
        /// Seconds between untimed points before scaling
        interval: f64,
    },
    /// Move from one coordinate to another over --duration seconds
    Route {
        #[arg(allow_negative_numbers = true)]
        lat: f64,
        #[arg(allow_negative_numbers = true)]
        lon: f64,
        #[arg(allow_negative_numbers = true)]
        end_lat: f64,
        #[arg(allow_negative_numbers = true)]
        end_lon: f64,
        /// Route duration in seconds
        #[arg(long, default_value = "60")]
        duration: f64,
        #[arg(long, default_value = "60")]
        steps: u32,
    },
    /// List available location scenarios
    Scenarios,
}
pub(crate) async fn run(ctx: &Context<'_>, command: Command) -> Result<()> {
    let hold = matches!(command.action, Action::Set { duration: None, .. });
    let steps = match command.action {
        Action::Set { lat, lon, duration } => vec![
            Point::new(lat, lon)?
                .hold_for(std::time::Duration::from_secs(duration.unwrap_or_default())),
        ],
        Action::Clear => Vec::new(),
        Action::Play {
            gpx,
            speed,
            interval,
        } => tokio::task::spawn_blocking(move || location::load(&gpx, speed, interval))
            .await
            .map_err(|_| DeviceError::invalid("could not read GPX file"))??,
        Action::Route {
            lat,
            lon,
            end_lat,
            end_lon,
            duration,
            steps,
        } => location::route(
            Point::new(lat, lon)?,
            Point::new(end_lat, end_lon)?,
            steps,
            duration,
        )?,
        Action::Scenarios => {
            let mut session = ctx.session().await?;
            let names = location::scenarios(&mut session).await?;
            return ctx.emit(&names, || names.join("\n"));
        }
    };
    let mut session = ctx.session().await?;
    if !steps.is_empty() {
        ctx.note("Keep this connection open. Completion or Ctrl-C restores the real location.")?;
    }
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .map_err(|_| DeviceError::protocol("could not listen for Ctrl-C"))?;
    let stop = async {
        interrupt
            .recv()
            .await
            .ok_or_else(|| DeviceError::protocol("interrupt listener closed"))
    };
    Box::pin(location::simulate(&mut session, &steps, hold, stop)).await?;
    ctx.emit(&serde_json::json!({"simulated":false}), || {
        "Restored real location.".into()
    })
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;
    #[test]
    fn actions_parse() {
        for example in [
            "set -1.5 -23",
            "set 1 2 --duration 30",
            "clear",
            "route -10 20 20 -40 --duration 5 --steps 2",
            "play a.gpx --speed 4 --interval 2",
            "scenarios",
        ] {
            let args = ["xdev-device", "location"]
                .into_iter()
                .chain(example.split_whitespace());
            crate::Cli::try_parse_from(args).unwrap();
        }
    }
}
