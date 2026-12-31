//! Isolated Linux dev-server shims for NitroUI terminal shortcuts (`i` and `shift+i`).
//!
//! When `xdev` starts `nitro-ui start` on Linux, it materializes tiny POSIX wrappers strictly
//! inside `.xdev/build/shims/nitro-dev/` and prepends that directory to `PATH` without mutating
//! `node_modules/`. Pressing `i` or `shift+i` invokes `xdev __nitro-shim <tool>` to bridge Apple's
//! `xcrun`, `plutil`, `xcode-select`, and `open` calls to either `xsim` (`SimctlBackend`) or a
//! USB-attached iOS/iPadOS device (`xdev run:ios` and `xtool`).

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

use serde_json::json;
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::{DEFAULT_METRO_PORT, DeviceSelector, HostPlatform, OutputFormat};
use xdev_core::overlay::SafeOutputRoot;
use xdev_core::plist_util::encode_xml_plist;
use xdev_core::simctl::{
    SimArch, SimFullInventory, SimctlExitClass, args_launch, args_terminate,
    parse_simctl_inventory_json, resolve_sim_device,
};

use crate::build_common::{
    UsbLaunchOutcome, emit_selected_simulator, emit_selected_usb, format_unmatched_device_error,
    format_unmatched_device_simctl_failed_error, install_with_retry, prepend_swift_path,
    probe_usb_devices_best_effort, resolve_xtool_bundle_identifier, validate_app_name,
};
use crate::nitro_ui::{shell_single_quote, write_executable_shim};
use crate::simctl::SimctlBackend;
use crate::toolchain::{EnvSnapshot, find_executable_in_env, probe_toolchain};
use crate::usb_launch::{UsbLaunchRequest, launch_usb_app_with_fallback};
use crate::usbmux::{UsbDevice, retry_interrupted};
use crate::xtool_install::XtoolInstallContext;

/// Synthetic UDID prefix identifying a USB-attached device in shim `simctl list` output.
pub const NITRO_USB_UDID_PREFIX: &str = "xdev-usb:";

const NITRO_DEV_SHIMS_SUBDIR: &str = "nitro-dev";
const NITRO_RUNTIME_SUBDIR: &str = "nitro-dev-runtime";
const LAST_USB_INSTALL_MARKER: &str = "last-usb-install";
const PLUTIL_KEYS_MAX: usize = 64;
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);
const STREAM_CHUNK_BYTES: usize = 4096;

/// Environment variables passed by the `nitro-dev` shim wrapper into `xdev __nitro-shim`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NitroShimEnv {
    /// Original host `PATH` before prepending `.xdev/build/shims/nitro-dev`.
    pub base_path: Option<String>,
    /// NitroUI project root directory configured for `nitro-ui start`.
    pub project_dir: Option<PathBuf>,
    /// Dev server TCP port (defaults to `8081`).
    pub port: Option<u16>,
    /// Resolved isolated build root (`resolve_build_root`).
    pub build_root: Option<PathBuf>,
    /// Optional target hint (`"auto"`, `"simulator"`, or device name / UDID).
    pub device_hint: Option<String>,
    /// Host IP/hostname advertised to physical devices on the LAN.
    pub advertise_host: Option<String>,
}

/// Explicit process inputs required to execute one `xdev __nitro-shim` invocation.
#[derive(Debug)]
pub struct NitroShimRunContext<'a> {
    /// Working directory of the shim subprocess.
    pub cwd: &'a Path,
    /// Captured host environment snapshot.
    pub env: &'a EnvSnapshot,
    /// Shim context variables emitted by [`prepare_nitro_dev_shims`].
    pub shim_env: &'a NitroShimEnv,
    /// Path to the currently running `xdev` executable.
    pub xdev_exe: Option<&'a Path>,
}

/// Materializes `xcrun`, `plutil`, `xcode-select`, and `open` wrappers inside
/// `<build_root>/shims/nitro-dev/` and returns environment overrides for `nitro-ui start`.
///
/// # Errors
///
/// Returns [`XdevError`] if creating the shim directory or writing executable scripts fails.
pub fn prepare_nitro_dev_shims(
    project_dir: &Path,
    port: u16,
    device_hint: &str,
    advertise_host: &str,
    xdev_exe: &Path,
    env: &EnvSnapshot,
) -> Result<BTreeMap<String, String>, XdevError> {
    let build_root = crate::build_common::resolve_build_root(project_dir, env);
    let root = SafeOutputRoot::open_or_create(&build_root)?;
    let shims_parent = root.open_subdir(Path::new("shims"))?;
    let shim_root = shims_parent.open_subdir(Path::new(NITRO_DEV_SHIMS_SUBDIR))?;

    let quoted_exe = shell_single_quote(&xdev_exe.to_string_lossy());
    for tool in ["xcrun", "plutil", "xcode-select", "open"] {
        let script = format!("#!/bin/sh\nexec {quoted_exe} __nitro-shim {tool} \"$@\"\n");
        write_executable_shim(&shim_root, tool, &script)?;
    }

    let abs_project = resolve_abs_path(project_dir);
    let path_val = if env.path.is_empty() {
        shim_root.path().display().to_string()
    } else {
        format!("{}:{}", shim_root.path().display(), env.path)
    };

    Ok(BTreeMap::from([
        ("PATH".to_owned(), path_val),
        ("XDEV_NITRO_SHIM_BASE_PATH".to_owned(), env.path.clone()),
        (
            "XDEV_NITRO_SHIM_PROJECT_DIR".to_owned(),
            abs_project.to_string_lossy().into_owned(),
        ),
        ("XDEV_NITRO_SHIM_PORT".to_owned(), port.to_string()),
        (
            "XDEV_NITRO_SHIM_BUILD_ROOT".to_owned(),
            root.path().to_string_lossy().into_owned(),
        ),
        ("XDEV_NITRO_SHIM_DEVICE".to_owned(), device_hint.to_owned()),
        (
            "XDEV_NITRO_SHIM_ADVERTISE_HOST".to_owned(),
            advertise_host.to_owned(),
        ),
    ]))
}

/// Dispatches `xdev __nitro-shim <tool> [args...]` to the corresponding Linux shim handler.
pub fn run_nitro_shim(
    tool: &str,
    args: &[String],
    ctx: &NitroShimRunContext<'_>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let clean_env = build_clean_env(ctx);
    match tool {
        "plutil" => run_plutil_shim(args, stdout, stderr),
        "xcode-select" => run_xcode_select_shim(args, ctx, &clean_env, stdout, stderr),
        "open" => 0,
        "xcrun" => run_xcrun_shim(args, ctx, &clean_env, stdout, stderr),
        unknown => {
            drop(writeln!(stderr, "unknown nitro shim tool: {unknown}"));
            1
        }
    }
}

fn build_clean_env(ctx: &NitroShimRunContext<'_>) -> EnvSnapshot {
    let mut clean = ctx.env.clone();
    if let Some(base_path) = &ctx.shim_env.base_path {
        clean.path.clone_from(base_path);
    }
    clean
}

pub(crate) fn resolve_abs_path(path: &Path) -> PathBuf {
    std::path::absolute(path).map_or_else(
        |_| path.to_path_buf(),
        |abs| fs::canonicalize(&abs).unwrap_or(abs),
    )
}

fn resolve_shim_build_root(ctx: &NitroShimRunContext<'_>, clean_env: &EnvSnapshot) -> PathBuf {
    if let Some(root) = &ctx.shim_env.build_root {
        return root.clone();
    }
    let project_dir = ctx.shim_env.project_dir.as_deref().unwrap_or(ctx.cwd);
    crate::build_common::resolve_build_root(project_dir, clean_env)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlutilFormat {
    Raw,
    Xml1,
    Binary1,
    Json,
}

impl PlutilFormat {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "raw" => Ok(Self::Raw),
            "binary1" => Ok(Self::Binary1),
            "xml1" => Ok(Self::Xml1),
            "json" => Ok(Self::Json),
            other => Err(format!("unsupported plutil format '{other}'")),
        }
    }
}

struct PlutilArgs {
    extract: Option<(String, PlutilFormat)>,
    convert: Option<PlutilFormat>,
    output: Option<PathBuf>,
    lint: bool,
    plist_path: PathBuf,
}

fn parse_plutil_args(args: &[String]) -> Result<PlutilArgs, String> {
    let mut extract = None;
    let mut convert = None;
    let mut output = None;
    let mut lint = false;
    let mut plist_path = None;
    let mut idx = 0usize;

    while let Some(tok) = args.get(idx) {
        if matches!(tok.as_str(), "-extract" | "-lint" | "-convert")
            && (lint || extract.is_some() || convert.is_some())
        {
            return Err("expected one plutil action".to_owned());
        }
        match tok.as_str() {
            "-convert" => {
                let fmt =
                    PlutilFormat::parse(args.get(idx + 1).ok_or("missing conversion format")?)?;
                if fmt == PlutilFormat::Raw {
                    return Err("raw requires -extract".to_owned());
                }
                convert = Some(fmt);
                idx += 2;
            }
            "-extract" => {
                let key = args
                    .get(idx + 1)
                    .ok_or_else(|| "missing keypath for plutil -extract".to_owned())?;
                let fmt_raw = args
                    .get(idx + 2)
                    .ok_or_else(|| "missing format for plutil -extract".to_owned())?;
                extract = Some((key.clone(), PlutilFormat::parse(fmt_raw)?));
                idx += 3;
            }
            "-o" => {
                if output.is_some() {
                    return Err("duplicate -o".to_owned());
                }
                let dst = args
                    .get(idx + 1)
                    .ok_or_else(|| "missing path for plutil -o".to_owned())?;
                output = Some(PathBuf::from(dst));
                idx += 2;
            }
            "-lint" => {
                lint = true;
                idx += 1;
            }
            other if other.starts_with('-') => {
                return Err(format!("unsupported plutil flag '{other}'"));
            }
            path => {
                if plist_path.is_some() {
                    return Err(format!("unexpected extra plutil argument '{path}'"));
                }
                plist_path = Some(PathBuf::from(path));
                idx += 1;
            }
        }
    }

    let plist_path = plist_path.ok_or_else(|| "missing input plist path".to_owned())?;
    if lint && output.is_some() {
        return Err("unexpected -o with -lint".to_owned());
    }
    Ok(PlutilArgs {
        extract,
        convert,
        output,
        lint,
        plist_path,
    })
}

