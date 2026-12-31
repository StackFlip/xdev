//! Thin CLI entry point for StackFlip `xdev`.
//!
//! Process-global reads (`std::env::args_os`, `std::env::var_os`, and `std::env::current_dir`)
//! are isolated in [`collect_process_inputs`]; all parsing, validation, detection, and build logic
//! accept explicit inputs.

#![forbid(unsafe_code)]

mod cmd_debug;
mod cmd_device;
mod cmd_ecosystem;
mod cmd_macos;
mod cmd_release;

use std::fs;
use std::io::{self, IsTerminal as _, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use xdev_core::cli::{Command, EXIT_ERROR, EXIT_OK, OpenUrlOptions, execute, parse_command};
use xdev_core::detect::detect_project;
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::fingerprint::{NativeBuildCache, compute_native_fingerprint};
use xdev_core::model::{
    BuildConfiguration, BundlerPolicy, DeviceSelector, HostPlatform, InstallPolicy, OutputFormat,
    ProjectKind, ProjectSummary, RunIosOptions, StartOptions,
};
use xdev_core::podspec::podspec_needs_ruby;
use xdev_core::release::RedactedCacheToken;
use xdev_runtime::bare_rn::run_linux_bare_rn_build_with_hook;
use xdev_runtime::build_common::{
    BeforeLaunchHook, LaunchStage, default_fingerprint_context, ensure_build_nofile_limit,
    install_prebuilt_binary, resolve_build_root,
};
use xdev_runtime::darwin_tools::run_darwin_tool_with_stdin;
use xdev_runtime::debug::DebugEnvConfig;
use xdev_runtime::device_picker::choose_device;
use xdev_runtime::expo_build::run_linux_expo_build_with_hook;
use xdev_runtime::expo_shim::{ExpoShimEnv, ExpoShimRunContext, run_expo_shim};
use xdev_runtime::metro::{
    ManagedDevServer, RunIosDevServer, ensure_metro_before_build, requires_verified_metro,
    run_dev_client_fast_path, run_linux_start, verify_live_metro_ready,
};
use xdev_runtime::nitro_shim::{NitroShimEnv, NitroShimRunContext, run_nitro_shim};
use xdev_runtime::nitro_ui::run_linux_nitro_ui_build_with_hook;
use xdev_runtime::passthrough::{
    execute_passthrough, plan_run_ios_passthrough, plan_start_passthrough,
};
use xdev_runtime::plan::plan_project_build;
use xdev_runtime::release::RemoteCacheEnv;
use xdev_runtime::toolchain::{
    DoctorReport, EnvSnapshot, ToolchainProbe, probe_toolchain, remedy, resolve_js_runtime,
    resolve_usbmuxd_socket,
};
use xdev_runtime::usbmux::list_usb_devices;

mod cmd_sim;

struct ProcessInputs {
    args: Vec<String>,
    cwd: PathBuf,
    env: EnvSnapshot,
    xdev_exe: Option<PathBuf>,
    debug_env: DebugEnvConfig,
    remote_env: RemoteCacheEnv,
    nitro_shim_env: NitroShimEnv,
    expo_shim_env: ExpoShimEnv,
}

#[expect(
    clippy::disallowed_methods,
    reason = "binary entry point boundary captures argv, working directory, EnvSnapshot, DebugEnvConfig, and RemoteCacheEnv once"
)]
fn collect_process_inputs() -> ProcessInputs {
    let args = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let env = collect_env_snapshot();
    let xdev_exe = env.xdev_exe.clone();
    let debug_env = DebugEnvConfig {
        lldb: std::env::var_os("XDEV_LLDB").map(PathBuf::from),
        llvm_symbolizer: std::env::var_os("XDEV_LLVM_SYMBOLIZER").map(PathBuf::from),
        private_python_home: std::env::var_os("XDEV_PRIVATE_PYTHON_HOME").map(PathBuf::from),
        tailnet_pairing_dir: std::env::var_os("XDEV_TAILNET_PAIRING_DIR").map(PathBuf::from),
        no_xcode_stubs_dir: std::env::var_os("XDEV_NO_XCODE_STUBS_DIR").map(PathBuf::from),
    };
    let remote_env = RemoteCacheEnv {
        remote_cache_url: std::env::var("XDEV_REMOTE_CACHE_URL").ok(),
        remote_cache_token: std::env::var("XDEV_REMOTE_CACHE_TOKEN")
            .ok()
            .and_then(|raw| RedactedCacheToken::new(raw).ok()),
        xtoolbox_bin: std::env::var_os("XTOOLBOX_BIN").map(PathBuf::from),
        xdev_rpc_socket: std::env::var_os("XDEV_RPC_SOCKET").map(PathBuf::from),
    };
    let nitro_shim_env = collect_nitro_shim_env();
    let expo_shim_env = collect_expo_shim_env();
    ProcessInputs {
        args,
        cwd,
        env,
        xdev_exe,
        debug_env,
        remote_env,
        nitro_shim_env,
        expo_shim_env,
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "helper called exclusively from collect_process_inputs at binary entry point boundary"
)]
fn collect_nitro_shim_env() -> NitroShimEnv {
    NitroShimEnv {
        base_path: std::env::var("XDEV_NITRO_SHIM_BASE_PATH").ok(),
        project_dir: std::env::var_os("XDEV_NITRO_SHIM_PROJECT_DIR").map(PathBuf::from),
        port: std::env::var("XDEV_NITRO_SHIM_PORT")
            .ok()
            .and_then(|raw| raw.parse::<u16>().ok()),
        build_root: std::env::var_os("XDEV_NITRO_SHIM_BUILD_ROOT").map(PathBuf::from),
        device_hint: std::env::var("XDEV_NITRO_SHIM_DEVICE").ok(),
        advertise_host: std::env::var("XDEV_NITRO_SHIM_ADVERTISE_HOST").ok(),
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "helper called exclusively from collect_process_inputs at binary entry point boundary"
)]
fn collect_expo_shim_env() -> ExpoShimEnv {
    ExpoShimEnv {
        project_dir: std::env::var_os("XDEV_EXPO_SHIM_PROJECT_DIR").map(PathBuf::from),
        port: std::env::var("XDEV_EXPO_SHIM_PORT")
            .ok()
            .and_then(|raw| raw.parse::<u16>().ok()),
        device_hint: std::env::var("XDEV_EXPO_SHIM_DEVICE").ok(),
        advertise_host: std::env::var("XDEV_EXPO_SHIM_ADVERTISE_HOST").ok(),
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "helper called exclusively from collect_process_inputs at binary entry point boundary"
)]
fn collect_env_snapshot() -> EnvSnapshot {
    EnvSnapshot {
        path: std::env::var("PATH").unwrap_or_default(),
        home: std::env::var_os("HOME").map(PathBuf::from),
        java_home: std::env::var_os("JAVA_HOME").map(PathBuf::from),
        xtoolbox_home: std::env::var_os("XTOOLBOX_HOME").map(PathBuf::from),
        xtoolbox_data_dir: std::env::var_os("XTOOLBOX_DATA_DIR").map(PathBuf::from),
        xtoolbox_xtool: std::env::var_os("XTOOLBOX_XTOOL").map(PathBuf::from),
        xtl_omnisette_url_set: std::env::var_os("XTL_OMNISETTE_URL").is_some(),
        xtoolbox_swift: std::env::var_os("XTOOLBOX_SWIFT").map(PathBuf::from),
        xtoolbox_darwin_sdk: std::env::var_os("XTOOLBOX_DARWIN_SDK").map(PathBuf::from),
        xtoolbox_cache_dir: std::env::var_os("XTOOLBOX_CACHE_DIR").map(PathBuf::from),
        xtoolbox_simctl: std::env::var_os("XTOOLBOX_SIMCTL").map(PathBuf::from),
        xsim_allow_host_ports: std::env::var("XSIM_ALLOW_HOST_PORTS").ok(),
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
        xdev_exe: std::env::current_exe().ok(),
    }
}

