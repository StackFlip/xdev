//! Linux Metro and NitroUI dev server orchestration and `--dev-client <ipa>` fast-path (ADR-003).

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::{
    BundleMode, BundlerPolicy, CacheResetPolicy, HostPlatform, MetroHostMode, MinifyPolicy,
    NetworkMode, OutputFormat, ProjectKind, RunIosOptions, StartOptions, StartPlatforms,
    StartRuntimeTarget, TransportScheme,
};

use crate::dev_client::{DevClientIpaInfo, install_dev_client_ipa_for_device};
use crate::toolchain::{EnvSnapshot, ToolchainProbe, child_stderr_stdio, resolve_js_runtime};
use crate::usbmux::detect_lan_ipv4;

/// Default maximum wait time for Metro `/status` readiness before failing launch.
pub const DEFAULT_METRO_READY_TIMEOUT: Duration = Duration::from_secs(30);

/// Default polling interval while waiting for Metro `/status` readiness.
pub const DEFAULT_METRO_POLL_INTERVAL: Duration = Duration::from_millis(150);

const STATUS_RESPONSE_BYTES_MAX: usize = 4096;
const READY_POLL_ITERATIONS_MAX: usize = 6_000;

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

/// Running background dev server managed across simulator/device launch and log tailing.
#[derive(Debug)]
pub struct ManagedDevServer {
    child: Option<Child>,
    program: PathBuf,
    port: u16,
}

