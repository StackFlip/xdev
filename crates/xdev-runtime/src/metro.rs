//! Linux Metro and NitroUI dev server orchestration and `--dev-client <path>` fast-path (ADR-003).

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{IsTerminal as _, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::{
    BuildConfiguration, BundleMode, BundlerPolicy, CacheResetPolicy, DeviceSelector, HostPlatform,
    InstallPolicy, MetroHostMode, MinifyPolicy, NetworkMode, OutputFormat, ProjectKind,
    RunIosOptions, StartOptions, StartPlatforms, StartRuntimeTarget, TransportScheme,
};
use xdev_core::overlay::SafeOutputRoot;

use crate::build_common::{
    discover_ios_app_target, find_file_in_ancestor_node_modules, resolve_build_root,
};
use crate::dev_client::{DevClientIpaInfo, inspect_dev_client};
use crate::early_metro::GatedServer;
use crate::toolchain::{EnvSnapshot, ToolchainProbe, find_executable_in_env, resolve_js_runtime};
use crate::usbmux::{detect_lan_ipv4, retry_interrupted};
use crate::xtool_install::{XtoolInstallContext, run_captured};

/// Default maximum wait time for Metro `/status` readiness before failing launch.
pub const DEFAULT_METRO_READY_TIMEOUT: Duration = Duration::from_secs(60);

/// Default polling interval while waiting for Metro `/status` readiness.
pub const DEFAULT_METRO_POLL_INTERVAL: Duration = Duration::from_millis(150);

const STATUS_RESPONSE_BYTES_MAX: usize = 4096;
const READY_POLL_ITERATIONS_MAX: usize = 6_000;
const WATCHMAN_PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
const METRO_WATCH_SHIM_SUBDIR: &str = "metro-watch";
const METRO_WATCH_SHIM_FILENAME: &str = "metro-watch-filter.cjs";
const METRO_WATCH_FILTER_CJS: &str = include_str!("metro_watch_filter.cjs");

/// Result of probing `http://127.0.0.1:<port>/status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetroStatusProbe {
    /// Port is not accepting TCP connections yet.
    NotListening,
    /// Metro responded HTTP 200 with `packager-status:running`.
    Ready,
    /// Another server is listening on the port (captured HTTP status line or summary).
    ListeningOther(String),
}

/// Keeps the process group alive until the owner closes its private pipe.
/// The group leader also sees EOF if Ctrl-C terminates xdev without running Drop.
/// The fixed shell script never interpolates program names or user arguments.
#[derive(Debug)]
pub(crate) struct ManagedChild {
    pub(crate) child: Child,
    leader: Child,
}

impl ManagedChild {
    pub(crate) fn spawn(cmd: &mut Command) -> std::io::Result<Self> {
        let mut leader = Command::new("/bin/sh")
            .env_clear()
            .args(["-c", "read -r unused; kill -KILL 0"])
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let group = i32::try_from(leader.id())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput));
        match group.and_then(|id| cmd.process_group(id).stdin(Stdio::null()).spawn()) {
            Ok(child) => Ok(Self { child, leader }),
            Err(err) => {
                // Child::wait closes the leader's stdin before blocking.
                drop(retry_interrupted(|| leader.wait()));
                Err(err)
            }
        }
    }

    pub(crate) fn close_group(&mut self) {
        drop(retry_interrupted(|| self.leader.wait()));
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        self.close_group();
        drop(retry_interrupted(|| self.child.kill()));
        drop(retry_interrupted(|| self.child.wait()));
    }
}

#[derive(Debug)]
enum DevServerProcess {
    Background(ManagedChild),
    Interactive(Child),
}

impl DevServerProcess {
    fn child_mut(&mut self) -> &mut Child {
        match self {
            Self::Background(managed) => &mut managed.child,
            Self::Interactive(child) => child,
        }
    }

    fn id(&self) -> u32 {
        match self {
            Self::Background(managed) => managed.child.id(),
            Self::Interactive(child) => child.id(),
        }
    }
}

impl Drop for DevServerProcess {
    fn drop(&mut self) {
        if let Self::Interactive(child) = self {
            drop(retry_interrupted(|| child.kill()));
            drop(retry_interrupted(|| child.wait()));
        }
    }
}

/// Running background dev server managed across simulator/device launch and log tailing.
#[derive(Debug)]
pub struct ManagedDevServer {
    child: Option<DevServerProcess>,
    bonjour: Vec<ManagedChild>,
    program: PathBuf,
    port: u16,
}

impl ManagedDevServer {
    /// Spawns a dev server subprocess in the background (or interactively when `stdin` is a TTY
    /// and `json_mode` is `false`) using [`DevServerPlan`].
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] if spawning the child process fails.
    pub fn spawn_background(plan: &DevServerPlan, json_mode: bool) -> Result<Self, XdevError> {
        Self::spawn_with_tty(
            plan,
            json_mode,
            !json_mode && std::io::stdin().is_terminal(),
        )
    }

    fn spawn_with_tty(
        plan: &DevServerPlan,
        json_mode: bool,
        interactive_tty: bool,
    ) -> Result<Self, XdevError> {
        let mut cmd = build_dev_server_command(plan, json_mode);
        let child_res = if !json_mode && interactive_tty {
            cmd.spawn().map(DevServerProcess::Interactive)
        } else {
            ManagedChild::spawn(&mut cmd).map(DevServerProcess::Background)
        };
        let child = child_res.map_err(|err| {
            XdevError::new(
                ErrorCode::IoError,
                format!(
                    "failed starting dev server `{}`: {err}",
                    plan.program.display()
                ),
            )
        })?;
        Ok(Self {
            child: Some(child),
            bonjour: Vec::new(),
            program: plan.program.clone(),
            port: plan.port,
        })
    }

    pub(crate) fn attach_bonjour(&mut self, bonjour: Vec<ManagedChild>) {
        self.bonjour = bonjour;
    }

    /// Polls `http://127.0.0.1:<port>/status` until Metro reports `packager-status:running`,
    /// failing immediately if the child exits early or terminating the child on timeout.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] if the dev server exits prematurely, fails polling, or times out.
    pub fn wait_until_ready(
        &mut self,
        kind: ProjectKind,
        timeout: Duration,
        poll_interval: Duration,
    ) -> Result<(), XdevError> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .unwrap_or_else(Instant::now);
        for _ in 0..READY_POLL_ITERATIONS_MAX {
            self.check_child_alive()?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            let probe = probe_metro_status(self.port, remaining.min(Duration::from_millis(250)));
            let is_ready = match probe {
                MetroStatusProbe::Ready => true,
                MetroStatusProbe::ListeningOther(_) => kind == ProjectKind::NitroUi,
                MetroStatusProbe::NotListening => false,
            };
            if is_ready {
                return self.check_child_alive();
            }
            let now = Instant::now();
            if now >= deadline {
                self.terminate();
                return Err(XdevError::new(
                    ErrorCode::IoError,
                    format!(
                        "timed out after {}ms waiting for Metro at http://127.0.0.1:{}/status",
                        timeout.as_millis(),
                        self.port
                    ),
                )
                .with_hint("run `xdev start --clear` directly"));
            }
            let step = poll_interval.max(Duration::from_millis(1));
            thread::sleep(step.min(deadline.saturating_duration_since(now)));
        }
        self.terminate();
        Err(XdevError::new(
            ErrorCode::IoError,
            format!(
                "exceeded poll limit waiting for Metro on port {}",
                self.port
            ),
        ))
    }

    /// Blocks until the background dev server exits and returns its exit code.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] if waiting on the child process fails.
    pub fn wait_until_exit(mut self) -> Result<u8, XdevError> {
        let Some(mut child) = self.child.take() else {
            return Ok(0);
        };
        let status = retry_interrupted(|| child.child_mut().wait()).map_err(|err| {
            XdevError::new(
                ErrorCode::IoError,
                format!(
                    "failed waiting on dev server `{}`: {err}",
                    self.program.display()
                ),
            )
        })?;
        Ok(status
            .code()
            .and_then(|code| u8::try_from(code).ok())
            .unwrap_or(1))
    }

    /// Terminates and reaps the child dev server and any Bonjour advertiser if still running.
    pub fn terminate(&mut self) {
        self.bonjour.clear();
        self.child = None;
    }

    pub(crate) fn id(&self) -> Option<u32> {
        self.child.as_ref().map(DevServerProcess::id)
    }

    pub(crate) fn is_running(&mut self) -> bool {
        self.check_child_alive().is_ok()
    }

    fn check_child_alive(&mut self) -> Result<(), XdevError> {
        let Some(child) = self.child.as_mut() else {
            return Err(XdevError::new(
                ErrorCode::IoError,
                "dev server child process already terminated",
            ));
        };
        match retry_interrupted(|| child.child_mut().try_wait()) {
            Ok(None) => Ok(()),
            Ok(Some(status)) => {
                self.child = None;
                Err(XdevError::new(
                    ErrorCode::IoError,
                    format!(
                        "dev server `{}` exited with status {status} before becoming ready on port {}",
                        self.program.display(),
                        self.port
                    ),
                )
                .with_hint("run `xdev start` directly or pass `--no-bundler` to launch offline"))
            }
            Err(err) => {
                self.terminate();
                Err(XdevError::new(
                    ErrorCode::IoError,
                    format!(
                        "failed polling dev server `{}` status: {err}",
                        self.program.display()
                    ),
                ))
            }
        }
    }
}

impl Drop for ManagedDevServer {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// Probes `http://127.0.0.1:<port>/status` over loopback TCP without external HTTP crates.
#[must_use]
pub fn probe_metro_status(port: u16, timeout: Duration) -> MetroStatusProbe {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let start = Instant::now();
    let Ok(mut stream) = retry_interrupted(|| {
        TcpStream::connect_timeout(&addr, timeout.saturating_sub(start.elapsed()))
    }) else {
        return MetroStatusProbe::NotListening;
    };
    let req =
        format!("GET /status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    if stream
        .set_write_timeout(Some(timeout.saturating_sub(start.elapsed())))
        .is_err()
        || stream.write_all(req.as_bytes()).is_err()
    {
        return MetroStatusProbe::ListeningOther(String::new());
    }

    let mut buf = [0u8; STATUS_RESPONSE_BYTES_MAX];
    let mut used = 0;
    while let Some(tail) = buf.get_mut(used..).filter(|tail| !tail.is_empty()) {
        let result = retry_interrupted(|| {
            stream.set_read_timeout(Some(timeout.saturating_sub(start.elapsed())))?;
            stream.read(tail)
        });
        let Ok(n) = result else { break };
        if n == 0 {
            break;
        }
        used = used.saturating_add(n);
        let response = String::from_utf8_lossy(buf.get(..used).unwrap_or_default());
        if let Some((headers, body)) = response.split_once("\r\n\r\n") {
            let mut status = headers.split_ascii_whitespace();
            if !matches!(status.next(), Some("HTTP/1.0" | "HTTP/1.1"))
                || status.next() != Some("200")
            {
                break;
            }
            if body
                .lines()
                .any(|line| line.trim() == "packager-status:running")
            {
                return MetroStatusProbe::Ready;
            }
        }
    }
    // The port can be owned by any process. Never log arbitrary response text.
    let response = String::from_utf8_lossy(buf.get(..used).unwrap_or_default());
    let mut status = response
        .lines()
        .next()
        .unwrap_or_default()
        .split_ascii_whitespace();
    let description = match (status.next(), status.next()) {
        (Some(version @ ("HTTP/1.0" | "HTTP/1.1")), Some(code))
            if code.len() == 3 && code.bytes().all(|b| b.is_ascii_digit()) =>
        {
            format!("{version} {code}")
        }
        _ => "unrecognized response".to_owned(),
    };
    MetroStatusProbe::ListeningOther(description)
}

/// Concrete dev server subprocess plan generated for Linux `xdev start` / Dev Client runs.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DevServerPlan {
    /// Executable program path (`node` or `bun`).
    pub program: PathBuf,
    /// Arguments passed to `program`.
    pub args: Vec<String>,
    /// Working directory (`project_dir`).
    pub cwd: PathBuf,
    /// Extra environment variables (for example `REACT_NATIVE_PACKAGER_HOSTNAME`).
    pub env_overrides: BTreeMap<String, String>,
    /// Hostname or IP advertised to the iOS device (`127.0.0.1` over USB or LAN IPv4).
    pub advertise_host: String,
    /// Dev server TCP port.
    pub port: u16,
}

/// Plans the Linux dev server command for Expo, bare React Native, or NitroUI without spawning.
///
/// # Errors
///
/// Returns [`XdevError`] when required runtimes (`node`/`bun`) are missing or project kind is
/// `SwiftPackage`.
pub fn plan_linux_dev_server(
    kind: ProjectKind,
    options: &StartOptions,
    node_bin: Option<&Path>,
    bun_bin: Option<&Path>,
    advertise_host: &str,
) -> Result<DevServerPlan, XdevError> {
    match kind {
        ProjectKind::Expo => {
            let node = require_bin(node_bin, "node")?;
            Ok(plan_expo_dev_server(node, options, advertise_host))
        }
        ProjectKind::BareReactNative => {
            let node = require_bin(node_bin, "node")?;
            Ok(plan_bare_rn_dev_server(node, options, advertise_host))
        }
        ProjectKind::NitroUi => {
            let bun = require_bin(bun_bin, "bun")?;
            Ok(plan_nitro_ui_dev_server(bun, options, advertise_host))
        }
        ProjectKind::SwiftPackage
        | ProjectKind::XcodeProject
        | ProjectKind::Flutter
        | ProjectKind::KotlinMultiplatform
        | ProjectKind::RustIos
        | ProjectKind::DotnetIos => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("{kind:?} projects do not have a JavaScript dev server"),
        )),
    }
}

