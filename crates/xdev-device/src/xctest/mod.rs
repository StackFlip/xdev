//! Installed test runners. Only offline protocol peers have been exercised.
mod container;
use crate::dtx;
mod plan;
mod report;
#[cfg(test)]
mod tests;
pub mod wda;
use crate::debugger::{self, App};
use crate::error::{DeviceError, Result};
use crate::session::{Session, within};
use dtx::{Peer, field, invalid};
use idevice::dvt::xctest::dtx_services as wire;
use plist::Value;

async fn instruments(session: &mut Session) -> Result<Peer> {
    session.require_version(OsVersion::new(11, 0), "developer services")?;
    dtx::service(
        session,
        wire::DVT_LEGACY_SERVICE,
        wire::DVT_SERVICE,
        "com.apple.instruments.dtservicehub",
    )
    .await
    .map(|socket| Peer::with_timeout(socket, session.timeout()))
}
pub(crate) async fn process(
    session: &mut Session,
    apps: &[App],
    wanted: &str,
) -> Result<(String, u32)> {
    let mut peer = instruments(session).await?;
    let values = within(session.timeout(), async {
        peer.open("com.apple.instruments.server.services.deviceinfo")
            .await?;
        peer.call(1, "runningProcesses", vec![]).await
    })
    .await?
    .and_then(Value::into_array)
    .ok_or_else(invalid)?;
    let mut found = None;
    for row in values {
        let Some(name) = field(&row, "name").and_then(Value::as_string) else {
            continue;
        };
        let Some(pid) = field(&row, "pid")
            .and_then(Value::as_unsigned_integer)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|p| *p > 0)
        else {
            continue;
        };
        if field(&row, "isApplication").and_then(Value::as_boolean) != Some(true) {
            continue;
        }
        if wanted == name
            || wanted == pid.to_string()
            || apps
                .iter()
                .any(|a| a.bundle == wanted && a.executable == name)
        {
            if found.is_some() {
                return Err(DeviceError::invalid(
                    "multiple running apps match this name",
                ));
            }
            found = Some((name.to_owned(), pid));
        }
    }
    found.ok_or_else(|| DeviceError::invalid("no matching user app is running"))
}

pub use plan::{Kind, Plan};
pub use report::{Case, Event, Report, Status};

use crate::version::OsVersion;
use container::Container;
use dtx::{CHANNEL, arg, rejected};
use idevice::dvt::message::AuxValue;
use plan::Config;
use report::Sink;
use std::time::Duration;

const PROCESS: &str = "com.apple.instruments.server.services.processcontrol";
const LAUNCH: &str =
    "launchSuspendedProcessWithDevicePath:bundleIdentifier:environment:arguments:options:";

async fn manager(session: &mut Session) -> Result<Peer> {
    session.require_version(OsVersion::new(11, 0), "developer services")?;
    dtx::service(
        session,
        wire::TESTMANAGERD_SERVICE,
        wire::TESTMANAGERD_SECURE_SERVICE,
        wire::TESTMANAGERD_RSD_SERVICE,
    )
    .await
    .map(|socket| Peer::with_timeout(socket, session.timeout()))
}

struct Connections {
    ctrl: Peer,
    main: Peer,
    process: Peer,
    container: Option<Container>,
    version: u32,
    pid: Option<u32>,
}
impl Connections {
    async fn open(session: &mut Session, runner: &str) -> Result<Self> {
        let version = session.version().major();
        let ctrl = manager(session).await?;
        let main = manager(session).await?;
        let process = instruments(session).await?;
        let container = if version < 14 {
            let socket = session
                .raw_service("com.apple.mobile.house_arrest")
                .await?
                .get_socket()
                .ok_or_else(invalid)?;
            Some(within(session.timeout(), Container::vend(socket, runner)).await?)
        } else {
            None
        };
        Ok(Self {
            ctrl,
            main,
            process,
            container,
            version,
            pid: None,
        })
    }

    async fn control(peer: &mut Peer, cfg: &Config) -> Result<()> {
        peer.call(
            1,
            wire::IDE_INITIATE_CTRL_SESSION_WITH_CAPABILITIES,
            vec![AuxValue::Array(cfg.control.clone())],
        )
        .await?;
        Ok(())
    }