fn read_plutil_input(path: &Path) -> Result<plist::Value, String> {
    const PLIST_BYTES_MAX: u64 = 16 * 1024 * 1024;
    if !path.is_file() {
        return Err("expected regular input file".to_owned());
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .and_then(|file| file.take(PLIST_BYTES_MAX + 1).read_to_end(&mut bytes))
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > PLIST_BYTES_MAX {
        return Err("plist exceeds size limit".to_owned());
    }
    plist::Value::from_reader(std::io::Cursor::new(bytes)).map_err(|e| e.to_string())
}

fn run_plutil_shim(args: &[String], stdout: &mut dyn Write, stderr: &mut dyn Write) -> u8 {
    let parsed = match parse_plutil_args(args) {
        Ok(val) => val,
        Err(msg) => {
            drop(writeln!(stderr, "plutil: {msg}"));
            return 1;
        }
    };
    if fs::symlink_metadata(&parsed.plist_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        drop(writeln!(stderr, "plutil: refusing symlink input plist"));
        return 1;
    }
    let root = match read_plutil_input(&parsed.plist_path) {
        Ok(val) => val,
        Err(err) => {
            drop(writeln!(stderr, "plutil: failed reading plist: {err}"));
            return 1;
        }
    };
    let mut output = parsed.output.as_deref();
    let result = if let Some(fmt) = parsed.convert {
        output = output.or(Some(&parsed.plist_path));
        format_plist_value(&root, fmt)
    } else if let Some((keypath, fmt)) = parsed.extract.as_ref() {
        extract_plist_key(&root, keypath).and_then(|v| format_plist_value(v, *fmt))
    } else if parsed.lint {
        return 0;
    } else {
        Err("expected -extract, -convert or -lint".to_owned())
    };
    let bytes = match result {
        Ok(out) => out,
        Err(msg) => {
            drop(writeln!(stderr, "plutil: {msg}"));
            return 1;
        }
    };
    write_plutil_output(output, &bytes, stdout, stderr)
}

fn extract_plist_key<'a>(
    root: &'a plist::Value,
    keypath: &str,
) -> Result<&'a plist::Value, String> {
    let mut current = root;
    let mut depth = 0usize;
    for segment in keypath.split('.') {
        depth += 1;
        if depth > PLUTIL_KEYS_MAX || segment.is_empty() {
            return Err(format!("invalid plist keypath '{keypath}'"));
        }
        match current {
            plist::Value::Dictionary(dict) => {
                current = dict
                    .get(segment)
                    .ok_or_else(|| format!("missing key '{keypath}' in plist"))?;
            }
            plist::Value::Array(items) => {
                let index = segment
                    .parse::<usize>()
                    .map_err(|_| format!("invalid array index '{segment}' in '{keypath}'"))?;
                current = items
                    .get(index)
                    .ok_or_else(|| format!("array index {index} out of bounds for '{keypath}'"))?;
            }
            _ => {
                return Err(format!(
                    "cannot traverse non-container at '{segment}' in '{keypath}'"
                ));
            }
        }
    }
    Ok(current)
}

fn format_plist_value(value: &plist::Value, fmt: PlutilFormat) -> Result<Vec<u8>, String> {
    match fmt {
        PlutilFormat::Raw => {
            let line = match value {
                plist::Value::String(s) => format!("{s}\n"),
                plist::Value::Boolean(b) => format!("{b}\n"),
                plist::Value::Integer(n) => format!("{n}\n"),
                plist::Value::Real(r) => format!("{r}\n"),
                plist::Value::Date(d) => format!("{}\n", d.to_xml_format()),
                plist::Value::Array(items) => format!("{}\n", items.len()),
                plist::Value::Dictionary(dict) => format!("{}\n", dict.len()),
                plist::Value::Data(bytes) => format!("{} bytes\n", bytes.len()),
                _ => return Err("unsupported plist value type for raw output".to_owned()),
            };
            Ok(line.into_bytes())
        }
        PlutilFormat::Json => {
            let mut bytes = serde_json::to_vec(value)
                .map_err(|err| format!("failed serializing plist JSON: {err}"))?;
            bytes.push(b'\n');
            Ok(bytes)
        }
        PlutilFormat::Binary1 => {
            let mut bytes = Vec::new();
            value
                .to_writer_binary(&mut bytes)
                .map_err(|e| e.to_string())?;
            Ok(bytes)
        }
        PlutilFormat::Xml1 => encode_xml_plist(value).map_err(|err| err.message().to_owned()),
    }
}

fn write_plutil_output(
    output: Option<&Path>,
    bytes: &[u8],
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    match output {
        Some(path) if path != Path::new("-") => {
            if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
                drop(writeln!(stderr, "plutil: refusing symlink output path"));
                return 1;
            }
            if let Err(err) = xdev_core::overlay::StagedFile::write(path, bytes) {
                drop(writeln!(stderr, "plutil: failed writing output: {err}"));
                return 1;
            }
            0
        }
        _ => {
            if stdout.write_all(bytes).is_err() || stdout.flush().is_err() {
                return 1;
            }
            0
        }
    }
}

fn run_xcode_select_shim(
    args: &[String],
    ctx: &NitroShimRunContext<'_>,
    clean_env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    if args.iter().any(|arg| arg == "-p" || arg == "--print-path") {
        let dev_dir = if ctx.shim_env.build_root.is_some()
            || ctx.shim_env.project_dir.is_some()
            || clean_env.xdev_build_dir.is_some()
        {
            resolve_shim_build_root(ctx, clean_env)
                .join("shims")
                .join(NITRO_DEV_SHIMS_SUBDIR)
                .join("Developer")
        } else {
            PathBuf::from("/usr/local/xdev/Developer")
        };
        if writeln!(stdout, "{}", dev_dir.display()).is_err() || stdout.flush().is_err() {
            return 1;
        }
        return 0;
    }
    if args.iter().any(|arg| arg == "-v" || arg == "--version") {
        let _ = writeln!(stdout, "xcode-select version 2409.").ok();
        return 0;
    }
    drop(writeln!(stderr, "xcode-select: unsupported arguments"));
    1
}

fn run_xcrun_shim(
    args: &[String],
    ctx: &NitroShimRunContext<'_>,
    clean_env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let Some(tool) = args.first() else {
        drop(writeln!(stderr, "xcrun: missing subcommand"));
        return 1;
    };
    if tool == "--version" {
        let _ = writeln!(stdout, "xcrun version 71 (xdev nitro shim).").ok();
        return 0;
    }
    let rest = args.get(1..).unwrap_or_default();
    match tool.as_str() {
        "simctl" => run_xcrun_simctl_shim(rest, ctx, clean_env, stdout, stderr),
        "xcodebuild" => run_xcrun_xcodebuild_shim(rest, ctx, clean_env, stdout, stderr),
        other => run_xcrun_passthrough_tool(other, rest, clean_env, stdout, stderr),
    }
}

fn run_xcrun_passthrough_tool(
    tool: &str,
    args: &[String],
    clean_env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    if tool.contains('/') || tool.contains('\\') || tool.starts_with('-') {
        drop(writeln!(
            stderr,
            "xcrun: unsupported tool '{tool}' on Linux"
        ));
        return 1;
    }
    let Some(program) = find_executable_in_env(clean_env, tool) else {
        drop(writeln!(stderr, "xcrun: tool '{tool}' not found in PATH"));
        return 1;
    };
    let output = Command::new(&program)
        .args(args)
        .env_remove("XDEV_REMOTE_CACHE_TOKEN")
        .env("PATH", &clean_env.path)
        .stdin(Stdio::null())
        .output();
    match output {
        Ok(out) => forward_process_output(&out, stdout, stderr),
        Err(err) => {
            drop(writeln!(stderr, "xcrun: failed running '{tool}': {err}"));
            1
        }
    }
}

fn run_xcrun_simctl_shim(
    args: &[String],
    ctx: &NitroShimRunContext<'_>,
    clean_env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let Some(subcmd) = args.first() else {
        drop(writeln!(stderr, "xcrun simctl: missing subcommand"));
        return 1;
    };
    let rest = args.get(1..).unwrap_or_default();
    match subcmd.as_str() {
        "list" => run_simctl_list(args, ctx, clean_env, stdout, stderr),
        "boot" => run_simctl_boot(rest, ctx, clean_env, stdout, stderr),
        "bootstatus" => run_simctl_bootstatus(rest, clean_env, stdout, stderr),
        "install" => run_simctl_install(rest, ctx, clean_env, stdout, stderr),
        "get_app_container" => run_simctl_get_app_container(rest, ctx, clean_env, stdout, stderr),
        "spawn" => run_simctl_spawn(rest, clean_env, stdout, stderr),
        "launch" => run_simctl_launch(rest, ctx, clean_env, stdout, stderr),
        _ => run_simctl_forward(args, clean_env, stdout, stderr),
    }
}

pub(crate) fn exec_simctl_backend(
    backend: &SimctlBackend,
    simctl_args: &[String],
    clean_env: &EnvSnapshot,
) -> Result<std::process::Output, XdevError> {
    let mut cmd = Command::new(&backend.program);
    cmd.args(backend.plan_args(simctl_args))
        .env_remove("XDEV_REMOTE_CACHE_TOKEN")
        .env("PATH", &clean_env.path)
        .stdin(Stdio::null());
    for (k, v) in &backend.env_overrides {
        cmd.env(k, v);
    }
    cmd.output().map_err(|err| {
        XdevError::new(
            ErrorCode::IoError,
            format!("failed running `{}`: {err}", backend.program.display()),
        )
    })
}

fn run_simctl_forward(
    args: &[String],
    clean_env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let Ok(backend) = SimctlBackend::discover(HostPlatform::Linux, clean_env) else {
        drop(writeln!(
            stderr,
            "xcrun simctl: no simulator driver available"
        ));
        return 1;
    };
    match exec_simctl_backend(&backend, args, clean_env) {
        Ok(out) => forward_process_output(&out, stdout, stderr),
        Err(err) => {
            drop(writeln!(stderr, "{}", err.message()));
            1
        }
    }
}

fn run_simctl_list(
    args: &[String],
    ctx: &NitroShimRunContext<'_>,
    clean_env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let usb_devices = probe_usb_devices_best_effort(clean_env);
    run_simctl_list_with_usb(args, ctx, clean_env, &usb_devices, stdout, stderr)
}