impl ManagedDevServer {
    /// Spawns a dev server subprocess in the background using [`DevServerPlan`].
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] if spawning the child process fails.
    pub fn spawn_background(plan: &DevServerPlan, json_mode: bool) -> Result<Self, XdevError> {
        let mut cmd = build_dev_server_command(plan, json_mode);
        let child = cmd.spawn().map_err(|err| {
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
            program: plan.program.clone(),
            port: plan.port,
        })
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
            let probe = probe_metro_status(self.port, Duration::from_millis(250));
            let is_ready = match probe {
                MetroStatusProbe::Ready => true,
                MetroStatusProbe::ListeningOther(_) => kind == ProjectKind::NitroUi,
                MetroStatusProbe::NotListening => false,
            };
            if is_ready {
                return Ok(());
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
                .with_hint("check Metro logs above or run `xdev start --clear` directly"));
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
        let status = child.wait().map_err(|err| {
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

    /// Terminates and reaps the child dev server if still running.
    pub fn terminate(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill().ok();
            let _ = child.wait().ok();
        }
    }

    fn check_child_alive(&mut self) -> Result<(), XdevError> {
        let Some(child) = self.child.as_mut() else {
            return Err(XdevError::new(
                ErrorCode::IoError,
                "dev server child process already terminated",
            ));
        };
        match child.try_wait() {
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
                .with_hint("inspect dev server output above or pass `--no-bundler` to launch offline"))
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
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, timeout) else {
        return MetroStatusProbe::NotListening;
    };
    let _ = stream.set_read_timeout(Some(timeout)).ok();
    let _ = stream.set_write_timeout(Some(timeout)).ok();
    let req =
        format!("GET /status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    if stream.write_all(req.as_bytes()).is_err() {
        return MetroStatusProbe::ListeningOther(String::new());
    }

    let mut buf = Vec::new();
    let mut chunk = [0u8; 512];
    while buf.len() < STATUS_RESPONSE_BYTES_MAX {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if let Some(slice) = chunk.get(..n) {
                    buf.extend_from_slice(slice);
                }
                if String::from_utf8_lossy(&buf).contains("packager-status:running") {
                    break;
                }
            }
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let first_line = text.lines().next().unwrap_or("").trim();
    if first_line.starts_with("HTTP/1.")
        && first_line.contains(" 200")
        && text.contains("packager-status:running")
    {
        MetroStatusProbe::Ready
    } else {
        MetroStatusProbe::ListeningOther(first_line.to_owned())
    }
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

/// Ensures a Metro/NitroUI dev server is listening and serving `/status` before app launch.
///
/// Returns `Ok(None)` when Metro (or another server) is already listening on `options.port`,
/// or `Ok(Some(server))` when a new background dev server was started and verified ready.
///
/// # Errors
///
/// Returns [`XdevError`] if planning, spawning, or readiness polling fails.
pub fn ensure_dev_server_ready_before_launch(
    kind: ProjectKind,
    options: &RunIosOptions,
    has_expo_dev_client: bool,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    stderr: &mut dyn Write,
) -> Result<Option<ManagedDevServer>, XdevError> {
    match probe_metro_status(options.port, Duration::from_millis(150)) {
        MetroStatusProbe::Ready => return Ok(None),
        MetroStatusProbe::ListeningOther(_) if kind == ProjectKind::NitroUi => return Ok(None),
        MetroStatusProbe::ListeningOther(status) => {
            let _ = writeln!(
                stderr,
                "warning: port {} already in use ({status}); skipping Metro auto-start",
                options.port
            )
            .ok();
            return Ok(None);
        }
        MetroStatusProbe::NotListening => {}
    }

    let start_opts = start_options_from_run_ios(options, has_expo_dev_client);
    let plan = build_linux_start_plan(kind, &start_opts, probe, env, stderr)?;
    let _ = writeln!(
        stderr,
        "starting Metro on :{} ({}) before launch...",
        plan.port, plan.advertise_host
    )
    .ok();
    let mut server =
        ManagedDevServer::spawn_background(&plan, options.output_format == OutputFormat::Json)?;
    server.wait_until_ready(
        kind,
        DEFAULT_METRO_READY_TIMEOUT,
        DEFAULT_METRO_POLL_INTERVAL,
    )?;
    let _ = writeln!(
        stderr,
        "Metro ready at http://127.0.0.1:{}/status",
        plan.port
    )
    .ok();
    Ok(Some(server))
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
    stderr: &mut dyn Write,
) -> Result<u8, XdevError> {
    let plan = build_linux_start_plan(kind, options, probe, env, stderr)?;
    spawn_dev_server(&plan, options.output_format == OutputFormat::Json)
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

/// Executes the ADR-003 `--dev-client <ipa>` fast-path: validates the IPA, installs via `xtool`,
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
    stderr: &mut dyn Write,
) -> Result<(DevClientIpaInfo, u8), XdevError> {
    let xtool_bin = probe.xtool_bin.as_deref().ok_or_else(|| {
        XdevError::new(
            ErrorCode::ProjectNotFound,
            "xtool not found on PATH (required for --dev-client IPA install)",
        )
        .with_hint("install xtool >= 1.24.0")
    })?;
    let info = install_dev_client_ipa_for_device(ipa_path, xtool_bin, &options.device)?;
    if options.bundler != BundlerPolicy::Start {
        return Ok((info, 0));
    }
    let start_options = start_options_from_run_ios(options, true);
    let code = run_linux_start(kind, &start_options, probe, env, stderr)?;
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
            child_stderr_stdio()
        } else {
            Stdio::inherit()
        })
        .stderr(Stdio::inherit());
    for (k, v) in &plan.env_overrides {
        cmd.env(k, v);
    }
    cmd
}

fn spawn_dev_server(plan: &DevServerPlan, json_mode: bool) -> Result<u8, XdevError> {
    let status = build_dev_server_command(plan, json_mode)
        .status()
        .map_err(|err| {
            XdevError::new(
                ErrorCode::IoError,
                format!(
                    "failed starting dev server `{}`: {err}",
                    plan.program.display()
                ),
            )
        })?;
    let code = status
        .code()
        .and_then(|c| u8::try_from(c).ok())
        .unwrap_or(1);
    Ok(code)
}

fn plan_expo_dev_server(
    node_bin: &Path,
    options: &StartOptions,
    advertise_host: &str,
) -> DevServerPlan {
    let cli_script = options.project_dir.join("node_modules/expo/bin/cli");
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
    let cli_script = options.project_dir.join("node_modules/react-native/cli.js");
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
            MetroStatusProbe::ListeningOther("HTTP/1.1 503 Service Unavailable".to_owned())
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
}
