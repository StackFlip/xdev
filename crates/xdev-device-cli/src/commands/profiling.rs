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
    #[arg(long,default_value_t=1000,value_parser=clap::value_parser!(u32).range(1..=60000))]
    pub interval: u32,
    /// Stop after this many samples. By default wait for Ctrl-C.
    #[arg(long,value_parser=clap::value_parser!(u32).range(1..))]
    pub count: Option<u32>,
}
#[derive(Debug, Subcommand)]
enum Limit {
    Off { pid: u32 },
}
#[derive(Debug, Subcommand)]
enum Action {
    #[command(subcommand)]
    Symbols(SymbolAction),
    #[command(alias = "dyld-metrics")]
    LaunchTime {
        pid: u32,
    },
    VmRegions {
        pid: u32,
    },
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
    Hardware,
    DeviceInformation,
    Netstat,
    Files {
        path: String,
    },
    IsRunningPid {
        pid: u32,
    },
    ProcessIdForBundleId {
        bundle: String,
    },
    NameForUid {
        uid: u32,
    },
    NameForGid {
        gid: u32,
    },
    TraceCodes,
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
    Energy {
        pid: u32,
        #[command(flatten)]
        live: Live,
    },
    /// Sample FPS and GPU counters.
    #[command(alias = "fps")]
    Graphics(Live),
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
    let mut s = ctx.session().await?;
    let q = match command.action {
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
        Action::System {
            live,
            pid,
            sort,
            minimum_cpu,
        } => {
            return sample(
                ctx,
                &mut s,
                Source::System {
                    pid,
                    sort,
                    minimum_cpu,
                },
                live,
                None,
            )
            .await;
        }
        Action::Energy { pid, live } => {
            return sample(ctx, &mut s, Source::Energy(pid), live, None).await;
        }
        Action::Graphics(live) => return sample(ctx, &mut s, Source::Graphics, live, None).await,
        Action::Network(live) => return sample(ctx, &mut s, Source::Network, live, None).await,
        Action::Notifications { live, pid } => {
            return sample(
                ctx,
                &mut s,
                pid.map_or(Source::Notifications, Source::Observe),
                live,
                None,
            )
            .await;
        }
        Action::Har(live) => return sample(ctx, &mut s, Source::Har, live, None).await,
        Action::Time(live) => return sample(ctx, &mut s, Source::Time, live, None).await,
        Action::Stackshot => {
            return sample(
                ctx,
                &mut s,
                Source::Stackshot,
                Live {
                    count: Some(1),
                    interval: 100,
                },
                None,
            )
            .await;
        }
        Action::Trace { output, live } => {
            return sample(ctx, &mut s, Source::Trace, live, Some(output)).await;
        }
    };
    show(ctx, &public_data(&query(&mut s, q).await?))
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
    List,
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
        ctx.confirm("Save the device's shared cache symbols to a new directory.")?;
        tokio::select! {()=interrupt()=>return Ok(()),r=manifest.fetch(s,&output)=>r?}
        return show(ctx, &serde_json::json!({"bytes":bytes,"output":output}));
    }
    show(
        ctx,
        &serde_json::json!({"bytes":bytes,"files":manifest.files()}),
    )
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
