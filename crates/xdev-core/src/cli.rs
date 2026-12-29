//! Pure CLI parsing and command execution for `xdev`.

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::cli_debug::parse_debug_args;
use crate::cli_ecosystem::{
    PodsAction, parse_carthage_args, parse_fastlane_args, parse_pods_args, parse_xcodebuild_command,
};
pub use crate::cli_release::{
    CacheAction, CacheCommandOptions, CiCommandOptions, McpCommandOptions, RpcCommandOptions,
    SchemaCommandOptions, SchemaFormat,
};
use crate::cli_release::{
    parse_build_args, parse_cache_args, parse_ci_args, parse_mcp_args, parse_rpc_args,
    parse_schema_args,
};
use crate::cli_run_ios::parse_run_ios_args;
use crate::cli_sim::{parse_sim_command, parse_test_args};
use crate::cli_start::parse_start_args;
use crate::debug::DebugCommand;
use crate::detect::detect_project;
use crate::ecosystem::{CarthageAction, XcodebuildCommand};
use crate::error::{ErrorCode, XdevError};
use crate::model::{
    BuildConfiguration, HostPlatform, OutputFormat, ProjectSummary, RunIosOptions, StartOptions,
};
use crate::release::ReleaseBuildOptions;
use crate::simctl::{SimCommand, TestOptions};

/// Upper bound on accepted CLI argument tokens to prevent pathological invocations.
pub const ARGS_COUNT_MAX: usize = 256;

/// Workspace version embedded at compile time.
pub const XDEV_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Exit code indicating clean success.
pub const EXIT_OK: u8 = 0;

/// Exit code indicating user/argument/project error or unimplemented stage.
pub const EXIT_ERROR: u8 = 1;

/// Explicit USB developer image preparation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceReadyOptions {
    pub udid: Option<String>,
    pub image: Option<PathBuf>,
    pub personalize: bool,
    pub output_format: OutputFormat,
}

/// Arguments for sending a deep link to one USB device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenUrlOptions {
    /// Deep link to deliver.
    pub url: String,
    /// Bundle identifier before or after xdev signing.
    pub app_id: String,
    /// Select this USB device instead of the only attached one.
    pub udid: Option<String>,
    /// Human or JSON output mode.
    pub output_format: OutputFormat,
}

/// Parsed top-level CLI command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Print top-level usage text.
    Help,
    /// Print `xdev` version string.
    Version,
    /// Inspect and classify a mobile project directory.
    Detect {
        /// Project root path to inspect.
        project_dir: PathBuf,
        /// Human or JSON output mode.
        output_format: OutputFormat,
    },
    /// Probe host Swift, Darwin SDK, `xtool`, Ruby, Node, Bun, and `usbmuxd` prerequisites.
    Doctor {
        /// Optional project directory to evaluate runtime/Ruby requirements against.
        project_dir: Option<PathBuf>,
        /// Human or JSON output mode.
        output_format: OutputFormat,
    },
    /// List USB-attached iOS devices directly from `usbmuxd`.
    Devices {
        /// Human or JSON output mode.
        output_format: OutputFormat,
    },
    /// Send a URL to a USB-connected iOS app through `CoreDevice`.
    OpenUrl(OpenUrlOptions),
    /// Prepare developer services on a USB device.
    DeviceReady(DeviceReadyOptions),
    /// Compute the deterministic Native Fingerprint and check build-cache hit status.
    Fingerprint {
        /// Project root path.
        project_dir: PathBuf,
        /// Target build configuration (`Debug` or `Release`).
        configuration: BuildConfiguration,
        /// Human or JSON output mode.
        output_format: OutputFormat,
    },
    /// Inspect the read-only SwiftPM Build Graph plan without mutating the project.
    Plan {
        /// Project root path.
        project_dir: PathBuf,
        /// Target build configuration (`Debug` or `Release`).
        configuration: BuildConfiguration,
        /// Human or JSON output mode.
        output_format: OutputFormat,
    },
    /// Run pure-Rust Mach-O `@rpath` and Fabric component Link Verification Gates on a `.app`.
    VerifyBundle {
        /// Path to the `.app` bundle directory.
        app_bundle: PathBuf,
        /// Main executable name inside the `.app` bundle.
        executable_name: String,
        /// Optional path to `RCTThirdPartyComponentsProvider.mm`.
        provider_mm: Option<PathBuf>,
        /// Human or JSON output mode.
        output_format: OutputFormat,
    },
    /// Build, install, and launch an iOS app (`expo run:ios` drop-in).
    RunIos(RunIosOptions),
    /// Start the Metro bundler and HMR lifecycle (`expo start` drop-in).
    Start(StartOptions),
    /// Manage Apple simulators through the `simctl` CLI contract (`xtoolbox simctl` / `xcrun simctl`).
    Sim(SimCommand),
    /// Run `XCTest` / `XCUITest` suites on a simulator with optional coverage and `JUnit` reports.
    Test(TestOptions),
    /// Run `xcodebuild` stand-in (`SwiftBuild` on Linux, `/usr/bin/xcodebuild` on macOS).
    Xcodebuild {
        /// Raw command-line arguments preserved for transparent macOS passthrough.
        raw_args: Vec<String>,
        /// Working directory for resolving `.xcworkspace` / `.xcodeproj`.
        cwd: PathBuf,
        /// Parsed `xcodebuild` flags and actions.
        parsed: XcodebuildCommand,
    },
    /// Run a `Fastlane` lane with `xcodebuild` stand-in shims on Linux or passthrough on macOS.
    Fastlane {
        /// Lane name inside `fastlane/Fastfile`.
        lane: String,
        /// Project directory containing `fastlane/Fastfile`.
        project_dir: PathBuf,
        /// Human or JSON output mode.
        output_format: OutputFormat,
    },
    /// Run `Carthage` (`bootstrap`, `update`, or `plan`) with isolated shims on Linux or passthrough.
    Carthage {
        /// `Carthage` action (`bootstrap`, `update`, or `plan`).
        action: CarthageAction,
        /// Project directory containing `Cartfile` / `Cartfile.resolved`.
        project_dir: PathBuf,
        /// Human or JSON output mode.
        output_format: OutputFormat,
    },
    /// Run `CocoaPods` (`install` or `plan`) with isolated shims on Linux or passthrough on macOS.
    Pods {
        /// `CocoaPods` action (`install` or `plan`).
        action: PodsAction,
        /// Project directory containing `Podfile` or `ios/Podfile`.
        project_dir: PathBuf,
        /// Human or JSON output mode.
        output_format: OutputFormat,
    },
    /// Stage 5.2 debugging, `Tailnet`, symbolication, `xsim` hooks, and `no-xcode` tools.
    Debug(DebugCommand),
    /// Package, validate offline, and optionally upload a release `.ipa` (`xtoolbox upload`).
    Build(ReleaseBuildOptions),
    /// Inspect, pull, or push artifacts in the shared remote binary cache.
    Cache(CacheCommandOptions),
    /// Generate parked offline `stackflip/setup-xsim` CI workflow files.
    Ci(CiCommandOptions),
    /// Export unified `CLI`, `MCP`, or `xtoolbox` `GPUI` automation schemas.
    Schema(SchemaCommandOptions),
    /// Serve the local line-delimited `JSON` `RPC` daemon over a `0600` UNIX socket.
    Rpc(RpcCommandOptions),
    /// Run the `MCP` `JSON-RPC` 2.0 server over `stdin`/`stdout`.
    Mcp(McpCommandOptions),
}

