//! Transparent macOS passthrough delegating to upstream `expo`, `react-native`, or `nitro-ui`
//! CLI tools while keeping stdout, stderr, and exit codes untouched (ADR-001).

use std::path::PathBuf;
use std::process::{Command, Stdio};

use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::{
    BuildCachePolicy, BuildConfiguration, BundleMode, BundlerPolicy, CacheResetPolicy,
    DeviceSelector, InstallPolicy, MetroHostMode, MinifyPolicy, NetworkMode, ProjectKind,
    RebundlePolicy, RunIosOptions, StartOptions, StartRuntimeTarget, TransportScheme,
};

/// Concrete subprocess invocation synthesized for macOS passthrough.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PassthroughInvocation {
    /// Executable program name (for example `npx` or `bunx`).
    pub program: String,
    /// Ordered CLI arguments passed to `program`.
    pub args: Vec<String>,
    /// Working directory (`project_dir`).
    pub cwd: PathBuf,
}

/// Builds the upstream macOS command for `xdev run:ios` according to [`ProjectKind`].
///
/// # Errors
///
/// Returns [`XdevError`] for `ProjectKind::SwiftPackage` (which has no JS CLI runner).
pub fn plan_run_ios_passthrough(
    kind: ProjectKind,
    options: &RunIosOptions,
) -> Result<PassthroughInvocation, XdevError> {
    match kind {
        ProjectKind::Expo => Ok(plan_expo_run_ios(options)),
        ProjectKind::BareReactNative => Ok(plan_rn_run_ios(options)),
        ProjectKind::NitroUi => Ok(plan_nitro_ui_run_ios(options)),
        ProjectKind::SwiftPackage => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "SwiftPM packages do not have an upstream JS CLI for macOS passthrough",
        )
        .with_hint("run `swift build` or `xtool dev build` directly inside a SwiftPackage")),
    }
}

/// Builds the upstream macOS command for `xdev start` according to [`ProjectKind`].
///
/// # Errors
///
/// Returns [`XdevError`] for `ProjectKind::SwiftPackage`.
pub fn plan_start_passthrough(
    kind: ProjectKind,
    options: &StartOptions,
) -> Result<PassthroughInvocation, XdevError> {
    match kind {
        ProjectKind::Expo => Ok(plan_expo_start(options)),
        ProjectKind::BareReactNative => Ok(plan_rn_start(options)),
        ProjectKind::NitroUi => Ok(PassthroughInvocation {
            program: "bunx".to_owned(),
            args: vec!["nitro-ui".to_owned(), "start".to_owned()],
            cwd: options.project_dir.clone(),
        }),
        ProjectKind::SwiftPackage => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "SwiftPM packages do not have a JavaScript dev server",
        )),
    }
}

/// Executes a [`PassthroughInvocation`] with inherited stdio, returning its raw exit code (`0..=255`).
///
/// # Errors
///
/// Returns [`XdevError`] if spawning the upstream CLI binary fails.
pub fn execute_passthrough(invocation: &PassthroughInvocation) -> Result<u8, XdevError> {
    let status = Command::new(&invocation.program)
        .args(&invocation.args)
        .current_dir(&invocation.cwd)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|err| {
            XdevError::new(
                ErrorCode::IoError,
                format!(
                    "failed spawning `{}` for macOS passthrough: {err}",
                    invocation.program
                ),
            )
        })?;
    let code = status
        .code()
        .and_then(|c| u8::try_from(c).ok())
        .unwrap_or(1);
    Ok(code)
}

fn plan_expo_run_ios(options: &RunIosOptions) -> PassthroughInvocation {
    let mut args = vec!["expo".to_owned(), "run:ios".to_owned()];
    args.push("--configuration".to_owned());
    args.push(match options.configuration {
        BuildConfiguration::Debug => "Debug".to_owned(),
        BuildConfiguration::Release => "Release".to_owned(),
    });
    args.push("--port".to_owned());
    args.push(options.port.to_string());

    match &options.device {
        DeviceSelector::Auto => {}
        DeviceSelector::GenericBuildOnly => {
            args.push("--device".to_owned());
            args.push("generic".to_owned());
        }
        DeviceSelector::Named(name) => {
            args.push("--device".to_owned());
            args.push(name.clone());
        }
    }
    if let Some(scheme) = &options.scheme {
        args.push("--scheme".to_owned());
        args.push(scheme.clone());
    }
    if let Some(binary) = &options.binary {
        args.push("--binary".to_owned());
        args.push(binary.to_string_lossy().into_owned());
    }
    if let Some(output) = &options.output {
        args.push("--output".to_owned());
        args.push(output.to_string_lossy().into_owned());
    }
    if options.build_cache == BuildCachePolicy::Bypass {
        args.push("--no-build-cache".to_owned());
    }
    if options.install == InstallPolicy::SkipInstall {
        args.push("--no-install".to_owned());
    }
    if options.bundler == BundlerPolicy::Skip {
        args.push("--no-bundler".to_owned());
    }
    if options.rebundle == RebundlePolicy::UnstableRebundle {
        args.push("--unstable-rebundle".to_owned());
    }

    PassthroughInvocation {
        program: "npx".to_owned(),
        args,
        cwd: options.project_dir.clone(),
    }
}

