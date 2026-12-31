//! Shared Linux/macOS build helpers, cache-dir resolution, and explicit `xtool` runners.
//!
//! Eliminates duplication across the Expo, bare React Native, NitroUI, and `--binary` execution
//! paths without touching ambient `std::env` globals.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{IsTerminal as _, Read as _, Seek as _, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use plist::Value;
use sha2::{Digest, Sha256};
use xdev_core::app_extension::app_extension_bundles;
use xdev_core::codesign::{
    SimulatorEntitlements, adhoc_sign_app_bundle, read_app_group_entitlements,
};
use xdev_core::ecosystem::{EcosystemIosTarget, read_xcworkspace};
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::fingerprint::FingerprintContext;
use xdev_core::macho::{
    CPU_TYPE_ARM64, CPU_TYPE_X86_64, RpathAuditReport, is_static_archive_binary,
    verify_app_rpath_for_cpu,
};
use xdev_core::model::{
    BuildCachePolicy, BuildConfiguration, BundlerPolicy, DeviceSelector, HostPlatform,
    MetroHostMode, OutputFormat, ProjectKind, RebundlePolicy, RunIosOptions,
};
use xdev_core::overlay::{SafeOutputRoot, StagingDir, retry_interrupted};
use xdev_core::pbxproj::{PbxProjectMetadata, read_pbxproj};
use xdev_core::plist_util::{convert_info_plist_to_binary, patch_simulator_app_info_plist};
use xdev_core::simctl::{ResolvedSimDevice, SimArch, SimFullInventory, resolve_sim_device};

use crate::artifacts::ArtifactFetchPolicy;
use crate::dev_client::inspect_dev_client_ipa;
use crate::metro::resolve_advertise_host;
use crate::nitro_ui::read_nitro_ui_app_config;
use crate::simctl::SimctlBackend;
use crate::swift_stamp::compute_xcbuilddata_stamp;
use crate::toolchain::{EnvSnapshot, ToolchainProbe, child_stderr_stdio, resolve_usbmuxd_socket};
use crate::usb_launch::{UsbLaunchRequest, launch_usb_app_with_fallback};
use crate::usbmux::{UsbDevice, list_usb_devices};
use crate::xtool_install::{
    XtoolFailureClass, XtoolInstallContext, XtoolInstallError, run_xtool_install_attempt,
};

/// Target Apple architecture and SDK slice for Linux cross-compilation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinuxBuildTarget {
    /// Physical iOS device (`arm64-apple-ios`).
    DeviceArm64,
    /// `x86_64` iOS Simulator (`x86_64-apple-ios-simulator`).
    SimulatorX86_64,
    /// `arm64` iOS Simulator (`arm64-apple-ios-simulator`).
    SimulatorArm64,
}

impl LinuxBuildTarget {
    /// Returns the LLVM/SwiftPM target triple.
    #[must_use]
    pub const fn triple(self) -> &'static str {
        match self {
            Self::DeviceArm64 => "arm64-apple-ios",
            Self::SimulatorX86_64 => "x86_64-apple-ios-simulator",
            Self::SimulatorArm64 => "arm64-apple-ios-simulator",
        }
    }

    /// Returns the Mach-O architecture flag passed to `ld64.lld` and plists.
    #[must_use]
    pub const fn arch(self) -> &'static str {
        match self {
            Self::DeviceArm64 | Self::SimulatorArm64 => "arm64",
            Self::SimulatorX86_64 => "x86_64",
        }
    }

    /// Returns the Mach-O `cputype` constant for this target.
    #[must_use]
    pub const fn cputype(self) -> u32 {
        match self {
            Self::DeviceArm64 | Self::SimulatorArm64 => CPU_TYPE_ARM64,
            Self::SimulatorX86_64 => CPU_TYPE_X86_64,
        }
    }

    /// Returns the `SwiftBuild`/`Xcode` platform directory suffix (`iphoneos` vs `iphonesimulator`).
    #[must_use]
    pub const fn platform_dir_suffix(self) -> &'static str {
        match self {
            Self::DeviceArm64 => "iphoneos",
            Self::SimulatorX86_64 | Self::SimulatorArm64 => "iphonesimulator",
        }
    }

    /// Returns the `ld64.lld -platform_version` platform identifier.
    #[must_use]
    pub const fn ld_platform(self) -> &'static str {
        match self {
            Self::DeviceArm64 => "ios",
            Self::SimulatorX86_64 | Self::SimulatorArm64 => "ios-simulator",
        }
    }

    /// Returns the `XCFramework` slice identifier generated for single-slice targets.
    #[must_use]
    pub const fn xcfw_slice(self) -> &'static str {
        match self {
            Self::DeviceArm64 => "ios-arm64",
            Self::SimulatorX86_64 => "ios-x86_64-simulator",
            Self::SimulatorArm64 => "ios-arm64-simulator",
        }
    }

    /// Returns the `.swiftinterface` filename inside `<Module>.swiftmodule/`.
    #[must_use]
    pub const fn swiftinterface_name(self) -> &'static str {
        match self {
            Self::DeviceArm64 => "arm64-apple-ios.swiftinterface",
            Self::SimulatorX86_64 => "x86_64-apple-ios-simulator.swiftinterface",
            Self::SimulatorArm64 => "arm64-apple-ios-simulator.swiftinterface",
        }
    }

    /// Returns the isolated `.xdev/build/` app package subdirectory for this target.
    #[must_use]
    pub const fn app_subdir(self) -> &'static str {
        match self {
            Self::DeviceArm64 => "app",
            Self::SimulatorX86_64 => "app-sim-x86_64",
            Self::SimulatorArm64 => "app-sim-arm64",
        }
    }

    /// Returns the isolated `.xdev/build/` `ExpoModulesJSI` package subdirectory for this target.
    #[must_use]
    pub const fn expo_jsi_pkg_subdir(self) -> &'static str {
        match self {
            Self::DeviceArm64 => "packages/ExpoModulesJSI",
            Self::SimulatorX86_64 => "packages/ExpoModulesJSI-sim-x86_64",
            Self::SimulatorArm64 => "packages/ExpoModulesJSI-sim-arm64",
        }
    }

    /// Returns the expected `MachOInspection::platform` string.
    #[must_use]
    pub const fn expected_macho_platform(self) -> &'static str {
        match self {
            Self::DeviceArm64 => "ios_device",
            Self::SimulatorX86_64 | Self::SimulatorArm64 => "ios_simulator",
        }
    }

    /// Returns `true` when targeting any iOS Simulator slice.
    #[must_use]
    pub const fn is_simulator(self) -> bool {
        !matches!(self, Self::DeviceArm64)
    }

    // Leave both child streams intact, including diagnostics interleaved by SwiftPM.
    pub(crate) fn emit_linker_note(self, format: OutputFormat, stderr: &mut dyn Write) {
        if self.is_simulator() && format == OutputFormat::Human {
            drop(writeln!(
                stderr,
                "note: The ld64.lld warning about unsupported linking for iOS Simulator is non-fatal on Linux. xdev checks the linked app before launch."
            ));
        }
    }

    /// Converts this runtime build target into the matching [`EcosystemIosTarget`].
    #[must_use]
    pub const fn to_ecosystem_target(self) -> EcosystemIosTarget {
        match self {
            Self::DeviceArm64 => EcosystemIosTarget::DeviceArm64,
            Self::SimulatorX86_64 => EcosystemIosTarget::SimulatorX86_64,
            Self::SimulatorArm64 => EcosystemIosTarget::SimulatorArm64,
        }
    }
}

/// Resolved simulator backend and device pair selected for iOS Simulator installation.
#[derive(Debug, Clone)]
pub struct SimInstallTarget {
    /// Discovered `simctl` backend (`xtoolbox simctl` or `xcrun simctl`).
    pub backend: SimctlBackend,
    /// Selected simulator device and effective architecture slice.
    pub device: ResolvedSimDevice,
}

/// Metadata recorded after booting, installing onto, and launching an app on a simulator.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SimLaunchOutcome {
    /// Selected simulator device UDID.
    pub udid: Option<String>,
    /// Selected simulator device display name.
    pub name: Option<String>,
    /// Process ID emitted by `simctl launch` when available.
    pub pid: Option<u32>,
}

/// Returns `true` when `main.jsbundle` should be exported and embedded in the app bundle.
///
/// Live-Metro Debug builds skip embedding a stale `__DEV__` `main.jsbundle` on both simulator
/// and physical USB targets so `RCTBundleURLProvider` and `EXDevLauncher` never fall back to a
/// broken or standalone local bundle on startup; Release and `--no-bundler` builds keep full
/// embedded bundles.
#[must_use]
pub const fn should_embed_js_bundle(options: &RunIosOptions, _target: LinuxBuildTarget) -> bool {
    !(matches!(options.configuration, BuildConfiguration::Debug)
        && matches!(options.bundler, BundlerPolicy::Start))
}

#[must_use]
pub(crate) fn format_dev_server_http_url(host: &str, port: u16) -> String {
    let trimmed = host.trim();
    if trimmed.contains(':') && !trimmed.starts_with('[') {
        format!("http://[{trimmed}]:{port}")
    } else {
        format!("http://{trimmed}:{port}")
    }
}

#[must_use]
pub(crate) fn live_metro_default_url(
    options: &RunIosOptions,
    target: LinuxBuildTarget,
    packager_host: Option<&str>,
) -> Option<String> {
    if should_embed_js_bundle(options, target) {
        return None;
    }
    let host = packager_host?.trim();
    (!host.is_empty()).then(|| format_dev_server_http_url(host, options.port))
}

const MAX_CACHE_INFO_PLIST_BYTES: u64 = 4 * 1024 * 1024;

#[must_use]
pub(crate) fn has_binary_info_plist(app_bundle_path: &Path) -> bool {
    let plist_path = app_bundle_path.join("Info.plist");
    if !is_regular_non_symlink_file(&plist_path, MAX_CACHE_INFO_PLIST_BYTES) {
        return false;
    }
    let Ok(mut file) = fs::File::open(&plist_path) else {
        return false;
    };
    let mut magic = [0u8; 8];
    file.read_exact(&mut magic).is_ok() && magic == *b"bplist00"
}

fn read_cached_plist_string(app_bundle_path: &Path, key: &str) -> Option<String> {
    let plist_path = app_bundle_path.join("Info.plist");
    if !is_regular_non_symlink_file(&plist_path, MAX_CACHE_INFO_PLIST_BYTES) {
        return None;
    }
    let bytes = read_bounded_bytes(&plist_path, MAX_CACHE_INFO_PLIST_BYTES).ok()?;
    let val = plist::from_bytes::<Value>(&bytes).ok()?;
    val.as_dictionary()?
        .get(key)
        .and_then(Value::as_string)
        .map(str::to_owned)
}

#[must_use]
pub(crate) fn cache_matches_live_metro_policy(
    app_bundle_path: &Path,
    embed_js_bundle: bool,
    expected_default_launcher_url: Option<&str>,
) -> bool {
    if embed_js_bundle {
        return true;
    }
    if app_bundle_path.join("main.jsbundle").exists() {
        return false;
    }
    let Some(expected_url) = expected_default_launcher_url else {
        return true;
    };
    read_cached_plist_string(app_bundle_path, "DEV_CLIENT_DEFAULT_LAUNCHER_URL").as_deref()
        == Some(expected_url)
}

fn parse_sdk_major_minor(raw: &str) -> Option<(u32, u32)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = match parts.next() {
        Some(m) => m.parse::<u32>().ok()?,
        None => 0,
    };
    Some((major, minor))
}

/// Failure detail returned when best-effort simulator discovery cannot yield a target.
#[derive(Debug)]
pub enum SimTargetLookupError {
    /// `simctl` was missing, unreadable, or failed to return a valid device inventory.
    SimctlFailed(XdevError),
    /// `simctl` returned an inventory, but no simulator matched the selector or filters.
    DeviceLookupFailed {
        /// Simulator inventory returned by `simctl list --json`.
        inventory: Box<SimFullInventory>,
        /// Matching error emitted by [`resolve_sim_device`].
        err: XdevError,
    },
}

/// Resolves the target Apple build slice (`DeviceArm64`, `SimulatorX86_64`, or `SimulatorArm64`)
/// and optional simulator installation handle for any Linux `xdev run:ios` build.
///
/// # Errors
///
/// Returns [`XdevError`] when `--arch universal` is passed for simulator builds, explicit
/// simulator installation lacks `simctl` or a matching device, an explicit `--device` matches
/// neither an attached USB device nor an available simulator, or `--device` auto-discovery finds
/// neither an available simulator nor an attached USB device for installation.
pub fn resolve_linux_build_target(
    options: &RunIosOptions,
    should_install: bool,
    env: &EnvSnapshot,
) -> Result<(LinuxBuildTarget, Option<SimInstallTarget>), XdevError> {
    let mut stderr = std::io::stderr();
    resolve_linux_build_target_with_stderr(options, should_install, env, &mut stderr)
}

/// [`resolve_linux_build_target`] variant writing target-selection diagnostics and `simctl`
/// fallback warnings to `stderr`.
///
/// # Errors
///
/// Returns [`XdevError`] under the same conditions as [`resolve_linux_build_target`].
pub fn resolve_linux_build_target_with_stderr(
    options: &RunIosOptions,
    should_install: bool,
    env: &EnvSnapshot,
    stderr: &mut dyn Write,
) -> Result<(LinuxBuildTarget, Option<SimInstallTarget>), XdevError> {
    if is_simulator_run_ios(options) {
        return resolve_explicit_simulator_target_with_stderr(options, should_install, env, stderr);
    }
    match &options.device {
        DeviceSelector::GenericBuildOnly => Ok((LinuxBuildTarget::DeviceArm64, None)),
        DeviceSelector::Named(name) => {
            resolve_named_device_target(options, name, should_install, env, stderr)
        }
        DeviceSelector::Auto | DeviceSelector::Ask => {
            resolve_auto_device_target(options, should_install, env, stderr)
        }
    }
}

fn resolve_named_device_target(
    options: &RunIosOptions,
    name: &str,
    should_install: bool,
    env: &EnvSnapshot,
    stderr: &mut dyn Write,
) -> Result<(LinuxBuildTarget, Option<SimInstallTarget>), XdevError> {
    let usb_devices = probe_usb_devices_best_effort(env);
    if let Some(usb) = usb_devices
        .iter()
        .find(|dev| dev.udid.eq_ignore_ascii_case(name))
    {
        emit_selected_usb(options.output_format, &usb.udid, stderr);
        return Ok((LinuxBuildTarget::DeviceArm64, None));
    }
    match try_resolve_sim_target(options, should_install, env) {
        Ok((target, sim_install, device)) => {
            emit_selected_simulator(options.output_format, &device, stderr);
            Ok((target, sim_install))
        }
        Err(SimTargetLookupError::DeviceLookupFailed { inventory, err }) => Err(
            format_unmatched_device_error(name, &err, Some(inventory.as_ref()), &usb_devices),
        ),
        Err(SimTargetLookupError::SimctlFailed(err)) => Err(
            format_unmatched_device_simctl_failed_error(name, &err, &usb_devices),
        ),
    }
}

fn resolve_auto_device_target(
    options: &RunIosOptions,
    should_install: bool,
    env: &EnvSnapshot,
    stderr: &mut dyn Write,
) -> Result<(LinuxBuildTarget, Option<SimInstallTarget>), XdevError> {
    match try_resolve_sim_target(options, should_install, env) {
        Ok((target, sim_install, device)) => {
            emit_selected_simulator(options.output_format, &device, stderr);
            Ok((target, sim_install))
        }
        Err(lookup_err) => {
            let usb_devices = probe_usb_devices_best_effort(env);
            if let SimTargetLookupError::SimctlFailed(err) = &lookup_err {
                let target_desc = if usb_devices.is_empty() && !should_install {
                    "generic arm64 device build"
                } else {
                    "USB device discovery"
                };
                drop(writeln!(
                    stderr,
                    "warning: simulator lookup via simctl failed ({err}); falling back to {target_desc}"
                ));
            }
            if let Some(usb) = usb_devices.first() {
                emit_selected_usb(options.output_format, &usb.udid, stderr);
                return Ok((LinuxBuildTarget::DeviceArm64, None));
            }
            if !should_install {
                return Ok((LinuxBuildTarget::DeviceArm64, None));
            }
            Err(XdevError::new(
                ErrorCode::ProjectNotFound,
                "no available iOS simulator or connected USB iOS device found",
            )
            .with_hint(
                "boot or create a simulator (`xdev sim list`), connect a USB iOS device (`xdev devices`), or pass `--device generic` / `--no-install`",
            ))
        }
    }
}

fn resolve_explicit_simulator_target_with_stderr(
    options: &RunIosOptions,
    should_install: bool,
    env: &EnvSnapshot,
    stderr: &mut dyn Write,
) -> Result<(LinuxBuildTarget, Option<SimInstallTarget>), XdevError> {
    if options.sim_arch == Some(SimArch::Universal) {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "`xdev run:ios --simulator` builds a single slice (`x86_64` or `arm64`), not `universal`",
        )
        .with_hint(
            "pass `--arch x86_64` or `--arch arm64`, or omit `--arch` for host/runtime auto-selection",
        ));
    }
    if !should_install {
        let target = match options.sim_arch {
            Some(SimArch::Arm64) => LinuxBuildTarget::SimulatorArm64,
            Some(SimArch::X86_64) => LinuxBuildTarget::SimulatorX86_64,
            Some(SimArch::Universal) | None => default_host_sim_target(),
        };
        return Ok((target, None));
    }

    let mut backend = SimctlBackend::discover(HostPlatform::Linux, env)?;
    backend.allow_host_port(options.port);
    let inventory = backend.list_inventory()?;
    let device = match resolve_sim_device_for_host(&inventory, options) {
        Ok(device) => device,
        Err(err) => {
            if let DeviceSelector::Named(name) = &options.device {
                return Err(format_unmatched_device_error(
                    name,
                    &err,
                    Some(&inventory),
                    &[],
                ));
            }
            return Err(err);
        }
    };
    emit_selected_simulator(options.output_format, &device, stderr);
    let target = sim_target_for_device(&device);
    Ok((target, Some(SimInstallTarget { backend, device })))
}

pub(crate) fn try_resolve_sim_target(
    options: &RunIosOptions,
    should_install: bool,
    env: &EnvSnapshot,
) -> Result<
    (
        LinuxBuildTarget,
        Option<SimInstallTarget>,
        ResolvedSimDevice,
    ),
    SimTargetLookupError,
> {
    let mut backend = SimctlBackend::discover(HostPlatform::Linux, env)
        .map_err(SimTargetLookupError::SimctlFailed)?;
    backend.allow_host_port(options.port);
    let inventory = backend
        .list_inventory()
        .map_err(SimTargetLookupError::SimctlFailed)?;
    let device = resolve_sim_device_for_host(&inventory, options).map_err(|err| {
        SimTargetLookupError::DeviceLookupFailed {
            inventory: Box::new(inventory.clone()),
            err,
        }
    })?;
    let target = sim_target_for_device(&device);
    let sim_install = if should_install {
        Some(SimInstallTarget {
            backend,
            device: device.clone(),
        })
    } else {
        None
    };
    Ok((target, sim_install, device))
}

/// Prints the selected simulator device (`Using simulator "<name>" (<udid>)`) to `stderr` in
/// human-output mode.
pub fn emit_selected_simulator(
    output_format: OutputFormat,
    device: &ResolvedSimDevice,
    stderr: &mut dyn Write,
) {
    if output_format == OutputFormat::Human {
        drop(writeln!(
            stderr,
            "Using simulator \"{}\" ({})",
            device.device.name, device.device.udid
        ));
    }
}

/// Prints the selected USB device (`Using USB device <udid>`) to `stderr` in human-output mode.
pub fn emit_selected_usb(output_format: OutputFormat, udid: &str, stderr: &mut dyn Write) {
    if output_format == OutputFormat::Human {
        drop(writeln!(stderr, "Using USB device {udid}"));
    }
}

/// Formats available simulators from `inventory` into a compact comma-separated summary.
#[must_use]
pub fn format_available_simulators(inventory: Option<&SimFullInventory>) -> String {
    const DISPLAY_MAX: usize = 12;
    let Some(inventory) = inventory else {
        return "none".to_owned();
    };
    let available: Vec<String> = inventory
        .devices
        .values()
        .flatten()
        .filter(|dev| dev.is_available)
        .map(|dev| format!("\"{}\" ({}, {})", dev.name, dev.udid, dev.state))
        .collect();
    if available.is_empty() {
        return "none".to_owned();
    }
    if available.len() > DISPLAY_MAX {
        let mut shown: Vec<String> = available.iter().take(DISPLAY_MAX).cloned().collect();
        shown.push(format!("... ({} total)", available.len()));
        return shown.join(", ");
    }
    available.join(", ")
}

/// Formats attached USB iOS devices into a compact comma-separated summary.
#[must_use]
pub fn format_connected_usb_devices(usb_devices: &[UsbDevice]) -> String {
    const DISPLAY_MAX: usize = 12;
    if usb_devices.is_empty() {
        return "none".to_owned();
    }
    let items: Vec<String> = usb_devices
        .iter()
        .take(DISPLAY_MAX)
        .map(|dev| format!("{} ({})", dev.udid, dev.connection_type))
        .collect();
    if usb_devices.len() > DISPLAY_MAX {
        return format!("{}, ... ({} total)", items.join(", "), usb_devices.len());
    }
    items.join(", ")
}

/// Builds an actionable fail-fast error listing available simulators and connected USB devices when
/// an explicit `--device` selector fails to match.
#[must_use]
pub fn format_unmatched_device_error(
    selector: &str,
    sim_err: &XdevError,
    inventory: Option<&SimFullInventory>,
    usb_devices: &[UsbDevice],
) -> XdevError {
    let sims = format_available_simulators(inventory);
    let usb = format_connected_usb_devices(usb_devices);
    let code = if sim_err.code() == ErrorCode::InvalidArgument {
        ErrorCode::InvalidArgument
    } else {
        ErrorCode::ProjectNotFound
    };
    let base_msg = if sim_err.code() == ErrorCode::InvalidArgument {
        sim_err.message().to_owned()
    } else {
        format!(
            "requested device `{selector}` was not found as a connected USB device or available simulator"
        )
    };
    let hint = sim_err.hint().map_or_else(
        || "run `xdev sim list` or `xdev devices`, or pass `--device generic`".to_owned(),
        |existing| {
            format!("{existing}; run `xdev sim list` or `xdev devices`, or pass `--device generic`")
        },
    );
    XdevError::new(
        code,
        format!("{base_msg} (available simulators: {sims}; connected USB devices: {usb})"),
    )
    .with_hint(hint)
}

/// Builds an actionable fail-fast error when an explicit `--device` selector did not match any
/// connected USB device and simulator lookup via `simctl` also failed.
#[must_use]
pub fn format_unmatched_device_simctl_failed_error(
    selector: &str,
    simctl_err: &XdevError,
    usb_devices: &[UsbDevice],
) -> XdevError {
    let usb = format_connected_usb_devices(usb_devices);
    let hint = simctl_err.hint().map_or_else(
        || "connect the device over USB (`xdev devices`), repair `simctl` (`xdev doctor`), or pass `--device generic`".to_owned(),
        |existing| format!("{existing}; connect the device over USB (`xdev devices`) or pass `--device generic`"),
    );
    XdevError::new(
        simctl_err.code(),
        format!(
            "requested device `{selector}` did not match any connected USB device (connected USB devices: {usb}), and simulator lookup failed: {simctl_err}"
        ),
    )
    .with_hint(hint)
}