/// Parses CLI arguments (excluding `argv[0]`) without reading ambient process globals.
///
/// # Errors
///
/// Returns [`XdevError`] when argument bounds are exceeded, a subcommand is unrecognized,
/// or any subcommand flag fails validation.
pub fn parse_command(args: &[String], default_dir: &Path) -> Result<Command, XdevError> {
    if args.len() > ARGS_COUNT_MAX {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("argument count exceeds limit of {ARGS_COUNT_MAX}"),
        ));
    }

    let Some(first) = args.first() else {
        return Ok(Command::Help);
    };

    let rest = args.get(1..).unwrap_or(&[]);
    let mut command = parse_subcommand(first, rest, default_dir)?;
    resolve_paths(&mut command, default_dir);
    Ok(command)
}

fn parse_subcommand(
    first: &str,
    rest: &[String],
    default_dir: &Path,
) -> Result<Command, XdevError> {
    match first {
        "-h" | "--help" | "help" => Ok(Command::Help),
        "-V" | "--version" | "version" => Ok(Command::Version),
        "detect" => parse_detect_args(rest, default_dir),
        "doctor" => parse_doctor_args(rest),
        "device-ready" => parse_device_ready(rest),
        "open-url" => parse_open_url(rest),
        "devices" => parse_format_only_args("devices", rest, |fmt| Command::Devices { output_format: fmt }),
        "fingerprint" => parse_dir_and_config_args("fingerprint", rest, default_dir, false),
        "plan" => parse_dir_and_config_args("plan", rest, default_dir, true),
        "verify-bundle" => parse_verify_bundle_args(rest),
        "run:ios" => {
            if has_help_flag(rest) {
                return Ok(Command::Help);
            }
            Ok(Command::RunIos(parse_run_ios_args(rest, default_dir)?))
        }
        "run" => parse_run_subcommand(rest, default_dir),
        "start" => {
            if has_help_flag(rest) {
                return Ok(Command::Help);
            }
            Ok(Command::Start(parse_start_args(rest, default_dir)?))
        }
        "sim" => parse_sim_command(rest),
        "test" => parse_test_args(rest, default_dir),
        "xcodebuild" => parse_xcodebuild_command(rest, default_dir),
        "fastlane" => parse_fastlane_args(rest, default_dir),
        "carthage" => parse_carthage_args(rest, default_dir),
        "pods" => parse_pods_args(rest, default_dir),
        "debug" => parse_debug_args(rest, default_dir),
        "build" => parse_build_args(rest, default_dir),
        "cache" => parse_cache_args(rest),
        "ci" => parse_ci_args(rest, default_dir),
        "schema" => parse_schema_args(rest),
        "rpc" => parse_rpc_args(rest, default_dir),
        "mcp" => parse_mcp_args(rest, default_dir),
        unknown => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("unknown command '{unknown}'"),
        )
        .with_hint(
            "expected one of: detect, doctor, devices, device, web, device-ready, open-url, fingerprint, plan, verify-bundle, run:ios, start, sim, test, xcodebuild, fastlane, carthage, pods, debug, build, cache, ci, schema, rpc, mcp, --help, --version",
        )),
    }
}

/// Makes the paths that reach child processes absolute.
///
/// Build tools run inside the project, where a path relative to the user's directory names
/// something else.
fn resolve_paths(command: &mut Command, cwd: &Path) {
    let mut paths: Vec<&mut PathBuf> = Vec::new();
    match command {
        Command::Detect { project_dir, .. }
        | Command::Fingerprint { project_dir, .. }
        | Command::Plan { project_dir, .. }
        | Command::Fastlane { project_dir, .. }
        | Command::Carthage { project_dir, .. }
        | Command::Pods { project_dir, .. } => paths.push(project_dir),
        Command::Doctor { project_dir, .. } => paths.extend(project_dir),
        Command::DeviceReady(options) => paths.extend(&mut options.image),
        Command::RunIos(options) => {
            paths.push(&mut options.project_dir);
            paths.extend(&mut options.binary);
            paths.extend(&mut options.output);
            paths.extend(&mut options.build_dir);
            paths.extend(&mut options.dev_client_ipa);
        }
        Command::Start(options) => paths.push(&mut options.project_dir),
        Command::Test(options) => {
            paths.push(&mut options.project_dir);
            paths.extend(&mut options.xctest_bundle);
            paths.extend(&mut options.xctestrun);
            paths.extend(&mut options.result_bundle);
            paths.extend(&mut options.profdata_out);
            paths.extend(&mut options.lcov_out);
            paths.extend(&mut options.junit_out);
        }
        Command::Debug(DebugCommand::Lldb(options)) => {
            paths.push(&mut options.project_dir);
            paths.extend(&mut options.build_dir);
        }
        Command::Debug(DebugCommand::Profile(options)) => {
            paths.push(&mut options.project_dir);
            paths.extend(&mut options.build_dir);
        }
        Command::Debug(DebugCommand::Network(options)) => {
            paths.push(&mut options.project_dir);
            paths.extend(&mut options.build_dir);
        }
        Command::Debug(DebugCommand::NoXcode(options)) => {
            paths.push(&mut options.project_dir);
            paths.extend(&mut options.build_dir);
        }
        Command::Build(options) => {
            paths.push(&mut options.project_dir);
            paths.extend(&mut options.app_bundle);
            paths.extend(&mut options.output);
            paths.extend(&mut options.provisioning_profile);
        }
        Command::Ci(options) => paths.push(&mut options.project_dir),
        Command::Rpc(options) => paths.push(&mut options.project_dir),
        Command::Mcp(options) => paths.push(&mut options.project_dir),
        Command::Help
        | Command::Version
        | Command::Devices { .. }
        | Command::OpenUrl(_)
        | Command::VerifyBundle { .. }
        | Command::Sim(_)
        | Command::Xcodebuild { .. }
        | Command::Debug(
            DebugCommand::Tailnet(_) | DebugCommand::Symbolicate(_) | DebugCommand::Inspector(_),
        )
        | Command::Cache(_)
        | Command::Schema(_) => {}
    }
    for path in paths {
        // `components` drops `.`, so `xdev build .` and `xdev build` share one build directory.
        *path = cwd.join(&*path).components().collect();
    }
}

