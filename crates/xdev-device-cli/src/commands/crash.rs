//! Inspect and collect crash reports.
use crate::context::Context;
use clap::{Args, Subcommand};
use std::{path::PathBuf, time::Duration};
use xdev_device::{
    crash::{self, Summary},
    error::Result,
    files::{Entry, Files, Root},
};

#[derive(Debug, Args)]
pub(crate) struct Command {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// List crash reports
    List,
    /// Open the file shell in the reports folder.
    Shell,
    /// Show a parsed IPS report by name, or the latest by modification time.
    Show {
        #[arg(default_value = "latest")]
        name: String,
    },
    /// Preserve folder structure when copying one report or all reports.
    Pull {
        name: Option<String>,
        #[arg(short, long)]
        output: PathBuf,
        #[arg(long)]
        remove: bool,
    },
    /// Watch for new crash reports until Ctrl-C
    Watch,
    /// Ask the device to flush pending reports
    Flush,
    /// Remove one crash report (requires --yes)
    Rm { name: String },
    /// Delete all listed reports.
    Clear,
    /// Wait for a capture you start on the device.
    Sysdiagnose {
        /// Start capture through `CoreDevice` on iOS 17 or later.
        #[arg(long)]
        start: bool,
        #[arg(short, long)]
        output: PathBuf,
        #[arg(long,default_value_t=600,value_parser=clap::value_parser!(u64).range(1..=86400))]
        wait_seconds: u64,
    },
}
fn describe(e: &Entry) -> String {
    format!("{}  {} bytes", e.path, e.size)
}
fn summary(s: &Summary) -> String {
    format!(
        "{}  {}\nException  {}\nTermination  {}\nCrashed thread  {}  ({} frames)",
        s.process,
        s.os.as_deref().unwrap_or("-"),
        s.exception.as_deref().unwrap_or("-"),
        s.termination.as_deref().unwrap_or("-"),
        s.crashed_thread
            .map_or_else(|| "-".into(), |n| n.to_string()),
        s.frames.len()
    )
}
pub(crate) async fn run(ctx: &Context<'_>, command: Command) -> Result<()> {
    if matches!(
        command.action,
        Action::Rm { .. } | Action::Clear | Action::Pull { remove: true, .. }
    ) {
        ctx.confirm("This permanently deletes the selected reports on the device.")?;
    }
    let mut session = ctx.session().await?;
    if matches!(command.action, Action::Flush) {
        Box::pin(crash::flush(&mut session)).await?;
        return ctx.emit(&serde_json::json!({"flushed":true}), || {
            "Reports flushed".into()
        });
    }
    if let Action::Sysdiagnose {
        start,
        output,
        wait_seconds,
    } = command.action
    {
        let timeout = Duration::from_secs(wait_seconds);
        let job = collect(ctx, &mut session, &output, timeout, start);
        return tokio::select! {
            result=Box::pin(job)=>result,
            _=tokio::signal::ctrl_c()=>Ok(())
        };
    }
    let mut files = Box::pin(Files::connect(&mut session, Root::Reports)).await?;
    match command.action {
        Action::Shell => {
            tokio::select! {r=Box::pin(super::files::shell(ctx,&mut files))=>r,_=tokio::signal::ctrl_c()=>Ok(())}
        }
        Action::Watch => tokio::select! {
        r=Box::pin(crash::watch(&mut files,|e|ctx.emit(e,||describe(e))))=>r,
        _=tokio::signal::ctrl_c()=>Ok(())
        },
        action => Box::pin(reports(ctx, &mut files, action)).await,
    }
}

async fn collect(
    ctx: &Context<'_>,
    session: &mut xdev_device::session::Session,
    output: &std::path::Path,
    timeout: Duration,
    start: bool,
) -> Result<()> {
    let mut progress = super::files::progress(ctx);
    let n = if start {
        ctx.note("Starting a sysdiagnose on the device. This can take several minutes.")?;
        Box::pin(crash::capture(session, output, timeout, progress)).await?
    } else {
        Box::pin(crash::sysdiagnose(session, output, timeout, |n| {
            if n == 0 {
                ctx.note("Start a sysdiagnose on the device now. Waiting for a new archive.")
            } else {
                progress(n)
            }
        }))
        .await?
    };
    ctx.emit(&serde_json::json!({"bytes":n}), || {
        format!("Downloaded {n} bytes")
    })
}

async fn reports(ctx: &Context<'_>, files: &mut Files, action: Action) -> Result<()> {
    let entries = Box::pin(crash::list(files)).await?;
    match action {
        Action::List => ctx.emit(&entries, || {
            entries.iter().map(describe).collect::<Vec<_>>().join("\n")
        }),
        Action::Show { name } => {
            let report = Box::pin(crash::show(files, crash::select(&entries, &name)?)).await?;
            ctx.emit(&report, || summary(&report))
        }
        Action::Pull {
            name,
            output,
            remove,
        } => {
            let selected = match name {
                None => entries.as_slice(),
                Some(name) => std::slice::from_ref(crash::select(&entries, &name)?),
            };
            let bytes = Box::pin(crash::pull(
                files,
                selected,
                &output,
                remove,
                super::files::progress(ctx),
            ))
            .await?;
            ctx.emit(
                &serde_json::json!({"bytes":bytes,"files":selected.len()}),
                || format!("Downloaded {bytes} bytes"),
            )
        }
        Action::Rm { name } => {
            let path = &crash::select(&entries, &name)?.path;
            Box::pin(files.remove(path, false)).await?;
            ctx.emit(&serde_json::json!({"removed":path}), || {
                format!("Removed {path}")
            })
        }
        Action::Clear => {
            for e in &entries {
                Box::pin(files.remove(&e.path, false)).await?;
            }
            ctx.emit(&serde_json::json!({"removed":entries.len()}), || {
                format!("Removed {} reports", entries.len())
            })
        }
        _ => Err(xdev_device::error::DeviceError::invalid(
            "Expected a report action",
        )),
    }
}
#[cfg(test)]
mod tests {
    use clap::Parser;
    #[test]
    fn removals_require_confirmation_before_connecting() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("absent");
        for command in [
            "file rm -r /demo",
            "app remove id",
            "crash rm a",
            "crash pull --output d --remove",
            "crash clear",
        ] {
            let inputs = crate::Inputs {
                args: ["dev", "--json"]
                    .into_iter()
                    .chain(command.split_whitespace())
                    .map(Into::into)
                    .collect(),
                usbmuxd_socket_address: Some(socket.to_string_lossy().into_owned()),
            };
            let mut out = Vec::new();
            let status = crate::run(&inputs, &mut out, &mut Vec::new());
            assert_eq!(status, crate::EXIT_USAGE);
            let reply: serde_json::Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(reply["error"]["code"], "confirmation_required");
        }
    }
    #[test]
    fn arguments() {
        for args in [
            "list",
            "shell",
            "show",
            "show a.ips",
            "pull --output d",
            "pull a --output d --remove",
            "watch",
            "flush",
            "rm a",
            "clear",
            "sysdiagnose --output x --wait-seconds 5",
            "sysdiagnose --start --output x",
        ] {
            crate::Cli::try_parse_from(["dev", "crash"].into_iter().chain(args.split_whitespace()))
                .unwrap();
        }
    }
}