const fn sim_target_for_device(device: &ResolvedSimDevice) -> LinuxBuildTarget {
    match device.effective_arch {
        SimArch::X86_64 => LinuxBuildTarget::SimulatorX86_64,
        SimArch::Arm64 | SimArch::Universal => LinuxBuildTarget::SimulatorArm64,
    }
}

const fn default_host_sim_target() -> LinuxBuildTarget {
    if cfg!(target_arch = "x86_64") {
        LinuxBuildTarget::SimulatorX86_64
    } else {
        LinuxBuildTarget::SimulatorArm64
    }
}

pub(crate) fn resolve_sim_device_for_host(
    inventory: &SimFullInventory,
    options: &RunIosOptions,
) -> Result<ResolvedSimDevice, XdevError> {
    if let Some(arch) = options.sim_arch {
        return resolve_sim_device(inventory, &options.device, options.sim_os, Some(arch));
    }
    if cfg!(target_arch = "x86_64")
        && let Ok(x64) = resolve_sim_device(
            inventory,
            &options.device,
            options.sim_os,
            Some(SimArch::X86_64),
        )
    {
        return Ok(x64);
    }
    resolve_sim_device(inventory, &options.device, options.sim_os, None)
}

pub(crate) fn validate_app_name(name: &str) -> Result<(), XdevError> {
    if Path::new(name).file_name() != Some(OsStr::new(name)) {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "app name must be a filename",
        ));
    }
    Ok(())
}

pub(crate) fn configured_subdir(base: &str, configuration: BuildConfiguration) -> PathBuf {
    match configuration {
        BuildConfiguration::Debug => PathBuf::from(base),
        BuildConfiguration::Release => PathBuf::from(format!("{base}-release")),
    }
}

// Codegen, overlay and index paths are shared by all targets in one build root.
pub(crate) fn lock_build(root: &SafeOutputRoot) -> Result<fs::File, XdevError> {
    let mut stderr = std::io::stderr();
    lock_build_with_stderr(root, &mut stderr)
}

pub(crate) fn read_lock_holder_pid(path: &Path) -> String {
    let Ok(bytes) = read_bounded_bytes(path, 128) else {
        return "unknown".to_owned();
    };
    let text = String::from_utf8_lossy(&bytes);
    let trimmed = text.trim();
    let token = trimmed
        .strip_prefix("pid=")
        .unwrap_or(trimmed)
        .split_whitespace()
        .next()
        .unwrap_or("");
    if !token.is_empty() && token.bytes().all(|b| b.is_ascii_digit()) {
        token.to_owned()
    } else {
        "unknown".to_owned()
    }
}

pub(crate) fn lock_build_with_stderr(
    root: &SafeOutputRoot,
    stderr: &mut dyn Write,
) -> Result<fs::File, XdevError> {
    let path = root.assert_contained(Path::new("native-build.lock"))?;
    if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("symlinked build lock file: {}", path.display()),
        ));
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|err| XdevError::io(&path, &err))?;

    let mut acquired = false;
    for _ in 0..8 {
        match file.try_lock() {
            Ok(()) => {
                acquired = true;
                break;
            }
            Err(fs::TryLockError::WouldBlock) => {
                let pid = read_lock_holder_pid(&path);
                drop(writeln!(
                    stderr,
                    "waiting for build lock {} (held by PID {pid})...",
                    path.display()
                ));
                drop(stderr.flush());
                retry_interrupted(|| file.lock()).map_err(|err| XdevError::io(&path, &err))?;
                acquired = true;
                break;
            }
            Err(fs::TryLockError::Error(err)) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(fs::TryLockError::Error(err)) => return Err(XdevError::io(&path, &err)),
        }
    }
    if !acquired {
        retry_interrupted(|| file.lock()).map_err(|err| XdevError::io(&path, &err))?;
    }

    let pid_line = format!("{}\n", std::process::id());
    file.set_len(0).map_err(|err| XdevError::io(&path, &err))?;
    file.seek(SeekFrom::Start(0))
        .map_err(|err| XdevError::io(&path, &err))?;
    file.write_all(pid_line.as_bytes())
        .map_err(|err| XdevError::io(&path, &err))?;
    file.flush().map_err(|err| XdevError::io(&path, &err))?;
    Ok(file)
}

pub(crate) fn reset_generated(root: &SafeOutputRoot, relative: &str) -> Result<(), XdevError> {
    let path = root.assert_contained(Path::new(relative))?;
    let result = if path.is_dir() {
        fs::remove_dir_all(&path)
    } else {
        fs::remove_file(&path)
    };
    match result {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(XdevError::io(&path, &err)),
        _ => Ok(()),
    }
}

pub(crate) fn require_bundle(path: &Path) -> Result<(), XdevError> {
    if !path
        .symlink_metadata()
        .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
    {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "bundler did not produce a non-empty file at {}",
                path.display()
            ),
        ));
    }
    Ok(())
}

/// Validates that a symlink inside an `.app` bundle uses a relative target staying within `app_root`.
///
/// # Errors
///
/// Returns [`XdevError`] if reading the symlink target fails.
pub(crate) fn is_safe_internal_symlink(
    app_root: &Path,
    link_path: &Path,
) -> Result<bool, XdevError> {
    let target = fs::read_link(link_path).map_err(|err| XdevError::io(link_path, &err))?;
    Ok(!target.is_absolute()
        && link_path
            .canonicalize()
            .is_ok_and(|dest| dest.starts_with(app_root)))
}

pub(crate) fn cache_app_path(
    build_dir: &Path,
    fingerprint: &str,
    name: &str,
) -> Result<PathBuf, XdevError> {
    validate_app_name(name)?;
    let root = SafeOutputRoot::open_or_create(build_dir)?;
    let dir = xdev_core::fingerprint::fingerprint_app_dir(root.path(), fingerprint);
    root.assert_contained(&dir.join(format!("{name}.app")))
}

pub(crate) fn cache_matches_target(
    hit: &xdev_core::fingerprint::CachedBuildEntry,
    build_dir: &Path,
    target: LinuxBuildTarget,
    expected_sdk_version: Option<&str>,
    require_plist_sdk: bool,
) -> bool {
    let app_bundle_path = &hit.app_bundle_path;
    if !cache_app_path(build_dir, &hit.fingerprint, &hit.app_name)
        .is_ok_and(|expected| expected == *app_bundle_path)
        || app_bundle_path.join("Info.plist").is_symlink()
        || app_bundle_path.join(&hit.app_name).is_symlink()
    {
        return false;
    }
    let Ok(rpath) = verify_rpath_for_target(app_bundle_path, &hit.app_name, target) else {
        return false;
    };
    let Some(expected) = expected_sdk_version.and_then(parse_sdk_major_minor) else {
        return true;
    };
    if rpath.sdk_version.as_deref().and_then(parse_sdk_major_minor) != Some(expected) {
        return false;
    }
    if !require_plist_sdk {
        return true;
    }
    read_cached_plist_string(app_bundle_path, "DTPlatformVersion")
        .as_deref()
        .and_then(parse_sdk_major_minor)
        == Some(expected)
}

fn prune_static_frameworks_in_app_bundle(root: &SafeOutputRoot) -> Result<(), XdevError> {
    prune_static_frameworks_in_dir(root, Path::new("Frameworks"))?;
    for extension in app_extension_bundles(root.path())? {
        prune_static_frameworks_in_dir(root, &Path::new(&extension.label()).join("Frameworks"))?;
    }
    Ok(())
}

fn prune_static_frameworks_in_dir(
    root: &SafeOutputRoot,
    relative_dir: &Path,
) -> Result<(), XdevError> {
    let fws_dir = root.path().join(relative_dir);
    if !non_symlink_dir(&fws_dir) {
        return Ok(());
    }
    let entries = fs::read_dir(&fws_dir).map_err(|err| XdevError::io(&fws_dir, &err))?;
    for entry in entries {
        let entry = entry.map_err(|err| XdevError::io(&fws_dir, &err))?;
        let fw_path = entry.path();
        if !non_symlink_dir(&fw_path) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(stem) = name.strip_suffix(".framework") else {
            continue;
        };
        if stem.is_empty() || Path::new(stem).file_name() != Some(OsStr::new(stem)) {
            continue;
        }
        let fw_bin = fw_path.join(stem);
        if is_regular_non_symlink_file(&fw_bin, u64::MAX) && is_static_archive_binary(&fw_bin)? {
            let contained = root.assert_contained(&relative_dir.join(&name))?;
            fs::remove_dir_all(&contained).map_err(|err| XdevError::io(&contained, &err))?;
        }
    }
    Ok(())
}

/// Folder of the build root for the entitlements that the linker reads.
const LINKED_ENTITLEMENTS_DIR: &str = "LinkedEntitlements";

/// Writes `entitlements` for the linker and returns the Swift linker flags that place them in the
/// program's `__TEXT,__entitlements` section, where a simulator reads them.
///
/// A signature cannot hold them for a Mac: macOS refuses to start an ad-hoc signed app whose
/// signature has, for example, an `application-identifier`. The file name depends on the content,
/// so `SwiftPM` links again when the entitlements change.
///
/// # Errors
///
/// Returns [`XdevError`] when the file cannot be written inside `root`.
fn linked_entitlements_flags(
    root: &SafeOutputRoot,
    product: &str,
    entitlements: &[u8],
) -> Result<Vec<String>, XdevError> {
    let digest = format!("{:x}", Sha256::digest(entitlements));
    let digest = digest.get(..16).unwrap_or(&digest);
    let path = root
        .path()
        .join(LINKED_ENTITLEMENTS_DIR)
        .join(format!("{product}-{digest}.plist"));
    root.write_if_changed(&path, entitlements)?;
    let path = path.to_string_lossy();
    Ok(["-sectcreate", "__TEXT", "__entitlements", &path]
        .iter()
        .flat_map(|flag| ["-Xlinker".to_owned(), (*flag).to_owned()])
        .collect())
}

/// Returns the linker flags of a simulator app that has the entitlements of every simulator app.
///
/// # Errors
///
/// Returns [`XdevError`] when the entitlements cannot be written inside `root`.
pub(crate) fn simulator_app_linker_flags(
    root: &SafeOutputRoot,
    app_name: &str,
    bundle_id: &str,
) -> Result<Vec<String>, XdevError> {
    simulator_linker_flags(root, app_name, bundle_id, None)
}

/// Returns the linker flags of the simulator program `product`: an ad-hoc signature, and
/// `entitlements` or those of every simulator app.
///
/// # Errors
///
/// Returns [`XdevError`] when the entitlements cannot be written inside `root`.
pub(crate) fn simulator_linker_flags(
    root: &SafeOutputRoot,
    product: &str,
    bundle_id: &str,
    entitlements: Option<&[u8]>,
) -> Result<Vec<String>, XdevError> {
    let default = SimulatorEntitlements::for_bundle_id(bundle_id).to_xml_plist()?;
    let mut flags = vec!["-Xlinker".to_owned(), "-adhoc_codesign".to_owned()];
    flags.extend(linked_entitlements_flags(
        root,
        product,
        entitlements.unwrap_or(&default),
    )?);
    Ok(flags)
}

/// Prepares a simulator `.app` bundle by pruning statically linked `.framework` archives,
/// optionally stripping stale `main.jsbundle`, patching `Info.plist` for `iphonesimulator`, and
/// applying ad-hoc Mach-O code signatures.
///
/// # Errors
///
/// Returns [`XdevError`] if `Info.plist` cannot be read/patched, static framework pruning fails, or
/// ad-hoc signing fails.
pub fn prepare_simulator_app_bundle(
    app_bundle_path: &Path,
    app_name: &str,
    target: LinuxBuildTarget,
    strip_dev_jsbundle: bool,
) -> Result<(), XdevError> {
    validate_app_name(app_name)?;
    let root = SafeOutputRoot::open_or_create(app_bundle_path)?;
    prune_static_frameworks_in_app_bundle(&root)?;
    let plist_path = root.assert_contained(Path::new("Info.plist"))?;
    if strip_dev_jsbundle {
        reset_generated(&root, "main.jsbundle")?;
        reset_generated(&root, "main.hbc")?;
    }
    let raw_plist = read_bounded_bytes(&plist_path, MAX_CACHE_INFO_PLIST_BYTES)
        .map_err(|err| XdevError::io(&plist_path, &err))?;
    let binary = root.assert_contained(Path::new(app_name))?;
    let inspection =
        xdev_core::macho::inspect_macho_file_for_cputype(&binary, Some(target.cputype()), false)?;
    let stamped = xdev_core::plist_util::stamp_ios_sdk_info_plist(
        &raw_plist,
        inspection.sdk_version.as_deref().unwrap_or_default(),
        true,
    )?;
    let patched =
        patch_simulator_app_info_plist(&stamped, target == LinuxBuildTarget::SimulatorX86_64)?;
    if patched != raw_plist {
        root.write_if_changed(&plist_path, &patched)?;
    }
    let _sign_report = adhoc_sign_app_bundle(app_bundle_path, app_name, target.cputype())?;
    Ok(())
}

/// Converts an assembled `.app` bundle's `Info.plist` into binary plist (`bplist00`) format
/// inside `app_bundle_path`, matching Xcode's `INFOPLIST_OUTPUT_FORMAT = binary`, and prunes
/// any statically linked `.framework` archives from `Frameworks/`.
///
/// # Errors
///
/// Returns [`XdevError`] if `Info.plist` escapes the bundle root, exceeds size limits, fails
/// plist parsing/serialization, or pruning fails.
pub fn finalize_app_bundle_info_plist(app_bundle_path: &Path) -> Result<(), XdevError> {
    let root = SafeOutputRoot::open_or_create(app_bundle_path)?;
    prune_static_frameworks_in_app_bundle(&root)?;
    let plist_path = root.assert_contained(Path::new("Info.plist"))?;
    let raw_plist = read_bounded_bytes(&plist_path, MAX_CACHE_INFO_PLIST_BYTES)
        .map_err(|err| XdevError::io(&plist_path, &err))?;
    let binary = convert_info_plist_to_binary(&raw_plist)?;
    if binary != raw_plist {
        root.write_if_changed(&plist_path, &binary)?;
    }
    normalize_app_bundle_permissions(&root)?;
    Ok(())
}

#[cfg(unix)]
fn ensure_world_readable_mode(path: &Path, cur_mode: u32) -> Result<(), XdevError> {
    use std::os::unix::fs::PermissionsExt as _;

    let perm = cur_mode & 0o777;
    if (perm & 0o111) != 0 {
        let want = perm | 0o755;
        if perm != want {
            fs::set_permissions(path, fs::Permissions::from_mode(want))
                .map_err(|err| XdevError::io(path, &err))?;
        }
    } else if (perm & 0o444) != 0o444 {
        fs::set_permissions(path, fs::Permissions::from_mode(perm | 0o644))
            .map_err(|err| XdevError::io(path, &err))?;
    }
    Ok(())
}

#[cfg(unix)]
fn normalize_bundle_dir_permissions(dir: &Path, depth: usize) -> Result<(), XdevError> {
    use std::os::unix::fs::PermissionsExt as _;

    const DEPTH_MAX: usize = 64;
    if depth > DEPTH_MAX {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "excessive app bundle nesting depth while normalizing permissions",
        ));
    }
    let dir_meta = fs::symlink_metadata(dir).map_err(|err| XdevError::io(dir, &err))?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Ok(());
    }
    let dir_perm = dir_meta.permissions().mode() & 0o777;
    if (dir_perm & 0o755) != 0o755 {
        fs::set_permissions(dir, fs::Permissions::from_mode(dir_perm | 0o755))
            .map_err(|err| XdevError::io(dir, &err))?;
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
            normalize_bundle_dir_permissions(&path, depth + 1)?;
        } else if meta.is_file() {
            ensure_world_readable_mode(&path, meta.permissions().mode())?;
        }
    }
    Ok(())
}

fn normalize_app_bundle_permissions(root: &SafeOutputRoot) -> Result<(), XdevError> {
    #[cfg(unix)]
    {
        normalize_bundle_dir_permissions(root.path(), 0)?;
    }
    #[cfg(not(unix))]
    {
        let _ = root;
    }
    Ok(())
}

/// Boots the simulator if needed, installs `app_bundle_path`, invokes `before_launch`, and
/// launches `bundle_id` via `simctl` with optional `launch_args`.
///
/// # Errors
///
/// Returns [`XdevError`] if no simulator target was resolved, booting/installing fails,
/// `before_launch` aborts, or `simctl launch` fails.
pub fn install_and_launch_on_simulator(
    sim_install: Option<&SimInstallTarget>,
    app_bundle_path: &Path,
    bundle_id: &str,
    launch_args: &[String],
    mut before_launch: Option<BeforeLaunchHook<'_>>,
) -> Result<SimLaunchOutcome, XdevError> {
    let Some(sim) = sim_install else {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            "simulator installation requested but no simulator device was resolved",
        ));
    };
    if let Some(hook) = before_launch.as_mut() {
        hook(LaunchStage::Installing)?;
    }
    let _boot = sim.backend.boot_if_needed(&sim.device.device.udid)?;
    sim.backend
        .install_app(&sim.device.device.udid, app_bundle_path)?;
    if let Some(hook) = before_launch {
        hook(LaunchStage::Launching { bundle_id })?;
    }
    let launch = sim.backend.launch_app(
        &sim.device.device.udid,
        bundle_id,
        launch_args,
        &BTreeMap::new(),
    )?;
    Ok(SimLaunchOutcome {
        udid: Some(sim.device.device.udid.clone()),
        name: Some(sim.device.device.name.clone()),
        pid: launch.pid,
    })
}

/// Runs pure-Rust `@rpath` Link Verification Gate on `app_bundle_path` and asserts that the
/// main executable's Mach-O platform matches `target`.
///
/// # Errors
///
/// Returns [`XdevError`] if any dynamic library is missing or the Mach-O platform mismatches.
pub fn verify_rpath_for_target(
    app_bundle_path: &Path,
    app_name: &str,
    target: LinuxBuildTarget,
) -> Result<RpathAuditReport, XdevError> {
    validate_app_name(app_name)?;
    let rpath_audit = verify_app_rpath_for_cpu(app_bundle_path, app_name, Some(target.cputype()))?;
    if !rpath_audit.missing_libraries.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "Link Verification Gate failed: missing or mismatched @rpath libraries: {}",
                rpath_audit.missing_libraries.join(", ")
            ),
        ));
    }
    let expected = target.expected_macho_platform();
    if rpath_audit.platform.as_deref() != Some(expected) {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "Link Verification Gate failed: expected Mach-O platform `{expected}` for {}, got `{}`",
                target.triple(),
                rpath_audit.platform.as_deref().unwrap_or("unknown"),
            ),
        ));
    }
    Ok(rpath_audit)
}

/// Returns `true` when `options` targets a simulator device via flags or selector.
#[must_use]
pub fn is_simulator_run_ios(options: &RunIosOptions) -> bool {
    options.simulator
        || options.sim_os.is_some()
        || options.sim_arch.is_some()
        || matches!(&options.device, DeviceSelector::Named(name) if name.eq_ignore_ascii_case("booted"))
}

/// Returns attached `usbmuxd` devices, treating a missing or unreachable socket as empty.
#[must_use]
pub fn probe_usb_devices_best_effort(env: &EnvSnapshot) -> Vec<UsbDevice> {
    let sock = resolve_usbmuxd_socket(env);
    list_usb_devices(&sock).unwrap_or_default()
}

/// Returns `true` when `usbmuxd` reports an attached USB device matching `udid` (case-insensitive).
#[must_use]
pub fn usb_device_udid_attached(env: &EnvSnapshot, udid: &str) -> bool {
    probe_usb_devices_best_effort(env)
        .iter()
        .any(|dev| dev.udid.eq_ignore_ascii_case(udid))
}

/// Point between a finished native build and the app launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchStage<'a> {
    /// The app is built and its installation is about to start.
    Installing,
    /// The app is installed and is launched next.
    Launching {
        /// Bundle identifier of the installed app after signing.
        bundle_id: &'a str,
    },
}

