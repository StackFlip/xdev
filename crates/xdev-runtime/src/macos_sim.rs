//! Simulator builds on macOS for project kinds whose own tools stop after the build (ADR-0001).
//!
//! Apple's `xcodebuild` and `xtool` do the work. This module picks the simulator, runs the build
//! for it and finds the app that the build produced.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use xdev_core::ecosystem::{XcodeContainer, XcodeContainerKind, inspect_xcode_container};
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::{
    BuildConfiguration, DeviceSelector, HostPlatform, InstallPolicy, OutputFormat, ProjectKind,
    RunIosOptions,
};
use xdev_core::simctl::{
    ResolvedSimDevice, SimArch, SimOsPlatform, resolve_simulator_target_triple,
};

use crate::build_common::{
    SimInstallTarget, format_unmatched_device_error, is_simulator_run_ios,
    resolve_sim_device_for_host,
};
use crate::ecosystem::{build_xtool_app, require_generated_xcode_container};
use crate::simctl::SimctlBackend;
use crate::toolchain::{EnvSnapshot, probe_toolchain, remedy};

/// Where `run:ios` runs the app of an Xcode project or Swift package on macOS.
#[derive(Debug, Clone)]
pub enum MacRunTarget {
    /// A simulator, or a simulator build that names no simulator.
    Simulator(Option<Box<SimInstallTarget>>),
    /// A device, which the project's own tools handle.
    Device,
}

/// Result of a simulator build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MacSimBuild {
    /// The app bundle that the build produced.
    App(PathBuf),
    /// `xcodebuild` ended with this exit code and explained the reason itself.
    Failed(u8),
}

/// Picks the target like Linux does: a named or available simulator, or else a device.
///
/// # Errors
///
/// Returns [`XdevError`] when a simulator is requested and none matches.
pub fn resolve_mac_run_target(
    options: &RunIosOptions,
    env: &EnvSnapshot,
) -> Result<MacRunTarget, XdevError> {
    if options.sim_arch == Some(SimArch::Universal) {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "`xdev run:ios` builds a single slice (`x86_64` or `arm64`), not `universal`",
        )
        .with_hint("pass `--arch x86_64` or `--arch arm64`, or omit `--arch`"));
    }
    let required = is_simulator_run_ios(options);
    let named = matches!(options.device, DeviceSelector::Named(_));
    if options.device == DeviceSelector::GenericBuildOnly && !required {
        return Ok(MacRunTarget::Device);
    }
    if options.device == DeviceSelector::GenericBuildOnly
        || (required && !named && options.install == InstallPolicy::SkipInstall)
    {
        return Ok(MacRunTarget::Simulator(None));
    }
    let backend = match SimctlBackend::discover(HostPlatform::MacOs, env) {
        Ok(backend) => backend,
        Err(err) if required => return Err(err),
        Err(_) => return Ok(MacRunTarget::Device),
    };
    let inventory = match backend.list_inventory() {
        Ok(inventory) => inventory,
        Err(err) if required => return Err(err),
        Err(_) => return Ok(MacRunTarget::Device),
    };
    match (
        resolve_sim_device_for_host(&inventory, options),
        &options.device,
    ) {
        (Ok(device), _) => Ok(MacRunTarget::Simulator(Some(Box::new(SimInstallTarget {
            backend,
            device,
        })))),
        // Apple's tools know the connected devices and list them when the name matches none.
        (Err(_), _) if !required => Ok(MacRunTarget::Device),
        (Err(err), DeviceSelector::Named(name)) => Err(format_unmatched_device_error(
            name,
            &err,
            Some(&inventory),
            &[],
        )),
        (Err(err), _) => Err(err),
    }
}

