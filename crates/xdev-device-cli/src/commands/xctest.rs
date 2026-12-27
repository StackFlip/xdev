//! Run installed test bundles or `WebDriverAgent`.
use super::debugger::write_new;
use crate::context::Context;
use clap::{Args, Subcommand, ValueEnum};
use idevice::wda::WdaPorts;
use serde_json::json;
use std::path::PathBuf;
use std::time::Duration;
use xdev_device::error::{DeviceError, ErrorCode, Result};
use xdev_device::xctest::{self, Event, Kind, Plan, wda};

#[derive(Debug, Args)]
pub(crate) struct Command {
    #[command(subcommand)]
    action: Action,
}
#[derive(Debug, Subcommand)]
enum Action {
    /// Run a signed test bundle already installed on the device
    Run(Box<Run>),
    /// Launch or check an installed `WebDriverAgent`
    Wda {
        /// Device HTTP port
        #[arg(long,global=true,default_value_t=8100,value_parser=clap::value_parser!(u16).range(1..))]
        http_port: u16,
        /// App bundle ID for actions that create a WebDriver session
        #[arg(long, global = true)]
        bundle: Option<String>,
        #[command(subcommand)]
        action: Agent,
    },
}
#[derive(Debug, Clone, Copy, ValueEnum)]
enum Mode {
    Ui,
    Hosted,
    Logic,
}

#[derive(Args)]
struct Run {
    runner: String,
    #[arg(long)]
    target: Option<String>,
    #[arg(long)]
    kind: Option<Mode>,
    /// Name of the installed `PlugIns` test bundle without its extension
    #[arg(long)]
    module: Option<String>,
    #[arg(long)]
    xctestrun: Option<PathBuf>,
    #[arg(long, requires = "xctestrun")]
    configuration: Option<String>,
    #[arg(long, alias = "only-testing")]
    only: Vec<String>,
    #[arg(long, alias = "skip-testing")]
    skip: Vec<String>,
    #[arg(long, value_name = "KEY=VALUE")]
    env: Vec<String>,
    #[arg(long, allow_hyphen_values = true)]
    arg: Vec<String>,
    #[arg(long, value_name = "KEY=VALUE")]
    target_env: Vec<String>,
    #[arg(long, allow_hyphen_values = true)]
    target_arg: Vec<String>,
    /// Seconds per attempt
    #[arg(long,value_parser=clap::value_parser!(u64).range(1..=86400))]
    time_limit: Option<u64>,
    /// Repeat the entire selected plan
    #[arg(long,value_parser=clap::value_parser!(u32).range(1..=100))]
    attempts: Option<u32>,
    /// New `JUnit` XML result file
    #[arg(long)]
    junit: Option<PathBuf>,
    /// Directory for numbered attachments and screenshots
    #[arg(long, default_value = "xctest-results")]
    output: PathBuf,
}

impl std::fmt::Debug for Run {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Run")
    }
}

#[derive(Subcommand)]
enum Agent {
    /// Start a signed runner and wait until Ctrl-C
    Launch {
        runner: String,
        #[arg(long,default_value_t=9100,value_parser=clap::value_parser!(u16).range(1..))]
        mjpeg_port: u16,
    },
    Status,
    Screenshot {
        #[arg(long)]
        output: PathBuf,
    },
    Source {
        #[arg(long)]
        output: PathBuf,
    },
    /// Click the element with this accessibility identifier
    Tap {
        element: String,
    },
    Press {
        button: String,
    },
    ListItems,
    /// Request the standard WDA unlock action. Complete passcode prompts on the device.
    Unlock,
    /// List up to 100 element names and the total match count
    Find {
        query: String,
        #[arg(long,default_value="id",value_parser=["id","predicate","chain","xpath"])]
        by: String,
    },
    Type {
        text: String,
    },
    Swipe {
        x: i64,
        y: i64,
        end_x: i64,
        end_y: i64,
    },
    WindowSize,
}
impl std::fmt::Debug for Agent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WebDriverAgent")
    }
}

fn merge(env: &mut plist::Dictionary, pairs: &[String]) -> Result<()> {
    for pair in pairs {
        let (name, value) = pair
            .split_once('=')
            .filter(|(name, _)| !name.is_empty())
            .ok_or_else(|| DeviceError::invalid("use KEY=VALUE for environment variables"))?;
        env.insert(name.into(), value.into());
    }
    Ok(())
}