enum SimctlListQueryError {
    Failed(XdevError),
    NoAvailableIphone {
        output: Box<std::process::Output>,
        inventory: Option<Box<SimFullInventory>>,
    },
}

fn try_query_simctl_list(
    args: &[String],
    clean_env: &EnvSnapshot,
) -> Result<(std::process::Output, Option<SimFullInventory>), SimctlListQueryError> {
    let backend = SimctlBackend::discover(HostPlatform::Linux, clean_env)
        .map_err(SimctlListQueryError::Failed)?;
    let out =
        exec_simctl_backend(&backend, args, clean_env).map_err(SimctlListQueryError::Failed)?;
    if !out.status.success() {
        let stderr_text = String::from_utf8_lossy(&out.stderr);
        let detail = stderr_text.trim();
        let msg = if detail.is_empty() {
            format!("simctl list exited with status {:?}", out.status.code())
        } else {
            format!("simctl list failed: {detail}")
        };
        return Err(SimctlListQueryError::Failed(XdevError::new(
            ErrorCode::IoError,
            msg,
        )));
    }
    let is_json = args.iter().any(|a| a == "--json");
    let inventory = if is_json {
        parse_simctl_inventory_json(&out.stdout).ok()
    } else {
        None
    };
    if is_json && !has_available_iphone(&out.stdout) {
        return Err(SimctlListQueryError::NoAvailableIphone {
            output: Box::new(out),
            inventory: inventory.map(Box::new),
        });
    }
    Ok((out, inventory))
}

fn run_simctl_list_with_usb(
    args: &[String],
    ctx: &NitroShimRunContext<'_>,
    clean_env: &EnvSnapshot,
    usb_devices: &[UsbDevice],
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let hint = ctx
        .shim_env
        .device_hint
        .as_deref()
        .map_or("auto", str::trim);
    let hint_lower = hint.to_ascii_lowercase();
    let force_simulator = hint_lower == "simulator";
    let is_explicit_hint = !force_simulator && hint_lower != "auto" && !hint.is_empty();
    if is_explicit_hint && let Some(usb) = find_matching_usb(usb_devices, hint) {
        emit_selected_usb(OutputFormat::Human, &usb.udid, stderr);
        return write_synthetic_usb_list(&usb.udid, stdout);
    }

    let query_result = try_query_simctl_list(args, clean_env);
    if is_explicit_hint {
        return finish_explicit_simctl_list(hint, query_result, usb_devices, stdout, stderr);
    }
    if force_simulator {
        return finish_forced_simulator_list(query_result, stdout, stderr);
    }
    finish_auto_simctl_list(query_result, usb_devices, stdout, stderr)
}

fn finish_explicit_simctl_list(
    hint: &str,
    query_result: Result<(std::process::Output, Option<SimFullInventory>), SimctlListQueryError>,
    usb_devices: &[UsbDevice],
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    match query_result {
        Ok((out, Some(inv))) => {
            match resolve_sim_device(&inv, &DeviceSelector::Named(hint.to_owned()), None, None) {
                Ok(resolved) => {
                    emit_selected_simulator(OutputFormat::Human, &resolved, stderr);
                    forward_process_output(&out, stdout, stderr)
                }
                Err(err) => {
                    let full = format_unmatched_device_error(hint, &err, Some(&inv), usb_devices);
                    drop(writeln!(stderr, "{full}"));
                    1
                }
            }
        }
        Err(SimctlListQueryError::NoAvailableIphone {
            output: out,
            inventory: Some(inv),
        }) => {
            match resolve_sim_device(
                inv.as_ref(),
                &DeviceSelector::Named(hint.to_owned()),
                None,
                None,
            ) {
                Ok(resolved) => {
                    emit_selected_simulator(OutputFormat::Human, &resolved, stderr);
                    forward_process_output(&out, stdout, stderr)
                }
                Err(err) => {
                    let full =
                        format_unmatched_device_error(hint, &err, Some(inv.as_ref()), usb_devices);
                    drop(writeln!(stderr, "{full}"));
                    1
                }
            }
        }
        Ok((out, None)) => forward_process_output(&out, stdout, stderr),
        Err(SimctlListQueryError::NoAvailableIphone {
            inventory: None, ..
        }) => {
            let err = XdevError::new(
                ErrorCode::ProjectNotFound,
                format!("simulator device not found: `{hint}`"),
            );
            let full = format_unmatched_device_error(hint, &err, None, usb_devices);
            drop(writeln!(stderr, "{full}"));
            1
        }
        Err(SimctlListQueryError::Failed(err)) => {
            let full = format_unmatched_device_simctl_failed_error(hint, &err, usb_devices);
            drop(writeln!(stderr, "{full}"));
            1
        }
    }
}

fn finish_forced_simulator_list(
    query_result: Result<(std::process::Output, Option<SimFullInventory>), SimctlListQueryError>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    match query_result {
        Ok((out, inventory)) => {
            if let Some(inv) = inventory.as_ref()
                && let Ok(resolved) = resolve_sim_device(inv, &DeviceSelector::Auto, None, None)
            {
                emit_selected_simulator(OutputFormat::Human, &resolved, stderr);
            }
            forward_process_output(&out, stdout, stderr)
        }
        Err(SimctlListQueryError::Failed(err)) => {
            drop(writeln!(
                stderr,
                "no available iPhone simulator found for '--simulator' ({err}; run 'xdev sim list')"
            ));
            1
        }
        Err(SimctlListQueryError::NoAvailableIphone { .. }) => {
            drop(writeln!(
                stderr,
                "no available iPhone simulator found for '--simulator' (run 'xdev sim list')"
            ));
            1
        }
    }
}

fn finish_auto_simctl_list(
    query_result: Result<(std::process::Output, Option<SimFullInventory>), SimctlListQueryError>,
    usb_devices: &[UsbDevice],
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    match query_result {
        Ok((out, inventory)) => {
            if let Some(inv) = inventory.as_ref()
                && let Ok(resolved) = resolve_sim_device(inv, &DeviceSelector::Auto, None, None)
            {
                emit_selected_simulator(OutputFormat::Human, &resolved, stderr);
            }
            forward_process_output(&out, stdout, stderr)
        }
        Err(err) => {
            if let SimctlListQueryError::Failed(sim_err) = &err {
                let tail = if usb_devices.is_empty() {
                    ""
                } else {
                    "; falling back to USB device discovery"
                };
                drop(writeln!(
                    stderr,
                    "warning: simulator lookup via simctl failed ({sim_err}){tail}"
                ));
            }
            if let Some(usb) = usb_devices.first() {
                emit_selected_usb(OutputFormat::Human, &usb.udid, stderr);
                return write_synthetic_usb_list(&usb.udid, stdout);
            }
            drop(writeln!(
                stderr,
                "no available iOS simulator or connected USB iOS device found (run 'xdev devices' or 'xdev sim list')"
            ));
            1
        }
    }
}

fn find_matching_usb<'a>(devices: &'a [UsbDevice], hint: &str) -> Option<&'a UsbDevice> {
    let needle = hint.strip_prefix(NITRO_USB_UDID_PREFIX).unwrap_or(hint);
    devices
        .iter()
        .find(|dev| dev.udid.eq_ignore_ascii_case(needle) || dev.device_id.to_string() == needle)
}

fn write_synthetic_usb_list(udid: &str, stdout: &mut dyn Write) -> u8 {
    let payload = json!({
        "devices": {
            "com.apple.CoreSimulator.SimRuntime.xdev-usb": [{
                "name": format!("iPhone/iPad (USB: {udid})"),
                "udid": format!("{NITRO_USB_UDID_PREFIX}{udid}"),
                "state": "Booted",
                "isAvailable": true
            }]
        }
    });
    match serde_json::to_vec(&payload) {
        Ok(bytes) => {
            if stdout.write_all(&bytes).is_err()
                || stdout.write_all(b"\n").is_err()
                || stdout.flush().is_err()
            {
                return 1;
            }
            0
        }
        Err(_) => 1,
    }
}

fn has_available_iphone(stdout: &[u8]) -> bool {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(stdout) else {
        return false;
    };
    let Some(devices) = val.get("devices").and_then(serde_json::Value::as_object) else {
        return false;
    };
    devices.values().any(|group| {
        group.as_array().is_some_and(|list| {
            list.iter().any(|entry| {
                let available = entry
                    .get("isAvailable")
                    .and_then(serde_json::Value::as_bool)
                    != Some(false);
                let is_iphone = entry
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|name| name.starts_with("iPhone"));
                available && is_iphone
            })
        })
    })
}

fn run_simctl_boot(
    rest: &[String],
    ctx: &NitroShimRunContext<'_>,
    clean_env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    if rest
        .iter()
        .any(|arg| arg.starts_with(NITRO_USB_UDID_PREFIX))
    {
        return 0;
    }
    let Ok(mut backend) = SimctlBackend::discover(HostPlatform::Linux, clean_env) else {
        drop(writeln!(
            stderr,
            "xcrun simctl: no simulator driver available"
        ));
        return 1;
    };
    if let Some(port) = ctx.shim_env.port {
        backend.allow_host_port(port);
    }
    let mut forwarded = Vec::with_capacity(rest.len() + 1);
    forwarded.push("boot".to_owned());
    forwarded.extend(rest.iter().cloned());
    match exec_simctl_backend(&backend, &forwarded, clean_env) {
        Ok(out) => {
            let code = out.status.code().unwrap_or(1);
            let diag = String::from_utf8_lossy(&out.stderr);
            let out_txt = String::from_utf8_lossy(&out.stdout);
            let combined = if diag.trim().is_empty() {
                out_txt.as_ref()
            } else {
                diag.as_ref()
            };
            if out.status.success()
                || code == 149
                || SimctlExitClass::from_code(code).is_already_booted(combined)
            {
                return 0;
            }
            forward_process_output(&out, stdout, stderr)
        }
        Err(err) => {
            drop(writeln!(stderr, "{}", err.message()));
            1
        }
    }
}

fn run_simctl_bootstatus(
    rest: &[String],
    clean_env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    if rest
        .iter()
        .any(|arg| arg.starts_with(NITRO_USB_UDID_PREFIX))
    {
        return 0;
    }
    let mut forwarded = Vec::with_capacity(rest.len() + 1);
    forwarded.push("bootstatus".to_owned());
    forwarded.extend(rest.iter().cloned());
    run_simctl_forward(&forwarded, clean_env, stdout, stderr)
}

