//! Save packet captures and run Instruments network tests.
use crate::context::{Context, Format};
use clap::{Args, Subcommand};
use std::{
    fs::OpenOptions,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};
use xdev_device::{
    error::{DeviceError, Result},
    network::{self, Condition, Filter},
};

#[derive(Debug, Args)]
pub(crate) struct Command {
    #[command(subcommand)]
    action: Action,
}
#[derive(Debug, Subcommand)]
enum Action {
    /// Write a pcapng stream with process comments
    Capture {
        #[command(flatten)]
        sink: Sink,
        #[arg(long)]
        interface: Option<String>,
        #[arg(long)]
        pid: Option<u32>,
        #[arg(long)]
        process: Option<String>,
    },
    /// Save a Bluetooth `PacketLogger` file
    Bluetooth(Sink),
    Condition {
        #[command(subcommand)]
        action: Profile,
    },
    Connections,
}
#[derive(Debug, Args)]
struct Sink {
    /// Use - for standard output
    #[arg(long)]
    output: PathBuf,
    #[arg(long)]
    count: Option<std::num::NonZeroU64>,
}
#[derive(Debug, Subcommand)]
enum Profile {
    List,
    Clear,
    Set { group: String, profile: String },
}
async fn stop() -> Result<()> {
    tokio::signal::ctrl_c()
        .await
        .map_err(|_| DeviceError::protocol("could not listen for Ctrl-C"))
}
pub(crate) async fn run(ctx: &Context<'_>, command: Command) -> Result<()> {
    match command.action {
        Action::Capture {
            sink,
            interface,
            pid,
            process,
        } => {
            save(
                ctx,
                sink,
                Some(Filter {
                    pid,
                    interface,
                    process,
                }),
            )
            .await
        }
        Action::Bluetooth(sink) => save(ctx, sink, None).await,
        Action::Condition { action } => {
            let mut session = ctx.session().await?;
            let mode = match &action {
                Profile::List => Condition::List,
                Profile::Clear => Condition::Clear,
                Profile::Set { group, profile } => Condition::Set(group, profile),
            };
            let mut signal =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                    .map_err(|_| DeviceError::protocol("could not listen for Ctrl-C"))?;
            let wait = async {
                ctx.note("Press Ctrl-C to clear the condition.")?;
                signal
                    .recv()
                    .await
                    .ok_or_else(|| DeviceError::protocol("interrupt listener closed"))
            };
            let value = Box::pin(network::condition(&mut session, mode, wait)).await?;
            ctx.emit(&value, || format!("{value:#}"))
        }
        Action::Connections => {
            let mut session = ctx.session().await?;
            Box::pin(network::connections(
                &mut session,
                |v| ctx.emit(v, || v.to_string()),
                stop(),
            ))
            .await
        }
    }
}
async fn save(ctx: &Context<'_>, sink: Sink, filter: Option<Filter>) -> Result<()> {
    let stdout = sink.output == Path::new("-");
    if stdout && ctx.format() == Format::Json {
        return Err(DeviceError::invalid(
            "use a file for binary output with --json",
        ));
    }
    let mut session = ctx.session().await?;
    let service = if filter.is_some() {
        "com.apple.pcapd"
    } else {
        "com.apple.bluetooth.BTPacketLogger"
    };
    let mut device = session.raw_service(service).await?;
    let local = |e| DeviceError::local_io(&sink.output, &e);
    let mut file = if stdout {
        None
    } else {
        Some(
            OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(xdev_device::diagnostics::output_path(&sink.output)?)
                .map_err(local)?,
        )
    };
    let mut write = |data: &[u8]| match &mut file {
        Some(f) => f.write_all(data).and_then(|()| f.flush()).map_err(local),
        None => ctx.write_raw(data),
    };
    if filter.is_some() {
        write(&network::header()?)?;
    }
    let mut count = 0_u64;
    let cancelled = stop();
    tokio::pin!(cancelled);
    for _ in 0..u64::MAX {
        let packet = tokio::select! {
            done=&mut cancelled=>{done?;break},
            next=async{match &filter{
                Some(selector)=>network::capture(&mut device,selector).await,
                None=>network::bluetooth(&mut device).await,
            }}=>next?,
        };
        if let Some(bytes) = packet {
            write(&bytes)?;
            count = count.saturating_add(1);
            if sink.count.is_some_and(|n| count == n.get()) {
                break;
            }
        }
    }
    if stdout {
        return Ok(());
    }
    ctx.emit(&serde_json::json!({"packets":count}), || {
        format!("Saved {count} packets.")
    })
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;
    #[test]
    fn actions_parse() {
        for example in [
            "capture --output - --count 1 --interface en0 --process App --pid 12",
            "bluetooth --output x.pklg",
            "connections",
            "condition list",
            "condition set group profile",
            "condition clear",
        ] {
            let args = ["xdev-device", "network"]
                .into_iter()
                .chain(example.split_whitespace());
            crate::Cli::try_parse_from(args).unwrap();
        }
    }
}