/// Builds the project for `device`, or for any simulator when it is `None`.
///
/// # Errors
///
/// Returns [`XdevError`] when the project cannot be read, a tool is missing, or the build leaves
/// no app behind.
pub fn build_mac_simulator_app(
    kind: ProjectKind,
    options: &RunIosOptions,
    device: Option<&ResolvedSimDevice>,
    env: &EnvSnapshot,
) -> Result<MacSimBuild, XdevError> {
    if kind == ProjectKind::SwiftPackage {
        return build_swift_package(options, device, env).map(MacSimBuild::App);
    }
    let container = inspect_xcode_container(&options.project_dir)?;
    require_generated_xcode_container(container.kind, &container.path)?;
    let scheme = pick_scheme(options, &container)?;
    let args = plan_simulator_xcodebuild_args(options, &container, &scheme, device);
    let code = run_build(&args, options, env)?;
    if code != 0 {
        return Ok(MacSimBuild::Failed(code));
    }
    find_xcode_app(&args, &scheme, options, env).map(MacSimBuild::App)
}

fn build_swift_package(
    options: &RunIosOptions,
    device: Option<&ResolvedSimDevice>,
    env: &EnvSnapshot,
) -> Result<PathBuf, XdevError> {
    let host_arch = if cfg!(target_arch = "x86_64") {
        SimArch::X86_64
    } else {
        SimArch::Arm64
    };
    let triple = match device {
        Some(found) => resolve_simulator_target_triple(found.os, found.effective_arch)?,
        None => resolve_simulator_target_triple(
            options.sim_os.unwrap_or(SimOsPlatform::Ios),
            options.sim_arch.unwrap_or(host_arch),
        )?,
    };
    let probe = probe_toolchain(HostPlatform::MacOs, env);
    let xtool = probe.xtool_bin.as_deref().ok_or_else(|| {
        XdevError::new(
            ErrorCode::ProjectNotFound,
            "building a Swift package as an app needs `xtool`, which is not on PATH",
        )
        .with_hint(remedy::XTOOL)
    })?;
    build_xtool_app(
        xtool,
        &options.project_dir,
        &env.path,
        options.configuration,
        triple,
        options.output_format,
    )
}

/// Uses `--scheme`, the only scheme, or the scheme named like the project.
fn pick_scheme(options: &RunIosOptions, container: &XcodeContainer) -> Result<String, XdevError> {
    if let Some(scheme) = &options.scheme {
        return Ok(scheme.clone());
    }
    if let [only] = container.schemes.as_slice() {
        return Ok(only.clone());
    }
    let project = container.path.file_stem().and_then(OsStr::to_str);
    if let Some(same) = container
        .schemes
        .iter()
        .find(|scheme| Some(scheme.as_str()) == project)
    {
        return Ok(same.clone());
    }
    Err(XdevError::new(
        ErrorCode::InvalidArgument,
        format!(
            "{} has no scheme to choose automatically (found: {})",
            container.path.display(),
            if container.schemes.is_empty() {
                "none".to_owned()
            } else {
                container.schemes.join(", ")
            }
        ),
    )
    .with_hint("pass `--scheme <name>`"))
}

fn plan_simulator_xcodebuild_args(
    options: &RunIosOptions,
    container: &XcodeContainer,
    scheme: &str,
    device: Option<&ResolvedSimDevice>,
) -> Vec<String> {
    let container_flag = match container.kind {
        XcodeContainerKind::Workspace => Some("-workspace"),
        XcodeContainerKind::Project => Some("-project"),
        XcodeContainerKind::SwiftPackage
        | XcodeContainerKind::TuistManifest
        | XcodeContainerKind::XcodeGenSpec => None,
    };
    let mut args = Vec::new();
    if let Some(flag) = container_flag {
        args.push(flag.to_owned());
        args.push(container.path.to_string_lossy().into_owned());
    }
    let configuration = match options.configuration {
        BuildConfiguration::Debug => "Debug",
        BuildConfiguration::Release => "Release",
    };
    for arg in ["-scheme", scheme, "-configuration", configuration] {
        args.push(arg.to_owned());
    }
    let mut destination = device.map_or_else(
        || generic_simulator_destination(options.sim_os),
        |found| format!("id={}", found.device.udid),
    );
    if let Some(arch) = options.sim_arch {
        destination = format!("{destination},arch={arch}");
    }
    args.push("-destination".to_owned());
    args.push(destination);
    args
}