/// Resolves the best host address to advertise to a connected iOS device for Metro/Fast Refresh.
#[must_use]
pub fn resolve_advertise_host(host_mode: MetroHostMode, env: &EnvSnapshot) -> String {
    if let Some(explicit) = &env.packager_hostname
        && !explicit.trim().is_empty()
        && explicit
            .trim()
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_:[]".contains(&b))
    {
        return explicit.trim().to_owned();
    }
    match host_mode {
        MetroHostMode::Localhost => "127.0.0.1".to_owned(),
        MetroHostMode::Lan | MetroHostMode::Tunnel => {
            detect_lan_ipv4().map_or_else(|| "127.0.0.1".to_owned(), |ip| ip.to_string())
        }
    }
}

/// Plans the Linux dev server invocation from probed runtimes, emitting a warning on stderr
/// when `--localhost` is selected on Linux USB setups.
///
/// # Errors
///
/// Returns [`XdevError`] if planning fails or the required runtime (`node`/`bun`) is missing.
pub fn build_linux_start_plan(
    kind: ProjectKind,
    options: &StartOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    stderr: &mut dyn Write,
) -> Result<DevServerPlan, XdevError> {
    let runtime = resolve_js_runtime(kind, probe)?;
    let (node_bin, bun_bin) = match runtime.kind {
        crate::toolchain::JsRuntimeKind::Node => (Some(runtime.binary.as_path()), None),
        crate::toolchain::JsRuntimeKind::Bun => (None, Some(runtime.binary.as_path())),
    };
    let advertise_host = resolve_advertise_host(options.host_mode, env);
    if probe.host == HostPlatform::Linux && options.host_mode == MetroHostMode::Localhost {
        let _ = writeln!(
            stderr,
            "warning: `--localhost` over Linux USB cannot accept device-to-host Metro connections (usbmuxd only forwards host -> device); use `--lan` or set REACT_NATIVE_PACKAGER_HOSTNAME for device reloads."
        )
        .ok();
    }
    plan_linux_dev_server(kind, options, node_bin, bun_bin, &advertise_host)
}

/// Structured Metro dev-server readiness surfaced in `--json` build reports.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MetroReadinessInfo {
    /// JS bundle delivery mode (`"embedded"` or `"metro"`).
    pub js_bundle_mode: String,
    /// `true` when a compatible Metro `/status` listener was verified ready.
    pub metro_ready: bool,
    /// Readiness status (`"ready"`, `"embedded"`, `"skipped_no_install"`, `"listening_other"`, or `"not_listening"`).
    pub metro_status: String,
    /// Target Metro port when JS bundle embedding is skipped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metro_port: Option<u16>,
}

/// Returns `true` when `kind` + `options` skips embedding the JS bundle and will install/launch
/// onto a simulator or USB device requiring a live compatible Metro server.
#[must_use]
pub const fn requires_verified_metro(kind: ProjectKind, options: &RunIosOptions) -> bool {
    matches!(kind, ProjectKind::Expo | ProjectKind::BareReactNative)
        && matches!(options.configuration, BuildConfiguration::Debug)
        && matches!(options.install, InstallPolicy::Install)
        && matches!(options.bundler, BundlerPolicy::Start)
        && !matches!(options.device, DeviceSelector::GenericBuildOnly)
}

/// Computes [`MetroReadinessInfo`] for an Expo or Bare React Native build report.
#[must_use]
pub fn inspect_metro_readiness(
    options: &RunIosOptions,
    embed_js_bundle: bool,
    should_install: bool,
) -> MetroReadinessInfo {
    if embed_js_bundle {
        return MetroReadinessInfo {
            js_bundle_mode: "embedded".to_owned(),
            metro_ready: false,
            metro_status: "embedded".to_owned(),
            metro_port: None,
        };
    }
    match probe_metro_status(options.port, Duration::from_millis(150)) {
        MetroStatusProbe::Ready => MetroReadinessInfo {
            js_bundle_mode: "metro".to_owned(),
            metro_ready: true,
            metro_status: "ready".to_owned(),
            metro_port: Some(options.port),
        },
        MetroStatusProbe::ListeningOther(_) => MetroReadinessInfo {
            js_bundle_mode: "metro".to_owned(),
            metro_ready: false,
            metro_status: if should_install {
                "listening_other".to_owned()
            } else {
                "skipped_no_install".to_owned()
            },
            metro_port: Some(options.port),
        },
        MetroStatusProbe::NotListening => MetroReadinessInfo {
            js_bundle_mode: "metro".to_owned(),
            metro_ready: false,
            metro_status: if should_install {
                "not_listening".to_owned()
            } else {
                "skipped_no_install".to_owned()
            },
            metro_port: Some(options.port),
        },
    }
}

fn incompatible_metro_port_error(port: u16, status: &str) -> XdevError {
    XdevError::new(
        ErrorCode::InvalidArgument,
        format!(
            "port {port} is already in use ({status}) instead of a compatible Metro dev server while JS bundle embedding is skipped"
        ),
    )
    .with_hint(format!(
        "stop the conflicting process or run `xdev start --port {port}`, or pass `--no-bundler` to embed an offline JS bundle"
    ))
}

/// Verifies that a compatible Metro dev server (`/status` -> `packager-status:running`) is
/// listening on `port` when JS bundle embedding is skipped without Metro auto-start.
///
/// # Errors
///
/// Returns [`XdevError`] naming `xdev start --port <port>` and `--no-bundler` if nothing or a
/// non-Metro listener answers on `port`.
pub fn verify_live_metro_ready(port: u16) -> Result<(), XdevError> {
    match probe_metro_status(port, Duration::from_millis(150)) {
        MetroStatusProbe::Ready => Ok(()),
        MetroStatusProbe::NotListening => Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!(
                "no compatible Metro dev server is running on port {port} while JS bundle embedding is skipped"
            ),
        )
        .with_hint(format!(
            "start Metro first (`xdev start --port {port}`), or pass `--no-bundler` to embed an offline JS bundle"
        ))),
        MetroStatusProbe::ListeningOther(status) => Err(incompatible_metro_port_error(port, &status)),
    }
}

/// Pre-build Metro gate invoked by `xdev run:ios` before launching multi-minute native builds.
///
/// - When [`requires_verified_metro`] is `false` (for example Release, `--no-bundler`,
///   `--no-install`, `--device generic`, or non-Metro projects), returns `Ok(())`.
/// - Under `--json` (auto-start disabled), requires a live compatible Metro server right now.
/// - Under Human output (auto-start allowed), rejects an incompatible listener on `options.port`
///   early so users do not build for minutes only to fail before launch.
///
/// # Errors
///
/// Returns [`XdevError`] naming `xdev start --port <port>` and `--no-bundler` when Metro
/// prerequisites are violated.
pub fn ensure_metro_before_build(
    kind: ProjectKind,
    options: &RunIosOptions,
) -> Result<(), XdevError> {
    if !requires_verified_metro(kind, options) {
        return Ok(());
    }
    if options.output_format == OutputFormat::Json {
        return verify_live_metro_ready(options.port);
    }
    if let MetroStatusProbe::ListeningOther(status) =
        probe_metro_status(options.port, Duration::from_millis(150))
    {
        return Err(incompatible_metro_port_error(options.port, &status));
    }
    Ok(())
}

/// Inputs for the Metro/NitroUI dev server that `xdev run:ios` starts for the app it installs.
#[derive(Debug, Clone, Copy)]
pub struct RunIosDevServer<'a> {
    /// Detected project kind.
    pub kind: ProjectKind,
    /// `run:ios` options, including the port.
    pub options: &'a RunIosOptions,
    /// Whether the project depends on `expo-dev-client`.
    pub has_expo_dev_client: bool,
    /// Probed toolchain.
    pub probe: &'a ToolchainProbe,
    /// Captured environment.
    pub env: &'a EnvSnapshot,
    /// Running `xdev` executable, used by terminal shims.
    pub xdev_exe: Option<&'a Path>,
}

/// Metro started before the install; [`RunIosDevServer::ensure_ready`] gives it the terminal.
///
/// Dropping it stops Metro.
#[derive(Debug)]
pub struct EarlyDevServer {
    server: GatedServer,
    plan: DevServerPlan,
    expo_config: Option<ExpoConfigRead>,
}

impl RunIosDevServer<'_> {
    /// Only USB installs can overlap Metro here. Simulator installation also launches the app.
    fn install_dev_client(
        &self,
        ipa_path: &Path,
        stderr: &mut dyn Write,
    ) -> Result<Option<EarlyDevServer>, XdevError> {
        let Self {
            kind,
            options,
            probe,
            env,
            ..
        } = *self;
        let xtool_bin = probe.xtool_bin.as_deref().ok_or_else(|| {
            XdevError::new(
                ErrorCode::ProjectNotFound,
                "xtool required for --dev-client USB install",
            )
            .with_hint("install xtool >= 1.24.0")
        })?;
        let mut install = XtoolInstallContext::new(xtool_bin, "", env)
            .with_xtool_version(probe.xtool_version.as_deref());
        let overlap = kind == ProjectKind::Expo
            && options.bundler == BundlerPolicy::Start
            && probe.host == HostPlatform::Linux;
        if overlap {
            install = install.with_managed_install();
        }
        // The terminal gate replays held output to stdout, which JSON reserves.
        let early = if overlap && options.output_format == OutputFormat::Human {
            self.start_before_install(stderr)
        } else {
            None
        };
        crate::build_common::install_with_retry(&install, ipa_path, &options.device)?;
        Ok(early)
    }

    /// Starts Metro so that it loads while the app installs, without touching the terminal.
    ///
    /// Returns `None` when there is nothing to gain or the start fails. Then
    /// [`Self::ensure_ready`] starts the server, or reports the problem, before launch.
    pub fn start_before_install(&self, stderr: &mut dyn Write) -> Option<EarlyDevServer> {
        if !matches!(self.kind, ProjectKind::Expo | ProjectKind::BareReactNative)
            || self.probe.host != HostPlatform::Linux
            || probe_metro_status(self.options.port, Duration::from_millis(150))
                != MetroStatusProbe::NotListening
        {
            return None;
        }
        let plan = self.plan(stderr).ok()?;
        let build_root = self
            .options
            .build_dir
            .clone()
            .unwrap_or_else(|| resolve_build_root(&plan.cwd, self.env));
        let server = GatedServer::spawn(&plan, &build_root).ok()?;
        drop(writeln!(
            stderr,
            "starting Metro on :{} ({}) while the app installs...",
            plan.port, plan.advertise_host
        ));
        Some(EarlyDevServer {
            server,
            plan,
            expo_config: self.read_expo_config(),
        })
    }

    /// Ensures a dev server is listening and serving `/status` before app launch.
    ///
    /// Returns `Ok(None)` when a compatible Metro dev server (or `NitroUi` listener) is already
    /// listening on the port, or `Ok(Some(server))` when `early` or a new dev server was verified
    /// ready.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] if planning, spawning, readiness polling fails, or the port is held
    /// by an incompatible listener.
    pub fn ensure_ready(
        &self,
        early: Option<EarlyDevServer>,
        bundle_id: Option<&str>,
        stderr: &mut dyn Write,
    ) -> Result<Option<ManagedDevServer>, XdevError> {
        if let Some(early) = early {
            if let Some(server) = early.server.release(stderr) {
                return self
                    .finish_start(server, &early.plan, early.expo_config, bundle_id, stderr)
                    .map(Some);
            }
            drop(writeln!(
                stderr,
                "note: Metro stopped while the app was installing"
            ));
        }
        match probe_metro_status(self.options.port, Duration::from_millis(150)) {
            MetroStatusProbe::Ready => {
                if self.kind == ProjectKind::Expo {
                    drop(writeln!(
                        stderr,
                        "warning: reusing existing Metro on :{}; if the app cannot discover this server, stop the existing Metro process and re-run xdev",
                        self.options.port
                    ));
                }
                return Ok(None);
            }
            MetroStatusProbe::ListeningOther(_) if self.kind == ProjectKind::NitroUi => {
                return Ok(None);
            }
            MetroStatusProbe::ListeningOther(status) => {
                return Err(incompatible_metro_port_error(self.options.port, &status));
            }
            MetroStatusProbe::NotListening => {}
        }

        let plan = self.plan(stderr)?;
        drop(writeln!(
            stderr,
            "starting Metro on :{} ({}) before launch...",
            plan.port, plan.advertise_host
        ));
        let json_mode = self.options.output_format == OutputFormat::Json;
        let server = ManagedDevServer::spawn_background(&plan, json_mode)?;
        let expo_config = self.read_expo_config();
        self.finish_start(server, &plan, expo_config, bundle_id, stderr)
            .map(Some)
    }

    fn read_expo_config(&self) -> Option<ExpoConfigRead> {
        read_bonjour_expo_config(
            self.kind,
            &self.options.project_dir,
            self.probe.node_bin.as_deref(),
            self.env,
        )
    }

    fn plan(&self, stderr: &mut dyn Write) -> Result<DevServerPlan, XdevError> {
        let Self {
            kind,
            options,
            probe,
            env,
            xdev_exe,
            ..
        } = *self;
        let start_opts = start_options_from_run_ios(options, self.has_expo_dev_client);
        let mut plan = build_linux_start_plan(kind, &start_opts, probe, env, stderr)?;
        let device_hint = dev_shim_device_hint_from_run_ios(options);
        attach_nitro_dev_shims(&mut plan, kind, &device_hint, xdev_exe, probe, env, stderr);
        attach_expo_dev_shims(&mut plan, kind, &device_hint, xdev_exe, probe, env, stderr);
        attach_metro_watch_filter(
            &mut plan,
            kind,
            options.build_dir.as_deref(),
            probe,
            env,
            stderr,
        );
        disable_expo_js_bonjour_if_avahi_available(&mut plan, kind, env);
        bypass_unhealthy_watchman_if_needed(&mut plan, kind, probe, env, stderr);
        Ok(plan)
    }

    /// Waits for `/status`, then advertises the server under the final `bundle_id`.
    fn finish_start(
        &self,
        mut server: ManagedDevServer,
        plan: &DevServerPlan,
        expo_config: Option<ExpoConfigRead>,
        bundle_id: Option<&str>,
        stderr: &mut dyn Write,
    ) -> Result<ManagedDevServer, XdevError> {
        server.wait_until_ready(
            self.kind,
            DEFAULT_METRO_READY_TIMEOUT,
            DEFAULT_METRO_POLL_INTERVAL,
        )?;
        let (bonjour, effective_bundle_id) = spawn_bonjour_advertiser(
            self.kind,
            &self.options.project_dir,
            plan.port,
            expo_config,
            &plan.advertise_host,
            bundle_id,
            self.env,
        );
        report_bonjour_ready(
            self.kind,
            plan.port,
            &plan.advertise_host,
            effective_bundle_id.as_deref(),
            !bonjour.is_empty(),
            stderr,
        );
        server.attach_bonjour(bonjour);
        drop(writeln!(
            stderr,
            "Metro ready at http://127.0.0.1:{}/status",
            plan.port
        ));
        Ok(server)
    }
}

