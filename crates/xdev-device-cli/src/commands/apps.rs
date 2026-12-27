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
    List {
        #[arg(long, value_enum, default_value = "any")]
        kind: Kind,
        #[arg(long)]
        sizes: bool,
    },
    InstallRecord {
        bundle: String,
    },
    Info {
        bundle: String,
    },
    /// Install a signed IPA or .app folder.
    Install {
        package: PathBuf,
    },
    Upgrade {
        package: PathBuf,
    },
    Remove {
        bundle: String,
    },
    Launch {
        bundle: String,
        #[arg(long = "env", value_name = "NAME=VALUE")]
        environment: Vec<String>,
        #[arg(long)]
        wait_for_debugger: bool,
        #[arg(long)]
        kill_existing: bool,
        #[arg(long)]
        console: bool,
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Send SIGTERM to a process.
    Terminate {
        pid: u32,
    },
    Signal {
        pid: u32,
        number: u32,
    },
    Running,
    /// Deliver a URL to the app without a restart.
    OpenUrl {
        bundle: String,
        #[arg(allow_hyphen_values = true)]
        url: String,
    },
    /// Save an app icon as a PNG.
    Icon {
        bundle: String,
        #[arg(long)]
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

async fn lookup(ctx: &Context<'_>, kind: Kind, bundle: Option<&str>, sizes: bool) -> Result<()> {
    let apps = Box::pin(apps::list(
        &mut ctx.session().await?,
        kind.name(),
        bundle,
        sizes,
    ))
    .await?;
    if bundle.is_some() {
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

pub(crate) async fn run(ctx: &Context<'_>, command: Command) -> Result<()> {
    let upgrade = matches!(command.action, Action::Upgrade { .. });
    match command.action {
        Action::List { kind, sizes } => return lookup(ctx, kind, None, sizes).await,
        Action::InstallRecord { bundle } => {
            let record = Box::pin(apps::install_record(&mut ctx.session().await?, &bundle)).await?;
            return ctx.emit(&record, || {
                format!(
                    "{}  {}  {}",
                    record.database_uuid,
                    record.sequence,
                    record.path.as_deref().unwrap_or("-")
                )
            });
        }
        Action::Info { bundle } => return lookup(ctx, Kind::Any, Some(&bundle), true).await,
        Action::Remove { bundle } => {
            ctx.confirm("Removing this app also deletes its local data.")?;
            Box::pin(apps::remove(&mut ctx.session().await?, &bundle)).await?;
        }
        Action::Install { package } | Action::Upgrade { package } => {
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
        Action::Running => {
            return running(ctx).await;
        }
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
    fn arguments() {
        for args in [
            "list --kind hidden --sizes",
            "info id",
            "install-record id",
            "install x.ipa",
            "upgrade x.ipa",
            "remove id",
            "launch id --wait-for-debugger --kill-existing --env X=1 --console -- --arg",
            "open-url id demo://private",
            "signal 123 9",
            "terminate 123",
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