fn generic_simulator_destination(os: Option<SimOsPlatform>) -> String {
    let platform = match os.unwrap_or(SimOsPlatform::Ios) {
        // Xcode has no platform of its own for iPads.
        SimOsPlatform::IpadOs => SimOsPlatform::Ios,
        other => other,
    };
    format!(
        "generic/platform={} Simulator",
        platform.canonical_apple_name()
    )
}

fn xcodebuild(options: &RunIosOptions, env: &EnvSnapshot, args: &[String]) -> Command {
    let mut command = Command::new("xcodebuild");
    command
        .env("PATH", &env.path)
        .env_remove("XDEV_REMOTE_CACHE_TOKEN")
        .args(args)
        .current_dir(&options.project_dir)
        .stderr(Stdio::inherit());
    command
}

fn spawn_error(err: &io::Error) -> XdevError {
    XdevError::new(
        ErrorCode::IoError,
        format!("failed spawning `xcodebuild` on macOS: {err}"),
    )
    .with_hint("sudo xcode-select --switch /Applications/Xcode.app/Contents/Developer")
}

fn run_build(args: &[String], options: &RunIosOptions, env: &EnvSnapshot) -> Result<u8, XdevError> {
    // With `--json`, stdout carries only the report.
    let stdout = match options.output_format {
        OutputFormat::Human => Stdio::inherit(),
        OutputFormat::Json => Stdio::from(io::stderr()),
    };
    let status = xcodebuild(options, env, args)
        .arg("build")
        .stdin(Stdio::inherit())
        .stdout(stdout)
        .status()
        .map_err(|err| spawn_error(&err))?;
    Ok(status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .unwrap_or(1))
}

#[derive(serde::Deserialize)]
struct TargetSettings {
    target: String,
    #[serde(rename = "buildSettings")]
    settings: std::collections::BTreeMap<String, String>,
}

/// Asks `xcodebuild` where the build that `args` describe put its app.
fn find_xcode_app(
    args: &[String],
    scheme: &str,
    options: &RunIosOptions,
    env: &EnvSnapshot,
) -> Result<PathBuf, XdevError> {
    let output = xcodebuild(options, env, args)
        .args(["-showBuildSettings", "-json"])
        .stdin(Stdio::null())
        .output()
        .map_err(|err| spawn_error(&err))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let app = parse_app_path(&text, scheme).filter(|_| output.status.success());
    app.filter(|path| path.is_dir()).ok_or_else(|| {
        XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("the build of scheme `{scheme}` produced no app"),
        )
        .with_hint("pass `--scheme <name>` with the scheme of an app")
    })
}

