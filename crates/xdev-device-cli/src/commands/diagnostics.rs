//! Read settings and diagnostic reports.
use crate::context::Context;
use clap::{Args, Subcommand};
use serde_json::{Value, json};
use std::time::Duration;
use xdev_device::{
    diagnostics as api,
    error::{DeviceError, ErrorCode, Result},
    session::Session,
};

#[derive(Args)]
pub(crate) struct Command {
    #[arg(long, global = true)]
    show_identifiers: bool,
    #[command(subcommand)]
    action: Action,
}
impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Info")
    }
}
#[derive(Subcommand)]
enum Action {
    /// Check discovery, pairing, Developer Mode, images and tunnel availability
    Doctor,
    /// Save a private gzip-compressed CPIO bundle on devices with legacy file relay
    Bundle {
        #[arg(required=true,value_parser=["CrashReporter","MobileAsset","MobileInstallation","Network","NANDDebugInfo"])]
        sources: Vec<String>,
        #[arg(long)]
        output: std::path::PathBuf,
    },
    /// Estimate clock offset and round-trip time in microseconds (tunnel)
    Clock {
        #[arg(long,default_value_t=8,value_parser=clap::value_parser!(u8).range(1..=64))]
        samples: u8,
    },
    /// Stream device motion state until Ctrl-C
    MonitorMotionState,
    /// Report hinge changes of one degree, sampled every 100 ms
    MonitorHingeAngle,
    /// Report orientation changes of one degree, sampled every 100 ms
    MonitorSpatialOrientation,
    Device {
        #[arg(long)]
        domain: Option<String>,
        #[arg(long)]
        key: Option<String>,
    },
    Get {
        key: String,
        #[arg(long)]
        domain: Option<String>,
    },
    Set {
        key: String,
        value: String,
        #[arg(long)]
        domain: Option<String>,
    },
    Remove {
        key: String,
        #[arg(long)]
        domain: Option<String>,
    },
    Battery {
        #[arg(long)]
        monitor: bool,
        /// Seconds between battery queries while monitoring
        #[arg(long,default_value="5",value_parser=clap::value_parser!(u64).range(1..=3600))]
        interval: u64,
    },
    Storage,
    CoreDevice,
    MotionCapabilities,
    AuthListingIdentifiers,
    Wifi,
    #[command(name = "core-mobilegestalt")]
    CoreGestalt {
        #[arg(required = true)]
        keys: Vec<String>,
    },
    Report,
    #[command(name = "ioregistry")]
    IoRegistry {
        #[arg(long)]
        plane: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        class: Option<String>,
    },
    /// Deprecated on iOS 17.4 and newer
    #[command(name = "mobilegestalt")]
    MobileGestalt {
        #[arg(required = true)]
        keys: Vec<String>,
    },
    Services {
        #[arg(long)]
        tunnel: bool,
    },
    Name {
        value: Option<String>,
    },
    Language {
        value: Option<String>,
    },
    Locale {
        value: Option<String>,
    },
    Date,
    DeveloperMode,
    LockState,
    Restart,
    Shutdown,
    Sleep,
    /// Keep the device awake while a local program runs
    PowerAssertion {
        #[arg(required = true, trailing_var_arg = true)]
        program: Vec<String>,
    },
    Heartbeat,
    Companions,
    Forward {
        port: std::num::NonZeroU16,
        #[arg(long)]
        stop: bool,
    },
}
pub(crate) async fn run(ctx: &Context<'_>, command: Command) -> Result<()> {
    use Action as A;
    let show = command.show_identifiers;
    match &command.action {
        A::Restart => ctx.confirm("this restarts the device")?,
        A::Shutdown => ctx.confirm("this shuts down the device")?,
        A::Sleep => ctx.confirm("this puts the device to sleep")?,
        A::Set { .. }
        | A::Remove { .. }
        | A::Name { value: Some(_) }
        | A::Language { value: Some(_) }
        | A::Locale { value: Some(_) } => ctx.confirm("this changes a device setting")?,
        A::Forward { .. } => ctx.confirm("this changes watch port forwarding")?,
        _ => {}
    }
    if matches!(command.action, A::Doctor) {
        return Box::pin(doctor(ctx)).await;
    }
    let mut session = ctx.session().await?;
    let result = match command.action {
        A::Bundle { sources, output } => {
            let size = tokio::select! {_=tokio::signal::ctrl_c()=>return Ok(()),done=Box::pin(api::bundle(&mut session,&sources,&output))=>done?};
            json!({"bytes":size})
        }
        A::Clock { samples } => Box::pin(api::clock(&mut session, samples)).await?,
        A::MonitorMotionState | A::MonitorHingeAngle | A::MonitorSpatialOrientation => {
            let mode = match command.action {
                A::MonitorHingeAngle => api::Motion::Hinge,
                A::MonitorSpatialOrientation => api::Motion::Orientation,
                _ => api::Motion::State,
            };
            return tokio::select! {_=tokio::signal::ctrl_c()=>Ok(()),done=Box::pin(api::motion(&mut session,mode,|row|emit(ctx,row)))=>done};
        }
        A::Battery { monitor, interval } => {
            return tokio::select! {
                _=tokio::signal::ctrl_c()=>Ok(()),
                done=battery(ctx,&mut session,monitor,interval,show)=>done,
            };
        }
        A::Heartbeat => {
            return tokio::select! {
                _=tokio::signal::ctrl_c()=>Ok(()),
                done=heartbeat(ctx,&mut session)=>done,
            };
        }
        A::PowerAssertion { program } => return awake(ctx, &mut session, &program).await,
        A::Companions => api::companion(&mut session, None, show).await?,
        A::Forward { port, stop } => {
            api::companion(&mut session, Some((port.get(), !stop)), show).await?
        }
        A::Services { tunnel } => api::services(&mut session, tunnel).await?,
        action => Box::pin(read(&mut session, action, show)).await?,
    };
    emit(ctx, &result)
}
async fn doctor(ctx: &Context<'_>) -> Result<()> {
    let devices = xdev_device::session::list_devices(ctx.options()).await?;
    let checks = match ctx.session().await {
        Ok(mut session) => Box::pin(api::health(&mut session)).await,
        Err(e) => json!({"selection":e.code()}),
    };
    emit(
        ctx,
        &json!({"host":std::env::consts::OS,"devices":devices.len(),"checks":checks}),
    )
}
fn emit(ctx: &Context<'_>, value: &Value) -> Result<()> {
    ctx.emit(value, || format!("{value:#}"))
}
async fn read(session: &mut Session, action: Action, show: bool) -> Result<Value> {
    use Action as A;
    let international = Some("com.apple.international");
    let (key, domain, change) = match &action {
        A::Device { domain, key } => (key.as_deref(), domain.as_deref(), None),
        A::Get { key, domain } => (Some(key.as_str()), domain.as_deref(), None),
        A::Set { key, value, domain } => {
            let parsed = serde_json::from_str(value).unwrap_or_else(|_| json!(value));
            if parsed == Value::Null {
                return Err(DeviceError::invalid("use remove to delete a key"));
            }
            (Some(key.as_str()), domain.as_deref(), Some(parsed))
        }
        A::Remove { key, domain } => (Some(key.as_str()), domain.as_deref(), Some(Value::Null)),
        A::Name { value } => (Some("DeviceName"), None, value.clone().map(Value::String)),
        A::Language { value } => (
            Some("Language"),
            international,
            value.clone().map(Value::String),
        ),
        A::Locale { value } => (
            Some("Locale"),
            international,
            value.clone().map(Value::String),
        ),
        A::Date => (Some("TimeIntervalSince1970"), None, None),
        A::DeveloperMode => (
            Some("DeveloperModeStatus"),
            Some("com.apple.security.mac.amfi"),
            None,
        ),
        A::AuthListingIdentifiers => {
            return api::core(session, api::Feature::AuthListingIdentifiers, show).await;
        }
        A::LockState => return api::core(session, api::Feature::LockState, show).await,
        A::CoreDevice => return api::core(session, api::Feature::Device, show).await,
        A::MotionCapabilities => {
            return api::core(session, api::Feature::MotionCapabilities, show).await;
        }
        A::CoreGestalt { keys } => {
            return api::core(session, api::Feature::MobileGestalt(keys), show).await;
        }
        A::Wifi => return api::wifi(session, show).await,
        A::Storage => (None, Some("com.apple.disk_usage"), None),
        _ => return api::query(session, &request(action)?, show).await,
    };
    api::setting(session, key, domain, change, show).await
}
fn request(action: Action) -> Result<Value> {
    use Action as A;
    match action {
        A::IoRegistry { plane, name, class } => {
            let mut request = json!({"Request":"IORegistry"});
            for (key, value) in [
                ("CurrentPlane", plane),
                ("EntryName", name),
                ("EntryClass", class),
            ] {
                if let Some(v) = value {
                    request
                        .as_object_mut()
                        .ok_or_else(|| DeviceError::invalid("invalid IORegistry request"))?
                        .insert(key.into(), json!(v));
                }
            }
            Ok(request)
        }
        A::MobileGestalt { keys } => {
            Ok(json!({"Request":"MobileGestalt","MobileGestaltKeys":keys}))
        }
        A::Report => Ok(json!({"Request":"All"})),
        A::Restart => Ok(json!({"Request":"Restart"})),
        A::Shutdown => Ok(json!({"Request":"Shutdown"})),
        A::Sleep => Ok(json!({"Request":"Sleep"})),
        _ => Err(DeviceError::invalid("unknown diagnostics request")),
    }
}
async fn battery(
    ctx: &Context<'_>,
    session: &mut Session,
    monitor: bool,
    seconds: u64,
    show: bool,
) -> Result<()> {
    let request = json!({"Request":"IORegistry","EntryClass":"IOPMPowerSource"});
    for _ in 0..u64::MAX {
        emit(ctx, &api::query(session, &request, show).await?)?;
        if !monitor {
            break;
        }
        tokio::time::sleep(Duration::from_secs(seconds)).await;
    }
    Ok(())
}
async fn heartbeat(ctx: &Context<'_>, session: &mut Session) -> Result<()> {
    let mut device = session.raw_service("com.apple.mobile.heartbeat").await?;
    for _ in 0..u64::MAX {
        let seconds =
            xdev_device::session::within(Duration::from_secs(120), api::heartbeat(&mut device))
                .await?;
        emit(ctx, &json!({"interval":seconds}))?;
    }
    Ok(())
}
async fn awake(ctx: &Context<'_>, session: &mut Session, program: &[String]) -> Result<()> {
    use std::process::{Command as Process, Stdio};
    let mut assertion = api::assertion(session).await?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .map_err(|_| DeviceError::protocol("could not listen for Ctrl-C"))?;
    let (name, args) = program
        .split_first()
        .ok_or_else(|| DeviceError::invalid("provide a command"))?;
    let io = |_: std::io::Error| DeviceError::new(ErrorCode::LocalIo, "could not run the command");
    let mut child = Process::new(name)
        .args(args)
        .stdout(Stdio::null())
        .spawn()
        .map_err(io)?;
    for _ in 0..u64::MAX {
        let interrupted = tokio::select! {
            _=interrupt.recv()=>Some(Ok(())),
            _=assertion.read_any(1)=>Some(Err(DeviceError::new(ErrorCode::ConnectionLost,"power assertion connection closed"))),
            ()=tokio::time::sleep(Duration::from_millis(100))=>None,
        };
        if let Some(result) = interrupted {
            tokio::task::spawn_blocking(move || {
                child.kill()?;
                child.wait()
            })
            .await
            .map_err(|_| DeviceError::protocol("could not wait for the command"))?
            .map_err(io)?;
            return result;
        }
        if let Some(status) = child.try_wait().map_err(io)? {
            if !status.success() {
                return Err(DeviceError::new(ErrorCode::LocalIo, "the command failed"));
            }
            return emit(ctx, &json!({"success":true}));
        }
    }
    Err(DeviceError::protocol("command exceeded time limit"))
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;
    #[test]
    fn power_requires_confirmation_before_connection() {
        let dir = tempfile::tempdir().unwrap();
        for command in ["sleep", "shutdown", "restart"] {
            let input = crate::Inputs {
                args: ["xdev-device", "--json", "info", command]
                    .into_iter()
                    .map(Into::into)
                    .collect(),
                usbmuxd_socket_address: Some(dir.path().join("absent").display().to_string()),
            };
            let mut out = Vec::new();
            assert_eq!(
                crate::run(&input, &mut out, &mut Vec::new()),
                crate::EXIT_USAGE
            );
            let result: serde_json::Value = serde_json::from_slice(&out).unwrap();
            assert!(result.to_string().contains("confirmation_required"));
        }
    }
    #[test]
    fn actions_parse() {
        for example in [
            "device --key SerialNumber --show-identifiers",
            "get Name --domain foo",
            "set Foo 1",
            "remove Foo",
            "battery --monitor --interval 1",
            "storage",
            "doctor",
            "bundle CrashReporter --output logs.gz",
            "clock --samples 2",
            "monitor-hinge-angle",
            "monitor-motion-state",
            "monitor-spatial-orientation",
            "core-device",
            "motion-capabilities",
            "auth-listing-identifiers --show-identifiers",
            "wifi",
            "core-mobilegestalt Foo",
            "report",
            "ioregistry --class IOPMPowerSource",
            "mobilegestalt Foo",
            "services --tunnel",
            "name",
            "language en",
            "locale en_US",
            "date",
            "developer-mode",
            "lock-state",
            "restart",
            "shutdown",
            "sleep",
            "power-assertion -- echo hello",
            "heartbeat",
            "companions",
            "forward 123 --stop",
        ] {
            let args = ["xdev-device", "info"]
                .into_iter()
                .chain(example.split_whitespace());
            crate::Cli::try_parse_from(args).unwrap();
        }
    }
}
