//! Print live logs and notifications.
use crate::context::Context;
use clap::{Args, Subcommand};
use std::{io::IsTerminal as _, path::PathBuf};
use xdev_device::{
    error::Result,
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
    Stream(Filter),
    Syslog {
        #[arg(long)]
        text: Option<String>,
        #[arg(long)]
        invert: bool,
    },
    Processes,
    Collect {
        #[arg(long)]
        output: PathBuf,
    },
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
    GetState {
        name: String,
    },
    SetState {
        name: String,
        #[arg(allow_negative_numbers = true)]
        state: i64,
    },
    Post {
        name: String,
    },
    Observe {
        name: String,
    },
    ObserveMany {
        #[arg(required = true)]
        names: Vec<String>,
    },
}
#[derive(Debug, Args)]
struct Filter {
    #[arg(long)]
    process: Option<String>,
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
            != (self.process.as_ref().is_none_or(|s| s == &e.process)
                && self.pid.is_none_or(|n| n == e.pid)
                && self.subsystem.as_ref().is_none_or(|s| s == &e.subsystem)
                && self
                    .level
                    .as_ref()
                    .is_none_or(|s| s.eq_ignore_ascii_case(e.level))
                && self.text.as_ref().is_none_or(|s| e.message.contains(s)))
    }
}
pub(crate) async fn run(ctx: &Context<'_>, command: Command) -> Result<()> {
    let mut session = ctx.session().await?;
    tokio::select! {
        _=tokio::signal::ctrl_c()=>Ok(()),
        result=Box::pin(dispatch(ctx,&mut session,command.action))=>result,
    }
}
async fn dispatch(ctx: &Context<'_>, session: &mut Session, action: Action) -> Result<()> {
    match action {
        Action::Processes => {
            let result = logs::processes(session).await?;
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
        Action::Stream(filter) => {
            let mut device = logs::start(session).await?;
            let color = std::io::stdout().is_terminal();
            for _ in 0..u64::MAX {
                if let Some(e) = logs::next(&mut device).await?
                    && filter.matches(&e)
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
        Notify::GetState { ref name } | Notify::SetState { ref name, .. } => {
            session.require_version(
                xdev_device::version::OsVersion::new(27, 2),
                "notification state",
            )?;
            let value = if let Notify::SetState { state, .. } = action {
                Some(state)
            } else {
                None
            };
            if value.is_some() {
                ctx.confirm("this changes notification state until disconnect")?;
            }
            let mut proxy = Box::pin(logs::RemoteProxy::open(session, false)).await?;
            let result = Box::pin(xdev_device::session::within(
                timeout,
                proxy.state(name, value),
            ))
            .await?;
            ctx.emit(&result, || result.to_string())?;
            if value.is_some() {
                ctx.note("Press Ctrl-C to release the state.")?;
                std::future::pending::<()>().await;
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
            "processes",
            "collect --output test.logarchive",
            "notify post a",
            "notify get-state a",
            "notify set-state a 1",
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