fn plan(opts: &Run) -> Result<Plan> {
    let mut p = if let Some(path) = &opts.xctestrun {
        Plan::read(
            path,
            &opts.runner,
            opts.configuration.as_deref(),
            opts.module.as_deref(),
        )?
    } else {
        Plan {
            runner: opts.runner.clone(),
            ..Plan::default()
        }
    };
    if let Some(mode) = opts.kind {
        p.kind = match mode {
            Mode::Ui => Kind::Ui,
            Mode::Hosted => Kind::Hosted,
            Mode::Logic => Kind::Logic,
        };
    }
    if opts.module.is_some() {
        p.module.clone_from(&opts.module);
    }
    if opts.target.is_some() {
        p.target.clone_from(&opts.target);
    }
    if !opts.only.is_empty() {
        p.only.clone_from(&opts.only);
    }
    p.skip.extend_from_slice(&opts.skip);
    merge(&mut p.env, &opts.env)?;
    merge(&mut p.target_env, &opts.target_env)?;
    p.args.extend_from_slice(&opts.arg);
    p.target_args.extend_from_slice(&opts.target_arg);
    p.attempts = opts.attempts.or(p.attempts);
    p.time_limit = opts.time_limit.or(p.time_limit);
    if !(1..=100).contains(&p.attempts.unwrap_or(1))
        || !(1..=86400).contains(&p.time_limit.unwrap_or(600))
    {
        return Err(DeviceError::invalid(
            "use 1 to 100 attempts and 1 to 86400 seconds per attempt",
        ));
    }
    Ok(p)
}

fn emit(ctx: &Context<'_>, event: &Event<'_>) -> Result<()> {
    ctx.emit(event, || match event {
        Event::Started { name } => format!("running {name}"),
        Event::Finished { case } => format!("{:?} {} ({} s)", case.status, case.name, case.seconds),
        Event::Issue { name, message } => format!("{name} failed with {message}"),
        Event::Console { text } => text.clone(),
        Event::Attachment { .. } => "attachment".into(),
    })
}
async fn cancel() -> Result<()> {
    tokio::signal::ctrl_c()
        .await
        .map_err(|_| DeviceError::new(ErrorCode::LocalIo, "could not listen for Ctrl-C"))
}
async fn tests(ctx: &Context<'_>, opts: &Run) -> Result<()> {
    let p = plan(opts)?;
    let mut session = ctx.session().await?;
    let mut passed = true;
    let mut xml = String::from("<testsuites>\n");
    let mut count = 0u32;
    let mut total = 0usize;
    for attempt in 1..=p.attempts.unwrap_or(1) {
        ctx.emit(&json!({"event":"attempt","attempt":attempt}), || {
            format!("attempt {attempt}")
        })?;
        let sink = |event: Event<'_>| {
            if let Event::Attachment { extension, data } = event {
                count = count.saturating_add(1);
                total = total.saturating_add(data.len());
                if count > 4096 || total > 512 * 1024 * 1024 {
                    return Err(DeviceError::protocol("test attachments exceed the limit"));
                }
                super::debugger::check_destination(&opts.output)?;
                std::fs::create_dir_all(&opts.output)
                    .map_err(|e| DeviceError::local_io(&opts.output, &e))?;
                let path = opts.output.join(format!("attachment-{count}.{extension}"));
                write_new(&path, data)?;
                ctx.emit(&json!({"event":"attachment","path":path}), || {
                    format!("saved {}", path.display())
                })
            } else {
                emit(ctx, &event)
            }
        };
        let limit = Duration::from_secs(p.time_limit.unwrap_or(600));
        let report = match Box::pin(xctest::run(&mut session, &p, limit, sink, cancel())).await {
            Ok(Some(report)) => report,
            result => {
                if let Some(path) = &opts.junit {
                    xml.push_str(r#"<testsuite name="XCTest" tests="1" errors="1"><testcase name="runner"><error message="test run interrupted"/></testcase></testsuite></testsuites>"#);
                    write_new(path, xml.as_bytes())?;
                }
                return result.map(|_| ());
            }
        };
        passed &= report.passed();
        if opts.junit.is_some() {
            xml.push_str(&report.junit());
            if xml.len() > 64 * 1024 * 1024 {
                return Err(DeviceError::protocol("JUnit report exceeds 64 MiB"));
            }
        }
        ctx.emit(
            &json!({"event":"summary","tests":report.cases.len(),"passed":report.passed()}),
            || format!("{} tests, passed = {}", report.cases.len(), report.passed()),
        )?;
    }
    if let Some(path) = &opts.junit {
        xml.push_str("</testsuites>\n");
        write_new(path, xml.as_bytes())?;
    }
    if passed {
        Ok(())
    } else {
        Err(DeviceError::new(
            ErrorCode::Rejected,
            "tests failed or no tests ran",
        ))
    }
}

