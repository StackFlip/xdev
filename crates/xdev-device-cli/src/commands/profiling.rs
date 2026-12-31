//! Instruments queries and live samples.
use crate::context::Context;
use clap::{Args, Subcommand};
use std::{
    fs::File,
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};
use xdev_device::{
    error::{DeviceError, Result},
    profiling::{Monitor, Query, Source, public_data, query},
    session::Session,
};
#[derive(Debug, Args)]
pub(crate) struct Command {
    #[command(subcommand)]
    action: Action,
}
#[derive(Debug, Args)]
pub(super) struct Live {
    /// Milliseconds between samples.
    #[arg(long="interval-ms",default_value_t=1000,value_parser=clap::value_parser!(u32).range(1..=60000))]
    pub interval: u32,
    /// Stop after this many samples. By default wait for Ctrl-C.
    #[arg(long,value_parser=clap::value_parser!(u32).range(1..))]
    pub count: Option<u32>,
}
#[derive(Debug, Subcommand)]
enum Limit {
    /// Disable the memory limit for a process (requires --yes)
    Off { pid: u32 },
}
#[derive(Debug, Subcommand)]
enum Action {
    /// Save a private memory graph of a running debuggable process
    Memgraph {
        #[arg(value_parser=clap::value_parser!(u32).range(1..))]
        pid: u32,
        #[arg(short, long)]
        output: PathBuf,
        /// Save only leaked objects. No file is created if there are no leaks
        #[arg(long)]
        leaked_only: bool,
    },
    /// Relaunch a debuggable app and stream heap events until Ctrl-C (requires --yes)
    Allocations {
        bundle: String,
        #[arg(long,value_parser=clap::value_parser!(u32).range(1..))]
        count: Option<u32>,
    },

