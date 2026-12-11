//! Linux Metro and NitroUI dev server orchestration and `--dev-client <ipa>` fast-path (ADR-003).

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::{
    BundleMode, BundlerPolicy, CacheResetPolicy, HostPlatform, MetroHostMode, MinifyPolicy,
    NetworkMode, OutputFormat, ProjectKind, RunIosOptions, StartOptions, StartPlatforms,
    StartRuntimeTarget, TransportScheme,
};

use crate::dev_client::{DevClientIpaInfo, install_dev_client_ipa_for_device};
use crate::toolchain::{EnvSnapshot, ToolchainProbe, child_stderr_stdio, resolve_js_runtime};
use crate::usbmux::detect_lan_ipv4;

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
    let plan = plan_linux_dev_server(kind, options, node_bin, bun_bin, &advertise_host)?;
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

fn spawn_dev_server(plan: &DevServerPlan, json_mode: bool) -> Result<u8, XdevError> {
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
    let status = cmd.status().map_err(|err| {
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
}