fn try_dispatch_internal_shim(
    inputs: &ProcessInputs,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Option<ExitCode> {
    let first = inputs.args.first().map(String::as_str)?;
    if first == "__nitro-shim" {
        let Some(tool) = inputs.args.get(1) else {
            drop(writeln!(stderr, "xdev __nitro-shim: missing tool name"));
            return Some(ExitCode::from(EXIT_ERROR));
        };
        let shim_args = inputs.args.get(2..).unwrap_or_default();
        let shim_ctx = NitroShimRunContext {
            cwd: &inputs.cwd,
            env: &inputs.env,
            shim_env: &inputs.nitro_shim_env,
            xdev_exe: inputs.xdev_exe.as_deref(),
        };
        return Some(ExitCode::from(run_nitro_shim(
            tool, shim_args, &shim_ctx, stdout, stderr,
        )));
    }
    if first == "__expo-shim" {
        let Some(subcmd) = inputs.args.get(1) else {
            drop(writeln!(stderr, "xdev __expo-shim: missing subcommand"));
            return Some(ExitCode::from(EXIT_ERROR));
        };
        let shim_args = inputs.args.get(2..).unwrap_or_default();
        let shim_ctx = ExpoShimRunContext {
            cwd: &inputs.cwd,
            env: &inputs.env,
            shim_env: &inputs.expo_shim_env,
        };
        return Some(ExitCode::from(run_expo_shim(
            subcmd, shim_args, &shim_ctx, stdout, stderr,
        )));
    }
    if first == "__darwin-tool" {
        let Some(tool) = inputs.args.get(1) else {
            drop(writeln!(stderr, "xdev __darwin-tool: missing tool name"));
            return Some(ExitCode::from(EXIT_ERROR));
        };
        let tool_args = inputs.args.get(2..).unwrap_or_default();
        let mut stdin = io::stdin().lock();
        return Some(ExitCode::from(run_darwin_tool_with_stdin(
            tool,
            tool_args,
            &inputs.env,
            &mut stdin,
            stdout,
            stderr,
        )));
    }
    None
}

fn main() -> ExitCode {
    let inputs = collect_process_inputs();
    ensure_build_nofile_limit();
    let wants_json = inputs.args.iter().any(|arg| {
        arg == "--json"
            || (inputs.args.first().map(String::as_str) == Some("xcodebuild") && arg == "-json")
    });
    let output_format = if wants_json {
        OutputFormat::Json
    } else {
        OutputFormat::Human
    };
    let host = HostPlatform::current();
    let mut stdout = io::stdout().lock();
    // Not locked: the threads that download frameworks report their progress there too.
    let mut stderr = io::stderr();
    let eco_ctx = cmd_ecosystem::ExecContext {
        host,
        env: &inputs.env,
        xdev_exe: inputs.xdev_exe.as_deref(),
    };

    if let Some(code) = try_dispatch_internal_shim(&inputs, &mut stdout, &mut stderr) {
        return code;
    }

    if inputs.args.len() <= xdev_core::cli::ARGS_COUNT_MAX
        && matches!(
            inputs.args.first().map(String::as_str),
            Some("web" | "device")
        )
    {
        return ExitCode::from(cmd_device::run(
            &inputs,
            output_format,
            &mut stdout,
            &mut stderr,
        ));
    }

    let code = match parse_command(&inputs.args, &inputs.cwd) {
        Ok(command) => {
            if let Some(eco_code) = cmd_ecosystem::try_dispatch_ecosystem_command(
                &command,
                &eco_ctx,
                &mut stdout,
                &mut stderr,
            ) {
                eco_code
            } else {
                dispatch_core_command(&command, &inputs, &eco_ctx, &mut stdout, &mut stderr)
            }
        }
        Err(err) => emit_error(&err, output_format, &mut stdout, &mut stderr),
    };

    ExitCode::from(code)
}

// Translate legacy backend diagnostics at the CLI boundary. Use fixed commands, never
// interpolate a project path, subprocess stderr, pairing record or signing material.
fn emit_error(
    err: &XdevError,
    format: OutputFormat,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let with_command;
    let diagnostic = if let Some(command) = prerequisite_command(err) {
        with_command = err.clone().with_hint(command);
        &with_command
    } else {
        err
    };
    xdev_core::cli::emit_error(diagnostic, format, stdout, stderr)
}

fn prerequisite_command(err: &XdevError) -> Option<&'static str> {
    let message = err.message();
    match message {
        "Swift toolchain not found"
        | "Swift C++ bridging header (include/swift/bridging) not found" => Some(remedy::SWIFT),
        "Darwin SDK bundle not found" => Some(remedy::SDK),
        "node not found on PATH" | "`node` not found on PATH (required for dev server)" => {
            Some(remedy::NODE)
        }
        "`bun` not found on PATH (required for dev server)" => Some(remedy::BUN),
        _ if message.starts_with("offline mode enabled (XDEV_OFFLINE) and artifact not cached") => {
            Some("unset XDEV_OFFLINE # retry the build when online")
        }
        "no available iOS simulator or connected USB iOS device found" => Some(
            "xdev run:ios --device generic --no-install # build without a device, or check xdev sim list and xdev devices",
        ),
        _ if message.starts_with("Darwin SDK bundle is missing") => Some(remedy::SDK),
        _ if message.starts_with("xtool not found") => Some(remedy::XTOOL),
        _ if message.starts_with("failed connecting to usbmuxd") => {
            Some(remedy::host_usbmuxd_remedy())
        }
        _ if message.starts_with("dynamic podspec requires ruby") => {
            Some(remedy::host_ruby_remedy())
        }
        _ if message.starts_with("no node_modules found")
            || message.starts_with("unable to resolve npm package")
            || message.starts_with("could not determine Hermes version under")
            || message.contains("Cannot find module")
            || message.contains("node_modules/.bin/react-native:") =>
        {
            Some("npm install")
        }
        _ if message.starts_with("failed reading ") && message.contains("/app.json:") => {
            Some("vi app.json # set the NitroUI app name and iOS project")
        }
        _ if message.starts_with("project directory does not exist")
            || message.starts_with("project path is not a directory")
            || message.starts_with("no Expo, React Native")
            || message.ends_with("does not declare expo, react-native, or nitro-ui") =>
        {
            Some("xdev detect . # run in the application directory")
        }
        _ if message.starts_with("app bundle missing:")
            || message.starts_with("Dev Client IPA not found:") =>
        {
            Some("xdev run:ios --device generic --no-install")
        }
        _ => cmd_sim::simulator_command(err),
    }
}

