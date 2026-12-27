//! Stage 5.2 runtime execution for managed `LLDB` (`PYTHONHOME`/`LD_LIBRARY_PATH`
//! isolation), iOS `>= 27` `Tailnet` deployment, local `.ips`/`.crash` symbolication, `xsim`
//! Stage I tooling hooks, and experimental `no-xcode` stub workspaces.
//!
//! Reads configuration exclusively from explicit [`EnvSnapshot`] and [`DebugEnvConfig`] structs
//! without reading ambient process globals, never mutates `node_modules/`, and isolates all
//! generated files inside [`SafeOutputRoot`].

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use crate::simctl::{SimctlBackend, redact_output};
use serde_json::Value;
use xdev_core::debug::{
    CpuProfilePlan, CpuProfileSource, DebugInspectorOptions, DebugLldbOptions, DebugNetworkOptions,
    DebugNoXcodeOptions, DebugProfileOptions, DebugSymbolicateOptions, DebugTailnetOptions,
    DebugTargetKind, DeviceTransport, FLAMEGRAPH_MAX_DEPTH_CAP, FOLDED_INPUT_BYTES_MAX,
    FlamegraphConfig, IPS_BYTES_MAX, IpsCrashReport, LldbAction, LldbAttachTarget,
    LldbScriptOptions, LldbSessionPlan, MachoSymbolBinaryInfo, NO_XCODE_CORE_FRAMEWORKS,
    NO_XCODE_STUBS_MAX, NetworkCaptureConfig, NetworkMockRule, NoXcodeManifest, NoXcodeSourceKind,
    NoXcodeStubEntry, NoXcodeStubSource, PAIRING_RECORD_BYTES_MAX, PrivatePythonRuntime,
    REDACTED_PLACEHOLDER, RedactedSecret, SYMBOLIZER_BATCH_MAX, SdkMode, SymbolResolutionSource,
    SymbolicatedFrame, SymbolicationReport, TBD_BYTES_MAX, TailnetDeviceRecord, WebInspectorPlan,
    aggregate_folded_stacks, build_cpu_profile_plan, build_debugserver_plan,
    build_lldb_session_plan, build_network_hook_argv, build_web_inspector_plan,
    compute_image_offset, compute_unslid_address, map_tbd_install_name_to_sdk_rel_path,
    parse_crash_report, parse_folded_stacks, parse_tbd_v4, read_macho_symbol_slices,
    redact_sensitive_text, render_flamegraph_svg, render_lldb_init_script,
    resolve_frame_from_symtab, serialize_network_capture_config_json,
    validate_no_xcode_feature_boundary, validate_remote_pairing_port, validate_tailnet_host,
    validate_tailnet_ios_version, write_lldb_init_script,
};
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::HostPlatform;
use xdev_core::overlay::SafeOutputRoot;
use xdev_core::simctl::SimctlDriverFlavor;

use crate::build_common::resolve_build_root;
use crate::toolchain::{EnvSnapshot, ToolchainProbe};

const MAX_CAPTURED_OUTPUT_LINES: usize = 200;
const RULES_FILE_BYTES_MAX: usize = 1024 * 1024;

/// Explicit Stage 5.2 debugging environment overrides captured once in `main.rs`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DebugEnvConfig {
    /// Optional explicit `XDEV_LLDB` binary path.
    pub lldb: Option<PathBuf>,
    /// Optional explicit `XDEV_LLVM_SYMBOLIZER` binary path.
    pub llvm_symbolizer: Option<PathBuf>,
    /// Optional explicit `XDEV_PRIVATE_PYTHON_HOME` isolated `CPython` root for `LLDB`.
    pub private_python_home: Option<PathBuf>,
    /// Optional explicit `XDEV_TAILNET_PAIRING_DIR` directory containing `remote_*.plist` files.
    pub tailnet_pairing_dir: Option<PathBuf>,
    /// Optional explicit `XDEV_NO_XCODE_STUBS_DIR` directory containing local `.tbd` v4 stubs.
    pub no_xcode_stubs_dir: Option<PathBuf>,
}

/// Discovered Stage 5.2 debugging tools resolved without modifying [`ToolchainProbe`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DebugToolchainProbe {
    /// Resolved `lldb` executable path.
    pub lldb_bin: Option<PathBuf>,
    /// Resolved `llvm-symbolizer` executable path.
    pub llvm_symbolizer_bin: Option<PathBuf>,
    /// Discovered isolated private `libpython` runtime for `LLDB`.
    pub private_python: Option<PrivatePythonRuntime>,
    /// Resolved `simctl` executable path (from [`ToolchainProbe`]).
    pub simctl_bin: Option<PathBuf>,
    /// Resolved directory containing `Tailnet` `RemotePairing` plist files.
    pub tailnet_pairing_dir: Option<PathBuf>,
    /// Resolved directory containing user-supplied `no-xcode` `.tbd` stubs.
    pub no_xcode_stubs_dir: Option<PathBuf>,
}

/// Execution or dry-run report for `xdev debug lldb`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LldbAttachReport {
    /// Structured response for explicit simulator debugserver actions.
    pub result: Option<Value>,
    /// Whether LLDB or the selected simulator command ran.
    pub executed: bool,
    /// Full session plan including isolated Python env and init script path.
    pub plan: LldbSessionPlan,
    /// Exit code returned by the selected tool.
    pub exit_code: Option<i32>,
    /// Redacted bounded lines captured from the selected tool.
    pub output_lines: Vec<String>,
}

/// Execution or dry-run report for `xdev debug tailnet`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TailnetDeployReport {
    /// `true` when `xtool` deployment ran; `false` on `--dry-run`.
    pub executed: bool,
    /// Validated `Tailnet` device metadata with strictly redacted pairing secrets.
    pub device: TailnetDeviceRecord,
    /// Optional artifact path targeted for install.
    pub artifact: Option<PathBuf>,
    /// Optional bundle identifier targeted for launch.
    pub bundle_id: Option<String>,
    /// Resolved `xtool` binary used for device delivery.
    pub xtool_bin: Option<PathBuf>,
}

/// Execution or dry-run report for `xdev debug inspector`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct WebInspectorReport {
    /// JSON-RPC result returned by the Simulator Interface.
    pub result: Option<Value>,
    /// `true` when `simctl` was invoked; `false` on `--dry-run`.
    pub executed: bool,
    /// Planned loopback `WebKit` `DevTools` endpoint and `simctl` argv.
    pub plan: WebInspectorPlan,
    /// Resolved `simctl` executable path.
    pub simctl_bin: Option<PathBuf>,
    /// Redacted bounded output lines from `simctl`.
    pub hook_output: Vec<String>,
}

/// Execution or dry-run report for `xdev debug profile`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CpuProfileReport {
    /// `true` when stack profiling/rendering ran; `false` on `--dry-run`.
    pub executed: bool,
    /// `true` when an SVG `FlameGraph` was written inside [`SafeOutputRoot`].
    pub svg_written: bool,
    /// Planned profiling inputs, output paths, and `simctl` argv.
    pub plan: CpuProfilePlan,
    /// Total aggregated sample count (when folded stacks were parsed).
    pub total_samples: Option<u64>,
    /// Maximum stack depth seen (when folded stacks were parsed).
    pub max_depth_seen: Option<usize>,
    /// Size of rendered SVG file in bytes.
    pub svg_bytes: Option<usize>,
}

/// Execution or dry-run report for `xdev debug network`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct NetworkHookReport {
    /// `true` when config was written and `simctl` hook ran; `false` on `--dry-run`.
    pub executed: bool,
    /// Validated loopback zero-proxy capture and mock rule configuration.
    pub config: NetworkCaptureConfig,
    /// Path where serialized JSON config was (or would be) written inside [`SafeOutputRoot`].
    pub config_json_path: PathBuf,
    /// `simctl` CLI-contract argument vector.
    pub simctl_argv: Vec<String>,
    /// Resolved `simctl` binary path.
    pub simctl_bin: Option<PathBuf>,
}

/// Execution or dry-run report for `xdev debug no-xcode`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct NoXcodeWorkspaceReport {
    /// `true` when read-only stub symlinks and manifest were written inside [`SafeOutputRoot`].
    pub executed: bool,
    /// Generated `no-xcode` sysroot manifest.
    pub manifest: NoXcodeManifest,
    /// Path to `no-xcode-manifest.json` inside [`SafeOutputRoot`].
    pub manifest_path: PathBuf,
}

