//! CLI execution handler for `xdev debug <subcommand>`.

use std::io::Write;

use xdev_core::cli::{EXIT_ERROR, EXIT_OK};
use xdev_core::debug::{
    DebugCommand, format_symbolication_report_human, format_symbolication_report_json,
};
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::{HostPlatform, OutputFormat};
use xdev_runtime::debug::{
    CpuProfileReport, DebugEnvConfig, LldbAttachReport, NetworkHookReport, NoXcodeWorkspaceReport,
    TailnetDeployReport, WebInspectorReport, deploy_over_tailnet, prepare_no_xcode_workspace,
    run_cpu_profiler_hook, run_lldb_attach, run_network_hook, run_web_inspector_hook,
    symbolicate_ips_file,
};
use xdev_runtime::toolchain::{EnvSnapshot, probe_toolchain};

/// Executes a parsed [`DebugCommand`], routing `--json` output strictly to `stdout` without
/// touching `stderr`.
#[must_use]
pub fn run_debug_command(
    command: &DebugCommand,
    host: HostPlatform,
    env: &EnvSnapshot,
    debug_env: &DebugEnvConfig,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let probe = probe_toolchain(host, env);
    match command {
        DebugCommand::Lldb(opts) => match run_lldb_attach(opts, &probe, env, debug_env) {
            Ok(rep) => emit_lldb(&rep, opts.output_format, stdout),
            Err(err) => emit_debug_error(err, command, opts.output_format, stdout, stderr),
        },
        DebugCommand::Tailnet(opts) => match deploy_over_tailnet(opts, &probe, env, debug_env) {
            Ok(rep) => emit_tailnet(&rep, opts.output_format, stdout),
            Err(err) => emit_debug_error(err, command, opts.output_format, stdout, stderr),
        },
        DebugCommand::Symbolicate(opts) => match symbolicate_ips_file(opts, &probe, env, debug_env)
        {
            Ok(rep) => emit_symbolicate(&rep, opts.output_format, stdout, stderr),
            Err(err) => emit_debug_error(err, command, opts.output_format, stdout, stderr),
        },
        DebugCommand::Inspector(opts) => match run_web_inspector_hook(opts, &probe, env, debug_env)
        {
            Ok(rep) => emit_inspector(&rep, opts.output_format, stdout),
            Err(err) => emit_debug_error(err, command, opts.output_format, stdout, stderr),
        },
        DebugCommand::Profile(opts) => match run_cpu_profiler_hook(opts, &probe, env, debug_env) {
            Ok(rep) => emit_profile(&rep, opts.output_format, stdout),
            Err(err) => emit_debug_error(err, command, opts.output_format, stdout, stderr),
        },
        DebugCommand::Network(opts) => match run_network_hook(opts, &probe, env, debug_env) {
            Ok(rep) => emit_network(&rep, opts.output_format, stdout),
            Err(err) => emit_debug_error(err, command, opts.output_format, stdout, stderr),
        },
        DebugCommand::NoXcode(opts) => {
            match prepare_no_xcode_workspace(opts, &probe, env, debug_env) {
                Ok(rep) => emit_no_xcode(&rep, opts.output_format, stdout),
                Err(err) => emit_debug_error(err, command, opts.output_format, stdout, stderr),
            }
        }
    }
}

fn emit_debug_error(
    err: XdevError,
    command: &DebugCommand,
    format: OutputFormat,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let message = err.message();
    let fix = match command {
        DebugCommand::Lldb(_)
            if message.starts_with("lldb executable not found")
                || message.starts_with("private Python home missing") =>
        {
            Some("xtoolbox lldb-setup")
        }
        DebugCommand::Tailnet(_) | DebugCommand::Lldb(_)
            if message.starts_with("insecure permissions") =>
        {
            Some(
                r#"printf 'Pairing record path: ' && IFS= read -r record && chmod 600 -- "$record""#,
            )
        }
        DebugCommand::Tailnet(_) if message.starts_with("Tailnet artifact missing") => {
            Some("xdev run:ios --device generic --no-install")
        }
        DebugCommand::Tailnet(_) | DebugCommand::Lldb(_)
            if message.starts_with("no remote_")
                || message.starts_with("Tailnet pairing directory")
                || message.starts_with("failed reading ") =>
        {
            Some(
                r#"export XDEV_TAILNET_PAIRING_DIR="$HOME/.xdev-pairing" && xdev-device pair remote --pairing-dir "$XDEV_TAILNET_PAIRING_DIR" # connect by USB first"#,
            )
        }
        DebugCommand::NoXcode(_) if err.code() == ErrorCode::ProjectNotFound => Some(
            "printf 'Local .tbd directory: ' && IFS= read -r XDEV_NO_XCODE_STUBS_DIR && export XDEV_NO_XCODE_STUBS_DIR",
        ),
        DebugCommand::Symbolicate(_) if message.starts_with("local symbol binary missing") => {
            Some("find . -name '*.dSYM' -print")
        }
        _ => None,
    };
    let err = if let Some(hint) = fix {
        err.with_hint(hint)
    } else {
        err
    };
    crate::emit_error(&err, format, stdout, stderr)
}

fn write_json_str(res: serde_json::Result<String>, stdout: &mut dyn Write) -> u8 {
    match res {
        Ok(json) if writeln!(stdout, "{json}").is_ok() => EXIT_OK,
        _ => EXIT_ERROR,
    }
}