fn run_passthrough(
    inv: &xdev_runtime::passthrough::PassthroughInvocation,
) -> Result<u8, XdevError> {
    execute_passthrough(inv).map_err(|err| {
        let command = match inv.program.as_str() {
            "npx" => remedy::NODE,
            "bunx" => remedy::BUN,
            "xcodebuild" => "sudo xcode-select --switch /Applications/Xcode.app/Contents/Developer",
            "flutter" => remedy::FLUTTER,
            "gradle" => remedy::GRADLE,
            "./gradlew" => "chmod +x ./gradlew",
            "cargo" => remedy::RUST,
            "dx" => "cargo install dioxus-cli",
            "dotnet" => remedy::DOTNET,
            _ => return err,
        };
        err.with_hint(command)
    })
}

fn dispatch_core_command(
    command: &Command,
    inputs: &ProcessInputs,
    ctx: &cmd_ecosystem::ExecContext<'_>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    if let Some(code) = try_dispatch_release_command(command, inputs, ctx, stdout, stderr) {
        return code;
    }
    let cwd = inputs.cwd.as_path();
    match command {
        Command::Doctor {
            project_dir,
            output_format: fmt,
        } => run_doctor(
            project_dir.as_deref(),
            cwd,
            ctx.host,
            ctx.env,
            *fmt,
            stdout,
            stderr,
        ),
        Command::Devices { output_format: fmt } => run_devices(ctx.env, *fmt, stdout, stderr),
        Command::DeviceReady(options) => run_device_ready(ctx.env, options, stdout, stderr),
        Command::OpenUrl(options) => run_open_url(ctx.env, options, stdout, stderr),
        Command::Fingerprint {
            project_dir,
            configuration,
            output_format: fmt,
        } => run_fingerprint(
            project_dir,
            *configuration,
            ctx.host,
            ctx.env,
            *fmt,
            stdout,
            stderr,
        ),
        Command::Plan {
            project_dir,
            configuration,
            output_format: fmt,
        } => run_plan(
            project_dir,
            *configuration,
            ctx.host,
            ctx.env,
            *fmt,
            stdout,
            stderr,
        ),
        Command::RunIos(options) => {
            run_ios_command(options, ctx.host, ctx.env, ctx.xdev_exe, stdout, stderr)
        }
        Command::Start(options) => {
            run_start_command(options, ctx.host, ctx.env, ctx.xdev_exe, stdout, stderr)
        }
        Command::Sim(sim_cmd) => {
            cmd_sim::run_sim_command(sim_cmd, ctx.host, ctx.env, stdout, stderr)
        }
        Command::Test(test_opts) => {
            cmd_sim::run_test_command(test_opts, ctx.host, ctx.env, stdout, stderr)
        }
        Command::Debug(debug_cmd) => cmd_debug::run_debug_command(
            debug_cmd,
            ctx.host,
            ctx.env,
            &inputs.debug_env,
            stdout,
            stderr,
        ),
        other => execute(other, ctx.host, stdout, stderr),
    }
}