/// Probes Stage 5.2 debugging tools using explicit [`ToolchainProbe`], [`EnvSnapshot`], and
/// [`DebugEnvConfig`] without touching ambient process globals.
#[must_use]
pub fn probe_debug_tools(
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    debug_env: &DebugEnvConfig,
) -> DebugToolchainProbe {
    let search_dirs = collect_debug_search_dirs(env);
    let lldb_bin = resolve_tool_path(
        debug_env.lldb.as_deref(),
        probe.swift_bin.as_deref(),
        "lldb",
        &search_dirs,
    );
    let llvm_symbolizer_bin = resolve_tool_path(
        debug_env.llvm_symbolizer.as_deref(),
        probe.swift_bin.as_deref(),
        "llvm-symbolizer",
        &search_dirs,
    );
    let private_python = resolve_private_python(env, debug_env);
    let tailnet_pairing_dir = debug_env
        .tailnet_pairing_dir
        .clone()
        .or_else(|| {
            env.xdg_data_home
                .as_ref()
                .map(|d| d.join("pymobiledevice3"))
        })
        .or_else(|| {
            env.home
                .as_ref()
                .map(|h| h.join(".local/share/pymobiledevice3"))
        });
    let no_xcode_stubs_dir = debug_env
        .no_xcode_stubs_dir
        .clone()
        .or_else(|| {
            env.xdg_data_home
                .as_ref()
                .map(|d| d.join("xdev/no-xcode/tbd"))
        })
        .or_else(|| {
            env.home
                .as_ref()
                .map(|h| h.join(".local/share/xdev/no-xcode/tbd"))
        });

    DebugToolchainProbe {
        lldb_bin,
        llvm_symbolizer_bin,
        private_python,
        simctl_bin: probe.simctl_bin.clone(),
        tailnet_pairing_dir,
        no_xcode_stubs_dir,
    }
}

fn collect_debug_search_dirs(env: &EnvSnapshot) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = env
        .path
        .split(':')
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect();
    if let Some(home) = &env.home {
        dirs.push(home.join(".local/bin"));
    }
    dirs
}

fn resolve_tool_path(
    explicit: Option<&Path>,
    swift_bin: Option<&Path>,
    tool_name: &str,
    search_dirs: &[PathBuf],
) -> Option<PathBuf> {
    if let Some(path) = explicit
        && path.is_file()
    {
        return Some(path.to_path_buf());
    }
    if let Some(swift) = swift_bin {
        let sibling = swift.with_file_name(tool_name);
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    for dir in search_dirs {
        let candidate = dir.join(tool_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn resolve_private_python(
    env: &EnvSnapshot,
    debug_env: &DebugEnvConfig,
) -> Option<PrivatePythonRuntime> {
    if let Some(explicit) = &debug_env.private_python_home
        && explicit.is_dir()
    {
        return inspect_private_python_dir(explicit).ok();
    }
    let mut candidates = Vec::new();
    if let Some(data) = &env.xtoolbox_data_dir {
        candidates.push(data.join("python-lldb"));
    }
    if let Some(tb) = &env.xtoolbox_home {
        candidates.push(tb.join("data/python-lldb"));
    }
    if let Some(xdg) = &env.xdg_data_home {
        candidates.push(xdg.join("xdev/python-lldb"));
    }
    if let Some(home) = &env.home {
        candidates.push(home.join(".local/share/xdev/python-lldb"));
    }
    for candidate in candidates {
        if candidate.is_dir()
            && let Ok(rt) = inspect_private_python_dir(&candidate)
        {
            return Some(rt);
        }
    }
    None
}

fn inspect_private_python_dir(home: &Path) -> Result<PrivatePythonRuntime, XdevError> {
    if !home.is_dir() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("private Python home missing: {}", home.display()),
        ));
    }
    let lib_dir = home.join("lib");
    let mut soname = None;
    let mut version = None;
    if lib_dir.is_dir()
        && let Ok(entries) = fs::read_dir(&lib_dir)
    {
        for entry in entries.take(256).flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("libpython3.")
                && (name.contains(".so")
                    || Path::new(&name)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("dylib")))
            {
                version = extract_python_minor(&name);
                soname = Some(name);
                break;
            }
        }
    }
    PrivatePythonRuntime::new(home.to_path_buf(), soname, version)
}

fn extract_python_minor(soname: &str) -> Option<String> {
    let after = soname.strip_prefix("libpython")?;
    let mut parts = after.split('.');
    let major = parts.next()?;
    let minor = parts.next()?;
    if major.chars().all(|c| c.is_ascii_digit()) && minor.chars().all(|c| c.is_ascii_digit()) {
        Some(format!("{major}.{minor}"))
    } else {
        None
    }
}

/// Validates containment of `target` inside `build_dir` without creating `build_dir` when
/// `dry_run` is active.
fn validate_path_in_build_root(
    build_dir: &Path,
    target: &Path,
    dry_run: bool,
) -> Result<PathBuf, XdevError> {
    if !dry_run || build_dir.exists() {
        let root = SafeOutputRoot::open_or_create(build_dir)?;
        return root.assert_contained(target);
    }
    let candidate = if target.is_absolute() {
        target.to_path_buf()
    } else {
        build_dir.join(target)
    };
    if candidate
        .components()
        .any(|comp| matches!(comp, Component::ParentDir))
    {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!(
                "refusing parent-traversal path outside build root: {}",
                target.display()
            ),
        ));
    }
    if target.is_absolute() && !candidate.starts_with(build_dir) {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("refusing path outside build root: {}", target.display()),
        ));
    }
    Ok(candidate)
}

/// Plans or executes a managed `LLDB` attach session using isolated private `libpython` and a
/// generated init script stored strictly inside [`SafeOutputRoot`].
///
/// # Errors
///
/// Returns [`XdevError`] when target/Tailnet/pairing validation fails, path containment fails,
/// `lldb` is missing (for non-dry-run), or `lldb` exits non-zero.
pub fn run_lldb_attach(
    opts: &DebugLldbOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    debug_env: &DebugEnvConfig,
) -> Result<LldbAttachReport, XdevError> {
    let debug_probe = probe_debug_tools(probe, env, debug_env);
    let build_dir = opts
        .build_dir
        .clone()
        .unwrap_or_else(|| resolve_build_root(&opts.project_dir, env));
    let plan = plan_lldb(opts, &debug_probe, probe.host, &build_dir)?;
    if opts.dry_run {
        return Ok(LldbAttachReport {
            result: None,
            executed: false,
            plan,
            exit_code: None,
            output_lines: Vec::new(),
        });
    }

    if let Some(command) = plan
        .simctl_debugserver
        .as_ref()
        .and_then(|p| p.selected_argv())
    {
        let backend = debug_backend(debug_probe.simctl_bin, env)?;
        if let Some(out) = &opts.script_out {
            let root = SafeOutputRoot::open_or_create(&build_dir)?;
            let path = root.assert_contained(out)?;
            if let Some(parent) = path.parent().filter(|p| *p != root.path()) {
                root.open_subdir(parent)?;
            }
        }
        let (result, output_lines) = run_debug_json(&backend, command)?;
        return Ok(LldbAttachReport {
            result: Some(result),
            executed: true,
            plan,
            exit_code: Some(0),
            output_lines,
        });
    }
    let real_lldb = opts.lldb.clone().or(debug_probe.lldb_bin).ok_or_else(|| {
        XdevError::new(
            ErrorCode::ProjectNotFound,
            "lldb executable not found via XDEV_LLDB, Swift toolchain, or PATH",
        )
        .with_hint("install Swift/LLDB or set XDEV_LLDB=/path/to/lldb")
    })?;
    let root = SafeOutputRoot::open_or_create(&build_dir)?;
    let script_body = render_lldb_init_script(&plan.init_commands);
    let written_script = write_lldb_init_script(&root, Path::new(LLDB_INIT_PATH), &script_body)?;
    execute_lldb_process(&real_lldb, plan, written_script)
}

const LLDB_INIT_PATH: &str = "debug/lldb-init.lldb";

fn plan_lldb(
    opts: &DebugLldbOptions,
    debug_probe: &DebugToolchainProbe,
    host: HostPlatform,
    build_dir: &Path,
) -> Result<LldbSessionPlan, XdevError> {
    opts.validate_debugserver_options()?;
    if host != HostPlatform::Linux && opts.action != LldbAction::Attach {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "simctl debugserver actions require Linux; use --action attach with a local LLDB stub",
        ));
    }
    let private_python = match &opts.python_home {
        Some(explicit) => Some(inspect_private_python_dir(explicit)?),
        None => debug_probe.private_python.clone(),
    };
    let target = build_lldb_target(opts, build_dir, debug_probe)?;
    let script_opts = LldbScriptOptions {
        sysroot: opts.sysroot.clone(),
        sdk_path: opts.sdk_path.clone(),
        pid: opts.pid,
        memory_module_load_level: xdev_core::debug::DEFAULT_LLDB_MEMORY_LOAD_LEVEL.to_owned(),
        extra_commands: opts.extra_commands.clone(),
        batch_mode: opts.batch_mode,
    };

    let script_path = validate_path_in_build_root(build_dir, Path::new(LLDB_INIT_PATH), true)?;
    let lldb_bin = opts
        .lldb
        .clone()
        .or_else(|| debug_probe.lldb_bin.clone())
        .unwrap_or_else(|| PathBuf::from("lldb"));
    let mut plan = build_lldb_session_plan(
        lldb_bin,
        target,
        &script_opts,
        private_python,
        None,
        script_path,
    )?;

    if let Some(arch) = opts.arch {
        plan.init_commands
            .insert(0, format!("settings set target.default-arch {arch}"));
    }
    if host == HostPlatform::Linux && opts.target_kind == DebugTargetKind::Simulator {
        let output = opts
            .script_out
            .as_deref()
            .map(|path| debugserver_output_path(build_dir, path))
            .transpose()?;
        plan.simctl_debugserver = Some(build_debugserver_plan(opts, output.as_deref())?);
    }
    Ok(plan)
}