async fn launch(ctx: &Context<'_>, runner: String, ports: WdaPorts) -> Result<()> {
    if ports.http == ports.mjpeg {
        return Err(DeviceError::invalid("choose distinct HTTP and MJPEG ports"));
    }
    let mut session = ctx.session().await?;
    let provider = session
        .provider()
        .cloned()
        .ok_or_else(|| DeviceError::invalid("WebDriverAgent needs usbmuxd"))?;
    let mut plan = Plan {
        runner,
        ..Plan::default()
    };
    plan.env
        .insert("USE_PORT".into(), ports.http.to_string().into());
    plan.env
        .insert("MJPEG_SERVER_PORT".into(), ports.mjpeg.to_string().into());
    let ready = |http, mjpeg| {
        ctx.emit(
            &json!({"event":"ready","http_port":http,"mjpeg_port":mjpeg}),
            || format!("WebDriverAgent on 127.0.0.1:{http}, MJPEG on 127.0.0.1:{mjpeg}"),
        )
    };
    let stop = async {
        tokio::select! {r=cancel()=>r,r=wda::serve(provider,ports,ready)=>r}
    };
    let result = Box::pin(xctest::run(
        &mut session,
        &plan,
        Duration::from_hours(24),
        |e| emit(ctx, &e),
        stop,
    ))
    .await?;
    if result.is_some() {
        return Err(DeviceError::new(
            ErrorCode::Rejected,
            "WebDriverAgent stopped",
        ));
    }
    Ok(())
}

async fn agent(ctx: &Context<'_>, http: u16, cmd: Agent, bundle: Option<&str>) -> Result<()> {
    let mut path = None;
    let action = match cmd {
        Agent::Launch { runner, mjpeg_port } => {
            if bundle.is_some() {
                return Err(DeviceError::invalid(
                    "pass the installed runner ID as the launch argument",
                ));
            }
            return Box::pin(launch(
                ctx,
                runner,
                WdaPorts {
                    http,
                    mjpeg: mjpeg_port,
                },
            ))
            .await;
        }
        Agent::Source { output } => {
            path = Some(output);
            wda::Action::Source
        }
        Agent::Screenshot { output } => {
            path = Some(output);
            wda::Action::Screenshot
        }
        Agent::Status => wda::Action::Status,
        Agent::Tap { ref element } => wda::Action::Tap(element),
        Agent::Press { ref button } => wda::Action::Press(button),
        Agent::Type { ref text } => wda::Action::Type(text),
        Agent::Unlock => wda::Action::Unlock,
        Agent::Find { ref query, ref by } => wda::Action::Find {
            query,
            strategy: match by.as_str() {
                "chain" => "class chain",
                "predicate" => "predicate string",
                "xpath" => "xpath",
                _ => "accessibility id",
            },
        },
        Agent::ListItems => wda::Action::ListItems,
        Agent::Swipe { x, y, end_x, end_y } => wda::Action::Swipe([x, y, end_x, end_y]),
        Agent::WindowSize => wda::Action::WindowSize,
    };
    let session = ctx.session().await?;
    match Box::pin(wda::check(&session, http, action, bundle)).await? {
        wda::Response::Json(v) => ctx.emit(&v, || v.to_string()),
        wda::Response::File(bytes) => {
            let path = path.ok_or_else(|| DeviceError::invalid("provide --output"))?;
            write_new(&path, &bytes)?;
            ctx.emit(&json!({"output":path}), || {
                format!("saved {}", path.display())
            })
        }
    }
}

pub(crate) async fn run(ctx: &Context<'_>, command: Command) -> Result<()> {
    match command.action {
        Action::Run(opts) => Box::pin(tests(ctx, &opts)).await,
        Action::Wda {
            http_port,
            action,
            bundle,
        } => Box::pin(agent(ctx, http_port, action, bundle.as_deref())).await,
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;
    #[test]
    fn arguments() {
        for cmd in [
            "run runner --target app --only A/b --skip B/c --arg -v --env A=B --attempts 2 --junit result.xml",
            "run runner --kind hosted --xctestrun plan --configuration Debug",
            "wda launch runner --http-port 8101 --mjpeg-port 9101",
            "wda status",
            "wda unlock",
            "wda find login --bundle org.example --by id",
            "wda screenshot --output image.png",
            "wda source --output source.xml",
            "wda tap item",
            "wda press home",
            "wda list-items",
            "wda type hello",
            "wda swipe 1 2 3 4",
            "wda window-size",
        ] {
            crate::Cli::try_parse_from(["dev", "test"].into_iter().chain(cmd.split_whitespace()))
                .unwrap();
        }
        for cmd in [
            "run runner --attempts 0",
            "wda screenshot",
            "wda launch runner --http-port 0",
            "wda find x --by unknown",
        ] {
            assert!(
                crate::Cli::try_parse_from(
                    ["dev", "test"].into_iter().chain(cmd.split_whitespace())
                )
                .is_err()
            );
        }
    }
}
