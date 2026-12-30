//! Isolated Linux dev-server iOS bridge for Expo CLI (`i` and `shift+i` shortcuts).
//!
//! When `xdev` launches an Expo dev server on Linux, it materializes a small `CommonJS` preload
//! script strictly inside `<build_root>/shims/expo-dev/` without mutating `node_modules/` or
//! altering `PATH`, and passes `node -r <preload> node_modules/expo/bin/cli ...`.
//! Pressing `i` or `shift+i` in Expo's interactive terminal UI routes through `xdev __expo-shim`
//! to list simulators (`SimctlBackend`) and attached USB devices (`usbmuxd`), boot or reuse
//! simulators, open deep links, or launch custom dev clients on physical USB devices via `xtool`.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use xdev_core::error::XdevError;
use xdev_core::model::{DeviceSelector, HostPlatform};
use xdev_core::overlay::SafeOutputRoot;
use xdev_core::simctl::{SimctlExitClass, args_boot, args_launch, args_openurl};

use crate::build_common::{
    UsbLaunchOutcome, prepend_swift_path, probe_usb_devices_best_effort, resolve_build_root,
    resolve_xtool_bundle_identifier,
};
use crate::nitro_shim::{exec_simctl_backend, forward_process_output, resolve_abs_path};
use crate::simctl::SimctlBackend;
use crate::toolchain::{EnvSnapshot, probe_toolchain};
use crate::usb_launch::{UsbLaunchRequest, launch_usb_app_with_fallback};
use crate::usbmux::UsbDevice;

/// Synthetic `UDID` prefix identifying a USB-attached iOS device in Expo shim device lists.
pub const EXPO_USB_UDID_PREFIX: &str = "xdev-usb:";

const EXPO_GO_BUNDLE_ID: &str = "host.exp.Exponent";
const EXPO_DEV_SHIMS_SUBDIR: &str = "expo-dev";
const EXPO_BRIDGE_FILENAME: &str = "expo-ios-bridge.cjs";
const USB_RUNTIME_KEY: &str = "com.apple.CoreSimulator.SimRuntime.iOS-USB";
const EXPO_IOS_BRIDGE_CJS: &str = include_str!("expo_ios_bridge.cjs");

/// Environment variables passed into `xdev __expo-shim` invocations.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExpoShimEnv {
    /// Expo project root directory configured for the dev server.
    pub project_dir: Option<PathBuf>,
    /// Dev server TCP port (defaults to `8081`).
    pub port: Option<u16>,
    /// Optional target hint (`"auto"`, `"simulator"`, or device name / `UDID`).
    pub device_hint: Option<String>,
    /// Host IP/hostname advertised to physical devices on the LAN.
    pub advertise_host: Option<String>,
}

/// Explicit process inputs required to execute one `xdev __expo-shim` invocation.
#[derive(Debug)]
pub struct ExpoShimRunContext<'a> {
    /// Working directory of the shim subprocess.
    pub cwd: &'a Path,
    /// Captured host environment snapshot.
    pub env: &'a EnvSnapshot,
    /// Expo shim metadata variables passed from the dev server.
    pub shim_env: &'a ExpoShimEnv,
}

/// Materialized Linux Expo dev-server preload bridge and environment variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedExpoDevShim {
    /// Contained path to `<build_root>/shims/expo-dev/expo-ios-bridge.cjs`.
    pub preload_script: PathBuf,
    /// Environment variables required by the `CommonJS` preload bridge.
    pub env_overrides: BTreeMap<String, String>,
}

/// Materializes `expo-ios-bridge.cjs` strictly inside `<build_root>/shims/expo-dev/`
/// and returns the preload path and environment variables for `node`.
///
/// # Errors
///
/// Returns [`XdevError`] if creating the shim directory or writing the preload script fails.
pub fn prepare_expo_dev_shims(
    project_dir: &Path,
    port: u16,
    device_hint: &str,
    advertise_host: &str,
    xdev_exe: &Path,
    env: &EnvSnapshot,
) -> Result<PreparedExpoDevShim, XdevError> {
    let build_root = resolve_build_root(project_dir, env);
    let root = SafeOutputRoot::open_or_create(&build_root)?;
    let shims_parent = root.open_subdir(Path::new("shims"))?;
    let shim_root = shims_parent.open_subdir(Path::new(EXPO_DEV_SHIMS_SUBDIR))?;
    let bridge_rel = Path::new(EXPO_BRIDGE_FILENAME);
    shim_root.write_if_changed(bridge_rel, EXPO_IOS_BRIDGE_CJS.as_bytes())?;

    let preload_script = shim_root.assert_contained(bridge_rel)?;
    let abs_project = resolve_abs_path(project_dir);
    let env_overrides = BTreeMap::from([
        (
            "XDEV_EXPO_SHIM_BIN".to_owned(),
            xdev_exe.to_string_lossy().into_owned(),
        ),
        (
            "XDEV_EXPO_SHIM_PROJECT_DIR".to_owned(),
            abs_project.to_string_lossy().into_owned(),
        ),
        ("XDEV_EXPO_SHIM_PORT".to_owned(), port.to_string()),
        ("XDEV_EXPO_SHIM_DEVICE".to_owned(), device_hint.to_owned()),
        (
            "XDEV_EXPO_SHIM_ADVERTISE_HOST".to_owned(),
            advertise_host.to_owned(),
        ),
    ]);

    Ok(PreparedExpoDevShim {
        preload_script,
        env_overrides,
    })
}

/// Dispatches `xdev __expo-shim <subcmd> [args...]` on Linux.
pub fn run_expo_shim(
    subcmd: &str,
    args: &[String],
    ctx: &ExpoShimRunContext<'_>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    match subcmd {
        "list-devices" => run_list_devices(ctx, stdout, stderr),
        "simctl" => run_expo_simctl(args, ctx, stdout, stderr),
        "open-url" => run_expo_open_url(args, ctx.env, stdout, stderr),
        "launch-app" => run_expo_launch_app(args, ctx.env, stdout, stderr),
        unknown => {
            drop(writeln!(
                stderr,
                "xdev __expo-shim: unknown subcommand '{unknown}'"
            ));
            1
        }
    }
}