fn emit_lldb(rep: &LldbAttachReport, fmt: OutputFormat, stdout: &mut dyn Write) -> u8 {
    match fmt {
        OutputFormat::Json => write_json_str(serde_json::to_string_pretty(rep), stdout),
        OutputFormat::Human => {
            if let Some(result) = &rep.result {
                return write_json_str(serde_json::to_string_pretty(result), stdout);
            }
            if let Some(argv) = rep
                .plan
                .simctl_debugserver
                .as_ref()
                .and_then(|p| p.selected_argv())
            {
                return emit_simctl_plan(argv, stdout);
            }
            let py_note = rep.plan.private_python.as_ref().map_or_else(
                || "none".to_owned(),
                |p| p.python_home.display().to_string(),
            );
            let res = writeln!(
                stdout,
                "lldb [executed: {}, script: {}, private_python: {py_note}]",
                rep.executed,
                rep.plan.init_script_path.display()
            );
            if res.is_ok() { EXIT_OK } else { EXIT_ERROR }
        }
    }
}

fn emit_tailnet(rep: &TailnetDeployReport, fmt: OutputFormat, stdout: &mut dyn Write) -> u8 {
    match fmt {
        OutputFormat::Json => write_json_str(serde_json::to_string_pretty(rep), stdout),
        OutputFormat::Human => {
            let res = writeln!(
                stdout,
                "tailnet {} iOS {} port {} [executed: {}, pairing: {}, credentials: {}]",
                rep.device.tailnet_host,
                rep.device.ios_version,
                rep.device.remote_pairing_port,
                rep.executed,
                rep.device.pairing_record_path.display(),
                rep.device.pairing_credentials
            );
            if res.is_ok() { EXIT_OK } else { EXIT_ERROR }
        }
    }
}

fn emit_symbolicate(
    rep: &xdev_core::debug::SymbolicationReport,
    fmt: OutputFormat,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    match fmt {
        OutputFormat::Json => match format_symbolication_report_json(rep) {
            Ok(json) if writeln!(stdout, "{json}").is_ok() => EXIT_OK,
            Ok(_) => EXIT_ERROR,
            Err(err) => crate::emit_error(&err, OutputFormat::Json, stdout, stderr),
        },
        OutputFormat::Human => {
            let text = format_symbolication_report_human(rep);
            if write!(stdout, "{text}").is_ok() {
                EXIT_OK
            } else {
                EXIT_ERROR
            }
        }
    }
}

fn emit_simctl_plan(argv: &[String], stdout: &mut dyn Write) -> u8 {
    let command = xdev_core::debug::redact_sensitive_text(&argv.join(" "));
    if writeln!(stdout, "simctl {command}").is_ok() {
        EXIT_OK
    } else {
        EXIT_ERROR
    }
}

fn emit_inspector(rep: &WebInspectorReport, fmt: OutputFormat, stdout: &mut dyn Write) -> u8 {
    match fmt {
        OutputFormat::Json => write_json_str(serde_json::to_string_pretty(rep), stdout),
        OutputFormat::Human => {
            if let Some(result) = &rep.result {
                return write_json_str(serde_json::to_string_pretty(result), stdout);
            }
            if let Some(guidance) = &rep.plan.guidance {
                return if writeln!(stdout, "{guidance}").is_ok() {
                    EXIT_OK
                } else {
                    EXIT_ERROR
                };
            }
            emit_simctl_plan(&rep.plan.simctl_argv, stdout)
        }
    }
}

fn emit_profile(rep: &CpuProfileReport, fmt: OutputFormat, stdout: &mut dyn Write) -> u8 {
    match fmt {
        OutputFormat::Json => write_json_str(serde_json::to_string_pretty(rep), stdout),
        OutputFormat::Human => {
            let res = writeln!(
                stdout,
                "profile [executed: {}, svg_written: {}, svg: {}, samples: {}]",
                rep.executed,
                rep.svg_written,
                rep.plan.svg_output_path.display(),
                rep.total_samples.unwrap_or(0)
            );
            if res.is_ok() { EXIT_OK } else { EXIT_ERROR }
        }
    }
}

fn emit_network(rep: &NetworkHookReport, fmt: OutputFormat, stdout: &mut dyn Write) -> u8 {
    match fmt {
        OutputFormat::Json => write_json_str(serde_json::to_string_pretty(rep), stdout),
        OutputFormat::Human => {
            let res = writeln!(
                stdout,
                "network {} [executed: {}, rules: {}, config: {}]",
                rep.config.device_udid,
                rep.executed,
                rep.config.mock_rules.len(),
                rep.config_json_path.display()
            );
            if res.is_ok() { EXIT_OK } else { EXIT_ERROR }
        }
    }
}

fn emit_no_xcode(rep: &NoXcodeWorkspaceReport, fmt: OutputFormat, stdout: &mut dyn Write) -> u8 {
    match fmt {
        OutputFormat::Json => write_json_str(serde_json::to_string_pretty(rep), stdout),
        OutputFormat::Human => {
            let res = writeln!(
                stdout,
                "no-xcode [executed: {}, stubs: {}, sysroot: {}, manifest: {}]",
                rep.executed,
                rep.manifest.stubs.len(),
                rep.manifest.sysroot_dir.display(),
                rep.manifest_path.display()
            );
            if res.is_ok() { EXIT_OK } else { EXIT_ERROR }
        }
    }
}
