//! Save packet captures and run Instruments network tests.
use crate::context::{Context, Format};
use clap::{Args, Subcommand};
use std::{
    fs::OpenOptions,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};
use tokio::io::AsyncWriteExt as _;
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
    /// Save packets until Ctrl-C or the requested count
    Capture {
        #[command(flatten)]
        sink: Sink,
        /// Use classic Ethernet pcap instead of pcapng with process comments
        #[arg(long)]
        pcap: bool,
        #[arg(long)]
        interface: Option<String>,
        #[arg(long)]
        pid: Option<u32>,
        #[arg(long)]
        /// Match the process or effective process. Quote * wildcards
        process: Option<String>,
    },
    /// Save a Bluetooth `PacketLogger` file
    Bluetooth(Sink),
    /// List or simulate network conditions
    Condition {
        #[command(subcommand)]
        action: Profile,
    },
    /// Sample network counters for up to 256 PIDs
    Statistics {
        #[arg(required = true)]
        pids: Vec<u32>,
        /// Milliseconds between samples
        #[arg(long,default_value_t=1000,value_parser=clap::value_parser!(u64).range(10..=3_600_000))]
        interval_ms: u64,
    },
    /// Stream process IDs, connection endpoints and byte counters until Ctrl-C
    Connections,
}
#[derive(Debug, Args)]
struct Sink {
    /// Use - for standard output
    #[arg(short, long)]
    output: PathBuf,
    /// Stop after this many matching packets (default unlimited)
    #[arg(long)]
    count: Option<std::num::NonZeroU64>,
}
#[derive(Debug, Subcommand)]
enum Profile {
    /// List available conditions
    List,
    /// Clear the simulated condition
    Clear,
    /// Hold a network or thermal profile until Ctrl-C or the time limit
    Set {
        group: String,
        profile: String,
        /// Seconds to hold the profile. Omit to wait for Ctrl-C
        #[arg(long,value_parser=clap::value_parser!(u64).range(1..=86400))]
        duration: Option<u64>,
    },
}
fn interrupt() -> Result<tokio::signal::unix::Signal> {
    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .map_err(|_| DeviceError::protocol("could not listen for Ctrl-C"))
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
            pcap,
            interface,
            pid,
            process,
        } => {
            save(
                ctx,
                sink,
                pcap,
                Some(Filter {
                    pid,
                    interface,
                    process,
                }),
            )
            .await
        }
        Action::Bluetooth(sink) => save(ctx, sink, false, None).await,
        Action::Condition { action } => condition(ctx, action).await,
        Action::Statistics { pids, interval_ms } => {
            let mut session = ctx.session().await?;
            let mut signal = interrupt()?;
            Box::pin(network::sample(
                &mut session,
                &pids,
                std::time::Duration::from_millis(interval_ms),
                |v| ctx.emit(v, || v.to_string()),
                async {
                    signal
                        .recv()
                        .await
                        .ok_or_else(|| DeviceError::protocol("interrupt listener closed"))
                },
            ))
            .await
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
async fn condition(ctx: &Context<'_>, action: Profile) -> Result<()> {
    let mut session = ctx.session().await?;
    let mode = match &action {
        Profile::List => Condition::List,
        Profile::Clear => Condition::Clear,
        Profile::Set { group, profile, .. } => Condition::Set(group, profile),
    };
    let mut signal = interrupt()?;
    let wait = async {
        ctx.note("Press Ctrl-C to clear the condition.")?;
        if let Profile::Set {
            duration: Some(seconds),
            ..
        } = &action
        {
            tokio::select! {
                ()=tokio::time::sleep(std::time::Duration::from_secs(*seconds))=>return Ok(()),
                signal=signal.recv()=>return signal.ok_or_else(||DeviceError::protocol("interrupt listener closed")),
            }
        }
        signal
            .recv()
            .await
            .ok_or_else(|| DeviceError::protocol("interrupt listener closed"))
    };
    let value = Box::pin(network::condition(&mut session, mode, wait)).await?;
    ctx.emit(&value, || format!("{value:#}"))
}
async fn save(ctx: &Context<'_>, sink: Sink, pcap: bool, filter: Option<Filter>) -> Result<()> {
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
    let mut partial = Partial(None);
    let mut file = if stdout {
        None
    } else {
        let path = xdev_device::diagnostics::output_path(&sink.output)?;
        let handle = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .map_err(local)?;
        partial.0 = Some(path);
        Some(tokio::fs::File::from_std(handle))
    };
    if filter.is_some() {
        let bytes = if pcap {
            network::pcap_header()
        } else {
            network::header()?
        };
        write_packet(ctx, &mut file, &bytes, &sink.output).await?;
    }
    let mut count = 0_u64;
    let cancelled = stop();
    tokio::pin!(cancelled);
    for _ in 0..u64::MAX {
        let packet = tokio::select! {
            done=&mut cancelled=>{done?;break},
            next=async{match &filter{
                Some(selector)=>network::capture_format(&mut device,selector,pcap).await,
                None=>network::bluetooth(&mut device).await,
            }}=>next?,
        };
        if let Some(bytes) = packet {
            write_packet(ctx, &mut file, &bytes, &sink.output).await?;
            count = count.saturating_add(1);
            if sink.count.is_some_and(|n| count == n.get()) {
                break;
            }
        }
    }
    partial.0 = None;
    if stdout {
        return Ok(());
    }
    ctx.emit(&serde_json::json!({"packets":count}), || {
        format!("Saved {count} packets.")
    })
}

async fn write_packet(
    ctx: &Context<'_>,
    file: &mut Option<tokio::fs::File>,
    data: &[u8],
    path: &Path,
) -> Result<()> {
    let Some(f) = file else {
        return ctx.write_raw(data);
    };
    f.write_all(data)
        .await
        .map_err(|e| DeviceError::local_io(path, &e))?;
    f.flush().await.map_err(|e| DeviceError::local_io(path, &e))
}
struct Partial(Option<PathBuf>);
impl Drop for Partial {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            drop(std::fs::remove_file(path));
        }
    }
}
#[cfg(test)]
mod tests {
    use clap::Parser as _;
    #[test]
    fn partial_output_removed_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.pcap");
        std::fs::write(&path, b"incomplete").unwrap();
        drop(super::Partial(Some(path.clone())));
        assert!(!path.exists());
    }
    #[test]
    fn actions_parse() {
        for example in [
            "capture --pcap --output test.pcap",
            "capture --output - --count 1 --interface en0 --process App --pid 12",
            "bluetooth --output x.pklg",
            "connections",
            "statistics 42 43 --interval-ms 500",
            "condition list",
            "condition set group profile --duration 30",
            "condition clear",
        ] {
            let args = ["xdev-device", "network"]
                .into_iter()
                .chain(example.split_whitespace());
            crate::Cli::try_parse_from(args).unwrap();
        }
    }
}