fn run_simctl_install(
    rest: &[String],
    ctx: &NitroShimRunContext<'_>,
    clean_env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let Some(udid) = rest.first() else {
        drop(writeln!(
            stderr,
            "xcrun simctl install: missing device UDID"
        ));
        return 1;
    };
    let Some(app_path) = rest.get(1) else {
        drop(writeln!(stderr, "xcrun simctl install: missing app path"));
        return 1;
    };
    if let Some(real_udid) = udid.strip_prefix(NITRO_USB_UDID_PREFIX) {
        if let Ok(marker) = usb_marker_path(ctx, clean_env)
            && !marker.is_symlink()
            && marker.is_file()
        {
            return 0;
        }
        let probe = probe_toolchain(HostPlatform::Linux, clean_env);
        let Some(xtool_bin) = probe.xtool_bin.as_deref() else {
            drop(writeln!(stderr, "xtool not found on PATH for USB install"));
            return 1;
        };
        let swift_path = probe.swift_bin.as_deref().map_or_else(
            || clean_env.path.clone(),
            |swift| prepend_swift_path(swift, &clean_env.path),
        );
        let build_root = resolve_shim_build_root(ctx, clean_env);
        let install = XtoolInstallContext::new(xtool_bin, &swift_path, clean_env)
            .with_build_root(&build_root)
            .with_xtool_version(probe.xtool_version.as_deref());
        let device = DeviceSelector::Named(real_udid.to_owned());
        return match install_with_retry(&install, Path::new(app_path), &device) {
            Ok(()) => 0,
            Err(err) => {
                drop(writeln!(stderr, "{err}"));
                1
            }
        };
    }

    let Ok(backend) = SimctlBackend::discover(HostPlatform::Linux, clean_env) else {
        drop(writeln!(
            stderr,
            "xcrun simctl: no simulator driver available"
        ));
        return 1;
    };
    match backend.install_app(udid, Path::new(app_path)) {
        Ok(()) => 0,
        Err(err) => {
            drop(writeln!(stderr, "{}", err.message()));
            drop(stdout.flush());
            1
        }
    }
}

fn run_simctl_get_app_container(
    rest: &[String],
    ctx: &NitroShimRunContext<'_>,
    clean_env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let Some(udid) = rest.first() else {
        drop(writeln!(
            stderr,
            "xcrun simctl get_app_container: missing device UDID"
        ));
        return 1;
    };
    let kind = rest.get(2).map(String::as_str);
    if udid.starts_with(NITRO_USB_UDID_PREFIX) {
        return prepare_usb_container_dir(ctx, clean_env, kind, stdout, stderr);
    }

    let Ok(backend) = SimctlBackend::discover(HostPlatform::Linux, clean_env) else {
        drop(writeln!(
            stderr,
            "xcrun simctl: no simulator driver available"
        ));
        return 1;
    };
    let mut forwarded = Vec::with_capacity(rest.len() + 1);
    forwarded.push("get_app_container".to_owned());
    forwarded.extend(rest.iter().cloned());
    match exec_simctl_backend(&backend, &forwarded, clean_env) {
        Ok(out) => {
            if out.status.success() && kind == Some("data") {
                let text = String::from_utf8_lossy(&out.stdout);
                let trimmed = text.trim();
                let dir = Path::new(trimmed);
                if !trimmed.is_empty()
                    && !fs::symlink_metadata(dir).is_ok_and(|meta| meta.file_type().is_symlink())
                {
                    drop(fs::create_dir_all(dir.join("tmp")));
                }
            }
            forward_process_output(&out, stdout, stderr)
        }
        Err(err) => {
            drop(writeln!(stderr, "{}", err.message()));
            1
        }
    }
}

fn prepare_usb_container_dir(
    ctx: &NitroShimRunContext<'_>,
    clean_env: &EnvSnapshot,
    kind: Option<&str>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let build_root = resolve_shim_build_root(ctx, clean_env);
    let res = SafeOutputRoot::open_or_create(&build_root)
        .and_then(|root| root.open_subdir(Path::new(NITRO_RUNTIME_SUBDIR)))
        .and_then(|rt| {
            if kind == Some("data") {
                let container = rt.open_subdir(Path::new("usb-container"))?;
                let _tmp = container.open_subdir(Path::new("tmp"))?;
                Ok(container.path().to_path_buf())
            } else {
                let app_dir = rt.open_subdir(Path::new("usb-app"))?;
                Ok(app_dir.path().to_path_buf())
            }
        });
    match res {
        Ok(dir) => {
            if writeln!(stdout, "{}", dir.display()).is_err() || stdout.flush().is_err() {
                return 1;
            }
            0
        }
        Err(err) => {
            drop(writeln!(stderr, "{}", err.message()));
            1
        }
    }
}

fn run_simctl_spawn(
    rest: &[String],
    clean_env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let Some(udid) = rest.first() else {
        drop(writeln!(stderr, "xcrun simctl spawn: missing device UDID"));
        return 1;
    };
    let is_log_stream = rest.get(1).map(String::as_str) == Some("log")
        && rest.get(2).map(String::as_str) == Some("stream");
    if !is_log_stream {
        if udid.starts_with(NITRO_USB_UDID_PREFIX) {
            drop(writeln!(
                stderr,
                "xcrun simctl spawn is not supported for USB devices"
            ));
            return 1;
        }
        let mut forwarded = Vec::with_capacity(rest.len() + 1);
        forwarded.push("spawn".to_owned());
        forwarded.extend(rest.iter().cloned());
        return run_simctl_forward(&forwarded, clean_env, stdout, stderr);
    }

    if stdout
        .write_all(b"Filtering the log data using xdev log bridge\n")
        .is_err()
        || stdout.flush().is_err()
    {
        return 1;
    }
    if udid.starts_with(NITRO_USB_UDID_PREFIX) {
        return stream_log_heartbeat(stdout, HEARTBEAT_INTERVAL, None);
    }

    let (predicate, style) = parse_log_stream_flags(rest.get(3..).unwrap_or_default());
    if let Ok(backend) = SimctlBackend::discover(HostPlatform::Linux, clean_env) {
        let planned =
            backend.plan_log_stream_args(udid, predicate.as_deref(), style.as_deref(), None);
        let mut cmd = Command::new(&backend.program);
        cmd.args(&planned)
            .env_remove("XDEV_REMOTE_CACHE_TOKEN")
            .env("PATH", &clean_env.path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (k, v) in &backend.env_overrides {
            cmd.env(k, v);
        }
        if let Ok(child) = cmd.spawn()
            && !pipe_child_stdout(child, stdout)
        {
            return 0;
        }
    }
    stream_log_heartbeat(stdout, HEARTBEAT_INTERVAL, None)
}

fn parse_log_stream_flags(args: &[String]) -> (Option<String>, Option<String>) {
    let mut predicate = None;
    let mut style = None;
    let mut idx = 0usize;
    while let Some(tok) = args.get(idx) {
        match tok.as_str() {
            "--predicate" => {
                predicate = args.get(idx + 1).cloned();
                idx += 2;
            }
            "--style" => {
                style = args.get(idx + 1).cloned();
                idx += 2;
            }
            _ => {
                idx += 1;
            }
        }
    }
    (predicate, style)
}

fn pipe_child_stdout(mut child: Child, stdout: &mut dyn Write) -> bool {
    if let Some(mut out_pipe) = child.stdout.take() {
        let mut buf = [0_u8; STREAM_CHUNK_BYTES];
        loop {
            match retry_interrupted(|| out_pipe.read(&mut buf)) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let Some(chunk) = buf.get(..n) else {
                        break;
                    };
                    if stdout.write_all(chunk).is_err() || stdout.flush().is_err() {
                        drop(child.kill());
                        drop(retry_interrupted(|| child.wait()));
                        return false;
                    }
                }
            }
        }
    }
    drop(retry_interrupted(|| child.wait()));
    true
}

fn stream_log_heartbeat(
    stdout: &mut dyn Write,
    interval: Duration,
    max_ticks: Option<usize>,
) -> u8 {
    let limit = max_ticks.unwrap_or(usize::MAX);
    for _ in 0..limit {
        if stdout.write_all(b"\n").is_err() || stdout.flush().is_err() {
            return 0;
        }
        if !interval.is_zero() {
            thread::sleep(interval);
        }
    }
    0
}

#[derive(Debug, Default)]
struct SimctlLaunchRequest {
    terminate_existing: bool,
    stdout_file: Option<PathBuf>,
    udid: String,
    bundle_id: String,
    launch_args: Vec<String>,
}

fn parse_simctl_launch_args(rest: &[String]) -> Result<SimctlLaunchRequest, String> {
    let mut terminate_existing = false;
    let mut stdout_file = None;
    let mut udid = None;
    let mut bundle_id = None;
    let mut launch_args = Vec::new();
    let mut idx = 0usize;

    while let Some(tok) = rest.get(idx) {
        if udid.is_some() && bundle_id.is_some() {
            launch_args.extend(rest.get(idx..).unwrap_or_default().iter().cloned());
            break;
        }
        if tok == "--terminate-running-process" {
            terminate_existing = true;
            idx += 1;
        } else if let Some(path) = tok.strip_prefix("--stdout=") {
            stdout_file = Some(PathBuf::from(path));
            idx += 1;
        } else if tok == "--stdout" {
            stdout_file = rest.get(idx + 1).map(PathBuf::from);
            idx += 2;
        } else if tok.starts_with("--stderr=") {
            idx += 1;
        } else if tok == "--stderr" {
            idx += 2;
        } else if matches!(
            tok.as_str(),
            "--console" | "--console-pty" | "--wait-for-debugger"
        ) {
            idx += 1;
        } else if udid.is_none() {
            udid = Some(tok.clone());
            idx += 1;
        } else {
            bundle_id = Some(tok.clone());
            idx += 1;
        }
    }

    let udid = udid.ok_or_else(|| "missing device UDID".to_owned())?;
    let bundle_id = bundle_id.ok_or_else(|| "missing bundle identifier".to_owned())?;
    Ok(SimctlLaunchRequest {
        terminate_existing,
        stdout_file,
        udid,
        bundle_id,
        launch_args,
    })
}

