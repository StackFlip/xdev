//! CLI execution handlers for Stage 5.1 multi-framework builders and auxiliary tools
//! (`xcodebuild` stand-in, `Fastlane`, `Carthage`, `CocoaPods`, and `run:ios` ecosystem runners).

use std::io::Write;
use std::path::Path;

use crate::emit_error;
use xdev_core::cli::{Command, EXIT_ERROR, EXIT_OK};
use xdev_core::cli_ecosystem::PodsAction;
use xdev_core::ecosystem::{
    CarthageAction, XcodeBuildSettingsReport, XcodeListReport, XcodebuildCommand, XcodebuildMode,
};
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::{HostPlatform, OutputFormat, ProjectKind, RunIosOptions};
use xdev_runtime::ecosystem::{
    AuxiliaryRunReport, EcosystemBuildReport, XcodeSdkEntry, XcodebuildRunResult,
    plan_carthage_macos_passthrough, plan_cocoapods_macos_passthrough,
    plan_fastlane_macos_passthrough, plan_xcodebuild_macos_passthrough, run_carthage,
    run_cocoapods, run_fastlane, run_linux_dotnet_ios_build, run_linux_flutter_build,
    run_linux_kmp_build, run_linux_rust_ios_build, run_linux_swift_package_build,
    run_linux_xcode_project_build, run_xcodebuild_standin,
};
use xdev_runtime::passthrough::{PassthroughInvocation, execute_passthrough};
use xdev_runtime::toolchain::{EnvSnapshot, ToolchainProbe, probe_toolchain};

/// Shared process execution context for ecosystem CLI handlers.
pub(crate) struct ExecContext<'a> {
    /// Target host operating system.
    pub(crate) host: HostPlatform,
    /// Captured read-only environment snapshot.
    pub(crate) env: &'a EnvSnapshot,
    /// Optional resolved path to the currently running `xdev` binary.
    pub(crate) xdev_exe: Option<&'a Path>,
}

/// Dispatches Stage 5.1 ecosystem commands (`xcodebuild`, `fastlane`, `carthage`, `pods`),
/// returning `None` when `command` belongs to the core CLI dispatch path.
pub(crate) fn try_dispatch_ecosystem_command(
    command: &Command,
    ctx: &ExecContext<'_>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Option<u8> {
    match command {
        Command::Xcodebuild {
            raw_args,
            cwd,
            parsed,
        } => Some(run_xcodebuild_command(
            raw_args, cwd, parsed, ctx, stdout, stderr,
        )),
        Command::Fastlane {
            lane,
            project_dir,
            output_format,
        } => Some(run_fastlane_command(
            lane,
            project_dir,
            *output_format,
            ctx,
            stdout,
            stderr,
        )),
        Command::Carthage {
            action,
            project_dir,
            output_format,
        } => Some(run_carthage_command(
            *action,
            project_dir,
            *output_format,
            ctx,
            stdout,
            stderr,
        )),
        Command::Pods {
            action,
            project_dir,
            output_format,
        } => Some(run_pods_command(
            *action,
            project_dir,
            *output_format,
            ctx,
            stdout,
            stderr,
        )),
        _ => None,
    }
}

fn run_xcodebuild_command(
    raw_args: &[String],
    cwd: &Path,
    parsed: &XcodebuildCommand,
    ctx: &ExecContext<'_>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let output_format = if parsed.json {
        OutputFormat::Json
    } else {
        OutputFormat::Human
    };

    if ctx.host == HostPlatform::MacOs {
        return dispatch_macos_passthrough(
            Ok(plan_xcodebuild_macos_passthrough(cwd, raw_args)),
            output_format,
            stdout,
            stderr,
        );
    }

    let probe = probe_toolchain(ctx.host, ctx.env);
    let result = match run_xcodebuild_standin(cwd, parsed, &probe, ctx.env, ctx.xdev_exe) {
        Ok(res) => res,
        Err(err) => return emit_error(&err, output_format, stdout, stderr),
    };

    if parsed.json {
        return emit_json_result(serde_json::to_string_pretty(&result), stdout);
    }
    emit_human_xcodebuild(&result, stdout)
}