fn debugserver_output_path(build_dir: &Path, path: &Path) -> Result<PathBuf, XdevError> {
    use std::os::unix::fs::MetadataExt as _;

    let dest = validate_path_in_build_root(build_dir, path, true)?;
    // The simulator writes directly to --out. Do not let it truncate an input
    // through a hard link, or create a script inside a dependency directory.
    if dest
        .components()
        .any(|part| part.as_os_str() == "node_modules")
        || fs::symlink_metadata(&dest).is_ok_and(|m| !m.is_file() || m.nlink() != 1)
    {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "unsafe debugserver script destination",
        ));
    }
    Ok(dest)
}

fn build_lldb_target(
    opts: &DebugLldbOptions,
    build_dir: &Path,
    debug_probe: &DebugToolchainProbe,
) -> Result<LldbAttachTarget, XdevError> {
    let default_exe = opts
        .local_executable
        .clone()
        .unwrap_or_else(|| build_dir.join("App.app/App"));
    match opts.target_kind {
        DebugTargetKind::Usb => Ok(LldbAttachTarget::UsbPhysical {
            udid: opts.device.clone(),
            bundle_id: opts.bundle_id.clone().unwrap_or_default(),
            local_executable: default_exe,
            remote_executable: opts.remote_executable.clone(),
            forward_port: opts.port,
        }),
        DebugTargetKind::Tailnet => {
            let ios_ver = opts.ios_version.as_deref().unwrap_or("");
            let _ = validate_tailnet_ios_version(ios_ver)?;
            if let Some(rec_path) = &opts.pairing_record {
                let _ = validate_pairing_record_file(rec_path)?;
            } else if let Some(pairing_dir) = &debug_probe.tailnet_pairing_dir
                && pairing_dir.is_dir()
                && let Ok(resolved) =
                    resolve_pairing_record_path(None, opts.device.as_deref(), pairing_dir)
            {
                let _ = validate_pairing_record_file(&resolved)?;
            }
            Ok(LldbAttachTarget::TailnetWireless {
                tailnet_host: opts.tailnet_host.clone().unwrap_or_default(),
                udid: opts.device.clone(),
                ios_version: ios_ver.to_owned(),
                rsd_host: None,
                rsd_port: None,
                bundle_id: opts.bundle_id.clone().unwrap_or_default(),
                local_executable: default_exe,
                remote_executable: opts.remote_executable.clone(),
                forward_port: opts.port,
            })
        }
        DebugTargetKind::Simulator => Ok(LldbAttachTarget::SimulatorGdbStub {
            device_udid: opts.device.clone().unwrap_or_default(),
            bundle_id: opts.bundle_id.clone(),
            gdb_host: opts.gdb_host.clone(),
            gdb_port: opts.port,
            local_executable: opts.local_executable.clone(),
        }),
    }
}

fn execute_lldb_process(
    lldb_bin: &Path,
    mut plan: LldbSessionPlan,
    written_script: PathBuf,
) -> Result<LldbAttachReport, XdevError> {
    plan.lldb_bin = lldb_bin.to_path_buf();
    plan.init_script_path = written_script;
    let mut cmd = Command::new(lldb_bin);
    cmd.env_remove("XDEV_REMOTE_CACHE_TOKEN")
        .args(&plan.lldb_args)
        .stdin(Stdio::null());
    for (key, val) in &plan.isolated_env {
        cmd.env(key, val);
    }
    let output = cmd.output().map_err(|err| {
        XdevError::new(
            ErrorCode::IoError,
            format!("failed running {}: {err}", lldb_bin.display()),
        )
    })?;

    let mut lines = collect_redacted_lines(&output.stdout);
    lines.extend(collect_redacted_lines(&output.stderr));
    lines.truncate(MAX_CAPTURED_OUTPUT_LINES);

    if !output.status.success() {
        let stderr_clean = redact_sensitive_text(&String::from_utf8_lossy(&output.stderr));
        return Err(XdevError::new(
            ErrorCode::IoError,
            format!(
                "lldb exited with {}: {}",
                output.status,
                stderr_clean.trim()
            ),
        ));
    }

    Ok(LldbAttachReport {
        result: None,
        executed: true,
        plan,
        exit_code: output.status.code(),
        output_lines: lines,
    })
}

fn collect_redacted_lines(bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    let sanitized = redact_sensitive_text(&text);
    sanitized
        .lines()
        .take(MAX_CAPTURED_OUTPUT_LINES)
        .map(str::to_owned)
        .collect()
}

/// Validates iOS `>= 27`, `RemotePairing` host/port, and `0600` pairing record permissions
/// (never leaking secret material), then optionally installs/launches over `Tailnet`.
///
/// # Errors
///
/// Returns [`XdevError`] if iOS `< 27`, pairing record is missing or insecure (`!= 0600`),
/// or deployment command fails.
pub fn deploy_over_tailnet(
    opts: &DebugTailnetOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    debug_env: &DebugEnvConfig,
) -> Result<TailnetDeployReport, XdevError> {
    let _ = validate_tailnet_ios_version(&opts.ios_version)?;
    let tailnet_host = validate_tailnet_host(&opts.tailnet_host)?;
    let port = validate_remote_pairing_port(opts.port)?;
    let debug_probe = probe_debug_tools(probe, env, debug_env);
    let pairing_path = if let Some(explicit) = &opts.pairing_record {
        explicit.clone()
    } else {
        let dir = debug_probe.tailnet_pairing_dir.ok_or_else(|| {
            XdevError::new(
                ErrorCode::ProjectNotFound,
                "Tailnet pairing directory could not be resolved",
            )
            .with_hint("pass --pairing-record <path> or set XDEV_TAILNET_PAIRING_DIR")
        })?;
        resolve_pairing_record_path(None, opts.udid.as_deref(), &dir)?
    };
    let mode_octal = validate_pairing_record_file(&pairing_path)?;

    let device = TailnetDeviceRecord {
        udid: opts.udid.clone(),
        tailnet_host,
        ios_version: opts.ios_version.clone(),
        remote_pairing_port: port,
        transport: DeviceTransport::TailnetWireless,
        pairing_record_path: pairing_path,
        pairing_record_mode_octal: mode_octal,
        pairing_credentials: RedactedSecret,
    };

    if opts.dry_run {
        return Ok(TailnetDeployReport {
            executed: false,
            device,
            artifact: opts.artifact.clone(),
            bundle_id: opts.bundle_id.clone(),
            xtool_bin: probe.xtool_bin.clone(),
        });
    }

    execute_tailnet_deploy(opts, probe, device)
}

fn execute_tailnet_deploy(
    opts: &DebugTailnetOptions,
    probe: &ToolchainProbe,
    device: TailnetDeviceRecord,
) -> Result<TailnetDeployReport, XdevError> {
    if let Some(artifact) = &opts.artifact {
        if !artifact.exists() {
            return Err(XdevError::new(
                ErrorCode::ProjectNotFound,
                format!("Tailnet artifact missing: {}", artifact.display()),
            ));
        }
        let xtool_bin = probe.xtool_bin.as_deref().ok_or_else(|| {
            XdevError::new(
                ErrorCode::ProjectNotFound,
                "xtool not found for Tailnet install",
            )
            .with_hint("install xtool >= 1.24.0")
        })?;
        let mut args = vec!["install".to_owned()];
        if let Some(udid) = &opts.udid {
            args.push("--udid".to_owned());
            args.push(udid.clone());
        }
        args.push(artifact.to_string_lossy().into_owned());
        run_redacted_checked(xtool_bin, &args)?;
    }

    if let Some(bundle_id) = &opts.bundle_id {
        let xtool_bin = probe.xtool_bin.as_deref().ok_or_else(|| {
            XdevError::new(
                ErrorCode::ProjectNotFound,
                "xtool not found for Tailnet launch",
            )
        })?;
        let mut args = vec!["launch".to_owned()];
        if let Some(udid) = &opts.udid {
            args.push("--udid".to_owned());
            args.push(udid.clone());
        }
        args.push(bundle_id.clone());
        run_redacted_checked(xtool_bin, &args)?;
    }

    Ok(TailnetDeployReport {
        executed: true,
        device,
        artifact: opts.artifact.clone(),
        bundle_id: opts.bundle_id.clone(),
        xtool_bin: probe.xtool_bin.clone(),
    })
}

fn run_redacted_checked(bin: &Path, args: &[String]) -> Result<(), XdevError> {
    let out = Command::new(bin)
        .args(args)
        .env_remove("XDEV_REMOTE_CACHE_TOKEN")
        .stdin(Stdio::null())
        .output()
        .map_err(|err| {
            XdevError::new(
                ErrorCode::IoError,
                format!("failed running {}: {err}", bin.display()),
            )
        })?;
    if !out.status.success() {
        return Err(XdevError::new(
            ErrorCode::IoError,
            format!("{} failed with {}", bin.display(), out.status),
        ));
    }
    Ok(())
}