fn run_simctl_launch(
    rest: &[String],
    ctx: &NitroShimRunContext<'_>,
    clean_env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let req = match parse_simctl_launch_args(rest) {
        Ok(parsed) => parsed,
        Err(msg) => {
            drop(writeln!(stderr, "xcrun simctl launch: {msg}"));
            return 1;
        }
    };
    if let Some(real_udid) = req.udid.strip_prefix(NITRO_USB_UDID_PREFIX) {
        return run_usb_launch(&req, real_udid, ctx, clean_env, stderr);
    }

    let Ok(backend) = SimctlBackend::discover(HostPlatform::Linux, clean_env) else {
        drop(writeln!(
            stderr,
            "xcrun simctl: no simulator driver available"
        ));
        return 1;
    };
    if req.terminate_existing {
        drop(exec_simctl_backend(
            &backend,
            &args_terminate(&req.udid, &req.bundle_id),
            clean_env,
        ));
    }
    match exec_simctl_backend(
        &backend,
        &args_launch(&req.udid, &req.bundle_id, &req.launch_args),
        clean_env,
    ) {
        Ok(out) => forward_process_output(&out, stdout, stderr),
        Err(err) => {
            drop(writeln!(stderr, "{}", err.message()));
            1
        }
    }
}

fn run_usb_launch(
    req: &SimctlLaunchRequest,
    real_udid: &str,
    ctx: &NitroShimRunContext<'_>,
    clean_env: &EnvSnapshot,
    stderr: &mut dyn Write,
) -> u8 {
    if let Ok(marker) = usb_marker_path(ctx, clean_env)
        && !marker.is_symlink()
        && marker.is_file()
    {
        drop(fs::remove_file(&marker));
        let msg = format!(
            "[xdev] built and installed on USB device {real_udid}; open the app on your device if it did not auto-launch.\n"
        );
        write_usb_launch_note(req.stdout_file.as_deref(), &msg, stderr);
        return 0;
    }

    let rewritten =
        rewrite_usb_launch_args(&req.launch_args, ctx.shim_env.advertise_host.as_deref());
    match attempt_usb_xtool_launch(clean_env, real_udid, &req.bundle_id, &rewritten) {
        Ok(msg) => {
            write_usb_launch_note(req.stdout_file.as_deref(), &msg, stderr);
            0
        }
        Err(msg) => {
            drop(writeln!(stderr, "{msg}"));
            1
        }
    }
}

fn attempt_usb_xtool_launch(
    clean_env: &EnvSnapshot,
    real_udid: &str,
    bundle_id: &str,
    launch_args: &[String],
) -> Result<String, String> {
    let probe = probe_toolchain(HostPlatform::Linux, clean_env);
    let Some(xtool_bin) = probe.xtool_bin.as_deref() else {
        return Ok(format!(
            "[xdev] note: xtool not found; open {bundle_id} manually on USB device {real_udid}.\n"
        ));
    };
    let swift_path = probe.swift_bin.as_deref().map_or_else(
        || clean_env.path.clone(),
        |swift| prepend_swift_path(swift, &clean_env.path),
    );
    let launch_bundle_id = resolve_xtool_bundle_identifier(xtool_bin, bundle_id, &swift_path);
    let arg_refs: Vec<&str> = launch_args.iter().map(String::as_str).collect();
    let note = match launch_usb_app_with_fallback(&UsbLaunchRequest::new(
        xtool_bin,
        &launch_bundle_id,
        &DeviceSelector::Named(real_udid.to_owned()),
        &swift_path,
        &arg_refs,
        clean_env,
    )) {
        UsbLaunchOutcome::Launched => {
            format!("[xdev] launched {launch_bundle_id} on USB device {real_udid}.\n")
        }
        UsbLaunchOutcome::AppNotFound => {
            return Err(format!(
                "[xdev] Could not find {launch_bundle_id} on the device. Install the app and try again."
            ));
        }
        UsbLaunchOutcome::UnavailableExpected => {
            format!(
                "[xdev] note: automatic USB launch unavailable for {real_udid}; open the app on your device.\n"
            )
        }
        UsbLaunchOutcome::UnavailableWithGuidance(guidance) => {
            format!(
                "[xdev] note: automatic USB launch unavailable for {real_udid}; open the app on your device.\n[xdev] hint: {guidance}\n"
            )
        }
        UsbLaunchOutcome::FailedUnexpected(detail) => {
            format!(
                "[xdev] warning: automatic USB launch failed ({detail}); open the app on your device.\n"
            )
        }
    };
    Ok(note)
}

fn rewrite_usb_launch_args(launch_args: &[String], advertise_host: Option<&str>) -> Vec<String> {
    let host = advertise_host
        .map(str::trim)
        .filter(|h| !h.is_empty() && *h != "localhost");
    let mut out = Vec::with_capacity(launch_args.len());
    let mut idx = 0usize;
    while let Some(arg) = launch_args.get(idx) {
        if arg == "-NitroUIDevServerURL"
            && let Some(url) = launch_args.get(idx + 1)
        {
            out.push(arg.clone());
            let next_url = host
                .and_then(|h| rewrite_dev_server_url(url, h))
                .unwrap_or_else(|| url.clone());
            out.push(next_url);
            idx += 2;
            continue;
        }
        out.push(arg.clone());
        idx += 1;
    }
    out
}

fn rewrite_dev_server_url(url: &str, host: &str) -> Option<String> {
    let rest = url
        .strip_prefix("http://localhost")
        .or_else(|| url.strip_prefix("http://127.0.0.1"))?;
    if rest.is_empty() || rest.starts_with(':') || rest.starts_with('/') {
        Some(format!("http://{host}{rest}"))
    } else {
        None
    }
}

fn write_usb_launch_note(stdout_file: Option<&Path>, message: &str, stderr: &mut dyn Write) {
    if let Some(path) = stdout_file
        && !fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
        && let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path)
        && file.write_all(message.as_bytes()).is_ok()
        && file.flush().is_ok()
    {
        return;
    }
    drop(stderr.write_all(message.as_bytes()));
    drop(stderr.flush());
}

fn usb_marker_path(
    ctx: &NitroShimRunContext<'_>,
    clean_env: &EnvSnapshot,
) -> Result<PathBuf, XdevError> {
    let root = SafeOutputRoot::open_or_create(&resolve_shim_build_root(ctx, clean_env))?;
    let rt_root = root.open_subdir(Path::new(NITRO_RUNTIME_SUBDIR))?;
    rt_root.assert_contained(Path::new(LAST_USB_INSTALL_MARKER))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct XcodebuildShimRequest {
    scheme: String,
    configuration: &'static str,
    destination_udid: Option<String>,
    derived_data: PathBuf,
}

fn parse_xcodebuild_shim_args(args: &[String]) -> Result<XcodebuildShimRequest, String> {
    let mut scheme = None;
    let mut configuration = "Debug";
    let mut destination_udid = None;
    let mut derived_data = None;
    let mut idx = 0usize;

    while let Some(tok) = args.get(idx) {
        match tok.as_str() {
            "-scheme" => {
                scheme = Some(require_flag_val(args.get(idx + 1), "-scheme")?);
                idx += 2;
            }
            "-configuration" => {
                let raw = require_flag_val(args.get(idx + 1), "-configuration")?;
                configuration = parse_xcode_config(&raw)?;
                idx += 2;
            }
            "-destination" => {
                let raw = require_flag_val(args.get(idx + 1), "-destination")?;
                destination_udid = extract_destination_id(&raw);
                idx += 2;
            }
            "-derivedDataPath" => {
                let raw = require_flag_val(args.get(idx + 1), "-derivedDataPath")?;
                derived_data = Some(PathBuf::from(raw));
                idx += 2;
            }
            "-project" | "-workspace" | "-sdk" | "-arch" | "-jobs" | "-xcconfig"
            | "-resultBundlePath" => {
                idx += 2;
            }
            _ => {
                idx += 1;
            }
        }
    }

    let scheme = scheme.ok_or_else(|| "missing -scheme argument".to_owned())?;
    let derived_data =
        derived_data.ok_or_else(|| "missing -derivedDataPath argument".to_owned())?;
    Ok(XcodebuildShimRequest {
        scheme,
        configuration,
        destination_udid,
        derived_data,
    })
}

fn require_flag_val(val: Option<&String>, flag: &str) -> Result<String, String> {
    val.cloned()
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn parse_xcode_config(raw: &str) -> Result<&'static str, String> {
    if raw.eq_ignore_ascii_case("release") {
        Ok("Release")
    } else if raw.eq_ignore_ascii_case("debug") {
        Ok("Debug")
    } else {
        Err(format!("unsupported -configuration '{raw}'"))
    }
}

fn extract_destination_id(raw: &str) -> Option<String> {
    for part in raw.split(',') {
        if let Some(udid) = part.trim().strip_prefix("id=")
            && !udid.is_empty()
        {
            return Some(udid.to_owned());
        }
    }
    None
}

fn validate_xcodebuild_output(scheme: &str, out_app: &Path) -> Result<(), String> {
    if scheme.is_empty()
        || scheme.contains('/')
        || scheme.contains('\\')
        || scheme.contains("..")
        || validate_app_name(scheme).is_err()
    {
        return Err(format!("unsafe -scheme name '{scheme}'"));
    }
    let abs_out = std::path::absolute(out_app).map_err(|err| {
        format!(
            "invalid -derivedDataPath output {}: {err}",
            out_app.display()
        )
    })?;
    let has_parent_dir = out_app
        .components()
        .any(|part| part == Component::ParentDir);
    let touches_node_modules = out_app
        .components()
        .chain(abs_out.components())
        .any(|part| part.as_os_str() == "node_modules");
    let is_symlink = fs::symlink_metadata(out_app).is_ok_and(|meta| meta.file_type().is_symlink());
    if has_parent_dir || touches_node_modules || is_symlink {
        return Err(format!(
            "unsafe -derivedDataPath output destination: {}",
            out_app.display()
        ));
    }
    Ok(())
}

fn resolve_sim_arch_best_effort(udid: &str, clean_env: &EnvSnapshot) -> Option<&'static str> {
    let backend = SimctlBackend::discover(HostPlatform::Linux, clean_env).ok()?;
    let inventory = backend.list_inventory().ok()?;
    let resolved = resolve_sim_device(
        &inventory,
        &DeviceSelector::Named(udid.to_owned()),
        None,
        None,
    )
    .ok()?;
    match resolved.effective_arch {
        SimArch::X86_64 => Some("x86_64"),
        SimArch::Arm64 => Some("arm64"),
        SimArch::Universal => None,
    }
}

