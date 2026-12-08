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
use xdev_core::model::{HostPlatform, OutputFormat, ProjectKind, RunIosOptions, StartOptions};
use xdev_runtime::expo_build::run_linux_expo_build;
use xdev_runtime::passthrough::{
    execute_passthrough, plan_run_ios_passthrough, plan_start_passthrough,
};
use xdev_runtime::toolchain::{EnvSnapshot, ToolchainProbe, probe_toolchain};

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
        packager_hostname: std::env::var("REACT_NATIVE_PACKAGER_HOSTNAME").ok(),
        exclude_expo: std::env::var("XDEV_EXCLUDE_EXPO").ok(),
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
        Ok(Command::RunIos(options)) => {
            run_ios_command(&options, host, &env, &mut stdout, &mut stderr)
        }
        Ok(Command::Start(options)) => run_start_command(&options, host, &mut stdout, &mut stderr),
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

    if host == HostPlatform::MacOs {
        return match plan_run_ios_passthrough(summary.kind, options)
            .and_then(|inv| execute_passthrough(&inv))
        {
            Ok(code) => code,
            Err(err) => emit_error(&err, options.output_format, stdout, stderr),
        };
    }

    if summary.kind != ProjectKind::Expo {
        let err = XdevError::new(
            ErrorCode::StageUnimplemented,
            format!(
                "Linux `run:ios` for {:?} projects lands in Stage 3 (Expo is Priority #1 in Stage 1)",
                summary.kind
            ),
        );
        return emit_error(&err, options.output_format, stdout, stderr);
    }

    let probe = probe_toolchain(host, env);
    match run_linux_expo_build(options, &probe, env) {
        Ok(report) => emit_json_or_human_build(&report, options.output_format, stdout),
        Err(err) => emit_error(&err, options.output_format, stdout, stderr),
    }
}

fn run_start_command(
    options: &StartOptions,
    host: HostPlatform,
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

    let err = XdevError::new(
        ErrorCode::StageUnimplemented,
        format!(
            "`xdev start` on Linux lands in Stage 2 (detected {:?} project)",
            summary.kind
        ),
    );
    emit_error(&err, options.output_format, stdout, stderr)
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