fn run_list_devices(
    ctx: &ExpoShimRunContext<'_>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let usb_devices = probe_usb_devices_best_effort(ctx.env);
    let payload = build_merged_device_inventory(ctx, &usb_devices);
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
        Err(err) => {
            drop(writeln!(stderr, "xdev __expo-shim list-devices: {err}"));
            1
        }
    }
}

fn build_merged_device_inventory(ctx: &ExpoShimRunContext<'_>, usb_devices: &[UsbDevice]) -> Value {
    let mut devices_map = Map::new();
    let list_args = ["list".to_owned(), "devices".to_owned(), "--json".to_owned()];
    if let Ok(backend) = SimctlBackend::discover(HostPlatform::Linux, ctx.env)
        && let Ok(out) = exec_simctl_backend(&backend, &list_args, ctx.env)
        && out.status.success()
        && let Ok(parsed) = serde_json::from_slice::<Value>(&out.stdout)
        && let Some(sim_devices) = parsed.get("devices").and_then(Value::as_object)
    {
        for (runtime, entries) in sim_devices {
            devices_map.insert(runtime.clone(), entries.clone());
        }
    }

    if !usb_devices.is_empty() {
        let usb_entries: Vec<Value> = usb_devices
            .iter()
            .map(|dev| {
                json!({
                    "name": format!("iOS Device ({})", dev.udid),
                    "udid": format!("{EXPO_USB_UDID_PREFIX}{}", dev.udid),
                    "state": "Booted",
                    "isAvailable": true
                })
            })
            .collect();
        devices_map.insert(USB_RUNTIME_KEY.to_owned(), Value::Array(usb_entries));
    }

    let hint = ctx.shim_env.device_hint.as_deref().unwrap_or("auto");
    let default_udid = resolve_default_udid(hint, &devices_map, usb_devices);
    json!({
        "devices": devices_map,
        "defaultUdid": default_udid,
    })
}

fn resolve_default_udid(
    hint: &str,
    devices_map: &Map<String, Value>,
    usb_devices: &[UsbDevice],
) -> Option<String> {
    let trimmed = hint.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("simulator") {
        return find_preferred_real_simulator_udid(devices_map);
    }

    let usb_needle = trimmed
        .strip_prefix(EXPO_USB_UDID_PREFIX)
        .unwrap_or(trimmed);
    if let Some(usb) = usb_devices.iter().find(|dev| {
        dev.udid.eq_ignore_ascii_case(usb_needle) || dev.device_id.to_string() == trimmed
    }) {
        return Some(format!("{EXPO_USB_UDID_PREFIX}{}", usb.udid));
    }

    find_matching_real_simulator_udid(devices_map, trimmed)
}

fn iter_real_simulator_entries(devices_map: &Map<String, Value>) -> impl Iterator<Item = &Value> {
    devices_map
        .iter()
        .filter(|(runtime, _)| runtime.as_str() != USB_RUNTIME_KEY)
        .filter_map(|(_, group)| group.as_array())
        .flat_map(|list| list.iter())
        .filter(|entry| entry.get("isAvailable").and_then(Value::as_bool) != Some(false))
}

fn find_preferred_real_simulator_udid(devices_map: &Map<String, Value>) -> Option<String> {
    let mut first_available = None;
    for entry in iter_real_simulator_entries(devices_map) {
        let Some(udid) = entry.get("udid").and_then(Value::as_str) else {
            continue;
        };
        if entry.get("state").and_then(Value::as_str) == Some("Booted") {
            return Some(udid.to_owned());
        }
        if first_available.is_none() {
            first_available = Some(udid.to_owned());
        }
    }
    first_available
}

fn find_matching_real_simulator_udid(
    devices_map: &Map<String, Value>,
    needle: &str,
) -> Option<String> {
    iter_real_simulator_entries(devices_map).find_map(|entry| {
        let udid = entry.get("udid").and_then(Value::as_str)?;
        let name = entry.get("name").and_then(Value::as_str);
        if udid.eq_ignore_ascii_case(needle) || name.is_some_and(|n| n.eq_ignore_ascii_case(needle))
        {
            Some(udid.to_owned())
        } else {
            None
        }
    })
}

fn run_expo_simctl(
    args: &[String],
    ctx: &ExpoShimRunContext<'_>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let Some(subcmd) = args.first() else {
        drop(writeln!(stderr, "xcrun simctl: missing subcommand"));
        return 1;
    };
    let rest = args.get(1..).unwrap_or_default();
    match subcmd.as_str() {
        "list"
            if rest.iter().any(|arg| arg == "devices")
                && rest.iter().any(|arg| arg == "--json") =>
        {
            run_list_devices(ctx, stdout, stderr)
        }
        "boot" => run_simctl_boot(rest, ctx, stdout, stderr),
        "get_app_container" => run_simctl_get_app_container(rest, ctx.env, stdout, stderr),
        "openurl" => run_expo_open_url(rest, ctx.env, stdout, stderr),
        "launch" => run_expo_launch_app(rest, ctx.env, stdout, stderr),
        _ => {
            if rest.iter().any(|arg| arg.starts_with(EXPO_USB_UDID_PREFIX)) {
                drop(writeln!(
                    stderr,
                    "xcrun simctl {subcmd} is not supported for USB devices"
                ));
                return 1;
            }
            forward_simctl_command(args, ctx.env, stdout, stderr)
        }
    }
}

fn forward_simctl_command(
    args: &[String],
    env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let Ok(backend) = SimctlBackend::discover(HostPlatform::Linux, env) else {
        drop(writeln!(
            stderr,
            "xcrun simctl: no simulator driver available"
        ));
        return 1;
    };
    match exec_simctl_backend(&backend, args, env) {
        Ok(out) => forward_process_output(&out, stdout, stderr),
        Err(err) => {
            drop(writeln!(stderr, "{}", err.message()));
            1
        }
    }
}