fn try_dispatch_release_command(
    command: &Command,
    inputs: &ProcessInputs,
    ctx: &cmd_ecosystem::ExecContext<'_>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Option<u8> {
    let cwd = inputs.cwd.as_path();
    match command {
        Command::Build(options) => Some(cmd_release::run_build_command(
            options,
            ctx.host,
            ctx.env,
            &inputs.remote_env,
            stdout,
            stderr,
        )),
        Command::Cache(options) => Some(cmd_release::run_cache_command(
            options,
            cwd,
            ctx.env,
            &inputs.remote_env,
            stdout,
            stderr,
        )),
        Command::Ci(options) => Some(cmd_release::run_ci_command(options, stdout, stderr)),
        Command::Schema(options) => Some(cmd_release::run_schema_cli(options, stdout, stderr)),
        Command::Rpc(options) => Some(cmd_release::run_rpc_command(
            options,
            ctx.host,
            ctx.env,
            &inputs.remote_env,
            stdout,
            stderr,
        )),
        Command::Mcp(options) => Some(cmd_release::run_mcp_command(
            options,
            ctx.host,
            ctx.env,
            &inputs.remote_env,
            stdout,
            stderr,
        )),
        _ => None,
    }
}

fn run_doctor(
    project_dir: Option<&Path>,
    cwd: &Path,
    host: HostPlatform,
    env: &EnvSnapshot,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let probe = probe_toolchain(host, env);
    let report = match doctor_report(project_dir, cwd, probe, env) {
        Ok(report) => report,
        Err(err) => return emit_error(&err, output_format, stdout, stderr),
    };
    let write_res = match output_format {
        OutputFormat::Json => serde_json::to_string_pretty(&report).map_or_else(
            |_| Err(io::Error::other("json error")),
            |json| writeln!(stdout, "{json}"),
        ),
        OutputFormat::Human => write_human_doctor(&report, stdout),
    };
    if write_res.is_err() {
        return EXIT_ERROR;
    }
    if report.ready { EXIT_OK } else { EXIT_ERROR }
}

fn doctor_report(
    project_dir: Option<&Path>,
    cwd: &Path,
    probe: ToolchainProbe,
    env: &EnvSnapshot,
) -> Result<DoctorReport, XdevError> {
    let dir = project_dir.unwrap_or(cwd);
    let project = match detect_project(dir, probe.host) {
        Ok(summary) => Some(summary),
        Err(err) if project_dir.is_none() && err.code() == ErrorCode::ProjectNotFound => None,
        Err(err) => return Err(err),
    };
    let needs_ruby = project
        .as_ref()
        .is_some_and(|p| project_podspecs_need_ruby(dir, p.kind));
    DoctorReport::inspect(probe, env, project.as_ref(), needs_ruby)
}

const PODSPEC_SCAN_ENTRIES_MAX: usize = 512;

fn project_podspecs_need_ruby(project_dir: &Path, kind: ProjectKind) -> bool {
    if matches!(
        kind,
        ProjectKind::NitroUi
            | ProjectKind::SwiftPackage
            | ProjectKind::KotlinMultiplatform
            | ProjectKind::RustIos
            | ProjectKind::DotnetIos
    ) {
        return false;
    }
    let ios_dir = project_dir.join("ios");
    let ios_opt = ios_dir.is_dir().then_some(ios_dir.as_path());
    if dir_has_ruby_podspec(&ios_dir, project_dir, ios_opt) {
        return true;
    }
    let nm_dir = project_dir.join("node_modules");
    let Ok(entries) = fs::read_dir(&nm_dir) else {
        return false;
    };
    let mut checked = 0usize;
    for entry in entries.take(PODSPEC_SCAN_ENTRIES_MAX).flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') {
            continue;
        }
        if name_str.starts_with('@') {
            if check_scoped_nm_podspecs(&path, project_dir, ios_opt, &mut checked) {
                return true;
            }
        } else if check_pkg_dir_podspecs(&path, project_dir, ios_opt) {
            return true;
        }
        checked += 1;
        if checked >= PODSPEC_SCAN_ENTRIES_MAX {
            break;
        }
    }
    false
}

fn check_scoped_nm_podspecs(
    scope_dir: &Path,
    project_dir: &Path,
    ios_opt: Option<&Path>,
    checked: &mut usize,
) -> bool {
    let Ok(entries) = fs::read_dir(scope_dir) else {
        return false;
    };
    for entry in entries.take(PODSPEC_SCAN_ENTRIES_MAX).flatten() {
        let path = entry.path();
        if path.is_dir() && check_pkg_dir_podspecs(&path, project_dir, ios_opt) {
            return true;
        }
        *checked += 1;
        if *checked >= PODSPEC_SCAN_ENTRIES_MAX {
            break;
        }
    }
    false
}