/// Optional callback invoked around app installation, for example to start Metro and to wait for
/// its HTTP `/status` readiness strictly before launch. An error stops the run.
pub type BeforeLaunchHook<'a> = &'a mut dyn FnMut(LaunchStage<'_>) -> Result<(), XdevError>;

/// Default Expo dev-only modules excluded when building a standalone offline embedded bundle.
pub const DEFAULT_STANDALONE_EXCLUDES: [&str; 4] = [
    "expo-dev-client",
    "expo-dev-launcher",
    "expo-dev-menu",
    "expo-dev-menu-interface",
];

/// Resolves excluded Expo modules for Release / `--no-bundler` builds unless overridden.
#[must_use]
pub fn resolve_excluded_expo_modules(
    configuration: BuildConfiguration,
    bundler: BundlerPolicy,
    env: &EnvSnapshot,
) -> Vec<String> {
    if let Some(raw) = &env.exclude_expo {
        return raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
    }
    if bundler == BundlerPolicy::Skip || configuration == BuildConfiguration::Release {
        return DEFAULT_STANDALONE_EXCLUDES
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
    }
    Vec::new()
}

fn resolve_default_packager_host_with_mode(
    configuration: BuildConfiguration,
    bundler: BundlerPolicy,
    mode: MetroHostMode,
    env: &EnvSnapshot,
) -> Option<String> {
    if configuration == BuildConfiguration::Release || bundler == BundlerPolicy::Skip {
        return env.packager_hostname.clone();
    }
    Some(resolve_advertise_host(mode, env))
}

/// Resolves the advertised Metro host embedded into Debug dev-client builds cleanly.
#[must_use]
pub fn resolve_default_packager_host(
    configuration: BuildConfiguration,
    bundler: BundlerPolicy,
    env: &EnvSnapshot,
) -> Option<String> {
    resolve_default_packager_host_with_mode(configuration, bundler, MetroHostMode::Lan, env)
}

/// Resolves the advertised Metro host for `target`: simulator builds default to loopback
/// (`127.0.0.1`, reachable inside `xsim` containers and macOS Simulator), while physical
/// device builds default to the host LAN IPv4 address. Explicit `REACT_NATIVE_PACKAGER_HOSTNAME`
/// always overrides both defaults.
#[must_use]
pub fn resolve_default_packager_host_for_target(
    configuration: BuildConfiguration,
    bundler: BundlerPolicy,
    target: LinuxBuildTarget,
    env: &EnvSnapshot,
) -> Option<String> {
    let mode = if target.is_simulator() {
        MetroHostMode::Localhost
    } else {
        MetroHostMode::Lan
    };
    resolve_default_packager_host_with_mode(configuration, bundler, mode, env)
}

/// Constructs a canonical default [`FingerprintContext`] shared by `xdev plan`,
/// `xdev fingerprint`, and the default `xdev run:ios` build pipeline.
#[must_use]
pub fn default_fingerprint_context(
    project_dir: &Path,
    kind: ProjectKind,
    configuration: BuildConfiguration,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
) -> FingerprintContext {
    let excluded_modules = if kind == ProjectKind::Expo {
        resolve_excluded_expo_modules(configuration, BundlerPolicy::Start, env)
    } else {
        Vec::new()
    };
    let extra_native_dirs = if kind == ProjectKind::NitroUi {
        read_nitro_ui_app_config(project_dir)
            .map_or_default(|cfg| vec![PathBuf::from(cfg.ios.project)])
    } else {
        Vec::new()
    };
    let packager_host = resolve_default_packager_host(configuration, BundlerPolicy::Start, env);
    FingerprintContext {
        kind,
        configuration,
        target_triple: None,
        scheme: None,
        metro_port: Some(8081),
        packager_host,
        bundler_policy: Some(BundlerPolicy::Start),
        swift_version: probe.swift_version.clone(),
        darwin_sdk_version: probe.darwin_sdk.as_ref().map(|s| s.sdk_version.clone()),
        xdev_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        xtool_version: probe.xtool_version.clone(),
        excluded_modules,
        extra_native_dirs,
    }
}

/// Resolves the shared `xdev` cache base directory without falling back to `build_root`.
pub(crate) fn resolve_cache_base(env: &EnvSnapshot) -> Option<PathBuf> {
    if let Some(explicit) = &env.xdev_cache_dir {
        return Some(explicit.clone());
    }
    if let Some(xtb_cache) = &env.xtoolbox_cache_dir {
        return Some(xtb_cache.join("xdev"));
    }
    if let Some(xdg_cache) = &env.xdg_cache_home {
        return Some(xdg_cache.join("xdev"));
    }
    if let Some(xtb) = &env.xtoolbox_home {
        return Some(xtb.join("cache/xdev"));
    }
    if let Some(home) = &env.home {
        return Some(home.join(".cache/xdev"));
    }
    None
}

/// Derives a collision-resistant cache directory key (`<slug>-<16-hex>`) for `project_dir`.
///
/// Canonicalizes `project_dir` when possible so relative or symlinked invocations share the same
/// build cache slot while identically named directories at different paths remain isolated.
#[must_use]
/// Converts the low 4 bits of a byte into a lowercase hexadecimal digit.
const fn hex_nibble(nibble: u8) -> char {
    match nibble & 0x0f {
        0 => '0',
        1 => '1',
        2 => '2',
        3 => '3',
        4 => '4',
        5 => '5',
        6 => '6',
        7 => '7',
        8 => '8',
        9 => '9',
        10 => 'a',
        11 => 'b',
        12 => 'c',
        13 => 'd',
        14 => 'e',
        _ => 'f',
    }
}

pub fn project_cache_key(project_dir: &Path) -> String {
    let canonical = fs::canonicalize(project_dir).unwrap_or_else(|_| project_dir.to_path_buf());
    let raw_name = canonical
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let mut slug = String::new();
    let mut prev_dash = true;
    for ch in raw_name.chars() {
        if slug.len() >= 32 {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && slug.len() < 31 {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        slug.push_str("project");
    }

    let digest = Sha256::digest(canonical.as_os_str().as_encoded_bytes());
    let mut hex16 = String::with_capacity(16);
    for &byte in digest.iter().take(8) {
        hex16.push(hex_nibble(byte >> 4));
        hex16.push(hex_nibble(byte));
    }
    format!("{slug}-{hex16}")
}

/// Resolves the project's isolated build directory.
///
/// Precedence:
/// 1. `XDEV_BUILD_DIR`
/// 2. `<cache_base>/projects/<project_cache_key>/build` (where `<cache_base>` follows
///    `XDEV_CACHE_DIR` -> `XTOOLBOX_CACHE_DIR/xdev` -> `XDG_CACHE_HOME/xdev` ->
///    `XTOOLBOX_HOME/cache/xdev` -> `HOME/.cache/xdev`)
/// 3. `<project_dir>/.xdev/build` fallback when no build or cache env is configured
#[must_use]
pub fn resolve_build_root(project_dir: &Path, env: &EnvSnapshot) -> PathBuf {
    if let Some(explicit) = &env.xdev_build_dir {
        return explicit.clone();
    }
    if let Some(cache_base) = resolve_cache_base(env) {
        return cache_base
            .join("projects")
            .join(project_cache_key(project_dir))
            .join("build");
    }
    project_dir.join(".xdev/build")
}

/// Resolves the shared cross-project download/extraction cache directory.
///
/// Precedence:
/// 1. `XDEV_CACHE_DIR`
/// 2. `XTOOLBOX_CACHE_DIR/xdev`
/// 3. `XDG_CACHE_HOME/xdev`
/// 4. `XTOOLBOX_HOME/cache/xdev`
/// 5. `HOME/.cache/xdev`
/// 6. `<build_root>/cache`
#[must_use]
pub fn resolve_shared_cache_dir(env: &EnvSnapshot, build_root: &Path) -> PathBuf {
    resolve_cache_base(env).unwrap_or_else(|| build_root.join("cache"))
}

/// Returns the shared extracted XCFramework directory beneath [`resolve_shared_cache_dir`].
#[must_use]
pub fn resolve_shared_frameworks_dir(env: &EnvSnapshot, build_root: &Path) -> PathBuf {
    resolve_shared_cache_dir(env, build_root).join("frameworks")
}

/// Constructs an [`ArtifactFetchPolicy`] from the explicit [`EnvSnapshot`].
#[must_use]
pub fn artifact_fetch_policy(env: &EnvSnapshot) -> ArtifactFetchPolicy {
    ArtifactFetchPolicy {
        maven_base_url: env.xdev_maven_base_url.clone(),
        offline: env.xdev_offline,
    }
}

/// Prepends `swift_bin`'s parent directory onto `existing_path` for `xtool` subprocesses.
#[must_use]
pub fn prepend_swift_path(swift_bin: &Path, existing_path: &str) -> String {
    let dir = swift_bin.parent().unwrap_or(swift_bin);
    if existing_path.is_empty() {
        dir.display().to_string()
    } else {
        format!("{}:{existing_path}", dir.display())
    }
}

/// Target minimum soft `RLIMIT_NOFILE` file descriptor limit for `xdev` and build subprocesses.
pub const TARGET_NOFILE_SOFT_LIMIT: u64 = 65_536;

#[cfg(any(target_os = "linux", test))]
fn compute_target_nofile_limit(
    current: Option<u64>,
    maximum: Option<u64>,
    desired: u64,
) -> Option<u64> {
    let soft = current?;
    if soft >= desired {
        return None;
    }
    let target = maximum.map_or(desired, |hard| hard.min(desired));
    if target <= soft {
        return None;
    }
    Some(target)
}

#[cfg(target_os = "linux")]
fn raise_min_nofile_limit(min_soft: u64) -> Option<u64> {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

    let limit = getrlimit(Resource::Nofile);
    let Some(target) = compute_target_nofile_limit(limit.current, limit.maximum, min_soft) else {
        return limit.current;
    };
    let next = Rlimit {
        current: Some(target),
        maximum: limit.maximum,
    };
    if setrlimit(Resource::Nofile, next).is_ok() {
        Some(target)
    } else {
        limit.current
    }
}

#[cfg(not(target_os = "linux"))]
fn raise_min_nofile_limit(_min_soft: u64) -> Option<u64> {
    None
}

/// Raises the process soft `RLIMIT_NOFILE` limit to at least `min(hard, min_soft)` on Linux
/// without lowering an already higher limit, returning the resulting soft limit when known.
#[must_use]
pub fn ensure_min_nofile_limit(min_soft: u64) -> Option<u64> {
    raise_min_nofile_limit(min_soft)
}

/// Best-effort raises the process soft `RLIMIT_NOFILE` limit to [`TARGET_NOFILE_SOFT_LIMIT`]
/// before invoking `SwiftBuild`, `xtool`, or JS bundlers.
pub fn ensure_build_nofile_limit() {
    let _ = raise_min_nofile_limit(TARGET_NOFILE_SOFT_LIMIT);
}

/// Returns `xtool`'s `--configuration` CLI value for `config`.
#[must_use]
pub const fn xtool_configuration_flag(config: BuildConfiguration) -> &'static str {
    match config {
        BuildConfiguration::Debug => "debug",
        BuildConfiguration::Release => "release",
    }
}

const BUILD_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const BUILD_POLL_SLEEP: Duration = Duration::from_millis(50);

/// Emits a concise phase banner on `stderr` in human CLI output mode (no-op in `--json` mode).
pub(crate) fn emit_build_phase(output_format: OutputFormat, message: &str) {
    if output_format == OutputFormat::Human {
        let mut err = std::io::stderr();
        drop(writeln!(err, "==> {message}"));
        drop(err.flush());
    }
}

/// Formats a [`Duration`] into a concise human-readable token (`42ms`, `1.2s`, `1m 12s`).
#[must_use]
pub fn format_duration_compact(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs >= 60 {
        let mins = secs / 60;
        let rem = secs % 60;
        return format!("{mins}m {rem}s");
    }
    if secs >= 1 {
        let tenths = (duration.as_millis() % 1_000) / 100;
        return format!("{secs}.{tenths}s");
    }
    format!("{}ms", duration.as_millis())
}

/// Tracks per-phase durations across `xdev run:ios` and `xdev build` pipelines.
#[derive(Debug, Clone)]
pub(crate) struct BuildPhaseTimings {
    started: Instant,
    pub codegen: Duration,
    pub artifacts: Duration,
    pub swift: Duration,
    pub package: Duration,
}

impl BuildPhaseTimings {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            started: Instant::now(),
            codegen: Duration::ZERO,
            artifacts: Duration::ZERO,
            swift: Duration::ZERO,
            package: Duration::ZERO,
        }
    }

    #[must_use]
    pub(crate) fn format_summary_line(&self) -> String {
        let total = self.started.elapsed();
        format!(
            "Timing: codegen {} | artifacts {} | swift {} | package {} | total {}",
            format_duration_compact(self.codegen),
            format_duration_compact(self.artifacts),
            format_duration_compact(self.swift),
            format_duration_compact(self.package),
            format_duration_compact(total),
        )
    }

    pub(crate) fn emit_if_human(&self, output_format: OutputFormat) {
        if output_format == OutputFormat::Human {
            let mut err = std::io::stderr();
            drop(writeln!(err, "{}", self.format_summary_line()));
            drop(err.flush());
        }
    }
}

/// Runs `program` forwarding stdout to parent stderr and failing on non-zero exit status.
///
/// # Errors
///
/// Returns [`XdevError`] when spawning fails or the child exits non-zero.
pub fn run_checked_cmd(
    program: &Path,
    args: &[&str],
    cwd: &Path,
    extra_env: &[(&str, &str)],
) -> Result<(), XdevError> {
    let mut stderr = std::io::stderr();
    run_checked_cmd_with_progress(
        program,
        args,
        cwd,
        extra_env,
        None,
        BUILD_HEARTBEAT_INTERVAL,
        false,
        &mut stderr,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared subprocess progress runner with TTY-aware heartbeat handling"
)]
pub(crate) fn run_checked_cmd_with_progress(
    program: &Path,
    args: &[&str],
    cwd: &Path,
    extra_env: &[(&str, &str)],
    progress_label: Option<&str>,
    heartbeat_interval: Duration,
    is_tty: bool,
    stderr: &mut dyn Write,
) -> Result<(), XdevError> {
    if let Some(label) = progress_label {
        drop(writeln!(stderr, "==> {label}..."));
        drop(stderr.flush());
    }
    let mut cmd = Command::new(program);
    cmd.env_remove("XDEV_REMOTE_CACHE_TOKEN");
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(child_stderr_stdio())
        .stderr(Stdio::inherit());
    for (key, val) in extra_env {
        cmd.env(key, val);
    }
    let mut child = cmd.spawn().map_err(|err| {
        XdevError::new(
            ErrorCode::IoError,
            format!("failed running {}: {err}", program.display()),
        )
    })?;
    let started = Instant::now();
    let status = wait_child_with_heartbeat(
        &mut child,
        program,
        progress_label,
        heartbeat_interval,
        is_tty,
        started,
        stderr,
    )?;
    if !status.success() {
        return Err(XdevError::new(
            ErrorCode::IoError,
            format!("{} exited with status {status}", program.display()),
        ));
    }
    if let Some(label) = progress_label {
        let elapsed_tenths = started.elapsed().as_millis() / 100;
        let prefix = if is_tty { "\r\x1b[2K" } else { "" };
        drop(writeln!(
            stderr,
            "{prefix}[{label}] completed in {}.{}s",
            elapsed_tenths / 10,
            elapsed_tenths % 10
        ));
        drop(stderr.flush());
    }
    Ok(())
}

fn wait_child_with_heartbeat(
    child: &mut std::process::Child,
    program: &Path,
    progress_label: Option<&str>,
    heartbeat_interval: Duration,
    is_tty: bool,
    started: Instant,
    stderr: &mut dyn Write,
) -> Result<std::process::ExitStatus, XdevError> {
    let wait_error = |err| {
        XdevError::new(
            ErrorCode::IoError,
            format!("failed waiting on {}: {err}", program.display()),
        )
    };
    let Some(label) = progress_label.filter(|_| !is_tty) else {
        return retry_interrupted(|| child.wait()).map_err(wait_error);
    };
    let mut last_beat = started;
    loop {
        if let Some(status) = retry_interrupted(|| child.try_wait()).map_err(wait_error)? {
            return Ok(status);
        }
        if last_beat.elapsed() >= heartbeat_interval {
            let secs = started.elapsed().as_secs();
            drop(writeln!(
                stderr,
                "[{label}] still running ({secs}s elapsed)..."
            ));
            drop(stderr.flush());
            last_beat = Instant::now();
        }
        std::thread::sleep(BUILD_POLL_SLEEP);
    }
}

/// Captures raw stdout bytes from `program`, returning an error on spawn failure or non-zero exit.
///
/// # Errors
///
/// Returns [`XdevError`] if the subprocess fails.
pub fn capture_checked_cmd(
    program: &Path,
    args: &[&str],
    cwd: &Path,
) -> Result<Vec<u8>, XdevError> {
    let output = Command::new(program)
        .env_remove("XDEV_REMOTE_CACHE_TOKEN")
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .map_err(|err| {
            XdevError::new(
                ErrorCode::IoError,
                format!("failed running {}: {err}", program.display()),
            )
        })?;
    if !output.status.success() {
        let stderr =
            xdev_core::debug::redact_sensitive_text(&String::from_utf8_lossy(&output.stderr));
        return Err(XdevError::new(
            ErrorCode::IoError,
            format!("{} failed: {}", program.display(), stderr.trim()),
        ));
    }
    Ok(output.stdout)
}

/// Maximum ancestor directories inspected when resolving hoisted `node_modules/`.
const NODE_MODULES_ANCESTOR_DEPTH_MAX: usize = 16;

/// Returns whether any ancestor directory within depth 16 contains a `node_modules/` directory.
#[must_use]
pub fn has_ancestor_node_modules(base_dir: &Path) -> bool {
    let start = fs::canonicalize(base_dir).unwrap_or_else(|_| base_dir.to_path_buf());
    start
        .ancestors()
        .take(NODE_MODULES_ANCESTOR_DEPTH_MAX)
        .any(|ancestor| ancestor.join("node_modules").is_dir())
}

pub(crate) fn find_file_in_ancestor_node_modules(
    base_dir: &Path,
    rel_path: &str,
) -> Option<PathBuf> {
    let start = fs::canonicalize(base_dir).unwrap_or_else(|_| base_dir.to_path_buf());
    for ancestor in start.ancestors().take(NODE_MODULES_ANCESTOR_DEPTH_MAX) {
        let candidate = ancestor.join("node_modules").join(rel_path);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub(crate) fn find_pkg_in_ancestor_node_modules(base_dir: &Path, spec: &str) -> Option<PathBuf> {
    let candidate = find_file_in_ancestor_node_modules(base_dir, spec)?;
    let parent = candidate.parent()?;
    Some(fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf()))
}

/// Resolves an installed npm package directory from `base_dir` without mutating `node_modules/`,
/// fast-failing before spawning `node` when no ancestor `node_modules/` exists.
///
/// # Errors
///
/// Returns [`XdevError`] if no `node_modules/` exists, `node` cannot resolve `spec`, or output is
/// empty.
pub fn resolve_node_package_root(
    node_bin: &Path,
    base_dir: &Path,
    spec: &str,
) -> Result<PathBuf, XdevError> {
    if let Some(found) = find_pkg_in_ancestor_node_modules(base_dir, spec) {
        return Ok(found);
    }
    if !has_ancestor_node_modules(base_dir) {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("no node_modules found for {spec} in {}", base_dir.display()),
        )
        .with_hint("install JS dependencies (npm/yarn/pnpm/bun install) before building"));
    }
    let canonical_base = fs::canonicalize(base_dir).unwrap_or_else(|_| base_dir.to_path_buf());
    let base_pkg = canonical_base.join("package.json");
    let script = format!(
        "const p=require('node:path'); const r=require('node:module').createRequire({:?}); console.log(p.dirname(r.resolve({spec:?})));",
        base_pkg.to_string_lossy()
    );
    let out = capture_checked_cmd(node_bin, &["-e", &script], &canonical_base).map_err(|err| {
        if err.message().contains("Cannot find module") {
            err.with_hint(
                "install JS dependencies (npm/yarn/pnpm/bun install) so node_modules resolves",
            )
        } else {
            err
        }
    })?;
    let trimmed = String::from_utf8_lossy(&out).trim().to_owned();
    if trimmed.is_empty() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!(
                "unable to resolve npm package '{spec}' from {}",
                base_dir.display()
            ),
        ));
    }
    Ok(PathBuf::from(trimmed))
}

const XCBUILDDATA_STAMP_FILE: &str = ".xdev-platform-overlay-stamp";
const MAX_XCBUILDDATA_STAMP_BYTES: u64 = 256;

pub(crate) fn read_bounded_bytes(path: &Path, max_bytes: u64) -> Result<Vec<u8>, std::io::Error> {
    let file = fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file exceeds {max_bytes} bytes"),
        ));
    }
    Ok(bytes)
}

fn non_symlink_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink())
}

pub(crate) fn is_regular_non_symlink_file(path: &Path, max_bytes: u64) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| {
        meta.is_file() && !meta.file_type().is_symlink() && meta.len() <= max_bytes
    })
}

/// Returns `true` when `<pkg_dir>/.build/out/Intermediates.noindex/XCBuildData` exists as a
/// real (non-symlink) directory.
#[must_use]
pub(crate) fn has_xcbuilddata_dir(pkg_dir: &Path) -> bool {
    let dot_build = pkg_dir.join(".build");
    let out = dot_build.join("out");
    let intermediates = out.join("Intermediates.noindex");
    let xcbuilddata = intermediates.join("XCBuildData");
    non_symlink_dir(pkg_dir)
        && non_symlink_dir(&dot_build)
        && non_symlink_dir(&out)
        && non_symlink_dir(&intermediates)
        && non_symlink_dir(&xcbuilddata)
}

/// Removes stale `SwiftBuild` `XCBuildData` and `manifest.pif` when the stamp is missing or
/// differs from `expected_stamp`, leaving `.build/checkouts` and compiled objects intact.
///
/// # Errors
///
/// Returns [`XdevError`] if deleting stale non-symlink cache entries fails.
pub(crate) fn invalidate_stale_xcbuilddata(
    pkg_dir: &Path,
    expected_stamp: &str,
) -> Result<(), XdevError> {
    if !has_xcbuilddata_dir(pkg_dir) {
        return Ok(());
    }
    let dot_build = pkg_dir.join(".build");
    let intermediates = dot_build.join("out/Intermediates.noindex");
    let xcbuilddata = intermediates.join("XCBuildData");
    let stamp_path = intermediates.join(XCBUILDDATA_STAMP_FILE);
    if is_regular_non_symlink_file(&stamp_path, MAX_XCBUILDDATA_STAMP_BYTES)
        && let Ok(existing) = read_bounded_bytes(&stamp_path, MAX_XCBUILDDATA_STAMP_BYTES)
        && existing == expected_stamp.as_bytes()
    {
        return Ok(());
    }
    fs::remove_dir_all(&xcbuilddata).map_err(|err| XdevError::io(&xcbuilddata, &err))?;
    let manifest_pif = dot_build.join("manifest.pif");
    if is_regular_non_symlink_file(&manifest_pif, u64::MAX) {
        fs::remove_file(&manifest_pif).map_err(|err| XdevError::io(&manifest_pif, &err))?;
    }
    if is_regular_non_symlink_file(&stamp_path, u64::MAX) {
        fs::remove_file(&stamp_path).map_err(|err| XdevError::io(&stamp_path, &err))?;
    }
    Ok(())
}

/// Records `stamp` inside `<pkg_dir>/.build/out/Intermediates.noindex` after a successful build.
///
/// # Errors
///
/// Returns [`XdevError`] if writing the stamp file inside [`SafeOutputRoot`] fails.
pub(crate) fn record_xcbuilddata_stamp(pkg_dir: &Path, stamp: &str) -> Result<(), XdevError> {
    let dot_build = pkg_dir.join(".build");
    let out = dot_build.join("out");
    let intermediates = out.join("Intermediates.noindex");
    if !(non_symlink_dir(pkg_dir)
        && non_symlink_dir(&dot_build)
        && non_symlink_dir(&out)
        && non_symlink_dir(&intermediates))
    {
        return Ok(());
    }
    let root = SafeOutputRoot::open_or_create(&intermediates)?;
    root.write_if_changed(Path::new(XCBUILDDATA_STAMP_FILE), stamp.as_bytes())?;
    Ok(())
}

fn extract_package_swift_dependencies_line(manifest: &str) -> Option<&str> {
    manifest
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("dependencies:"))
}

fn remove_regular_file_if_present(path: &Path) -> Result<(), XdevError> {
    if is_regular_non_symlink_file(path, u64::MAX) {
        fs::remove_file(path).map_err(|err| XdevError::io(path, &err))?;
    }
    Ok(())
}

/// Writes `Package.swift` under `app_root` and invalidates stale `Package.resolved` and the
/// `XCBuildData` stamp whenever the root `dependencies:` declaration changes.
///
/// # Errors
///
/// Returns [`XdevError`] if reading, removing stale resolution state, or writing fails.
pub(crate) fn write_app_package_swift_and_invalidate_resolved(
    app_root: &SafeOutputRoot,
    pkg_swift: &str,
) -> Result<(), XdevError> {
    let pkg_path = app_root.path().join("Package.swift");
    if is_regular_non_symlink_file(&pkg_path, 4 * 1024 * 1024)
        && let Ok(old_bytes) = read_bounded_bytes(&pkg_path, 4 * 1024 * 1024)
        && let Ok(old_text) = std::str::from_utf8(&old_bytes)
    {
        let old_deps = extract_package_swift_dependencies_line(old_text);
        let new_deps = extract_package_swift_dependencies_line(pkg_swift);
        if old_deps.is_some() && old_deps != new_deps {
            remove_regular_file_if_present(&app_root.path().join("Package.resolved"))?;
            let xtool = app_root.path().join("xtool");
            let xtmp = xtool.join(".xtool-tmp");
            if non_symlink_dir(&xtool) && non_symlink_dir(&xtmp) {
                remove_regular_file_if_present(&xtmp.join("Package.resolved"))?;
            }
            let dot_build = app_root.path().join(".build");
            if non_symlink_dir(&dot_build) {
                crate::swift_sdk_compat::cleanup_adapted_checkouts_on_dep_change(&dot_build)?;
            }
            let out = dot_build.join("out");
            let intermediates = out.join("Intermediates.noindex");
            if non_symlink_dir(&dot_build)
                && non_symlink_dir(&out)
                && non_symlink_dir(&intermediates)
            {
                remove_regular_file_if_present(&intermediates.join(XCBUILDDATA_STAMP_FILE))?;
            }
        }
    }
    app_root.write_if_changed(&pkg_path, pkg_swift.as_bytes())?;
    Ok(())
}

