//! Thin CLI entry point for StackFlip `xdev`.
//!
//! Process-global reads (`std::env::args_os`, `std::env::var_os`, and `std::env::current_dir`)
//! are isolated in [`collect_process_inputs`]; all parsing, validation, detection, and build logic
//! accept explicit inputs.

#![forbid(unsafe_code)]

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use xdev_core::cli::{Command, EXIT_ERROR, EXIT_OK, emit_error, execute, parse_command};
use xdev_core::detect::detect_project;
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::{
    BundleMode, BundlerPolicy, CacheResetPolicy, HostPlatform, MetroHostMode, MinifyPolicy,
    NetworkMode, OutputFormat, ProjectKind, RunIosOptions, StartOptions, StartPlatforms,
    StartRuntimeTarget, TransportScheme,
};
use xdev_runtime::bare_rn::run_linux_bare_rn_build;
use xdev_runtime::expo_build::run_linux_expo_build;
use xdev_runtime::metro::{run_dev_client_fast_path, run_linux_start};
use xdev_runtime::nitro_ui::run_linux_nitro_ui_build;
use xdev_runtime::passthrough::{
    execute_passthrough, plan_run_ios_passthrough, plan_start_passthrough,
};
use xdev_runtime::plan::plan_project_build;
use xdev_runtime::toolchain::{
    EnvSnapshot, ToolchainProbe, probe_toolchain, resolve_usbmuxd_socket,
};
use xdev_runtime::usbmux::list_usb_devices;

#[expect(
    clippy::disallowed_methods,
    reason = "binary entry point boundary captures argv, working directory, and EnvSnapshot once"
)]
fn collect_process_inputs() -> (Vec<String>, PathBuf, EnvSnapshot) {
    let args = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let env = EnvSnapshot {
        path: std::env::var("PATH").unwrap_or_default(),
        home: std::env::var_os("HOME").map(PathBuf::from),
        xtoolbox_home: std::env::var_os("XTOOLBOX_HOME").map(PathBuf::from),
        xtoolbox_xtool: std::env::var_os("XTOOLBOX_XTOOL").map(PathBuf::from),
        xtoolbox_swift: std::env::var_os("XTOOLBOX_SWIFT").map(PathBuf::from),
        xtoolbox_darwin_sdk: std::env::var_os("XTOOLBOX_DARWIN_SDK").map(PathBuf::from),
        xtoolbox_cache_dir: std::env::var_os("XTOOLBOX_CACHE_DIR").map(PathBuf::from),
        xtoolbox_simctl: std::env::var_os("XTOOLBOX_SIMCTL").map(PathBuf::from),
        xdg_data_home: std::env::var_os("XDG_DATA_HOME").map(PathBuf::from),
        xdg_cache_home: std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from),
        usbmuxd_socket_address: std::env::var("USBMUXD_SOCKET_ADDRESS").ok(),
        xdev_maven_base_url: std::env::var("XDEV_MAVEN_BASE_URL").ok(),
        xdev_offline: matches!(
            std::env::var("XDEV_OFFLINE").ok().as_deref().map(str::trim),
            Some("1" | "true" | "yes")
        ),
        packager_hostname: std::env::var("REACT_NATIVE_PACKAGER_HOSTNAME").ok(),
        exclude_expo: std::env::var("XDEV_EXCLUDE_EXPO").ok(),
        xdev_build_dir: std::env::var_os("XDEV_BUILD_DIR").map(PathBuf::from),
        xdev_cache_dir: std::env::var_os("XDEV_CACHE_DIR").map(PathBuf::from),
    };
    (args, cwd, env)
}

fn main() -> ExitCode {
    let (args, cwd, env) = collect_process_inputs();
    let wants_json = args.iter().any(|arg| arg == "--json");
    let output_format = if wants_json {
        OutputFormat::Json
    } else {
        OutputFormat::Human
    };
    let host = HostPlatform::current();
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();

    let code = match parse_command(&args, &cwd) {
        Ok(Command::Doctor { output_format: fmt }) => {
            run_doctor(host, &env, fmt, &mut stdout, &mut stderr)
        }
        Ok(Command::Devices { output_format: fmt }) => {
            run_devices(&env, fmt, &mut stdout, &mut stderr)
        }
        Ok(Command::Plan {
            project_dir,
            configuration,
            output_format: fmt,
        }) => run_plan(
            &project_dir,
            configuration,
            host,
            &env,
            fmt,
            &mut stdout,
            &mut stderr,
        ),
        Ok(Command::RunIos(options)) => {
            run_ios_command(&options, host, &env, &mut stdout, &mut stderr)
        }
        Ok(Command::Start(options)) => {
            run_start_command(&options, host, &env, &mut stdout, &mut stderr)
        }
        Ok(other) => execute(&other, host, &mut stdout, &mut stderr),
        Err(err) => emit_error(&err, output_format, &mut stdout, &mut stderr),
    };

    ExitCode::from(code)
}