fn plan_xcodebuild_run_ios_args(
    req: &XcodebuildShimRequest,
    project_dir: &Path,
    port: u16,
    out_app: &Path,
    clean_env: &EnvSnapshot,
) -> (Vec<String>, Option<String>) {
    let mut args = vec![
        "run:ios".to_owned(),
        project_dir.to_string_lossy().into_owned(),
        "--configuration".to_owned(),
        req.configuration.to_owned(),
    ];
    let usb_udid = req
        .destination_udid
        .as_deref()
        .and_then(|udid| udid.strip_prefix(NITRO_USB_UDID_PREFIX))
        .map(str::to_owned);
    if let Some(real_udid) = &usb_udid {
        args.push("--device".to_owned());
        args.push(real_udid.clone());
    } else {
        args.push("--simulator".to_owned());
        if let Some(sim_udid) = &req.destination_udid {
            args.push("--device".to_owned());
            args.push(sim_udid.clone());
            if let Some(arch) = resolve_sim_arch_best_effort(sim_udid, clean_env) {
                args.push("--arch".to_owned());
                args.push(arch.to_owned());
            }
        }
        args.push("--no-install".to_owned());
    }
    args.push("--port".to_owned());
    args.push(port.to_string());
    args.push("--output".to_owned());
    args.push(out_app.to_string_lossy().into_owned());
    (args, usb_udid)
}

fn run_xcrun_xcodebuild_shim(
    args: &[String],
    ctx: &NitroShimRunContext<'_>,
    clean_env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let req = match parse_xcodebuild_shim_args(args) {
        Ok(val) => val,
        Err(msg) => {
            drop(writeln!(stderr, "xcrun xcodebuild: {msg}"));
            return 1;
        }
    };
    let out_app = req
        .derived_data
        .join("Build")
        .join("Products")
        .join(format!("{}-iphonesimulator", req.configuration))
        .join(format!("{}.app", req.scheme));
    if let Err(msg) = validate_xcodebuild_output(&req.scheme, &out_app) {
        drop(writeln!(stderr, "xcrun xcodebuild: {msg}"));
        return 1;
    }

    let Some(xdev_exe) = ctx
        .xdev_exe
        .map(Path::to_path_buf)
        .or_else(|| find_executable_in_env(clean_env, "xdev"))
    else {
        drop(writeln!(
            stderr,
            "xcrun xcodebuild: cannot locate xdev binary"
        ));
        return 1;
    };
    let project_dir = ctx.shim_env.project_dir.as_deref().unwrap_or(ctx.cwd);
    let port = ctx.shim_env.port.unwrap_or(DEFAULT_METRO_PORT);
    let (run_args, usb_udid) =
        plan_xcodebuild_run_ios_args(&req, project_dir, port, &out_app, clean_env);

    let output = Command::new(&xdev_exe)
        .args(&run_args)
        .current_dir(project_dir)
        .env_remove("XDEV_REMOTE_CACHE_TOKEN")
        .env_remove("XDEV_NITRO_SHIM_BASE_PATH")
        .env_remove("XDEV_NITRO_SHIM_PROJECT_DIR")
        .env_remove("XDEV_NITRO_SHIM_PORT")
        .env_remove("XDEV_NITRO_SHIM_BUILD_ROOT")
        .env_remove("XDEV_NITRO_SHIM_DEVICE")
        .env_remove("XDEV_NITRO_SHIM_ADVERTISE_HOST")
        .env("PATH", &clean_env.path)
        .stdin(Stdio::null())
        .output();

    match output {
        Ok(out) => {
            let code = forward_process_output(&out, stdout, stderr);
            if code == 0
                && let Some(real_udid) = usb_udid
                && let Err(err) = write_usb_install_marker(ctx, clean_env, &real_udid)
            {
                drop(writeln!(stderr, "warning: {}", err.message()));
            }
            code
        }
        Err(err) => {
            drop(writeln!(
                stderr,
                "xcrun xcodebuild: failed spawning xdev: {err}"
            ));
            1
        }
    }
}

fn write_usb_install_marker(
    ctx: &NitroShimRunContext<'_>,
    clean_env: &EnvSnapshot,
    real_udid: &str,
) -> Result<(), XdevError> {
    let root = SafeOutputRoot::open_or_create(&resolve_shim_build_root(ctx, clean_env))?;
    let rt_root = root.open_subdir(Path::new(NITRO_RUNTIME_SUBDIR))?;
    rt_root.write_if_changed(Path::new(LAST_USB_INSTALL_MARKER), real_udid.as_bytes())?;
    Ok(())
}