fn run_xtool_checked_with_stamp(
    xtool_bin: &Path,
    args: &[&str],
    pkg_dir: &Path,
    swift_path: &str,
    cfg: &str,
    triple: Option<&str>,
) -> Result<(), XdevError> {
    run_xtool_checked_with_stamp_progress(xtool_bin, args, pkg_dir, swift_path, cfg, triple, None)
}

fn run_xtool_checked_with_stamp_progress(
    xtool_bin: &Path,
    args: &[&str],
    pkg_dir: &Path,
    swift_path: &str,
    cfg: &str,
    triple: Option<&str>,
    progress_label: Option<&str>,
) -> Result<(), XdevError> {
    ensure_build_nofile_limit();
    let stamp = compute_xcbuilddata_stamp(swift_path, cfg, triple, None);
    invalidate_stale_xcbuilddata(pkg_dir, &stamp)?;
    let mut stderr = std::io::stderr();
    let is_tty = stderr.is_terminal();
    let res = run_checked_cmd_with_progress(
        xtool_bin,
        args,
        pkg_dir,
        &[("PATH", swift_path)],
        progress_label,
        BUILD_HEARTBEAT_INTERVAL,
        is_tty,
        &mut stderr,
    );
    match res {
        Ok(()) => record_xcbuilddata_stamp(pkg_dir, &stamp),
        Err(err) => {
            if has_xcbuilddata_dir(pkg_dir) {
                drop(record_xcbuilddata_stamp(pkg_dir, &stamp));
            }
            Err(err)
        }
    }
}

/// Runs `xtool dev build --configuration <debug|release> --sign` inside `pkg_dir`.
///
/// # Errors
///
/// Returns [`XdevError`] if compilation, linking, or signing fails.
pub fn run_xtool_build_signed(
    xtool_bin: &Path,
    pkg_dir: &Path,
    swift_path: &str,
    config: BuildConfiguration,
) -> Result<(), XdevError> {
    let cfg = xtool_configuration_flag(config);
    run_xtool_checked_with_stamp(
        xtool_bin,
        &["dev", "build", "--configuration", cfg, "--sign"],
        pkg_dir,
        swift_path,
        cfg,
        None,
    )
}

/// Runs `xtool dev build --configuration <debug|release>` inside `pkg_dir`.
///
/// # Errors
///
/// Returns [`XdevError`] if compilation or linking fails.
pub fn run_xtool_build(
    xtool_bin: &Path,
    pkg_dir: &Path,
    swift_path: &str,
    config: BuildConfiguration,
) -> Result<(), XdevError> {
    run_xtool_build_for_triple(xtool_bin, pkg_dir, swift_path, config, None)
}

/// Runs `xtool dev build --configuration <debug|release> [--triple <triple>]` inside `pkg_dir`.
///
/// # Errors
///
/// Returns [`XdevError`] if compilation or linking fails.
pub fn run_xtool_build_for_triple(
    xtool_bin: &Path,
    pkg_dir: &Path,
    swift_path: &str,
    config: BuildConfiguration,
    triple: Option<&str>,
) -> Result<(), XdevError> {
    run_xtool_build_for_triple_with_output(
        xtool_bin,
        pkg_dir,
        swift_path,
        config,
        triple,
        OutputFormat::Json,
    )
}

/// Output-aware variant of [`run_xtool_build_for_triple`] that streams phase banners and
/// progress heartbeats to `stderr` when `output_format == OutputFormat::Human`.
///
/// # Errors
///
/// Returns [`XdevError`] if compilation or linking fails.
pub fn run_xtool_build_for_triple_with_output(
    xtool_bin: &Path,
    pkg_dir: &Path,
    swift_path: &str,
    config: BuildConfiguration,
    triple: Option<&str>,
    output_format: OutputFormat,
) -> Result<(), XdevError> {
    let cfg = xtool_configuration_flag(config);
    let mut args = vec!["dev", "build", "--configuration", cfg];
    if let Some(triple_str) = triple {
        args.push("--triple");
        args.push(triple_str);
    }
    let label = (output_format == OutputFormat::Human).then(|| {
        format!(
            "xtool dev build ({cfg}, {})",
            triple.unwrap_or("arm64-apple-ios")
        )
    });
    run_xtool_checked_with_stamp_progress(
        xtool_bin,
        &args,
        pkg_dir,
        swift_path,
        cfg,
        triple,
        label.as_deref(),
    )
}

fn build_xtool_launch_args(
    bundle_identifier: &str,
    device: &DeviceSelector,
    extra_args: &[&str],
) -> Option<Vec<String>> {
    let mut args = vec!["launch".to_owned()];
    match device {
        DeviceSelector::Named(udid) => {
            args.push("--udid".to_owned());
            args.push(udid.clone());
        }
        DeviceSelector::Auto | DeviceSelector::Ask => {}
        DeviceSelector::GenericBuildOnly => return None,
    }
    if !extra_args.is_empty() {
        args.push("--".to_owned());
    }
    args.push(bundle_identifier.to_owned());
    args.extend(extra_args.iter().map(|arg| (*arg).to_owned()));
    Some(args)
}

/// Launches `bundle_identifier` on the selected device via `xtool launch`.
///
/// # Errors
///
/// Returns [`XdevError`] if `xtool launch` fails.
pub fn run_xtool_launch(
    xtool_bin: &Path,
    bundle_identifier: &str,
    device: &DeviceSelector,
    swift_path: &str,
    extra_args: &[&str],
) -> Result<(), XdevError> {
    let Some(args) = build_xtool_launch_args(bundle_identifier, device, extra_args) else {
        return Ok(());
    };
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_checked_cmd(
        xtool_bin,
        &arg_refs,
        Path::new("."),
        &[("PATH", swift_path)],
    )
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UsbLaunchOutcome {
    Launched,
    /// Launch reported a missing app and the device did not confirm installation.
    AppNotFound,
    UnavailableExpected,
    /// Launch is unavailable; the text says what the user can do about it.
    UnavailableWithGuidance(String),
    FailedUnexpected(String),
}

fn truncate_launch_detail(raw: &str) -> String {
    raw.trim().chars().take(200).collect()
}

fn classify_xtool_launch_failure(
    stderr: &[u8],
    stdout: &[u8],
    status_code: Option<i32>,
) -> UsbLaunchOutcome {
    let err_text = String::from_utf8_lossy(stderr);
    let out_text = String::from_utf8_lossy(stdout);
    let mut first_error = None;
    let mut first_meaningful = None;

    for raw_line in err_text.lines().chain(out_text.lines()) {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.contains("could not find an installed app with bundle id") {
            return UsbLaunchOutcome::AppNotFound;
        }
        if lower.contains("debugserver") || lower.contains("lockdown") {
            return UsbLaunchOutcome::UnavailableExpected;
        }
        if line.starts_with("Error:") && first_error.is_none() {
            first_error = Some(truncate_launch_detail(line));
        } else if line != "Waiting for device to be connected..." && first_meaningful.is_none() {
            first_meaningful = Some(truncate_launch_detail(line));
        }
    }

    let detail = first_error.or(first_meaningful).unwrap_or_else(|| {
        status_code.map_or_else(
            || "terminated by signal".to_owned(),
            |code| format!("exit code {code}"),
        )
    });
    UsbLaunchOutcome::FailedUnexpected(detail)
}

pub(crate) fn try_xtool_launch_quiet(
    xtool_bin: &Path,
    bundle_identifier: &str,
    device: &DeviceSelector,
    swift_path: &str,
    extra_args: &[&str],
) -> UsbLaunchOutcome {
    let Some(args) = build_xtool_launch_args(bundle_identifier, device, extra_args) else {
        return UsbLaunchOutcome::Launched;
    };
    match Command::new(xtool_bin)
        .args(&args)
        .env("PATH", swift_path)
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) if out.status.success() => UsbLaunchOutcome::Launched,
        Ok(out) => classify_xtool_launch_failure(&out.stderr, &out.stdout, out.status.code()),
        Err(err) => UsbLaunchOutcome::FailedUnexpected(truncate_launch_detail(&err.to_string())),
    }
}

fn resolve_launch_bundle_identifier(artifact_path: &Path, fallback: &str) -> String {
    let resolved = resolve_install_artifact_path(artifact_path, None);
    read_prebuilt_bundle_metadata(&resolved)
        .ok()
        .map(|(_, bundle_id)| bundle_id)
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(|| fallback.to_owned())
}

fn extract_identity_prefix_from_line(trimmed: &str, label: &str) -> Option<String> {
    let raw_value = trimmed.strip_prefix(label)?;
    let segment = raw_value.trim().split('-').next()?.trim();
    if segment.is_empty() || !segment.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return None;
    }
    Some(segment.to_ascii_uppercase())
}

fn parse_xtool_signing_identity_prefix(stdout: &str) -> Option<String> {
    stdout.lines().find_map(|raw_line| {
        let trimmed = raw_line.trim();
        extract_identity_prefix_from_line(trimmed, "- Team ID:")
            .or_else(|| extract_identity_prefix_from_line(trimmed, "- Issuer ID:"))
    })
}

/// Extracts the `XTL-` prefix segment only for Xcode-signed (Team ID) sessions, since `xtool`
/// assigns App Groups solely in `.xcode` auth mode (`DeveloperServicesAssignAppGroupsOperation`).
fn parse_xtool_xcode_app_group_prefix(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .find_map(|raw_line| extract_identity_prefix_from_line(raw_line.trim(), "- Team ID:"))
}

fn query_xtool_auth_status(xtool_bin: &Path, swift_path: &str) -> Option<String> {
    let mut cmd = Command::new(xtool_bin);
    cmd.args(["auth", "status"]).stdin(Stdio::null());
    // As for the installation, an empty value inherits the current `PATH`.
    if !swift_path.is_empty() {
        cmd.env("PATH", swift_path);
    }
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn query_xtool_signing_identity_prefix(xtool_bin: &Path, swift_path: &str) -> Option<String> {
    let stdout = query_xtool_auth_status(xtool_bin, swift_path)?;
    parse_xtool_signing_identity_prefix(&stdout)
}

fn query_xtool_xcode_app_group_prefix(xtool_bin: &Path, swift_path: &str) -> Option<String> {
    let stdout = query_xtool_auth_status(xtool_bin, swift_path)?;
    parse_xtool_xcode_app_group_prefix(&stdout)
}

fn apply_xtool_app_group_prefix(group_id: &str, identity_prefix: &str) -> Option<String> {
    let rest = group_id.strip_prefix("group.")?;
    if rest.is_empty() || rest.starts_with("XTL-") || identity_prefix.is_empty() {
        return None;
    }
    Some(format!("group.XTL-{identity_prefix}.{rest}"))
}

const PLIST_REWRITE_DEPTH_MAX: usize = 32;

fn rewrite_plist_strings(
    value: &mut Value,
    replacements: &BTreeMap<String, String>,
    depth: usize,
) -> bool {
    if depth >= PLIST_REWRITE_DEPTH_MAX {
        return false;
    }
    match value {
        Value::String(text) => {
            if let Some(updated) = replacements.get(text.as_str()) {
                *text = updated.clone();
                return true;
            }
            false
        }
        Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= rewrite_plist_strings(item, replacements, depth.saturating_add(1));
            }
            changed
        }
        Value::Dictionary(dict) => {
            let mut changed = false;
            for (_, entry) in dict.iter_mut() {
                changed |= rewrite_plist_strings(entry, replacements, depth.saturating_add(1));
            }
            changed
        }
        _ => false,
    }
}

fn collect_staged_bundle_executables(
    staged_app: &Path,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>), XdevError> {
    let mut plists = Vec::new();
    let mut executables = Vec::new();
    let main_plist = staged_app.join("Info.plist");
    if main_plist.is_file() {
        plists.push(main_plist.clone());
        if let Ok(Value::Dictionary(dict)) = Value::from_file(&main_plist)
            && let Some(exe) = dict.get("CFBundleExecutable").and_then(Value::as_string)
            && !exe.is_empty()
            && !exe.contains('/')
            && !exe.contains('\\')
            && !exe.contains('\0')
            && exe != "."
            && exe != ".."
        {
            executables.push(staged_app.join(exe));
        }
    }
    for ext in app_extension_bundles(staged_app)? {
        plists.push(ext.path.join("Info.plist"));
        executables.push(ext.executable_path());
    }
    Ok((plists, executables))
}

fn collect_bundle_app_groups(app_dir: &Path) -> Result<(Vec<PathBuf>, Vec<String>), XdevError> {
    let (plists, executables) = collect_staged_bundle_executables(app_dir)?;
    let mut groups = Vec::new();
    for exe in executables {
        if !exe.is_file() {
            continue;
        }
        groups.extend(read_app_group_entitlements(&exe)?);
    }
    Ok((plists, groups))
}

fn rewrite_staged_app_group_plists(
    staged_app: &Path,
    identity_prefix: &str,
) -> Result<usize, XdevError> {
    let (plists, groups) = collect_bundle_app_groups(staged_app)?;
    let mut replacements = BTreeMap::new();
    for group in groups {
        if let Some(prefixed) = apply_xtool_app_group_prefix(&group, identity_prefix) {
            replacements.insert(group, prefixed);
        }
    }
    if replacements.is_empty() {
        return Ok(0);
    }
    let mut updated_count = 0usize;
    for plist_path in plists {
        if !plist_path.is_file() {
            continue;
        }
        let Ok(mut doc) = Value::from_file(&plist_path) else {
            continue;
        };
        if rewrite_plist_strings(&mut doc, &replacements, 0) {
            doc.to_file_xml(&plist_path).map_err(|err| {
                XdevError::new(
                    ErrorCode::IoError,
                    format!("failed writing {}: {err}", plist_path.display()),
                )
            })?;
            updated_count = updated_count.saturating_add(1);
        }
    }
    Ok(updated_count)
}

fn apply_xtool_bundle_id_prefix(base_bundle_id: &str, identity_prefix: Option<&str>) -> String {
    if base_bundle_id.starts_with("XTL-") {
        return base_bundle_id.to_owned();
    }
    match identity_prefix {
        Some(prefix) if !prefix.is_empty() => format!("XTL-{prefix}.{base_bundle_id}"),
        _ => base_bundle_id.to_owned(),
    }
}

/// Resolves the `XTL-`-prefixed bundle identifier assigned when `xtool` provisions and signs an
/// app bundle.
///
/// When `base_bundle_id` already carries an `XTL-` prefix it is returned unchanged; otherwise the
/// leading segment of `Team ID` or `Issuer ID` from `xtool auth status` is prepended.
pub(crate) fn resolve_xtool_bundle_identifier(
    xtool_bin: &Path,
    base_bundle_id: &str,
    swift_path: &str,
) -> String {
    if base_bundle_id.starts_with("XTL-") {
        return base_bundle_id.to_owned();
    }
    let identity_prefix = query_xtool_signing_identity_prefix(xtool_bin, swift_path);
    apply_xtool_bundle_id_prefix(base_bundle_id, identity_prefix.as_deref())
}

fn stage_unsigned_app_for_xtool_install(
    artifact_path: &Path,
) -> Result<(PathBuf, Option<StagingDir>), XdevError> {
    if artifact_path.is_dir()
        && !artifact_path.join("_CodeSignature").exists()
        && let Some(app_name) = artifact_path.file_name()
    {
        let parent = match artifact_path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        let stage = StagingDir::create(parent)?;
        let staged_app = stage.path().join(app_name);
        copy_app_bundle_to(artifact_path, &staged_app)?;
        return Ok((staged_app, Some(stage)));
    }
    Ok((artifact_path.to_path_buf(), None))
}

fn extract_initial_url_arg<'a>(launch_args: &'a [&str]) -> Option<&'a str> {
    let mut iter = launch_args.iter().copied();
    while let Some(arg) = iter.next() {
        if arg == "--initialUrl" {
            return iter.next().map(str::trim).filter(|val| !val.is_empty());
        }
    }
    None
}

fn format_usb_launch_unavailable_note(launch_args: &[&str]) -> String {
    match extract_initial_url_arg(launch_args) {
        Some(url) => format!(
            "note: installed on device; open the app on your device and connect to {url} (automatic USB launch unavailable)"
        ),
        None => "note: installed on device; open the app on your device (automatic USB launch unavailable)".to_owned(),
    }
}

fn launch_installed_usb_app_quiet_with_id(
    ctx: &XtoolInstallContext<'_>,
    launch_bundle_id: &str,
    device: &DeviceSelector,
    launch_args: &[&str],
) -> Result<(), XdevError> {
    match launch_usb_app_with_fallback(&UsbLaunchRequest::new(
        ctx.xtool_bin,
        launch_bundle_id,
        device,
        ctx.swift_path,
        launch_args,
        ctx.env,
    )) {
        UsbLaunchOutcome::Launched => {}
        UsbLaunchOutcome::AppNotFound => {
            let mut hint = "Unlock the device and retry with the same command. If this repeats, check the signing team and bundle ID.".to_owned();
            if let Some(cache) = ctx.keep_cached_build() {
                hint.push('\n');
                hint.push_str(&cache);
            }
            return Err(XdevError::new(
                ErrorCode::InstallUnverified,
                format!("Could not verify installation. The device could not find {launch_bundle_id} at launch."),
            ).with_hint(hint));
        }
        UsbLaunchOutcome::UnavailableExpected => {
            drop(writeln!(
                std::io::stderr(),
                "{}",
                format_usb_launch_unavailable_note(launch_args)
            ));
        }
        UsbLaunchOutcome::UnavailableWithGuidance(guidance) => {
            drop(writeln!(
                std::io::stderr(),
                "{}\nhint: {guidance}",
                format_usb_launch_unavailable_note(launch_args)
            ));
        }
        UsbLaunchOutcome::FailedUnexpected(detail) => {
            drop(writeln!(
                std::io::stderr(),
                "warning: installed on device, but automatic USB launch failed ({detail}); open the app on your device"
            ));
        }
    }
    Ok(())
}

/// Installs an `.app` or `.ipa`, invokes optional `before_launch`, and attempts to launch
/// `bundle_identifier`.
///
/// Unsigned `.app` bundles are staged in a temporary sibling directory before `xtool install` so
/// cached `.app` artifacts are never mutated; when `xtool install` signs inside its own staging
/// directory without modifying the staged bundle, the signed `XTL-` prefix is derived from
/// `xtool auth status` and forwarded to `before_launch` and the launch. Only transient USB failures
/// of the installation are retried; anything else fails on the first attempt, reported using the
/// build state in `ctx`.
///
/// Expected USB launch restrictions emit a clean note to stderr while unexpected launch failures
/// emit a warning; returns `Ok(())` once installation succeeds so the build cache and live
/// dev server remain active.
///
/// # Errors
///
/// Returns [`XdevError`] if installation fails, cannot be verified after a missing app
/// response, or `before_launch` fails.
pub fn install_and_launch_app_in_context(
    ctx: &XtoolInstallContext<'_>,
    artifact_path: &Path,
    bundle_identifier: &str,
    device: &DeviceSelector,
    launch_args: &[&str],
    mut before_launch: Option<BeforeLaunchHook<'_>>,
) -> Result<(), XdevError> {
    if *device == DeviceSelector::GenericBuildOnly {
        return Ok(());
    }
    if let Some(hook) = before_launch.as_mut() {
        hook(LaunchStage::Installing)?;
    }
    let plist_bundle_id = {
        let install_path = install_staged_with_retry(ctx, artifact_path, device)?;
        resolve_launch_bundle_identifier(&install_path.0, bundle_identifier)
    };
    let launch_bundle_id =
        resolve_xtool_bundle_identifier(ctx.xtool_bin, &plist_bundle_id, ctx.swift_path);
    if let Some(hook) = before_launch {
        hook(LaunchStage::Launching {
            bundle_id: &launch_bundle_id,
        })?;
    }
    launch_installed_usb_app_quiet_with_id(ctx, &launch_bundle_id, device, launch_args)
}

/// Installs `artifact_path` as is, repeating only transient failures.
pub(crate) fn install_with_retry(
    ctx: &XtoolInstallContext<'_>,
    artifact_path: &Path,
    device: &DeviceSelector,
) -> Result<(), XdevError> {
    retry_transient_install(ctx.retry_backoff, |server| {
        run_xtool_install_attempt(ctx, artifact_path, device, server)
    })
}

/// Installs a fresh staged copy per attempt, returning the installed bundle and its guard.
fn install_staged_with_retry(
    ctx: &XtoolInstallContext<'_>,
    artifact_path: &Path,
    device: &DeviceSelector,
) -> Result<(PathBuf, Option<StagingDir>), XdevError> {
    let app_group_prefix = if artifact_path.is_dir()
        && !artifact_path.join("_CodeSignature").exists()
        && collect_bundle_app_groups(artifact_path)?.1.iter().any(|g| {
            g.strip_prefix("group.")
                .is_some_and(|rest| !rest.is_empty() && !rest.starts_with("XTL-"))
        }) {
        query_xtool_xcode_app_group_prefix(ctx.xtool_bin, ctx.swift_path)
    } else {
        None
    };
    retry_transient_install(ctx.retry_backoff, |server| {
        let staged = stage_unsigned_app_for_xtool_install(artifact_path)?;
        if staged.1.is_some()
            && let Some(prefix) = app_group_prefix.as_deref()
        {
            rewrite_staged_app_group_plists(&staged.0, prefix)?;
        }
        run_xtool_install_attempt(ctx, &staged.0, device, server)?;
        Ok(staged)
    })
}