fn resolve_pairing_record_path(
    explicit: Option<&Path>,
    udid: Option<&str>,
    pairing_dir: &Path,
) -> Result<PathBuf, XdevError> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    if let Some(id) = udid {
        if id.contains(['/', '\\']) {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                "invalid pairing record identifier",
            ));
        }
        let candidate = pairing_dir.join(format!("remote_{id}.plist"));
        return Ok(candidate);
    }
    let entries = fs::read_dir(pairing_dir).map_err(|err| XdevError::io(pairing_dir, &err))?;
    let mut matches = Vec::new();
    for entry in entries.take(256).flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("remote_")
            && Path::new(&name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("plist"))
        {
            matches.push(entry.path());
        }
    }
    matches.sort();
    match matches.as_slice() {
        [single] => Ok(single.clone()),
        [] => Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!(
                "no remote_*.plist pairing record found in {}",
                pairing_dir.display()
            ),
        )
        .with_hint("connect by USB and run `xdev device pair remote --pairing-dir ~/.xdev-pairing` then pass --pairing-record <file>")),
        _ => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!(
                "multiple RemotePairing records found in {}; pass --udid",
                pairing_dir.display()
            ),
        )),
    }
}

fn validate_pairing_record_file(path: &Path) -> Result<Option<String>, XdevError> {
    let meta = fs::symlink_metadata(path).map_err(|err| XdevError::io(path, &err))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!(
                "pairing record must be a regular non-symlink file: {}",
                path.display()
            ),
        ));
    }
    if meta.len() == 0 || meta.len() > PAIRING_RECORD_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "pairing record size out of bounds (1..={PAIRING_RECORD_BYTES_MAX} bytes) at {}",
                path.display()
            ),
        ));
    }

    #[cfg(unix)]
    let mode_str = {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = meta.permissions().mode() & 0o777;
        if mode != 0o600 {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "insecure permissions {mode:04o} on pairing record {} (expected 0600; contents [REDACTED])",
                    path.display()
                ),
            )
            .with_hint(format!("run `chmod 600 {}` before wireless Tailnet deployment", path.display())));
        }
        Some(format!("{mode:04o}"))
    };
    #[cfg(not(unix))]
    let mode_str = None;

    // Verify plist syntax without ever storing or reporting key/certificate contents.
    let file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
    let reader = file.take(PAIRING_RECORD_BYTES_MAX);
    plist::Value::from_reader(reader).map_err(|_| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "malformed pairing record plist at {} (contents [REDACTED])",
                path.display()
            ),
        )
    })?;
    Ok(mode_str)
}

/// Parses an `.ips` or `.crash` file and symbolicates unresolved frames via UUID-matched local
/// binaries + `llvm-symbolizer` (with pure-Rust `LC_SYMTAB` fallback).
///
/// # Errors
///
/// Returns [`XdevError`] when reading/parsing the crash report or `MachO` inputs fails, or when
/// `llvm-symbolizer` errors on a non-dry-run invocation.
pub fn symbolicate_ips_file(
    opts: &DebugSymbolicateOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    debug_env: &DebugEnvConfig,
) -> Result<SymbolicationReport, XdevError> {
    let raw = read_bounded_utf8(&opts.report_path, IPS_BYTES_MAX, "crash report")?;
    let report = parse_crash_report(&raw)?;
    let debug_probe = probe_debug_tools(probe, env, debug_env);
    let symbolizer_bin = opts
        .llvm_symbolizer
        .clone()
        .or(debug_probe.llvm_symbolizer_bin);

    let mut warnings = Vec::new();
    let binary_map = collect_uuid_binary_map(&opts.binaries, &mut warnings)?;
    let matched_binary_uuids = binary_map
        .iter()
        .map(|(uuid, info)| (uuid.clone(), info.path.clone()))
        .collect();

    let symbolizer_cache = if !opts.dry_run
        && let Some(sym_bin) = symbolizer_bin.as_deref()
    {
        query_llvm_symbolizer_for_report(&report, &binary_map, sym_bin)?
    } else {
        BTreeMap::new()
    };

    let faulting_frames = symbolicate_frame_list(
        &report.faulting_frames,
        &report.used_images,
        &binary_map,
        &symbolizer_cache,
    );
    let last_exception_frames = symbolicate_frame_list(
        &report.last_exception_frames,
        &report.used_images,
        &binary_map,
        &symbolizer_cache,
    );

    Ok(SymbolicationReport {
        format: report.format,
        app_name: report.app_name,
        app_version: report.app_version,
        bundle_id: report.bundle_id,
        os_version: report.os_version,
        incident_id: report.incident_id,
        exception_summary: report.exception_summary,
        termination_summary: report.termination_summary,
        faulting_thread_index: report.faulting_thread_index,
        faulting_frames,
        last_exception_frames,
        matched_binary_uuids,
        warnings,
    })
}

fn read_bounded_utf8(path: &Path, max_bytes: usize, label: &str) -> Result<String, XdevError> {
    let file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
    let cap_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    let mut buf = Vec::new();
    file.take(cap_u64.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|err| XdevError::io(path, &err))?;
    if buf.len() > max_bytes {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("{label} at {} exceeds {max_bytes} byte cap", path.display()),
        ));
    }
    String::from_utf8(buf).map_err(|_| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("{label} at {} is not valid UTF-8", path.display()),
        )
    })
}

fn collect_uuid_binary_map(
    inputs: &[PathBuf],
    warnings: &mut Vec<String>,
) -> Result<BTreeMap<String, MachoSymbolBinaryInfo>, XdevError> {
    let mut map = BTreeMap::new();
    for path in inputs {
        let resolved = resolve_binary_or_dsym_path(path)?;
        let slices = read_macho_symbol_slices(&resolved)?;
        if slices.is_empty() {
            warnings.push(format!(
                "{}: no arm64 Mach-O slice with LC_UUID found",
                resolved.display()
            ));
            continue;
        }
        for info in slices {
            if map.contains_key(&info.uuid) {
                warnings.push(format!(
                    "{}: LC_UUID {} already matched; keeping first binary",
                    resolved.display(),
                    info.uuid
                ));
            } else {
                map.insert(info.uuid.clone(), info);
            }
        }
    }
    Ok(map)
}

fn resolve_binary_or_dsym_path(path: &Path) -> Result<PathBuf, XdevError> {
    if path.is_file() {
        return Ok(path.to_path_buf());
    }
    if path.is_dir() && path.extension().and_then(|e| e.to_str()) == Some("dSYM") {
        let dwarf_dir = path.join("Contents/Resources/DWARF");
        if dwarf_dir.is_dir()
            && let Ok(entries) = fs::read_dir(&dwarf_dir)
        {
            for entry in entries.take(32).flatten() {
                if entry.path().is_file() {
                    return Ok(entry.path());
                }
            }
        }
    }
    Err(XdevError::new(
        ErrorCode::ProjectNotFound,
        format!("local symbol binary missing: {}", path.display()),
    ))
}

#[derive(Debug, Clone)]
struct LlvmSymbolizerHit {
    symbol: String,
    file: Option<String>,
    line: Option<u32>,
}

fn query_llvm_symbolizer_for_report(
    report: &IpsCrashReport,
    binary_map: &BTreeMap<String, MachoSymbolBinaryInfo>,
    sym_bin: &Path,
) -> Result<BTreeMap<(PathBuf, u64), LlvmSymbolizerHit>, XdevError> {
    let mut per_binary: BTreeMap<PathBuf, BTreeSet<u64>> = BTreeMap::new();
    for frame in report
        .faulting_frames
        .iter()
        .chain(report.last_exception_frames.iter())
    {
        if frame.device_symbol.is_some() {
            continue;
        }
        if let Some((bin, unslid)) =
            match_frame_binary_and_unslid(frame, &report.used_images, binary_map)
        {
            per_binary
                .entry(bin.path.clone())
                .or_default()
                .insert(unslid);
        }
    }

    let mut hits = BTreeMap::new();
    for (bin_path, addrs) in per_binary {
        let addr_vec: Vec<u64> = addrs.into_iter().collect();
        for chunk in addr_vec.chunks(SYMBOLIZER_BATCH_MAX) {
            run_llvm_symbolizer_batch(sym_bin, &bin_path, chunk, &mut hits)?;
        }
    }
    Ok(hits)
}

fn match_frame_binary_and_unslid<'a>(
    frame: &xdev_core::debug::CrashFrameEntry,
    used_images: &[xdev_core::debug::CrashImageEntry],
    binary_map: &'a BTreeMap<String, MachoSymbolBinaryInfo>,
) -> Option<(&'a MachoSymbolBinaryInfo, u64)> {
    let img = frame.image_index.and_then(|idx| used_images.get(idx))?;
    let uuid = img.uuid.as_deref()?;
    let bin = binary_map.get(uuid)?;
    let offset = match frame.image_offset {
        Some(off) => off,
        None => compute_image_offset(frame.runtime_address?, img.load_address).ok()?,
    };
    let unslid = compute_unslid_address(bin.text_vm_addr, offset).ok()?;
    Some((bin, unslid))
}