pub(crate) fn forward_process_output(
    out: &std::process::Output,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    drop(stdout.write_all(&out.stdout));
    drop(stdout.flush());
    drop(stderr.write_all(&out.stderr));
    drop(stderr.flush());
    out.status
        .code()
        .and_then(|c| u8::try_from(c).ok())
        .unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn test_env(dir: &Path, bin_dir: Option<&Path>) -> EnvSnapshot {
        EnvSnapshot {
            path: bin_dir.map_or_else(String::new, |b| b.to_string_lossy().into_owned()),
            usbmuxd_socket_address: Some(dir.join("absent.sock").to_string_lossy().into_owned()),
            xdev_build_dir: Some(dir.join("build")),
            ..EnvSnapshot::default()
        }
    }

    fn write_exec(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        #[cfg(unix)]
        crate::test_support::make_executable(path).unwrap();
    }

    struct FailPipe;

    impl Write for FailPipe {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn prepares_isolated_nitro_dev_shims_with_expected_env() {
        let dir = TempDir::new().unwrap();
        let proj = dir.path().join("proj");
        fs::create_dir_all(&proj).unwrap();
        let env = test_env(dir.path(), Some(Path::new("/usr/bin")));
        let xdev = dir.path().join("xdev-bin");

        let overrides =
            prepare_nitro_dev_shims(&proj, 8081, "auto", "192.168.1.20", &xdev, &env).unwrap();

        let shim_dir = resolve_abs_path(&dir.path().join("build/shims/nitro-dev"));
        for name in ["xcrun", "plutil", "xcode-select", "open"] {
            let shim_path = shim_dir.join(name);
            assert!(shim_path.is_file());
            assert!(
                fs::read_to_string(shim_path)
                    .unwrap()
                    .contains("__nitro-shim")
            );
        }
        assert!(overrides["PATH"].starts_with(&format!("{}:/usr/bin", shim_dir.display())));
        assert_eq!(overrides["XDEV_NITRO_SHIM_BASE_PATH"], "/usr/bin");
        assert_eq!(overrides["XDEV_NITRO_SHIM_PORT"], "8081");
        assert_eq!(overrides["XDEV_NITRO_SHIM_DEVICE"], "auto");
        assert_eq!(overrides["XDEV_NITRO_SHIM_ADVERTISE_HOST"], "192.168.1.20");
    }

    fn write_sample_plists(dir: &Path) -> (PathBuf, PathBuf) {
        let xml_plist = dir.join("xml.plist");
        fs::write(
            &xml_plist,
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\
             <key>CFBundleIdentifier</key><string>dev.nitro.app</string>\
             <key>Nested</key><dict><key>Flag</key><true/></dict>\
             </dict></plist>\n",
        )
        .unwrap();
        let bin_plist = dir.join("bin.plist");
        plist::Value::from_file(&xml_plist)
            .unwrap()
            .to_file_binary(&bin_plist)
            .unwrap();
        (xml_plist, bin_plist)
    }

    #[test]
    fn plutil_converts_and_rejects_invalid_actions_without_damaging_input() {
        let dir = TempDir::new().unwrap();
        let (input, output) = write_sample_plists(dir.path());
        let original = fs::read(&input).unwrap();
        let run = |args: &[&str]| {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
            args.push(input.display().to_string());
            let code = run_plutil_shim(&args, &mut stdout, &mut stderr);
            (code, stdout, stderr)
        };
        for bad in [
            &["-convert", "invalid"][..],
            &["-lint", "-convert", "json"],
            &["-convert", "raw"],
        ] {
            assert_eq!(run(bad).0, 1);
            assert_eq!(fs::read(&input).unwrap(), original);
        }
        assert_eq!(run(&["-lint"]).0, 0);
        let (code, stdout, stderr) = run(&["-convert", "json", "-o", "-"]);
        assert_eq!(code, 0, "{stderr:?}");
        assert!(serde_json::from_slice::<serde_json::Value>(&stdout).is_ok());
        assert_eq!(
            run(&["-convert", "xml1", "-o", output.to_str().unwrap()]).0,
            0
        );
        assert!(fs::read(output).unwrap().starts_with(b"<?xml"));
        assert_eq!(run(&["-convert", "binary1"]).0, 0);
        assert!(fs::read(&input).unwrap().starts_with(b"bplist"));
        fs::write(&input, b"garbage").unwrap();
        assert_eq!(run(&["-lint"]).0, 1);
        assert_eq!(run(&["-convert", "xml1"]).0, 1);
        assert_eq!(fs::read(input).unwrap(), b"garbage");
    }

    #[test]
    fn plutil_extracts_xml_and_binary_dotted_keys_and_rejects_missing() {
        let dir = TempDir::new().unwrap();
        let (xml_plist, bin_plist) = write_sample_plists(dir.path());
        let env = test_env(dir.path(), None);
        let shim_env = NitroShimEnv::default();
        let ctx = NitroShimRunContext {
            cwd: dir.path(),
            env: &env,
            shim_env: &shim_env,
            xdev_exe: None,
        };

        let run_extract = |key: &str, path: &Path| {
            let mut out = Vec::new();
            let code = run_nitro_shim(
                "plutil",
                &[
                    "-extract".to_owned(),
                    key.to_owned(),
                    "raw".to_owned(),
                    "-o".to_owned(),
                    "-".to_owned(),
                    path.to_string_lossy().into_owned(),
                ],
                &ctx,
                &mut out,
                &mut Vec::new(),
            );
            (code, String::from_utf8(out).unwrap())
        };

        assert_eq!(
            run_extract("CFBundleIdentifier", &xml_plist),
            (0, "dev.nitro.app\n".to_owned())
        );
        assert_eq!(
            run_extract("Nested.Flag", &bin_plist),
            (0, "true\n".to_owned())
        );
        assert_eq!(run_extract("DoesNotExist", &xml_plist).0, 1);
    }

    #[test]
    fn xcode_select_and_open_return_cleanly() {
        let dir = TempDir::new().unwrap();
        let env = test_env(dir.path(), None);
        let shim_env = NitroShimEnv {
            build_root: Some(dir.path().join("build")),
            ..NitroShimEnv::default()
        };
        let ctx = NitroShimRunContext {
            cwd: dir.path(),
            env: &env,
            shim_env: &shim_env,
            xdev_exe: None,
        };

        let mut out = Vec::new();
        assert_eq!(
            run_nitro_shim(
                "xcode-select",
                &["-p".to_owned()],
                &ctx,
                &mut out,
                &mut Vec::new()
            ),
            0
        );
        assert_eq!(
            String::from_utf8(out).unwrap().trim(),
            dir.path()
                .join("build/shims/nitro-dev/Developer")
                .to_string_lossy()
        );
        assert_eq!(
            run_nitro_shim(
                "open",
                &["-a".to_owned(), "Simulator.app".to_owned()],
                &ctx,
                &mut Vec::new(),
                &mut Vec::new(),
            ),
            0
        );
    }

    fn simctl_list_fixture(dir: &Path) -> (EnvSnapshot, Vec<UsbDevice>, Vec<String>) {
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let simctl = bin.join("simctl");
        write_exec(
            &simctl,
            "#!/bin/sh\necho '{\"devices\":{\"com.apple.CoreSimulator.SimRuntime.iOS-26-5\":[{\"name\":\"iPhone 17e\",\"udid\":\"SIM-UDID-1\",\"state\":\"Booted\",\"isAvailable\":true}]}}'\n",
        );
        let mut clean = test_env(dir, Some(&bin));
        clean.xtoolbox_simctl = Some(simctl);
        let usb = vec![UsbDevice {
            device_id: 7,
            udid: "00008132-TESTIPAD".to_owned(),
            connection_type: "USB".to_owned(),
            product_id: None,
        }];
        let list_args = vec![
            "list".to_owned(),
            "devices".to_owned(),
            "available".to_owned(),
            "--json".to_owned(),
        ];
        (clean, usb, list_args)
    }

    #[test]
    fn simctl_list_prefers_explicit_usb_then_simulator_when_auto() {
        let dir = TempDir::new().unwrap();
        let (clean, usb, list_args) = simctl_list_fixture(dir.path());
        let mut shim_env = NitroShimEnv {
            device_hint: Some("00008132-testipad".to_owned()),
            ..NitroShimEnv::default()
        };
        let ctx_usb = NitroShimRunContext {
            cwd: dir.path(),
            env: &clean,
            shim_env: &shim_env,
            xdev_exe: None,
        };
        let mut out = Vec::new();
        assert_eq!(
            run_simctl_list_with_usb(
                &list_args,
                &ctx_usb,
                &clean,
                &usb,
                &mut out,
                &mut Vec::new()
            ),
            0
        );
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        let dev = &parsed["devices"]["com.apple.CoreSimulator.SimRuntime.xdev-usb"][0];
        assert_eq!(dev["udid"], "xdev-usb:00008132-TESTIPAD");
        assert!(dev["name"].as_str().unwrap().starts_with("iPhone"));

        shim_env.device_hint = Some("auto".to_owned());
        let ctx_auto = NitroShimRunContext {
            cwd: dir.path(),
            env: &clean,
            shim_env: &shim_env,
            xdev_exe: None,
        };
        let mut sim_out = Vec::new();
        assert_eq!(
            run_simctl_list_with_usb(
                &list_args,
                &ctx_auto,
                &clean,
                &usb,
                &mut sim_out,
                &mut Vec::new()
            ),
            0
        );
        assert!(String::from_utf8(sim_out).unwrap().contains("SIM-UDID-1"));
    }

    fn str_args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn simctl_list_falls_back_to_usb_and_rejects_forced_simulator() {
        let dir = TempDir::new().unwrap();
        let (_, usb, list_args) = simctl_list_fixture(dir.path());
        let mut no_sim_env = test_env(dir.path(), None);
        no_sim_env.xtoolbox_simctl = Some(dir.path().join("missing-simctl"));
        let run_hint = |hint: &str, devs: &[UsbDevice]| {
            let shim_env = NitroShimEnv {
                device_hint: Some(hint.to_owned()),
                ..NitroShimEnv::default()
            };
            let ctx = NitroShimRunContext {
                cwd: dir.path(),
                env: &no_sim_env,
                shim_env: &shim_env,
                xdev_exe: None,
            };
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code =
                run_simctl_list_with_usb(&list_args, &ctx, &no_sim_env, devs, &mut out, &mut err);
            (
                code,
                String::from_utf8(out).unwrap(),
                String::from_utf8(err).unwrap(),
            )
        };

        let (c1, o1, _) = run_hint("auto", &usb);
        assert_eq!(c1, 0);
        assert!(o1.contains("xdev-usb:00008132-TESTIPAD"));
        let (c2, _, e2) = run_hint("simulator", &usb);
        assert_eq!(c2, 1);
        assert!(e2.contains("no available iPhone simulator"));
        let (c3, _, e3) = run_hint("auto", &[]);
        assert_eq!(c3, 1);
        assert!(e3.contains("no available iOS simulator or connected USB"));
    }

    fn write_xcodebuild_mocks(dir: &Path) -> (PathBuf, PathBuf, EnvSnapshot) {
        let args_log = dir.join("xdev.args");
        let mock_xdev = dir.join("mock-xdev");
        write_exec(
            &mock_xdev,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\n",
                shell_single_quote(&args_log.to_string_lossy())
            ),
        );
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let mock_simctl = bin.join("simctl");
        write_exec(
            &mock_simctl,
            "#!/bin/sh\nprintf '{\"runtimes\":[{\"identifier\":\"com.apple.CoreSimulator.SimRuntime.iOS-26-5\",\"name\":\"iOS 26.5\",\"version\":\"26.5\",\"platform\":\"iOS\",\"isAvailable\":true,\"supportedArchitectures\":[\"x86_64\"]}],\"devices\":{\"com.apple.CoreSimulator.SimRuntime.iOS-26-5\":[{\"name\":\"iPhone 17e\",\"udid\":\"SIM-42\",\"state\":\"Shutdown\",\"isAvailable\":true}]}}\\n'\n",
        );
        let mut env = test_env(dir, Some(&bin));
        env.xtoolbox_simctl = Some(mock_simctl);
        (mock_xdev, args_log, env)
    }

    #[test]
    fn xcodebuild_plans_usb_and_sim_invocations_and_writes_marker() {
        let dir = TempDir::new().unwrap();
        let proj = dir.path().join("app");
        fs::create_dir_all(&proj).unwrap();
        let derived = proj.join(".nitro/ios");
        let build_root = dir.path().join("build");
        let (mock_xdev, args_log, env) = write_xcodebuild_mocks(dir.path());
        let shim_env = NitroShimEnv {
            base_path: Some(env.path.clone()),
            project_dir: Some(proj.clone()),
            port: Some(8082),
            build_root: Some(build_root.clone()),
            device_hint: Some("auto".to_owned()),
            advertise_host: Some("192.168.1.99".to_owned()),
        };
        let ctx = NitroShimRunContext {
            cwd: &proj,
            env: &env,
            shim_env: &shim_env,
            xdev_exe: Some(&mock_xdev),
        };

        let mut err = Vec::new();
        let run_build = |dest: &str, stderr: &mut Vec<u8>| {
            run_nitro_shim(
                "xcrun",
                &[
                    "xcodebuild".to_owned(),
                    "-scheme".to_owned(),
                    "NitroUI Example".to_owned(),
                    "-configuration".to_owned(),
                    "Debug".to_owned(),
                    "-destination".to_owned(),
                    dest.to_owned(),
                    "-derivedDataPath".to_owned(),
                    derived.to_string_lossy().into_owned(),
                    "build".to_owned(),
                ],
                &ctx,
                &mut Vec::new(),
                stderr,
            )
        };
        assert_eq!(
            run_build("id=xdev-usb:USB-99", &mut err),
            0,
            "{}",
            String::from_utf8_lossy(&err)
        );
        assert!(
            build_root
                .join("nitro-dev-runtime/last-usb-install")
                .is_file()
        );
        assert_eq!(run_build("platform=iOS Simulator,id=SIM-42", &mut err), 0);

        let lines: Vec<String> = fs::read_to_string(&args_log)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert!(
            lines[0].contains("--device USB-99")
                && !lines[0].contains("--no-bundler")
                && lines[0].contains("--port 8082")
        );
        assert!(lines[1].contains("--simulator --device SIM-42 --arch x86_64 --no-install"));
    }

    #[test]
    fn xcodebuild_rejects_unsafe_scheme_and_node_modules_derived_data() {
        let dir = TempDir::new().unwrap();
        let proj = dir.path().join("app");
        fs::create_dir_all(&proj).unwrap();
        let env = test_env(dir.path(), None);
        let shim_env = NitroShimEnv::default();
        let ctx = NitroShimRunContext {
            cwd: &proj,
            env: &env,
            shim_env: &shim_env,
            xdev_exe: None,
        };
        assert_eq!(
            run_nitro_shim(
                "xcrun",
                &[
                    "xcodebuild".to_owned(),
                    "-scheme".to_owned(),
                    "../Evil".to_owned(),
                    "-derivedDataPath".to_owned(),
                    proj.join(".nitro/ios").to_string_lossy().into_owned(),
                ],
                &ctx,
                &mut Vec::new(),
                &mut Vec::new(),
            ),
            1
        );
        assert_eq!(
            run_nitro_shim(
                "xcrun",
                &[
                    "xcodebuild".to_owned(),
                    "-scheme".to_owned(),
                    "Demo".to_owned(),
                    "-derivedDataPath".to_owned(),
                    proj.join("node_modules/bad").to_string_lossy().into_owned(),
                ],
                &ctx,
                &mut Vec::new(),
                &mut Vec::new(),
            ),
            1
        );
    }

    fn simctl_exec_fixture(dir: &Path) -> (PathBuf, PathBuf, EnvSnapshot, NitroShimEnv) {
        let build_root = dir.join("build");
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let calls = dir.join("simctl.calls");
        let mock_simctl = bin.join("simctl");
        write_exec(
            &mock_simctl,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nif [ \"$1\" = \"get_app_container\" ]; then echo {}; exit 0; fi\n",
                shell_single_quote(&calls.to_string_lossy()),
                shell_single_quote(&dir.join("sim-data").to_string_lossy())
            ),
        );
        let mut env = test_env(dir, Some(&bin));
        env.xtoolbox_simctl = Some(mock_simctl);
        let shim_env = NitroShimEnv {
            base_path: Some(env.path.clone()),
            build_root: Some(build_root.clone()),
            advertise_host: Some("192.168.1.77".to_owned()),
            ..NitroShimEnv::default()
        };
        (build_root, calls, env, shim_env)
    }

    #[test]
    fn simctl_usb_install_failure_reports_the_fix_and_log() {
        let dir = TempDir::new().unwrap();
        let (build_root, _, env, shim_env) = simctl_exec_fixture(dir.path());
        write_exec(
            &dir.path().join("bin/xtool"),
            "#!/bin/sh\nif [ \"$1\" = install ]; then echo 'Error: Not logged in' >&2; exit 1; fi\necho 'xtool 1.26.0'\n",
        );
        let ctx = NitroShimRunContext {
            cwd: dir.path(),
            env: &env,
            shim_env: &shim_env,
            xdev_exe: None,
        };
        let mut err = Vec::new();
        let inst = str_args(&["simctl", "install", "xdev-usb:USB-1", "/tmp/Fake.app"]);
        assert_eq!(
            run_nitro_shim("xcrun", &inst, &ctx, &mut Vec::new(), &mut err),
            1
        );
        let err = String::from_utf8(err).unwrap();
        assert!(err.contains("`xtoolbox xtool auth login`"), "{err}");
        assert!(build_root.join("logs/xtool-install.log").is_file());
    }

    #[test]
    fn usb_launch_restriction_note_explains_the_fix() {
        let dir = TempDir::new().unwrap();
        let (_, _, env, _) = simctl_exec_fixture(dir.path());
        write_exec(
            &dir.path().join("bin/xtool"),
            "#!/bin/sh\necho 'xtool 1.26.0'\n",
        );
        let msg = attempt_usb_xtool_launch(&env, "USB-1", "dev.nitro.app", &[]).unwrap();
        assert!(msg.contains("open the app on your device"), "{msg}");
        assert!(
            msg.contains("[xdev] hint: could not connect to `usbmuxd`"),
            "{msg}"
        );
    }

    #[test]
    fn simctl_usb_install_container_launch_and_url_rewrite_work() {
        let dir = TempDir::new().unwrap();
        let (build_root, _, env, shim_env) = simctl_exec_fixture(dir.path());
        let ctx = NitroShimRunContext {
            cwd: dir.path(),
            env: &env,
            shim_env: &shim_env,
            xdev_exe: None,
        };
        write_usb_install_marker(&ctx, &env, "USB-1").unwrap();
        let inst = str_args(&["simctl", "install", "xdev-usb:USB-1", "/tmp/Fake.app"]);
        assert_eq!(
            run_nitro_shim("xcrun", &inst, &ctx, &mut Vec::new(), &mut Vec::new()),
            0
        );

        let mut cont_out = Vec::new();
        let cont = str_args(&[
            "simctl",
            "get_app_container",
            "xdev-usb:USB-1",
            "dev.nitro.app",
            "data",
        ]);
        assert_eq!(
            run_nitro_shim("xcrun", &cont, &ctx, &mut cont_out, &mut Vec::new()),
            0
        );
        let log_file =
            PathBuf::from(String::from_utf8(cont_out).unwrap().trim()).join("tmp/nitro-ui.log");
        assert!(log_file.parent().unwrap().is_dir());

        let stdout_flag = format!("--stdout={}", log_file.display());
        let launch = str_args(&[
            "simctl",
            "launch",
            "--terminate-running-process",
            &stdout_flag,
            "xdev-usb:USB-1",
            "dev.nitro.app",
        ]);
        assert_eq!(
            run_nitro_shim("xcrun", &launch, &ctx, &mut Vec::new(), &mut Vec::new()),
            0
        );
        assert!(
            !build_root
                .join("nitro-dev-runtime/last-usb-install")
                .exists()
        );
        assert!(
            fs::read_to_string(&log_file)
                .unwrap()
                .contains("USB device USB-1")
        );

        let rewritten = rewrite_usb_launch_args(
            &str_args(&["-NitroUIDevServerURL", "http://localhost:8081"]),
            shim_env.advertise_host.as_deref(),
        );
        assert_eq!(rewritten[1], "http://192.168.1.77:8081");
    }

    #[test]
    fn simctl_simulator_container_creates_tmp_and_launch_strips_macos_flags() {
        let dir = TempDir::new().unwrap();
        let (_, calls, env, shim_env) = simctl_exec_fixture(dir.path());
        let ctx = NitroShimRunContext {
            cwd: dir.path(),
            env: &env,
            shim_env: &shim_env,
            xdev_exe: None,
        };
        assert_eq!(
            run_nitro_shim(
                "xcrun",
                &[
                    "simctl".to_owned(),
                    "get_app_container".to_owned(),
                    "SIM-1".to_owned(),
                    "dev.nitro.app".to_owned(),
                    "data".to_owned()
                ],
                &ctx,
                &mut Vec::new(),
                &mut Vec::new(),
            ),
            0
        );
        assert!(dir.path().join("sim-data/tmp").is_dir());
        assert_eq!(
            run_nitro_shim(
                "xcrun",
                &[
                    "simctl".to_owned(),
                    "launch".to_owned(),
                    "--terminate-running-process".to_owned(),
                    "--stdout=/tmp/ignored".to_owned(),
                    "--stderr=/tmp/ignored".to_owned(),
                    "SIM-1".to_owned(),
                    "dev.nitro.app".to_owned(),
                    "-NitroUIDevServerURL".to_owned(),
                    "http://localhost:8081".to_owned(),
                ],
                &ctx,
                &mut Vec::new(),
                &mut Vec::new(),
            ),
            0
        );
        let sim_calls = fs::read_to_string(&calls).unwrap();
        assert!(sim_calls.contains("terminate SIM-1 dev.nitro.app"));
        assert!(
            sim_calls
                .contains("launch SIM-1 dev.nitro.app -NitroUIDevServerURL http://localhost:8081")
        );
        assert!(!sim_calls.contains("--terminate-running-process"));
    }

    #[test]
    fn heartbeat_and_spawn_emit_banner_and_stop_cleanly() {
        let mut buf = Vec::new();
        assert_eq!(stream_log_heartbeat(&mut buf, Duration::ZERO, Some(3)), 0);
        assert_eq!(buf, b"\n\n\n");
        let mut fail = FailPipe;
        assert_eq!(stream_log_heartbeat(&mut fail, Duration::ZERO, None), 0);
    }

    #[cfg(unix)]
    #[test]
    fn simctl_list_fails_fast_on_unmatched_explicit_hint() {
        let dir = TempDir::new().unwrap();
        let (clean, usb, list_args) = simctl_list_fixture(dir.path());
        let no_sim_env = EnvSnapshot {
            path: String::new(),
            xtoolbox_simctl: None,
            ..clean.clone()
        };

        let bad_hint_env = NitroShimEnv {
            device_hint: Some("NonExistentPhone".to_owned()),
            ..NitroShimEnv::default()
        };
        let mut bad_out = Vec::new();
        let mut bad_err = Vec::new();
        let code_bad = run_simctl_list_with_usb(
            &list_args,
            &NitroShimRunContext {
                cwd: dir.path(),
                env: &clean,
                shim_env: &bad_hint_env,
                xdev_exe: None,
            },
            &clean,
            &usb,
            &mut bad_out,
            &mut bad_err,
        );
        assert_eq!(code_bad, 1);
        assert_eq!(bad_out, [] as [u8; 0]);
        let bad_err_s = String::from_utf8(bad_err).unwrap();
        assert!(bad_err_s.contains("NonExistentPhone"), "{bad_err_s}");
        assert!(bad_err_s.contains("SIM-UDID-1"), "{bad_err_s}");
        assert!(bad_err_s.contains("00008132-TESTIPAD"), "{bad_err_s}");

        let mut missing_sim_err = Vec::new();
        let code_missing_sim = run_simctl_list_with_usb(
            &list_args,
            &NitroShimRunContext {
                cwd: dir.path(),
                env: &no_sim_env,
                shim_env: &bad_hint_env,
                xdev_exe: None,
            },
            &no_sim_env,
            &usb,
            &mut Vec::new(),
            &mut missing_sim_err,
        );
        assert_eq!(code_missing_sim, 1);
        let missing_err_s = String::from_utf8(missing_sim_err).unwrap();
        assert!(
            missing_err_s.contains("00008132-TESTIPAD"),
            "{missing_err_s}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn simctl_list_warns_on_auto_simctl_failure_and_logs_selected_target() {
        let dir = TempDir::new().unwrap();
        let (clean, usb, list_args) = simctl_list_fixture(dir.path());
        let no_sim_env = EnvSnapshot {
            path: String::new(),
            xtoolbox_simctl: None,
            ..clean.clone()
        };
        let auto_shim = NitroShimEnv {
            device_hint: Some("auto".to_owned()),
            ..NitroShimEnv::default()
        };
        let mut warn_err = Vec::new();
        let mut warn_out = Vec::new();
        let code_auto = run_simctl_list_with_usb(
            &list_args,
            &NitroShimRunContext {
                cwd: dir.path(),
                env: &no_sim_env,
                shim_env: &auto_shim,
                xdev_exe: None,
            },
            &no_sim_env,
            &usb,
            &mut warn_out,
            &mut warn_err,
        );
        assert_eq!(code_auto, 0);
        let warn_s = String::from_utf8(warn_err).unwrap();
        assert!(warn_s.contains("warning:"), "{warn_s}");
        assert!(
            warn_s.contains("Using USB device 00008132-TESTIPAD"),
            "{warn_s}"
        );

        let mut sim_err = Vec::new();
        let code_sim = run_simctl_list_with_usb(
            &list_args,
            &NitroShimRunContext {
                cwd: dir.path(),
                env: &clean,
                shim_env: &auto_shim,
                xdev_exe: None,
            },
            &clean,
            &usb,
            &mut Vec::new(),
            &mut sim_err,
        );
        assert_eq!(code_sim, 0);
        let sim_s = String::from_utf8(sim_err).unwrap();
        assert!(
            sim_s.contains("Using simulator \"iPhone 17e\" (SIM-UDID-1)"),
            "{sim_s}"
        );
    }
}
