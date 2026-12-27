//! Print live logs and notifications.
use crate::context::Context;
use clap::{Args, Subcommand};
use std::{io::IsTerminal as _, path::PathBuf};
use xdev_device::{
    error::{DeviceError, Result},
    logs::{self, Entry},
    session::Session,
};

#[derive(Debug, Args)]
pub(crate) struct Command {
    #[command(subcommand)]
    action: Action,
}
#[derive(Debug, Subcommand)]
enum Action {
    /// Stream unified logs, activities and legacy trace messages
    Stream(Filter),
    /// Stream kernel sandbox violation reports
    Sandbox,
    /// Stream Instruments log templates and signpost metadata
    Oslog,
    /// Stream Instruments application and memory state changes
    Notifications,
    /// Stream the legacy text log
    Syslog {
        #[arg(long)]
        text: Option<String>,
        #[arg(long)]
        invert: bool,
    },
    /// List processes known to the logging service
    Processes,
    /// Save a log archive to a new directory
    Collect {
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Read, post or watch system notifications
    Notify {
        #[arg(long, global = true)]
        insecure: bool,
        #[arg(long, global = true)]
        tunnel: bool,
        #[command(subcommand)]
        action: Notify,
    },
}
#[derive(Debug, Subcommand)]
enum Notify {
    /// Read the current notification state
    GetState { name: String },
    /// Hold a numeric state until disconnect (requires --yes)
    SetState {
        name: String,
        #[arg(allow_negative_numbers = true)]
        state: i128,
    },
    /// Post one notification
    Post { name: String },
    /// Watch a notification until Ctrl-C
    Observe { name: String },
    /// Observe the built-in names and optionally add one notification name per line
    ObserveAll {
        #[arg(long)]
        names_file: Option<PathBuf>,
    },
    /// Watch several notifications until Ctrl-C
    ObserveMany {
        #[arg(required = true)]
        names: Vec<String>,
    },
}
#[derive(Debug, Args)]
struct Filter {
    #[arg(long)]
    /// Match an executable name. Quote * to match any sequence
    process: Option<String>,
    /// Match the app directory name without .app, including * wildcards
    #[arg(long)]
    app: Option<String>,
    #[arg(long)]
    category: Option<String>,
    #[arg(long)]
    pid: Option<u32>,
    #[arg(long)]
    subsystem: Option<String>,
    #[arg(long)]
    level: Option<String>,
    #[arg(long)]
    text: Option<String>,
    #[arg(long)]
    invert: bool,
}
impl Filter {
    fn matches(&self, e: &Entry) -> bool {
        self.invert
            != (self
                .process
                .as_ref()
                .is_none_or(|s| logs::matches_name(s, &e.process))
                && self
                    .app
                    .as_ref()
                    .is_none_or(|s| e.app.as_ref().is_some_and(|app| logs::matches_name(s, app)))
                && self
                    .category
                    .as_ref()
                    .is_none_or(|s| logs::matches_name(s, &e.category))
                && self.pid.is_none_or(|n| n == e.pid)
                && self
                    .subsystem
                    .as_ref()
                    .is_none_or(|s| logs::matches_name(s, &e.subsystem))
                && self
                    .level
                    .as_ref()
                    .is_none_or(|s| s.eq_ignore_ascii_case(e.level))
                && self.text.as_ref().is_none_or(|s| e.message.contains(s)))
    }
}
pub(crate) async fn run(ctx: &Context<'_>, command: Command) -> Result<()> {
    if matches!(
        command.action,
        Action::Notify {
            action: Notify::SetState { .. },
            ..
        }
    ) {
        ctx.confirm("Change notification state until disconnect.")?;
    }
    let mut session = ctx.session().await?;
    let source = match command.action {
        Action::Notifications => Some(logs::Source::State),
        Action::Oslog => Some(logs::Source::Activity),
        _ => None,
    };
    if let Some(source) = source {
        let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
            .map_err(|_| DeviceError::protocol("could not listen for Ctrl-C"))?;
        let wait = async {
            signal
                .recv()
                .await
                .ok_or_else(|| DeviceError::protocol("interrupt listener closed"))
        };
        return Box::pin(logs::events(
            &mut session,
            source,
            |v| ctx.emit(v, || v.to_string()),
            wait,
        ))
        .await;
    }
    tokio::select! {
        _=tokio::signal::ctrl_c()=>Ok(()),
        result=Box::pin(dispatch(ctx,&mut session,command.action))=>result,
    }
}
async fn dispatch(ctx: &Context<'_>, session: &mut Session, action: Action) -> Result<()> {
    match action {
        Action::Notifications | Action::Oslog => {
            Err(DeviceError::invalid("use the Instruments stream"))
        }
        Action::Processes => {
            let result = super::list_rows(logs::processes(session).await?)?;
            ctx.emit(&result, || format!("{result:#}"))
        }
        Action::Collect { output } => {
            logs::collect(session, &output).await?;
            ctx.emit(&true, || "Saved log archive.".into())
        }
        Action::Notify {
            action,
            insecure,
            tunnel,
        } => Box::pin(notify(ctx, session, action, insecure, tunnel)).await,
        Action::Syslog { text, invert } => {
            let mut device = session.raw_service("com.apple.syslog_relay").await?;
            let mut stream = logs::Syslog::default();
            for _ in 0..u64::MAX {
                if let Some(line) = stream.read(&mut device).await?
                    && invert != text.as_ref().is_none_or(|s| line.contains(s))
                {
                    ctx.emit(&line, || line.clone())?;
                }
            }
            Ok(())
        }
        Action::Stream(_) | Action::Sandbox => {
            let mut device = logs::start(session).await?;
            let color = std::io::stdout().is_terminal();
            for _ in 0..u64::MAX {
                if let Some(e) = logs::next(&mut device).await?
                    && match &action {
                        Action::Stream(filter) => filter.matches(&e),
                        _ => {
                            e.subsystem == "com.apple.sandbox.reporting"
                                && e.category == "violation"
                        }
                    }
                {
                    ctx.emit(&e, || render(&e, color))?;
                }
            }
            Ok(())
        }
    }
}
async fn notify(
    ctx: &Context<'_>,
    session: &mut Session,
    action: Notify,
    insecure: bool,
    tunnel: bool,
) -> Result<()> {
    let timeout = session.timeout();
    let post = matches!(action, Notify::Post { .. });
    let names = match action {
        Notify::Post { name } | Notify::Observe { name } => vec![name],
        Notify::ObserveMany { names } => names,
        Notify::ObserveAll { names_file } => {
            Box::pin(logs::known_names(names_file.as_deref())).await?
        }
        Notify::GetState { ref name } | Notify::SetState { ref name, .. } => {
            session.require_version(
                xdev_device::version::OsVersion::new(27, 2),
                "notification state",
            )?;
            if insecure {
                return Err(DeviceError::invalid(
                    "notification state requires the secure tunnel proxy",
                ));
            }
            let value = if let Notify::SetState { state, .. } = action {
                Some(state)
            } else {
                None
            };
            let mut proxy = Box::pin(logs::RemoteProxy::open(session, false)).await?;
            let result = Box::pin(xdev_device::session::within(
                timeout,
                proxy.state(name, value),
            ))
            .await?;
            ctx.emit(&result, || result.to_string())?;
            if value.is_some() {
                ctx.note("Press Ctrl-C to release the state.")?;
                for _ in 0..u64::MAX {
                    Box::pin(proxy.receive()).await?;
                }
            }
            return Ok(());
        }
    };
    if tunnel {
        let mut proxy = Box::pin(logs::RemoteProxy::open(session, insecure)).await?;
        for name in names {
            xdev_device::session::within(timeout, proxy.subscribe(&name, post)).await?;
        }
        if post {
            return ctx.emit(&true, || "Posted notification.".into());
        }
        for _ in 0..u64::MAX {
            let event = proxy.receive().await?;
            ctx.emit(&event, || event.to_string())?;
        }
    } else {
        let mut d = logs::notify(session, insecure, &names, post).await?;
        if post {
            return ctx.emit(&true, || "Posted notification.".into());
        }
        for _ in 0..u64::MAX {
            let event = logs::event(&mut d).await?;
            ctx.emit(&event, || event.to_string())?;
        }
    }
    Ok(())
}
fn render(e: &Entry, color: bool) -> String {
    let level = if color {
        let code = if matches!(e.level, "error" | "fault") {
            31
        } else {
            36
        };
        format!("\x1b[{code}m{}\x1b[0m", e.level)
    } else {
        e.level.to_owned()
    };
    format!(
        "{} {}[{}] {level} [{}:{}] {}",
        e.time, e.process, e.pid, e.subsystem, e.category, e.message
    )
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;
    #[test]
    fn actions_parse() {
        for example in [
            "stream --pid 7 --process App --subsystem test --level error --text failure --invert",
            "syslog --text test",
            "sandbox",
            "notifications",
            "oslog",
            "notify observe-all",
            "notify observe-all --names-file names.txt",
            "stream --app My* --category C*",
            "notify set-state a -1",
            "processes",
            "collect --output test.logarchive",
            "notify post a",
            "notify get-state a",
            "notify set-state a 1",
            "notify set-state a 18446744073709551615",
            "notify --tunnel observe b",
            "notify observe a --insecure",
            "notify observe-many a b",
        ] {
            let args = ["xdev-device", "log"]
                .into_iter()
                .chain(example.split_whitespace());
            crate::Cli::try_parse_from(args).unwrap();
        }
    }
}
