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

use crate::build_common::xtool_configuration_flag;

/// Concrete subprocess invocation synthesized for macOS passthrough.
#[derive(Clone, PartialEq, Eq, serde::Serialize)]
pub struct PassthroughInvocation {
    /// Executable program name (for example `npx` or `bunx`).
    pub program: String,
    /// Ordered CLI arguments passed to `program`.
    #[serde(serialize_with = "serialize_args")]
    pub args: Vec<String>,
    /// Working directory (`project_dir`).
    pub cwd: PathBuf,
}

fn safe_args(args: &[String]) -> Vec<&str> {
    let mut private = false;
    args.iter()
        .map(|arg| {
            let value = if private || arg.starts_with("--private-key-path=") {
                xdev_core::debug::REDACTED_PLACEHOLDER
            } else {
                arg.as_str()
            };
            private = arg == "--private-key-path";
            value
        })
        .collect()
}

fn serialize_args<S: serde::Serializer>(args: &[String], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(safe_args(args))
}

impl std::fmt::Debug for PassthroughInvocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PassthroughInvocation")
            .field("program", &self.program)
            .field("args", &safe_args(&self.args))
            .field("cwd", &self.cwd)
            .finish()
    }
}

/// Builds the upstream macOS command for `xdev run:ios` according to [`ProjectKind`].
#[must_use]
pub fn plan_run_ios_passthrough(
    kind: ProjectKind,
    options: &RunIosOptions,
) -> PassthroughInvocation {
    match kind {
        ProjectKind::Expo => plan_expo_run_ios(options),
        ProjectKind::BareReactNative => plan_rn_run_ios(options),
        ProjectKind::NitroUi => plan_nitro_ui_run_ios(options),
        ProjectKind::XcodeProject => plan_xcode_project_run_ios(options),
        ProjectKind::Flutter => plan_flutter_run_ios(options),
        ProjectKind::KotlinMultiplatform => plan_kmp_run_ios(options),
        ProjectKind::RustIos => plan_rust_ios_run_ios(options),
        ProjectKind::DotnetIos => plan_dotnet_ios_run_ios(options),
        ProjectKind::SwiftPackage => plan_swift_package_run_ios(options),
    }
}