fn check_pkg_dir_podspecs(pkg_dir: &Path, project_dir: &Path, ios_opt: Option<&Path>) -> bool {
    for sub in [
        pkg_dir.to_path_buf(),
        pkg_dir.join("ios"),
        pkg_dir.join("apple"),
    ] {
        if dir_has_ruby_podspec(&sub, project_dir, ios_opt) {
            return true;
        }
    }
    false
}

fn dir_has_ruby_podspec(dir: &Path, project_dir: &Path, ios_opt: Option<&Path>) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.take(PODSPEC_SCAN_ENTRIES_MAX).flatten() {
        let path = entry.path();
        if path.is_file()
            && path.extension().and_then(|e| e.to_str()) == Some("podspec")
            && podspec_needs_ruby(&path, Some(project_dir), ios_opt)
        {
            return true;
        }
    }
    false
}

fn write_human_doctor(report: &DoctorReport, stdout: &mut dyn Write) -> io::Result<()> {
    let probe = &report.probe;
    if let Some(kind) = report.project_kind {
        writeln!(stdout, "project: {kind:?}")?;
    }
    writeln!(stdout, "host: {:?}", probe.host)?;
    if let Some(version) = &probe.swift_version {
        writeln!(stdout, "swift: {version}")?;
    }
    if let Some(version) = &probe.xtool_version {
        writeln!(stdout, "xtool: {version} (recommended >= 1.24.0)")?;
    }
    if let Some(sdk) = &probe.darwin_sdk {
        writeln!(stdout, "darwin_sdk: {}", sdk.sdk_version)?;
    }
    for (tool, available) in &report.checks {
        if *available && !matches!(*tool, "swift" | "xtool" | "xtool_version" | "darwin_sdk") {
            writeln!(stdout, "{tool}: available")?;
        }
    }
    for issue in &probe.issues {
        if !issue.contains("not found") {
            writeln!(stdout, "issue: {issue}")?;
        }
    }
    for action in &report.remediations {
        let level = if action.required {
            "required"
        } else {
            "optional"
        };
        writeln!(
            stdout,
            "{}: missing ({level})\n  {}",
            action.tool, action.command
        )?;
    }
    writeln!(stdout, "build ready: {}", report.ready)
}

fn run_fingerprint(
    project_dir: &Path,
    configuration: BuildConfiguration,
    host: HostPlatform,
    env: &EnvSnapshot,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let summary = match detect_project(project_dir, host) {
        Ok(s) => s,
        Err(err) => return emit_error(&err, output_format, stdout, stderr),
    };
    let ctx = build_cli_fingerprint_context(project_dir, summary.kind, configuration, host, env);
    let mut fp = match compute_native_fingerprint(project_dir, &ctx) {
        Ok(val) => val,
        Err(err) => return emit_error(&err, output_format, stdout, stderr),
    };
    if summary.kind == ProjectKind::SwiftPackage && project_dir.join("xtool.yml").is_file() {
        let manifest = match xdev_runtime::ecosystem::XtoolManifest::read(project_dir) {
            Ok(manifest) => manifest,
            Err(err) => return emit_error(&err, output_format, stdout, stderr),
        };
        fp.sha256 = manifest.fingerprint(&fp.sha256);
        fp.files_hashed = fp.files_hashed.saturating_add(1);
    }
    let cache_path = resolve_build_root(project_dir, env).join("fingerprint-cache.json");
    let cache_hit = NativeBuildCache::load_or_empty(&cache_path)
        .is_ok_and(|cache| cache.lookup_valid(&fp.sha256).is_some());
    let payload = serde_json::json!({
        "sha256": fp.sha256,
        "files_hashed": fp.files_hashed,
        "kind": fp.kind,
        "configuration": fp.configuration,
        "cache_hit": cache_hit,
    });
    match output_format {
        OutputFormat::Json => match serde_json::to_string_pretty(&payload) {
            Ok(json) => {
                if writeln!(stdout, "{json}").is_ok() {
                    EXIT_OK
                } else {
                    EXIT_ERROR
                }
            }
            Err(_) => EXIT_ERROR,
        },
        OutputFormat::Human => {
            if writeln!(
                stdout,
                "fingerprint: {} (files: {}, kind: {:?}, cache_hit: {cache_hit})",
                fp.sha256, fp.files_hashed, fp.kind
            )
            .is_ok()
            {
                EXIT_OK
            } else {
                EXIT_ERROR
            }
        }
    }
}

fn build_cli_fingerprint_context(
    project_dir: &Path,
    kind: ProjectKind,
    configuration: BuildConfiguration,
    host: HostPlatform,
    env: &EnvSnapshot,
) -> xdev_core::fingerprint::FingerprintContext {
    let probe = probe_toolchain(host, env);
    default_fingerprint_context(project_dir, kind, configuration, &probe, env)
}