fn report_bonjour_ready(
    kind: ProjectKind,
    port: u16,
    advertise_host: &str,
    effective_bundle_id: Option<&str>,
    bonjour_active: bool,
    stderr: &mut dyn Write,
) {
    if kind != ProjectKind::Expo || !bonjour_active {
        return;
    }
    if let Some(bundle_id) = effective_bundle_id {
        drop(writeln!(
            stderr,
            "Bonjour ready: _expo._tcp on :{port} ({advertise_host}, bundle: {bundle_id})"
        ));
    } else {
        drop(writeln!(
            stderr,
            "Bonjour ready: _expo._tcp on :{port} ({advertise_host})"
        ));
    }
}

/// Starts the project's dev server on Linux, keeping stdout reserved for valid JSON when
/// `output_format == OutputFormat::Json` and warning on `--localhost` (since `usbmuxd` only
/// forwards host-to-device TCP, whereas device-to-host Metro reloads use LAN/Wi-Fi).
///
/// # Errors
///
/// Returns [`XdevError`] if planning or spawning the dev server fails.
pub fn run_linux_start(
    kind: ProjectKind,
    options: &StartOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    xdev_exe: Option<&Path>,
    stderr: &mut dyn Write,
) -> Result<u8, XdevError> {
    let mut plan = build_linux_start_plan(kind, options, probe, env, stderr)?;
    attach_nitro_dev_shims(&mut plan, kind, "auto", xdev_exe, probe, env, stderr);
    attach_expo_dev_shims(&mut plan, kind, "auto", xdev_exe, probe, env, stderr);
    attach_metro_watch_filter(&mut plan, kind, None, probe, env, stderr);
    disable_expo_js_bonjour_if_avahi_available(&mut plan, kind, env);
    bypass_unhealthy_watchman_if_needed(&mut plan, kind, probe, env, stderr);
    let json_mode = options.output_format == OutputFormat::Json;
    let expo_config =
        read_bonjour_expo_config(kind, &options.project_dir, probe.node_bin.as_deref(), env);
    // Metro starts loading before the advert is ready. It owns the terminal from here on.
    let server = ManagedDevServer::spawn_with_tty(&plan, json_mode, true)?;
    serve_until_exit(kind, server, &plan, expo_config, env)
}

fn serve_until_exit(
    kind: ProjectKind,
    mut server: ManagedDevServer,
    plan: &DevServerPlan,
    expo_config: Option<ExpoConfigRead>,
    env: &EnvSnapshot,
) -> Result<u8, XdevError> {
    let (bonjour, _) = spawn_bonjour_advertiser(
        kind,
        &plan.cwd,
        plan.port,
        expo_config,
        &plan.advertise_host,
        None,
        env,
    );
    server.attach_bonjour(bonjour);
    server.wait_until_exit()
}

fn dev_shim_device_hint_from_run_ios(options: &RunIosOptions) -> String {
    if options.simulator || options.sim_os.is_some() || options.sim_arch.is_some() {
        return "simulator".to_owned();
    }
    match &options.device {
        DeviceSelector::Named(name) => name.clone(),
        DeviceSelector::Auto | DeviceSelector::Ask | DeviceSelector::GenericBuildOnly => {
            "auto".to_owned()
        }
    }
}