/// Reads the app path from `-showBuildSettings -json`, which can follow lines about packages.
fn parse_app_path(text: &str, scheme: &str) -> Option<PathBuf> {
    let start = if text.starts_with('[') {
        0
    } else {
        text.find("\n[")?.checked_add(1)?
    };
    let mut stream =
        serde_json::Deserializer::from_str(text.get(start..)?).into_iter::<Vec<TargetSettings>>();
    let targets = stream.next()?.ok()?;
    let mut apps = targets.iter().filter(|target| {
        target
            .settings
            .get("PRODUCT_TYPE")
            .is_some_and(|kind| kind.starts_with("com.apple.product-type.application"))
    });
    let first = apps.next()?;
    let app = if first.target == scheme {
        first
    } else {
        apps.find(|target| target.target == scheme).unwrap_or(first)
    };
    let dir = app.settings.get("TARGET_BUILD_DIR")?;
    let name = app.settings.get("FULL_PRODUCT_NAME")?;
    Some(Path::new(dir).join(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use xdev_core::cli::{Command as Parsed, parse_command};

    fn options(args: &[&str]) -> RunIosOptions {
        let args: Vec<String> = ["run:ios"]
            .iter()
            .chain(args)
            .map(|arg| (*arg).to_owned())
            .collect();
        let Parsed::RunIos(options) = parse_command(&args, Path::new("/app")).unwrap() else {
            panic!("expected RunIos");
        };
        options
    }

    fn container(kind: XcodeContainerKind, path: &str, schemes: &[&str]) -> XcodeContainer {
        XcodeContainer {
            kind,
            path: PathBuf::from(path),
            schemes: schemes.iter().map(|name| (*name).to_owned()).collect(),
        }
    }

    #[test]
    fn a_scheme_is_picked_only_when_the_choice_is_clear() {
        let project = |schemes: &[&str]| {
            container(XcodeContainerKind::Project, "/app/Wave.xcodeproj", schemes)
        };
        let pick = |args: &[&str], schemes: &[&str]| pick_scheme(&options(args), &project(schemes));
        assert_eq!(pick(&["--scheme", "X"], &["A", "B"]).unwrap(), "X");
        assert_eq!(pick(&[], &["Other"]).unwrap(), "Other");
        assert_eq!(pick(&[], &["Kit", "Wave"]).unwrap(), "Wave");
        let err = pick(&[], &["A", "B"]).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgument);
        assert!(err.message().contains("A, B"), "{}", err.message());
        assert!(pick(&[], &[]).unwrap_err().message().contains("none"));
    }

    #[test]
    fn a_build_without_a_simulator_names_the_platform() {
        let plan = |args: &[&str], kind, path| {
            plan_simulator_xcodebuild_args(&options(args), &container(kind, path, &[]), "S", None)
        };
        assert_eq!(
            plan(
                &["--simulator"],
                XcodeContainerKind::Workspace,
                "/app/W.xcworkspace"
            ),
            [
                "-workspace",
                "/app/W.xcworkspace",
                "-scheme",
                "S",
                "-configuration",
                "Debug",
                "-destination",
                "generic/platform=iOS Simulator"
            ]
        );
        let args = plan(
            &[
                "--os",
                "tvos",
                "--arch",
                "arm64",
                "--configuration",
                "Release",
            ],
            XcodeContainerKind::Project,
            "/app/W.xcodeproj",
        );
        assert!(args.contains(&"-project".to_owned()));
        assert!(args.contains(&"Release".to_owned()));
        assert_eq!(
            args.last().map(String::as_str),
            Some("generic/platform=tvOS Simulator,arch=arm64")
        );
        assert_eq!(
            generic_simulator_destination(Some(SimOsPlatform::IpadOs)),
            "generic/platform=iOS Simulator"
        );
    }

    #[test]
    fn the_app_of_the_scheme_is_found_among_the_targets() {
        let target = |name: &str, kind: &str| {
            format!(
                r#"{{"action":"build","target":"{name}","buildSettings":{{"PRODUCT_TYPE":"com.apple.product-type.{kind}","TARGET_BUILD_DIR":"/d/Debug-iphonesimulator","FULL_PRODUCT_NAME":"{name}.app"}}}}"#
            )
        };
        let list = format!(
            "[\n{},{},{}\n]",
            target("Kit", "framework"),
            target("Helper", "application"),
            target("Wave", "application")
        );
        let path = |name: &str| {
            Some(PathBuf::from(format!(
                "/d/Debug-iphonesimulator/{name}.app"
            )))
        };
        assert_eq!(parse_app_path(&list, "Wave"), path("Wave"));
        assert_eq!(parse_app_path(&list, "Other"), path("Helper"));
        let noisy = format!("Resolve Package Graph\n\n{list}\nDone\n");
        assert_eq!(parse_app_path(&noisy, "Wave"), path("Wave"));

        let library = format!("[{}]", target("Kit", "framework"));
        for wrong in [
            "",
            "[",
            "no json",
            "[]",
            library.as_str(),
            r#"[{"target":"A"}]"#,
        ] {
            assert_eq!(parse_app_path(wrong, "Wave"), None, "{wrong}");
        }
    }
}