fn retry_transient_install<T>(
    backoff: Duration,
    mut attempt: impl FnMut(Option<&'static str>) -> Result<T, XtoolInstallError>,
) -> Result<T, XdevError> {
    let mut attempts = 1;
    let mut server = None;
    loop {
        match attempt(server) {
            Ok(installed) => return Ok(installed),
            Err(failed) if attempts < failed.class.max_install_attempts() => {
                if failed.class == XtoolFailureClass::AnisetteServerBusy {
                    let delay = backoff.saturating_mul(attempts);
                    let action = if let Some(url) = failed.fallback {
                        server = Some(url);
                        format!("switching to {url}")
                    } else {
                        "retrying install".to_owned()
                    };
                    if !delay.is_zero() {
                        drop(writeln!(
                            std::io::stderr(),
                            "note: Anisette sign-in server is temporarily busy; {action} in {}s (attempt {}/{})...",
                            delay.as_secs(),
                            attempts + 1,
                            failed.class.max_install_attempts(),
                        ));
                        std::thread::sleep(delay);
                    }
                }
                attempts += 1;
            }
            Err(failed) => return Err(failed.error),
        }
    }
}

/// Installs and launches a prebuilt `--binary` (`.app` directory or `.ipa` archive).
///
/// # Errors
///
/// Returns [`XdevError`] if the binary is invalid or `xtool` fails.
pub fn install_prebuilt_binary(
    binary_path: &Path,
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
) -> Result<(String, String), XdevError> {
    let (app_name, bundle_id) = read_prebuilt_bundle_metadata(binary_path)?;
    if options.install == xdev_core::model::InstallPolicy::SkipInstall
        || options.device == DeviceSelector::GenericBuildOnly
    {
        return Ok((app_name, bundle_id));
    }
    let xtool_bin = probe.xtool_bin.as_deref().ok_or_else(|| {
        XdevError::new(ErrorCode::ProjectNotFound, "xtool not found")
            .with_hint("install xtool >= 1.24.0")
    })?;
    let swift_path = probe.swift_bin.as_deref().map_or_else(
        || env.path.clone(),
        |bin| prepend_swift_path(bin, &env.path),
    );

    crate::xtool_preflight::run_xtool_usb_preflight(
        options,
        LinuxBuildTarget::DeviceArm64,
        probe,
        env,
        &mut std::io::stderr(),
    )?;
    install_and_launch_app_in_context(
        &XtoolInstallContext::new(xtool_bin, &swift_path, env)
            .with_xtool_version(probe.xtool_version.as_deref()),
        binary_path,
        &bundle_id,
        &options.device,
        &[],
        None,
    )?;
    Ok((app_name, bundle_id))
}

/// Returns the executable name and bundle identifier of an `.app` directory or `.ipa` archive.
pub(crate) fn read_prebuilt_bundle_metadata(
    binary_path: &Path,
) -> Result<(String, String), XdevError> {
    if binary_path.is_dir() && binary_path.extension().and_then(OsStr::to_str) == Some("app") {
        let plist_path = binary_path.join("Info.plist");
        let doc = Value::from_file(&plist_path).map_err(|err| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                format!("failed parsing {}: {err}", plist_path.display()),
            )
        })?;
        let dict = doc.as_dictionary().ok_or_else(|| {
            XdevError::new(ErrorCode::InvalidManifest, "Info.plist is not a dictionary")
        })?;
        let bundle_id = dict
            .get("CFBundleIdentifier")
            .and_then(Value::as_string)
            .ok_or_else(|| {
                XdevError::new(
                    ErrorCode::InvalidManifest,
                    "Info.plist missing CFBundleIdentifier",
                )
            })?
            .to_owned();
        let name = dict
            .get("CFBundleExecutable")
            .and_then(Value::as_string)
            .map(str::to_owned)
            .or_else(|| {
                binary_path
                    .file_stem()
                    .and_then(OsStr::to_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "App".to_owned());
        return Ok((name, bundle_id));
    }

    if binary_path.is_file() {
        let info = inspect_dev_client_ipa(binary_path)?;
        return Ok((info.executable_name, info.bundle_identifier));
    }

    Err(XdevError::new(
        ErrorCode::InvalidArgument,
        format!(
            "--binary must point to a .app directory or .ipa file: {}",
            binary_path.display()
        ),
    ))
}

/// Returns `true` when `options` can safely reuse a cached `.app` bundle via the native
/// fingerprint shortcut without re-embedding and re-signing an updated JavaScript bundle.
#[must_use]
pub fn can_reuse_native_build_cache(options: &RunIosOptions) -> bool {
    can_reuse_codegen(options) && options.bundler == BundlerPolicy::Start
}

/// Standalone debug builds need fresh JavaScript but can reuse stamped native inputs.
pub(crate) fn can_reuse_codegen(options: &RunIosOptions) -> bool {
    options.build_cache == BuildCachePolicy::Reuse
        && options.configuration == BuildConfiguration::Debug
        && options.rebundle == RebundlePolicy::Default
}

/// Resolves an `.app` / `.ipa` artifact path to an absolute path (when possible) before invoking `xtool`.
#[must_use]
pub fn resolve_install_artifact_path(
    artifact_path: &Path,
    fallback_base: Option<&Path>,
) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(artifact_path) {
        return canonical;
    }
    if artifact_path.is_absolute() {
        return artifact_path.to_path_buf();
    }
    fallback_base.map_or_else(
        || artifact_path.to_path_buf(),
        |base| base.join(artifact_path),
    )
}

/// Copies an entire `.app` bundle directory cleanly to `dst_app`.
///
/// # Errors
///
/// Returns [`XdevError`] if reading or copying files fails.
pub fn copy_app_bundle_to(src_app: &Path, dst_app: &Path) -> Result<(), XdevError> {
    if !src_app.is_dir() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("app bundle missing: {}", src_app.display()),
        ));
    }
    let src = fs::canonicalize(src_app).map_err(|err| XdevError::io(src_app, &err))?;
    let invalid = || {
        XdevError::new(
            ErrorCode::InvalidArgument,
            format!(
                "unsafe or overlapping app destination: {}",
                dst_app.display()
            ),
        )
    };
    if !dst_app.is_symlink() && fs::canonicalize(dst_app).is_ok_and(|path| path == src) {
        return Ok(());
    }
    let dest = xdev_core::overlay::artifact_destination(&src, dst_app)?;
    let parent = dest.parent().ok_or_else(invalid)?;
    let existing_app = dest
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
        && dest.join("Info.plist").is_file();
    if dest.exists()
        && !existing_app
        && !fs::read_dir(&dest).is_ok_and(|mut entries| entries.next().is_none())
    {
        return Err(invalid());
    }
    let stage = StagingDir::create(parent)?;
    let next = stage.path().join("bundle");
    copy_dir_recursive(&src, &next)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if dest.exists() {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        return renameat_with(CWD, &next, CWD, &dest, RenameFlags::EXCHANGE)
            .map_err(|err| XdevError::io(&dest, &err.into()));
    }
    fs::rename(&next, &dest).map_err(|err| XdevError::io(&dest, &err))
}

/// Recursively copies `src_dir` to `dst_dir` (preserving symlinks on Unix).
///
/// # Errors
///
/// Returns [`XdevError`] on filesystem copy failure.
pub fn copy_dir_recursive(src_dir: &Path, dst_dir: &Path) -> Result<(), XdevError> {
    copy_app_tree(src_dir, dst_dir, 0)
}

fn copy_app_tree(src_dir: &Path, dst_dir: &Path, depth: usize) -> Result<(), XdevError> {
    const DEPTH_MAX: usize = 64;
    if depth > DEPTH_MAX || dst_dir.is_symlink() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "unsafe app copy destination or nesting depth",
        ));
    }
    fs::create_dir_all(dst_dir).map_err(|err| XdevError::io(dst_dir, &err))?;
    let entries = fs::read_dir(src_dir).map_err(|err| XdevError::io(src_dir, &err))?;
    for entry_res in entries {
        let entry = entry_res.map_err(|err| XdevError::io(src_dir, &err))?;
        let src_path = entry.path();
        let dst_path = dst_dir.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path).map_err(|err| XdevError::io(&src_path, &err))?;
        if meta.file_type().is_symlink() {
            copy_symlink_entry(&src_path, &dst_path)?;
        } else if meta.is_dir() {
            copy_app_tree(&src_path, &dst_path, depth + 1)?;
        } else if meta.is_file() && !dst_path.is_symlink() {
            retry_interrupted(|| fs::copy(&src_path, &dst_path))
                .map_err(|err| XdevError::io(&dst_path, &err))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                ensure_world_readable_mode(&dst_path, meta.permissions().mode())?;
            }
        } else {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                "unsupported app bundle entry",
            ));
        }
    }
    Ok(())
}

fn copy_symlink_entry(src_path: &Path, dst_path: &Path) -> Result<(), XdevError> {
    #[cfg(unix)]
    {
        let target = fs::read_link(src_path).map_err(|err| XdevError::io(src_path, &err))?;
        std::os::unix::fs::symlink(&target, dst_path).map_err(|err| XdevError::io(dst_path, &err))
    }
    #[cfg(not(unix))]
    {
        retry_interrupted(|| fs::copy(src_path, dst_path))
            .map_err(|err| XdevError::io(dst_path, &err))?;
        Ok(())
    }
}

/// Returns `true` when `binary` matches a Linux iOS-device execution context cleanly.
#[must_use]
pub const fn supports_linux_device_install(host: HostPlatform, device: &DeviceSelector) -> bool {
    matches!(host, HostPlatform::Linux) && !matches!(device, DeviceSelector::GenericBuildOnly)
}

/// Discovered primary `iOS` app target name, source dir, bundle identifier, and deployment target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredIosTarget {
    /// Target display/module name.
    pub app_name: String,
    /// Directory containing `Info.plist` (and usually app Swift/ObjC sources).
    pub app_ios_src: PathBuf,
    /// Resolved `PRODUCT_BUNDLE_IDENTIFIER`.
    pub bundle_id: String,
    /// Resolved `IPHONEOS_DEPLOYMENT_TARGET`.
    pub deployment_target: String,
    /// Merged `XCBuildConfiguration` scalar build settings (`PROJECT` < `TARGET`).
    pub build_settings: BTreeMap<String, String>,
    /// Resolved `TARGETED_DEVICE_FAMILY` raw string (for example `"1,2"`).
    pub targeted_device_family: Option<String>,
}

/// Collects deterministic `project.pbxproj` candidates under `search_dir` and returns the
/// primary iOS `.xcodeproj/project.pbxproj` and parsed metadata.
///
/// Prefers top-level `*.xcodeproj`, then `.xcworkspace` member projects, then one-level nested
/// `<subdir>/*.xcodeproj` (ignoring `Pods`/`Carthage`/`build`/`DerivedData`), choosing the first
/// project that declares a primary iOS app target.
///
/// # Errors
///
/// Returns [`XdevError`] when reading or parsing a candidate `project.pbxproj` fails.
pub(crate) fn find_ios_pbxproj(
    search_dir: &Path,
    requested_scheme: Option<&str>,
) -> Result<Option<(PathBuf, PbxProjectMetadata)>, XdevError> {
    let mut first: Option<(PathBuf, PbxProjectMetadata)> = None;
    for pbx in collect_pbxproj_candidates(search_dir) {
        let meta = read_pbxproj(&pbx)?;
        if meta.primary_ios_app_target(requested_scheme).is_some() {
            return Ok(Some((pbx, meta)));
        }
        if first.is_none() {
            first = Some((pbx, meta));
        }
    }
    Ok(first)
}

fn collect_pbxproj_candidates(search_dir: &Path) -> Vec<PathBuf> {
    let mut top_pbx = Vec::new();
    let mut workspaces = Vec::new();
    let mut nested_dirs = Vec::new();
    if let Ok(entries) = fs::read_dir(search_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            match path.extension().and_then(|ext| ext.to_str()) {
                Some("xcodeproj") if name_str != "Pods.xcodeproj" => {
                    let pbx = path.join("project.pbxproj");
                    if pbx.is_file() {
                        top_pbx.push(pbx);
                    }
                }
                Some("xcworkspace") => workspaces.push(path),
                _ if !name_str.starts_with('.')
                    && !matches!(
                        name_str.as_ref(),
                        "Pods" | "Carthage" | "build" | "DerivedData"
                    ) =>
                {
                    nested_dirs.push(path);
                }
                _ => {}
            }
        }
    }
    top_pbx.sort();
    workspaces.sort();
    nested_dirs.sort();

    let mut out = top_pbx;
    append_workspace_pbxproj_candidates(&workspaces, &mut out);
    append_nested_pbxproj_candidates(&nested_dirs, &mut out);
    out
}

fn append_workspace_pbxproj_candidates(workspaces: &[PathBuf], out: &mut Vec<PathBuf>) {
    for ws in workspaces {
        let Ok(manifest) = read_xcworkspace(ws) else {
            continue;
        };
        for member in manifest.project_paths {
            let is_pods = member.components().any(|c| c.as_os_str() == "Pods")
                || member.file_name().is_some_and(|n| n == "Pods.xcodeproj");
            if is_pods {
                continue;
            }
            let pbx = member.join("project.pbxproj");
            if pbx.is_file() && !out.contains(&pbx) {
                out.push(pbx);
            }
        }
    }
}

fn append_nested_pbxproj_candidates(nested_dirs: &[PathBuf], out: &mut Vec<PathBuf>) {
    let mut nested_pbx = Vec::new();
    for dir in nested_dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && path.extension().and_then(|ext| ext.to_str()) == Some("xcodeproj") {
                let pbx = path.join("project.pbxproj");
                if pbx.is_file() {
                    nested_pbx.push(pbx);
                }
            }
        }
    }
    nested_pbx.sort();
    for pbx in nested_pbx {
        if !out.contains(&pbx) {
            out.push(pbx);
        }
    }
}

/// Resolves the primary `iOS` app target and `ios/<App>` source folder from `project_ios`.
///
/// Falls back cleanly when the `.xcodeproj` sits under a workspace subdir (for example
/// `ios/app/app.xcodeproj` with `INFOPLIST_FILE = src/Info.plist`), when `Info.plist` lives
/// under a differently named folder (for example `RocketChatRN/Info.plist`), or when
/// `AppDelegate.swift` sits at `project_ios` root.
///
/// # Errors
///
/// Returns [`XdevError`] when `.pbxproj` parsing fails or no valid source directory exists.
pub fn discover_ios_app_target(
    project_ios: &Path,
    requested_scheme: Option<&str>,
    fallback_name: Option<String>,
    default_deployment: &str,
) -> Result<DiscoveredIosTarget, XdevError> {
    discover_configured_target(
        project_ios,
        requested_scheme,
        fallback_name,
        default_deployment,
        BuildConfiguration::Debug,
    )
}

pub(crate) fn discover_configured_target(
    project_ios: &Path,
    requested_scheme: Option<&str>,
    fallback_name: Option<String>,
    default_deployment: &str,
    configuration: BuildConfiguration,
) -> Result<DiscoveredIosTarget, XdevError> {
    let pbx_found = find_ios_pbxproj(project_ios, requested_scheme)?;
    let pbx_dir = pbx_found
        .as_ref()
        .and_then(|(pbx, _)| pbx.parent().and_then(Path::parent));
    let pbx_meta = pbx_found.as_ref().map(|(_, meta)| meta);
    let chosen = pbx_meta.and_then(|meta| meta.primary_ios_app_target(requested_scheme));
    let app_name = chosen.map_or_else(
        || fallback_name.unwrap_or_else(|| "App".to_owned()),
        |t| t.name.clone(),
    );
    validate_app_name(&app_name)?;
    let settings = chosen.and_then(|t| t.settings(configuration));
    let build_settings = pbx_meta
        .zip(chosen)
        .map_or_default(|(meta, target)| meta.merged_build_settings(target, configuration));
    let targeted_device_family = settings
        .and_then(|c| c.targeted_device_family.clone())
        .or_else(|| build_settings.get("TARGETED_DEVICE_FAMILY").cloned());
    let bundle_id = settings
        .and_then(|c| c.bundle_identifier.clone())
        .unwrap_or_else(|| format!("dev.stackflip.{}", app_name.to_ascii_lowercase()));
    let deployment_target = settings
        .and_then(|c| c.deployment_target.clone())
        .or_else(|| pbx_meta.and_then(|m| m.project_deployment_target.clone()))
        .unwrap_or_else(|| default_deployment.to_owned());
    let info_plist_rel = settings.and_then(|c| c.info_plist_file.as_deref());
    let app_ios_src = resolve_ios_app_src_dir(project_ios, pbx_dir, &app_name, info_plist_rel)?;
    Ok(DiscoveredIosTarget {
        app_name,
        app_ios_src,
        bundle_id,
        deployment_target,
        build_settings,
        targeted_device_family,
    })
}

fn resolve_ios_app_src_dir(
    project_ios: &Path,
    pbx_dir: Option<&Path>,
    app_name: &str,
    info_plist_rel: Option<&str>,
) -> Result<PathBuf, XdevError> {
    let named_dir = project_ios.join(app_name);
    if named_dir.is_dir() {
        return Ok(named_dir);
    }
    if let Some(dir) = pbx_dir.filter(|d| *d != project_ios) {
        let pbx_named = dir.join(app_name);
        if pbx_named.is_dir() {
            return Ok(pbx_named);
        }
    }
    if let Some(rel) = info_plist_rel
        && let Some(parent) = Path::new(rel).parent()
        && !parent.as_os_str().is_empty()
    {
        for base in pbx_dir.into_iter().chain(std::iter::once(project_ios)) {
            let candidate = base.join(parent);
            if candidate.is_dir() {
                return Ok(candidate);
            }
        }
    }
    for base in pbx_dir.into_iter().chain(std::iter::once(project_ios)) {
        if base.join("AppDelegate.swift").is_file() || base.join("Info.plist").is_file() {
            return Ok(base.to_path_buf());
        }
    }
    Err(XdevError::new(
        ErrorCode::ProjectNotFound,
        format!("iOS app target directory missing: {}", named_dir.display()),
    ))
}