/// Asks before device identifiers go to Apple. Anything but a clear yes means no.
fn agrees_to_contact_apple(input: &mut dyn io::BufRead, stderr: &mut dyn Write) -> bool {
    const ANSWER_BYTES_MAX: u64 = 64;
    const QUESTION: &str = "\
This device needs a developer image, and Apple must approve it for this device first.
xdev would send Apple the device's unique chip number (ECID), its chip and board model,
a one-time number and checksums of the image files. Your Apple ID and apps are not sent.
Contact Apple and mount the image? [y/N] ";
    if write!(stderr, "{QUESTION}")
        .and_then(|()| stderr.flush())
        .is_err()
    {
        return false;
    }
    let mut answer = String::new();
    let read = io::BufRead::read_line(&mut io::Read::take(input, ANSWER_BYTES_MAX), &mut answer);
    read.is_ok() && matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn run_device_ready(
    env: &EnvSnapshot,
    options: &xdev_core::cli::DeviceReadyOptions,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let format = options.output_format;
    let interactive =
        format == OutputFormat::Human && io::stdin().is_terminal() && io::stderr().is_terminal();
    let mut result = xdev_runtime::usb_launch::device_ready(env, options, stderr);
    if interactive
        && matches!(&result, Err(failure) if failure.needs_consent)
        && agrees_to_contact_apple(&mut io::stdin().lock(), stderr)
    {
        let agreed = xdev_core::cli::DeviceReadyOptions {
            personalize: true,
            ..options.clone()
        };
        result = xdev_runtime::usb_launch::device_ready(env, &agreed, stderr);
    }
    let report = match result {
        Ok(report) => report,
        Err(failure) => return emit_error(&failure.error, format, stdout, stderr),
    };
    let message = match format {
        OutputFormat::Human => report.to_string(),
        OutputFormat::Json => match serde_json::to_string(&report) {
            Ok(value) => value,
            Err(_) => return EXIT_ERROR,
        },
    };
    if writeln!(stdout, "{message}").is_ok() {
        EXIT_OK
    } else {
        EXIT_ERROR
    }
}

fn run_open_url(
    env: &EnvSnapshot,
    options: &OpenUrlOptions,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let format = options.output_format;
    if let Err(err) = xdev_runtime::usb_launch::open_usb_url(
        env,
        options.udid.as_deref(),
        &options.app_id,
        &options.url,
    ) {
        return emit_error(&err, format, stdout, stderr);
    }
    let message = match format {
        OutputFormat::Human => "iOS accepted the URL launch request.",
        OutputFormat::Json => r#"{"ok":true}"#,
    };
    if writeln!(stdout, "{message}").is_ok() {
        EXIT_OK
    } else {
        EXIT_ERROR
    }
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

fn checked_build_dir(dir: &Path) -> Result<PathBuf, XdevError> {
    let path = std::path::absolute(dir).map_err(|err| XdevError::io(dir, &err))?;
    if path
        .ancestors()
        .any(|p| p.is_symlink() || p.ends_with("node_modules"))
        || path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        || path.parent().is_none()
    {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "unsafe --build-dir path",
        ));
    }
    Ok(path)
}

/// Asks for a device when `--device` names none and a person is at the terminal.
fn with_chosen_device(
    options: &RunIosOptions,
    host: HostPlatform,
    env: &EnvSnapshot,
    stderr: &mut dyn Write,
) -> Result<RunIosOptions, XdevError> {
    let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
    let mut stdin = io::stdin().lock();
    let input = interactive.then_some(&mut stdin as &mut dyn io::BufRead);
    let device = choose_device(options, host, env, input, stderr)?;
    Ok(RunIosOptions {
        device,
        ..options.clone()
    })
}

fn run_ios_command(
    options: &RunIosOptions,
    host: HostPlatform,
    env: &EnvSnapshot,
    xdev_exe: Option<&Path>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let mut runtime = env.clone();
    if let Some(dir) = &options.build_dir {
        match checked_build_dir(dir) {
            Ok(path) => runtime.xdev_build_dir = Some(path),
            Err(err) => return emit_error(&err, options.output_format, stdout, stderr),
        }
    }
    let env = &runtime;
    if host != HostPlatform::MacOs
        && let Some(binary_path) = &options.binary
    {
        let options = &match with_chosen_device(options, host, env, stderr) {
            Ok(chosen) => chosen,
            Err(err) => return emit_error(&err, options.output_format, stdout, stderr),
        };
        return cmd_sim::try_install_prebuilt_to_simulator(
            binary_path,
            options,
            host,
            env,
            stdout,
            stderr,
        )
        .unwrap_or_else(|| {
            let probe = probe_toolchain(host, env);
            run_binary_install_cli(binary_path, options, &probe, env, stdout, stderr)
        });
    }

    let summary = match detect_project(&options.project_dir, host) {
        Ok(summary) => summary,
        Err(err) => return emit_error(&err, options.output_format, stdout, stderr),
    };

    if host == HostPlatform::MacOs {
        let result = if cmd_macos::handles(summary.kind) {
            with_chosen_device(options, host, env, stderr)
                .and_then(|chosen| cmd_macos::run_ios(summary.kind, &chosen, env, stdout, stderr))
        } else {
            run_passthrough(&plan_run_ios_passthrough(summary.kind, options))
        };
        return match result {
            Ok(code) => code,
            Err(err) => emit_error(&err, options.output_format, stdout, stderr),
        };
    }

    let options = &match with_chosen_device(options, host, env, stderr) {
        Ok(chosen) => chosen,
        Err(err) => return emit_error(&err, options.output_format, stdout, stderr),
    };
    let probe = probe_toolchain(host, env);
    let eco_ctx = cmd_ecosystem::ExecContext {
        host,
        env,
        xdev_exe,
    };

    if let Some(ipa_path) = &options.dev_client_ipa {
        return run_dev_client_cli(summary.kind, ipa_path, options, &eco_ctx, stdout, stderr);
    }

    run_linux_ios_build_and_metro(&summary, options, &probe, &eco_ctx, stdout, stderr)
}

fn linux_metro_toolchain_ready(kind: ProjectKind, probe: &ToolchainProbe) -> bool {
    probe.swift_bin.is_some()
        && probe.swift_cpp_include.is_some()
        && probe.xtool_bin.is_some()
        && probe.darwin_sdk.is_some()
        && resolve_js_runtime(kind, probe).is_ok()
}