fn parse_dir_and_config_args(
    subcmd: &str,
    args: &[String],
    default_dir: &Path,
    is_plan: bool,
) -> Result<Command, XdevError> {
    let mut project_dir = default_dir.to_path_buf();
    let mut positional_set = false;
    let mut configuration = BuildConfiguration::Debug;
    let mut output_format = OutputFormat::Human;
    let mut idx: usize = 0;

    while idx < args.len() {
        let Some(token) = args.get(idx) else {
            break;
        };
        match token.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--json" => {
                output_format = OutputFormat::Json;
                idx += 1;
            }
            "--configuration" => {
                let Some(raw) = args.get(idx + 1) else {
                    return Err(XdevError::new(
                        ErrorCode::InvalidArgument,
                        "missing value for --configuration",
                    ));
                };
                configuration = if raw.eq_ignore_ascii_case("release") {
                    BuildConfiguration::Release
                } else if raw.eq_ignore_ascii_case("debug") {
                    BuildConfiguration::Debug
                } else {
                    return Err(XdevError::new(
                        ErrorCode::InvalidArgument,
                        format!("invalid --configuration '{raw}' (expected Debug or Release)"),
                    ));
                };
                idx += 2;
            }
            other if other.starts_with('-') => {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("unknown flag for {subcmd}: '{other}'"),
                ));
            }
            pos => {
                if positional_set {
                    return Err(XdevError::new(
                        ErrorCode::InvalidArgument,
                        format!("unexpected positional argument for {subcmd}: '{pos}'"),
                    ));
                }
                project_dir = PathBuf::from(pos);
                positional_set = true;
                idx += 1;
            }
        }
    }

    if is_plan {
        Ok(Command::Plan {
            project_dir,
            configuration,
            output_format,
        })
    } else {
        Ok(Command::Fingerprint {
            project_dir,
            configuration,
            output_format,
        })
    }
}

fn parse_device_ready(args: &[String]) -> Result<Command, XdevError> {
    if has_help_flag(args) {
        return Ok(Command::Help);
    }
    let usage = || {
        XdevError::new(
            ErrorCode::InvalidArgument,
            "usage: xdev device-ready [--device <udid>] [--image <path>] [--personalize] [--json]",
        )
    };
    let mut options = DeviceReadyOptions {
        udid: None,
        image: None,
        personalize: false,
        output_format: OutputFormat::Human,
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .filter(|s| !s.is_empty() && !s.starts_with('-'))
                .ok_or_else(usage)
        };
        match arg.as_str() {
            "--json" => options.output_format = OutputFormat::Json,
            "--personalize" => options.personalize = true,
            "--device" | "-d" if options.udid.is_none() => options.udid = Some(value()?.clone()),
            "--image" if options.image.is_none() => options.image = Some(PathBuf::from(value()?)),
            _ => return Err(usage()),
        }
    }
    Ok(Command::DeviceReady(options))
}

fn parse_open_url(args: &[String]) -> Result<Command, XdevError> {
    if has_help_flag(args) {
        return Ok(Command::Help);
    }
    // Never repeat an argument here. Even malformed links can contain tokens.
    let usage = || {
        XdevError::new(
            ErrorCode::InvalidArgument,
            "usage: xdev open-url <url> --app-id <bundle-id> [--device <udid>] [--json]",
        )
    };
    let mut url = None;
    let mut app_id = None;
    let mut udid = None;
    let mut output_format = OutputFormat::Human;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => output_format = OutputFormat::Json,
            "--app-id" if app_id.is_none() => {
                app_id = Some(
                    args.next()
                        .filter(|id| !id.starts_with('-'))
                        .ok_or_else(usage)?
                        .clone(),
                );
            }
            "-d" | "--device" if udid.is_none() => {
                udid = Some(
                    args.next()
                        .filter(|id| !id.is_empty() && !id.starts_with('-'))
                        .ok_or_else(usage)?
                        .clone(),
                );
            }
            value if !value.starts_with('-') && url.is_none() => url = Some(arg.clone()),
            _ => return Err(usage()),
        }
    }
    Ok(Command::OpenUrl(OpenUrlOptions {
        url: url.ok_or_else(usage)?,
        app_id: app_id.ok_or_else(usage)?,
        udid,
        output_format,
    }))
}

fn parse_doctor_args(args: &[String]) -> Result<Command, XdevError> {
    let mut project_dir: Option<PathBuf> = None;
    let mut output_format = OutputFormat::Human;

    for token in args {
        match token.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--json" => output_format = OutputFormat::Json,
            other if other.starts_with('-') => {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("unknown flag for doctor: '{other}'"),
                ));
            }
            path_arg => {
                if project_dir.is_some() {
                    return Err(XdevError::new(
                        ErrorCode::InvalidArgument,
                        format!("unexpected positional argument for doctor: '{path_arg}'"),
                    ));
                }
                project_dir = Some(PathBuf::from(path_arg));
            }
        }
    }

    Ok(Command::Doctor {
        project_dir,
        output_format,
    })
}

fn parse_format_only_args(
    name: &str,
    args: &[String],
    ctor: fn(OutputFormat) -> Command,
) -> Result<Command, XdevError> {
    let mut output_format = OutputFormat::Human;
    for token in args {
        match token.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--json" => output_format = OutputFormat::Json,
            other => {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("unknown flag for {name}: '{other}'"),
                ));
            }
        }
    }
    Ok(ctor(output_format))
}