fn dispatch_macos_passthrough(
    plan: Result<PassthroughInvocation, XdevError>,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    match plan.and_then(|inv| execute_passthrough(&inv)) {
        Ok(code) => code,
        Err(err) => emit_error(&err, output_format, stdout, stderr),
    }
}

fn run_fastlane_command(
    lane: &str,
    project_dir: &Path,
    output_format: OutputFormat,
    ctx: &ExecContext<'_>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    if ctx.host == HostPlatform::MacOs {
        return dispatch_macos_passthrough(
            plan_fastlane_macos_passthrough(project_dir, lane),
            output_format,
            stdout,
            stderr,
        );
    }
    let probe = probe_toolchain(ctx.host, ctx.env);
    match run_fastlane(project_dir, lane, &probe, ctx.env, ctx.xdev_exe) {
        Ok(report) => emit_auxiliary_report(&report, output_format, stdout),
        Err(err) => emit_error(&err, output_format, stdout, stderr),
    }
}

fn run_carthage_command(
    action: CarthageAction,
    project_dir: &Path,
    output_format: OutputFormat,
    ctx: &ExecContext<'_>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    if ctx.host == HostPlatform::MacOs && action != CarthageAction::Plan {
        return dispatch_macos_passthrough(
            plan_carthage_macos_passthrough(project_dir, action),
            output_format,
            stdout,
            stderr,
        );
    }
    let probe = probe_toolchain(ctx.host, ctx.env);
    match run_carthage(project_dir, action, &probe, ctx.env, ctx.xdev_exe) {
        Ok(report) => emit_auxiliary_report(&report, output_format, stdout),
        Err(err) => emit_error(&err, output_format, stdout, stderr),
    }
}

fn run_pods_command(
    action: PodsAction,
    project_dir: &Path,
    output_format: OutputFormat,
    ctx: &ExecContext<'_>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    if ctx.host == HostPlatform::MacOs && action != PodsAction::Plan {
        return dispatch_macos_passthrough(
            plan_cocoapods_macos_passthrough(project_dir, action),
            output_format,
            stdout,
            stderr,
        );
    }
    let probe = probe_toolchain(ctx.host, ctx.env);
    match run_cocoapods(project_dir, action, &probe, ctx.env, ctx.xdev_exe) {
        Ok(report) => emit_auxiliary_report(&report, output_format, stdout),
        Err(err) => emit_error(&err, output_format, stdout, stderr),
    }
}

/// Dispatches Linux `run:ios` for Stage 5.1 multi-framework `ProjectKind`s.
pub(crate) fn run_linux_ecosystem_run_ios(
    kind: ProjectKind,
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    ctx: &ExecContext<'_>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let started = std::time::Instant::now();
    let result = match kind {
        ProjectKind::SwiftPackage => run_linux_swift_package_build(options, probe, ctx.env),
        ProjectKind::XcodeProject => {
            run_linux_xcode_project_build(options, probe, ctx.env, ctx.xdev_exe)
        }
        ProjectKind::Flutter => run_linux_flutter_build(options, probe, ctx.env, ctx.xdev_exe),
        ProjectKind::KotlinMultiplatform => {
            run_linux_kmp_build(options, probe, ctx.env, ctx.xdev_exe)
        }
        ProjectKind::RustIos => run_linux_rust_ios_build(options, probe, ctx.env, ctx.xdev_exe),
        ProjectKind::DotnetIos => run_linux_dotnet_ios_build(options, probe, ctx.env, ctx.xdev_exe),
        other => Err(XdevError::new(
            ErrorCode::StageUnimplemented,
            format!("unsupported ecosystem run:ios project kind: {other:?}"),
        )),
    };

    match result {
        Ok(report) => {
            if options.output_format == OutputFormat::Human {
                drop(writeln!(
                    stderr,
                    "Timing: total {}",
                    xdev_runtime::build_common::format_duration_compact(started.elapsed())
                ));
            }
            emit_ecosystem_build_report(&report, options.output_format, stdout)
        }
        Err(err) => emit_error(&err, options.output_format, stdout, stderr),
    }
}

fn emit_json_result(res: serde_json::Result<String>, stdout: &mut dyn Write) -> u8 {
    match res {
        Ok(json) if writeln!(stdout, "{json}").is_ok() => EXIT_OK,
        _ => EXIT_ERROR,
    }
}