    // Follow the three go-ios testmanagerd launch sequences. The legacy
    // control selector takes the PID, so cannot run until after launch.
    async fn prepare(&mut self, cfg: &Config) -> Result<()> {
        self.main.open(wire::XCTEST_PROXY_IDE_TO_DAEMON).await?;
        self.ctrl.open(wire::XCTEST_PROXY_IDE_TO_DAEMON).await?;
        self.process.open(PROCESS).await?;
        let uuid = AuxValue::Array(cfg.uuid.clone());
        if (14..17).contains(&self.version) {
            Self::control(&mut self.ctrl, cfg).await?;
        }
        if self.version >= 14 {
            self.main
                .call(
                    1,
                    wire::IDE_INITIATE_SESSION_WITH_IDENTIFIER_CAPABILITIES,
                    vec![uuid, AuxValue::Array(cfg.caps.clone())],
                )
                .await?;
        } else {
            self.main
                .call(
                    1,
                    wire::IDE_INITIATE_SESSION_WITH_IDENTIFIER_FOR_CLIENT_AT_PATH_PROTOCOL_VERSION,
                    vec![
                        uuid,
                        arg(cfg.id.clone()),
                        arg("/Applications/Xcode.app/Contents/Developer/usr/bin/xcodebuild"),
                        arg(25u32),
                    ],
                )
                .await?;
        }
        Ok(())
    }
    async fn submit(&mut self, cfg: &Config) -> Result<()> {
        let pid = self
            .process
            .call(1, LAUNCH, cfg.launch.iter().cloned().map(arg).collect())
            .await?
            .and_then(|n| n.as_unsigned_integer())
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0)
            .ok_or_else(rejected)?;
        self.pid = Some(pid);
        Ok(())
    }
    async fn authorize(ctrl: &mut Peer, version: u32, pid: u32, cfg: &Config) -> Result<()> {
        if version >= 17 {
            Self::control(ctrl, cfg).await?;
        }
        if version >= 14 {
            let allowed = ctrl
                .call(1, wire::IDE_AUTHORIZE_TEST_SESSION, vec![arg(pid)])
                .await?;
            if !matches!(allowed, Some(Value::Boolean(true)))
                && allowed.as_ref().and_then(Value::as_unsigned_integer) != Some(1)
            {
                return Err(rejected());
            }
        } else {
            ctrl.call(
                1,
                wire::IDE_INITIATE_CTRL_SESSION_FOR_PID_PROTOCOL_VERSION,
                vec![arg(pid), arg(25u32)],
            )
            .await?;
        }
        Ok(())
    }

    async fn wait(&mut self, cfg: &Config, sink: &mut Sink<'_>) -> Result<Report> {
        let pid = self.pid.ok_or_else(invalid)?;
        self.process
            .send(1, "startObservingPid:", vec![arg(pid)], false)
            .await?;
        let output = std::cell::RefCell::new(sink);
        let execution = async {
            let ((), channel) = tokio::try_join!(
                Self::authorize(&mut self.ctrl, self.version, pid, cfg),
                ready(&mut self.main, cfg, self.version)
            )?;
            let version = if self.version < 14 {
                25
            } else {
                wire::XCODE_VERSION
            };
            self.main
                .send(
                    channel,
                    wire::IDE_START_EXECUTING_TEST_PLAN,
                    vec![arg(version)],
                    false,
                )
                .await?;
            tokio::select! {
                result=async{driver(&mut self.main,&mut |e|output.borrow_mut()(e)).await}=>result,
                result=async{callbacks(&mut self.ctrl,None,&mut |e|output.borrow_mut()(e)).await}=>result,
            }
        };
        // Observe startup as well as execution. A runner can terminate before
        // it opens the reverse channel, leaving the daemon sockets alive.
        tokio::select! {
            biased;
            result=async{callbacks(&mut self.process,Some(&mut self.pid),&mut |e|output.borrow_mut()(e)).await}=>result,
            result=execution=>result,
        }
    }

    // Finish an in-flight file write or PID reply before cleanup. Dropping either
    // future mid-frame would leave us unable to undo the operation.
    async fn stage(
        work: impl Future<Output = Result<()>>,
        stop: impl Future<Output = Result<()>>,
    ) -> Result<bool> {
        tokio::pin!(work);
        tokio::select! {
            r=&mut work=>r.map(|()|true),
            reason=stop=>{within(Duration::from_secs(5),work).await?;reason.map(|()|false)}
        }
    }
    async fn attempt(
        &mut self,
        cfg: &Config,
        sink: &mut Sink<'_>,
        stop: impl Future<Output = Result<()>>,
    ) -> Result<Option<Report>> {
        tokio::pin!(stop);
        if let Some(container) = &mut self.container
            && !Self::stage(container.write(&cfg.path, &cfg.bytes), &mut stop).await?
        {
            return Ok(None);
        }
        tokio::select! {biased; r=&mut stop=>return r.map(|()|None),r=self.prepare(cfg)=>r?}
        if !Self::stage(self.submit(cfg), &mut stop).await? {
            return Ok(None);
        }
        tokio::select! {
        r=&mut stop=>r.map(|()|None),
        r=async{self.wait(cfg,sink).await}=>r.map(Some),
        }
    }
    async fn execute(
        &mut self,
        cfg: &Config,
        sink: &mut Sink<'_>,
        limit: Duration,
        stop: impl Future<Output = Result<()>>,
    ) -> Result<Option<Report>> {
        let cleanup = Duration::from_secs(5);
        let result = self.attempt(cfg, sink, within(limit, stop)).await;
        let kill = if let Some(pid) = self.pid {
            within(
                cleanup,
                self.process
                    .call(1, "sendSignal:toPid:", vec![arg(9u32), arg(pid)]),
            )
            .await
            .map(|_| ())
        } else {
            Ok(())
        };
        let remove = if let Some(container) = &mut self.container {
            within(cleanup, container.remove(&cfg.path)).await
        } else {
            Ok(())
        };
        remove.map_err(|e| e.with_hint("could not remove the temporary runner configuration"))?;
        kill.map_err(|e| e.with_hint("could not stop the test runner"))?;
        result
    }
}

