//! CLI handlers for Stage 5.3 commands (`build`, `cache`, `ci`, `schema`, `rpc`, `mcp`).

use std::io::{self, Write};
use std::path::Path;

use xdev_core::automation::{export_unified_schema, gpui_control_manifest, mcp_tools_list};
use xdev_core::cli::{
    CacheAction, CacheCommandOptions, CiCommandOptions, EXIT_ERROR, EXIT_OK, McpCommandOptions,
    RpcCommandOptions, SchemaCommandOptions, SchemaFormat, emit_error,
};
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::{HostPlatform, OutputFormat};
use xdev_core::release::{ReleaseBuildOptions, RemoteCacheKey, render_setup_xsim_workflow};
use xdev_runtime::automation::{
    RpcServeOptions, XdevRpcState, serve_mcp_stdio, serve_xdev_rpc_socket,
};
use xdev_runtime::cache::{
    CacheStatusReport, clean_caches, inspect_cache_du, native_cache, write_human_cache_clean,
    write_human_cache_du,
};
use xdev_runtime::debug_symbols::DebugSymbolsReport;
use xdev_runtime::lazy_toolchain::LazyToolchain;
use xdev_runtime::release::{
    ReleaseBuildMode, RemoteBinaryCacheClient, RemoteCacheEnv, run_release_build,
    write_atomic_bytes,
};
use xdev_runtime::toolchain::EnvSnapshot;

/// Executes `xdev build`.
pub(crate) fn run_build_command(
    options: &ReleaseBuildOptions,
    host: HostPlatform,
    env: &EnvSnapshot,
    remote_env: &RemoteCacheEnv,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    // Packaging a ready app with --app-bundle never needs the toolchain.
    let toolchain = LazyToolchain::new(host, env.clone());
    match run_release_build(options, &toolchain, env, remote_env) {
        Ok(report) => emit_json_or_human(
            serde_json::to_string_pretty(&report),
            options.output_format,
            stdout,
            || {
                let symbols = report
                    .debug_symbols
                    .as_ref()
                    .map_or_else(String::new, describe_debug_symbols);
                let source_map = report.source_map.as_ref().map_or_else(String::new, |map| {
                    format!("\nJavaScript source map -> {}", map.display())
                });
                format!(
                    "release build {:?} ({}) -> {} [mode: {:?}, validated: {}, uploaded: {}]{symbols}{source_map}",
                    report.configuration,
                    report.export_method.as_str(),
                    report.ipa_path.display(),
                    report.mode,
                    report.validated,
                    report.uploaded
                )
            },
        ),
        Err(err) => crate::emit_error(&release_hint(err), options.output_format, stdout, stderr),
    }
}

/// Lines for the human report: where the symbols are, and which binaries kept theirs and why.
fn describe_debug_symbols(symbols: &DebugSymbolsReport) -> String {
    let mut lines = String::new();
    if !symbols.bundles.is_empty() {
        lines.push_str("\ndebug symbols -> ");
        lines.push_str(&symbols.directory.to_string_lossy());
        lines.push_str(" (keep them with the .ipa to read its crash reports)");
    }
    for left in &symbols.unstripped {
        for part in [
            "\nnote: ",
            &left.binary,
            " keeps its debug symbols: ",
            &left.reason,
        ] {
            lines.push_str(part);
        }
    }
    lines
}