fn run_llvm_symbolizer_batch(
    sym_bin: &Path,
    bin_path: &Path,
    addrs: &[u64],
    hits: &mut BTreeMap<(PathBuf, u64), LlvmSymbolizerHit>,
) -> Result<(), XdevError> {
    let mut args = vec![
        "--obj".to_owned(),
        bin_path.to_string_lossy().into_owned(),
        "--functions".to_owned(),
        "--no-inlines".to_owned(),
    ];
    for addr in addrs {
        args.push(format!("{addr:#x}"));
    }
    let out = Command::new(sym_bin)
        .args(&args)
        .env_remove("XDEV_REMOTE_CACHE_TOKEN")
        .stdin(Stdio::null())
        .output()
        .map_err(|err| {
            XdevError::new(
                ErrorCode::IoError,
                format!("failed running {}: {err}", sym_bin.display()),
            )
        })?;
    if !out.status.success() {
        return Err(XdevError::new(
            ErrorCode::IoError,
            format!(
                "{} failed: {}",
                sym_bin.display(),
                redact_sensitive_text(&String::from_utf8_lossy(&out.stderr)).trim()
            ),
        ));
    }

    parse_llvm_symbolizer_stdout(&String::from_utf8_lossy(&out.stdout), bin_path, addrs, hits);
    Ok(())
}

fn parse_llvm_symbolizer_stdout(
    stdout: &str,
    bin_path: &Path,
    addrs: &[u64],
    hits: &mut BTreeMap<(PathBuf, u64), LlvmSymbolizerHit>,
) {
    let blocks: Vec<&str> = stdout
        .split("\n\n")
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .collect();
    for (idx, addr) in addrs.iter().enumerate() {
        let Some(block) = blocks.get(idx) else {
            break;
        };
        let mut lines = block.lines();
        let sym = lines.next().map_or("??", str::trim);
        if sym == "??" || sym.is_empty() {
            continue;
        }
        let loc_line = lines.next().map_or("", str::trim);
        let (file, line) = parse_symbolizer_location(loc_line);
        hits.insert(
            (bin_path.to_path_buf(), *addr),
            LlvmSymbolizerHit {
                symbol: sym.to_owned(),
                file,
                line,
            },
        );
    }
}

fn parse_symbolizer_location(raw: &str) -> (Option<String>, Option<u32>) {
    if raw.is_empty() || raw.starts_with("??") {
        return (None, None);
    }
    let parts: Vec<&str> = raw.rsplitn(3, ':').collect();
    match parts.as_slice() {
        [col_or_line, maybe_line, file] => {
            if let Ok(line) = maybe_line.parse::<u32>()
                && col_or_line.parse::<u32>().is_ok()
            {
                (Some((*file).to_owned()), Some(line))
            } else if let Ok(line) = col_or_line.parse::<u32>() {
                (Some(format!("{file}:{maybe_line}")), Some(line))
            } else {
                (Some(raw.to_owned()), None)
            }
        }
        [line_str, file] => {
            if let Ok(line) = line_str.parse::<u32>() {
                (Some((*file).to_owned()), Some(line))
            } else {
                (Some(raw.to_owned()), None)
            }
        }
        _ => (Some(raw.to_owned()), None),
    }
}

fn symbolicate_frame_list(
    frames: &[xdev_core::debug::CrashFrameEntry],
    used_images: &[xdev_core::debug::CrashImageEntry],
    binary_map: &BTreeMap<String, MachoSymbolBinaryInfo>,
    sym_cache: &BTreeMap<(PathBuf, u64), LlvmSymbolizerHit>,
) -> Vec<SymbolicatedFrame> {
    let mut out = Vec::with_capacity(frames.len());
    for frame in frames {
        out.push(symbolicate_single_frame(
            frame,
            used_images,
            binary_map,
            sym_cache,
        ));
    }
    out
}

fn symbolicate_single_frame(
    frame: &xdev_core::debug::CrashFrameEntry,
    used_images: &[xdev_core::debug::CrashImageEntry],
    binary_map: &BTreeMap<String, MachoSymbolBinaryInfo>,
    sym_cache: &BTreeMap<(PathBuf, u64), LlvmSymbolizerHit>,
) -> SymbolicatedFrame {
    let img = frame.image_index.and_then(|idx| used_images.get(idx));
    let image_uuid = img.and_then(|i| i.uuid.clone());
    let matched = match_frame_binary_and_unslid(frame, used_images, binary_map);
    let unslid_address = matched.map(|(_, addr)| addr);

    if let Some(sym) = &frame.device_symbol {
        return make_sym_frame(
            frame,
            image_uuid,
            unslid_address,
            Some(sym.clone()),
            frame.device_symbol_offset,
            (frame.source_file.clone(), frame.source_line),
            SymbolResolutionSource::DeviceReport,
        );
    }
    if let Some((bin, unslid)) = matched {
        if let Some(hit) = sym_cache.get(&(bin.path.clone(), unslid)) {
            return make_sym_frame(
                frame,
                image_uuid,
                Some(unslid),
                Some(hit.symbol.clone()),
                None,
                (hit.file.clone(), hit.line),
                SymbolResolutionSource::LlvmSymbolizer,
            );
        }
        let img_offset = frame
            .image_offset
            .unwrap_or_else(|| unslid.saturating_sub(bin.text_vm_addr));
        if let Some((sym, delta)) = resolve_frame_from_symtab(&bin.symbols, img_offset) {
            return make_sym_frame(
                frame,
                image_uuid,
                Some(unslid),
                Some(sym),
                Some(delta),
                (None, None),
                SymbolResolutionSource::LocalSymtab,
            );
        }
    }
    make_sym_frame(
        frame,
        image_uuid,
        unslid_address,
        None,
        None,
        (frame.source_file.clone(), frame.source_line),
        SymbolResolutionSource::Unsymbolicated,
    )
}

fn make_sym_frame(
    frame: &xdev_core::debug::CrashFrameEntry,
    image_uuid: Option<String>,
    unslid_address: Option<u64>,
    symbol: Option<String>,
    symbol_offset: Option<u64>,
    loc: (Option<String>, Option<u32>),
    source: SymbolResolutionSource,
) -> SymbolicatedFrame {
    SymbolicatedFrame {
        frame_index: frame.frame_index,
        image_name: frame.image_name.clone(),
        image_uuid,
        image_offset: frame.image_offset,
        runtime_address: frame.runtime_address,
        unslid_address,
        symbol,
        symbol_offset,
        file: loc.0,
        line: loc.1,
        source,
    }
}

/// Plans or launches the `xsim` Stage I `WebKit` Remote Web Inspector loopback hook via `simctl`.
///
/// # Errors
///
/// Returns [`XdevError`] when parameters are invalid or `simctl` fails on non-dry-run.
pub fn run_web_inspector_hook(
    opts: &DebugInspectorOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    debug_env: &DebugEnvConfig,
) -> Result<WebInspectorReport, XdevError> {
    let plan = build_web_inspector_plan(opts, probe.host)?;
    let simctl_bin = probe_debug_tools(probe, env, debug_env).simctl_bin;
    if opts.dry_run {
        return Ok(WebInspectorReport {
            result: None,
            executed: false,
            plan,
            simctl_bin: simctl_bin.filter(|_| probe.host == HostPlatform::Linux),
            hook_output: Vec::new(),
        });
    }
    if let Some(guidance) = plan.guidance {
        return Err(XdevError::new(ErrorCode::InvalidArgument, guidance));
    }
    let backend = debug_backend(simctl_bin, env)?;
    let (result, hook_output) = run_debug_json(&backend, &plan.simctl_argv)?;
    Ok(WebInspectorReport {
        result: Some(result),
        executed: true,
        plan,
        simctl_bin: Some(backend.program),
        hook_output,
    })
}

fn debug_backend(bin: Option<PathBuf>, env: &EnvSnapshot) -> Result<SimctlBackend, XdevError> {
    let mut config = env.clone();
    if config.xtoolbox_simctl.is_none() {
        config.xtoolbox_simctl = bin;
    }
    let mut backend = SimctlBackend::discover(HostPlatform::Linux, &config)?;
    if backend.driver == SimctlDriverFlavor::Xcrun {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "xcrun simctl does not support Linux simulator debugging commands",
        ));
    }
    backend
        .env_overrides
        .insert("XDEV_REMOTE_CACHE_TOKEN".to_owned(), String::new());
    Ok(backend)
}

fn run_debug_json(
    backend: &SimctlBackend,
    argv: &[String],
) -> Result<(Value, Vec<String>), XdevError> {
    let arguments: Vec<_> = argv.iter().map(String::as_str).collect();
    let stdout = backend.rpc_command(&arguments)?;
    let mut result: Value = serde_json::from_str(&stdout).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid simctl debug JSON: {err}"),
        )
    })?;
    // simctl returns the JSON-RPC result itself, including arrays and scalar values.
    redact_debug_result(&mut result);
    let lines = collect_redacted_lines(result.to_string().as_bytes());
    Ok((result, lines))
}

