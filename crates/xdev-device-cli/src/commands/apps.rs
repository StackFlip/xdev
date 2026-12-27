//! List, install and control applications.
use crate::context::Context;
use clap::{Args, Subcommand, ValueEnum};
use std::{fmt, path::PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use xdev_device::{
    apps::{self, Launch, Progress},
    error::{DeviceError, ErrorCode, Result},
    files::save,
};

#[derive(Args)]
pub(crate) struct Command {
    #[command(subcommand)]
    action: Action,
}
impl fmt::Debug for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Command").finish_non_exhaustive()
    }
}
#[derive(Clone, Copy, ValueEnum)]
enum Kind {
    Any,
    User,
    System,
    Hidden,
}
impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Any => "Any",
            Self::User => "User",
            Self::System => "System",
            Self::Hidden => "Hidden",
        }
    }
}

#[derive(Subcommand)]
enum Action {
    /// List installed apps
    List {
        #[arg(long, value_enum, default_value = "any")]
        kind: Kind,
        #[arg(long)]
        sizes: bool,
        /// Include apps waiting for installation.
        #[arg(long)]
        placeholders: bool,
    },
    /// Read installation metadata for an app
    InstallRecord { bundle: String },
    /// Inspect one or more installed bundle IDs.
    Info {
        #[arg(required=true,num_args=1..=256)]
        bundles: Vec<String>,
    },
    /// Install a signed IPA or .app folder.
    Install { package: PathBuf },
    /// Upgrade an installed app with a signed package
    Upgrade { package: PathBuf },
    /// Remove an app and its data (requires --yes)
    Remove {
        #[arg(long)]
        core: bool,
        bundle: String,
    },
    /// Launch an installed app by bundle ID
    Launch {
        bundle: String,
        #[arg(long = "env", value_name = "NAME=VALUE")]
        environment: Vec<String>,
        #[arg(long)]
        wait_for_debugger: bool,
        /// Stop a running instance first (requires --yes)
        #[arg(long)]
        kill_existing: bool,
        #[arg(long)]
        console: bool,
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Send SIGTERM to a process (requires --yes)
    Terminate { pid: u32 },
    /// Send a numeric signal to a process (requires --yes)
    Signal { pid: u32, number: u32 },
    /// List installed apps through Instruments.
    ListInstruments,
    /// List installed apps through `CoreDevice` on iOS 17 or later.
    ListCore,
    /// Send SIGTERM to exact process name matches. Requires --yes.
    TerminateName { name: String },
    /// List running processes
    Running,
    /// Wait for a process to exit through `CoreDevice`. Ctrl-C stops monitoring.
    Wait { pid: u32 },
    /// Deliver a URL to the app without a restart.
    OpenUrl {
        bundle: String,
        #[arg(allow_hyphen_values = true)]
        url: String,
    },
    /// Save an app icon as a PNG.
    Icon {
        bundle: String,
        #[arg(short, long)]
        output: PathBuf,
    },
}

fn describe(app: &apps::App) -> String {
    let bytes = |size: Option<u64>| size.map_or_else(|| "-".into(), |n| n.to_string());
    let text = format!(
        "{}  {}  {}  {}",
        app.bundle_id,
        app.name.as_deref().unwrap_or("-"),
        app.version.as_deref().unwrap_or("-"),
        app.kind.as_deref().unwrap_or("-")
    );
    if app.static_bytes.is_some() || app.data_bytes.is_some() {
        return format!(
            "{text}  app {} B  data {} B",
            bytes(app.static_bytes),
            bytes(app.data_bytes)
        );
    }
    text
}
fn emit_pid(ctx: &Context<'_>, pid: u32) -> Result<()> {
    ctx.emit(&serde_json::json!({"pid":pid}), || format!("PID {pid}"))
}

async fn console_output(ctx: &Context<'_>, socket: Box<dyn idevice::ReadWrite>) -> Result<()> {
    let mut input = BufReader::new(socket);
    for _ in 0..1_000_000 {
        let mut bytes = Vec::new();
        let len = (&mut input)
            .take(65537)
            .read_until(b'\n', &mut bytes)
            .await
            .map_err(|_| DeviceError::new(ErrorCode::ConnectionLost, "Console disconnected"))?;
        if len == 0 {
            return Ok(());
        }
        if len > 65536 {
            return Err(DeviceError::protocol("Console line exceeds 64 KiB"));
        }
        let line: String = String::from_utf8_lossy(&bytes)
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        let line = if super::files::sensitive(&line) {
            "[Sensitive output omitted]"
        } else {
            line.as_str()
        };
        ctx.emit(&serde_json::json!({"console":line}), || line.to_owned())?;
    }
    Ok(())
}
async fn start(
    ctx: &Context<'_>,
    mut launch: Launch,
    environment: Vec<String>,
    console: bool,
) -> Result<()> {
    for item in environment {
        let (k, v) = item
            .split_once('=')
            .filter(|(k, _)| !k.is_empty())
            .ok_or_else(|| DeviceError::invalid("Use --env NAME=VALUE"))?;
        launch.environment.insert(k.into(), v.into());
    }
    let mut session = ctx.session().await?;
    let (pid, socket) = Box::pin(apps::launch(&mut session, &launch, console)).await?;
    emit_pid(ctx, pid)?;
    if let Some(socket) = socket {
        tokio::select! {r=console_output(ctx,socket)=>r,_=tokio::signal::ctrl_c()=>Ok(())}
    } else {
        Ok(())
    }
}

async fn lookup(
    ctx: &Context<'_>,
    kind: Kind,
    bundles: &[String],
    sizes: bool,
    placeholders: bool,
) -> Result<()> {
    let ids: Vec<_> = bundles.iter().map(String::as_str).collect();
    let apps = Box::pin(apps::query(
        &mut ctx.session().await?,
        kind.name(),
        &ids,
        sizes,
        placeholders,
    ))
    .await?;
    if ids.len() == 1 {
        let app = apps
            .first()
            .ok_or_else(|| DeviceError::protocol("App not found"))?;
        return ctx.emit(app, || describe(app));
    }
    ctx.emit(&apps, || {
        apps.iter().map(describe).collect::<Vec<_>>().join("\n")
    })
}
async fn running(ctx: &Context<'_>) -> Result<()> {
    let processes = Box::pin(apps::running(&mut ctx.session().await?)).await?;
    ctx.emit(&processes, || {
        processes
            .iter()
            .map(|p| format!("{}  {}", p.pid, p.name))
            .collect::<Vec<_>>()
            .join("\n")
    })
}

fn matching(processes: &[apps::Process], name: &str) -> Result<Vec<u32>> {
    let ids: Vec<_> = processes
        .iter()
        .filter(|p| p.name == name)
        .map(|p| p.pid)
        .collect();
    if ids.is_empty() {
        return Err(DeviceError::invalid("No process has this exact name"));
    }
    Ok(ids)
}
async fn terminate_name(ctx: &Context<'_>, name: &str) -> Result<()> {
    let mut session = ctx.session().await?;
    let processes = Box::pin(apps::running(&mut session)).await?;
    let ids = matching(&processes, name)?;
    for &pid in &ids {
        Box::pin(apps::signal(&mut session, pid, 15)).await?;
    }
    ctx.emit(&serde_json::json!({"signalled":ids}), || {
        format!("Sent SIGTERM to {ids:?}")
    })
}
async fn inventory(ctx: &Context<'_>, core: bool) -> Result<()> {
    let mut session = ctx.session().await?;
    let apps = if core {
        Box::pin(apps::list_core(&mut session)).await?
    } else {
        Box::pin(apps::list_instruments(&mut session)).await?
    };
    ctx.emit(&apps, || {
        apps.iter().map(describe).collect::<Vec<_>>().join("\n")
    })
}

async fn install(ctx: &Context<'_>, package: PathBuf, upgrade: bool) -> Result<()> {
    let mut bytes = super::files::progress(ctx);
    Box::pin(apps::install(
        &mut ctx.session().await?,
        &package,
        upgrade,
        |event| match event {
            Progress::Bytes(n) => bytes(n),
            Progress::Percent(n) => ctx.note(&format!("Installation {n}%")),
        },
    ))
    .await?;

    Ok(())
}

async fn record(ctx: &Context<'_>, bundle: &str) -> Result<()> {
    let record = Box::pin(apps::install_record(&mut ctx.session().await?, bundle)).await?;
    ctx.emit(&record, || {
        format!(
            "{}  {}  {}",
            record.database_uuid,
            record.sequence,
            record.path.as_deref().unwrap_or("-")
        )
    })
}
fn confirm_process_change(ctx: &Context<'_>, action: &Action) -> Result<()> {
    if matches!(
        action,
        Action::Terminate { .. }
            | Action::TerminateName { .. }
            | Action::Signal { .. }
            | Action::Launch {
                kill_existing: true,
                ..
            }
    ) {
        ctx.confirm(
            "Sending a signal or stopping matching processes can discard unsaved app data.",
        )?;
    }
    Ok(())
}
pub(crate) async fn run(ctx: &Context<'_>, command: Command) -> Result<()> {
    let upgrade = matches!(command.action, Action::Upgrade { .. });
    confirm_process_change(ctx, &command.action)?;
    match command.action {
        Action::List {
            kind,
            sizes,
            placeholders,
        } => return lookup(ctx, kind, &[], sizes, placeholders).await,
        Action::InstallRecord { bundle } => {
            return record(ctx, &bundle).await;
        }
        Action::Info { bundles } => return lookup(ctx, Kind::Any, &bundles, true, false).await,
        Action::Remove { bundle, core } => {
            ctx.confirm("Removing this app also deletes its local data.")?;
            if core {
                Box::pin(apps::remove_core(&mut ctx.session().await?, &bundle)).await?;
            } else {
                Box::pin(apps::remove(&mut ctx.session().await?, &bundle)).await?;
            }
        }
        Action::Install { package } | Action::Upgrade { package } => {
            install(ctx, package, upgrade).await?;
        }
        Action::OpenUrl { bundle, url } => {
            let pid = Box::pin(apps::open_url(&mut ctx.session().await?, &bundle, &url)).await?;
            return emit_pid(ctx, pid);
        }
        Action::Launch {
            bundle,
            environment,
            wait_for_debugger,
            kill_existing,
            console,
            args,
        } => {
            let launch = Launch {
                bundle,
                args,
                wait_for_debugger,
                kill_existing,
                ..Launch::default()
            };
            return Box::pin(start(ctx, launch, environment, console)).await;
        }
        Action::Terminate { pid } => {
            Box::pin(apps::signal(&mut ctx.session().await?, pid, 15)).await?;
        }
        Action::Signal { pid, number } => {
            Box::pin(apps::signal(&mut ctx.session().await?, pid, number)).await?;
        }
        Action::ListInstruments => return inventory(ctx, false).await,
        Action::ListCore => return inventory(ctx, true).await,
        Action::TerminateName { name } => return terminate_name(ctx, &name).await,
        Action::Wait { pid } => {
            let mut session = ctx.session().await?;
            tokio::select! {r=Box::pin(apps::wait(&mut session,pid))=>r?,_=tokio::signal::ctrl_c()=>return Ok(())}
        }

        Action::Running => return running(ctx).await,
        Action::Icon { bundle, output } => {
            let png = Box::pin(apps::icon(&mut ctx.session().await?, &bundle)).await?;
            save(&output, &png)?;
        }
    }
    ctx.emit(&serde_json::json!({"ok":true}), || "Done".into())
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    #[test]
    fn matches_all_and_only_exact_names() {
        let rows =
            [(1, "Demo"), (2, "demo"), (3, "Demo")].map(|(pid, name)| xdev_device::apps::Process {
                pid,
                name: name.into(),
                is_application: true,
            });
        assert!(super::matching(&rows, "Dem").is_err());
        assert_eq!(super::matching(&rows, "demo").unwrap(), [2]);
        assert_eq!(super::matching(&rows, "Demo").unwrap(), [1, 3]);
    }
    #[test]
    fn arguments() {
        for args in [
            "list --kind hidden --sizes --placeholders",
            "info id other",
            "info id",
            "install-record id",
            "install x.ipa",
            "upgrade x.ipa",
            "remove id",
            "remove id --core",
            "wait 123",
            "launch id --wait-for-debugger --kill-existing --env X=1 --console -- --arg",
            "open-url id demo://private",
            "signal 123 9",
            "terminate 123",
            "terminate-name Demo",
            "list-instruments",
            "list-core",
            "running",
            "icon id --output out.png",
        ] {
            let cli = crate::Cli::try_parse_from(
                ["dev", "app"].into_iter().chain(args.split_whitespace()),
            )
            .unwrap();
            assert!(!format!("{cli:?}").contains("private"));
        }
    }
}