fn emit_auxiliary_report(
    report: &AuxiliaryRunReport,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
) -> u8 {
    if output_format == OutputFormat::Json {
        return emit_json_result(serde_json::to_string_pretty(report), stdout);
    }
    let res = writeln!(
        stdout,
        "{} {} in {} [executed: {}, shims: {}]",
        report.tool,
        report.action,
        report.working_dir.display(),
        report.executed,
        report.shim_dir.display()
    );
    if res.is_ok() { EXIT_OK } else { EXIT_ERROR }
}

fn emit_ecosystem_build_report(
    report: &EcosystemBuildReport,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
) -> u8 {
    if output_format == OutputFormat::Json {
        return emit_json_result(serde_json::to_string_pretty(report), stdout);
    }
    let res = if let Some(udid) = &report.simulator_udid {
        writeln!(
            stdout,
            "built {:?} {} [{}] at {} and launched on simulator {} ({udid}, pid: {:?}) [fingerprint: {}, cache_hit: {}]",
            report.kind,
            report.app_name,
            report.target_triple,
            report.artifact_path.display(),
            report.simulator_name.as_deref().unwrap_or("simulator"),
            report.simulator_pid,
            report.fingerprint,
            report.cache_hit
        )
    } else {
        writeln!(
            stdout,
            "built {:?} {} [{}] at {} [fingerprint: {}, cache_hit: {}, installed: {}]",
            report.kind,
            report.app_name,
            report.target_triple,
            report.artifact_path.display(),
            report.fingerprint,
            report.cache_hit,
            report.installed
        )
    };
    if res.is_ok() { EXIT_OK } else { EXIT_ERROR }
}

fn emit_human_xcodebuild(result: &XcodebuildRunResult, stdout: &mut dyn Write) -> u8 {
    let ok = match result.mode {
        XcodebuildMode::Version => result
            .version_text
            .as_deref()
            .map_or(Ok(()), |text| write!(stdout, "{text}")),
        XcodebuildMode::ShowSdks => result
            .sdks
            .as_deref()
            .map_or(Ok(()), |sdks| write_human_sdks(sdks, stdout)),
        XcodebuildMode::List => result
            .list_report
            .as_ref()
            .map_or(Ok(()), |list| write_human_xcode_list(list, stdout)),
        XcodebuildMode::ShowBuildSettings => {
            result.build_settings.as_deref().map_or(Ok(()), |settings| {
                write_human_build_settings(settings, stdout)
            })
        }
        XcodebuildMode::Action | XcodebuildMode::ExportArchive => writeln!(
            stdout,
            "SwiftBuild {:?} complete (executed_swbuild: {})",
            result.mode, result.executed_swbuild
        ),
    };
    if ok.is_ok() { EXIT_OK } else { EXIT_ERROR }
}

fn write_human_sdks(sdks: &[XcodeSdkEntry], stdout: &mut dyn Write) -> std::io::Result<()> {
    writeln!(stdout, "iOS SDKs:")?;
    for sdk in sdks {
        writeln!(
            stdout,
            "\t{}\t-sdk {}",
            sdk.display_name, sdk.canonical_name
        )?;
    }
    Ok(())
}

fn write_human_xcode_list(list: &XcodeListReport, stdout: &mut dyn Write) -> std::io::Result<()> {
    writeln!(stdout, "Information about project \"{}\":", list.name)?;
    writeln!(stdout, "    Targets:")?;
    for target in &list.targets {
        writeln!(stdout, "        {target}")?;
    }
    writeln!(stdout, "    Build Configurations:")?;
    for cfg in &list.configurations {
        writeln!(stdout, "        {cfg}")?;
    }
    writeln!(stdout, "    Schemes:")?;
    for scheme in &list.schemes {
        writeln!(stdout, "        {scheme}")?;
    }
    Ok(())
}

fn write_human_build_settings(
    settings: &[XcodeBuildSettingsReport],
    stdout: &mut dyn Write,
) -> std::io::Result<()> {
    for entry in settings {
        writeln!(
            stdout,
            "Build settings for action {} and target {}:",
            entry.action, entry.target
        )?;
        for (key, value) in &entry.build_settings {
            writeln!(stdout, "    {key} = {value}")?;
        }
    }
    Ok(())
}