fn run_simctl_boot(
    rest: &[String],
    ctx: &ExpoShimRunContext<'_>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let env = ctx.env;
    if let Some(usb_arg) = rest
        .iter()
        .find(|arg| arg.starts_with(EXPO_USB_UDID_PREFIX))
    {
        let Some(real_udid) = usb_arg.strip_prefix(EXPO_USB_UDID_PREFIX) else {
            return 1;
        };
        let usb_devices = probe_usb_devices_best_effort(env);
        return check_usb_connected(&usb_devices, real_udid, stderr);
    }

    let Ok(mut backend) = SimctlBackend::discover(HostPlatform::Linux, env) else {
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
    match exec_simctl_backend(&backend, &forwarded, env) {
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

fn run_simctl_get_app_container(
    rest: &[String],
    env: &EnvSnapshot,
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
    let Some(bundle_id) = rest.get(1) else {
        drop(writeln!(
            stderr,
            "xcrun simctl get_app_container: missing bundle identifier"
        ));
        return 1;
    };

    if let Some(real_udid) = udid.strip_prefix(EXPO_USB_UDID_PREFIX) {
        let usb_devices = probe_usb_devices_best_effort(env);
        if check_usb_connected(&usb_devices, real_udid, stderr) != 0 {
            return 1;
        }
        if writeln!(stdout, "xdev-usb://{real_udid}/{bundle_id}").is_err()
            || stdout.flush().is_err()
        {
            return 1;
        }
        return 0;
    }

    let Ok(backend) = SimctlBackend::discover(HostPlatform::Linux, env) else {
        drop(writeln!(
            stderr,
            "xcrun simctl: no simulator driver available"
        ));
        return 1;
    };
    let mut forwarded = Vec::with_capacity(rest.len() + 1);
    forwarded.push("get_app_container".to_owned());
    forwarded.extend(rest.iter().cloned());
    match exec_simctl_backend(&backend, &forwarded, env) {
        Ok(out) => forward_get_app_container_output(&out, stdout, stderr),
        Err(err) => {
            drop(writeln!(stderr, "{}", err.message()));
            1
        }
    }
}

fn forward_get_app_container_output(
    out: &std::process::Output,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    if out.status.success() {
        return forward_process_output(out, stdout, stderr);
    }
    let err_text = String::from_utf8_lossy(&out.stderr);
    let lower = err_text.to_ascii_lowercase();
    let indicates_missing = lower.contains("not installed") || lower.contains("not found");
    if indicates_missing && !err_text.contains("No such file or directory") {
        drop(stdout.write_all(&out.stdout));
        drop(stdout.flush());
        drop(writeln!(
            stderr,
            "{} (No such file or directory)",
            err_text.trim_end()
        ));
        drop(stderr.flush());
        return out
            .status
            .code()
            .and_then(|c| u8::try_from(c).ok())
            .unwrap_or(1);
    }
    forward_process_output(out, stdout, stderr)
}

#[derive(Debug, PartialEq, Eq)]
struct OpenUrlRequest<'a> {
    udid: &'a str,
    url: &'a str,
    app_id: Option<&'a str>,
}

fn parse_open_url_args(args: &[String]) -> Result<OpenUrlRequest<'_>, String> {
    let mut udid: Option<&str> = None;
    let mut url: Option<&str> = None;
    let mut app_id: Option<&str> = None;
    let mut idx = 0usize;

    while let Some(tok) = args.get(idx) {
        if tok == "--app-id" {
            let val = args
                .get(idx + 1)
                .map(String::as_str)
                .ok_or_else(|| "missing value for --app-id".to_owned())?;
            app_id = Some(val);
            idx += 2;
        } else if let Some(val) = tok.strip_prefix("--app-id=") {
            app_id = Some(val);
            idx += 1;
        } else if tok.starts_with('-') {
            return Err(format!("unknown flag '{tok}'"));
        } else if udid.is_none() {
            udid = Some(tok.as_str());
            idx += 1;
        } else if url.is_none() {
            url = Some(tok.as_str());
            idx += 1;
        } else {
            return Err(format!("unexpected positional argument '{tok}'"));
        }
    }

    let udid = udid.ok_or_else(|| "missing device UDID".to_owned())?;
    let url = url.ok_or_else(|| "missing URL".to_owned())?;
    Ok(OpenUrlRequest { udid, url, app_id })
}

fn run_expo_open_url(
    args: &[String],
    env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let req = match parse_open_url_args(args) {
        Ok(parsed) => parsed,
        Err(msg) => {
            drop(writeln!(stderr, "xdev __expo-shim open-url: {msg}"));
            return 1;
        }
    };

    if let Some(real_udid) = req.udid.strip_prefix(EXPO_USB_UDID_PREFIX) {
        let usb_devices = probe_usb_devices_best_effort(env);
        return open_usb_expo_target_with_devices(
            real_udid,
            Some(req.url),
            req.app_id,
            env,
            &usb_devices,
            stderr,
        );
    }

    let Ok(backend) = SimctlBackend::discover(HostPlatform::Linux, env) else {
        drop(writeln!(
            stderr,
            "xdev __expo-shim open-url: no simulator driver available"
        ));
        return 1;
    };
    let open_args = args_openurl(req.udid, req.url);
    match exec_simctl_backend(&backend, &open_args, env) {
        Ok(out) if out.status.success() => forward_process_output(&out, stdout, stderr),
        Ok(out) if output_mentions_shutdown(&out) => {
            drop(exec_simctl_backend(&backend, &args_boot(req.udid), env));
            match exec_simctl_backend(&backend, &open_args, env) {
                Ok(retry) => forward_process_output(&retry, stdout, stderr),
                Err(err) => {
                    drop(writeln!(stderr, "{}", err.message()));
                    1
                }
            }
        }
        Ok(out) => forward_process_output(&out, stdout, stderr),
        Err(err) => {
            drop(writeln!(stderr, "{}", err.message()));
            1
        }
    }
}

fn output_mentions_shutdown(out: &std::process::Output) -> bool {
    let stderr_lower = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
    let stdout_lower = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
    let combined = format!("{stderr_lower} {stdout_lower}");
    combined.contains("unable to lookup in current state: shut") || combined.contains("shutdown")
}

fn parse_launch_app_args(args: &[String]) -> Result<(&str, &str), String> {
    let mut udid: Option<&str> = None;
    let mut bundle_id: Option<&str> = None;
    let mut idx = 0usize;

    while let Some(tok) = args.get(idx) {
        if matches!(
            tok.as_str(),
            "--terminate-running-process" | "--console" | "--console-pty" | "--wait-for-debugger"
        ) {
            idx += 1;
        } else if tok == "--stdout" || tok == "--stderr" {
            idx += 2;
        } else if tok.starts_with("--stdout=") || tok.starts_with("--stderr=") {
            idx += 1;
        } else if tok.starts_with('-') {
            return Err(format!("unknown flag '{tok}'"));
        } else if udid.is_none() {
            udid = Some(tok.as_str());
            idx += 1;
        } else if bundle_id.is_none() {
            bundle_id = Some(tok.as_str());
            idx += 1;
        } else {
            break;
        }
    }

    let udid = udid.ok_or_else(|| "missing device UDID".to_owned())?;
    let bundle_id = bundle_id.ok_or_else(|| "missing bundle identifier".to_owned())?;
    Ok((udid, bundle_id))
}

fn run_expo_launch_app(
    args: &[String],
    env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let (udid, bundle_id) = match parse_launch_app_args(args) {
        Ok(parsed) => parsed,
        Err(msg) => {
            drop(writeln!(stderr, "xdev __expo-shim launch-app: {msg}"));
            return 1;
        }
    };

    if let Some(real_udid) = udid.strip_prefix(EXPO_USB_UDID_PREFIX) {
        let usb_devices = probe_usb_devices_best_effort(env);
        return open_usb_expo_target_with_devices(
            real_udid,
            None,
            Some(bundle_id),
            env,
            &usb_devices,
            stderr,
        );
    }

    let Ok(backend) = SimctlBackend::discover(HostPlatform::Linux, env) else {
        drop(writeln!(
            stderr,
            "xdev __expo-shim launch-app: no simulator driver available"
        ));
        return 1;
    };
    match exec_simctl_backend(&backend, &args_launch(udid, bundle_id, &[]), env) {
        Ok(out) => forward_process_output(&out, stdout, stderr),
        Err(err) => {
            drop(writeln!(stderr, "{}", err.message()));
            1
        }
    }
}

fn check_usb_connected(devices: &[UsbDevice], real_udid: &str, stderr: &mut dyn Write) -> u8 {
    if devices
        .iter()
        .any(|dev| dev.udid.eq_ignore_ascii_case(real_udid))
    {
        return 0;
    }
    drop(writeln!(
        stderr,
        "USB device {real_udid} is not connected (run 'xdev devices')"
    ));
    1
}

fn open_usb_expo_target_with_devices(
    real_udid: &str,
    url: Option<&str>,
    app_id: Option<&str>,
    env: &EnvSnapshot,
    usb_devices: &[UsbDevice],
    stderr: &mut dyn Write,
) -> u8 {
    if check_usb_connected(usb_devices, real_udid, stderr) != 0 {
        return 1;
    }
    let probe = probe_toolchain(HostPlatform::Linux, env);
    let Some(xtool_bin) = probe.xtool_bin.as_deref() else {
        emit_usb_fallback_note(real_udid, app_id, url, "xtool not found", stderr);
        return 0;
    };
    let Some(bundle_id) = app_id.map(str::trim).filter(|id| !id.is_empty()) else {
        emit_usb_fallback_note(real_udid, None, url, "bundle identifier missing", stderr);
        return 0;
    };

    let swift_path = probe.swift_bin.as_deref().map_or_else(
        || env.path.clone(),
        |swift| prepend_swift_path(swift, &env.path),
    );
    let launch_bundle_id = if bundle_id == EXPO_GO_BUNDLE_ID {
        bundle_id.to_owned()
    } else {
        resolve_xtool_bundle_identifier(xtool_bin, bundle_id, &swift_path)
    };

    match launch_usb_app_with_fallback(&UsbLaunchRequest::new(
        xtool_bin,
        &launch_bundle_id,
        &DeviceSelector::Named(real_udid.to_owned()),
        &swift_path,
        &[],
        env,
    )) {
        UsbLaunchOutcome::Launched => {
            drop(writeln!(
                stderr,
                "[xdev] launched {launch_bundle_id} on USB device {real_udid}."
            ));
        }
        UsbLaunchOutcome::AppNotFound => {
            drop(writeln!(
                stderr,
                "[xdev] Could not find {launch_bundle_id} on the device. Install the app and try again."
            ));
            return 1;
        }
        UsbLaunchOutcome::UnavailableExpected => {
            emit_usb_launch_unavailable(real_udid, &launch_bundle_id, url, None, stderr);
        }
        UsbLaunchOutcome::UnavailableWithGuidance(guidance) => {
            emit_usb_launch_unavailable(real_udid, &launch_bundle_id, url, Some(&guidance), stderr);
        }
        UsbLaunchOutcome::FailedUnexpected(detail) => {
            drop(writeln!(
                stderr,
                "[xdev] warning: automatic USB launch failed ({detail}); open {launch_bundle_id} on your device."
            ));
        }
    }
    0
}

fn emit_usb_launch_unavailable(
    real_udid: &str,
    bundle_id: &str,
    url: Option<&str>,
    guidance: Option<&str>,
    stderr: &mut dyn Write,
) {
    let suffix = url.map_or_else(
        || "select this dev server via Bonjour".to_owned(),
        |u| format!("select this dev server via Bonjour or open {u}"),
    );
    drop(writeln!(
        stderr,
        "[xdev] note: automatic USB launch unavailable for {real_udid}; open {bundle_id} on your device and {suffix}."
    ));
    if let Some(hint) = guidance {
        drop(writeln!(stderr, "[xdev] hint: {hint}"));
    }
}

fn emit_usb_fallback_note(
    real_udid: &str,
    app_id: Option<&str>,
    url: Option<&str>,
    reason: &str,
    stderr: &mut dyn Write,
) {
    let target = app_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("the app");
    match url {
        Some(u) => drop(writeln!(
            stderr,
            "[xdev] note: {reason} for USB device {real_udid}; open {target} on your device and connect via Bonjour or {u}."
        )),
        None => drop(writeln!(
            stderr,
            "[xdev] note: {reason} for USB device {real_udid}; open {target} manually on your device."
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;
    use crate::mock_usbmuxd::env_with_ios16_device;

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

    fn sample_usb(udid: &str) -> UsbDevice {
        UsbDevice {
            device_id: 7,
            udid: udid.to_owned(),
            connection_type: "USB".to_owned(),
            product_id: Some(4776),
        }
    }

    #[test]
    fn prepare_expo_dev_shims_writes_bridge_inside_build_root_only() {
        let dir = TempDir::new().unwrap();
        let project_dir = dir.path().join("my-expo-app");
        fs::create_dir_all(&project_dir).unwrap();
        let build_root = dir.path().join("custom-build");
        let xdev_exe = dir.path().join("xdev-bin");
        let env = test_env(dir.path(), None);
        let env = EnvSnapshot {
            xdev_build_dir: Some(build_root.clone()),
            ..env
        };

        let prepared = prepare_expo_dev_shims(
            &project_dir,
            8081,
            "simulator",
            "192.168.10.210",
            &xdev_exe,
            &env,
        )
        .unwrap();

        let expected_bridge =
            resolve_abs_path(&build_root).join("shims/expo-dev/expo-ios-bridge.cjs");
        assert_eq!(prepared.preload_script, expected_bridge);
        assert!(expected_bridge.is_file());
        assert!(!project_dir.join("node_modules").exists());
        assert_eq!(
            prepared.env_overrides["XDEV_EXPO_SHIM_BIN"],
            xdev_exe.to_string_lossy()
        );
        assert_eq!(prepared.env_overrides["XDEV_EXPO_SHIM_PORT"], "8081");
        assert_eq!(prepared.env_overrides["XDEV_EXPO_SHIM_DEVICE"], "simulator");
        assert_eq!(
            prepared.env_overrides["XDEV_EXPO_SHIM_ADVERTISE_HOST"],
            "192.168.10.210"
        );
        assert_eq!(
            prepared.env_overrides["XDEV_EXPO_SHIM_PROJECT_DIR"],
            resolve_abs_path(&project_dir).to_string_lossy()
        );
    }

    #[cfg(unix)]
    #[test]
    fn list_devices_merges_simulators_and_usb_and_resolves_default_udid() {
        let dir = TempDir::new().unwrap();
        let bin_dir = dir.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        write_exec(
            &bin_dir.join("simctl"),
            r#"#!/bin/sh
echo '{"devices":{"com.apple.CoreSimulator.SimRuntime.iOS-26-5":[{"name":"iPhone 17","udid":"SIM-SHUT","state":"Shutdown","isAvailable":true},{"name":"iPad Air","udid":"SIM-BOOT","state":"Booted","isAvailable":true}]}}'
"#,
        );
        let env = test_env(dir.path(), Some(&bin_dir));
        let usb = [sample_usb("00008132-USB1")];

        let run_with_hint = |hint: &str| -> Value {
            let shim_env = ExpoShimEnv {
                device_hint: Some(hint.to_owned()),
                ..ExpoShimEnv::default()
            };
            let ctx = ExpoShimRunContext {
                cwd: dir.path(),
                env: &env,
                shim_env: &shim_env,
            };
            build_merged_device_inventory(&ctx, &usb)
        };

        let auto_doc = run_with_hint("auto");
        assert_eq!(auto_doc["defaultUdid"], Value::Null);
        assert_eq!(
            auto_doc["devices"]["com.apple.CoreSimulator.SimRuntime.iOS-26-5"][0]["udid"],
            "SIM-SHUT"
        );
        assert_eq!(
            auto_doc["devices"][USB_RUNTIME_KEY][0]["udid"],
            "xdev-usb:00008132-USB1"
        );
        assert_eq!(auto_doc["devices"][USB_RUNTIME_KEY][0]["state"], "Booted");
        assert_eq!(
            auto_doc["devices"][USB_RUNTIME_KEY][0]["isAvailable"],
            Value::Bool(true)
        );

        let sim_doc = run_with_hint("simulator");
        assert_eq!(sim_doc["defaultUdid"], "SIM-BOOT");

        let named_sim = run_with_hint("iPhone 17");
        assert_eq!(named_sim["defaultUdid"], "SIM-SHUT");

        let usb_doc = run_with_hint("00008132-usb1");
        assert_eq!(usb_doc["defaultUdid"], "xdev-usb:00008132-USB1");
    }

    #[test]
    fn list_devices_succeeds_with_empty_devices_when_no_simctl_or_usb() {
        let dir = TempDir::new().unwrap();
        let env = test_env(dir.path(), None);
        let shim_env = ExpoShimEnv::default();
        let ctx = ExpoShimRunContext {
            cwd: dir.path(),
            env: &env,
            shim_env: &shim_env,
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = run_expo_shim("list-devices", &[], &ctx, &mut stdout, &mut stderr);
        assert_eq!(code, 0, "stderr={}", String::from_utf8_lossy(&stderr));
        let parsed: Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(parsed, json!({ "devices": {}, "defaultUdid": null }));
    }

    #[cfg(unix)]
    #[test]
    fn simctl_boot_accepts_already_booted_and_usb_target() {
        let dir = TempDir::new().unwrap();
        let bin_dir = dir.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        write_exec(
            &bin_dir.join("simctl"),
            "#!/bin/sh\necho 'Unable to boot device in current state: Booted' >&2\nexit 149\n",
        );
        let env = test_env(dir.path(), Some(&bin_dir));
        let shim_env = ExpoShimEnv::default();
        let ctx = ExpoShimRunContext {
            cwd: dir.path(),
            env: &env,
            shim_env: &shim_env,
        };

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_expo_shim(
            "simctl",
            &["boot".to_owned(), "SIM-BOOT".to_owned()],
            &ctx,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0, "stderr={}", String::from_utf8_lossy(&err));

        let mut usb_out = Vec::new();
        let mut usb_err = Vec::new();
        let usb_code = run_expo_shim(
            "simctl",
            &["boot".to_owned(), "xdev-usb:MISSING".to_owned()],
            &ctx,
            &mut usb_out,
            &mut usb_err,
        );
        assert_eq!(usb_code, 1);
        assert!(String::from_utf8_lossy(&usb_err).contains("not connected"));
    }

    #[cfg(unix)]
    #[test]
    fn simctl_get_app_container_normalizes_missing_app_and_handles_usb() {
        let dir = TempDir::new().unwrap();
        let bin_dir = dir.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        write_exec(
            &bin_dir.join("simctl"),
            r#"#!/bin/sh
if [ "$1" = "get_app_container" ] && [ "$3" = "com.installed.app" ]; then
  echo "/sim/data/com.installed.app"
  exit 0
fi
echo "application not installed for container lookup" >&2
exit 2
"#,
        );
        let env = test_env(dir.path(), Some(&bin_dir));
        let shim_env = ExpoShimEnv::default();
        let ctx = ExpoShimRunContext {
            cwd: dir.path(),
            env: &env,
            shim_env: &shim_env,
        };

        let mut out = Vec::new();
        let mut err = Vec::new();
        let ok_code = run_expo_shim(
            "simctl",
            &[
                "get_app_container".to_owned(),
                "SIM-1".to_owned(),
                "com.installed.app".to_owned(),
            ],
            &ctx,
            &mut out,
            &mut err,
        );
        assert_eq!(ok_code, 0);
        assert_eq!(
            String::from_utf8(out).unwrap().trim(),
            "/sim/data/com.installed.app"
        );

        let mut miss_out = Vec::new();
        let mut miss_err = Vec::new();
        let miss_code = run_expo_shim(
            "simctl",
            &[
                "get_app_container".to_owned(),
                "SIM-1".to_owned(),
                "com.missing.app".to_owned(),
            ],
            &ctx,
            &mut miss_out,
            &mut miss_err,
        );
        assert_ne!(miss_code, 0);
        assert!(String::from_utf8_lossy(&miss_err).contains("No such file or directory"));
    }

    #[cfg(unix)]
    #[test]
    fn open_url_simulator_retries_after_boot_when_shutdown() {
        let dir = TempDir::new().unwrap();
        let bin_dir = dir.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let log_file = dir.path().join("simctl.log");
        let marker = dir.path().join("booted.flag");
        write_exec(
            &bin_dir.join("simctl"),
            &format!(
                "#!/bin/sh
printf '%s\\n' \"$*\" >> {log}
if [ \"$1\" = \"openurl\" ] && [ ! -f {marker} ]; then
  echo 'Unable to lookup in current state: Shutdown' >&2
  exit 1
fi
if [ \"$1\" = \"boot\" ]; then
  : > {marker}
  exit 0
fi
exit 0
",
                log = crate::nitro_ui::shell_single_quote(&log_file.to_string_lossy()),
                marker = crate::nitro_ui::shell_single_quote(&marker.to_string_lossy()),
            ),
        );
        let env = test_env(dir.path(), Some(&bin_dir));
        let shim_env = ExpoShimEnv::default();
        let ctx = ExpoShimRunContext {
            cwd: dir.path(),
            env: &env,
            shim_env: &shim_env,
        };

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_expo_shim(
            "open-url",
            &[
                "SIM-SHUT".to_owned(),
                "exp+demo://expo-development-client/?url=http://192.168.1.2:8081".to_owned(),
            ],
            &ctx,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0, "stderr={}", String::from_utf8_lossy(&err));
        let trace = fs::read_to_string(&log_file).unwrap();
        assert_eq!(
            trace.lines().collect::<Vec<_>>(),
            vec![
                "openurl SIM-SHUT exp+demo://expo-development-client/?url=http://192.168.1.2:8081",
                "boot SIM-SHUT",
                "openurl SIM-SHUT exp+demo://expo-development-client/?url=http://192.168.1.2:8081",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn open_url_usb_resolves_xtl_prefix_for_custom_app_and_skips_for_expo_go() {
        let dir = TempDir::new().unwrap();
        let bin_dir = dir.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let log_file = dir.path().join("xtool.log");
        write_exec(
            &bin_dir.join("xtool"),
            &format!(
                "#!/bin/sh
printf '%s\\n' \"$*\" >> {log}
if [ \"$1\" = \"--version\" ]; then
  echo '1.24.0'
  exit 0
fi
if [ \"$1\" = \"auth\" ] && [ \"$2\" = \"status\" ]; then
  echo 'Logged in as: Hidden Test User'
  echo '  - Team ID: 67Y3DWNY2B'
  exit 0
fi
if [ \"$1\" = \"launch\" ] && [ \"$2\" = \"--udid\" ] && [ \"$4\" = \"host.exp.Exponent\" ]; then
  echo 'Unable to launch app over lockdown' >&2
  exit 1
fi
exit 0
",
                log = crate::nitro_ui::shell_single_quote(&log_file.to_string_lossy()),
            ),
        );
        let env = EnvSnapshot {
            xtoolbox_xtool: Some(bin_dir.join("xtool")),
            usbmuxd_socket_address: env_with_ios16_device(dir.path(), "00008132-IPAD")
                .usbmuxd_socket_address,
            ..test_env(dir.path(), Some(&bin_dir))
        };
        let usb = [sample_usb("00008132-IPAD")];

        let mut custom_err = Vec::new();
        let custom_code = open_usb_expo_target_with_devices(
            "00008132-IPAD",
            Some("exp+app://dev"),
            Some("com.example.app"),
            &env,
            &usb,
            &mut custom_err,
        );
        assert_eq!(custom_code, 0);
        assert!(
            String::from_utf8_lossy(&custom_err)
                .contains("[xdev] launched XTL-67Y3DWNY2B.com.example.app")
        );

        let mut go_err = Vec::new();
        let go_code = open_usb_expo_target_with_devices(
            "00008132-IPAD",
            Some("exp://192.168.1.2:8081"),
            Some(EXPO_GO_BUNDLE_ID),
            &env,
            &usb,
            &mut go_err,
        );
        assert_eq!(go_code, 0);
        let go_msg = String::from_utf8_lossy(&go_err);
        assert!(go_msg.contains("automatic USB launch unavailable"));
        assert!(go_msg.contains(EXPO_GO_BUNDLE_ID));
        assert!(go_msg.contains("open exp://192.168.1.2:8081"));
        assert!(!go_msg.contains("XTL-67Y3DWNY2B.host.exp.Exponent"));

        let trace = fs::read_to_string(&log_file).unwrap();
        assert!(trace.contains("launch --udid 00008132-IPAD XTL-67Y3DWNY2B.com.example.app"));
        assert!(trace.contains("launch --udid 00008132-IPAD host.exp.Exponent"));
        assert!(!trace.contains("XTL-67Y3DWNY2B.host.exp.Exponent"));
    }

    #[cfg(unix)]
    #[test]
    fn open_url_usb_explains_how_to_fix_an_unavailable_launch() {
        let dir = TempDir::new().unwrap();
        let bin_dir = dir.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        write_exec(&bin_dir.join("xtool"), "#!/bin/sh\necho '1.24.0'\n");
        let env = test_env(dir.path(), Some(&bin_dir));
        let mut hint_err = Vec::new();
        let hint_code = open_usb_expo_target_with_devices(
            "00008132-IPAD",
            Some("exp://192.168.1.2:8081"),
            Some(EXPO_GO_BUNDLE_ID),
            &env,
            &[sample_usb("00008132-IPAD")],
            &mut hint_err,
        );
        assert_eq!(hint_code, 0);
        let hint = String::from_utf8_lossy(&hint_err);
        assert!(hint.contains("open exp://192.168.1.2:8081"), "{hint}");
        assert!(
            hint.contains("[xdev] hint: could not connect to `usbmuxd`"),
            "{hint}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "end-to-end offline Node preload test sets up synthetic @expo/cli modules and asserts 6 bridge behaviors"
    )]
    fn node_preload_bridge_enables_commands_table_and_routes_ios_actions() {
        use std::process::Command;

        let Ok(node_out) = Command::new("node")
            .args(["-e", "process.stdout.write(process.execPath)"])
            .output()
        else {
            return;
        };
        if !node_out.status.success() {
            return;
        }
        let node_bin = String::from_utf8_lossy(&node_out.stdout).trim().to_owned();
        if node_bin.is_empty() {
            return;
        }

        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let proj = root.join("proj");
        let expo_start = proj.join("node_modules/@expo/cli/build/src/start");
        let expo_utils = proj.join("node_modules/@expo/cli/build/src/utils");
        fs::create_dir_all(expo_start.join("interface")).unwrap();
        fs::create_dir_all(expo_start.join("platforms/ios")).unwrap();
        fs::create_dir_all(&expo_utils).unwrap();

        let shim_log = root.join("xdev-shim.log");
        let fake_xdev = root.join("fake-xdev");
        write_exec(
            &fake_xdev,
            &format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> {log}
if [ "$1" != "__expo-shim" ]; then
  exit 99
fi
sub="$2"
shift 2
case "$sub" in
  list-devices)
    if [ "$XDEV_TEST_EMPTY_DEVICES" = "1" ]; then
      echo '{{"devices":{{}},"defaultUdid":null}}'
    else
      echo '{{"devices":{{"com.apple.CoreSimulator.SimRuntime.iOS-26-5":[{{"name":"iPhone 17","udid":"SIM-1","state":"Shutdown","isAvailable":true}},{{"name":"iPad Booted","udid":"SIM-2","state":"Booted","isAvailable":true}}],"com.apple.CoreSimulator.SimRuntime.iOS-USB":[{{"name":"iOS Device (USB-1)","udid":"xdev-usb:USB-1","state":"Booted","isAvailable":true}}]}},"defaultUdid":null}}'
    fi
    exit 0
    ;;
  simctl)
    if [ "$1" = "list" ]; then
      echo '{{"devices":{{"com.apple.CoreSimulator.SimRuntime.iOS-26-5":[{{"name":"iPhone 17","udid":"SIM-1","state":"Booted","isAvailable":true}},{{"name":"iPad Booted","udid":"SIM-2","state":"Booted","isAvailable":true}}],"com.apple.CoreSimulator.SimRuntime.iOS-USB":[{{"name":"iOS Device (USB-1)","udid":"xdev-usb:USB-1","state":"Booted","isAvailable":true}}]}}}}'
      exit 0
    fi
    if [ "$1" = "get_app_container" ]; then
      echo "/sim/container/$3"
      exit 0
    fi
    exit 0
    ;;
  open-url)
    echo "[xdev] note: opened $* on target" >&2
    exit 0
    ;;
  *)
    exit 0
    ;;
esac
"#,
                log = crate::nitro_ui::shell_single_quote(&shim_log.to_string_lossy()),
            ),
        );

        let env = test_env(root, None);
        let prepared =
            prepare_expo_dev_shims(&proj, 8081, "auto", "192.168.10.210", &fake_xdev, &env)
                .unwrap();

        fs::write(
            expo_utils.join("errors.js"),
            r"'use strict';
class CommandError extends Error {
  constructor(code, message) { super(message); this.code = code; }
}
class AbortCommandError extends Error {}
module.exports = { CommandError, AbortCommandError };
",
        )
        .unwrap();

        fs::write(
            expo_start.join("interface/commandsTable.js"),
            r"'use strict';
function _export(target, all) {
  for (const name of Object.keys(all)) {
    Object.defineProperty(target, name, { enumerable: true, get: Object.getOwnPropertyDescriptor(all, name).get });
  }
}
_export(exports, { get printUsage() { return printUsage; } });
function printUsage(opts) {
  if (opts && opts.throwErr) throw new Error('boom-from-printUsage');
  return { isMac: process.platform === 'darwin', platform: process.platform };
}
",
        )
        .unwrap();

        fs::write(
            expo_start.join("platforms/ios/assertSystemRequirements.js"),
            "'use strict';\nObject.defineProperty(exports, 'assertSystemRequirementsAsync', { enumerable: true, get: () => async function() { throw new Error('XcodePrerequisite failed'); } });\n",
        )
        .unwrap();
        fs::write(
            expo_start.join("platforms/ios/ensureSimulatorAppRunning.js"),
            "'use strict';\nObject.defineProperty(exports, 'ensureSimulatorAppRunningAsync', { enumerable: true, get: () => async function() { throw new Error('osascript failed'); } });\n",
        )
        .unwrap();
        fs::write(
            expo_start.join("platforms/ios/xcrun.js"),
            "'use strict';\nObject.defineProperty(exports, 'xcrunAsync', { enumerable: true, get: () => async function() { throw new Error('native xcrun called'); } });\n",
        )
        .unwrap();
        fs::write(
            expo_start.join("platforms/ios/promptAppleDevice.js"),
            "'use strict';\nglobalThis.__promptedDevices = null;\nmodule.exports = { async promptAppleDeviceAsync(devices) { globalThis.__promptedDevices = devices; return devices.find((d) => d.udid.startsWith('xdev-usb:')) || devices[0]; } };\n",
        )
        .unwrap();
        fs::write(
            expo_start.join("platforms/ios/AppleDeviceManager.js"),
            r"'use strict';
const { xcrunAsync } = require('./xcrun');
let expoGoCalls = 0;
class AppleDeviceManager {
  constructor(device) { this.device = device; }
  get name() { return this.device.name; }
  get identifier() { return this.device.udid; }
  static async assertSystemRequirementsAsync() { throw new Error('unpatched assertSystemRequirementsAsync'); }
  static async resolveAsync({ device } = {}) {
    await xcrunAsync(['simctl', 'boot', device.udid]);
    const listRes = await xcrunAsync(['simctl', 'list', 'devices', '--json']);
    const parsed = JSON.parse(listRes.stdout);
    const flat = Object.values(parsed.devices).flat();
    return new AppleDeviceManager(flat.find((d) => d.udid === device.udid));
  }
  async activateWindowAsync() { throw new Error('unpatched activateWindowAsync'); }
  async ensureExpoGoAsync() { expoGoCalls += 1; return expoGoCalls; }
  async openUrlAsync() { throw new Error('unpatched openUrlAsync'); }
}
module.exports = { AppleDeviceManager, getExpoGoCalls: () => expoGoCalls };
",
        )
        .unwrap();

        let driver = root.join("driver.js");
        fs::write(
            &driver,
            format!(
                r"'use strict';
const assert = require('assert');
const ct = require({ct});
assert.strictEqual(process.platform, 'linux');
const res = ct.printUsage({{}});
assert.strictEqual(res.isMac, true);
assert.strictEqual(process.platform, 'linux');
assert.throws(() => ct.printUsage({{ throwErr: true }}), /boom-from-printUsage/);
assert.strictEqual(process.platform, 'linux');

const req = require({req});
const simApp = require({sim_app});
const xcrun = require({xcrun});
const admMod = require({adm});
const {{ AppleDeviceManager }} = admMod;

(async () => {{
  await req.assertSystemRequirementsAsync();
  await simApp.ensureSimulatorAppRunningAsync({{}});
  await AppleDeviceManager.assertSystemRequirementsAsync();

  const containerRes = await xcrun.xcrunAsync(['simctl', 'get_app_container', 'SIM-1', 'com.test.app', undefined]);
  assert.strictEqual(containerRes.stdout.trim(), '/sim/container/com.test.app');

  process.env.XDEV_EXPO_SHIM_DEVICE = 'simulator';
  const simMgr = await AppleDeviceManager.resolveAsync({{ shouldPrompt: false }});
  assert.strictEqual(simMgr.identifier, 'SIM-2');
  await simMgr.activateWindowAsync();
  assert.strictEqual(await simMgr.ensureExpoGoAsync('58.0.0'), 1);

  const usbMgr = await AppleDeviceManager.resolveAsync({{ shouldPrompt: true }});
  assert.strictEqual(usbMgr.identifier, 'xdev-usb:USB-1');
  assert(Array.isArray(globalThis.__promptedDevices) && globalThis.__promptedDevices.length === 3);
  assert.strictEqual(await usbMgr.ensureExpoGoAsync('58.0.0'), undefined);
  assert.strictEqual(admMod.getExpoGoCalls(), 1);
  await usbMgr.openUrlAsync('exp+test://open', {{ appId: 'com.test.app' }});

  process.env.XDEV_TEST_EMPTY_DEVICES = '1';
  await assert.rejects(() => AppleDeviceManager.resolveAsync({{ shouldPrompt: false }}), /No iOS simulators or connected USB iOS devices found/);
}})().catch((err) => {{ console.error(err); process.exit(1); }});
",
                ct = serde_json::to_string(expo_start.join("interface/commandsTable.js").to_str().unwrap()).unwrap(),
                req = serde_json::to_string(expo_start.join("platforms/ios/assertSystemRequirements.js").to_str().unwrap()).unwrap(),
                sim_app = serde_json::to_string(expo_start.join("platforms/ios/ensureSimulatorAppRunning.js").to_str().unwrap()).unwrap(),
                xcrun = serde_json::to_string(expo_start.join("platforms/ios/xcrun.js").to_str().unwrap()).unwrap(),
                adm = serde_json::to_string(expo_start.join("platforms/ios/AppleDeviceManager.js").to_str().unwrap()).unwrap(),
            ),
        )
        .unwrap();

        let mut cmd = Command::new(&node_bin);
        cmd.env_clear()
            .current_dir(&proj)
            .env("HOME", root.join("home"))
            .env("PATH", "/bin:/usr/bin")
            .env("USBMUXD_SOCKET_ADDRESS", root.join("absent.sock"));
        for (k, v) in &prepared.env_overrides {
            cmd.env(k, v);
        }
        let out = cmd
            .args([
                "-r",
                prepared.preload_script.to_str().unwrap(),
                driver.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "node bridge test failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let err_txt = String::from_utf8_lossy(&out.stderr);
        assert!(err_txt.contains(
            "[xdev] note: opened xdev-usb:USB-1 exp+test://open --app-id com.test.app on target"
        ));
        let log_txt = fs::read_to_string(&shim_log).unwrap();
        assert!(log_txt.contains("__expo-shim simctl get_app_container SIM-1 com.test.app"));
        assert!(
            log_txt.contains(
                "__expo-shim open-url xdev-usb:USB-1 exp+test://open --app-id com.test.app"
            )
        );
    }
}