fn redact_debug_result(result: &mut Value) {
    let mut pending = vec![result];
    while let Some(value) = pending.pop() {
        match value {
            Value::Object(fields) => {
                for (key, item) in fields {
                    if redact_output(key).contains(REDACTED_PLACEHOLDER) {
                        *item = Value::from(REDACTED_PLACEHOLDER);
                    } else {
                        pending.push(item);
                    }
                }
            }
            Value::Array(items) => pending.extend(items),
            Value::String(text) => {
                let clean = redact_output(text);
                if clean.contains(REDACTED_PLACEHOLDER) {
                    *text = clean;
                }
            }
            _ => {}
        }
    }
}

fn run_simctl_hook_captured(simctl: &Path, argv: &[String]) -> Result<Vec<String>, XdevError> {
    let out = Command::new(simctl)
        .args(argv)
        .env_remove("XDEV_REMOTE_CACHE_TOKEN")
        .stdin(Stdio::null())
        .output()
        .map_err(|err| {
            XdevError::new(
                ErrorCode::IoError,
                format!("failed running {}: {err}", simctl.display()),
            )
        })?;
    if !out.status.success() {
        let stderr_clean = redact_sensitive_text(&String::from_utf8_lossy(&out.stderr));
        return Err(XdevError::new(
            ErrorCode::IoError,
            format!(
                "{} exited with {}: {}",
                simctl.display(),
                out.status,
                stderr_clean.trim()
            ),
        ));
    }
    let mut lines = collect_redacted_lines(&out.stdout);
    lines.truncate(MAX_CAPTURED_OUTPUT_LINES);
    Ok(lines)
}

/// Plans or executes the `xsim` Stage I CPU profiler hook (`perf_event_open`) and renders a
/// bounded pure-Rust `SVG` `FlameGraph` strictly inside [`SafeOutputRoot`].
///
/// # Errors
///
/// Returns [`XdevError`] on path-containment violations, malformed folded stacks, or `simctl` failure.
pub fn run_cpu_profiler_hook(
    opts: &DebugProfileOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    debug_env: &DebugEnvConfig,
) -> Result<CpuProfileReport, XdevError> {
    let build_dir = opts
        .build_dir
        .clone()
        .unwrap_or_else(|| resolve_build_root(&opts.project_dir, env));
    let _ = validate_path_in_build_root(&build_dir, &opts.svg_out, opts.dry_run)?;
    let source = if opts.input_folded.is_some() {
        CpuProfileSource::FoldedStacksFile
    } else {
        CpuProfileSource::GuestPerfEventOpen
    };

    if opts.dry_run {
        return dry_run_profile_report(opts, &build_dir, source);
    }

    let root = SafeOutputRoot::open_or_create(&build_dir)?;
    let _ = root.open_subdir(Path::new("debug"))?;
    let plan = build_cpu_profile_plan(
        &root,
        opts.device_udid.as_deref(),
        opts.bundle_id.as_deref(),
        opts.sample_hz,
        opts.duration_secs,
        source,
        &opts.svg_out,
    )?;

    let folded_path = resolve_or_capture_folded(opts, &plan, probe, env, debug_env)?;
    let raw_folded = read_bounded_utf8(&folded_path, FOLDED_INPUT_BYTES_MAX, "folded stack")?;
    let samples = parse_folded_stacks(&raw_folded)?;
    let tree = aggregate_folded_stacks(&samples)?;
    let svg_cfg = FlamegraphConfig {
        title: opts.title.clone(),
        width_px: 1200,
        row_height_px: 18,
        max_depth: opts.max_depth.clamp(1, FLAMEGRAPH_MAX_DEPTH_CAP),
    };
    let svg = render_flamegraph_svg(&tree, &svg_cfg)?;
    let _ = root.write_if_changed(&plan.svg_output_path, svg.as_bytes())?;

    Ok(CpuProfileReport {
        executed: true,
        svg_written: true,
        plan,
        total_samples: Some(tree.total_samples),
        max_depth_seen: Some(tree.max_depth_seen),
        svg_bytes: Some(svg.len()),
    })
}

fn resolve_or_capture_folded(
    opts: &DebugProfileOptions,
    plan: &CpuProfilePlan,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    debug_env: &DebugEnvConfig,
) -> Result<PathBuf, XdevError> {
    if let Some(path) = &opts.input_folded {
        return Ok(path.clone());
    }
    let debug_probe = probe_debug_tools(probe, env, debug_env);
    let simctl = debug_probe.simctl_bin.ok_or_else(|| {
        XdevError::new(
            ErrorCode::ProjectNotFound,
            "simctl executable not found for guest perf_event_open profile",
        )
    })?;
    let _ = run_simctl_hook_captured(&simctl, &plan.simctl_argv)?;
    Ok(plan.folded_output_path.clone())
}

fn dry_run_profile_report(
    opts: &DebugProfileOptions,
    build_dir: &Path,
    source: CpuProfileSource,
) -> Result<CpuProfileReport, XdevError> {
    if build_dir.exists() {
        let preview_root = SafeOutputRoot::open_or_create(build_dir)?;
        let plan = build_cpu_profile_plan(
            &preview_root,
            opts.device_udid.as_deref(),
            opts.bundle_id.as_deref(),
            opts.sample_hz,
            opts.duration_secs,
            source,
            &opts.svg_out,
        )?;
        return Ok(CpuProfileReport {
            executed: false,
            svg_written: false,
            plan,
            total_samples: None,
            max_depth_seen: None,
            svg_bytes: None,
        });
    }
    let folded_output_path = build_dir.join("debug/profile.folded");
    let svg_output_path = if opts.svg_out.is_absolute() {
        opts.svg_out.clone()
    } else {
        build_dir.join(&opts.svg_out)
    };
    let mut simctl_argv = match (source, opts.device_udid.as_deref()) {
        (CpuProfileSource::GuestPerfEventOpen, Some(udid)) => vec![
            "spawn".to_owned(),
            udid.to_owned(),
            "perf-profile".to_owned(),
            "--hz".to_owned(),
            opts.sample_hz.to_string(),
            "--duration".to_owned(),
            opts.duration_secs.to_string(),
            "--out".to_owned(),
            folded_output_path.to_string_lossy().into_owned(),
        ],
        (CpuProfileSource::GuestPerfEventOpen, None) => {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                "device UDID is required for guest perf_event_open profiling",
            ));
        }
        (CpuProfileSource::FoldedStacksFile, _) => Vec::new(),
    };
    if !simctl_argv.is_empty()
        && let Some(bid) = &opts.bundle_id
    {
        simctl_argv.push("--bundle-id".to_owned());
        simctl_argv.push(bid.clone());
    }
    Ok(CpuProfileReport {
        executed: false,
        svg_written: false,
        plan: CpuProfilePlan {
            device_udid: opts.device_udid.clone(),
            bundle_id: opts.bundle_id.clone(),
            sample_hz: opts.sample_hz,
            duration_secs: opts.duration_secs,
            source,
            folded_output_path,
            svg_output_path,
            simctl_argv,
        },
        total_samples: None,
        max_depth_seen: None,
        svg_bytes: None,
    })
}

/// Validates zero-proxy network capture/mocking rules, serializes config inside
/// [`SafeOutputRoot`], and invokes `simctl` hook on non-dry-run.
///
/// # Errors
///
/// Returns [`XdevError`] when rules, capture paths, or `simctl` execution fail.
pub fn run_network_hook(
    opts: &DebugNetworkOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    debug_env: &DebugEnvConfig,
) -> Result<NetworkHookReport, XdevError> {
    let build_dir = opts
        .build_dir
        .clone()
        .unwrap_or_else(|| resolve_build_root(&opts.project_dir, env));
    let rules = load_combined_network_rules(opts)?;
    let capture_output_path = match &opts.capture_out {
        Some(path) => Some(validate_path_in_build_root(&build_dir, path, opts.dry_run)?),
        None => None,
    };
    let config_json_path = validate_path_in_build_root(
        &build_dir,
        Path::new("debug/network-hook.json"),
        opts.dry_run,
    )?;
    let config = NetworkCaptureConfig {
        device_udid: opts.device_udid.clone(),
        bundle_id: opts.bundle_id.clone(),
        listen_host: "127.0.0.1".to_owned(),
        capture_output_path,
        max_capture_bytes: opts.max_capture_bytes,
        redact_auth_headers: opts.redact_auth_headers,
        mock_rules: rules,
    };
    let json = serialize_network_capture_config_json(&config)?;
    let simctl_argv = build_network_hook_argv(&config, &config_json_path)?;
    let debug_probe = probe_debug_tools(probe, env, debug_env);
    if opts.dry_run {
        return Ok(NetworkHookReport {
            executed: false,
            config,
            config_json_path,
            simctl_argv,
            simctl_bin: debug_probe.simctl_bin,
        });
    }
    execute_network_hook(&build_dir, &json, config, debug_probe.simctl_bin)
}