/// Copies top-level `.swift` files from `project_ios` into `dest_swift_dir` when
/// `app_ios_src` differs from `project_ios` and lacks `AppDelegate.swift`.
///
/// # Errors
///
/// Returns [`XdevError`] when reading `project_ios` or writing into `app_root` fails.
pub fn copy_root_swift_if_needed(
    app_root: &SafeOutputRoot,
    project_ios: &Path,
    app_ios_src: &Path,
    dest_swift_dir: &Path,
) -> Result<usize, XdevError> {
    if app_ios_src == project_ios || app_ios_src.join("AppDelegate.swift").is_file() {
        return Ok(0);
    }
    let mut copied = 0usize;
    let entries = fs::read_dir(project_ios).map_err(|err| XdevError::io(project_ios, &err))?;
    for entry in entries {
        let entry = entry.map_err(|err| XdevError::io(project_ios, &err))?;
        let path = entry.path();
        if path.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("swift"))
        {
            let bytes = fs::read(&path).map_err(|err| XdevError::io(&path, &err))?;
            app_root
                .write_regenerable_if_changed(&dest_swift_dir.join(entry.file_name()), &bytes)?;
            copied += 1;
        }
    }
    Ok(copied)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;
    use xdev_core::model::InstallPolicy;

    use super::*;
    use crate::mock_usbmuxd::env_with_ios16_device;

    #[test]
    fn linker_note_is_only_for_human_simulator_builds() {
        for target in [
            LinuxBuildTarget::SimulatorX86_64,
            LinuxBuildTarget::SimulatorArm64,
        ] {
            let mut err = Vec::new();
            target.emit_linker_note(OutputFormat::Json, &mut err);
            assert_eq!(err, [] as [u8; 0]);
            target.emit_linker_note(OutputFormat::Human, &mut err);
            let text = String::from_utf8(err).unwrap();
            assert!(text.contains("ld64.lld"));
            assert!(text.contains("iOS Simulator"));
            assert!(text.contains("non-fatal"));
        }
        let mut err = Vec::new();
        LinuxBuildTarget::DeviceArm64.emit_linker_note(OutputFormat::Human, &mut err);
        assert_eq!(err, [] as [u8; 0]);
    }

    #[test]
    fn generic_device_and_no_install_skip_prebuilt_install_and_launch() {
        let dir = TempDir::new().unwrap();
        let app_dir = dir.path().join("Demo.app");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(
            app_dir.join("Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>Demo</string>
<key>CFBundleIdentifier</key><string>dev.demo.app</string>
</dict></plist>"#,
        )
        .unwrap();

        let fake_probe = ToolchainProbe {
            host: HostPlatform::Linux,
            swift_bin: None,
            swift_version: None,
            swift_cpp_include: None,
            xtool_bin: Some(dir.path().join("nonexistent-xtool")),
            xtool_version: None,
            xtool_meets_floor: false,
            simctl_bin: None,
            darwin_sdk: None,
            ruby_bin: None,
            node_bin: None,
            bun_bin: None,
            usbmuxd_socket: PathBuf::from("/var/run/usbmuxd"),
            usbmuxd_available: false,
            issues: Vec::new(),
        };
        let mut opts = RunIosOptions {
            project_dir: dir.path().to_path_buf(),
            configuration: BuildConfiguration::Debug,
            device: DeviceSelector::Auto,
            port: 8081,
            scheme: None,
            binary: Some(app_dir.clone()),
            output: None,
            build_dir: None,
            dev_client_ipa: None,
            build_cache: BuildCachePolicy::Reuse,
            install: InstallPolicy::SkipInstall,
            bundler: BundlerPolicy::Start,
            rebundle: RebundlePolicy::Default,
            simulator: false,
            sim_os: None,
            sim_arch: None,
            skip_preflight: false,
            output_format: OutputFormat::Human,
        };
        assert_eq!(
            install_prebuilt_binary(&app_dir, &opts, &fake_probe, &EnvSnapshot::default()).unwrap(),
            ("Demo".to_owned(), "dev.demo.app".to_owned())
        );

        opts.install = InstallPolicy::Install;
        opts.device = DeviceSelector::GenericBuildOnly;
        assert_eq!(
            install_prebuilt_binary(&app_dir, &opts, &fake_probe, &EnvSnapshot::default()).unwrap(),
            ("Demo".to_owned(), "dev.demo.app".to_owned())
        );
        run_xtool_launch(
            &dir.path().join("nonexistent-xtool"),
            "dev.demo.app",
            &DeviceSelector::GenericBuildOnly,
            "",
            &["-Arg"],
        )
        .unwrap();
    }

    #[test]
    fn cache_reuse_gate_and_relative_install_path_resolution() {
        let mut opts = RunIosOptions {
            project_dir: PathBuf::from("/tmp/proj"),
            configuration: BuildConfiguration::Debug,
            device: DeviceSelector::Auto,
            port: 8081,
            scheme: None,
            binary: None,
            output: None,
            build_dir: None,
            dev_client_ipa: None,
            build_cache: BuildCachePolicy::Reuse,
            install: InstallPolicy::Install,
            bundler: BundlerPolicy::Start,
            rebundle: RebundlePolicy::Default,
            simulator: false,
            sim_os: None,
            sim_arch: None,
            skip_preflight: false,
            output_format: OutputFormat::Human,
        };
        assert!(can_reuse_native_build_cache(&opts));
        assert!(can_reuse_codegen(&opts));

        opts.configuration = BuildConfiguration::Release;
        assert!(!can_reuse_native_build_cache(&opts));
        assert!(!can_reuse_codegen(&opts));
        opts.configuration = BuildConfiguration::Debug;
        opts.bundler = BundlerPolicy::Skip;
        assert!(!can_reuse_native_build_cache(&opts));
        assert!(can_reuse_codegen(&opts));
        opts.bundler = BundlerPolicy::Start;
        opts.rebundle = RebundlePolicy::UnstableRebundle;
        assert!(!can_reuse_native_build_cache(&opts));
        assert!(!can_reuse_codegen(&opts));
        opts.rebundle = RebundlePolicy::Default;
        opts.build_cache = BuildCachePolicy::Bypass;
        assert!(!can_reuse_native_build_cache(&opts));
        assert!(!can_reuse_codegen(&opts));

        assert!(resolve_install_artifact_path(Path::new("Cargo.toml"), None).is_absolute());
        let joined =
            resolve_install_artifact_path(Path::new("dist/Missing.app"), Some(Path::new("/work")));
        assert_eq!(joined, PathBuf::from("/work/dist/Missing.app"));
    }

    #[test]
    fn discovers_ios_target_with_root_app_delegate_and_info_plist_subdir() {
        let dir = TempDir::new().unwrap();
        let ios = dir.path().join("ios");
        let pbx = ios.join("Rocket.xcodeproj");
        fs::create_dir_all(&pbx).unwrap();
        fs::create_dir_all(ios.join("RocketRN")).unwrap();
        fs::write(ios.join("AppDelegate.swift"), "// root delegate\n").unwrap();
        fs::write(ios.join("RocketRN/Info.plist"), "<plist/>").unwrap();
        fs::write(
            pbx.join("project.pbxproj"),
            r#"// !$*UTF8*$!
{
  objects = {
    W = { isa = PBXNativeTarget; name = "Rocket.Watch"; productType = "com.apple.product-type.application"; buildConfigurationList = WL; };
    A = { isa = PBXNativeTarget; name = "Rocket.App"; productType = "com.apple.product-type.application"; buildConfigurationList = AL; };
    WL = { isa = XCConfigurationList; buildConfigurations = (WD); };
    AL = { isa = XCConfigurationList; buildConfigurations = (AD, AR); };
    AR = { isa = XCBuildConfiguration; name = Release; buildSettings = { INFOPLIST_FILE = "RocketRN/Info.plist"; PRODUCT_BUNDLE_IDENTIFIER = "chat.release"; IPHONEOS_DEPLOYMENT_TARGET = 17.0; CURRENT_PROJECT_VERSION = 7; MARKETING_VERSION = 2.1; TARGETED_DEVICE_FAMILY = "1,2"; }; };
    WD = { isa = XCBuildConfiguration; name = Debug; buildSettings = { SDKROOT = watchos; PRODUCT_BUNDLE_IDENTIFIER = "chat.watch"; }; };
    AD = { isa = XCBuildConfiguration; name = Debug; buildSettings = { INFOPLIST_FILE = "RocketRN/Info.plist"; IPHONEOS_DEPLOYMENT_TARGET = 16.4; PRODUCT_BUNDLE_IDENTIFIER = "chat.ios"; CURRENT_PROJECT_VERSION = 1; MARKETING_VERSION = 1.0; TARGETED_DEVICE_FAMILY = "1,2"; }; };
  };
}"#,
        )
        .unwrap();

        let target = discover_ios_app_target(&ios, None, None, "16.4").unwrap();
        assert_eq!(target.app_name, "Rocket.App");
        assert_eq!(target.bundle_id, "chat.ios");
        assert_eq!(
            target
                .build_settings
                .get("CURRENT_PROJECT_VERSION")
                .map(String::as_str),
            Some("1")
        );
        assert_eq!(
            target
                .build_settings
                .get("MARKETING_VERSION")
                .map(String::as_str),
            Some("1.0")
        );
        assert_eq!(target.targeted_device_family.as_deref(), Some("1,2"));
        let release =
            discover_configured_target(&ios, None, None, "16.4", BuildConfiguration::Release)
                .unwrap();
        assert_eq!(release.bundle_id, "chat.release");
        assert_eq!(release.deployment_target, "17.0");
        assert_eq!(
            release
                .build_settings
                .get("CURRENT_PROJECT_VERSION")
                .map(String::as_str),
            Some("7")
        );
        assert_eq!(target.app_ios_src, ios.join("RocketRN"));

        let out_root = SafeOutputRoot::open_or_create(&dir.path().join("out")).unwrap();
        let dest = out_root.path().join("Sources/Rocket.App");
        let copied =
            copy_root_swift_if_needed(&out_root, &ios, &target.app_ios_src, &dest).unwrap();
        assert_eq!(copied, 1);
        assert!(dest.join("AppDelegate.swift").is_file());
    }

    #[test]
    fn discovers_nested_workspace_xcodeproj_preferring_app_target_over_sdk() {
        let dir = TempDir::new().unwrap();
        let ios = dir.path().join("ios");
        fs::create_dir_all(ios.join("app/app.xcodeproj")).unwrap();
        fs::create_dir_all(ios.join("sdk/sdk.xcodeproj")).unwrap();
        fs::create_dir_all(ios.join("Pods/Pods.xcodeproj")).unwrap();
        fs::create_dir_all(ios.join("app/src")).unwrap();
        fs::create_dir_all(ios.join("Demo.xcworkspace")).unwrap();
        fs::write(ios.join("app/src/Info.plist"), "<plist/>").unwrap();
        fs::write(
            ios.join("app/src/AppDelegate.swift"),
            "// nested delegate\n",
        )
        .unwrap();
        fs::write(
            ios.join("Demo.xcworkspace/contents.xcworkspacedata"),
            "<Workspace version=\"1.0\"><FileRef location=\"group:sdk/sdk.xcodeproj\"/><FileRef location=\"group:app/app.xcodeproj\"/></Workspace>",
        )
        .unwrap();
        fs::write(
            ios.join("sdk/sdk.xcodeproj/project.pbxproj"),
            r#"// !$*UTF8*$!
{
  objects = {
    S = { isa = PBXNativeTarget; name = "DemoSDK"; productType = "com.apple.product-type.framework"; buildConfigurationList = SL; };
    SL = { isa = XCConfigurationList; buildConfigurations = (SD); };
    SD = { isa = XCBuildConfiguration; name = Debug; buildSettings = { PRODUCT_BUNDLE_IDENTIFIER = "org.demo.sdk"; }; };
  };
}"#,
        )
        .unwrap();
        fs::write(
            ios.join("app/app.xcodeproj/project.pbxproj"),
            r#"// !$*UTF8*$!
{
  objects = {
    A = { isa = PBXNativeTarget; name = "demo-app"; productType = "com.apple.product-type.application"; buildConfigurationList = AL; };
    AL = { isa = XCConfigurationList; buildConfigurations = (AD); };
    AD = { isa = XCBuildConfiguration; name = Debug; buildSettings = { INFOPLIST_FILE = "src/Info.plist"; IPHONEOS_DEPLOYMENT_TARGET = 15.1; PRODUCT_BUNDLE_IDENTIFIER = "org.demo.app"; }; };
  };
}"#,
        )
        .unwrap();

        let target = discover_ios_app_target(&ios, None, None, "15.1").unwrap();
        assert_eq!(target.app_name, "demo-app");
        assert_eq!(target.bundle_id, "org.demo.app");
        assert_eq!(target.app_ios_src, ios.join("app/src"));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_node_package_root_fast_fails_without_node_modules_and_adds_hint_on_missing_mod() {
        let dir = TempDir::new().unwrap();
        let proj = dir.path().join("app");
        fs::create_dir_all(&proj).unwrap();

        let marker = dir.path().join("spawned");
        let fake_node = dir.path().join("fake-node");
        fs::write(
            &fake_node,
            format!(
                "#!/bin/sh\ntouch '{}'\necho \"Error: Cannot find module 'expo/package.json'\" >&2\nexit 1\n",
                marker.display()
            ),
        )
        .unwrap();
        crate::test_support::make_executable(&fake_node).unwrap();

        let err = resolve_node_package_root(&fake_node, &proj, "expo/package.json").unwrap_err();
        assert_eq!(err.code(), ErrorCode::ProjectNotFound);
        assert!(err.message().contains("no node_modules found"));
        assert!(!marker.exists(), "must not spawn node without node_modules");

        fs::create_dir_all(dir.path().join("node_modules")).unwrap();
        let err2 = resolve_node_package_root(&fake_node, &proj, "expo/package.json").unwrap_err();
        assert!(marker.exists());
        assert!(err2.hint().is_some_and(|h| h.contains("node_modules")));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_node_package_root_follows_pnpm_symlinks_for_transitive_deps() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let dir = TempDir::new().unwrap();
        let proj = dir.path().join("app");
        let pnpm_mods = proj.join("node_modules/.pnpm/expo@57/node_modules");
        let real_expo = pnpm_mods.join("expo");
        let real_al = pnpm_mods.join("expo-modules-autolinking");
        fs::create_dir_all(&real_expo).unwrap();
        fs::create_dir_all(&real_al).unwrap();
        fs::write(proj.join("package.json"), r#"{"name":"app"}"#).unwrap();
        fs::write(real_expo.join("package.json"), r#"{"name":"expo"}"#).unwrap();
        fs::write(
            real_al.join("package.json"),
            r#"{"name":"expo-modules-autolinking"}"#,
        )
        .unwrap();
        symlink(&real_expo, proj.join("node_modules/expo")).unwrap();

        let marker = dir.path().join("spawned");
        let poison_node = dir.path().join("poison-node");
        fs::write(
            &poison_node,
            format!("#!/bin/sh\ntouch '{}'\nexit 99\n", marker.display()),
        )
        .unwrap();
        fs::set_permissions(&poison_node, fs::Permissions::from_mode(0o755)).unwrap();

        let expo_root =
            resolve_node_package_root(&poison_node, &proj, "expo/package.json").unwrap();
        assert_eq!(expo_root, fs::canonicalize(&real_expo).unwrap());
        let al_root = resolve_node_package_root(
            &poison_node,
            &expo_root,
            "expo-modules-autolinking/package.json",
        )
        .unwrap();
        assert_eq!(al_root, fs::canonicalize(&real_al).unwrap());
        assert!(
            !marker.exists(),
            "pnpm canonical resolution must resolve transitive siblings without spawning node"
        );
    }

    #[cfg(unix)]
    #[test]
    fn app_copy_rejects_overlap_and_publishes_only_complete_bundles() {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("Demo.app");
        let dest = dir.path().join("Output.app");
        fs::create_dir(&app).unwrap();
        fs::create_dir(&dest).unwrap();
        fs::write(app.join("Info.plist"), b"new").unwrap();
        fs::write(dest.join("Info.plist"), b"previous").unwrap();
        fs::write(dest.join("main.hbc"), b"stale").unwrap();
        assert!(copy_app_bundle_to(&app, dir.path()).is_err());
        assert!(copy_app_bundle_to(&app, &app.join("nested.app")).is_err());
        assert!(copy_app_bundle_to(&app, &app.join("deeper/nested.app")).is_err());
        assert!(!app.join("deeper").exists());
        let deps = dir.path().join("node_modules");
        assert!(copy_app_bundle_to(&app, &deps.join("pkg/output.app")).is_err());
        assert!(!deps.exists());
        let socket = app.join("socket");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert!(copy_app_bundle_to(&app, &dest).is_err());
        assert_eq!(fs::read(dest.join("Info.plist")).unwrap(), b"previous");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        drop(listener);
        fs::remove_file(socket).unwrap();
        copy_app_bundle_to(&app, &dest).unwrap();
        assert_eq!(fs::read(dest.join("Info.plist")).unwrap(), b"new");
        assert!(!dest.join("main.hbc").exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn cache_rejects_other_simulator_cpu_device_and_redirected_entries() {
        use LinuxBuildTarget::{DeviceArm64, SimulatorArm64, SimulatorX86_64};
        let dir = TempDir::new().unwrap();
        let build = fs::canonicalize(dir.path()).unwrap();
        let app = cache_app_path(&build, "abc", "Demo").unwrap();
        fs::create_dir_all(&app).unwrap();
        let header: Vec<u8> = [
            0xfeed_facf,
            CPU_TYPE_ARM64,
            0,
            2,
            1,
            24,
            0,
            0,
            0x32,
            24,
            7,
            0,
            0,
            0,
        ]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
        fs::write(app.join("Demo"), header).unwrap();
        fs::write(app.join("Info.plist"), b"plist").unwrap();
        let mut hit = xdev_core::fingerprint::CachedBuildEntry {
            fingerprint: "abc".into(),
            app_name: "Demo".into(),
            bundle_identifier: "dev.demo".into(),
            app_bundle_path: app,
            signed: true,
        };
        let matches = |entry: &xdev_core::fingerprint::CachedBuildEntry, target| {
            cache_matches_target(entry, &build, target, None, false)
        };
        assert!(matches(&hit, SimulatorArm64));
        assert!(!matches(&hit, SimulatorX86_64));
        assert!(!matches(&hit, DeviceArm64));
        #[cfg(unix)]
        for name in ["Demo", "Info.plist"] {
            let slot = hit.app_bundle_path.join(name);
            let outside = build.join(name);
            fs::rename(&slot, &outside).unwrap();
            std::os::unix::fs::symlink(&outside, &slot).unwrap();
            assert!(!matches(&hit, SimulatorArm64));
            fs::remove_file(&slot).unwrap();
            fs::rename(&outside, &slot).unwrap();
        }
        hit.fingerprint = "other".into();
        assert!(!matches(&hit, SimulatorArm64));
        assert!(cache_app_path(&build, "abc", "../Demo").is_err());
    }

    #[test]
    fn install_and_launch_uses_signed_bundle_identifier_from_app_plist() {
        let dir = TempDir::new().unwrap();
        let app_dir = dir.path().join("Demo.app");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(
            app_dir.join("Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>XTL-TEAM123.com.example.Demo</string>
  <key>CFBundleExecutable</key><string>Demo</string>
</dict></plist>"#,
        )
        .unwrap();

        assert_eq!(
            resolve_launch_bundle_identifier(&app_dir, "com.example.Demo"),
            "XTL-TEAM123.com.example.Demo"
        );
        assert_eq!(
            resolve_launch_bundle_identifier(&dir.path().join("missing.app"), "com.example.Demo"),
            "com.example.Demo"
        );

        #[cfg(unix)]
        {
            let mock_xtool = dir.path().join("xtool");
            let log_path = dir.path().join("xtool.log");
            let script = format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n",
                log_path.to_string_lossy().replace('\'', "'\\''")
            );
            fs::write(&mock_xtool, script).unwrap();
            crate::test_support::make_executable(&mock_xtool).unwrap();

            install_and_launch_app_in_context(
                &XtoolInstallContext::new(
                    &mock_xtool,
                    "",
                    &env_with_ios16_device(dir.path(), "USB-1"),
                ),
                &app_dir,
                "com.example.Demo",
                &DeviceSelector::Auto,
                &["-NitroUIDevServerURL", "http://127.0.0.1:8081"],
                None,
            )
            .unwrap();
            let logged = fs::read_to_string(&log_path).unwrap();
            let lines: Vec<&str> = logged.lines().collect();
            assert_eq!(lines.len(), 2);
            assert!(lines[0].starts_with("install "));
            assert_eq!(
                lines[1],
                "launch -- XTL-TEAM123.com.example.Demo -NitroUIDevServerURL http://127.0.0.1:8081"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn install_and_launch_rejects_an_unverified_install_after_app_not_found() {
        let dir = TempDir::new().unwrap();
        let app_dir = dir.path().join("Demo.app");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(
            app_dir.join("Info.plist"),
            "<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>com.example.Demo</string><key>CFBundleExecutable</key><string>Demo</string></dict></plist>",
        )
        .unwrap();

        let mock_xtool = dir.path().join("xtool");
        let log_path = dir.path().join("xtool.log");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = \"launch\" ]; then\n  echo \"Error: Could not find an installed app with bundle ID '$3'\" >&2\n  exit 1\nfi\n",
            log_path.to_string_lossy().replace('\'', "'\\''")
        );
        fs::write(&mock_xtool, script).unwrap();
        crate::test_support::make_executable(&mock_xtool).unwrap();

        let mut hook_ran = false;
        let mut hook = |stage: LaunchStage<'_>| {
            hook_ran |= matches!(stage, LaunchStage::Launching { .. });
            Ok(())
        };
        let error = install_and_launch_app_in_context(
            &XtoolInstallContext::new(&mock_xtool, "", &env_with_ios16_device(dir.path(), "USB-1")),
            &app_dir,
            "com.example.Demo",
            &DeviceSelector::Auto,
            &["-NitroUIDevServerURL", "http://127.0.0.1:8081"],
            Some(&mut hook),
        )
        .unwrap_err();
        assert_eq!(error.code(), ErrorCode::InstallUnverified);
        assert!(error.message().contains("com.example.Demo"));
        assert!(hook_ran);
        let logged = fs::read_to_string(&log_path).unwrap();
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("install "));
        assert_eq!(lines[1], "auth status");
        assert!(lines[2].starts_with("launch "));
    }

    #[cfg(unix)]
    #[test]
    fn install_and_launch_removes_staging_dir_before_before_launch_hook() {
        let dir = TempDir::new().unwrap();
        let app_dir = dir.path().join("Demo.app");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(
            app_dir.join("Info.plist"),
            "<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>com.example.Demo</string><key>CFBundleExecutable</key><string>Demo</string></dict></plist>",
        )
        .unwrap();

        let mock_xtool = dir.path().join("xtool");
        let log_path = dir.path().join("xtool.log");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n",
            log_path.to_string_lossy().replace('\'', "'\\''")
        );
        fs::write(&mock_xtool, script).unwrap();
        crate::test_support::make_executable(&mock_xtool).unwrap();

        let mut stages_during_hook = Vec::new();
        let mut hook = |stage: LaunchStage<'_>| {
            if stage == LaunchStage::Installing {
                return Ok(());
            }
            for entry in fs::read_dir(dir.path()).unwrap() {
                let name = entry.unwrap().file_name().to_string_lossy().into_owned();
                if name.starts_with(".xdev-stage-") {
                    stages_during_hook.push(name);
                }
            }
            Ok(())
        };
        let env = EnvSnapshot {
            usbmuxd_socket_address: Some(dir.path().join("absent.sock").display().to_string()),
            ..EnvSnapshot::default()
        };
        install_and_launch_app_in_context(
            &XtoolInstallContext::new(&mock_xtool, "", &env),
            &app_dir,
            "com.example.Demo",
            &DeviceSelector::Named("USB-1".to_owned()),
            &[],
            Some(&mut hook),
        )
        .unwrap();

        let logged = fs::read_to_string(&log_path).unwrap();
        assert!(
            logged.lines().next().is_some_and(|line| {
                line.starts_with("install ") && line.contains(".xdev-stage-")
            }),
            "expected staged install call, got: {logged}"
        );
        assert!(
            stages_during_hook.is_empty(),
            "staging dir still existed during before_launch: {stages_during_hook:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn failed_native_usb_launch_does_not_fail_the_install() {
        let dir = TempDir::new().unwrap();
        let app_dir = dir.path().join("Demo.app");
        fs::create_dir_all(&app_dir).unwrap();
        let xtool = dir.path().join("xtool");
        let calls = dir.path().join("xtool.log");
        fs::write(
            &xtool,
            format!("#!/bin/sh\necho \"$1\" >> '{}'\n", calls.display()),
        )
        .unwrap();
        crate::test_support::make_executable(&xtool).unwrap();
        let env = EnvSnapshot {
            usbmuxd_socket_address: Some(dir.path().join("absent.sock").display().to_string()),
            ..EnvSnapshot::default()
        };
        install_and_launch_app_in_context(
            &XtoolInstallContext::new(&xtool, "", &env),
            &app_dir,
            "com.example.Demo",
            &DeviceSelector::Named("USB-1".to_owned()),
            &[],
            None,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&calls).unwrap(), "install\nauth\n");
    }

    #[test]
    fn classifies_expected_usb_launch_restrictions_vs_unexpected_failures() {
        assert_eq!(
            classify_xtool_launch_failure(
                b"Waiting for device to be connected...\nError: Could not find an installed app with bundle ID 'com.example.Demo'\n",
                b"",
                Some(1),
            ),
            UsbLaunchOutcome::AppNotFound
        );
        assert_eq!(
            classify_xtool_launch_failure(b"Error: lockdownd denied debugserver\n", b"", Some(1)),
            UsbLaunchOutcome::UnavailableExpected
        );
        assert_eq!(
            classify_xtool_launch_failure(
                b"Waiting for device to be connected...\nError: invalid --udid value\n",
                b"",
                Some(1),
            ),
            UsbLaunchOutcome::FailedUnexpected("Error: invalid --udid value".to_owned())
        );
        assert_eq!(
            classify_xtool_launch_failure(b"", b"", Some(2)),
            UsbLaunchOutcome::FailedUnexpected("exit code 2".to_owned())
        );
    }

    #[test]
    fn invalidates_stale_xcbuilddata_on_missing_or_changed_stamp_and_preserves_checkouts() {
        let dir = TempDir::new().unwrap();
        let pkg = dir.path().join("pkg");
        let checkout_pkg = pkg.join(".build/checkouts/clerk-ios/Package.swift");
        let manifest_pif = pkg.join(".build/manifest.pif");
        let intermediates = pkg.join(".build/out/Intermediates.noindex");
        let msgpack = intermediates.join("XCBuildData/old.xcbuilddata/description.msgpack");
        let clerk_obj = intermediates.join("Clerk.build/obj.o");
        for file in [&checkout_pkg, &manifest_pif, &msgpack, &clerk_obj] {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, b"fixture").unwrap();
        }

        let shim_dir = dir.path().join("shims/swift");
        fs::create_dir_all(&shim_dir).unwrap();
        let swift_wrapper = shim_dir.join("swift");
        fs::write(&swift_wrapper, b"#!/bin/sh\necho v1\n").unwrap();
        let swift_path = format!("{}:/usr/bin", shim_dir.display());
        let stamp_v1 = compute_xcbuilddata_stamp(&swift_path, "debug", None, None);

        invalidate_stale_xcbuilddata(&pkg, &stamp_v1).unwrap();
        assert!(!intermediates.join("XCBuildData").exists());
        assert!(!manifest_pif.exists());
        assert!(checkout_pkg.is_file());
        assert!(clerk_obj.is_file());

        fs::create_dir_all(msgpack.parent().unwrap()).unwrap();
        fs::write(&msgpack, b"fresh").unwrap();
        let before = xdev_core::overlay::staged_files_synced();
        record_xcbuilddata_stamp(&pkg, &stamp_v1).unwrap();
        assert_eq!(xdev_core::overlay::staged_files_synced(), before + 1);
        invalidate_stale_xcbuilddata(&pkg, &stamp_v1).unwrap();
        assert!(msgpack.is_file());

        fs::write(&swift_wrapper, b"#!/bin/sh\necho v2\n").unwrap();
        let stamp_v2 = compute_xcbuilddata_stamp(&swift_path, "debug", None, None);
        assert_ne!(stamp_v1, stamp_v2);
        invalidate_stale_xcbuilddata(&pkg, &stamp_v2).unwrap();
        assert!(!intermediates.join("XCBuildData").exists());

        #[cfg(unix)]
        {
            let outside = dir.path().join("outside-xcbuilddata");
            fs::create_dir_all(&outside).unwrap();
            let marker = outside.join("keep.txt");
            fs::write(&marker, b"safe").unwrap();
            std::os::unix::fs::symlink(&outside, intermediates.join("XCBuildData")).unwrap();
            invalidate_stale_xcbuilddata(&pkg, &stamp_v2).unwrap();
            assert!(marker.is_file());
        }
    }

    #[test]
    fn computes_target_nofile_limit_without_lowering_or_exceeding_hard() {
        assert_eq!(
            compute_target_nofile_limit(Some(1024), Some(1_048_576), 65_536),
            Some(65_536)
        );
        assert_eq!(
            compute_target_nofile_limit(Some(1024), Some(4096), 65_536),
            Some(4096)
        );
        assert_eq!(
            compute_target_nofile_limit(Some(1024), None, 65_536),
            Some(65_536)
        );
        assert_eq!(
            compute_target_nofile_limit(Some(131_072), Some(1_048_576), 65_536),
            None
        );
        assert_eq!(
            compute_target_nofile_limit(Some(65_536), Some(1_048_576), 65_536),
            None
        );
        assert_eq!(compute_target_nofile_limit(None, None, 65_536), None);
        assert_eq!(
            compute_target_nofile_limit(Some(1024), Some(1024), 65_536),
            None
        );
        assert_eq!(
            compute_target_nofile_limit(Some(2048), Some(1024), 65_536),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_xtool_checked_with_stamp_preserves_fresh_xcbuilddata_after_late_failure() {
        let dir = TempDir::new().unwrap();
        let pkg = dir.path().join("pkg");
        let stale_db = pkg.join(".build/out/Intermediates.noindex/XCBuildData/stale/build.db");
        let fresh_db = pkg.join(".build/out/Intermediates.noindex/XCBuildData/fresh/build.db");
        let manifest_pif = pkg.join(".build/manifest.pif");
        let stamp_file = pkg.join(".build/out/Intermediates.noindex/.xdev-platform-overlay-stamp");
        let fail_early = dir.path().join("fail-early");
        let marker = dir.path().join("created-xcbuilddata");

        for f in [&stale_db, &manifest_pif] {
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, b"stale").unwrap();
        }
        fs::write(&fail_early, b"1").unwrap();

        let mock_xtool = dir.path().join("xtool");
        let script = format!(
            "#!/bin/sh\nif [ -f '{early}' ]; then exit 1; fi\nif [ ! -f '{mark}' ]; then\n  mkdir -p '{fresh_dir}' && touch '{fresh}' && touch '{mark}' && exit 1\nfi\ntest -f '{fresh}' || exit 2\n",
            early = fail_early.display(),
            mark = marker.display(),
            fresh_dir = fresh_db.parent().unwrap().display(),
            fresh = fresh_db.display(),
        );
        fs::write(&mock_xtool, script).unwrap();
        crate::test_support::make_executable(&mock_xtool).unwrap();

        let err_early = run_xtool_checked_with_stamp(
            &mock_xtool,
            &["dev"],
            &pkg,
            "/usr/bin:/bin",
            "debug",
            None,
        );
        assert!(err_early.is_err());
        assert!(!stale_db.exists());
        assert!(!stamp_file.exists());

        fs::remove_file(&fail_early).unwrap();
        let err_late = run_xtool_checked_with_stamp(
            &mock_xtool,
            &["dev"],
            &pkg,
            "/usr/bin:/bin",
            "debug",
            None,
        );
        assert!(err_late.is_err());
        assert!(fresh_db.is_file());
        assert!(stamp_file.is_file());

        run_xtool_checked_with_stamp(&mock_xtool, &["dev"], &pkg, "/usr/bin:/bin", "debug", None)
            .unwrap();
        assert!(fresh_db.is_file());
        assert!(stamp_file.is_file());
    }

    #[test]
    fn format_dev_server_http_url_formats_ipv4_hostname_and_ipv6() {
        assert_eq!(
            format_dev_server_http_url("192.168.10.210", 8081),
            "http://192.168.10.210:8081"
        );
        assert_eq!(
            format_dev_server_http_url("  devbox.local  ", 8082),
            "http://devbox.local:8082"
        );
        assert_eq!(format_dev_server_http_url("::1", 8081), "http://[::1]:8081");
        assert_eq!(
            format_dev_server_http_url("[fd00::1]", 8081),
            "http://[fd00::1]:8081"
        );
    }

    #[test]
    fn cache_matches_live_metro_policy_validates_bundle_absence_and_default_url() {
        let dir = TempDir::new().unwrap();
        let app_dir = dir.path().join("Demo.app");
        fs::create_dir_all(&app_dir).unwrap();
        let plist_path = app_dir.join("Info.plist");
        let stale_bundle = app_dir.join("main.jsbundle");
        fs::write(&stale_bundle, b"// stale").unwrap();
        fs::write(
            &plist_path,
            "<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>dev.demo</string></dict></plist>",
        )
        .unwrap();

        assert!(cache_matches_live_metro_policy(&app_dir, true, None));
        assert!(!cache_matches_live_metro_policy(
            &app_dir,
            false,
            Some("http://192.168.1.10:8081")
        ));

        fs::remove_file(&stale_bundle).unwrap();
        assert!(!cache_matches_live_metro_policy(
            &app_dir,
            false,
            Some("http://192.168.1.10:8081")
        ));
        assert!(cache_matches_live_metro_policy(&app_dir, false, None));

        fs::write(
            &plist_path,
            "<plist version=\"1.0\"><dict><key>DEV_CLIENT_DEFAULT_LAUNCHER_URL</key><string>http://192.168.1.99:8081</string></dict></plist>",
        )
        .unwrap();
        assert!(!cache_matches_live_metro_policy(
            &app_dir,
            false,
            Some("http://192.168.1.10:8081")
        ));
        assert!(cache_matches_live_metro_policy(
            &app_dir,
            false,
            Some("http://192.168.1.99:8081")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn install_and_launch_stages_unsigned_copy_and_passes_signed_bundle_id_to_hook() {
        let dir = TempDir::new().unwrap();
        let app_dir = dir.path().join("Demo.app");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(
            app_dir.join("Info.plist"),
            "<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>com.example.Demo</string><key>CFBundleExecutable</key><string>Demo</string></dict></plist>\n",
        )
        .unwrap();

        let mock_xtool = dir.path().join("xtool");
        let log_path = dir.path().join("xtool.log");
        let script = format!(
            "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = \"install\" ]; then\n  printf '%s\\n' '<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>XTL-TEAM999.com.example.Demo</string><key>CFBundleExecutable</key><string>Demo</string></dict></plist>' > \"$2/Info.plist\"\nfi\n",
            log_path.to_string_lossy().replace('\'', "'\\''")
        );
        fs::write(&mock_xtool, script).unwrap();
        crate::test_support::make_executable(&mock_xtool).unwrap();

        let mut hook_bundle_id: Option<String> = None;
        let mut hook = |stage: LaunchStage<'_>| {
            if let LaunchStage::Launching { bundle_id } = stage {
                hook_bundle_id = Some(bundle_id.to_owned());
            }
            Ok(())
        };
        install_and_launch_app_in_context(
            &XtoolInstallContext::new(&mock_xtool, "", &env_with_ios16_device(dir.path(), "USB-1")),
            &app_dir,
            "com.example.Demo",
            &DeviceSelector::Auto,
            &["--initialUrl", "http://192.168.10.210:8081"],
            Some(&mut hook),
        )
        .unwrap();

        assert_eq!(
            hook_bundle_id.as_deref(),
            Some("XTL-TEAM999.com.example.Demo")
        );
        let original_plist = fs::read_to_string(app_dir.join("Info.plist")).unwrap();
        assert!(original_plist.contains("<string>com.example.Demo</string>"));
        assert!(!original_plist.contains("XTL-TEAM999"));

        let logged = fs::read_to_string(&log_path).unwrap();
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("install "));
        assert_ne!(lines[0], format!("install {}", app_dir.display()));
        assert_eq!(
            lines[1],
            "launch -- XTL-TEAM999.com.example.Demo --initialUrl http://192.168.10.210:8081"
        );
    }

    #[test]
    fn parse_xtool_signing_identity_prefix_handles_xcode_and_asc_outputs() {
        let xcode = "Logged in.\n- Apple ID: user@example.com\n- Team ID: 67y3dwny2b\n";
        assert_eq!(
            parse_xtool_signing_identity_prefix(xcode).as_deref(),
            Some("67Y3DWNY2B")
        );

        let asc =
            "Logged in.\n- ASC key ID: ABC123\n- Issuer ID: 1a2b3c4d-5678-90ab-cdef-1234567890ab\n";
        assert_eq!(
            parse_xtool_signing_identity_prefix(asc).as_deref(),
            Some("1A2B3C4D")
        );

        assert_eq!(parse_xtool_signing_identity_prefix("Logged out\n"), None);
        assert_eq!(parse_xtool_signing_identity_prefix("- Team ID:   \n"), None);
        assert_eq!(
            parse_xtool_signing_identity_prefix("- Team ID: bad!id\n"),
            None
        );

        assert_eq!(
            apply_xtool_bundle_id_prefix("com.example.Demo", Some("67Y3DWNY2B")),
            "XTL-67Y3DWNY2B.com.example.Demo"
        );
        assert_eq!(
            apply_xtool_bundle_id_prefix("XTL-EXISTING.com.example.Demo", Some("67Y3DWNY2B")),
            "XTL-EXISTING.com.example.Demo"
        );
        assert_eq!(
            apply_xtool_bundle_id_prefix("com.example.Demo", None),
            "com.example.Demo"
        );
    }

    #[cfg(unix)]
    #[test]
    fn install_and_launch_derives_xtl_bundle_id_from_xtool_auth_status() {
        let dir = TempDir::new().unwrap();
        let app_dir = dir.path().join("Demo.app");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(
            app_dir.join("Info.plist"),
            "<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>com.example.Demo</string><key>CFBundleExecutable</key><string>Demo</string></dict></plist>\n",
        )
        .unwrap();

        let mock_xtool = dir.path().join("xtool");
        let log_path = dir.path().join("xtool.log");
        let script = format!(
            "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = \"auth\" ] && [ \"${{2:-}}\" = \"status\" ]; then\n  printf 'Logged in.\\n- Apple ID: dev@example.com\\n- Team ID: 67Y3DWNY2B\\n'\nfi\n",
            log_path.to_string_lossy().replace('\'', "'\\''")
        );
        fs::write(&mock_xtool, script).unwrap();
        crate::test_support::make_executable(&mock_xtool).unwrap();

        let mut hook_bundle_id: Option<String> = None;
        let mut hook = |stage: LaunchStage<'_>| {
            if let LaunchStage::Launching { bundle_id } = stage {
                hook_bundle_id = Some(bundle_id.to_owned());
            }
            Ok(())
        };
        install_and_launch_app_in_context(
            &XtoolInstallContext::new(&mock_xtool, "", &env_with_ios16_device(dir.path(), "USB-1")),
            &app_dir,
            "com.example.Demo",
            &DeviceSelector::Auto,
            &["--initialUrl", "http://192.168.10.210:8081"],
            Some(&mut hook),
        )
        .unwrap();

        assert_eq!(
            hook_bundle_id.as_deref(),
            Some("XTL-67Y3DWNY2B.com.example.Demo")
        );
        let original_plist = fs::read_to_string(app_dir.join("Info.plist")).unwrap();
        assert!(original_plist.contains("<string>com.example.Demo</string>"));
        assert!(!original_plist.contains("67Y3DWNY2B"));

        let logged = fs::read_to_string(&log_path).unwrap();
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("install "));
        assert_ne!(lines[0], format!("install {}", app_dir.display()));
        assert_eq!(lines[1], "auth status");
        assert_eq!(
            lines[2],
            "launch -- XTL-67Y3DWNY2B.com.example.Demo --initialUrl http://192.168.10.210:8081"
        );
    }

    #[test]
    fn parses_xcode_app_group_prefix_and_formats_group_id() {
        let apple_id = "Logged in.\n- Apple ID: dev@example.com\n- Team ID: 67y3dwny2b\n";
        assert_eq!(
            parse_xtool_xcode_app_group_prefix(apple_id).as_deref(),
            Some("67Y3DWNY2B")
        );
        let asc = "Logged in.\n- ASC key ID: ABC123\n- Issuer ID: 1a2b3c4d-5678-90ab-cdef\n";
        assert_eq!(parse_xtool_xcode_app_group_prefix(asc), None);

        assert_eq!(
            apply_xtool_app_group_prefix("group.com.otalog.app", "67Y3DWNY2B").as_deref(),
            Some("group.XTL-67Y3DWNY2B.com.otalog.app")
        );
        assert_eq!(
            apply_xtool_app_group_prefix("group.XTL-67Y3DWNY2B.com.otalog.app", "67Y3DWNY2B"),
            None
        );
        assert_eq!(
            apply_xtool_app_group_prefix("com.otalog.app", "67Y3DWNY2B"),
            None
        );
        assert_eq!(
            apply_xtool_app_group_prefix("group.com.otalog.app", ""),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn install_rewrites_staged_app_group_plists_without_mutating_cached_app() {
        use xdev_core::codesign::embed_entitlements;

        fn minimal_arm64_macho() -> Vec<u8> {
            let mut buf = vec![0u8; 4096];
            buf[0..4].copy_from_slice(&0xfeed_facfu32.to_le_bytes());
            buf[4..8].copy_from_slice(&CPU_TYPE_ARM64.to_le_bytes());
            buf[12..16].copy_from_slice(&2u32.to_le_bytes());
            buf[16..20].copy_from_slice(&1u32.to_le_bytes());
            buf[20..24].copy_from_slice(&72u32.to_le_bytes());
            let mut seg = [0u8; 72];
            seg[0..4].copy_from_slice(&0x19u32.to_le_bytes());
            seg[4..8].copy_from_slice(&72u32.to_le_bytes());
            seg[8..18].copy_from_slice(b"__LINKEDIT");
            seg[24..32].copy_from_slice(&0x1_0000_0000u64.to_le_bytes());
            seg[32..40].copy_from_slice(&4096u64.to_le_bytes());
            seg[40..48].copy_from_slice(&0u64.to_le_bytes());
            seg[48..56].copy_from_slice(&4096u64.to_le_bytes());
            buf[32..104].copy_from_slice(&seg);
            buf
        }

        let dir = TempDir::new().unwrap();
        let app_dir = dir.path().join("Demo.app");
        let ext_dir = app_dir.join("PlugIns/ExpoWidgetsTarget.appex");
        fs::create_dir_all(&ext_dir).unwrap();
        let entitlements = br#"<plist version="1.0"><dict><key>com.apple.security.application-groups</key><array><string>group.com.otalog.app</string></array></dict></plist>"#;
        let main_exe = app_dir.join("Demo");
        let ext_exe = ext_dir.join("ExpoWidgetsTarget");
        fs::write(&main_exe, minimal_arm64_macho()).unwrap();
        fs::write(&ext_exe, minimal_arm64_macho()).unwrap();
        embed_entitlements(&main_exe, "com.otalog.app", entitlements).unwrap();
        embed_entitlements(&ext_exe, "com.otalog.app.ExpoWidgetsTarget", entitlements).unwrap();

        let main_plist = "<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>com.otalog.app</string><key>CFBundleExecutable</key><string>Demo</string><key>ExpoWidgetsAppGroupIdentifier</key><string>group.com.otalog.app</string></dict></plist>\n";
        let ext_plist = "<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>com.otalog.app.ExpoWidgetsTarget</string><key>CFBundleExecutable</key><string>ExpoWidgetsTarget</string><key>ExpoWidgetsAppGroupIdentifier</key><string>group.com.otalog.app</string><key>NSExtension</key><dict><key>NSExtensionPointIdentifier</key><string>com.apple.widgetkit-extension</string></dict></dict></plist>\n";
        fs::write(app_dir.join("Info.plist"), main_plist).unwrap();
        fs::write(ext_dir.join("Info.plist"), ext_plist).unwrap();

        let captured_main = dir.path().join("captured-main.plist");
        let captured_ext = dir.path().join("captured-ext.plist");
        let mock_xtool = dir.path().join("xtool");
        let script = format!(
            "#!/bin/sh\nset -eu\nif [ \"$1\" = \"auth\" ] && [ \"${{2:-}}\" = \"status\" ]; then\n  printf 'Logged in.\\n- Team ID: 67Y3DWNY2B\\n'\nelif [ \"$1\" = \"install\" ]; then\n  cp \"$2/Info.plist\" '{}'\n  cp \"$2/PlugIns/ExpoWidgetsTarget.appex/Info.plist\" '{}'\nfi\n",
            captured_main.display(),
            captured_ext.display()
        );
        fs::write(&mock_xtool, script).unwrap();
        crate::test_support::make_executable(&mock_xtool).unwrap();

        install_and_launch_app_in_context(
            &XtoolInstallContext::new(&mock_xtool, "", &env_with_ios16_device(dir.path(), "USB-1")),
            &app_dir,
            "com.otalog.app",
            &DeviceSelector::Auto,
            &[],
            None,
        )
        .unwrap();

        let cached_main = fs::read_to_string(app_dir.join("Info.plist")).unwrap();
        let cached_ext = fs::read_to_string(ext_dir.join("Info.plist")).unwrap();
        assert!(cached_main.contains("<string>group.com.otalog.app</string>"));
        assert!(cached_ext.contains("<string>group.com.otalog.app</string>"));
        assert!(!cached_main.contains("XTL-67Y3DWNY2B"));
        assert!(!cached_ext.contains("XTL-67Y3DWNY2B"));

        let sent_main = fs::read_to_string(&captured_main).unwrap();
        let sent_ext = fs::read_to_string(&captured_ext).unwrap();
        assert!(sent_main.contains("<string>group.XTL-67Y3DWNY2B.com.otalog.app</string>"));
        assert!(sent_ext.contains("<string>group.XTL-67Y3DWNY2B.com.otalog.app</string>"));
        assert!(sent_main.contains("<string>com.otalog.app</string>"));
        assert!(sent_ext.contains("<string>com.apple.widgetkit-extension</string>"));
    }

    #[test]
    fn cache_matches_target_validates_macho_sdk_and_plist() {
        let dir = TempDir::new().unwrap();
        let app_dir = cache_app_path(dir.path(), "abc", "Demo").unwrap();
        let hit = xdev_core::fingerprint::CachedBuildEntry {
            fingerprint: "abc".into(),
            app_name: "Demo".into(),
            bundle_identifier: "dev.demo".into(),
            app_bundle_path: app_dir.clone(),
            signed: true,
        };
        fs::create_dir_all(&app_dir).unwrap();
        let write_macho = |sdk_word: u32| {
            let header: Vec<u8> = [
                0xfeed_facf,
                CPU_TYPE_ARM64,
                0,
                2,
                1,
                24,
                0,
                0,
                0x32,
                24,
                2,
                18 << 16,
                sdk_word,
                0,
            ]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
            fs::write(app_dir.join("Demo"), header).unwrap();
        };

        write_macho(27 << 16);
        let plist_path = app_dir.join("Info.plist");
        fs::write(
            &plist_path,
            "<plist version=\"1.0\"><dict><key>CFBundleExecutable</key><string>Demo</string></dict></plist>",
        )
        .unwrap();

        let matches = |ver, require_plist| {
            cache_matches_target(
                &hit,
                dir.path(),
                LinuxBuildTarget::DeviceArm64,
                ver,
                require_plist,
            )
        };
        assert!(matches(None, true));
        assert!(matches(Some("27.0"), false));
        assert!(!matches(Some("27.0"), true));

        fs::write(
            &plist_path,
            "<plist version=\"1.0\"><dict><key>CFBundleExecutable</key><string>Demo</string><key>DTPlatformVersion</key><string>27.0</string></dict></plist>",
        )
        .unwrap();
        assert!(matches(Some("27.0"), true));

        write_macho(18 << 16);
        assert!(!matches(Some("27.0"), true));
    }

    #[test]
    fn bundle_metadata_reads_reject_truncated_prefixes() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("Info.plist");
        fs::write(&path, "12345").unwrap();
        assert_eq!(read_bounded_bytes(&path, 5).unwrap(), b"12345");
        assert!(read_bounded_bytes(&path, 4).is_err());
    }

    #[test]
    fn finalize_app_bundle_info_plist_converts_xml_to_binary_and_preserves_metadata() {
        let dir = TempDir::new().unwrap();
        let app_dir = dir.path().join("Demo.app");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(
            app_dir.join("Info.plist"),
            br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>dev.expo.Payments</string>
  <key>CFBundleExecutable</key><string>Demo</string>
</dict></plist>"#,
        )
        .unwrap();

        assert!(!has_binary_info_plist(&app_dir));
        let before = xdev_core::overlay::staged_files_synced();
        finalize_app_bundle_info_plist(&app_dir).unwrap();
        assert_eq!(xdev_core::overlay::staged_files_synced(), before + 1);
        assert!(has_binary_info_plist(&app_dir));

        let (name, bundle_id) = read_prebuilt_bundle_metadata(&app_dir).unwrap();
        assert_eq!(name, "Demo");
        assert_eq!(bundle_id, "dev.expo.Payments");
    }

    #[test]
    fn write_app_package_swift_invalidates_resolved_only_on_dependency_change() {
        let dir = TempDir::new().unwrap();
        let app_dir = dir.path().join("app");
        let app_root = SafeOutputRoot::open_or_create(&app_dir).unwrap();

        let manifest_v1 = "// swift-tools-version: 6.0\nlet package = Package(\n    name: \"Demo\",\n    platforms: [.iOS(\"16.4\")],\n    dependencies: [.package(url: \"https://example.com/a.git\", from: \"0.17.26\")]\n)\n";
        let manifest_platform_only = "// swift-tools-version: 6.0\nlet package = Package(\n    name: \"Demo\",\n    platforms: [.iOS(\"17.0\")],\n    dependencies: [.package(url: \"https://example.com/a.git\", from: \"0.17.26\")]\n)\n";
        let manifest_dep_changed = "// swift-tools-version: 6.0\nlet package = Package(\n    name: \"Demo\",\n    platforms: [.iOS(\"17.0\")],\n    dependencies: [.package(url: \"https://example.com/a.git\", exact: \"0.17.26\")]\n)\n";

        // The next build reads the old manifest to decide whether `Package.resolved` is stale.
        let before = xdev_core::overlay::staged_files_synced();
        write_app_package_swift_and_invalidate_resolved(&app_root, manifest_v1).unwrap();
        assert_eq!(xdev_core::overlay::staged_files_synced(), before + 1);
        let resolved = app_dir.join("Package.resolved");
        let xtmp = app_dir.join("xtool/.xtool-tmp");
        let xtmp_resolved = xtmp.join("Package.resolved");
        let intermediates = app_dir.join(".build/out/Intermediates.noindex");
        let stamp = intermediates.join(XCBUILDDATA_STAMP_FILE);
        fs::create_dir_all(&xtmp).unwrap();
        fs::create_dir_all(&intermediates).unwrap();
        fs::write(&resolved, "{}").unwrap();
        fs::write(&xtmp_resolved, "{}").unwrap();
        fs::write(&stamp, "v2:stamp\n").unwrap();

        write_app_package_swift_and_invalidate_resolved(&app_root, manifest_platform_only).unwrap();
        assert!(resolved.is_file());
        assert!(xtmp_resolved.is_file());
        assert!(stamp.is_file());

        write_app_package_swift_and_invalidate_resolved(&app_root, manifest_dep_changed).unwrap();
        assert!(!resolved.exists());
        assert!(!xtmp_resolved.exists());
        assert!(!stamp.exists());

        #[cfg(unix)]
        {
            let outside = dir.path().join("outside-resolved.json");
            fs::write(&outside, "keep").unwrap();
            std::os::unix::fs::symlink(&outside, &resolved).unwrap();
            write_app_package_swift_and_invalidate_resolved(&app_root, manifest_v1).unwrap();
            assert!(
                resolved
                    .symlink_metadata()
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(fs::read_to_string(&outside).unwrap(), "keep");
        }
    }

    #[test]
    fn finalize_app_bundle_prunes_static_frameworks_and_keeps_dynamic() {
        let dir = TempDir::new().unwrap();
        let app_dir = dir.path().join("Demo.app");
        let fws_dir = app_dir.join("Frameworks");
        fs::create_dir_all(&fws_dir).unwrap();
        fs::write(
            app_dir.join("Info.plist"),
            br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>dev.expo.Demo</string>
  <key>CFBundleExecutable</key><string>Demo</string>
</dict></plist>"#,
        )
        .unwrap();

        let ar_bytes = b"!<arch>\n/               0           0     0     0       4         `\n\x00\x00\x00\x00";
        let static_thin = fws_dir.join("StaticThin.framework");
        fs::create_dir_all(&static_thin).unwrap();
        fs::write(static_thin.join("StaticThin"), ar_bytes).unwrap();

        let static_fat = fws_dir.join("Sentry.framework");
        fs::create_dir_all(&static_fat).unwrap();
        let mut fat_bytes = Vec::new();
        fat_bytes.extend_from_slice(&0xcafe_babeu32.to_be_bytes());
        fat_bytes.extend_from_slice(&1u32.to_be_bytes());
        fat_bytes.extend_from_slice(&CPU_TYPE_ARM64.to_be_bytes());
        fat_bytes.extend_from_slice(&0u32.to_be_bytes());
        fat_bytes.extend_from_slice(&28u32.to_be_bytes());
        fat_bytes.extend_from_slice(&u32::try_from(ar_bytes.len()).unwrap().to_be_bytes());
        fat_bytes.extend_from_slice(&0u32.to_be_bytes());
        fat_bytes.extend_from_slice(ar_bytes);
        fs::write(static_fat.join("Sentry"), &fat_bytes).unwrap();
        let extension_static = app_dir.join("PlugIns/Widgets.appex/Frameworks/Sentry.framework");
        fs::create_dir_all(&extension_static).unwrap();
        fs::write(extension_static.join("Sentry"), &fat_bytes).unwrap();

        let dynamic_fw = fws_dir.join("ExpoImage.framework");
        fs::create_dir_all(&dynamic_fw).unwrap();
        let mut dylib_hdr = [0u8; 32];
        dylib_hdr[..4].copy_from_slice(&0xfeed_facfu32.to_le_bytes());
        fs::write(dynamic_fw.join("ExpoImage"), dylib_hdr).unwrap();

        #[cfg(unix)]
        {
            let outside_fw = dir.path().join("Outside.framework");
            fs::create_dir_all(&outside_fw).unwrap();
            fs::write(outside_fw.join("Outside"), ar_bytes).unwrap();
            std::os::unix::fs::symlink(&outside_fw, fws_dir.join("Outside.framework")).unwrap();
        }

        finalize_app_bundle_info_plist(&app_dir).unwrap();
        assert!(!static_thin.exists());
        assert!(!static_fat.exists());
        assert!(!extension_static.exists());
        assert!(dynamic_fw.is_dir());
        assert!(has_binary_info_plist(&app_dir));
        #[cfg(unix)]
        {
            assert!(
                fws_dir
                    .join("Outside.framework")
                    .symlink_metadata()
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert!(dir.path().join("Outside.framework/Outside").is_file());
        }
    }

    #[cfg(unix)]
    #[test]
    fn finalize_app_bundle_normalizes_restrictive_resource_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new().unwrap();
        let app_dir = dir.path().join("Demo.app");
        fs::create_dir_all(&app_dir).unwrap();
        let plist = app_dir.join("Info.plist");
        fs::write(
            &plist,
            br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>dev.expo.Demo</string>
  <key>CFBundleExecutable</key><string>Demo</string>
</dict></plist>"#,
        )
        .unwrap();
        let car = app_dir.join("Assets.car");
        let icon = app_dir.join("AppIcon76x76@2x~ipad.png");
        let bin = app_dir.join("Demo");
        fs::write(&car, b"car").unwrap();
        fs::write(&icon, b"png").unwrap();
        fs::write(&bin, b"\xcf\xfa\xed\xfe").unwrap();
        fs::set_permissions(&plist, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&car, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&icon, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();

        finalize_app_bundle_info_plist(&app_dir).unwrap();
        assert_eq!(
            fs::metadata(&plist).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert_eq!(
            fs::metadata(&car).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert_eq!(
            fs::metadata(&icon).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert_eq!(
            fs::metadata(&bin).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[test]
    fn resolve_default_packager_host_for_target_defaults_simulators_to_loopback() {
        let env = EnvSnapshot::default();
        assert_eq!(
            resolve_default_packager_host_for_target(
                BuildConfiguration::Debug,
                BundlerPolicy::Start,
                LinuxBuildTarget::SimulatorX86_64,
                &env,
            )
            .as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(
            resolve_default_packager_host_for_target(
                BuildConfiguration::Debug,
                BundlerPolicy::Start,
                LinuxBuildTarget::SimulatorArm64,
                &env,
            )
            .as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(
            resolve_default_packager_host_for_target(
                BuildConfiguration::Debug,
                BundlerPolicy::Start,
                LinuxBuildTarget::DeviceArm64,
                &env,
            ),
            Some(resolve_advertise_host(MetroHostMode::Lan, &env))
        );
    }

    #[test]
    fn resolve_default_packager_host_for_target_honors_override_and_skip() {
        let env = EnvSnapshot::default();
        let override_env = EnvSnapshot {
            packager_hostname: Some("10.0.0.5".to_owned()),
            ..EnvSnapshot::default()
        };
        assert_eq!(
            resolve_default_packager_host_for_target(
                BuildConfiguration::Debug,
                BundlerPolicy::Start,
                LinuxBuildTarget::SimulatorX86_64,
                &override_env,
            )
            .as_deref(),
            Some("10.0.0.5")
        );
        assert_eq!(
            resolve_default_packager_host_for_target(
                BuildConfiguration::Release,
                BundlerPolicy::Start,
                LinuxBuildTarget::SimulatorX86_64,
                &override_env,
            )
            .as_deref(),
            Some("10.0.0.5")
        );
        assert_eq!(
            resolve_default_packager_host_for_target(
                BuildConfiguration::Release,
                BundlerPolicy::Start,
                LinuxBuildTarget::SimulatorX86_64,
                &env,
            ),
            None
        );
        assert_eq!(
            resolve_default_packager_host_for_target(
                BuildConfiguration::Debug,
                BundlerPolicy::Skip,
                LinuxBuildTarget::SimulatorX86_64,
                &env,
            ),
            None
        );
    }

    #[test]
    fn resolve_build_root_prefers_xdg_cache_per_project_with_fallback() {
        let dir = TempDir::new().unwrap();
        let proj = dir.path().join("mobile");
        fs::create_dir_all(&proj).unwrap();
        let key = project_cache_key(&proj);

        let fallback = resolve_build_root(&proj, &EnvSnapshot::default());
        assert_eq!(fallback, proj.join(".xdev/build"));

        let home_env = EnvSnapshot {
            home: Some(dir.path().join("home")),
            ..EnvSnapshot::default()
        };
        assert_eq!(
            resolve_build_root(&proj, &home_env),
            dir.path()
                .join("home/.cache/xdev/projects")
                .join(&key)
                .join("build")
        );

        let xtb_env = EnvSnapshot {
            xtoolbox_home: Some(dir.path().join("xtb")),
            ..home_env
        };
        assert_eq!(
            resolve_build_root(&proj, &xtb_env),
            dir.path()
                .join("xtb/cache/xdev/projects")
                .join(&key)
                .join("build")
        );

        let xdg_env = EnvSnapshot {
            xdg_cache_home: Some(dir.path().join("xdg")),
            ..xtb_env
        };
        assert_eq!(
            resolve_build_root(&proj, &xdg_env),
            dir.path()
                .join("xdg/xdev/projects")
                .join(&key)
                .join("build")
        );

        let xtb_cache_env = EnvSnapshot {
            xtoolbox_cache_dir: Some(dir.path().join("xtb-cache")),
            ..xdg_env
        };
        assert_eq!(
            resolve_build_root(&proj, &xtb_cache_env),
            dir.path()
                .join("xtb-cache/xdev/projects")
                .join(&key)
                .join("build")
        );

        let cache_override_env = EnvSnapshot {
            xdev_cache_dir: Some(dir.path().join("custom-cache")),
            ..xtb_cache_env
        };
        assert_eq!(
            resolve_build_root(&proj, &cache_override_env),
            dir.path()
                .join("custom-cache/projects")
                .join(&key)
                .join("build")
        );

        let build_override_env = EnvSnapshot {
            xdev_build_dir: Some(proj.join(".xdev/build")),
            ..cache_override_env
        };
        assert_eq!(
            resolve_build_root(&proj, &build_override_env),
            proj.join(".xdev/build")
        );
    }

    #[cfg(unix)]
    #[test]
    fn project_cache_key_disambiguates_same_basename_and_normalizes_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().unwrap();
        let a = dir.path().join("a/mobile");
        let b = dir.path().join("b/mobile");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();

        let key_a = project_cache_key(&a);
        let key_b = project_cache_key(&b);
        assert!(key_a.starts_with("mobile-"));
        assert!(key_b.starts_with("mobile-"));
        assert_ne!(key_a, key_b);

        let link = dir.path().join("alias");
        symlink(&a, &link).unwrap();
        assert_eq!(project_cache_key(&link), key_a);
        assert_eq!(project_cache_key(&a.join(".")), key_a);
    }

    #[cfg(unix)]
    #[test]
    fn lock_build_reports_holder_pid_on_contention_and_writes_new_pid() {
        let dir = TempDir::new().unwrap();
        let root = SafeOutputRoot::open_or_create(dir.path()).unwrap();
        let lock_path = root.path().join("native-build.lock");
        let mut holder = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        holder.try_lock().unwrap();
        holder.write_all(b"424242\n").unwrap();
        holder.flush().unwrap();

        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            drop(holder);
        });

        let mut stderr = Vec::new();
        let acquired = lock_build_with_stderr(&root, &mut stderr).unwrap();
        releaser.join().unwrap();

        let msg = String::from_utf8(stderr).unwrap();
        assert!(
            msg.contains("waiting for build lock") && msg.contains("(held by PID 424242)..."),
            "{msg}"
        );
        drop(acquired);
        let recorded = fs::read_to_string(&lock_path).unwrap();
        assert_eq!(recorded.trim(), std::process::id().to_string());
    }

    #[cfg(unix)]
    #[test]
    fn quiet_build_commands_wait_for_completion_and_propagate_failure() {
        let dir = TempDir::new().unwrap();
        let mut stderr = Vec::new();
        for code in [0, 7] {
            let result = run_checked_cmd_with_progress(
                Path::new("/bin/sh"),
                &["-c", &format!("printf {code} > status; exit {code}")],
                dir.path(),
                &[],
                None,
                Duration::ZERO,
                false,
                &mut stderr,
            );
            assert_eq!(result.is_ok(), code == 0);
            assert_eq!(
                fs::read_to_string(dir.path().join("status")).unwrap(),
                code.to_string()
            );
            assert_eq!(stderr, [] as [u8; 0]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn run_checked_cmd_with_progress_streams_heartbeat_and_completion() {
        let dir = TempDir::new().unwrap();
        let progress = dir.path().join("progress");
        let mut stderr = fs::File::create(&progress).unwrap();
        // Keep the child alive until it sees the first heartbeat. A fixed sleep
        // can end before a busy host schedules the parent for its second poll.
        let wait_for_heartbeat = r#"
            attempts=0
            while [ "$attempts" -lt 100 ]; do
                if { read -r start && read -r beat; } < progress; then exit 0; fi
                attempts=$((attempts + 1))
                sleep 0.05
            done
            exit 1
        "#;
        run_checked_cmd_with_progress(
            Path::new("/bin/sh"),
            &["-c", wait_for_heartbeat],
            dir.path(),
            &[],
            Some("swift build (debug)"),
            Duration::from_millis(25),
            false,
            &mut stderr,
        )
        .unwrap();
        let out = fs::read_to_string(progress).unwrap();
        assert!(out.contains("==> swift build (debug)..."), "{out}");
        assert!(out.contains("[swift build (debug)] still running"), "{out}");
        assert!(out.contains("[swift build (debug)] completed in"), "{out}");
        assert!(!out.contains("\x1b[2K"), "{out}");
    }

    #[cfg(unix)]
    #[test]
    fn run_checked_cmd_with_progress_skips_competing_heartbeat_on_tty() {
        let dir = TempDir::new().unwrap();
        let mut stderr = Vec::new();
        run_checked_cmd_with_progress(
            Path::new("/bin/sh"),
            &["-c", "sleep 0.08"],
            dir.path(),
            &[],
            Some("swift build (debug)"),
            Duration::from_millis(25),
            true,
            &mut stderr,
        )
        .unwrap();
        let out = String::from_utf8(stderr).unwrap();
        assert!(out.contains("==> swift build (debug)...\n"), "{out}");
        assert!(!out.contains("still running"), "{out}");
        assert!(
            out.contains("\r\x1b[2K[swift build (debug)] completed in"),
            "{out}"
        );
    }

    #[test]
    fn format_usb_launch_unavailable_note_includes_initial_url_when_present() {
        assert_eq!(
            format_usb_launch_unavailable_note(&[]),
            "note: installed on device; open the app on your device (automatic USB launch unavailable)"
        );
        assert_eq!(
            format_usb_launch_unavailable_note(&["--initialUrl", "http://192.168.10.210:8081"]),
            "note: installed on device; open the app on your device and connect to http://192.168.10.210:8081 (automatic USB launch unavailable)"
        );
    }

    #[cfg(unix)]
    fn write_mock_simctl_with_script(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("mock-simctl");
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        crate::test_support::make_executable(&path).unwrap();
        path
    }

    #[cfg(unix)]
    fn write_mock_simctl_inventory(dir: &Path) -> PathBuf {
        let json = r#"{"runtimes":[{"identifier":"com.apple.CoreSimulator.SimRuntime.iOS-26-2","name":"iOS 26.2","version":"26.2","isAvailable":true,"supportedArchitectures":["x86_64","arm64"]}],"devices":{"com.apple.CoreSimulator.SimRuntime.iOS-26-2":[{"udid":"SIM-UDID-17E","name":"iPhone 17e","state":"Booted","isAvailable":true}]}}"#;
        write_mock_simctl_with_script(dir, &format!("printf '%s\\n' '{json}'"))
    }

    #[cfg(unix)]
    fn spawn_mock_usbmuxd_list(
        sock_path: &Path,
        udids: &[&str],
        accepts: usize,
    ) -> std::thread::JoinHandle<()> {
        use std::io::Read as _;
        use std::os::unix::net::UnixListener;

        let listener = UnixListener::bind(sock_path).unwrap();
        let udids: Vec<String> = udids.iter().map(|s| (*s).to_owned()).collect();
        std::thread::spawn(move || {
            for _ in 0..accepts {
                let (mut stream, _) = listener.accept().unwrap();
                let mut hdr = [0u8; 16];
                stream.read_exact(&mut hdr).unwrap();
                let total_len =
                    usize::try_from(u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]])).unwrap();
                let mut body = vec![0u8; total_len.saturating_sub(16)];
                stream.read_exact(&mut body).unwrap();

                let mut entries = Vec::new();
                for (idx, udid) in udids.iter().enumerate() {
                    let mut props = plist::Dictionary::new();
                    props.insert("SerialNumber".to_owned(), Value::String(udid.clone()));
                    props.insert("ConnectionType".to_owned(), Value::String("USB".to_owned()));
                    let mut dev = plist::Dictionary::new();
                    dev.insert(
                        "DeviceID".to_owned(),
                        Value::Integer(i64::try_from(idx.saturating_add(1)).unwrap().into()),
                    );
                    dev.insert("Properties".to_owned(), Value::Dictionary(props));
                    entries.push(Value::Dictionary(dev));
                }
                let mut resp = plist::Dictionary::new();
                resp.insert("DeviceList".to_owned(), Value::Array(entries));
                let frame = crate::usbmux::encode_usbmux_plist_packet(1, &resp).unwrap();
                stream.write_all(&frame).unwrap();
                stream.flush().unwrap();
            }
        })
    }

    fn base_target_test_options(dir: &Path) -> RunIosOptions {
        RunIosOptions {
            project_dir: dir.to_path_buf(),
            configuration: BuildConfiguration::Debug,
            device: DeviceSelector::Auto,
            port: 8081,
            scheme: None,
            binary: None,
            output: None,
            build_dir: None,
            dev_client_ipa: None,
            build_cache: BuildCachePolicy::Reuse,
            install: InstallPolicy::Install,
            bundler: BundlerPolicy::Start,
            rebundle: RebundlePolicy::Default,
            simulator: false,
            sim_os: None,
            sim_arch: None,
            skip_preflight: false,
            output_format: OutputFormat::Human,
        }
    }

    #[cfg(unix)]
    #[test]
    fn named_device_unmatched_fails_fast_listing_simulators_and_usb() {
        let dir = TempDir::new().unwrap();
        let simctl = write_mock_simctl_inventory(dir.path());
        let sock = dir.path().join("usbmuxd.sock");
        let server = spawn_mock_usbmuxd_list(&sock, &["00008120-USB-REAL"], 1);
        let env = EnvSnapshot {
            xtoolbox_simctl: Some(simctl),
            usbmuxd_socket_address: Some(format!("UNIX:{}", sock.display())),
            ..EnvSnapshot::default()
        };
        let mut opts = base_target_test_options(dir.path());
        opts.device = DeviceSelector::Named("NonExistent Phone".to_owned());

        let mut stderr = Vec::new();
        let err =
            resolve_linux_build_target_with_stderr(&opts, true, &env, &mut stderr).unwrap_err();
        server.join().unwrap();

        assert_eq!(err.code(), ErrorCode::ProjectNotFound);
        assert!(err.message().contains("NonExistent Phone"), "{err}");
        assert!(err.message().contains("iPhone 17e"), "{err}");
        assert!(err.message().contains("SIM-UDID-17E"), "{err}");
        assert!(err.message().contains("00008120-USB-REAL"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn named_device_fails_fast_when_simctl_unavailable_and_usb_unmatched() {
        let dir = TempDir::new().unwrap();
        let sock = dir.path().join("usbmuxd.sock");
        let server = spawn_mock_usbmuxd_list(&sock, &["00008120-USB-REAL"], 1);
        let env = EnvSnapshot {
            usbmuxd_socket_address: Some(format!("UNIX:{}", sock.display())),
            ..EnvSnapshot::default()
        };
        let mut opts = base_target_test_options(dir.path());
        opts.device = DeviceSelector::Named("Missing Phone".to_owned());

        let mut stderr = Vec::new();
        let err =
            resolve_linux_build_target_with_stderr(&opts, false, &env, &mut stderr).unwrap_err();
        server.join().unwrap();

        assert!(err.message().contains("Missing Phone"), "{err}");
        assert!(err.message().contains("00008120-USB-REAL"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn auto_device_warns_when_simctl_fails_and_prints_selected_target() {
        let dir = TempDir::new().unwrap();
        let failing_simctl =
            write_mock_simctl_with_script(dir.path(), "echo 'boom simctl' >&2; exit 2");
        let sock = dir.path().join("usbmuxd.sock");
        let server = spawn_mock_usbmuxd_list(&sock, &["00008120-USB-FALLBACK"], 2);
        let env_broken = EnvSnapshot {
            xtoolbox_simctl: Some(failing_simctl),
            usbmuxd_socket_address: Some(format!("UNIX:{}", sock.display())),
            ..EnvSnapshot::default()
        };
        let opts = base_target_test_options(dir.path());
        let mut stderr_fallback = Vec::new();
        let (usb_target, usb_sim) =
            resolve_linux_build_target_with_stderr(&opts, true, &env_broken, &mut stderr_fallback)
                .unwrap();
        assert_eq!(usb_target, LinuxBuildTarget::DeviceArm64);
        assert!(usb_sim.is_none());
        let fallback_msg = String::from_utf8(stderr_fallback).unwrap();
        assert!(fallback_msg.contains("warning:"), "{fallback_msg}");
        assert!(fallback_msg.contains("simctl"), "{fallback_msg}");
        assert!(
            fallback_msg.contains("Using USB device 00008120-USB-FALLBACK"),
            "{fallback_msg}"
        );

        let mut usb_named_opts = opts.clone();
        usb_named_opts.device = DeviceSelector::Named("00008120-usb-fallback".to_owned());
        usb_named_opts.output_format = OutputFormat::Json;
        let mut json_stderr = Vec::new();
        let (json_usb_target, _) = resolve_linux_build_target_with_stderr(
            &usb_named_opts,
            true,
            &env_broken,
            &mut json_stderr,
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(json_usb_target, LinuxBuildTarget::DeviceArm64);
        assert_eq!(json_stderr, [] as [u8; 0]);

        let good_simctl = write_mock_simctl_inventory(dir.path());
        let env_sim = EnvSnapshot {
            xtoolbox_simctl: Some(good_simctl),
            ..EnvSnapshot::default()
        };
        let mut sim_stderr = Vec::new();
        let (sim_target, sim_install) =
            resolve_linux_build_target_with_stderr(&opts, true, &env_sim, &mut sim_stderr).unwrap();
        assert_eq!(
            sim_target,
            if cfg!(target_arch = "x86_64") {
                LinuxBuildTarget::SimulatorX86_64
            } else {
                LinuxBuildTarget::SimulatorArm64
            }
        );
        assert!(sim_install.is_some());
        let sim_msg = String::from_utf8(sim_stderr).unwrap();
        assert!(
            sim_msg.contains("Using simulator \"iPhone 17e\" (SIM-UDID-17E)"),
            "{sim_msg}"
        );
    }

    #[test]
    fn build_phase_timings_formats_compact_durations_cleanly() {
        assert_eq!(format_duration_compact(Duration::from_millis(0)), "0ms");
        assert_eq!(format_duration_compact(Duration::from_millis(42)), "42ms");
        assert_eq!(format_duration_compact(Duration::from_millis(1250)), "1.2s");
        assert_eq!(format_duration_compact(Duration::from_secs(75)), "1m 15s");

        let timings = BuildPhaseTimings {
            started: Instant::now(),
            codegen: Duration::from_millis(250),
            artifacts: Duration::from_millis(1500),
            swift: Duration::from_secs(65),
            package: Duration::from_millis(90),
        };
        let line = timings.format_summary_line();
        assert!(
            line.starts_with(
                "Timing: codegen 250ms | artifacts 1.5s | swift 1m 5s | package 90ms | total "
            ),
            "{line}"
        );
    }
}
