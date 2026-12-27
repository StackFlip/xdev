//! Foreground accessibility inspection.
use super::profiling::{Live, interrupt, show};
use crate::context::Context;
use clap::{Args, Subcommand, ValueEnum};
use xdev_device::{
    accessibility::{Inspector, Preference, Request, preference},
    error::{DeviceError, Result},
    profiling::public_data,
};
#[derive(Args)]
pub(crate) struct Command {
    #[command(subcommand)]
    action: Action,
}
impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Accessibility")
    }
}
#[derive(Subcommand)]
enum Action {
    /// Read `AssistiveTouch` or set it to true or false.
    AssistiveTouch { enabled: Option<bool> },
    /// Turn automatic answering of incoming calls on or off.
    AutoAnswer {
        #[arg(action=clap::ArgAction::Set)]
        enabled: bool,
    },
    /// Show supported accessibility features
    Capabilities,
    /// List or run accessibility audits
    #[command(subcommand)]
    Audit(Audit),
    /// Inspect or change accessibility settings
    #[command(subcommand)]
    Settings(Settings),
    /// Move the inspector focus and read optional attributes.
    Elements {
        #[arg(value_enum, default_value = "next")]
        direction: Direction,
        #[arg(long)]
        attribute: Vec<String>,
        #[command(flatten)]
        live: Live,
    },
    /// Watch accessibility events until Ctrl-C
    Notifications(Live),
}
#[derive(Clone, Copy, ValueEnum)]
enum Direction {
    Previous = 3,
    Next,
    First,
    Last,
}
#[derive(Subcommand)]
enum Audit {
    /// List supported audits
    List,
    /// Run the selected audits
    Run {
        #[arg(required = true)]
        types: Vec<String>,
    },
}
#[derive(Subcommand)]
enum Settings {
    /// List accessibility settings
    List,
    /// Read one accessibility setting
    Get { name: String },
    /// Set a boolean or numeric value
    Set { name: String, value: String },
    /// Restore default settings (requires --yes)
    Reset,
}
pub(crate) async fn run(ctx: &Context<'_>, command: Command) -> Result<()> {
    let list = matches!(
        command.action,
        Action::Audit(Audit::List) | Action::Settings(Settings::List)
    );
    let request = match command.action {
        Action::AssistiveTouch { enabled } => {
            return paired(ctx, Preference::AssistiveTouch(enabled)).await;
        }
        Action::AutoAnswer { enabled } => {
            if enabled {
                ctx.confirm("Automatically answer incoming calls on this device.")?;
            }
            return paired(ctx, Preference::AutoAnswer(enabled)).await;
        }
        Action::Capabilities => Request::Capabilities,
        Action::Audit(Audit::List) => Request::Types,
        Action::Audit(Audit::Run { types }) => Request::Audit(types),
        Action::Settings(Settings::List) => Request::Settings,
        Action::Settings(Settings::Get { name }) => Request::Get(name),
        Action::Settings(Settings::Reset) => {
            ctx.confirm("Restore all accessibility settings to their defaults.")?;
            Request::Reset
        }
        Action::Settings(Settings::Set { name, value }) => {
            let v = serde_json::from_str::<serde_json::Value>(&value)
                .map_err(|_| DeviceError::invalid("Use true, false or a number."))?;
            if !v.is_boolean() && !v.is_number() {
                return Err(DeviceError::invalid("Use true, false or a number."));
            }
            Request::Set(
                name,
                plist::to_value(&v).map_err(|_| DeviceError::invalid("Invalid setting."))?,
            )
        }
        Action::Elements {
            direction,
            attribute,
            live,
        } => return events(ctx, live, Some((direction, attribute))).await,
        Action::Notifications(live) => return events(ctx, live, None).await,
    };
    let mut session = ctx.session().await?;
    let mut inspector = Inspector::connect(&mut session).await?;
    let value =
        tokio::select! {()=interrupt()=>return Ok(()),result=inspector.request(request)=>result?};
    let data = public_data(&value);
    if list {
        return show(ctx, &super::list_rows(data)?);
    }
    show(ctx, &data)
}
async fn paired(ctx: &Context<'_>, setting: Preference) -> Result<()> {
    let mut session = ctx.session().await?;
    let enabled = preference(&mut session, setting).await?;
    if matches!(setting, Preference::AssistiveTouch(None)) {
        show(ctx, &serde_json::json!({"enabled":enabled}))
    } else {
        show(
            ctx,
            &serde_json::json!({"requested":enabled,"acknowledged":true}),
        )
    }
}
async fn events(
    ctx: &Context<'_>,
    live: Live,
    focus: Option<(Direction, Vec<String>)>,
) -> Result<()> {
    let mut session = ctx.session().await?;
    let mut inspector = Inspector::connect(&mut session).await?;
    let work = async {
        inspector.monitor(true).await?;
        let mut first = None;
        for n in 0..live
            .count
            .unwrap_or_else(|| if focus.is_some() { 1024 } else { u32::MAX })
        {
            if n > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(live.interval.into())).await;
            }
            let action = if let Some((direction, attrs)) = &focus {
                let dir = match direction {
                    Direction::First if n > 0 => Direction::Next,
                    Direction::Last if n > 0 => Direction::Previous,
                    _ => *direction,
                };
                Request::Move(dir as u8, attrs.clone())
            } else {
                Request::Notification
            };
            let value = inspector.request(action).await?;
            if let Some(identity) = inspector.focus_identity() {
                if first.as_ref() == Some(identity) {
                    break;
                }
                if n == 0 {
                    first = Some(identity.clone());
                }
            }
            show(ctx, &public_data(&value))?;
        }
        Ok(())
    };
    let result = tokio::select! {()=interrupt()=>Ok(()),r=work=>r};
    let stop = inspector.monitor(false).await;
    result.and(stop)
}
#[cfg(test)]
mod tests {
    use clap::Parser;
    #[test]
    fn arguments() {
        for action in [
            "assistive-touch",
            "assistive-touch true",
            "auto-answer false",
            "audit list",
            "audit run contrast",
            "capabilities",
            "settings list",
            "settings get key",
            "settings set key true",
            "settings reset",
            "elements first --attribute AXLabel --count 2",
            "notifications --interval-ms 50",
        ] {
            crate::Cli::try_parse_from(
                ["xdev-device", "accessibility"]
                    .into_iter()
                    .chain(action.split_whitespace()),
            )
            .unwrap();
        }
    }
}