fn attach_metro_watch_filter(
    plan: &mut DevServerPlan,
    kind: ProjectKind,
    build_dir_override: Option<&Path>,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    stderr: &mut dyn Write,
) {
    if !matches!(kind, ProjectKind::Expo | ProjectKind::BareReactNative)
        || probe.host != HostPlatform::Linux
    {
        return;
    }
    let build_root =
        build_dir_override.map_or_else(|| resolve_build_root(&plan.cwd, env), Path::to_path_buf);
    let written = SafeOutputRoot::open_or_create(&build_root)
        .and_then(|root| root.open_subdir(Path::new("shims")))
        .and_then(|shims| shims.open_subdir(Path::new(METRO_WATCH_SHIM_SUBDIR)))
        .and_then(|dir| {
            let rel = Path::new(METRO_WATCH_SHIM_FILENAME);
            dir.write_if_changed(rel, METRO_WATCH_FILTER_CJS.as_bytes())?;
            dir.assert_contained(rel)
        });
    match written {
        Ok(preload_script) => {
            plan.args.splice(
                0..0,
                [
                    "-r".to_owned(),
                    preload_script.to_string_lossy().into_owned(),
                ],
            );
            plan.env_overrides
                .insert("XDEV_METRO_WATCH_FILTER".to_owned(), "1".to_owned());
            plan.env_overrides.insert(
                "XDEV_METRO_BUILD_DIR".to_owned(),
                crate::nitro_shim::resolve_abs_path(&build_root)
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        Err(err) => {
            drop(writeln!(
                stderr,
                "warning: failed preparing Metro watch filter shim: {}",
                err.message()
            ));
        }
    }
}

fn attach_expo_dev_shims(
    plan: &mut DevServerPlan,
    kind: ProjectKind,
    device_hint: &str,
    xdev_exe: Option<&Path>,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    stderr: &mut dyn Write,
) {
    if kind != ProjectKind::Expo || probe.host != HostPlatform::Linux {
        return;
    }
    let Some(exe) = xdev_exe else {
        return;
    };
    match crate::expo_shim::prepare_expo_dev_shims(
        &plan.cwd,
        plan.port,
        device_hint,
        &plan.advertise_host,
        exe,
        env,
    ) {
        Ok(prepared) => {
            plan.args.splice(
                0..0,
                [
                    "-r".to_owned(),
                    prepared.preload_script.to_string_lossy().into_owned(),
                ],
            );
            plan.env_overrides.extend(prepared.env_overrides);
        }
        Err(err) => {
            drop(writeln!(
                stderr,
                "warning: failed preparing Expo iOS terminal shim: {}",
                err.message()
            ));
        }
    }
}

fn attach_nitro_dev_shims(
    plan: &mut DevServerPlan,
    kind: ProjectKind,
    device_hint: &str,
    xdev_exe: Option<&Path>,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    stderr: &mut dyn Write,
) {
    if kind != ProjectKind::NitroUi || probe.host != HostPlatform::Linux {
        return;
    }
    let Some(exe) = xdev_exe else {
        return;
    };
    match crate::nitro_shim::prepare_nitro_dev_shims(
        &plan.cwd,
        plan.port,
        device_hint,
        &plan.advertise_host,
        exe,
        env,
    ) {
        Ok(overrides) => plan.env_overrides.extend(overrides),
        Err(err) => {
            let _ = writeln!(
                stderr,
                "warning: failed preparing NitroUI terminal shims: {}",
                err.message()
            )
            .ok();
        }
    }
}

/// Converts `RunIosOptions` into corresponding [`StartOptions`] for Dev Client or post-build Metro.
#[must_use]
pub fn start_options_from_run_ios(
    options: &RunIosOptions,
    has_expo_dev_client: bool,
) -> StartOptions {
    StartOptions {
        project_dir: options.project_dir.clone(),
        platforms: StartPlatforms {
            ios: true,
            android: false,
            web: false,
        },
        runtime_target: if has_expo_dev_client {
            StartRuntimeTarget::DevClient
        } else {
            StartRuntimeTarget::Default
        },
        cache_reset: CacheResetPolicy::Keep,
        max_workers: None,
        bundle_mode: BundleMode::Development,
        minify: MinifyPolicy::Default,
        host_mode: MetroHostMode::Lan,
        tunnel_provider: None,
        network_mode: NetworkMode::Online,
        transport: TransportScheme::Http,
        scheme: options.scheme.clone(),
        port: options.port,
        private_key_path: None,
        output_format: options.output_format,
    }
}

/// Executes the ADR-003 `--dev-client <path>` fast-path: validates and installs the Dev Client,
/// and immediately starts Metro (unless `--no-bundler` was passed).
///
/// # Errors
///
/// Returns [`XdevError`] if `xtool` is missing, IPA validation/install fails, or Metro fails.
pub fn run_dev_client_fast_path(
    kind: ProjectKind,
    ipa_path: &Path,
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    xdev_exe: Option<&Path>,
    stderr: &mut dyn Write,
) -> Result<(DevClientIpaInfo, u8), XdevError> {
    let info = inspect_dev_client(ipa_path)?;
    if options.install == InstallPolicy::SkipInstall
        || options.device == DeviceSelector::GenericBuildOnly
    {
        return Ok((info, 0));
    }
    if crate::build_common::is_simulator_run_ios(options) {
        let (_, sim) = crate::build_common::resolve_linux_build_target_with_stderr(
            options, true, env, stderr,
        )?;
        crate::build_common::install_and_launch_on_simulator(
            sim.as_ref(),
            &info.ipa_path,
            &info.bundle_identifier,
            &[],
            None,
        )?;
    } else {
        let dev_server = RunIosDevServer {
            kind,
            options,
            has_expo_dev_client: true,
            probe,
            env,
            xdev_exe,
        };
        let early = dev_server.install_dev_client(&info.ipa_path, stderr)?;
        // As in xdev start, Expo owns the terminal and its exit code is the command's.
        if let Some(early) = early
            && let Some(server) = early.server.release(stderr)
        {
            let code = serve_until_exit(kind, server, &early.plan, early.expo_config, env)?;
            return Ok((info, code));
        }
    }
    if options.bundler != BundlerPolicy::Start {
        return Ok((info, 0));
    }
    let start_options = start_options_from_run_ios(options, true);
    let code = run_linux_start(kind, &start_options, probe, env, xdev_exe, stderr)?;
    Ok((info, code))
}

fn build_dev_server_command(plan: &DevServerPlan, json_mode: bool) -> Command {
    let mut cmd = Command::new(&plan.program);
    cmd.args(&plan.args)
        .current_dir(&plan.cwd)
        .stdin(if json_mode {
            Stdio::null()
        } else {
            Stdio::inherit()
        })
        .stdout(if json_mode {
            Stdio::null()
        } else {
            Stdio::inherit()
        })
        .stderr(if json_mode {
            Stdio::null()
        } else {
            Stdio::inherit()
        });
    for (k, v) in &plan.env_overrides {
        cmd.env(k, v);
    }
    cmd
}

fn resolve_node_cli_script(project_dir: &Path, rel_path: &str) -> PathBuf {
    find_file_in_ancestor_node_modules(project_dir, rel_path)
        .unwrap_or_else(|| project_dir.join("node_modules").join(rel_path))
}

fn plan_expo_dev_server(
    node_bin: &Path,
    options: &StartOptions,
    advertise_host: &str,
) -> DevServerPlan {
    let cli_script = resolve_node_cli_script(&options.project_dir, "expo/bin/cli");
    let mut args = vec![
        cli_script.to_string_lossy().into_owned(),
        "start".to_owned(),
        "--port".to_owned(),
        options.port.to_string(),
    ];
    match options.runtime_target {
        StartRuntimeTarget::DevClient => args.push("--dev-client".to_owned()),
        StartRuntimeTarget::ExpoGo => args.push("--go".to_owned()),
        StartRuntimeTarget::Default => {}
    }
    if options.cache_reset == CacheResetPolicy::Clear {
        args.push("--clear".to_owned());
    }
    if let Some(workers) = options.max_workers {
        args.push("--max-workers".to_owned());
        args.push(workers.to_string());
    }
    if options.bundle_mode == BundleMode::Production {
        args.push("--no-dev".to_owned());
    }
    if options.minify == MinifyPolicy::Minify {
        args.push("--minify".to_owned());
    }
    match options.host_mode {
        MetroHostMode::Lan => args.push("--lan".to_owned()),
        MetroHostMode::Localhost => args.push("--localhost".to_owned()),
        MetroHostMode::Tunnel => {
            args.push("--tunnel".to_owned());
            if let Some(provider) = &options.tunnel_provider {
                args.push(provider.clone());
            }
        }
    }
    if options.network_mode == NetworkMode::Offline {
        args.push("--offline".to_owned());
    }
    if options.transport == TransportScheme::Https {
        args.push("--https".to_owned());
    }
    if let Some(scheme) = &options.scheme {
        args.push("--scheme".to_owned());
        args.push(scheme.clone());
    }

    let env_overrides = BTreeMap::from([(
        "REACT_NATIVE_PACKAGER_HOSTNAME".to_owned(),
        advertise_host.to_owned(),
    )]);

    DevServerPlan {
        program: node_bin.to_path_buf(),
        args,
        cwd: options.project_dir.clone(),
        env_overrides,
        advertise_host: advertise_host.to_owned(),
        port: options.port,
    }
}

fn plan_bare_rn_dev_server(
    node_bin: &Path,
    options: &StartOptions,
    advertise_host: &str,
) -> DevServerPlan {
    let cli_script = resolve_node_cli_script(&options.project_dir, "react-native/cli.js");
    let mut args = vec![
        cli_script.to_string_lossy().into_owned(),
        "start".to_owned(),
        "--port".to_owned(),
        options.port.to_string(),
    ];
    if options.cache_reset == CacheResetPolicy::Clear {
        args.push("--reset-cache".to_owned());
    }
    if let Some(workers) = options.max_workers {
        args.push("--max-workers".to_owned());
        args.push(workers.to_string());
    }
    let env_overrides = BTreeMap::from([(
        "REACT_NATIVE_PACKAGER_HOSTNAME".to_owned(),
        advertise_host.to_owned(),
    )]);
    DevServerPlan {
        program: node_bin.to_path_buf(),
        args,
        cwd: options.project_dir.clone(),
        env_overrides,
        advertise_host: advertise_host.to_owned(),
        port: options.port,
    }
}

const MAX_EXPO_BONJOUR_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_BONJOUR_SERVICE_NAME_BYTES: usize = 63;
const MAX_BONJOUR_TXT_VALUE_BYTES: usize = 255;

#[derive(Debug, Default, PartialEq, Eq)]
struct ExpoBonjourMetadata {
    service_name: String,
    name: Option<String>,
    slug: Option<String>,
    ios_bundle_identifier: Option<String>,
    android_package: Option<String>,
}

fn truncate_utf8_bytes(raw: &str, max_bytes: usize) -> &str {
    if raw.len() <= max_bytes {
        return raw;
    }
    let mut end = 0;
    for (idx, ch) in raw.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    raw.get(..end).unwrap_or("")
}

fn project_basename(project_dir: &Path) -> Option<String> {
    project_dir
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .or_else(|| {
            std::fs::canonicalize(project_dir)
                .ok()
                .and_then(|abs| abs.file_name().and_then(|n| n.to_str()).map(str::to_owned))
        })
}

fn sanitize_bonjour_service_name(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return fallback.to_owned();
    }
    let prefixed;
    let candidate = if trimmed.starts_with('-') {
        prefixed = format!("{fallback}-{trimmed}");
        prefixed.as_str()
    } else {
        trimmed
    };
    truncate_utf8_bytes(candidate, MAX_BONJOUR_SERVICE_NAME_BYTES).to_owned()
}

fn sanitize_bonjour_txt_value(raw: &str) -> Option<String> {
    let cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bounded = truncate_utf8_bytes(trimmed, MAX_BONJOUR_TXT_VALUE_BYTES);
    (!bounded.is_empty()).then(|| bounded.to_owned())
}

fn nitro_bonjour_service_name(project_dir: &Path) -> String {
    let owned_name = project_basename(project_dir);
    sanitize_bonjour_service_name(owned_name.as_deref().unwrap_or(""), "NitroUI")
}

fn apply_expo_config_json(meta: &mut ExpoBonjourMetadata, doc: &serde_json::Value) {
    let sanitized_str = |val: Option<&serde_json::Value>| {
        val.and_then(serde_json::Value::as_str)
            .and_then(sanitize_bonjour_txt_value)
    };
    if meta.name.is_none() {
        meta.name = sanitized_str(doc.get("name"));
    }
    if meta.slug.is_none() {
        meta.slug = sanitized_str(doc.get("slug"));
    }
    if meta.ios_bundle_identifier.is_none() {
        meta.ios_bundle_identifier =
            sanitized_str(doc.get("ios").and_then(|ios| ios.get("bundleIdentifier")));
    }
    if meta.android_package.is_none() {
        meta.android_package = sanitized_str(doc.get("android").and_then(|and| and.get("package")));
    }
}

/// `expo config` running in the background. Dropping it stops the process.
#[derive(Debug)]
struct ExpoConfigRead {
    process: ManagedChild,
    stdout: thread::JoinHandle<Vec<u8>>,
}

impl ExpoConfigRead {
    fn start(project_dir: &Path, node_bin: Option<&Path>) -> Option<Self> {
        let node = node_bin?;
        let cli_script = resolve_node_cli_script(project_dir, "expo/bin/cli");
        if !cli_script.is_file() {
            return None;
        }
        let mut cmd = Command::new(node);
        cmd.arg(&cli_script)
            .args(["config", "--type", "public", "--json"])
            .current_dir(project_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut process = ManagedChild::spawn(&mut cmd).ok()?;
        let pipe = process.child.stdout.take()?;
        let stdout = thread::spawn(move || {
            let mut bytes = Vec::new();
            let limit = MAX_EXPO_BONJOUR_CONFIG_BYTES.saturating_add(1);
            drop(pipe.take(limit).read_to_end(&mut bytes));
            bytes
        });
        Some(Self { process, stdout })
    }

    fn finish(mut self) -> Option<serde_json::Value> {
        let bytes = self.stdout.join().ok()?;
        let status = retry_interrupted(|| self.process.child.wait()).ok()?;
        if !status.success() || bytes.len() > usize::try_from(MAX_EXPO_BONJOUR_CONFIG_BYTES).ok()? {
            return None;
        }
        serde_json::from_slice(&bytes).ok()
    }
}

/// Starts reading the Expo config that [`spawn_bonjour_advertiser`] needs, when it will advertise.
fn read_bonjour_expo_config(
    kind: ProjectKind,
    project_dir: &Path,
    node_bin: Option<&Path>,
    env: &EnvSnapshot,
) -> Option<ExpoConfigRead> {
    if kind != ProjectKind::Expo || !cfg!(target_os = "linux") {
        return None;
    }
    find_executable_in_env(env, "avahi-publish-service")?;
    ExpoConfigRead::start(project_dir, node_bin)
}

fn read_expo_app_json_config(project_dir: &Path) -> Option<serde_json::Value> {
    let app_json = project_dir.join("app.json");
    let file = File::open(app_json).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_EXPO_BONJOUR_CONFIG_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > usize::try_from(MAX_EXPO_BONJOUR_CONFIG_BYTES).ok()? {
        return None;
    }
    let doc: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    Some(doc.get("expo").cloned().unwrap_or(doc))
}

fn resolve_expo_bonjour_metadata(
    project_dir: &Path,
    config: Option<ExpoConfigRead>,
    bundle_id_override: Option<&str>,
) -> ExpoBonjourMetadata {
    let mut meta = ExpoBonjourMetadata {
        ios_bundle_identifier: bundle_id_override.and_then(sanitize_bonjour_txt_value),
        ..ExpoBonjourMetadata::default()
    };
    if let Some(cfg) = config.and_then(ExpoConfigRead::finish) {
        apply_expo_config_json(&mut meta, &cfg);
    }
    if (meta.name.is_none()
        || meta.slug.is_none()
        || meta.ios_bundle_identifier.is_none()
        || meta.android_package.is_none())
        && let Some(cfg) = read_expo_app_json_config(project_dir)
    {
        apply_expo_config_json(&mut meta, &cfg);
    }
    let project_ios = project_dir.join("ios");
    if (meta.ios_bundle_identifier.is_none() || meta.name.is_none())
        && project_ios.is_dir()
        && let Ok(target) = discover_ios_app_target(&project_ios, None, None, "15.1")
    {
        if meta.ios_bundle_identifier.is_none() {
            meta.ios_bundle_identifier = sanitize_bonjour_txt_value(&target.bundle_id);
        }
        if meta.name.is_none() {
            meta.name = sanitize_bonjour_txt_value(&target.app_name);
        }
    }
    let base_name = project_basename(project_dir);
    let raw_service = meta
        .name
        .as_deref()
        .or(meta.slug.as_deref())
        .or(base_name.as_deref())
        .unwrap_or("");
    meta.service_name = sanitize_bonjour_service_name(raw_service, "Expo");
    meta
}

fn ipv4_mdns_hostname(advertise_host: &str) -> Option<(String, String)> {
    let ip = advertise_host.trim().parse::<Ipv4Addr>().ok()?;
    if ip.is_loopback() {
        return None;
    }
    let ip_str = ip.to_string();
    let host_label = ip_str.replace('.', "-");
    Some((format!("xdev-{host_label}.local"), ip_str))
}

fn build_bonjour_publish_args(
    kind: ProjectKind,
    project_dir: &Path,
    port: u16,
    expo_config: Option<ExpoConfigRead>,
    mdns_host: Option<&str>,
    bundle_id_override: Option<&str>,
) -> Option<(Vec<String>, Option<String>)> {
    match kind {
        ProjectKind::NitroUi => Some((
            vec![
                "-f".to_owned(),
                nitro_bonjour_service_name(project_dir),
                "_nitroui._tcp".to_owned(),
                port.to_string(),
            ],
            None,
        )),
        ProjectKind::Expo => {
            let meta = resolve_expo_bonjour_metadata(project_dir, expo_config, bundle_id_override);
            let effective_bundle_id = meta.ios_bundle_identifier.clone();
            let mut args = vec!["-f".to_owned()];
            if let Some(host) = mdns_host {
                args.push("-H".to_owned());
                args.push(host.to_owned());
            }
            args.push(meta.service_name);
            args.push("_expo._tcp".to_owned());
            args.push(port.to_string());
            for (key, value) in [
                ("name", meta.name),
                ("slug", meta.slug),
                ("iosBundleIdentifier", meta.ios_bundle_identifier),
                ("androidPackage", meta.android_package),
            ] {
                if let Some(val) = value {
                    args.push(format!("{key}={val}"));
                }
            }
            Some((args, effective_bundle_id))
        }
        ProjectKind::BareReactNative
        | ProjectKind::SwiftPackage
        | ProjectKind::XcodeProject
        | ProjectKind::Flutter
        | ProjectKind::KotlinMultiplatform
        | ProjectKind::RustIos
        | ProjectKind::DotnetIos => None,
    }
}

fn disable_expo_js_bonjour_if_avahi_available(
    plan: &mut DevServerPlan,
    kind: ProjectKind,
    env: &EnvSnapshot,
) {
    if kind == ProjectKind::Expo
        && cfg!(target_os = "linux")
        && find_executable_in_env(env, "avahi-publish-service").is_some()
    {
        plan.env_overrides
            .insert("EXPO_UNSTABLE_BONJOUR".to_owned(), "0".to_owned());
    }
}

fn probe_watchman_health(watchman_bin: &Path, timeout: Duration) -> Option<String> {
    let mut cmd = Command::new(watchman_bin);
    cmd.args(["--no-pretty", "watch-list"]);
    let Ok(run) = run_captured(&mut cmd, timeout, &mut |_| {}) else {
        return Some("host watchman is unavailable".to_owned());
    };
    let Some(status) = run.status else {
        return Some("host watchman timed out".to_owned());
    };
    if !status.success() {
        return Some("host watchman is unavailable".to_owned());
    }
    let out = String::from_utf8_lossy(&run.stdout).to_ascii_lowercase();
    let err = String::from_utf8_lossy(&run.stderr).to_ascii_lowercase();
    let unhealthy = ["\"error\"", "poison", "inotify", "unable to talk"]
        .iter()
        .any(|needle| out.contains(needle) || err.contains(needle));
    unhealthy.then(|| "host watchman reported an inotify or daemon error".to_owned())
}

fn diagnose_watchman_bypass_reason(watchman_bin: &Path, timeout: Duration) -> Option<String> {
    probe_watchman_health(watchman_bin, timeout)
}

fn prepend_path_override(plan: &mut DevServerPlan, dir: &Path, env: &EnvSnapshot) {
    let existing = plan
        .env_overrides
        .get("PATH")
        .map_or(env.path.as_str(), String::as_str);
    let combined = if existing.is_empty() {
        dir.to_string_lossy().into_owned()
    } else {
        format!("{}:{existing}", dir.display())
    };
    plan.env_overrides.insert("PATH".to_owned(), combined);
}

fn write_watchman_bypass_shim(project_dir: &Path, env: &EnvSnapshot) -> Result<PathBuf, XdevError> {
    let build_root = SafeOutputRoot::open_or_create(&resolve_build_root(project_dir, env))?;
    let shim_root = build_root.open_subdir(Path::new("shims/no-watchman"))?;
    let shim_path = shim_root.path().join("watchman");
    shim_root.write_if_changed(&shim_path, b"#!/bin/sh\nexit 1\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&shim_path, std::fs::Permissions::from_mode(0o755))
            .map_err(|err| XdevError::io(&shim_path, &err))?;
    }
    Ok(shim_root.path().to_path_buf())
}

fn bypass_unhealthy_watchman_if_needed(
    plan: &mut DevServerPlan,
    kind: ProjectKind,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    stderr: &mut dyn Write,
) {
    if !matches!(kind, ProjectKind::Expo | ProjectKind::BareReactNative)
        || probe.host != HostPlatform::Linux
    {
        return;
    }
    let Some(watchman_bin) = find_executable_in_env(env, "watchman") else {
        return;
    };
    let Some(reason) = diagnose_watchman_bypass_reason(&watchman_bin, WATCHMAN_PROBE_TIMEOUT)
    else {
        return;
    };
    if let Ok(shim_dir) = write_watchman_bypass_shim(&plan.cwd, env) {
        prepend_path_override(plan, &shim_dir, env);
        drop(writeln!(
            stderr,
            "note: bypassing host watchman ({reason}); using Metro's built-in file watcher"
        ));
    }
}

fn spawn_avahi_child(avahi: &Path, args: &[String]) -> Option<ManagedChild> {
    let mut cmd = Command::new(avahi);
    cmd.args(args).stdout(Stdio::null()).stderr(Stdio::null());
    ManagedChild::spawn(&mut cmd).ok()
}

fn spawn_bonjour_advertiser(
    kind: ProjectKind,
    project_dir: &Path,
    port: u16,
    expo_config: Option<ExpoConfigRead>,
    advertise_host: &str,
    bundle_id_override: Option<&str>,
    env: &EnvSnapshot,
) -> (Vec<ManagedChild>, Option<String>) {
    if !cfg!(target_os = "linux") {
        return (Vec::new(), None);
    }
    let Some(avahi) = find_executable_in_env(env, "avahi-publish-service") else {
        return (Vec::new(), None);
    };
    let mut children = Vec::new();
    let mut mdns_host_owned = None;
    if kind == ProjectKind::Expo
        && let Some((host, ipv4)) = ipv4_mdns_hostname(advertise_host)
    {
        let addr_args = [
            "-a".to_owned(),
            "-f".to_owned(),
            "-R".to_owned(),
            host.clone(),
            ipv4,
        ];
        if let Some(addr_child) = spawn_avahi_child(&avahi, &addr_args) {
            children.push(addr_child);
            mdns_host_owned = Some(host);
        }
    }
    let Some((svc_args, bundle_id)) = build_bonjour_publish_args(
        kind,
        project_dir,
        port,
        expo_config,
        mdns_host_owned.as_deref(),
        bundle_id_override,
    ) else {
        return (Vec::new(), None);
    };
    let Some(svc_child) = spawn_avahi_child(&avahi, &svc_args) else {
        return (Vec::new(), None);
    };
    children.push(svc_child);
    (children, bundle_id)
}

fn plan_nitro_ui_dev_server(
    bun_bin: &Path,
    options: &StartOptions,
    advertise_host: &str,
) -> DevServerPlan {
    let args = vec![
        "run".to_owned(),
        "nitro-ui".to_owned(),
        "start".to_owned(),
        "--root".to_owned(),
        options.project_dir.to_string_lossy().into_owned(),
    ];
    DevServerPlan {
        program: bun_bin.to_path_buf(),
        args,
        cwd: options.project_dir.clone(),
        env_overrides: BTreeMap::new(),
        advertise_host: advertise_host.to_owned(),
        port: options.port,
    }
}

fn require_bin<'a>(candidate: Option<&'a Path>, name: &str) -> Result<&'a Path, XdevError> {
    candidate.ok_or_else(|| {
        XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("`{name}` not found on PATH (required for dev server)"),
        )
    })
}