fn run_ios_dev_server<'a>(
    summary: &ProjectSummary,
    options: &'a RunIosOptions,
    probe: &'a ToolchainProbe,
    eco_ctx: &cmd_ecosystem::ExecContext<'a>,
) -> RunIosDevServer<'a> {
    RunIosDevServer {
        kind: summary.kind,
        options,
        has_expo_dev_client: summary.capabilities.has_expo_dev_client,
        probe,
        env: eco_ctx.env,
        xdev_exe: eco_ctx.xdev_exe,
    }
}

fn run_linux_ios_build_and_metro(
    summary: &ProjectSummary,
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    eco_ctx: &cmd_ecosystem::ExecContext<'_>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    if linux_metro_toolchain_ready(summary.kind, probe)
        && let Err(err) = ensure_metro_before_build(summary.kind, options)
    {
        return emit_error(&err, options.output_format, stdout, stderr);
    }
    let auto_metro = should_auto_start_metro(summary.kind, options);
    let require_metro = requires_verified_metro(summary.kind, options);
    let mut managed_metro: Option<ManagedDevServer> = None;
    let dev_server = run_ios_dev_server(summary, options, probe, eco_ctx);
    let build_exit = match summary.kind {
        ProjectKind::Expo | ProjectKind::NitroUi | ProjectKind::BareReactNative => {
            let build_res = {
                let mut early_metro = None;
                let mut launch_hook = |stage: LaunchStage<'_>| -> Result<(), XdevError> {
                    match stage {
                        LaunchStage::Installing if auto_metro => {
                            early_metro = dev_server.start_before_install(stderr);
                        }
                        LaunchStage::Launching { bundle_id } if auto_metro => {
                            let early = early_metro.take();
                            managed_metro =
                                dev_server.ensure_ready(early, Some(bundle_id), stderr)?;
                        }
                        LaunchStage::Launching { .. } if require_metro => {
                            verify_live_metro_ready(options.port)?;
                        }
                        LaunchStage::Installing | LaunchStage::Launching { .. } => {}
                    }
                    Ok(())
                };
                let need_hook = auto_metro || require_metro;
                let before_launch: Option<BeforeLaunchHook<'_>> =
                    need_hook.then_some(&mut launch_hook);
                run_linux_metro_kind_build(
                    summary.kind,
                    options,
                    probe,
                    eco_ctx.env,
                    before_launch,
                    stdout,
                )
            };
            match build_res {
                Ok(code) => code,
                Err(err) => emit_error(&err, options.output_format, stdout, stderr),
            }
        }
        _ => cmd_ecosystem::run_linux_ecosystem_run_ios(
            summary.kind,
            options,
            probe,
            eco_ctx,
            stdout,
            stderr,
        ),
    };
    if build_exit != EXIT_OK {
        return build_exit;
    }
    if let Some(server) = managed_metro {
        let _ = stdout.flush().ok();
        return match server.wait_until_exit() {
            Ok(code) => code,
            Err(err) => emit_error(&err, options.output_format, stdout, stderr),
        };
    }
    EXIT_OK
}

fn run_linux_metro_kind_build(
    kind: ProjectKind,
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    before_launch: Option<BeforeLaunchHook<'_>>,
    stdout: &mut dyn Write,
) -> Result<u8, XdevError> {
    match kind {
        ProjectKind::Expo => {
            let report = run_linux_expo_build_with_hook(options, probe, env, before_launch)?;
            Ok(emit_json_or_human_build(
                &report,
                options.output_format,
                stdout,
            ))
        }
        ProjectKind::NitroUi => {
            let report = run_linux_nitro_ui_build_with_hook(options, probe, env, before_launch)?;
            Ok(emit_json_or_human_nitro_build(
                &report,
                options.output_format,
                stdout,
            ))
        }
        ProjectKind::BareReactNative => {
            let report = run_linux_bare_rn_build_with_hook(options, probe, env, before_launch)?;
            Ok(emit_json_or_human_bare_rn_build(
                &report,
                options.output_format,
                stdout,
            ))
        }
        _ => Ok(EXIT_OK),
    }
}

fn run_binary_install_cli(
    binary_path: &Path,
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    match install_prebuilt_binary(binary_path, options, probe, env) {
        Ok((app_name, bundle_identifier)) => {
            let installed = options.device != DeviceSelector::GenericBuildOnly;
            let report = serde_json::json!({
                "app_name": app_name,
                "bundle_identifier": bundle_identifier,
                "binary_path": binary_path,
                "installed": installed,
            });
            let res = match options.output_format {
                OutputFormat::Json => serde_json::to_string_pretty(&report).map_or_else(
                    |_| Err(io::Error::other("json error")),
                    |json| writeln!(stdout, "{json}"),
                ),
                OutputFormat::Human => writeln!(
                    stdout,
                    "installed binary {app_name} ({bundle_identifier}) from {}",
                    binary_path.display()
                ),
            };
            if res.is_ok() { EXIT_OK } else { EXIT_ERROR }
        }
        Err(err) => emit_error(&err, options.output_format, stdout, stderr),
    }
}

const fn should_auto_start_metro(kind: ProjectKind, options: &RunIosOptions) -> bool {
    matches!(
        kind,
        ProjectKind::Expo | ProjectKind::BareReactNative | ProjectKind::NitroUi
    ) && matches!(options.configuration, BuildConfiguration::Debug)
        && matches!(options.output_format, OutputFormat::Human)
        && matches!(options.install, InstallPolicy::Install)
        && matches!(options.bundler, BundlerPolicy::Start)
        && !matches!(options.device, DeviceSelector::GenericBuildOnly)
}