fn parse_verify_bundle_args(args: &[String]) -> Result<Command, XdevError> {
    let mut app_bundle: Option<PathBuf> = None;
    let mut executable_name: Option<String> = None;
    let mut provider_mm: Option<PathBuf> = None;
    let mut output_format = OutputFormat::Human;
    let mut idx: usize = 0;

    while idx < args.len() {
        let Some(token) = args.get(idx) else {
            break;
        };
        match token.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--json" => {
                output_format = OutputFormat::Json;
                idx += 1;
            }
            "--provider" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err(XdevError::new(
                        ErrorCode::InvalidArgument,
                        "missing path after --provider",
                    ));
                };
                provider_mm = Some(PathBuf::from(val));
                idx += 2;
            }
            other if other.starts_with('-') => {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("unknown flag for verify-bundle: '{other}'"),
                ));
            }
            pos => {
                if app_bundle.is_none() {
                    app_bundle = Some(PathBuf::from(pos));
                } else if executable_name.is_none() {
                    executable_name = Some(pos.to_owned());
                } else {
                    return Err(XdevError::new(
                        ErrorCode::InvalidArgument,
                        format!("unexpected argument for verify-bundle: '{pos}'"),
                    ));
                }
                idx += 1;
            }
        }
    }

    let Some(bundle) = app_bundle else {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "verify-bundle requires <app_bundle_path> [executable_name]",
        ));
    };
    let exec = executable_name.unwrap_or_else(|| {
        bundle
            .file_stem()
            .map_or_default(|s| s.to_string_lossy().into_owned())
    });
    if exec.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "could not infer executable name from app bundle path; pass it explicitly",
        ));
    }
    Ok(Command::VerifyBundle {
        app_bundle: bundle,
        executable_name: exec,
        provider_mm,
        output_format,
    })
}

fn parse_run_subcommand(args: &[String], default_dir: &Path) -> Result<Command, XdevError> {
    let Some(platform) = args.first() else {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "missing platform after `run` (expected `xdev run:ios` or `xdev run ios`)",
        ));
    };
    let rest = args.get(1..).unwrap_or(&[]);
    if platform == "ios" {
        if has_help_flag(rest) {
            return Ok(Command::Help);
        }
        return Ok(Command::RunIos(parse_run_ios_args(rest, default_dir)?));
    }
    Err(XdevError::new(
        ErrorCode::InvalidArgument,
        format!("unsupported `run` target '{platform}' (only `ios` is supported)"),
    ))
}

fn parse_detect_args(args: &[String], default_dir: &Path) -> Result<Command, XdevError> {
    let mut project_dir = default_dir.to_path_buf();
    let mut positional_set = false;
    let mut output_format = OutputFormat::Human;

    for token in args {
        match token.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--json" => output_format = OutputFormat::Json,
            other if other.starts_with('-') => {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("unknown flag for detect: '{other}'"),
                ));
            }
            path_arg => {
                if positional_set {
                    return Err(XdevError::new(
                        ErrorCode::InvalidArgument,
                        format!("unexpected positional argument for detect: '{path_arg}'"),
                    ));
                }
                project_dir = PathBuf::from(path_arg);
                positional_set = true;
            }
        }
    }

    Ok(Command::Detect {
        project_dir,
        output_format,
    })
}

fn has_help_flag(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "-h" || arg == "--help")
}

/// Executes a parsed [`Command`] writing primary output to `stdout` and diagnostics to `stderr`.
///
/// In `--json` mode, `stdout` emits only valid JSON and human diagnostics never appear on `stdout`.
#[must_use]
pub fn execute(
    command: &Command,
    host: HostPlatform,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    match command {
        Command::Help => exit_for_write(&write!(stdout, "{}", usage_text())),
        Command::Version => exit_for_write(&writeln!(stdout, "xdev {XDEV_VERSION}")),
        Command::Detect {
            project_dir,
            output_format,
        } => run_detect(project_dir, host, *output_format, stdout, stderr),
        Command::Fingerprint {
            project_dir,
            configuration,
            output_format,
        } => run_fingerprint_core(
            project_dir,
            host,
            *configuration,
            *output_format,
            stdout,
            stderr,
        ),
        Command::VerifyBundle {
            app_bundle,
            executable_name,
            provider_mm,
            output_format,
        } => run_verify_bundle(
            app_bundle,
            executable_name,
            provider_mm.as_deref(),
            *output_format,
            stdout,
            stderr,
        ),
        Command::Schema(options) => run_schema_command(options, stdout),
        other => execute_runtime_or_stage_gated(other, host, stdout, stderr),
    }
}

fn execute_runtime_or_stage_gated(
    command: &Command,
    host: HostPlatform,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    if let Some((subcmd, fmt)) = runtime_only_subcommand_info(command) {
        return emit_runtime_only_error(subcmd, fmt, stdout, stderr);
    }
    match command {
        Command::Plan {
            project_dir,
            output_format,
            ..
        } => run_stage_gated(
            "plan",
            project_dir,
            host,
            *output_format,
            "run `xdev plan` through the full `xdev` binary",
            stdout,
            stderr,
        ),
        Command::RunIos(options) => run_stage_gated(
            "run:ios",
            &options.project_dir,
            host,
            options.output_format,
            "Stage 1 (Pod/SwiftPM compiler + USB install) implements `xdev run:ios`",
            stdout,
            stderr,
        ),
        Command::Start(options) => run_stage_gated(
            "start",
            &options.project_dir,
            host,
            options.output_format,
            "Stage 2 (Metro + USB/LAN HMR lifecycle) implements `xdev start`",
            stdout,
            stderr,
        ),
        _ => EXIT_OK,
    }
}

fn runtime_only_subcommand_info(command: &Command) -> Option<(&'static str, OutputFormat)> {
    match command {
        Command::Doctor { output_format, .. } => Some(("doctor", *output_format)),
        Command::DeviceReady(options) => Some(("device-ready", options.output_format)),
        Command::OpenUrl(options) => Some(("open-url", options.output_format)),
        Command::Devices { output_format } => Some(("devices", *output_format)),
        Command::Sim(sim_cmd) => Some(("sim", sim_cmd.output_format())),
        Command::Test(TestOptions { output_format, .. }) => Some(("test", *output_format)),
        Command::Debug(debug_cmd) => Some(("debug", debug_cmd.output_format())),
        Command::Xcodebuild { parsed, .. } => Some((
            "xcodebuild",
            if parsed.json {
                OutputFormat::Json
            } else {
                OutputFormat::Human
            },
        )),
        Command::Fastlane { output_format, .. } => Some(("fastlane", *output_format)),
        Command::Carthage { output_format, .. } => Some(("carthage", *output_format)),
        Command::Pods { output_format, .. } => Some(("pods", *output_format)),
        Command::Build(options) => Some(("build", options.output_format)),
        Command::Cache(options) => Some(("cache", options.output_format)),
        Command::Ci(options) => Some(("ci", options.output_format)),
        Command::Rpc(options) => Some(("rpc", options.output_format)),
        Command::Mcp(_) => Some(("mcp", OutputFormat::Json)),
        _ => None,
    }
}