#[cfg(test)]
mod tests {
    use xdev_core::cli::{Command, parse_command};

    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn plans_expo_bare_rn_and_nitro_ui_dev_servers() {
        let Command::Start(opts) = parse_command(
            &args(&[
                "start",
                "--dev-client",
                "--localhost",
                "--clear",
                "-p",
                "8085",
            ]),
            Path::new("/app"),
        )
        .unwrap() else {
            panic!("expected Start");
        };

        let expo_plan = plan_linux_dev_server(
            ProjectKind::Expo,
            &opts,
            Some(Path::new("/usr/bin/node")),
            None,
            "127.0.0.1",
        )
        .unwrap();
        assert_eq!(expo_plan.port, 8085);
        assert!(expo_plan.args.contains(&"--dev-client".to_owned()));
        assert!(expo_plan.args.contains(&"--localhost".to_owned()));
        assert_eq!(
            expo_plan
                .env_overrides
                .get("REACT_NATIVE_PACKAGER_HOSTNAME")
                .map(String::as_str),
            Some("127.0.0.1")
        );

        let nitro_plan = plan_linux_dev_server(
            ProjectKind::NitroUi,
            &opts,
            None,
            Some(Path::new("/usr/bin/bun")),
            "127.0.0.1",
        )
        .unwrap();
        assert_eq!(nitro_plan.program, PathBuf::from("/usr/bin/bun"));
        assert!(nitro_plan.args.contains(&"nitro-ui".to_owned()));
    }

    #[test]
    fn respects_explicit_packager_hostname_override() {
        let env = EnvSnapshot {
            packager_hostname: Some("192.168.1.42".to_owned()),
            ..EnvSnapshot::default()
        };
        assert_eq!(
            resolve_advertise_host(MetroHostMode::Localhost, &env),
            "192.168.1.42"
        );
    }

    #[test]
    fn gates_expo_dev_client_flag_by_manifest_capability() {
        let Command::RunIos(run_opts) =
            parse_command(&args(&["run:ios", "--simulator"]), Path::new("/app")).unwrap()
        else {
            panic!("expected RunIos");
        };
        let without_dev_client = start_options_from_run_ios(&run_opts, false);
        assert_eq!(
            without_dev_client.runtime_target,
            StartRuntimeTarget::Default
        );
        let plan_default = plan_linux_dev_server(
            ProjectKind::Expo,
            &without_dev_client,
            Some(Path::new("/usr/bin/node")),
            None,
            "192.168.1.42",
        )
        .unwrap();
        assert!(!plan_default.args.contains(&"--dev-client".to_owned()));

        let with_dev_client = start_options_from_run_ios(&run_opts, true);
        assert_eq!(
            with_dev_client.runtime_target,
            StartRuntimeTarget::DevClient
        );
        let plan_dc = plan_linux_dev_server(
            ProjectKind::Expo,
            &with_dev_client,
            Some(Path::new("/usr/bin/node")),
            None,
            "192.168.1.42",
        )
        .unwrap();
        assert!(plan_dc.args.contains(&"--dev-client".to_owned()));
    }