fn load_combined_network_rules(
    opts: &DebugNetworkOptions,
) -> Result<Vec<NetworkMockRule>, XdevError> {
    let mut rules = opts.mock_rules.clone();
    if let Some(rules_file) = &opts.rules_file {
        let raw = read_bounded_utf8(rules_file, RULES_FILE_BYTES_MAX, "network rules JSON")?;
        let extra: Vec<NetworkMockRule> = serde_json::from_str(&raw).map_err(|err| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                format!("invalid JSON in {}: {err}", rules_file.display()),
            )
        })?;
        rules.extend(extra);
    }
    Ok(rules)
}

fn execute_network_hook(
    build_dir: &Path,
    json: &str,
    config: NetworkCaptureConfig,
    simctl_bin: Option<PathBuf>,
) -> Result<NetworkHookReport, XdevError> {
    let root = SafeOutputRoot::open_or_create(build_dir)?;
    let written_cfg =
        root.write_if_changed(Path::new("debug/network-hook.json"), json.as_bytes())?;
    let simctl = simctl_bin.ok_or_else(|| {
        XdevError::new(
            ErrorCode::ProjectNotFound,
            "simctl executable not found for network hook",
        )
    })?;
    let argv = build_network_hook_argv(&config, &written_cfg)?;
    let _ = run_simctl_hook_captured(&simctl, &argv)?;
    Ok(NetworkHookReport {
        executed: true,
        config,
        config_json_path: written_cfg,
        simctl_argv: argv,
        simctl_bin: Some(simctl),
    })
}

/// Validates user-supplied local `.tbd` v4 stubs read-only, enforces experimental `no-xcode`
/// feature boundaries, and links validated stubs strictly inside [`SafeOutputRoot`].
///
/// # Errors
///
/// Returns [`XdevError`] when stub directory is missing, `.tbd` stubs fail validation,
/// unsupported features/frameworks are requested, or symlink containment fails.
pub fn prepare_no_xcode_workspace(
    opts: &DebugNoXcodeOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    debug_env: &DebugEnvConfig,
) -> Result<NoXcodeWorkspaceReport, XdevError> {
    let debug_probe = probe_debug_tools(probe, env, debug_env);
    let stubs_dir = opts
        .stubs_dir
        .clone()
        .or(debug_probe.no_xcode_stubs_dir)
        .ok_or_else(|| {
            XdevError::new(
                ErrorCode::ProjectNotFound,
                "no-xcode stubs directory not configured (pass --stubs-dir or set XDEV_NO_XCODE_STUBS_DIR)",
            )
        })?;
    if !stubs_dir.is_dir() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!(
                "no-xcode stubs directory does not exist: {}",
                stubs_dir.display()
            ),
        ));
    }

    let build_dir = opts
        .build_dir
        .clone()
        .unwrap_or_else(|| resolve_build_root(&opts.project_dir, env));
    let _ =
        validate_path_in_build_root(&build_dir, Path::new("no-xcode/iPhoneOS.sdk"), opts.dry_run)?;

    let tbd_files = collect_tbd_files(&stubs_dir)?;
    if tbd_files.is_empty() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("no .tbd stub files found in {}", stubs_dir.display()),
        ));
    }

    let (parsed_stubs, present_frameworks) = parse_all_tbd_stubs(&tbd_files)?;
    validate_no_xcode_feature_boundary(
        &opts.requested_features,
        &opts.requested_frameworks,
        &present_frameworks,
    )?;

    let stub_source = match opts.source_kind {
        NoXcodeSourceKind::ConnectedDevice => NoXcodeStubSource::ConnectedDevice {
            udid: opts.device_udid.clone(),
        },
        NoXcodeSourceKind::LocalPublicIosUpdate => NoXcodeStubSource::LocalPublicIosUpdate {
            source_dir: stubs_dir,
            ios_version: opts.ios_version.clone(),
            build_id: opts.build_id.clone(),
        },
    };
    finalize_no_xcode_workspace(opts, &build_dir, stub_source, &parsed_stubs)
}

fn finalize_no_xcode_workspace(
    opts: &DebugNoXcodeOptions,
    build_dir: &Path,
    stub_source: NoXcodeStubSource,
    parsed_stubs: &[(PathBuf, PathBuf, xdev_core::debug::TbdV4Stub)],
) -> Result<NoXcodeWorkspaceReport, XdevError> {
    let sdk_preview_dir = build_dir.join("no-xcode/iPhoneOS.sdk");
    let manifest_preview_path = build_dir.join("no-xcode/no-xcode-manifest.json");

    if opts.dry_run {
        let entries = build_stub_entries(&sdk_preview_dir, parsed_stubs, None)?;
        let manifest = build_no_xcode_manifest(opts, stub_source, sdk_preview_dir, entries);
        return Ok(NoXcodeWorkspaceReport {
            executed: false,
            manifest,
            manifest_path: manifest_preview_path,
        });
    }

    let root = SafeOutputRoot::open_or_create(build_dir)?;
    let no_xcode_root = root.open_subdir(Path::new("no-xcode"))?;
    let sdk_root = no_xcode_root.open_subdir(Path::new("iPhoneOS.sdk"))?;
    let entries = build_stub_entries(sdk_root.path(), parsed_stubs, Some(&sdk_root))?;
    let manifest =
        build_no_xcode_manifest(opts, stub_source, sdk_root.path().to_path_buf(), entries);
    let json = serde_json::to_string_pretty(&manifest).map_err(|err| {
        XdevError::new(
            ErrorCode::IoError,
            format!("failed serializing no-xcode manifest: {err}"),
        )
    })?;
    let manifest_path =
        no_xcode_root.write_if_changed(Path::new("no-xcode-manifest.json"), json.as_bytes())?;
    Ok(NoXcodeWorkspaceReport {
        executed: true,
        manifest,
        manifest_path,
    })
}

fn build_no_xcode_manifest(
    opts: &DebugNoXcodeOptions,
    stub_source: NoXcodeStubSource,
    sysroot_dir: PathBuf,
    stubs: Vec<NoXcodeStubEntry>,
) -> NoXcodeManifest {
    NoXcodeManifest {
        schema_version: 1,
        sdk_mode: SdkMode::NoXcodeExperimental,
        stub_source,
        sysroot_dir,
        ios_version: opts.ios_version.clone(),
        build_id: opts.build_id.clone(),
        stubs,
        supported_core_frameworks: NO_XCODE_CORE_FRAMEWORKS
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
        unsupported_boundaries: vec![
            "app_extensions".to_owned(),
            "widgets".to_owned(),
            "macos_targets".to_owned(),
        ],
    }
}

fn build_stub_entries(
    sdk_dir: &Path,
    parsed_stubs: &[(PathBuf, PathBuf, xdev_core::debug::TbdV4Stub)],
    sdk_root: Option<&SafeOutputRoot>,
) -> Result<Vec<NoXcodeStubEntry>, XdevError> {
    let mut entries = Vec::with_capacity(parsed_stubs.len());
    for (src_path, rel_path, stub) in parsed_stubs {
        let linked_path = if let Some(root) = sdk_root {
            #[cfg(unix)]
            {
                root.link_readonly(src_path, rel_path)?
            }
            #[cfg(not(unix))]
            {
                let bytes = fs::read(src_path).map_err(|err| XdevError::io(src_path, &err))?;
                root.write_if_changed(rel_path, &bytes)?
            }
        } else {
            sdk_dir.join(rel_path)
        };
        let symbol_count = stub.exports.iter().map(|g| g.symbols.len()).sum();
        let objc_class_count = stub.exports.iter().map(|g| g.objc_classes.len()).sum();
        entries.push(NoXcodeStubEntry {
            install_name: stub.install_name.clone(),
            relative_sdk_path: rel_path.clone(),
            linked_sdk_path: linked_path,
            source_tbd_path: src_path.clone(),
            tbd_version: stub.tbd_version,
            targets: stub.targets.clone(),
            symbol_count,
            objc_class_count,
        });
    }
    Ok(entries)
}

fn collect_tbd_files(stubs_dir: &Path) -> Result<Vec<PathBuf>, XdevError> {
    let mut out = Vec::new();
    collect_tbd_files_recursive(stubs_dir, 0, &mut out)?;
    out.sort();
    Ok(out)
}

fn collect_tbd_files_recursive(
    dir: &Path,
    depth: usize,
    out: &mut Vec<PathBuf>,
) -> Result<(), XdevError> {
    if depth > 4 || out.len() >= NO_XCODE_STUBS_MAX {
        return Ok(());
    }
    let entries = fs::read_dir(dir).map_err(|err| XdevError::io(dir, &err))?;
    for entry_res in entries {
        let entry = entry_res.map_err(|err| XdevError::io(dir, &err))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|err| XdevError::io(&path, &err))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_tbd_files_recursive(&path, depth + 1, out)?;
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("tbd"))
        {
            if out.len() >= NO_XCODE_STUBS_MAX {
                return Err(XdevError::new(
                    ErrorCode::ManifestTooLarge,
                    format!("stub count exceeds cap of {NO_XCODE_STUBS_MAX}"),
                ));
            }
            out.push(path);
        }
    }
    Ok(())
}