fn run_schema_command(options: &SchemaCommandOptions, stdout: &mut dyn Write) -> u8 {
    let payload = match options.format {
        SchemaFormat::Unified => crate::automation::export_unified_schema(),
        SchemaFormat::Mcp => crate::automation::mcp_tools_list(),
        SchemaFormat::Gpui => serde_json::to_value(crate::automation::gpui_control_manifest())
            .unwrap_or(serde_json::Value::Null),
    };
    let Ok(rendered) = serde_json::to_string_pretty(&payload) else {
        return EXIT_ERROR;
    };
    exit_for_write(&writeln!(stdout, "{rendered}"))
}

fn emit_runtime_only_error(
    subcmd: &str,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    emit_error(
        &XdevError::new(
            ErrorCode::StageUnimplemented,
            format!("`{subcmd}` requires the xdev runtime binary"),
        ),
        output_format,
        stdout,
        stderr,
    )
}

fn exit_for_write(result: &std::io::Result<()>) -> u8 {
    if result.is_ok() { EXIT_OK } else { EXIT_ERROR }
}

fn run_detect(
    project_dir: &Path,
    host: HostPlatform,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    match detect_project(project_dir, host) {
        Ok(summary) => write_project_summary(&summary, output_format, stdout),
        Err(err) => emit_error(&err, output_format, stdout, stderr),
    }
}

#[derive(serde::Serialize)]
struct FingerprintPayload {
    sha256: String,
    files_hashed: usize,
    kind: crate::model::ProjectKind,
    configuration: BuildConfiguration,
    cache_hit: bool,
}

fn run_fingerprint_core(
    project_dir: &Path,
    host: HostPlatform,
    configuration: BuildConfiguration,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let summary = match detect_project(project_dir, host) {
        Ok(s) => s,
        Err(err) => return emit_error(&err, output_format, stdout, stderr),
    };
    let ctx = crate::fingerprint::FingerprintContext {
        kind: summary.kind,
        configuration,
        target_triple: None,
        scheme: None,
        metro_port: None,
        packager_host: None,
        bundler_policy: None,
        swift_version: None,
        darwin_sdk_version: None,
        xdev_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        xtool_version: None,
        excluded_modules: Vec::new(),
        extra_native_dirs: Vec::new(),
    };
    let fp = match crate::fingerprint::compute_native_fingerprint(project_dir, &ctx) {
        Ok(val) => val,
        Err(err) => return emit_error(&err, output_format, stdout, stderr),
    };
    let cache_path = project_dir.join(".xdev/build/fingerprint-cache.json");
    let cache_hit = crate::fingerprint::NativeBuildCache::load_or_empty(&cache_path)
        .is_ok_and(|cache| cache.lookup_valid(&fp.sha256).is_some());

    let payload = FingerprintPayload {
        sha256: fp.sha256,
        files_hashed: fp.files_hashed,
        kind: fp.kind,
        configuration: fp.configuration,
        cache_hit,
    };

    match output_format {
        OutputFormat::Json => match serde_json::to_string_pretty(&payload) {
            Ok(json) => exit_for_write(&writeln!(stdout, "{json}")),
            Err(_) => EXIT_ERROR,
        },
        OutputFormat::Human => exit_for_write(&writeln!(
            stdout,
            "fingerprint: {} (files: {}, kind: {:?}, cache_hit: {})",
            payload.sha256, payload.files_hashed, payload.kind, payload.cache_hit
        )),
    }
}

#[derive(serde::Serialize)]
struct VerifyPayload {
    ok: bool,
    rpath: crate::macho::RpathAuditReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    fabric: Option<crate::macho::FabricAuditReport>,
}

fn run_verify_bundle(
    app_bundle: &Path,
    executable_name: &str,
    provider_mm: Option<&Path>,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let rpath = match crate::macho::verify_app_rpath_dependencies(app_bundle, executable_name) {
        Ok(report) => report,
        Err(err) => return emit_error(&err, output_format, stdout, stderr),
    };
    let fabric = if let Some(provider_path) = provider_mm {
        let src = match std::fs::read_to_string(provider_path) {
            Ok(text) => text,
            Err(err) => {
                return emit_error(
                    &XdevError::io(provider_path, &err),
                    output_format,
                    stdout,
                    stderr,
                );
            }
        };
        match crate::macho::verify_fabric_components(&app_bundle.join(executable_name), &src) {
            Ok(report) => Some(report),
            Err(err) => return emit_error(&err, output_format, stdout, stderr),
        }
    } else {
        None
    };

    let passed = rpath.missing_libraries.is_empty()
        && fabric
            .as_ref()
            .is_none_or(|rep| rep.missing_classes.is_empty());

    let payload = VerifyPayload {
        ok: passed,
        rpath,
        fabric,
    };

    match output_format {
        OutputFormat::Json => match serde_json::to_string_pretty(&payload) {
            Ok(json) => {
                let written = exit_for_write(&writeln!(stdout, "{json}"));
                if passed { written } else { EXIT_ERROR }
            }
            Err(_) => EXIT_ERROR,
        },
        OutputFormat::Human => {
            let written = exit_for_write(&write_human_verify(
                &payload.rpath,
                payload.fabric.as_ref(),
                stdout,
            ));
            if passed { written } else { EXIT_ERROR }
        }
    }
}

fn write_human_verify(
    rpath: &crate::macho::RpathAuditReport,
    fabric: Option<&crate::macho::FabricAuditReport>,
    stdout: &mut dyn Write,
) -> std::io::Result<()> {
    writeln!(
        stdout,
        "rpath: checked {} binaries, {} missing",
        rpath.binaries_checked,
        rpath.missing_libraries.len()
    )?;
    for missing in &rpath.missing_libraries {
        writeln!(stdout, "  missing: {missing}")?;
    }
    if let Some(rep) = fabric {
        writeln!(
            stdout,
            "fabric: checked {} classes, {} missing",
            rep.classes_checked,
            rep.missing_classes.len()
        )?;
        for missing in &rep.missing_classes {
            writeln!(stdout, "  missing class: {missing}")?;
        }
    }
    Ok(())
}