    #[test]
    fn probe_requires_the_marker_in_the_body_and_never_echoes_untrusted_text() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0; 256];
            let bytes = socket.read(&mut request).unwrap();
            assert!(bytes > 0);
            socket
                .write_all(
                    b"HTTP/1.1 200 token=hidden\r\nX-Test: packager-status:running\r\n\r\nwarming",
                )
                .unwrap();
        });
        let result = probe_metro_status(port, Duration::from_secs(2));
        assert_eq!(
            result,
            MetroStatusProbe::ListeningOther("HTTP/1.1 200".to_owned())
        );
        server.join().unwrap();
    }

    #[test]
    fn owner_pipe_eof_stops_the_group_without_running_the_rust_destructor() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut cmd = std::process::Command::new("/bin/sleep");
        cmd.current_dir(dir.path()).arg("10");
        let mut child = ManagedChild::spawn(&mut cmd).unwrap();
        drop(child.leader.stdin.take());
        let start = Instant::now();
        let status = child.child.wait().unwrap();
        assert!(!status.success());
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn dropping_the_group_closes_inherited_pipes_even_after_the_launcher_exits() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.current_dir(dir.path())
            .args(["-c", "/bin/sleep 15 & echo ready"])
            .stdout(Stdio::piped());
        let mut child = ManagedChild::spawn(&mut cmd).unwrap();
        let mut pipe = child.child.stdout.take().unwrap();
        assert!(child.child.wait().unwrap().success());
        drop(child);
        let mut text = String::new();
        let start = Instant::now();
        pipe.read_to_string(&mut text).unwrap();
        assert_eq!(text, "ready\n");
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn probe_metro_status_detects_ready_other_and_not_listening() {
        use std::net::TcpListener;

        let ready_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ready_port = ready_listener.local_addr().unwrap().port();
        let h1 = thread::spawn(move || {
            if let Ok((mut sock, _)) = ready_listener.accept() {
                let mut req = [0u8; 256];
                let _ = sock.read(&mut req).ok();
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 23\r\nConnection: close\r\n\r\npackager-status:running",
                    )
                    .ok();
            }
        });
        assert_eq!(
            probe_metro_status(ready_port, Duration::from_millis(400)),
            MetroStatusProbe::Ready
        );
        h1.join().unwrap();

        let other_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let other_port = other_listener.local_addr().unwrap().port();
        let h2 = thread::spawn(move || {
            if let Ok((mut sock, _)) = other_listener.accept() {
                let mut req = [0u8; 256];
                let _ = sock.read(&mut req).ok();
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 8\r\nConnection: close\r\n\r\nstarting",
                    )
                    .ok();
            }
        });
        assert_eq!(
            probe_metro_status(other_port, Duration::from_millis(400)),
            MetroStatusProbe::ListeningOther("HTTP/1.1 503".to_owned())
        );
        h2.join().unwrap();

        let unused = TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_port = unused.local_addr().unwrap().port();
        drop(unused);
        assert_eq!(
            probe_metro_status(dead_port, Duration::from_millis(200)),
            MetroStatusProbe::NotListening
        );
    }

    #[cfg(unix)]
    #[test]
    fn managed_dev_server_waits_for_status_ready_and_cleans_up_on_drop() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv_handle = thread::spawn(move || {
            for req_idx in 0..4 {
                let Ok((mut sock, _)) = listener.accept() else {
                    break;
                };
                let mut req = [0u8; 256];
                let _ = sock.read(&mut req).ok();
                let resp: &[u8] = if req_idx == 0 {
                    b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\nwarming"
                } else {
                    b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\npackager-status:running"
                };
                let _ = sock.write_all(resp).ok();
                if req_idx > 0 {
                    break;
                }
            }
        });

        let dir = tempfile::TempDir::new().unwrap();
        let plan = DevServerPlan {
            program: PathBuf::from("/bin/sh"),
            args: args(&["-c", "sleep 30"]),
            cwd: dir.path().to_path_buf(),
            env_overrides: BTreeMap::new(),
            advertise_host: "127.0.0.1".to_owned(),
            port,
        };
        let mut server = ManagedDevServer::spawn_background(&plan, true).unwrap();
        server
            .wait_until_ready(
                ProjectKind::Expo,
                Duration::from_secs(3),
                Duration::from_millis(25),
            )
            .unwrap();
        drop(server);
        srv_handle.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn managed_dev_server_fails_fast_on_early_exit_and_times_out_cleanly() {
        use std::net::TcpListener;

        let dir = tempfile::TempDir::new().unwrap();
        let dead_port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };

        let fail_plan = DevServerPlan {
            program: PathBuf::from("/bin/sh"),
            args: args(&["-c", "exit 42"]),
            cwd: dir.path().to_path_buf(),
            env_overrides: BTreeMap::new(),
            advertise_host: "127.0.0.1".to_owned(),
            port: dead_port,
        };
        let mut early = ManagedDevServer::spawn_background(&fail_plan, true).unwrap();
        let err = early
            .wait_until_ready(
                ProjectKind::Expo,
                Duration::from_secs(10),
                Duration::from_millis(50),
            )
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::IoError);
        assert!(err.message().contains("exited with status"));
        assert!(err.message().contains("42"));

        let slow_plan = DevServerPlan {
            program: PathBuf::from("/bin/sh"),
            args: args(&["-c", "sleep 30"]),
            cwd: dir.path().to_path_buf(),
            env_overrides: BTreeMap::new(),
            advertise_host: "127.0.0.1".to_owned(),
            port: dead_port,
        };
        let mut timeout_srv = ManagedDevServer::spawn_background(&slow_plan, true).unwrap();
        let t_err = timeout_srv
            .wait_until_ready(
                ProjectKind::Expo,
                Duration::from_millis(220),
                Duration::from_millis(30),
            )
            .unwrap_err();
        assert_eq!(t_err.code(), ErrorCode::IoError);
        assert!(t_err.message().contains("timed out"));
    }

    #[test]
    fn nitro_bonjour_service_name_handles_normal_leading_dash_and_root() {
        assert_eq!(
            nitro_bonjour_service_name(Path::new("/tmp/apps/example")),
            "example"
        );
        assert_eq!(
            nitro_bonjour_service_name(Path::new("/tmp/apps/-demo")),
            "NitroUI--demo"
        );
        assert_eq!(nitro_bonjour_service_name(Path::new("/")), "NitroUI");
    }

    #[cfg(target_os = "linux")]
    fn write_recording_avahi(bin_dir: &Path, calls_dir: &Path) {
        use std::os::unix::fs::PermissionsExt as _;

        std::fs::create_dir_all(calls_dir).unwrap();
        let avahi = bin_dir.join("avahi-publish-service");
        let quoted_dir = format!("'{}'", calls_dir.to_string_lossy().replace('\'', "'\\''"));
        let script = format!(
            "#!/bin/sh\nout={quoted_dir}/call-$$.args\nprintf '%s\\n' \"$@\" > \"$out.tmp\"\nmv \"$out.tmp\" \"$out\"\nexec /bin/sleep 30\n"
        );
        std::fs::write(&avahi, script).unwrap();
        std::fs::set_permissions(&avahi, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn collect_recorded_avahi_calls(calls_dir: &Path) -> Vec<Vec<String>> {
        let Ok(entries) = std::fs::read_dir(calls_dir) else {
            return Vec::new();
        };
        let mut calls = Vec::new();
        for path in entries.flatten().map(|e| e.path()) {
            let is_args = path.extension().and_then(|e| e.to_str()) == Some("args");
            if let Some(content) = is_args
                .then(|| std::fs::read_to_string(&path).ok())
                .flatten()
                .filter(|c| !c.is_empty())
            {
                calls.push(content.lines().map(str::to_owned).collect());
            }
        }
        calls.sort();
        calls
    }

    #[cfg(target_os = "linux")]
    fn wait_for_avahi_calls(calls_dir: &Path, expected_count: usize) -> Vec<Vec<String>> {
        for _ in 0..50 {
            let calls = collect_recorded_avahi_calls(calls_dir);
            if calls.len() >= expected_count {
                return calls;
            }
            thread::sleep(Duration::from_millis(40));
        }
        Vec::new()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spawns_bonjour_advertiser_for_nitro_ui_when_avahi_present() {
        let dir = tempfile::TempDir::new().unwrap();
        let proj = dir.path().join("example");
        let bin_dir = dir.path().join("bin");
        let empty_bin = dir.path().join("empty-bin");
        let calls_dir = dir.path().join("avahi-calls");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&empty_bin).unwrap();
        write_recording_avahi(&bin_dir, &calls_dir);

        let env_with_avahi = EnvSnapshot {
            path: bin_dir.to_string_lossy().into_owned(),
            ..EnvSnapshot::default()
        };
        let env_without_avahi = EnvSnapshot {
            path: empty_bin.to_string_lossy().into_owned(),
            ..EnvSnapshot::default()
        };

        assert!(
            spawn_bonjour_advertiser(
                ProjectKind::BareReactNative,
                &proj,
                8081,
                None,
                "192.168.10.210",
                None,
                &env_with_avahi
            )
            .0
            .is_empty()
        );
        assert!(
            spawn_bonjour_advertiser(
                ProjectKind::NitroUi,
                &proj,
                8081,
                None,
                "192.168.10.210",
                None,
                &env_without_avahi
            )
            .0
            .is_empty()
        );

        let (guards, _) = spawn_bonjour_advertiser(
            ProjectKind::NitroUi,
            &proj,
            8081,
            None,
            "192.168.10.210",
            None,
            &env_with_avahi,
        );
        assert_eq!(guards.len(), 1);
        assert_eq!(
            wait_for_avahi_calls(&calls_dir, 1),
            vec![vec!["-f", "example", "_nitroui._tcp", "8081"]]
        );
        drop(guards);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spawns_bonjour_advertiser_for_expo_with_ipv4_host_and_bundle_override() {
        let dir = tempfile::TempDir::new().unwrap();
        let expo_proj = dir.path().join("expo-demo");
        let bin_dir = dir.path().join("bin");
        let calls_dir = dir.path().join("avahi-calls");
        std::fs::create_dir_all(&expo_proj).unwrap();
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::write(
            expo_proj.join("app.json"),
            r#"{"expo":{"name":"My App","slug":"my-app","ios":{"bundleIdentifier":"com.example.myapp"},"android":{"package":"com.example.myapp"}}}"#,
        )
        .unwrap();
        write_recording_avahi(&bin_dir, &calls_dir);
        let env_with_avahi = EnvSnapshot {
            path: bin_dir.to_string_lossy().into_owned(),
            ..EnvSnapshot::default()
        };

        let (guards, effective_id) = spawn_bonjour_advertiser(
            ProjectKind::Expo,
            &expo_proj,
            8081,
            None,
            "192.168.10.210",
            Some("XTL-TEAM123.com.example.myapp"),
            &env_with_avahi,
        );
        assert_eq!(guards.len(), 2);
        assert_eq!(
            effective_id.as_deref(),
            Some("XTL-TEAM123.com.example.myapp")
        );
        assert_eq!(
            wait_for_avahi_calls(&calls_dir, 2),
            vec![
                vec![
                    "-a",
                    "-f",
                    "-R",
                    "xdev-192-168-10-210.local",
                    "192.168.10.210"
                ],
                vec![
                    "-f",
                    "-H",
                    "xdev-192-168-10-210.local",
                    "My App",
                    "_expo._tcp",
                    "8081",
                    "name=My App",
                    "slug=my-app",
                    "iosBundleIdentifier=XTL-TEAM123.com.example.myapp",
                    "androidPackage=com.example.myapp",
                ],
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn expo_dev_client_holds_metro_during_usb_install_and_drops_it_on_failure() {
        use crate::test_support::make_executable;
        use std::fs;

        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let app = root.join("Client.app");
        fs::create_dir(&app).unwrap();
        fs::write(
            app.join("Info.plist"),
            r#"<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>dev.example.client</string>
<key>CFBundleExecutable</key><string>Client</string></dict></plist>"#,
        )
        .unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .unwrap()
            .port();
        let Command::RunIos(mut options) =
            parse_command(&args(&["run:ios", "--port", &port.to_string()]), root).unwrap()
        else {
            panic!("expected run:ios options");
        };
        let gate = format!("build/shims/metro-gate/held-{port}.log");
        let xtool = root.join("xtool");
        let script = format!(
            "#!/bin/sh
if test -f {gate}; then echo held; else echo absent; fi > observed
echo 'Error: invalid Info.plist' >&2
exit 1
"
        );
        fs::write(&xtool, script).unwrap();
        make_executable(&xtool).unwrap();
        let probe = ToolchainProbe {
            xtool_bin: Some(xtool),
            node_bin: Some(PathBuf::from("/bin/false")),
            ..test_probe_with_socket(root.join("sock"))
        };
        let env = EnvSnapshot {
            xdg_cache_home: Some(root.join("cache")),
            packager_hostname: Some("127.0.0.1".to_owned()),
            xdev_build_dir: Some(root.join("build")),
            ..EnvSnapshot::default()
        };
        for (format, bundler, observed) in [
            (OutputFormat::Human, BundlerPolicy::Start, "held"),
            (OutputFormat::Json, BundlerPolicy::Start, "absent"),
            (OutputFormat::Human, BundlerPolicy::Skip, "absent"),
        ] {
            options.output_format = format;
            options.bundler = bundler;
            let err = run_dev_client_fast_path(
                ProjectKind::Expo,
                &app,
                &options,
                &probe,
                &env,
                None,
                &mut Vec::new(),
            )
            .unwrap_err();
            assert!(err.message().contains("xtool install failed"), "{err}");
            assert_eq!(
                fs::read_to_string(root.join("observed")).unwrap().trim(),
                observed
            );
            assert!(!root.join(&gate).exists());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn start_launches_metro_while_the_expo_config_is_read() {
        use crate::test_support::make_executable;

        let dir = tempfile::TempDir::new().unwrap();
        let proj = dir.path().join("proj");
        let bin_dir = dir.path().join("bin");
        let calls_dir = dir.path().join("calls");
        std::fs::create_dir_all(proj.join("node_modules/expo/bin")).unwrap();
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::write(proj.join("node_modules/expo/bin/cli"), "// cli\n").unwrap();
        write_recording_avahi(&bin_dir, &calls_dir);
        // The config is answered only once Metro runs, and Metro exits once it is advertised.
        let node = bin_dir.join("node");
        std::fs::write(
            &node,
            r#"#!/bin/sh
PATH=/usr/bin:/bin
wait_for() { n=0; while ! ls $1 >/dev/null 2>&1; do n=$((n+1)); [ $n -lt 200 ] || exit 9; sleep 0.05; done; }
if [ "$2" = config ]; then
  wait_for metro-started
  echo '{"name":"Read During Start"}'
  exit 0
fi
: > metro-started
wait_for '../calls/*.args'
exit 7
"#,
        )
        .unwrap();
        make_executable(&node).unwrap();
        let env = EnvSnapshot {
            path: bin_dir.to_string_lossy().into_owned(),
            packager_hostname: Some("127.0.0.1".to_owned()),
            xdev_build_dir: Some(dir.path().join("build")),
            ..EnvSnapshot::default()
        };
        let probe = ToolchainProbe {
            node_bin: Some(node),
            ..test_probe_with_socket(dir.path().join("sock"))
        };
        let args = args(&["start", "--port", "18099", "--json"]);
        let Ok(Command::Start(options)) = parse_command(&args, &proj) else {
            panic!("expected start options");
        };

        let code = run_linux_start(
            ProjectKind::Expo,
            &options,
            &probe,
            &env,
            None,
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(code, 7, "Metro's exit code is passed on");
        let calls = collect_recorded_avahi_calls(&calls_dir);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0][1], "Read During Start");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spawns_bonjour_advertiser_for_expo_loopback_omits_mdns_host() {
        let dir = tempfile::TempDir::new().unwrap();
        let expo_proj = dir.path().join("expo-demo");
        let bin_dir = dir.path().join("bin");
        let calls_dir = dir.path().join("avahi-loopback");
        std::fs::create_dir_all(&expo_proj).unwrap();
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::write(
            expo_proj.join("app.json"),
            r#"{"expo":{"name":"My App","slug":"my-app","ios":{"bundleIdentifier":"com.example.myapp"}}}"#,
        )
        .unwrap();
        write_recording_avahi(&bin_dir, &calls_dir);
        let env_with_avahi = EnvSnapshot {
            path: bin_dir.to_string_lossy().into_owned(),
            ..EnvSnapshot::default()
        };

        let (guards, _) = spawn_bonjour_advertiser(
            ProjectKind::Expo,
            &expo_proj,
            8081,
            None,
            "127.0.0.1",
            None,
            &env_with_avahi,
        );
        assert_eq!(guards.len(), 1);
        assert_eq!(
            wait_for_avahi_calls(&calls_dir, 1),
            vec![vec![
                "-f",
                "My App",
                "_expo._tcp",
                "8081",
                "name=My App",
                "slug=my-app",
                "iosBundleIdentifier=com.example.myapp",
            ]]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn disable_expo_js_bonjour_sets_env_only_for_expo_with_avahi() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::TempDir::new().unwrap();
        let bin_dir = dir.path().join("bin");
        let empty_bin = dir.path().join("empty");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&empty_bin).unwrap();
        let avahi = bin_dir.join("avahi-publish-service");
        std::fs::write(&avahi, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&avahi, std::fs::Permissions::from_mode(0o755)).unwrap();

        let env_with = EnvSnapshot {
            path: bin_dir.to_string_lossy().into_owned(),
            ..EnvSnapshot::default()
        };
        let env_without = EnvSnapshot {
            path: empty_bin.to_string_lossy().into_owned(),
            ..EnvSnapshot::default()
        };
        let base_plan = DevServerPlan {
            program: PathBuf::from("/usr/bin/node"),
            args: Vec::new(),
            cwd: dir.path().to_path_buf(),
            env_overrides: BTreeMap::new(),
            advertise_host: "192.168.1.50".to_owned(),
            port: 8081,
        };

        let mut p1 = base_plan.clone();
        disable_expo_js_bonjour_if_avahi_available(&mut p1, ProjectKind::Expo, &env_with);
        assert_eq!(
            p1.env_overrides
                .get("EXPO_UNSTABLE_BONJOUR")
                .map(String::as_str),
            Some("0")
        );

        let mut p2 = base_plan.clone();
        disable_expo_js_bonjour_if_avahi_available(&mut p2, ProjectKind::Expo, &env_without);
        assert!(!p2.env_overrides.contains_key("EXPO_UNSTABLE_BONJOUR"));

        let mut p3 = base_plan;
        disable_expo_js_bonjour_if_avahi_available(&mut p3, ProjectKind::NitroUi, &env_with);
        assert!(!p3.env_overrides.contains_key("EXPO_UNSTABLE_BONJOUR"));
    }

    #[cfg(unix)]
    #[test]
    fn diagnose_watchman_bypass_only_triggers_for_unhealthy_daemon() {
        let dir = tempfile::TempDir::new().unwrap();
        let make_mock = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            crate::test_support::make_executable(&path).unwrap();
            path
        };

        let healthy = make_mock(
            "watchman-ok",
            "printf '%s\\n' '{\"version\":\"1\",\"roots\":[]}'",
        );
        let error_json = make_mock(
            "watchman-err",
            "printf '%s\\n' '{\"error\":\"inotify poison-opendir\"}'",
        );
        let nonzero = make_mock("watchman-fail", "exit 1");
        let slow = make_mock("watchman-slow", "sleep 2");
        let timeout = Duration::from_millis(120);

        assert!(diagnose_watchman_bypass_reason(&healthy, timeout).is_none());
        let err_reason = diagnose_watchman_bypass_reason(&error_json, timeout).unwrap();
        assert!(err_reason.contains("inotify"), "{err_reason}");
        assert!(diagnose_watchman_bypass_reason(&nonzero, timeout).is_some());
        let slow_reason = diagnose_watchman_bypass_reason(&slow, timeout).unwrap();
        assert!(slow_reason.contains("timed out"), "{slow_reason}");
    }

    #[cfg(unix)]
    #[test]
    fn write_watchman_bypass_shim_and_prepend_path_preserves_existing_path() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = crate::test_support::canonical_tempdir().unwrap();
        let proj = dir.path().join("app");
        let build_dir = dir.path().join("build");
        std::fs::create_dir_all(&proj).unwrap();
        let env = EnvSnapshot {
            path: "/usr/bin:/bin".to_owned(),
            xdev_build_dir: Some(build_dir.clone()),
            ..EnvSnapshot::default()
        };
        let shim_dir = write_watchman_bypass_shim(&proj, &env).unwrap();
        assert!(shim_dir.starts_with(&build_dir));
        let shim_bin = shim_dir.join("watchman");
        assert!(shim_bin.is_file());
        assert_ne!(
            std::fs::metadata(&shim_bin).unwrap().permissions().mode() & 0o111,
            0
        );
        let mut status = None;
        for _ in 0..10 {
            match std::process::Command::new(&shim_bin).status() {
                Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    thread::sleep(Duration::from_millis(5));
                }
                result => {
                    status = Some(result.unwrap());
                    break;
                }
            }
        }
        assert_eq!(status.unwrap().code(), Some(1));

        let mut plan = DevServerPlan {
            program: PathBuf::from("/usr/bin/node"),
            args: Vec::new(),
            cwd: proj,
            env_overrides: BTreeMap::from([("PATH".to_owned(), "/custom/bin:/usr/bin".to_owned())]),
            advertise_host: "192.168.1.50".to_owned(),
            port: 8081,
        };
        prepend_path_override(&mut plan, &shim_dir, &env);
        assert_eq!(
            plan.env_overrides.get("PATH").map(String::as_str),
            Some(format!("{}:/custom/bin:/usr/bin", shim_dir.display()).as_str())
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_expo_bonjour_metadata_prefers_expo_cli_and_falls_back_to_app_json() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::TempDir::new().unwrap();
        let proj = dir.path().join("proj");
        std::fs::create_dir_all(proj.join("node_modules/expo/bin")).unwrap();
        std::fs::write(proj.join("node_modules/expo/bin/cli"), "// cli\n").unwrap();
        std::fs::write(
            proj.join("app.json"),
            r#"{"expo":{"name":"Fallback Name","slug":"fallback-slug","android":{"package":"dev.fallback"}}}"#,
        )
        .unwrap();

        let fake_node = dir.path().join("node");
        std::fs::write(
            &fake_node,
            "#!/bin/sh\nif [ \"$2\" = \"config\" ]; then\n  printf '%s' '{\"name\":\"Config Name\",\"slug\":\"cfg-slug\",\"ios\":{\"bundleIdentifier\":\"com.cfg.app\"}}'\n  exit 0\nfi\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_node, std::fs::Permissions::from_mode(0o755)).unwrap();

        let read_config = || ExpoConfigRead::start(&proj, Some(&fake_node));
        let meta = resolve_expo_bonjour_metadata(&proj, read_config(), None);
        assert_eq!(meta.service_name, "Config Name");
        assert_eq!(meta.name.as_deref(), Some("Config Name"));
        assert_eq!(meta.slug.as_deref(), Some("cfg-slug"));
        assert_eq!(meta.ios_bundle_identifier.as_deref(), Some("com.cfg.app"));
        assert_eq!(meta.android_package.as_deref(), Some("dev.fallback"));

        let overridden =
            resolve_expo_bonjour_metadata(&proj, read_config(), Some("XTL-TEAM.com.cfg.app"));
        assert_eq!(
            overridden.ios_bundle_identifier.as_deref(),
            Some("XTL-TEAM.com.cfg.app")
        );
    }

    #[cfg(unix)]
    #[test]
    fn managed_dev_server_selects_interactive_mode_only_for_human_tty() {
        let dir = tempfile::TempDir::new().unwrap();
        let plan = DevServerPlan {
            program: PathBuf::from("/bin/sh"),
            args: args(&["-c", "sleep 30"]),
            cwd: dir.path().to_path_buf(),
            env_overrides: BTreeMap::new(),
            advertise_host: "127.0.0.1".to_owned(),
            port: 0,
        };

        let interactive = ManagedDevServer::spawn_with_tty(&plan, false, true).unwrap();
        assert!(matches!(
            interactive.child,
            Some(DevServerProcess::Interactive(_))
        ));
        drop(interactive);

        let json_mode = ManagedDevServer::spawn_with_tty(&plan, true, true).unwrap();
        assert!(matches!(
            json_mode.child,
            Some(DevServerProcess::Background(_))
        ));
        drop(json_mode);

        let non_tty = ManagedDevServer::spawn_with_tty(&plan, false, false).unwrap();
        assert!(matches!(
            non_tty.child,
            Some(DevServerProcess::Background(_))
        ));
        drop(non_tty);
    }

    #[cfg(unix)]
    fn test_probe_with_socket(sock: PathBuf) -> ToolchainProbe {
        ToolchainProbe {
            host: HostPlatform::Linux,
            swift_bin: None,
            swift_version: None,
            swift_cpp_include: None,
            xtool_bin: None,
            xtool_version: None,
            xtool_meets_floor: false,
            simctl_bin: None,
            darwin_sdk: None,
            ruby_bin: None,
            node_bin: None,
            bun_bin: None,
            usbmuxd_socket: sock,
            usbmuxd_available: false,
            issues: Vec::new(),
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn attach_nitro_dev_shims_wires_env_for_nitro_ui_only() {
        let dir = crate::test_support::canonical_tempdir().unwrap();
        let proj = dir.path().join("nitro-app");
        std::fs::create_dir_all(&proj).unwrap();
        let build_root = dir.path().join("build");
        let xdev = dir.path().join("xdev-bin");
        let env = EnvSnapshot {
            path: "/usr/bin".to_owned(),
            xdev_build_dir: Some(build_root.clone()),
            ..EnvSnapshot::default()
        };
        let probe = test_probe_with_socket(dir.path().join("absent.sock"));

        let mut expo_plan = DevServerPlan {
            program: PathBuf::from("/usr/bin/node"),
            args: Vec::new(),
            cwd: proj.clone(),
            env_overrides: BTreeMap::new(),
            advertise_host: "192.168.1.50".to_owned(),
            port: 8081,
        };
        attach_nitro_dev_shims(
            &mut expo_plan,
            ProjectKind::Expo,
            "auto",
            Some(&xdev),
            &probe,
            &env,
            &mut Vec::new(),
        );
        assert!(expo_plan.env_overrides.is_empty());

        let mut nitro_plan = DevServerPlan {
            program: PathBuf::from("/usr/bin/bun"),
            cwd: proj,
            ..expo_plan
        };
        attach_nitro_dev_shims(
            &mut nitro_plan,
            ProjectKind::NitroUi,
            "simulator",
            Some(&xdev),
            &probe,
            &env,
            &mut Vec::new(),
        );
        let shim_dir = build_root.join("shims/nitro-dev");
        assert!(
            nitro_plan.env_overrides["PATH"]
                .starts_with(&format!("{}:/usr/bin", shim_dir.display()))
        );
        assert_eq!(
            nitro_plan.env_overrides["XDEV_NITRO_SHIM_DEVICE"],
            "simulator"
        );
        assert_eq!(nitro_plan.env_overrides["XDEV_NITRO_SHIM_PORT"], "8081");
        assert!(shim_dir.join("xcrun").is_file() && shim_dir.join("plutil").is_file());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn attach_expo_dev_shims_prepends_require_and_env_for_expo_linux_only() {
        let dir = crate::test_support::canonical_tempdir().unwrap();
        let proj = dir.path().join("expo-app");
        std::fs::create_dir_all(&proj).unwrap();
        let build_root = dir.path().join("build");
        let xdev = dir.path().join("xdev-bin");
        let env = EnvSnapshot {
            path: "/usr/bin".to_owned(),
            xdev_build_dir: Some(build_root.clone()),
            ..EnvSnapshot::default()
        };
        let linux_probe = test_probe_with_socket(dir.path().join("absent.sock"));

        let base_plan = DevServerPlan {
            program: PathBuf::from("/usr/bin/node"),
            args: args(&["node_modules/expo/bin/cli", "start", "--port", "8081"]),
            cwd: proj,
            env_overrides: BTreeMap::new(),
            advertise_host: "192.168.10.210".to_owned(),
            port: 8081,
        };

        let mut expo_linux = base_plan.clone();
        attach_expo_dev_shims(
            &mut expo_linux,
            ProjectKind::Expo,
            "simulator",
            Some(&xdev),
            &linux_probe,
            &env,
            &mut Vec::new(),
        );
        let expected_bridge = build_root.join("shims/expo-dev/expo-ios-bridge.cjs");
        assert!(expected_bridge.is_file());
        assert_eq!(expo_linux.args.first().map(String::as_str), Some("-r"));
        assert_eq!(
            expo_linux.args.get(1).map(String::as_str),
            expected_bridge.to_str()
        );
        assert_eq!(
            expo_linux.args.get(2).map(String::as_str),
            Some("node_modules/expo/bin/cli")
        );
        assert_eq!(
            expo_linux.env_overrides["XDEV_EXPO_SHIM_BIN"],
            xdev.to_string_lossy()
        );
        assert_eq!(
            expo_linux.env_overrides["XDEV_EXPO_SHIM_DEVICE"],
            "simulator"
        );
        assert_eq!(expo_linux.env_overrides["XDEV_EXPO_SHIM_PORT"], "8081");

        let mut mac_probe = linux_probe.clone();
        mac_probe.host = HostPlatform::MacOs;
        for (kind, probe) in [
            (ProjectKind::NitroUi, &linux_probe),
            (ProjectKind::BareReactNative, &linux_probe),
            (ProjectKind::Expo, &mac_probe),
        ] {
            let mut plan = base_plan.clone();
            attach_expo_dev_shims(
                &mut plan,
                kind,
                "auto",
                Some(&xdev),
                probe,
                &env,
                &mut Vec::new(),
            );
            assert_eq!(plan.args, base_plan.args, "{kind:?}");
            assert!(plan.env_overrides.is_empty(), "{kind:?}");
        }
    }

    #[cfg(unix)]
    fn run_watch_filter_node_check(
        preload: &Path,
        watcher_mod: &Path,
        proj: &Path,
        build_root: &Path,
        watch_node_modules: bool,
        script: &str,
    ) {
        let mut cmd = std::process::Command::new("node");
        cmd.args(["-r"])
            .arg(preload)
            .args(["-e", script])
            .arg(watcher_mod)
            .arg(proj)
            .arg(build_root)
            .env("XDEV_METRO_WATCH_FILTER", "1")
            .env("XDEV_METRO_BUILD_DIR", build_root);
        if watch_node_modules {
            cmd.env("XDEV_WATCH_NODE_MODULES", "1");
        } else {
            cmd.env_remove("XDEV_WATCH_NODE_MODULES");
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[cfg(unix)]
    fn verify_metro_watch_filter_script(proj: &Path, build_root: &Path) {
        if !std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_ok_and(|out| out.status.success())
        {
            return;
        }
        let watcher_mod = proj.join("node_modules/@expo/metro-file-map/build/Watcher.js");
        std::fs::create_dir_all(watcher_mod.parent().unwrap()).unwrap();
        std::fs::write(
            &watcher_mod,
            "exports.Watcher = class Watcher { constructor(opts) { this.opts = opts; } };\n",
        )
        .unwrap();
        let preload = build_root.join("shims/metro-watch/metro-watch-filter.cjs");
        // The Rust plan above uses a Linux probe, but Node runs on the actual host.
        if !cfg!(target_os = "linux") {
            let passthrough_js = r"
const assert = require('assert');
const { Watcher } = require(process.argv[1]);
const opts = { rootDir: process.argv[2], ignorePatternForWatch: /foo-ignored/ };
assert.strictEqual(new Watcher(opts).opts, opts);
";
            run_watch_filter_node_check(
                &preload,
                &watcher_mod,
                proj,
                build_root,
                false,
                passthrough_js,
            );
            return;
        }
        let check_js = r"
const assert = require('assert');
const path = require('path');
const { Watcher } = require(process.argv[1]);
const [root, buildDir] = [process.argv[2], process.argv[3]];
const w = new Watcher({ rootDir: root, roots: [root], ignorePatternForWatch: /foo-ignored/ });
assert.strictEqual(w.opts.ignoreForCrawl(path.join(buildDir, 'foo.js')), true);
assert.strictEqual(w.opts.ignoreForCrawl(path.join(root, '.xdev/bar.js')), true);
assert.strictEqual(w.opts.ignoreForCrawl(path.join(root, 'node_modules/react/index.js')), false);
assert.strictEqual(w.opts.ignoreForCrawl(path.join(root, 'app/index.tsx')), false);
const re = w.opts.ignorePatternForWatch;
for (const p of [buildDir, path.join(root, 'node_modules'), 'node_modules/foo', path.join(root, '.git'), '.git/HEAD', path.join(root, '.xdev'), 'foo-ignored']) assert.strictEqual(re.test(p), true, p);
for (const p of [path.join(root, 'app/index.tsx'), 'app/index.tsx']) assert.strictEqual(re.test(p), false, p);
";
        let opt_in_js = r"
const assert = require('assert');
const path = require('path');
const { Watcher } = require(process.argv[1]);
const [root, buildDir] = [process.argv[2], process.argv[3]];
const re = new Watcher({ rootDir: root, roots: [root] }).opts.ignorePatternForWatch;
assert.strictEqual(re.test(path.join(root, 'node_modules')), false);
assert.strictEqual(re.test(buildDir), true);
assert.strictEqual(re.test(path.join(root, '.xdev')), true);
";
        run_watch_filter_node_check(&preload, &watcher_mod, proj, build_root, false, check_js);
        run_watch_filter_node_check(&preload, &watcher_mod, proj, build_root, true, opt_in_js);
    }

    #[cfg(unix)]
    #[test]
    fn attach_metro_watch_filter_excludes_build_dir_and_skips_node_modules_watches() {
        let dir = crate::test_support::canonical_tempdir().unwrap();
        let proj = dir.path().join("expo-app");
        let build_root = proj.join("build");
        std::fs::create_dir_all(&proj).unwrap();
        let env = EnvSnapshot {
            path: "/usr/bin".to_owned(),
            ..EnvSnapshot::default()
        };
        let linux_probe = test_probe_with_socket(dir.path().join("absent.sock"));
        let base_plan = DevServerPlan {
            program: PathBuf::from("/usr/bin/node"),
            args: args(&["node_modules/expo/bin/cli", "start", "--port", "8081"]),
            cwd: proj.clone(),
            env_overrides: BTreeMap::new(),
            advertise_host: "192.168.10.210".to_owned(),
            port: 8081,
        };

        for kind in [ProjectKind::Expo, ProjectKind::BareReactNative] {
            let mut plan = base_plan.clone();
            attach_metro_watch_filter(
                &mut plan,
                kind,
                Some(&build_root),
                &linux_probe,
                &env,
                &mut Vec::new(),
            );
            let expected = build_root.join("shims/metro-watch/metro-watch-filter.cjs");
            assert!(expected.is_file(), "{kind:?}");
            assert_eq!(plan.args.first().map(String::as_str), Some("-r"));
            assert_eq!(
                plan.args.get(1).map(String::as_str),
                expected.to_str(),
                "{kind:?}"
            );
            assert_eq!(plan.env_overrides["XDEV_METRO_WATCH_FILTER"], "1");
            assert_eq!(
                plan.env_overrides["XDEV_METRO_BUILD_DIR"],
                build_root.to_string_lossy()
            );
        }

        let mut mac_probe = linux_probe.clone();
        mac_probe.host = HostPlatform::MacOs;
        for (kind, probe) in [
            (ProjectKind::NitroUi, &linux_probe),
            (ProjectKind::Expo, &mac_probe),
        ] {
            let mut plan = base_plan.clone();
            attach_metro_watch_filter(
                &mut plan,
                kind,
                Some(&build_root),
                probe,
                &env,
                &mut Vec::new(),
            );
            assert_eq!(plan.args, base_plan.args, "{kind:?}");
            assert!(plan.env_overrides.is_empty(), "{kind:?}");
        }

        verify_metro_watch_filter_script(&proj, &build_root);
    }

    #[cfg(unix)]
    #[test]
    fn resolves_hoisted_monorepo_cli_scripts_across_ancestor_node_modules() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::TempDir::new().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let rn_cli = root.join("node_modules/react-native/cli.js");
        let expo_cli = root.join("node_modules/expo/bin/cli");
        std::fs::create_dir_all(rn_cli.parent().unwrap()).unwrap();
        std::fs::create_dir_all(expo_cli.parent().unwrap()).unwrap();
        std::fs::write(&rn_cli, "// rn cli\n").unwrap();
        std::fs::write(&expo_cli, "// expo cli\n").unwrap();

        let app_dir = root.join("apps/example");
        std::fs::create_dir_all(&app_dir).unwrap();

        let Command::Start(opts) =
            parse_command(&args(&["start", "-p", "8081"]), &app_dir).unwrap()
        else {
            panic!("expected Start");
        };

        let bare_plan = plan_linux_dev_server(
            ProjectKind::BareReactNative,
            &opts,
            Some(Path::new("/usr/bin/node")),
            None,
            "127.0.0.1",
        )
        .unwrap();
        assert_eq!(bare_plan.args[0], rn_cli.to_string_lossy());

        let expo_plan = plan_linux_dev_server(
            ProjectKind::Expo,
            &opts,
            Some(Path::new("/usr/bin/node")),
            None,
            "127.0.0.1",
        )
        .unwrap();
        assert_eq!(expo_plan.args[0], expo_cli.to_string_lossy());

        let fake_node = root.join("node");
        std::fs::write(
            &fake_node,
            format!(
                "#!/bin/sh\nif [ \"$1\" = {} ] && [ \"$2\" = \"config\" ]; then\n  printf '%s' '{{\"name\":\"MonorepoApp\",\"slug\":\"mono\"}}'\n  exit 0\nfi\nexit 1\n",
                crate::nitro_ui::shell_single_quote(&expo_cli.to_string_lossy())
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_node, std::fs::Permissions::from_mode(0o755)).unwrap();

        let meta = resolve_expo_bonjour_metadata(
            &app_dir,
            ExpoConfigRead::start(&app_dir, Some(&fake_node)),
            None,
        );
        assert_eq!(meta.name.as_deref(), Some("MonorepoApp"));
        assert_eq!(meta.slug.as_deref(), Some("mono"));

        let missing_dir = Path::new("/nonexistent/app/without/node_modules");
        assert_eq!(
            resolve_node_cli_script(missing_dir, "react-native/cli.js"),
            missing_dir.join("node_modules/react-native/cli.js")
        );
    }

    #[cfg(target_os = "linux")]
    fn spawn_http_status_mock(
        body: &'static [u8],
    ) -> (
        u16,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread::JoinHandle<()>,
    ) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_srv = std::sync::Arc::clone(&stop);
        listener.set_nonblocking(true).unwrap();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let server = thread::spawn(move || {
            while !stop_srv.load(std::sync::atomic::Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        drop(stream.write_all(resp.as_bytes()));
                        drop(stream.write_all(body));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        (port, stop, server)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn requires_verified_metro_enforces_compatible_listener_and_allows_no_bundler() {
        let dir = tempfile::TempDir::new().unwrap();
        let probe = test_probe_with_socket(dir.path().join("sock"));
        let env = EnvSnapshot::default();
        let (port, stop, server) = spawn_http_status_mock(b"other-http");

        let mut opts = RunIosOptions {
            project_dir: dir.path().to_path_buf(),
            configuration: BuildConfiguration::Debug,
            device: DeviceSelector::Auto,
            port,
            scheme: None,
            binary: None,
            output: None,
            build_dir: None,
            dev_client_ipa: None,
            build_cache: xdev_core::model::BuildCachePolicy::Reuse,
            install: InstallPolicy::Install,
            bundler: BundlerPolicy::Start,
            rebundle: xdev_core::model::RebundlePolicy::Default,
            simulator: false,
            sim_os: None,
            sim_arch: None,
            skip_preflight: false,
            output_format: OutputFormat::Json,
        };
        let err = ensure_metro_before_build(ProjectKind::Expo, &opts).unwrap_err();
        assert!(err.message().contains(&port.to_string()), "{err}");
        assert!(
            err.hint()
                .is_some_and(|h| h.contains(&format!("xdev start --port {port}"))
                    && h.contains("--no-bundler")),
            "{err}"
        );

        let mut human_opts = opts.clone();
        human_opts.output_format = OutputFormat::Human;
        let dev_server = |kind| RunIosDevServer {
            kind,
            options: &human_opts,
            has_expo_dev_client: false,
            probe: &probe,
            env: &env,
            xdev_exe: None,
        };
        let launch_err = dev_server(ProjectKind::BareReactNative)
            .ensure_ready(None, None, &mut Vec::new())
            .unwrap_err();
        assert!(
            launch_err
                .hint()
                .is_some_and(|h| h.contains("--no-bundler"))
        );

        assert!(
            dev_server(ProjectKind::NitroUi)
                .ensure_ready(None, None, &mut Vec::new())
                .unwrap()
                .is_none()
        );

        opts.bundler = BundlerPolicy::Skip;
        assert!(ensure_metro_before_build(ProjectKind::Expo, &opts).is_ok());

        stop.store(true, std::sync::atomic::Ordering::Release);
        server.join().unwrap();
    }
}