fn plan_rn_run_ios(options: &RunIosOptions) -> PassthroughInvocation {
    let mut args = vec!["react-native".to_owned(), "run-ios".to_owned()];
    args.push("--mode".to_owned());
    args.push(match options.configuration {
        BuildConfiguration::Debug => "Debug".to_owned(),
        BuildConfiguration::Release => "Release".to_owned(),
    });
    args.push("--port".to_owned());
    args.push(options.port.to_string());
    if let DeviceSelector::Named(name) = &options.device {
        args.push("--device".to_owned());
        args.push(name.clone());
    }
    if let Some(scheme) = &options.scheme {
        args.push("--scheme".to_owned());
        args.push(scheme.clone());
    }
    if options.bundler == BundlerPolicy::Skip {
        args.push("--no-packager".to_owned());
    }
    PassthroughInvocation {
        program: "npx".to_owned(),
        args,
        cwd: options.project_dir.clone(),
    }
}

fn plan_nitro_ui_run_ios(options: &RunIosOptions) -> PassthroughInvocation {
    let mut args = vec!["nitro-ui".to_owned(), "ios".to_owned()];
    if options.configuration == BuildConfiguration::Release {
        args.push("--release".to_owned());
    }
    match &options.device {
        DeviceSelector::Named(udid) => {
            args.push("--device".to_owned());
            args.push(udid.clone());
        }
        DeviceSelector::GenericBuildOnly | DeviceSelector::Auto => {
            args.push("--build-only".to_owned());
        }
    }
    if options.install == InstallPolicy::SkipInstall
        && !args.iter().any(|item| item == "--build-only")
    {
        args.push("--build-only".to_owned());
    }
    PassthroughInvocation {
        program: "bunx".to_owned(),
        args,
        cwd: options.project_dir.clone(),
    }
}

fn plan_expo_start(options: &StartOptions) -> PassthroughInvocation {
    let mut args = vec!["expo".to_owned(), "start".to_owned()];
    append_start_platform_and_runtime_flags(&mut args, options);
    append_start_network_and_bundle_flags(&mut args, options);
    PassthroughInvocation {
        program: "npx".to_owned(),
        args,
        cwd: options.project_dir.clone(),
    }
}

fn append_start_platform_and_runtime_flags(args: &mut Vec<String>, options: &StartOptions) {
    if options.platforms.ios {
        args.push("--ios".to_owned());
    }
    if options.platforms.android {
        args.push("--android".to_owned());
    }
    if options.platforms.web {
        args.push("--web".to_owned());
    }
    match options.runtime_target {
        StartRuntimeTarget::Default => {}
        StartRuntimeTarget::DevClient => args.push("--dev-client".to_owned()),
        StartRuntimeTarget::ExpoGo => args.push("--go".to_owned()),
    }
    if options.cache_reset == CacheResetPolicy::Clear {
        args.push("--clear".to_owned());
    }
    if let Some(workers) = options.max_workers {
        args.push("--max-workers".to_owned());
        args.push(workers.to_string());
    }
}

fn append_start_network_and_bundle_flags(args: &mut Vec<String>, options: &StartOptions) {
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
    args.push("--port".to_owned());
    args.push(options.port.to_string());
    if let Some(key_path) = &options.private_key_path {
        args.push("--private-key-path".to_owned());
        args.push(key_path.to_string_lossy().into_owned());
    }
}

fn plan_rn_start(options: &StartOptions) -> PassthroughInvocation {
    let mut args = vec![
        "react-native".to_owned(),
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
    PassthroughInvocation {
        program: "npx".to_owned(),
        args,
        cwd: options.project_dir.clone(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use xdev_core::cli::{Command, parse_command};

    use super::*;

    fn to_vec(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn maps_expo_run_ios_and_start_flags_for_macos_passthrough() {
        let Command::RunIos(run_opts) = parse_command(
            &to_vec(&[
                "run:ios",
                "--configuration",
                "Release",
                "-d",
                "iPhone 16",
                "--no-install",
                "--no-bundler",
            ]),
            Path::new("/app"),
        )
        .unwrap() else {
            panic!("expected RunIos");
        };
        let inv = plan_run_ios_passthrough(ProjectKind::Expo, &run_opts).unwrap();
        assert_eq!(inv.program, "npx");
        assert!(inv.args.contains(&"run:ios".to_owned()));
        assert!(inv.args.contains(&"Release".to_owned()));
        assert!(inv.args.contains(&"--no-install".to_owned()));
        assert!(inv.args.contains(&"--no-bundler".to_owned()));

        let inv_nitro = plan_run_ios_passthrough(ProjectKind::NitroUi, &run_opts).unwrap();
        assert_eq!(inv_nitro.program, "bunx");
        assert_eq!(
            inv_nitro.args,
            vec![
                "nitro-ui",
                "ios",
                "--release",
                "--device",
                "iPhone 16",
                "--build-only"
            ]
        );

        let Command::Start(start_opts) = parse_command(
            &to_vec(&["start", "-i", "--dev-client", "--localhost", "-p", "8090"]),
            Path::new("/app"),
        )
        .unwrap() else {
            panic!("expected Start");
        };
        let start_inv = plan_start_passthrough(ProjectKind::Expo, &start_opts).unwrap();
        assert!(start_inv.args.contains(&"--dev-client".to_owned()));
        assert!(start_inv.args.contains(&"--localhost".to_owned()));
        assert!(start_inv.args.contains(&"8090".to_owned()));
    }

    #[test]
    fn rejects_swift_package_passthrough() {
        let Command::RunIos(run_opts) =
            parse_command(&to_vec(&["run:ios"]), Path::new("/pkg")).unwrap()
        else {
            panic!("expected RunIos");
        };
        assert_eq!(
            plan_run_ios_passthrough(ProjectKind::SwiftPackage, &run_opts)
                .unwrap_err()
                .code(),
            ErrorCode::InvalidArgument
        );
    }
}