fn run_plan(
    project_dir: &Path,
    configuration: BuildConfiguration,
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
        OutputFormat::Human => {
            if let Some(udid) = &report.simulator_udid {
                writeln!(
                    stdout,
                    "built bare RN {} ({}) [{}] at {} and launched on simulator {} ({udid}, pid: {:?}) [nitro: {}, rpath: {}, cache_hit: {}]",
                    report.app_name,
                    report.bundle_identifier,
                    report.target_triple,
                    report.app_bundle_path.display(),
                    report.simulator_name.as_deref().unwrap_or("simulator"),
                    report.simulator_pid,
                    report.nitro_modules.len(),
                    report.rpath_audit.binaries_checked,
                    report.cache_hit
                )
            } else {
                writeln!(
                    stdout,
                    "built bare RN {} ({}) [{}] at {} [nitro: {}, rpath: {}, cache_hit: {}, installed: {}]",
                    report.app_name,
                    report.bundle_identifier,
                    report.target_triple,
                    report.app_bundle_path.display(),
                    report.nitro_modules.len(),
                    report.rpath_audit.binaries_checked,
                    report.cache_hit,
                    report.installed
                )
            }
        }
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
        OutputFormat::Human => {
            if let Some(udid) = &report.simulator_udid {
                writeln!(
                    stdout,
                    "built NitroUI {} ({}) [{}] at {} and launched on simulator {} ({udid}, pid: {:?}) [fingerprint: {}, cache_hit: {}]",
                    report.app_name,
                    report.bundle_identifier,
                    report.target_triple,
                    report.app_bundle_path.display(),
                    report.simulator_name.as_deref().unwrap_or("simulator"),
                    report.simulator_pid,
                    report.fingerprint,
                    report.cache_hit
                )
            } else {
                writeln!(
                    stdout,
                    "built NitroUI {} ({}) [{}] at {} [fingerprint: {}, cache_hit: {}, installed: {}]",
                    report.app_name,
                    report.bundle_identifier,
                    report.target_triple,
                    report.app_bundle_path.display(),
                    report.fingerprint,
                    report.cache_hit,
                    report.installed
                )
            }
        }
    };
    if res.is_ok() { EXIT_OK } else { EXIT_ERROR }
}

fn run_dev_client_cli(
    kind: ProjectKind,
    ipa_path: &Path,
    options: &RunIosOptions,
    ctx: &cmd_ecosystem::ExecContext<'_>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let probe = probe_toolchain(ctx.host, ctx.env);
    match run_dev_client_fast_path(
        kind,
        ipa_path,
        options,
        &probe,
        ctx.env,
        ctx.xdev_exe,
        stderr,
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

fn run_start_command(
    options: &StartOptions,
    host: HostPlatform,
    env: &EnvSnapshot,
    xdev_exe: Option<&Path>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let summary = match detect_project(&options.project_dir, host) {
        Ok(summary) => summary,
        Err(err) => return emit_error(&err, options.output_format, stdout, stderr),
    };

    if host == HostPlatform::MacOs {
        return match plan_start_passthrough(summary.kind, options)
            .and_then(|inv| run_passthrough(&inv))
        {
            Ok(code) => code,
            Err(err) => emit_error(&err, options.output_format, stdout, stderr),
        };
    }

    let probe = probe_toolchain(host, env);
    match run_linux_start(summary.kind, options, &probe, env, xdev_exe, stderr) {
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
        OutputFormat::Human => {
            if let Some(udid) = &report.simulator_udid {
                writeln!(
                    stdout,
                    "built {} ({}) [{}] at {} and launched on simulator {} ({udid}, pid: {:?}) [rpath binaries: {}]",
                    report.app_name,
                    report.bundle_identifier,
                    report.target_triple,
                    report.app_bundle_path.display(),
                    report.simulator_name.as_deref().unwrap_or("simulator"),
                    report.simulator_pid,
                    report.rpath_audit.binaries_checked,
                )
            } else {
                writeln!(
                    stdout,
                    "built {} ({}) [{}] at {} [rpath binaries: {}, installed: {}]",
                    report.app_name,
                    report.bundle_identifier,
                    report.target_triple,
                    report.app_bundle_path.display(),
                    report.rpath_audit.binaries_checked,
                    report.installed
                )
            }
        }
    };
    if res.is_ok() { EXIT_OK } else { EXIT_ERROR }
}

#[cfg(test)]
mod readiness_tests {
    use super::*;

    #[test]
    fn only_a_clear_yes_contacts_apple() {
        for (answer, agreed) in [
            ("y\n", true),
            (" YES \n", true),
            ("yes", true),
            ("\n", false),
            ("", false),
            ("n\n", false),
            ("yep\n", false),
            ("no\nyes\n", false),
        ] {
            let mut question = Vec::new();
            assert_eq!(
                agrees_to_contact_apple(&mut answer.as_bytes(), &mut question),
                agreed,
                "{answer:?}"
            );
            let question = String::from_utf8(question).unwrap();
            assert!(question.contains("ECID") && question.ends_with("[y/N] "));
        }
    }

    #[test]
    fn disconnected_device_reports_one_json_failure() {
        let env = EnvSnapshot {
            usbmuxd_socket_address: Some("/nonexistent/xdev-test.sock".to_owned()),
            ..EnvSnapshot::default()
        };
        let options = xdev_core::cli::DeviceReadyOptions {
            udid: None,
            image: None,
            personalize: false,
            output_format: OutputFormat::Json,
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_ne!(
            run_device_ready(&env, &options, &mut out, &mut err),
            EXIT_OK
        );
        assert_eq!(err.as_slice(), b"");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&out).unwrap()["ok"],
            false
        );
    }
}