fn run_stage_gated(
    command_name: &str,
    project_dir: &Path,
    host: HostPlatform,
    output_format: OutputFormat,
    stage_note: &str,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let summary = match detect_project(project_dir, host) {
        Ok(summary) => summary,
        Err(err) => return emit_error(&err, output_format, stdout, stderr),
    };

    let err = XdevError::new(
        ErrorCode::StageUnimplemented,
        format!(
            "`xdev {command_name}` is not yet implemented in Stage 0 (detected {:?} project for {:?} backend)",
            summary.kind, summary.recommended_backend
        ),
    )
    .with_hint(stage_note);
    emit_error(&err, output_format, stdout, stderr)
}

fn write_project_summary(
    summary: &ProjectSummary,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
) -> u8 {
    match output_format {
        OutputFormat::Json => match serde_json::to_string_pretty(summary) {
            Ok(json) => exit_for_write(&writeln!(stdout, "{json}")),
            Err(_) => EXIT_ERROR,
        },
        OutputFormat::Human => exit_for_write(&write_human_summary(summary, stdout)),
    }
}

fn write_human_summary(summary: &ProjectSummary, stdout: &mut dyn Write) -> std::io::Result<()> {
    writeln!(stdout, "project_dir: {}", summary.project_dir.display())?;
    writeln!(stdout, "kind: {:?}", summary.kind)?;
    writeln!(stdout, "backend: {:?}", summary.recommended_backend)?;
    if let Some(name) = &summary.package_name {
        writeln!(stdout, "package: {name}")?;
    }
    if let Some(expo) = &summary.expo_version {
        writeln!(stdout, "expo: {expo}")?;
    }
    if let Some(rn) = &summary.react_native_version {
        writeln!(stdout, "react_native: {rn}")?;
    }
    if let Some(nitro_ui) = &summary.nitro_ui_version {
        writeln!(stdout, "nitro_ui: {nitro_ui}")?;
    }
    Ok(())
}

/// Formats and emits an [`XdevError`] according to output format discipline.
#[must_use]
pub fn emit_error(
    err: &XdevError,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    match output_format {
        OutputFormat::Json => {
            #[derive(serde::Serialize)]
            struct ErrorPayload<'a> {
                ok: bool,
                code: ErrorCode,
                message: &'a str,
                #[serde(skip_serializing_if = "Option::is_none")]
                hint: Option<&'a str>,
            }
            let payload = ErrorPayload {
                ok: false,
                code: err.code(),
                message: err.message(),
                hint: err.hint(),
            };
            if let Ok(json) = serde_json::to_string_pretty(&payload)
                && writeln!(stdout, "{json}").is_err()
            {
                return EXIT_ERROR;
            }
        }
        OutputFormat::Human => {
            if writeln!(stderr, "error: {err}").is_err() {
                return EXIT_ERROR;
            }
        }
    }
    EXIT_ERROR
}

/// Returns the static top-level help text for `xdev`.
#[must_use]
pub const fn usage_text() -> &'static str {
    USAGE
}