async fn callbacks(
    peer: &mut Peer,
    mut runner: Option<&mut Option<u32>>,
    sink: &mut Sink<'_>,
) -> Result<Report> {
    for _ in 0..1_000_000 {
        let f = peer.read().await?;
        peer.answer(&f, &[]).await?;
        if f.selector() == "processWithPID:terminatedWithExitCode:orCrashingSignal:"
            && let Some(pid) = runner.as_deref_mut()
        {
            if f.args.first().and_then(Value::as_unsigned_integer) != pid.map(u64::from) {
                continue;
            }
            // Do not send another signal after the PID becomes reusable.
            *pid = None;
            return Err(DeviceError::new(
                crate::error::ErrorCode::Rejected,
                "the test runner exited before the plan finished",
            ));
        }
        if f.selector().contains("outputReceived")
            && let Some(s) = f.args.first().and_then(Value::as_string)
        {
            sink(Event::Console {
                text: debugger::diagnostic(s),
            })?;
        }
        if report::fatal(f.selector()) {
            return Err(rejected());
        }
    }
    Err(invalid())
}

// Appium's xcuitest.ts waits for the configuration reply before starting.
// The reverse channel request and runner readiness may arrive in either order.
async fn ready(peer: &mut Peer, cfg: &Config, version: u32) -> Result<i32> {
    let mut configured = version < 14;
    let mut channel = None;
    for _ in 0..1024 {
        let f = peer.read().await?;
        if f.reply {
            continue;
        }
        let method = f.selector();
        if method == wire::XCT_RUNNER_READY_WITH_CAPABILITIES {
            if !f.wants {
                return Err(invalid());
            }
            peer.answer(&f, &cfg.bytes).await?;
            configured = true;
        } else {
            peer.answer(&f, &[]).await?;
            if method == CHANNEL
                && f.channel == 0
                && f.args
                    .get(1)
                    .and_then(Value::as_string)
                    .is_some_and(|s| s.split(':').any(|v| v == wire::XCTEST_DRIVER_INTERFACE))
            {
                let code = f
                    .args
                    .first()
                    .and_then(Value::as_unsigned_integer)
                    .and_then(|n| i32::try_from(n).ok())
                    .filter(|n| *n > 0)
                    .ok_or_else(invalid)?;
                channel = Some(-code);
            } else if report::fatal(method) || method == wire::XCT_DID_FINISH_TEST_PLAN {
                return Err(rejected());
            }
        }
        if configured && let Some(code) = channel {
            return Ok(code);
        }
    }
    Err(invalid())
}
async fn driver(peer: &mut Peer, sink: &mut Sink<'_>) -> Result<Report> {
    let mut report = Report::default();
    for _ in 0..1_000_000 {
        let f = peer.read().await?;
        if !f.reply {
            peer.answer(&f, &[]).await?;
            if report.record(&f, sink)? {
                return Ok(report);
            }
        }
    }
    Err(invalid())
}

/// Runs one installed test plan. Resolving `stop` requests cleanup and returns no report.
///
/// # Errors
/// Fails on launch refusal, connection loss, a missed deadline, or unsuccessful cleanup.
pub async fn run(
    session: &mut Session,
    plan: &Plan,
    limit: Duration,
    mut sink: impl FnMut(Event<'_>) -> Result<()>,
    stop: impl Future<Output = Result<()>>,
) -> Result<Option<Report>> {
    session.require_version(OsVersion::new(11, 0), "running tests")?;
    let apps = debugger::apps(session).await?;
    let cfg = plan::build(plan, &apps, session.version().major())?;
    let mut connections = Box::pin(Connections::open(session, &plan.runner)).await?;
    Box::pin(connections.execute(&cfg, &mut sink, limit, stop)).await
}