fn release_hint(err: XdevError) -> XdevError {
    let message = err.message();
    if message.starts_with("xtoolbox executable not found") {
        let combined = match err.hint() {
            Some(existing) if !existing.is_empty() => {
                format!("{}; {existing}", xdev_runtime::toolchain::remedy::XTOOLBOX)
            }
            _ => xdev_runtime::toolchain::remedy::XTOOLBOX.to_owned(),
        };
        return err.with_hint(combined);
    }
    if message.starts_with("provisioning profile not found")
        || message.ends_with("/embedded.mobileprovision")
    {
        return err.with_hint(r#"printf 'Distribution profile path: ' && IFS= read -r profile && xdev build --release --profile "$profile""#);
    }
    if message.starts_with("--app-bundle directory not found")
        || message.starts_with("pass --app-bundle")
        || message.starts_with("on non-Linux hosts pass --app-bundle")
    {
        return err.with_hint(r#"printf 'Built .app path: ' && IFS= read -r app && xdev build --release --app-bundle "$app""#);
    }
    err
}

/// Executes `xdev cache <status|prune|pull|push|du|clean>`.
pub(crate) fn run_cache_command(
    options: &CacheCommandOptions,
    cwd: &Path,
    env: &EnvSnapshot,
    remote_env: &RemoteCacheEnv,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    match &options.action {
        CacheAction::Prune { keep, dry_run } => match native_cache(cwd, env, Some(*keep), *dry_run)
        {
            Ok(rep) => emit_report_or_human(
                serde_json::to_string_pretty(&rep),
                options.output_format,
                stdout,
                |out| rep.write_human(out),
            ),
            Err(err) => emit_error(&err, options.output_format, stdout, stderr),
        },
        CacheAction::Du { project_dir } => match inspect_cache_du(
            cwd,
            env,
            project_dir.as_deref(),
            options.cache_dir.as_deref(),
        ) {
            Ok(rep) => emit_report_or_human(
                serde_json::to_string_pretty(&rep),
                options.output_format,
                stdout,
                |out| write_human_cache_du(&rep, out),
            ),
            Err(err) => emit_error(&err, options.output_format, stdout, stderr),
        },
        CacheAction::Clean { project_dir, all } => match clean_caches(
            cwd,
            env,
            project_dir.as_deref(),
            *all,
            options.cache_dir.as_deref(),
        ) {
            Ok(rep) => emit_report_or_human(
                serde_json::to_string_pretty(&rep),
                options.output_format,
                stdout,
                |out| write_human_cache_clean(&rep, out),
            ),
            Err(err) => emit_error(&err, options.output_format, stdout, stderr),
        },
        CacheAction::Status | CacheAction::Pull { .. } | CacheAction::Push { .. } => {
            run_remote_cache_command(options, cwd, env, remote_env, stdout, stderr)
        }
    }
}

fn write_cache_status(report: &CacheStatusReport, out: &mut dyn Write) -> io::Result<()> {
    report.native.write_human(out)?;
    let remote = &report.remote;
    writeln!(
        out,
        "remote_cache: configured={} network={:?} auth_token={} local_hit={}",
        remote.configured, remote.network_mode, remote.has_auth_token, remote.local_hit
    )
}

fn run_remote_cache_command(
    options: &CacheCommandOptions,
    cwd: &Path,
    env: &EnvSnapshot,
    remote_env: &RemoteCacheEnv,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let client = match RemoteBinaryCacheClient::from_env(
        cwd,
        env,
        remote_env,
        options.remote_url.as_deref(),
        options.cache_dir.as_deref(),
        options.offline,
    ) {
        Ok(c) => c,
        Err(err) => return emit_error(&err, options.output_format, stdout, stderr),
    };
    let key = RemoteCacheKey {
        triple: options.triple.clone(),
        swift_version: options.swift_version.clone(),
        fingerprint: options.fingerprint.clone(),
    };
    if matches!(options.action, CacheAction::Status) {
        let status = native_cache(cwd, env, None, false).and_then(|native| {
            let remote = client.status(Some(&key))?;
            Ok(CacheStatusReport { native, remote })
        });
        match status {
            Ok(rep) => emit_report_or_human(
                serde_json::to_string_pretty(&rep),
                options.output_format,
                stdout,
                |out| write_cache_status(&rep, out),
            ),
            Err(err) => emit_error(&err, options.output_format, stdout, stderr),
        }
    } else {
        run_cache_transfer(&client, &key, options, stdout, stderr)
    }
}

fn run_cache_transfer(
    client: &RemoteBinaryCacheClient,
    key: &RemoteCacheKey,
    options: &CacheCommandOptions,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    match &options.action {
        CacheAction::Pull { output_path } => match client.pull(key, output_path) {
            Ok(rep) => emit_json_or_human(
                serde_json::to_string_pretty(&rep),
                options.output_format,
                stdout,
                || {
                    format!(
                        "cache pull {}: hit={} source={} bytes={}",
                        key.object_path(),
                        rep.hit,
                        rep.source,
                        rep.bytes
                    )
                },
            ),
            Err(err) => emit_error(&err, options.output_format, stdout, stderr),
        },
        CacheAction::Push {
            input_path,
            artifact_name,
        } => match client.push(key, input_path, artifact_name) {
            Ok(rep) => emit_json_or_human(
                serde_json::to_string_pretty(&rep),
                options.output_format,
                stdout,
                || {
                    format!(
                        "cache push {}: pushed={} sha256={} bytes={}",
                        key.object_path(),
                        rep.pushed,
                        rep.sha256,
                        rep.bytes
                    )
                },
            ),
            Err(err) => emit_error(&err, options.output_format, stdout, stderr),
        },
        CacheAction::Status
        | CacheAction::Du { .. }
        | CacheAction::Clean { .. }
        | CacheAction::Prune { .. } => EXIT_ERROR,
    }
}

fn emit_report_or_human(
    json_res: Result<String, serde_json::Error>,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
    render_human: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> u8 {
    let res = match output_format {
        OutputFormat::Json => json_res.map_or_else(
            |_| Err(io::Error::other("json encode error")),
            |json| writeln!(stdout, "{json}"),
        ),
        OutputFormat::Human => render_human(stdout),
    };
    if res.is_ok() { EXIT_OK } else { EXIT_ERROR }
}

/// Executes `xdev ci init`.
pub(crate) fn run_ci_command(
    options: &CiCommandOptions,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let yaml = match render_setup_xsim_workflow(&options.config) {
        Ok(rendered) => rendered,
        Err(err) => return emit_error(&err, options.output_format, stdout, stderr),
    };
    let output_path = options.output_path.clone().unwrap_or_else(|| {
        options
            .project_dir
            .join(".github")
            .join("workflows")
            .join("xdev-ios-ci.yml")
    });
    if let Err(err) = write_atomic_bytes(&output_path, yaml.as_bytes()) {
        return emit_error(&err, options.output_format, stdout, stderr);
    }
    let payload = serde_json::json!({
        "ok": true,
        "output_path": output_path,
        "shards": options.config.shards,
        "remote_cache": options.config.remote_cache,
        "workflow_yaml": yaml,
    });
    emit_json_or_human(
        serde_json::to_string_pretty(&payload),
        options.output_format,
        stdout,
        || format!("wrote CI workflow {}", output_path.display()),
    )
}

/// Executes `xdev schema`.
pub(crate) fn run_schema_cli(
    options: &SchemaCommandOptions,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let payload = match options.format {
        SchemaFormat::Unified => export_unified_schema(),
        SchemaFormat::Mcp => mcp_tools_list(),
        SchemaFormat::Gpui => match serde_json::to_value(gpui_control_manifest()) {
            Ok(v) => v,
            Err(err) => {
                let xerr = XdevError::new(
                    ErrorCode::InvalidManifest,
                    format!("failed serializing GPUI control manifest: {err}"),
                );
                return emit_error(&xerr, options.output_format, stdout, stderr);
            }
        },
    };
    let Ok(json) = serde_json::to_string_pretty(&payload) else {
        return EXIT_ERROR;
    };
    if writeln!(stdout, "{json}").is_ok() {
        EXIT_OK
    } else {
        EXIT_ERROR
    }
}

/// Executes `xdev rpc serve`.
pub(crate) fn run_rpc_command(
    options: &RpcCommandOptions,
    host: HostPlatform,
    env: &EnvSnapshot,
    remote_env: &RemoteCacheEnv,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    #[cfg(unix)]
    {
        let mut state = XdevRpcState::new(
            options.project_dir.clone(),
            host,
            env.clone(),
            remote_env.clone(),
        );
        let serve_opts = RpcServeOptions {
            socket_path: options.socket_path.clone(),
            max_requests: options.max_requests,
        };
        match serve_xdev_rpc_socket(&mut state, &serve_opts) {
            Ok(report) => emit_json_or_human(
                serde_json::to_string_pretty(&report),
                options.output_format,
                stdout,
                || {
                    format!(
                        "served {} requests on {} (shutdown_requested={})",
                        report.requests_served,
                        report.socket_path.display(),
                        report.shutdown_requested
                    )
                },
            ),
            Err(err) => emit_error(&err, options.output_format, stdout, stderr),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (options, host, env, remote_env);
        let err = XdevError::new(
            ErrorCode::StageUnimplemented,
            "xdev rpc serve UNIX domain sockets are only supported on Unix platforms",
        );
        emit_error(&err, options.output_format, stdout, stderr)
    }
}

/// Executes `xdev mcp`.
pub(crate) fn run_mcp_command(
    options: &McpCommandOptions,
    host: HostPlatform,
    env: &EnvSnapshot,
    remote_env: &RemoteCacheEnv,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let mut state = XdevRpcState::new(
        options.project_dir.clone(),
        host,
        env.clone(),
        remote_env.clone(),
    );
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    match serve_mcp_stdio(&mut state, &mut reader, stdout) {
        Ok(_) => EXIT_OK,
        Err(err) => {
            let _ = writeln!(stderr, "error: {err}").ok();
            EXIT_ERROR
        }
    }
}

fn emit_json_or_human(
    json_res: Result<String, serde_json::Error>,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
    human_line: impl FnOnce() -> String,
) -> u8 {
    let res = match output_format {
        OutputFormat::Json => json_res.map_or_else(
            |_| Err(io::Error::other("json encode error")),
            |json| writeln!(stdout, "{json}"),
        ),
        OutputFormat::Human => writeln!(stdout, "{}", human_line()),
    };
    if res.is_ok() { EXIT_OK } else { EXIT_ERROR }
}

// Keep ReleaseBuildMode referenced cleanly across non-test code.
const _: ReleaseBuildMode = ReleaseBuildMode::Packaged;