const USAGE: &str = "xdev: Build, install, and live-reload Expo, React Native, and NitroUI iOS apps on Linux (macOS passthrough)\n\
\n\
USAGE:\n\
  xdev detect [dir] [--json]\n\
  xdev doctor [dir] [--json]\n\
  xdev devices [--json]\n\
  xdev device-ready [--device <udid>] [--image <path>] [--personalize] [--json]\n\
      --image accepts DeviceSupport, Restore, Xcode.app, Xcode.xip, XcodeSystemResources.pkg or iOS_DDI.dmg.\n\
      --personalize sends ECID, chip and board identifiers and nonce to Apple for signing.\n\
  xdev open-url <url> --app-id <bundle-id> [--device <udid>] [--json]\n\
  xdev fingerprint [dir] [--configuration Debug|Release] [--json]\n\
  xdev plan [dir] [--configuration Debug|Release] [--json]\n\
  xdev verify-bundle <app.app> [executable] [--provider <mm>] [--json]\n\
  xdev run:ios [dir] [options]\n\
  xdev start [dir] [options]\n\
  xdev sim list [devices|devicetypes|runtimes|pairs] [--available] [--os <os>] [--arch <arch>] [--json]\n\
  xdev sim create <name> <device-type> [runtime] [--json]\n\
  xdev sim delete <device> [--json]\n\
  xdev sim erase <device> [--json]\n\
  xdev sim bootstatus <device> [-b] [--json]\n\
  xdev sim install <device> <app-or-archive> [--os <os>] [--arch <arch>] [--json]\n\
      Accepts .app or .xcarchive directories, plus unencrypted .ipa or .zip files on Linux.\n\
  xdev sim <boot|shutdown|clone|pair|unpair|launch|logs> ... [--json]\n\
  xdev test [dir] [--device <sim>] [--os <os>] [--arch x86_64|arm64] [--xctestrun <path>] [--xctest-bundle <path>] [--only-testing <id>] [--skip-testing <id>] [--result-bundle <dir>] [--coverage] [--profdata-out <path>] [--lcov-out <path>] [--junit-out <path>] [--json]\n\
  xdev xcodebuild [args...]\n\
  xdev fastlane <lane> [dir] [--json]\n\
  xdev carthage <bootstrap|update|plan> [dir] [--json]\n\
  xdev pods <install|plan> [dir] [--json]\n\
  xdev device <command> [options]   Work with a connected iPhone or iPad\n\
  xdev web <command> [options]      Inspect Safari and WKWebView on a physical device\n\
  xdev debug <lldb|tailnet|symbolicate|inspector|profile|network|no-xcode> [options]\n\
  xdev build [dir] [--release] [--app-bundle <path>] [--output <ipa>] [--export-method app-store|ad-hoc|development] [--profile <path>] [--upload] [--no-verify] [--dry-run] [--json]\n\
  xdev cache prune [--dry-run] [--keep <N>] [--json]\n\
  xdev cache <status|pull|push|du|clean> [--project <dir>] [--all] [--triple <t>] [--swift <v>] [--fingerprint <fp>] [--json]\n\
  xdev ci init [--output <path>] [--shards <n>] [--remote-cache] [--json]\n\
  xdev schema [--format unified|mcp|gpui] [--json]\n\
  xdev rpc serve [--socket <path>] [--max-requests <n>] [--json]\n\
  xdev mcp [--project <dir>]\n\
  xdev --help | --version\n\
\n\
DEBUG SUBCOMMANDS (Stage 5.2):\n\
  xdev debug lldb         Managed LLDB with isolated libpython (usb|tailnet|simulator) + simctl debugserver (probe|lldb-config|serve)\n\
  xdev debug tailnet      iOS >= 27 wireless RemotePairing deploy with 0600 pairing check\n\
  xdev debug symbolicate  Local .ips/.crash symbolication via Mach-O UUID + llvm-symbolizer\n\
  xdev debug inspector    Inspect simulator WebKit via simctl web_inspector. For an iPhone or iPad, use xdev web.\n\
  xdev debug profile      Guest perf_event_open hook or folded stacks -> SVG flamegraph\n\
  xdev debug network      Zero-proxy loopback network capture & fault/mock rule validation\n\
  xdev debug no-xcode     Experimental sdk-free TBD v4 link-stub workspace inside .xdev/build\n\
\n\
RUN:IOS OPTIONS (matches `expo run:ios` + ADR-003 fast-path; defaults to booted/available simulator, or USB device with `-d <udid>`):\n\
  -d, --device [name|generic]   Target simulator name/UDID, USB device UDID, or generic build;\n\
                                without a value, choose from a list (first entry: a simulator)\n\
      --simulator               Force Apple simulator mode via `simctl` (default when a simulator is available)\n\
      --os <os>                 Simulator OS (ios|ipados|tvos|watchos|visionos)\n\
      --arch <arch>             Simulator CPU slice (x86_64|arm64|universal)\n\
      --configuration <cfg>     Debug (default) or Release\n\
  -p, --port <port>             Metro bundler port (default: 8081)\n\
      --scheme [scheme]         Xcode scheme name\n\
      --binary <path>           Prebuilt .app/.ipa to install\n\
  -o, --output <path>           Output path for build artifact\n\
      --dev-client <path>       Install Dev Client .app/.ipa/.xcarchive and start Metro\n\
      --build-dir <dir>         Override the Linux build directory for this run\n\
      --no-build-cache          Bypass cached native build artifacts\n\
      --no-install              Build without installing to a device\n\
      --skip-preflight          Build for a USB device without first checking Apple sign-in\n\
      --no-bundler              Skip starting the Metro bundler\n\
      --unstable-rebundle       Re-embed JS without rebuilding native targets\n\
      --json                    Emit machine-readable JSON on stdout\n\
\n\
START OPTIONS (matches `expo start`):\n\
  -a, --android | -i, --ios | -w, --web   Open target platform\n\
  -d, --dev-client | -g, --go             Target Dev Client or Expo Go\n\
  -c, --clear, --reset-cache              Clear bundler caches\n\
  -m, --host <lan|tunnel|localhost>       Host reachability mode\n\
      --lan | --tunnel [provider] | --localhost\n\
      --no-dev | --minify | --offline | --https\n\
      --max-workers <n> | --scheme <name> | -p, --port <port>\n\
      --private-key-path <path> | --json\n";

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;
    use crate::model::{
        BuildCachePolicy, BundleMode, BundlerPolicy, CacheResetPolicy, DeviceSelector,
        InstallPolicy, MetroHostMode, MinifyPolicy, NetworkMode, StartRuntimeTarget,
        TransportScheme,
    };

    #[test]
    fn device_ready_needs_explicit_personalization() {
        let parse = |values: &[&str]| parse_command(&args(values), Path::new("/app"));
        assert!(matches!(
            parse(&["device-ready"]),
            Ok(Command::DeviceReady(DeviceReadyOptions {
                personalize: false,
                ..
            }))
        ));
        assert_eq!(
            parse(&[
                "device-ready",
                "--device",
                "AA",
                "--image",
                "Restore",
                "--personalize",
                "--json"
            ])
            .unwrap(),
            Command::DeviceReady(DeviceReadyOptions {
                udid: Some("AA".into()),
                image: Some("/app/Restore".into()),
                personalize: true,
                output_format: OutputFormat::Json
            })
        );
        assert!(parse(&["device-ready", "--image", "--personalize"]).is_err());
    }

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_run_ios_flags_matching_expo_cli() {
        let parsed = parse_command(
            &args(&[
                "run:ios",
                "apps/mobile",
                "--configuration",
                "Release",
                "-d",
                "My iPad",
                "-p",
                "8082",
                "--scheme",
                "Harbour",
                "--dev-client",
                "dev.ipa",
                "--no-build-cache",
                "--no-install",
                "--skip-preflight",
                "--no-bundler",
                "--json",
            ]),
            Path::new("/workspace"),
        )
        .unwrap();

        let Command::RunIos(opts) = parsed else {
            panic!("expected RunIos command");
        };
        assert_eq!(opts.project_dir, PathBuf::from("/workspace/apps/mobile"));
        assert_eq!(opts.configuration, BuildConfiguration::Release);
        assert_eq!(opts.device, DeviceSelector::Named("My iPad".to_owned()));
        assert_eq!(opts.port, 8082);
        assert_eq!(opts.scheme.as_deref(), Some("Harbour"));
        assert!(opts.skip_preflight);
        assert_eq!(
            opts.dev_client_ipa,
            Some(PathBuf::from("/workspace/dev.ipa"))
        );
        assert_eq!(opts.build_cache, BuildCachePolicy::Bypass);
        assert_eq!(opts.install, InstallPolicy::SkipInstall);
        assert_eq!(opts.bundler, BundlerPolicy::Skip);
        assert_eq!(opts.output_format, OutputFormat::Json);
    }

    #[test]
    fn makes_paths_absolute_because_build_tools_run_inside_the_project() {
        let cwd = Path::new("/workspace");
        for (arg, expected) in [
            ("app", "/workspace/app"),
            ("./app/", "/workspace/app"),
            (".", "/workspace"),
            ("../app", "/workspace/../app"),
            ("/elsewhere/app", "/elsewhere/app"),
        ] {
            let parsed = parse_command(
                &args(&[
                    "build",
                    arg,
                    "--output",
                    "out/app.ipa",
                    "--app-bundle",
                    "Demo.app",
                ]),
                cwd,
            )
            .unwrap();
            let Command::Build(opts) = parsed else {
                panic!("expected Build command");
            };
            assert_eq!(opts.project_dir.as_os_str(), expected, "{arg}");
            assert_eq!(opts.output, Some(PathBuf::from("/workspace/out/app.ipa")));
            assert_eq!(opts.app_bundle, Some(PathBuf::from("/workspace/Demo.app")));
            assert_eq!(opts.provisioning_profile, None);
        }
        for subcommand in ["detect", "plan", "fingerprint", "start", "test", "run:ios"] {
            let parsed = parse_command(&args(&[subcommand, "app"]), cwd).unwrap();
            assert!(
                format!("{parsed:?}").contains("project_dir: \"/workspace/app\""),
                "{subcommand}: {parsed:?}"
            );
        }
    }

    #[test]
    fn parses_run_ios_generic_device_and_space_alias() {
        let parsed = parse_command(
            &args(&["run", "ios", "--device", "generic"]),
            Path::new("/app"),
        )
        .unwrap();
        let Command::RunIos(opts) = parsed else {
            panic!("expected RunIos command");
        };
        assert_eq!(opts.project_dir, PathBuf::from("/app"));
        assert_eq!(opts.device, DeviceSelector::GenericBuildOnly);
    }

    #[test]
    fn parses_start_flags_matching_expo_cli() {
        let parsed = parse_command(
            &args(&[
                "start",
                "-i",
                "--dev-client",
                "--clear",
                "--localhost",
                "--no-dev",
                "--minify",
                "--offline",
                "--https",
                "--max-workers",
                "4",
                "-p",
                "8090",
                "--scheme",
                "harbour",
            ]),
            Path::new("/app"),
        )
        .unwrap();

        let Command::Start(opts) = parsed else {
            panic!("expected Start command");
        };
        assert!(opts.platforms.ios);
        assert!(!opts.platforms.android);
        assert_eq!(opts.runtime_target, StartRuntimeTarget::DevClient);
        assert_eq!(opts.cache_reset, CacheResetPolicy::Clear);
        assert_eq!(opts.host_mode, MetroHostMode::Localhost);
        assert_eq!(opts.bundle_mode, BundleMode::Production);
        assert_eq!(opts.minify, MinifyPolicy::Minify);
        assert_eq!(opts.network_mode, NetworkMode::Offline);
        assert_eq!(opts.transport, TransportScheme::Https);
        assert_eq!(opts.max_workers, Some(4));
        assert_eq!(opts.port, 8090);
        assert_eq!(opts.scheme.as_deref(), Some("harbour"));
    }

    #[test]
    fn rejects_invalid_flags_and_negative_space_inputs() {
        assert_eq!(
            parse_command(&args(&["run:ios", "-p", "0"]), Path::new("/a"))
                .unwrap_err()
                .code(),
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            parse_command(
                &args(&["run:ios", "--configuration", "Beta"]),
                Path::new("/a")
            )
            .unwrap_err()
            .code(),
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            parse_command(&args(&["start", "--dev-client", "--go"]), Path::new("/a"))
                .unwrap_err()
                .code(),
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            parse_command(&args(&["start", "--lan", "--localhost"]), Path::new("/a"))
                .unwrap_err()
                .code(),
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            parse_command(&args(&["start", "--max-workers", "0"]), Path::new("/a"))
                .unwrap_err()
                .code(),
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            parse_command(&args(&["unknown-cmd"]), Path::new("/a"))
                .unwrap_err()
                .code(),
            ErrorCode::InvalidArgument
        );

        let too_many: Vec<String> = (0..=ARGS_COUNT_MAX).map(|_| "--json".to_owned()).collect();
        assert_eq!(
            parse_command(&too_many, Path::new("/a"))
                .unwrap_err()
                .code(),
            ErrorCode::InvalidArgument
        );
    }

    #[test]
    fn execute_detect_json_emits_valid_json_only_on_stdout() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"name": "demo", "dependencies": {"expo": "~58.0.26"}}"#,
        )
        .unwrap();

        let cmd = Command::Detect {
            project_dir: dir.path().to_path_buf(),
            output_format: OutputFormat::Json,
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = execute(&cmd, HostPlatform::Linux, &mut stdout, &mut stderr);
        assert_eq!(code, EXIT_OK);
        assert_eq!(stderr, [] as [u8; 0]);

        let parsed: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(parsed["kind"], "expo");
        assert_eq!(parsed["recommended_backend"], "linux_native");
    }

    #[test]
    fn execute_stage_gated_run_ios_reports_clean_json_error() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"name": "demo", "dependencies": {"expo": "~58.0.26"}}"#,
        )
        .unwrap();

        let cmd = parse_command(
            &args(&["run:ios", dir.path().to_str().unwrap(), "--json"]),
            dir.path(),
        )
        .unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = execute(&cmd, HostPlatform::Linux, &mut stdout, &mut stderr);
        assert_eq!(code, EXIT_ERROR);
        assert_eq!(stderr, [] as [u8; 0]);

        let parsed: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(parsed["ok"], false);
        assert_eq!(parsed["code"], "stage_unimplemented");
    }

    #[test]
    fn parses_doctor_optional_dir_and_json() {
        let plain = parse_command(&args(&["doctor", "--json"]), Path::new("/w")).unwrap();
        assert_eq!(
            plain,
            Command::Doctor {
                project_dir: None,
                output_format: OutputFormat::Json,
            }
        );

        let targeted =
            parse_command(&args(&["doctor", "/tmp/demo", "--json"]), Path::new("/w")).unwrap();
        assert_eq!(
            targeted,
            Command::Doctor {
                project_dir: Some(PathBuf::from("/tmp/demo")),
                output_format: OutputFormat::Json,
            }
        );

        assert_eq!(
            parse_command(&args(&["doctor", "a", "b"]), Path::new("/w"))
                .unwrap_err()
                .code(),
            ErrorCode::InvalidArgument
        );
    }

    #[test]
    fn parses_cache_du_and_clean_options_and_rejects_conflicting_flags() {
        let Command::Cache(du_opts) =
            parse_command(&args(&["cache", "du", "--json"]), Path::new("/w")).unwrap()
        else {
            panic!("expected Cache Du");
        };
        assert_eq!(du_opts.action, CacheAction::Du { project_dir: None });
        assert_eq!(du_opts.output_format, OutputFormat::Json);

        let Command::Cache(clean_all) =
            parse_command(&args(&["cache", "clean", "--all"]), Path::new("/w")).unwrap()
        else {
            panic!("expected Cache Clean");
        };
        assert_eq!(
            clean_all.action,
            CacheAction::Clean {
                project_dir: None,
                all: true,
            }
        );

        assert_eq!(
            parse_command(
                &args(&["cache", "clean", "--all", "--project", "/tmp/a"]),
                Path::new("/w")
            )
            .unwrap_err()
            .code(),
            ErrorCode::InvalidArgument
        );
    }
}