fn run_doctor(
    host: HostPlatform,
    env: &EnvSnapshot,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
    _stderr: &mut dyn Write,
) -> u8 {
    let probe = probe_toolchain(host, env);
    let ready = host == HostPlatform::MacOs || probe.ready_for_linux_build();
    let write_res = match output_format {
        OutputFormat::Json => serde_json::to_string_pretty(&probe).map_or_else(
            |_| Err(io::Error::other("json error")),
            |json| writeln!(stdout, "{json}"),
        ),
        OutputFormat::Human => write_human_doctor(&probe, stdout),
    };
    if write_res.is_err() {
        return EXIT_ERROR;
    }
    if ready { EXIT_OK } else { EXIT_ERROR }
}

fn write_human_doctor(probe: &ToolchainProbe, stdout: &mut dyn Write) -> io::Result<()> {
    writeln!(stdout, "host: {:?}", probe.host)?;
    writeln!(
        stdout,
        "swift: {}",
        probe.swift_version.as_deref().unwrap_or("missing")
    )?;
    writeln!(
        stdout,
        "xtool: {} (floor >= 1.24.0: {})",
        probe.xtool_version.as_deref().unwrap_or("missing"),
        probe.xtool_meets_floor
    )?;
    writeln!(
        stdout,
        "darwin_sdk: {}",
        probe
            .darwin_sdk
            .as_ref()
            .map_or("missing", |s| s.sdk_version.as_str())
    )?;
    writeln!(stdout, "usbmuxd: {}", probe.usbmuxd_available)?;
    for issue in &probe.issues {
        writeln!(stdout, "issue: {issue}")?;
    }
    Ok(())
}

fn run_devices(
    env: &EnvSnapshot,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let sock_path = resolve_usbmuxd_socket(env);
    let devices = match list_usb_devices(&sock_path) {
        Ok(list) => list,
        Err(err) => return emit_error(&err, output_format, stdout, stderr),
    };
    let res = match output_format {
        OutputFormat::Json => serde_json::to_string_pretty(&devices).map_or_else(
            |_| Err(io::Error::other("json error")),
            |json| writeln!(stdout, "{json}"),
        ),
        OutputFormat::Human => write_human_devices(&devices, stdout),
    };
    if res.is_ok() { EXIT_OK } else { EXIT_ERROR }
}

fn write_human_devices(
    devices: &[xdev_runtime::usbmux::UsbDevice],
    stdout: &mut dyn Write,
) -> io::Result<()> {
    if devices.is_empty() {
        return writeln!(stdout, "no USB iOS devices detected");
    }
    for dev in devices {
        writeln!(
            stdout,
            "id={} udid={} transport={}",
            dev.device_id, dev.udid, dev.connection_type
        )?;
    }
    Ok(())
}

fn run_ios_command(
    options: &RunIosOptions,
    host: HostPlatform,
    env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let summary = match detect_project(&options.project_dir, host) {
        Ok(summary) => summary,
        Err(err) => return emit_error(&err, options.output_format, stdout, stderr),
    };

    if let Some(ipa_path) = &options.dev_client_ipa {
        return run_dev_client_cli(summary.kind, ipa_path, options, host, env, stdout, stderr);
    }

    if host == HostPlatform::MacOs {
        return match plan_run_ios_passthrough(summary.kind, options)
            .and_then(|inv| execute_passthrough(&inv))
        {
            Ok(code) => code,
            Err(err) => emit_error(&err, options.output_format, stdout, stderr),
        };
    }

    let probe = probe_toolchain(host, env);
    match summary.kind {
        ProjectKind::Expo => match run_linux_expo_build(options, &probe, env) {
            Ok(report) => emit_json_or_human_build(&report, options.output_format, stdout),
            Err(err) => emit_error(&err, options.output_format, stdout, stderr),
        },
        ProjectKind::NitroUi => match run_linux_nitro_ui_build(options, &probe, env) {
            Ok(report) => emit_json_or_human_nitro_build(&report, options.output_format, stdout),
            Err(err) => emit_error(&err, options.output_format, stdout, stderr),
        },
        ProjectKind::BareReactNative => match run_linux_bare_rn_build(options, &probe, env) {
            Ok(report) => emit_json_or_human_bare_rn_build(&report, options.output_format, stdout),
            Err(err) => emit_error(&err, options.output_format, stdout, stderr),
        },
        ProjectKind::SwiftPackage => {
            let err = XdevError::new(
                ErrorCode::StageUnimplemented,
                "Linux `run:ios` for standalone SwiftPackage workspaces is handled directly by `xtool dev build`",
            );
            emit_error(&err, options.output_format, stdout, stderr)
        }
    }
}