    /// List or download shared cache symbols
    #[command(subcommand)]
    Symbols(SymbolAction),
    /// Read launch timing for a process
    LaunchTime { pid: u32 },
    /// Inspect virtual memory regions
    VmRegions { pid: u32 },
    /// List processes once, or poll with --count or --watch.
    Processes {
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        core_device: bool,
        #[arg(long)]
        watch: bool,
        #[command(flatten)]
        live: Live,
    },
    /// Read hardware information
    Hardware,
    /// Read system information
    DeviceInformation,
    /// List network connections
    Netstat,
    /// List files at a device path
    Files { path: String },
    /// Check whether a process is running
    IsRunningPid { pid: u32 },
    /// Find the process ID of an app
    ProcessIdForBundleId { bundle: String },
    /// Look up a user ID
    NameForUid { uid: u32 },
    /// Look up a group ID
    NameForGid { gid: u32 },
    /// List trace event codes
    TraceCodes,
    /// Change the memory limit for a process
    #[command(subcommand)]
    MemoryLimit(Limit),
    /// Sample CPU, memory, disk and network metrics with process data.
    System {
        #[command(flatten)]
        live: Live,
        #[arg(long)]
        pid: Option<u32>,
        #[arg(long, default_value = "cpuUsage")]
        sort: String,
        #[arg(long)]
        minimum_cpu: Option<f64>,
    },
    /// Sample energy use for a process
    Energy {
        pid: u32,
        #[command(flatten)]
        live: Live,
    },
    /// Sample FPS and GPU counters.
    Graphics(Live),
    /// Stream network counters
    Network(Live),
    /// Watch app state changes or observe output activity and termination for a PID.
    Notifications {
        #[arg(long)]
        pid: Option<u32>,
        #[command(flatten)]
        live: Live,
    },
    /// Enable HTTP instrumentation without printing request contents.
    Har(Live),
    /// Sample running threads every millisecond. Show addresses grouped by thread.
    Time(Live),
    /// Report the initial task and thread snapshot and user return addresses.
    Stackshot,
    /// Save raw kdebug data and count recognized event names.
    Trace {
        #[arg(short, long)]
        output: PathBuf,
        #[command(flatten)]
        live: Live,
    },
}
pub(super) fn show(ctx: &Context<'_>, value: &serde_json::Value) -> Result<()> {
    ctx.emit(value, || {
        value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned)
    })
}
pub(super) fn create(path: &Path) -> Result<File> {
    let mut opts = File::options();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    opts.open(path).map_err(|e| DeviceError::local_io(path, &e))
}
pub(super) async fn interrupt() {
    let _signal = tokio::signal::ctrl_c().await;
}
pub(crate) async fn run(ctx: &Context<'_>, command: Command) -> Result<()> {
    if matches!(command.action, Action::MemoryLimit(_)) {
        ctx.confirm("Disable this process's memory limit.")?;
    }
    if matches!(command.action, Action::Har(_)) {
        ctx.confirm("Enable HTTP archive logging for all processes while monitoring.")?;
    }
    if matches!(command.action, Action::Allocations { .. }) {
        ctx.confirm("Stop any running instance of the app and relaunch it with heap recording.")?;
    }
    if matches!(command.action, Action::Symbols(SymbolAction::Fetch { .. })) {
        ctx.confirm("Save the device's shared cache symbols to a new directory.")?;
    }
    let mut s = ctx.session().await?;
    let q = match command.action {
        Action::Memgraph {
            pid,
            output,
            leaked_only,
        } => {
            let path = xdev_device::diagnostics::output_path(&output)?;
            let (data, count) =
                Box::pin(xdev_device::profiling::memgraph(&mut s, pid, leaked_only)).await?;
            if !data.is_empty() {
                let mut file = create(&path)?;
                if let Err(error) = file.write_all(&data).and_then(|()| file.sync_all()) {
                    let _cleanup = std::fs::remove_file(&path);
                    return Err(DeviceError::local_io(&path, &error));
                }
            }
            return show(
                ctx,
                &serde_json::json!({"pid":pid,"leaked_count":count,"bytes":data.len()}),
            );
        }
        Action::Allocations { bundle, count } => {
            return tokio::select! {
                ()=interrupt()=>Ok(()),
                result=Box::pin(xdev_device::profiling::allocations(&mut s,&bundle,count.unwrap_or(u32::MAX),|row|show(ctx,row)))=>result
            };
        }
        Action::Symbols(action) => return Box::pin(symbols(ctx, &mut s, action)).await,
        Action::LaunchTime { pid } => Query::Launch(pid),
        Action::VmRegions { pid } => Query::Regions(pid),
        Action::Processes {
            name,
            core_device,
            watch,
            live,
        } => return poll_processes(ctx, &mut s, name.as_deref(), core_device, watch, &live).await,
        Action::Hardware => Query::Hardware,
        Action::Files { path } => Query::Files(path),
        Action::DeviceInformation => Query::System,
        Action::Netstat => Query::Network,
        Action::IsRunningPid { pid } => Query::Running(pid),
        Action::ProcessIdForBundleId { bundle } => Query::Pid(bundle),
        Action::NameForUid { uid } => Query::User(uid),
        Action::NameForGid { gid } => Query::Group(gid),
        Action::TraceCodes => Query::Codes,
        Action::MemoryLimit(Limit::Off { pid }) => Query::MemoryLimitOff(pid),
        action => return live_action(ctx, &mut s, action).await,
    };
    show(ctx, &public_data(&query(&mut s, q).await?))
}
async fn live_action(ctx: &Context<'_>, s: &mut Session, action: Action) -> Result<()> {
    let (source, live) = match action {
        Action::System {
            live,
            pid,
            sort,
            minimum_cpu,
        } => (
            Source::System {
                pid,
                sort,
                minimum_cpu,
            },
            live,
        ),
        Action::Energy { pid, live } => (Source::Energy(pid), live),
        Action::Graphics(live) => (Source::Graphics, live),
        Action::Network(live) => (Source::Network, live),
        Action::Notifications { live, pid } => {
            (pid.map_or(Source::Notifications, Source::Observe), live)
        }
        Action::Har(live) => {
            ctx.note("This enables HTTP logging. A separate archive consumer is required to write a HAR file.")?;
            (Source::Har, live)
        }
        Action::Time(live) => (Source::Time, live),
        Action::Stackshot => (
            Source::Stackshot,
            Live {
                interval: 100,
                count: Some(1),
            },
        ),
        Action::Trace { output, live } => {
            return sample(ctx, s, Source::Trace, live, Some(output)).await;
        }
        _ => return Err(DeviceError::invalid("Choose a live profile.")),
    };
    sample(ctx, s, source, live, None).await
}
async fn poll_processes(
    ctx: &Context<'_>,
    s: &mut Session,
    name: Option<&str>,
    core_device: bool,
    watch: bool,
    live: &Live,
) -> Result<()> {
    let count = live.count.unwrap_or(if watch { u32::MAX } else { 1 });
    let work = async {
        for index in 0..count {
            if index > 0 {
                tokio::time::sleep(Duration::from_millis(live.interval.into())).await;
            }
            let rows = Box::pin(xdev_device::profiling::processes(s, core_device, name)).await?;
            show(ctx, &rows)?;
        }
        Ok(())
    };
    tokio::select! {()=interrupt()=>Ok(()),result=work=>result}
}
async fn sample(
    ctx: &Context<'_>,
    s: &mut Session,
    source: Source,
    live: Live,
    path: Option<PathBuf>,
) -> Result<()> {
    let mut file = path.as_deref().map(create).transpose()?;
    let paced = matches!(source, Source::Energy(_));
    let mut monitor = Box::pin(Monitor::start(s, source, live.interval)).await?;
    let work = async {
        for _ in 0..live.count.unwrap_or(u32::MAX) {
            if paced {
                tokio::time::sleep(Duration::from_millis(live.interval.into())).await;
            }
            let (sample, bytes) = monitor.sample().await?;
            if let (Some(f), Some(p)) = (&mut file, &path) {
                f.write_all(&bytes)
                    .map_err(|e| DeviceError::local_io(p, &e))?;
            }
            show(ctx, &sample)?;
            if sample.get("event").and_then(serde_json::Value::as_str) == Some("terminated") {
                break;
            }
        }
        Ok(())
    };
    let result = tokio::select! {()=interrupt()=>Ok(()),r=work=>r};
    let stop = monitor.stop().await;
    result.and(stop)
}
#[derive(Debug, Subcommand)]
enum SymbolAction {
    /// List shared cache files and sizes in bytes
    List,
    /// Download shared cache files to a new directory (requires --yes)
    Fetch {
        #[arg(short, long)]
        output: PathBuf,
    },
}
async fn symbols(ctx: &Context<'_>, s: &mut Session, action: SymbolAction) -> Result<()> {
    let manifest = xdev_device::profiling::Symbols::list(s).await?;
    let bytes = manifest.files().iter().map(|v| v.bytes).sum::<u64>();
    if let SymbolAction::Fetch { output } = action {
        ctx.note(&format!("{} files, {bytes} bytes.", manifest.files().len()))?;
        tokio::select! {()=interrupt()=>return Ok(()),r=manifest.fetch(s,&output)=>r?}
        return show(ctx, &serde_json::json!({"bytes":bytes,"output":output}));
    }
    show(ctx, &serde_json::json!(manifest.files()))
}
#[cfg(test)]
mod tests {
    use clap::Parser;
    #[test]
    fn arguments() {
        for action in [
            "launch-time 20",
            "vm-regions 20",
            "processes",
            "processes --name Test --core-device --count 2",
            "system --minimum-cpu 2.5",
            "allocations org.example.app --count 5 --yes",
            "memgraph 4 --output a.memgraph --leaked-only",
            "hardware",
            "device-information",
            "netstat",
            "files /",
            "is-running-pid 1",
            "process-id-for-bundle-id app",
            "name-for-uid 1",
            "name-for-gid 1",
            "trace-codes",
            "memory-limit off 20",
            "system --pid 20 --sort physFootprint",
            "energy 20",
            "graphics",
            "network",
            "notifications",
            "notifications --pid 42 --count 1",
            "har",
            "time --count 2",
            "stackshot",
            "trace -o raw",
            "symbols list",
            "symbols fetch -o folder",
        ] {
            crate::Cli::try_parse_from(
                ["xdev-device", "profile"]
                    .into_iter()
                    .chain(action.split_whitespace()),
            )
            .unwrap();
        }
    }
}