/// Builds the upstream macOS command for `xdev start` according to [`ProjectKind`].
///
/// # Errors
///
/// Returns [`XdevError`] for `ProjectKind::SwiftPackage` and non-JS frameworks.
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
        ProjectKind::SwiftPackage
        | ProjectKind::XcodeProject
        | ProjectKind::Flutter
        | ProjectKind::KotlinMultiplatform
        | ProjectKind::RustIos
        | ProjectKind::DotnetIos => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("{kind:?} projects do not have a JavaScript Metro/NitroUI dev server"),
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
        .env_remove("XDEV_REMOTE_CACHE_TOKEN")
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
        // Expo shows its own list for a bare `--device`.
        DeviceSelector::Ask => args.push("--device".to_owned()),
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
        DeviceSelector::GenericBuildOnly | DeviceSelector::Auto | DeviceSelector::Ask => {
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

fn plan_xcode_project_run_ios(options: &RunIosOptions) -> PassthroughInvocation {
    let mut args = vec![
        "-configuration".to_owned(),
        match options.configuration {
            BuildConfiguration::Debug => "Debug".to_owned(),
            BuildConfiguration::Release => "Release".to_owned(),
        },
    ];
    if let Some(scheme) = &options.scheme {
        args.push("-scheme".to_owned());
        args.push(scheme.clone());
    }
    match &options.device {
        DeviceSelector::GenericBuildOnly => {
            args.push("-destination".to_owned());
            args.push("generic/platform=iOS".to_owned());
        }
        DeviceSelector::Named(name) => {
            args.push("-destination".to_owned());
            args.push(if is_device_udid(name) {
                format!("id={name}")
            } else {
                format!("name={name}")
            });
        }
        DeviceSelector::Auto | DeviceSelector::Ask => {
            args.push("-sdk".to_owned());
            args.push("iphoneos".to_owned());
        }
    }
    args.push("build".to_owned());
    PassthroughInvocation {
        program: "xcodebuild".to_owned(),
        args,
        cwd: options.project_dir.clone(),
    }
}

/// Whether `text` has the form of a device or simulator identifier rather than a name.
fn is_device_udid(text: &str) -> bool {
    let groups: Vec<usize> = text.split('-').map(str::len).collect();
    let known_form = matches!(groups.as_slice(), [40] | [8, 16] | [8, 4, 4, 4, 12]);
    known_form && text.chars().all(|c| c == '-' || c.is_ascii_hexdigit())
}

fn plan_swift_package_run_ios(options: &RunIosOptions) -> PassthroughInvocation {
    let build_only = options.install == InstallPolicy::SkipInstall
        || options.device == DeviceSelector::GenericBuildOnly;
    let mut args = vec![
        "dev".to_owned(),
        if build_only { "build" } else { "run" }.to_owned(),
        "--configuration".to_owned(),
        xtool_configuration_flag(options.configuration).to_owned(),
    ];
    if !build_only && let DeviceSelector::Named(udid) = &options.device {
        args.push("--udid".to_owned());
        args.push(udid.clone());
    }
    PassthroughInvocation {
        program: "xtool".to_owned(),
        args,
        cwd: options.project_dir.clone(),
    }
}

fn plan_flutter_run_ios(options: &RunIosOptions) -> PassthroughInvocation {
    let build_only = options.install == InstallPolicy::SkipInstall
        || options.device == DeviceSelector::GenericBuildOnly;
    let mut args = if build_only {
        vec![
            "build".to_owned(),
            "ios".to_owned(),
            "--no-codesign".to_owned(),
        ]
    } else {
        vec!["run".to_owned()]
    };
    args.push(match options.configuration {
        BuildConfiguration::Debug => "--debug".to_owned(),
        BuildConfiguration::Release => "--release".to_owned(),
    });
    if let Some(flavor) = &options.scheme {
        args.push("--flavor".to_owned());
        args.push(flavor.clone());
    }
    if !build_only && let DeviceSelector::Named(dev) = &options.device {
        args.push("-d".to_owned());
        args.push(dev.clone());
    }
    PassthroughInvocation {
        program: "flutter".to_owned(),
        args,
        cwd: options.project_dir.clone(),
    }
}

fn plan_kmp_run_ios(options: &RunIosOptions) -> PassthroughInvocation {
    let program = if options.project_dir.join("gradlew").is_file() {
        "./gradlew".to_owned()
    } else {
        "gradle".to_owned()
    };
    let task = match options.configuration {
        BuildConfiguration::Debug => "linkDebugFrameworkIosArm64",
        BuildConfiguration::Release => "linkReleaseFrameworkIosArm64",
    };
    PassthroughInvocation {
        program,
        args: vec![task.to_owned()],
        cwd: options.project_dir.clone(),
    }
}

fn plan_rust_ios_run_ios(options: &RunIosOptions) -> PassthroughInvocation {
    let has_tauri = options
        .project_dir
        .join("src-tauri/tauri.conf.json")
        .is_file()
        || options.project_dir.join("tauri.conf.json").is_file();
    if has_tauri {
        let mut args = vec!["tauri".to_owned(), "ios".to_owned()];
        if options.install == InstallPolicy::SkipInstall
            || options.device == DeviceSelector::GenericBuildOnly
        {
            args.push("build".to_owned());
        } else {
            args.push("dev".to_owned());
        }
        return PassthroughInvocation {
            program: "cargo".to_owned(),
            args,
            cwd: options.project_dir.clone(),
        };
    }
    if options.project_dir.join("Dioxus.toml").is_file() {
        let mut args = vec![
            "build".to_owned(),
            "--platform".to_owned(),
            "ios".to_owned(),
        ];
        if options.configuration == BuildConfiguration::Release {
            args.push("--release".to_owned());
        }
        return PassthroughInvocation {
            program: "dx".to_owned(),
            args,
            cwd: options.project_dir.clone(),
        };
    }
    let mut args = vec![
        "build".to_owned(),
        "--target".to_owned(),
        "aarch64-apple-ios".to_owned(),
    ];
    if options.configuration == BuildConfiguration::Release {
        args.push("--release".to_owned());
    }
    PassthroughInvocation {
        program: "cargo".to_owned(),
        args,
        cwd: options.project_dir.clone(),
    }
}

fn plan_dotnet_ios_run_ios(options: &RunIosOptions) -> PassthroughInvocation {
    let cfg = match options.configuration {
        BuildConfiguration::Debug => "Debug",
        BuildConfiguration::Release => "Release",
    };
    let mut args = vec![
        "build".to_owned(),
        "-c".to_owned(),
        cfg.to_owned(),
        "-r".to_owned(),
        "ios-arm64".to_owned(),
        "-p:_IsPublishing=true".to_owned(),
    ];
    if options.install == InstallPolicy::Install
        && options.device != DeviceSelector::GenericBuildOnly
    {
        args.push("-t:Run".to_owned());
    }
    PassthroughInvocation {
        program: "dotnet".to_owned(),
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
    fn a_bare_device_flag_leaves_the_question_to_expo() {
        let plan = |args: &[&str], kind| {
            let Command::RunIos(options) = parse_command(&to_vec(args), Path::new("/app")).unwrap()
            else {
                panic!("expected RunIos");
            };
            plan_run_ios_passthrough(kind, &options).args
        };
        let asked = plan(&["run:ios", "-d"], ProjectKind::Expo);
        assert_eq!(asked.last().map(String::as_str), Some("--device"));
        let device = "--device".to_owned();
        assert!(!plan(&["run:ios"], ProjectKind::Expo).contains(&device));
        assert!(!plan(&["run:ios", "-d"], ProjectKind::BareReactNative).contains(&device));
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
        let inv = plan_run_ios_passthrough(ProjectKind::Expo, &run_opts);
        assert_eq!(inv.program, "npx");
        assert!(inv.args.contains(&"run:ios".to_owned()));
        assert!(inv.args.contains(&"Release".to_owned()));
        assert!(inv.args.contains(&"--no-install".to_owned()));
        assert!(inv.args.contains(&"--no-bundler".to_owned()));

        let inv_nitro = plan_run_ios_passthrough(ProjectKind::NitroUi, &run_opts);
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
    fn swift_packages_and_xcode_projects_name_a_device_as_their_tools_expect() {
        let plan = |args: &[&str], kind| {
            let Command::RunIos(options) = parse_command(&to_vec(args), Path::new("/pkg")).unwrap()
            else {
                panic!("expected RunIos");
            };
            plan_run_ios_passthrough(kind, &options).args
        };
        let swift = |args: &[&str]| plan(args, ProjectKind::SwiftPackage).join(" ");
        assert_eq!(swift(&["run:ios"]), "dev run --configuration debug");
        assert_eq!(
            swift(&["run:ios", "-d", "ABC", "--configuration", "Release"]),
            "dev run --configuration release --udid ABC"
        );
        assert_eq!(
            swift(&["run:ios", "-d", "ABC", "--no-install"]),
            "dev build --configuration debug"
        );

        let destination = |device: &str| {
            let args = plan(&["run:ios", "-d", device], ProjectKind::XcodeProject);
            args.get(3).cloned().unwrap()
        };
        for udid in [
            "00008110-001A2B3C4D5E6F70",
            "0A3AF1D8-8CF8-4B6F-9E0B-3E2C5C1B9D10",
            "0123456789abcdef0123456789abcdef01234567",
        ] {
            assert_eq!(destination(udid), format!("id={udid}"));
        }
        for name in ["iPhone 17e", "My-Phone", "00008110-001A2B3C4D5E6F7Z"] {
            assert_eq!(destination(name), format!("name={name}"));
        }
    }

    #[test]
    fn private_key_is_forwarded_only_to_upstream_cli() {
        let Command::Start(opts) = parse_command(
            &to_vec(&["start", "--private-key-path", "opaque.pem"]),
            Path::new("/app"),
        )
        .unwrap() else {
            panic!("expected start")
        };
        let inv = plan_start_passthrough(ProjectKind::Expo, &opts).unwrap();
        assert!(inv.args.iter().any(|arg| arg.ends_with("opaque.pem")));
        assert!(!format!("{inv:?}").contains("opaque.pem"));
        assert!(!serde_json::to_string(&inv).unwrap().contains("opaque.pem"));
    }
}