fn run_plan(
    project_dir: &std::path::Path,
    configuration: xdev_core::model::BuildConfiguration,
    host: HostPlatform,
    env: &EnvSnapshot,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let probe = probe_toolchain(host, env);
    match plan_project_build(project_dir, configuration, host, &probe, env) {
        Ok(report) => {
            let res = match output_format {
                OutputFormat::Json => serde_json::to_string_pretty(&report).map_or_else(
                    |_| Err(io::Error::other("json error")),
                    |json| writeln!(stdout, "{json}"),
                ),
                OutputFormat::Human => writeln!(
                    stdout,
                    "plan {:?} ({}) [expo_modules: {}, rn_libraries: {}, remote_packages: {}, pending: {}, fingerprint: {}, cache_hit: {}]",
                    report.project.kind,
                    report.app_name.as_deref().unwrap_or("unknown"),
                    report.expo_modules.len(),
                    report.rn_libraries.len(),
                    report.remote_packages.len(),
                    report.pending_packages.len(),
                    report.fingerprint.sha256,
                    report.cache_hit
                ),
            };
            if res.is_ok() { EXIT_OK } else { EXIT_ERROR }
        }
        Err(err) => emit_error(&err, output_format, stdout, stderr),
    }
}

fn emit_json_or_human_bare_rn_build(
    report: &xdev_runtime::bare_rn::BareRnBuildReport,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
) -> u8 {
    let res = match output_format {
        OutputFormat::Json => serde_json::to_string_pretty(report).map_or_else(
            |_| Err(io::Error::other("json error")),
            |json| writeln!(stdout, "{json}"),
        ),
        OutputFormat::Human => writeln!(
            stdout,
            "built bare RN {} ({}) at {} [nitro: {}, rpath: {}, cache_hit: {}, installed: {}]",
            report.app_name,
            report.bundle_identifier,
            report.app_bundle_path.display(),
            report.nitro_modules.len(),
            report.rpath_audit.binaries_checked,
            report.cache_hit,
            report.installed
        ),
    };
    if res.is_ok() { EXIT_OK } else { EXIT_ERROR }
}

fn emit_json_or_human_nitro_build(
    report: &xdev_runtime::nitro_ui::NitroUiBuildReport,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
) -> u8 {
    let res = match output_format {
        OutputFormat::Json => serde_json::to_string_pretty(report).map_or_else(
            |_| Err(io::Error::other("json error")),
            |json| writeln!(stdout, "{json}"),
        ),
        OutputFormat::Human => writeln!(
            stdout,
            "built NitroUI {} ({}) at {} [fingerprint: {}, cache_hit: {}, installed: {}]",
            report.app_name,
            report.bundle_identifier,
            report.app_bundle_path.display(),
            report.fingerprint,
            report.cache_hit,
            report.installed
        ),
    };
    if res.is_ok() { EXIT_OK } else { EXIT_ERROR }
}

fn run_dev_client_cli(
    kind: ProjectKind,
    ipa_path: &std::path::Path,
    options: &RunIosOptions,
    host: HostPlatform,
    env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let probe = probe_toolchain(host, env);
    let start_opts = start_options_from_run_ios(options);
    match run_dev_client_fast_path(
        kind,
        ipa_path,
        &start_opts,
        options.bundler == BundlerPolicy::Start,
        &probe,
        env,
    ) {
        Ok((info, code)) => {
            if options.output_format == OutputFormat::Json
                && let Ok(json) = serde_json::to_string_pretty(&info)
                && writeln!(stdout, "{json}").is_err()
            {
                return EXIT_ERROR;
            }
            code
        }
        Err(err) => emit_error(&err, options.output_format, stdout, stderr),
    }
}

fn start_options_from_run_ios(options: &RunIosOptions) -> StartOptions {
    StartOptions {
        project_dir: options.project_dir.clone(),
        platforms: StartPlatforms {
            ios: true,
            android: false,
            web: false,
        },
        runtime_target: StartRuntimeTarget::DevClient,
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

fn run_start_command(
    options: &StartOptions,
    host: HostPlatform,
    env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let summary = match detect_project(&options.project_dir, host) {
        Ok(summary) => summary,
        Err(err) => return emit_error(&err, options.output_format, stdout, stderr),
    };

    if host == HostPlatform::MacOs {
        return match plan_start_passthrough(summary.kind, options)
            .and_then(|inv| execute_passthrough(&inv))
        {
            Ok(code) => code,
            Err(err) => emit_error(&err, options.output_format, stdout, stderr),
        };
    }

    let probe = probe_toolchain(host, env);
    match run_linux_start(summary.kind, options, &probe, env) {
        Ok(code) => code,
        Err(err) => emit_error(&err, options.output_format, stdout, stderr),
    }
}

fn emit_json_or_human_build(
    report: &xdev_runtime::expo_build::LinuxExpoBuildReport,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
) -> u8 {
    let res = match output_format {
        OutputFormat::Json => serde_json::to_string_pretty(report).map_or_else(
            |_| Err(io::Error::other("json error")),
            |json| writeln!(stdout, "{json}"),
        ),
        OutputFormat::Human => writeln!(
            stdout,
            "built {} ({}) at {} [rpath binaries: {}, installed: {}]",
            report.app_name,
            report.bundle_identifier,
            report.app_bundle_path.display(),
            report.rpath_audit.binaries_checked,
            report.installed
        ),
    };
    if res.is_ok() { EXIT_OK } else { EXIT_ERROR }
}