type ParsedTbdTuple = (PathBuf, PathBuf, xdev_core::debug::TbdV4Stub);

fn parse_all_tbd_stubs(
    tbd_files: &[PathBuf],
) -> Result<(Vec<ParsedTbdTuple>, BTreeSet<String>), XdevError> {
    let mut parsed = Vec::with_capacity(tbd_files.len());
    let mut present_frameworks = BTreeSet::new();
    for path in tbd_files {
        let raw = read_bounded_utf8(path, TBD_BYTES_MAX, ".tbd stub")?;
        let stub = parse_tbd_v4(&raw)?;
        let rel_path = map_tbd_install_name_to_sdk_rel_path(&stub.install_name)?;
        if let Some(after_fw) = stub
            .install_name
            .strip_prefix("/System/Library/Frameworks/")
            && let Some(fw) = after_fw.split('/').next()
        {
            let stem = fw.strip_suffix(".framework").unwrap_or(fw);
            if !stem.is_empty() {
                present_frameworks.insert(stem.to_owned());
            }
        }
        parsed.push((path.clone(), rel_path, stub));
    }
    Ok((parsed, present_frameworks))
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;
    use xdev_core::cli::{Command as CliCommand, parse_command};
    use xdev_core::debug::DebugCommand;
    use xdev_core::model::OutputFormat;

    use super::*;

    fn empty_probe(simctl: Option<PathBuf>) -> ToolchainProbe {
        ToolchainProbe {
            host: HostPlatform::Linux,
            swift_bin: None,
            swift_version: None,
            swift_cpp_include: None,
            xtool_bin: None,
            xtool_version: None,
            xtool_meets_floor: false,
            simctl_bin: simctl,
            darwin_sdk: None,
            ruby_bin: None,
            node_bin: None,
            bun_bin: None,
            usbmuxd_socket: PathBuf::from("/var/run/usbmuxd"),
            usbmuxd_available: false,
            issues: Vec::new(),
        }
    }

    #[test]
    fn macos_inspector_and_debugserver_never_call_xcrun() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new().unwrap();
        let xcrun = dir.path().join("xcrun");
        fs::write(&xcrun, "#!/bin/sh\n: > \"$0.called\"\nexit 1\n").unwrap();
        fs::set_permissions(&xcrun, fs::Permissions::from_mode(0o755)).unwrap();
        let mut probe = empty_probe(Some(xcrun));
        probe.host = HostPlatform::MacOs;
        let env = EnvSnapshot::default();
        let config = DebugEnvConfig::default();
        let args = ["debug", "inspector", "-d", "SIM", "--dry-run"].map(str::to_owned);
        let CliCommand::Debug(DebugCommand::Inspector(mut opts)) =
            parse_command(&args, dir.path()).unwrap()
        else {
            panic!("expected inspector")
        };
        let report = run_web_inspector_hook(&opts, &probe, &env, &config).unwrap();
        assert!(!report.executed);
        assert!(report.simctl_bin.is_none());
        assert_eq!(report.plan.simctl_argv, [] as [String; 0]);
        assert!(report.plan.guidance.unwrap().contains("Safari Develop"));
        opts.dry_run = false;
        let err = run_web_inspector_hook(&opts, &probe, &env, &config).unwrap_err();
        assert!(err.message().contains("Safari Develop"));
        assert!(err.message().contains("--target react-native"));
        assert!(err.message().contains("Metro inspector"));

        let args = [
            "debug",
            "lldb",
            "--target",
            "simulator",
            "-d",
            "SIM",
            "--dry-run",
        ]
        .map(str::to_owned);
        let CliCommand::Debug(DebugCommand::Lldb(mut opts)) =
            parse_command(&args, dir.path()).unwrap()
        else {
            panic!("expected lldb")
        };
        let report = run_lldb_attach(&opts, &probe, &env, &config).unwrap();
        assert!(report.plan.simctl_debugserver.is_none());
        opts.dry_run = false;
        opts.action = LldbAction::Probe;
        let err = run_lldb_attach(&opts, &probe, &env, &config).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgument);
        assert!(!dir.path().join("xcrun.called").exists());
        assert!(!dir.path().join(".xdev").exists());
    }

    #[test]
    fn probes_debug_tools_and_private_libpython_from_explicit_config() {
        let dir = TempDir::new().unwrap();
        let lldb_bin = dir.path().join("lldb");
        let sym_bin = dir.path().join("llvm-symbolizer");
        let py_home = dir.path().join("py312");
        fs::create_dir_all(py_home.join("lib")).unwrap();
        fs::write(&lldb_bin, "#!/bin/sh\n").unwrap();
        fs::write(&sym_bin, "#!/bin/sh\n").unwrap();
        fs::write(py_home.join("lib/libpython3.12.so.1.0"), "").unwrap();

        let debug_env = DebugEnvConfig {
            lldb: Some(lldb_bin.clone()),
            llvm_symbolizer: Some(sym_bin.clone()),
            private_python_home: Some(py_home.clone()),
            tailnet_pairing_dir: Some(dir.path().join("pairings")),
            no_xcode_stubs_dir: Some(dir.path().join("tbd")),
        };
        let probed = probe_debug_tools(&empty_probe(None), &EnvSnapshot::default(), &debug_env);
        assert_eq!(probed.lldb_bin, Some(lldb_bin));
        assert_eq!(probed.llvm_symbolizer_bin, Some(sym_bin));
        let py = probed.private_python.unwrap();
        assert_eq!(py.python_home, py_home);
        assert_eq!(py.python_version.as_deref(), Some("3.12"));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_insecure_0644_tailnet_pairing_record_without_leaking_secret() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new().unwrap();
        let pair_dir = dir.path().join("pairings");
        fs::create_dir_all(&pair_dir).unwrap();
        let rec_path = pair_dir.join("remote_00008130-TEST.plist");
        fs::write(
            &rec_path,
            "<plist version=\"1.0\"><dict><key>PrivateKey</key><string>TOP_SECRET_VALUE</string></dict></plist>",
        )
        .unwrap();
        fs::set_permissions(&rec_path, fs::Permissions::from_mode(0o644)).unwrap();

        let debug_env = DebugEnvConfig {
            tailnet_pairing_dir: Some(pair_dir),
            ..DebugEnvConfig::default()
        };
        let opts = DebugTailnetOptions {
            artifact: None,
            tailnet_host: "100.64.0.42".to_owned(),
            ios_version: "27.0".to_owned(),
            udid: Some("00008130-TEST".to_owned()),
            port: 49152,
            pairing_record: None,
            bundle_id: None,
            dry_run: true,
            output_format: OutputFormat::Json,
        };
        let err = deploy_over_tailnet(
            &opts,
            &empty_probe(None),
            &EnvSnapshot::default(),
            &debug_env,
        )
        .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgument);
        assert!(err.message().contains("0644"));
        assert!(!err.to_string().contains("TOP_SECRET_VALUE"));

        fs::set_permissions(&rec_path, fs::Permissions::from_mode(0o600)).unwrap();
        let report = deploy_over_tailnet(
            &opts,
            &empty_probe(None),
            &EnvSnapshot::default(),
            &debug_env,
        )
        .unwrap();
        let json = serde_json::to_string(&report).unwrap();
        assert!(!json.contains("TOP_SECRET_VALUE"));
        assert!(json.contains("[REDACTED]"));
    }

    #[test]
    fn cpu_profiler_converts_folded_stacks_inside_safe_root_and_blocks_escape() {
        let dir = TempDir::new().unwrap();
        let proj = dir.path().join("app");
        let nm = proj.join("node_modules");
        fs::create_dir_all(&nm).unwrap();
        let folded = dir.path().join("samples.folded");
        fs::write(&folded, "main;ui_tick 15\nmain;idle 5\n").unwrap();

        let bad_opts = DebugProfileOptions {
            project_dir: proj,
            build_dir: None,
            input_folded: Some(folded),
            device_udid: None,
            bundle_id: None,
            sample_hz: 999,
            duration_secs: 5,
            max_depth: 32,
            title: "Escape Test".to_owned(),
            svg_out: PathBuf::from("../../node_modules/escape.svg"),
            dry_run: false,
            output_format: OutputFormat::Human,
        };
        let err = run_cpu_profiler_hook(
            &bad_opts,
            &empty_probe(None),
            &EnvSnapshot::default(),
            &DebugEnvConfig::default(),
        )
        .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgument);
        assert!(!nm.join("escape.svg").exists());

        let good_opts = DebugProfileOptions {
            svg_out: PathBuf::from("debug/flame.svg"),
            ..bad_opts
        };
        let rep = run_cpu_profiler_hook(
            &good_opts,
            &empty_probe(None),
            &EnvSnapshot::default(),
            &DebugEnvConfig::default(),
        )
        .unwrap();
        assert!(rep.svg_written);
        assert_eq!(rep.total_samples, Some(20));
        let svg = fs::read_to_string(&rep.plan.svg_output_path).unwrap();
        assert!(svg.contains("<svg"));
        assert!(svg.contains("ui_tick"));
    }
}
