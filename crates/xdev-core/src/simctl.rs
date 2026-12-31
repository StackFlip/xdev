//! Pure Apple `simctl` CLI contract, inventory schema, device/triple resolver, and `XCTest` parser.
//!
//! Operates strictly against Apple's `simctl` command-line contract (`xtoolbox simctl` on Linux,
//! `xcrun simctl` on macOS) with zero coupling to simulator implementation internals (ADR-001).

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::error::{ErrorCode, XdevError};
use crate::model::{DeviceSelector, OutputFormat};

/// Maximum `simctl list --json` payload size accepted in memory (`16 MiB`).
pub const SIMCTL_JSON_BYTES_MAX: usize = 16 * 1024 * 1024;

/// Maximum individual `XCTest` case records retained when parsing runner output.
pub const XCTEST_CASES_MAX: usize = 16_384;

/// Default log stream capture timeout in seconds when `--timeout` is omitted.
pub const DEFAULT_LOG_STREAM_TIMEOUT_SECS: u64 = 5;

/// Maximum log stream capture timeout in seconds accepted by `xdev sim logs`.
pub const LOG_STREAM_TIMEOUT_SECS_MAX: u64 = 300;

/// Supported Apple simulator operating system families.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum SimOsPlatform {
    /// Apple `iOS` (iPhone) simulator.
    #[serde(rename = "ios")]
    Ios,
    /// Apple `iPadOS` (iPad) simulator.
    #[serde(rename = "ipados")]
    IpadOs,
    /// Apple `tvOS` (Apple TV) simulator.
    #[serde(rename = "tvos")]
    TvOs,
    /// Apple `watchOS` (Apple Watch) simulator.
    #[serde(rename = "watchos")]
    WatchOs,
    /// Apple `visionOS` (Apple Vision Pro / `xrOS`) simulator.
    #[serde(rename = "visionos")]
    VisionOs,
}

impl SimOsPlatform {
    /// Parses a simulator OS selector string (case-insensitive).
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] when `raw` does not match a known Apple simulator OS.
    pub fn parse(raw: &str) -> Result<Self, XdevError> {
        let normalized = raw.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "ios" | "iphoneos" | "iphonesimulator" => Ok(Self::Ios),
            "ipados" | "ipad_os" | "ipad" => Ok(Self::IpadOs),
            "tvos" | "tv_os" | "appletvos" | "appletvsimulator" => Ok(Self::TvOs),
            "watchos" | "watch_os" | "watchsimulator" => Ok(Self::WatchOs),
            "visionos" | "vision_os" | "xros" | "xrsimulator" => Ok(Self::VisionOs),
            _ => Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "unsupported simulator OS `{raw}` (expected one of: ios, ipados, tvos, watchos, visionos)"
                ),
            )),
        }
    }

    /// Returns the canonical lowercase CLI and JSON identifier (`"ios"`, `"ipados"`, etc.).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ios => "ios",
            Self::IpadOs => "ipados",
            Self::TvOs => "tvos",
            Self::WatchOs => "watchos",
            Self::VisionOs => "visionos",
        }
    }

    /// Returns the canonical Apple display name (`"iOS"`, `"iPadOS"`, `"tvOS"`, `"watchOS"`, `"visionOS"`).
    #[must_use]
    pub const fn canonical_apple_name(self) -> &'static str {
        match self {
            Self::Ios => "iOS",
            Self::IpadOs => "iPadOS",
            Self::TvOs => "tvOS",
            Self::WatchOs => "watchOS",
            Self::VisionOs => "visionOS",
        }
    }
}

impl fmt::Display for SimOsPlatform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Supported Apple simulator CPU slice architectures.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum SimArch {
    /// 64-bit Intel x86 simulator slice (`x86_64`).
    #[serde(rename = "x86_64")]
    X86_64,
    /// 64-bit Apple Silicon simulator slice (`arm64`).
    #[serde(rename = "arm64")]
    Arm64,
    /// Universal multi-architecture fat simulator slice (`arm64` + `x86_64`).
    #[serde(rename = "universal")]
    Universal,
}

impl SimArch {
    /// Parses a simulator CPU architecture string (case-insensitive).
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] when `raw` does not match `x86_64`, `arm64`, or `universal`.
    pub fn parse(raw: &str) -> Result<Self, XdevError> {
        let normalized = raw.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "x86_64" | "x64" | "amd64" => Ok(Self::X86_64),
            "arm64" | "aarch64" => Ok(Self::Arm64),
            "universal" | "fat" => Ok(Self::Universal),
            _ => Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "unsupported simulator architecture `{raw}` (expected x86_64, arm64, or universal)"
                ),
            )),
        }
    }

    /// Returns the canonical CLI and JSON architecture name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Arm64 => "arm64",
            Self::Universal => "universal",
        }
    }
}

impl fmt::Display for SimArch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Resolves the LLVM / Swift target triple for a concrete `(SimOsPlatform, SimArch)` pair.
///
/// # Errors
///
/// Returns [`XdevError`] when `arch` is [`SimArch::Universal`], which expands to multiple triples.
pub fn resolve_simulator_target_triple(
    os: SimOsPlatform,
    arch: SimArch,
) -> Result<&'static str, XdevError> {
    match (os, arch) {
        (SimOsPlatform::Ios | SimOsPlatform::IpadOs, SimArch::Arm64) => {
            Ok("arm64-apple-ios-simulator")
        }
        (SimOsPlatform::Ios | SimOsPlatform::IpadOs, SimArch::X86_64) => {
            Ok("x86_64-apple-ios-simulator")
        }
        (SimOsPlatform::TvOs, SimArch::Arm64) => Ok("arm64-apple-tvos-simulator"),
        (SimOsPlatform::TvOs, SimArch::X86_64) => Ok("x86_64-apple-tvos-simulator"),
        (SimOsPlatform::WatchOs, SimArch::Arm64) => Ok("arm64-apple-watchos-simulator"),
        (SimOsPlatform::WatchOs, SimArch::X86_64) => Ok("x86_64-apple-watchos-simulator"),
        (SimOsPlatform::VisionOs, SimArch::Arm64) => Ok("arm64-apple-xros-simulator"),
        (SimOsPlatform::VisionOs, SimArch::X86_64) => Ok("x86_64-apple-xros-simulator"),
        (_, SimArch::Universal) => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!(
                "`universal` expands to multiple target triples for {}; select `arm64` or `x86_64`",
                os.canonical_apple_name()
            ),
        )),
    }
}

/// Returns all LLVM / Swift target triples covered by `(os, arch)`.
#[must_use]
pub fn resolve_simulator_target_triples(os: SimOsPlatform, arch: SimArch) -> Vec<&'static str> {
    match arch {
        SimArch::Arm64 | SimArch::X86_64 => {
            resolve_simulator_target_triple(os, arch).map_or_else(|_| Vec::new(), |t| vec![t])
        }
        SimArch::Universal => {
            let mut out = Vec::with_capacity(2);
            if let Ok(arm) = resolve_simulator_target_triple(os, SimArch::Arm64) {
                out.push(arm);
            }
            if let Ok(x86) = resolve_simulator_target_triple(os, SimArch::X86_64) {
                out.push(x86);
            }
            out
        }
    }
}

/// Section filter accepted by `simctl list`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SimListFilter {
    /// List all inventory sections.
    #[default]
    All,
    /// List simulator device instances (`devices`).
    Devices,
    /// List simulator device hardware profiles (`devicetypes`).
    DeviceTypes,
    /// List simulator OS runtimes (`runtimes`).
    Runtimes,
    /// List paired Watch + iPhone device pairs (`pairs`).
    Pairs,
}

impl SimListFilter {
    /// Returns the Apple `simctl list` filter token, or `None` for unfiltered `All`.
    #[must_use]
    pub const fn as_arg(self) -> Option<&'static str> {
        match self {
            Self::All => None,
            Self::Devices => Some("devices"),
            Self::DeviceTypes => Some("devicetypes"),
            Self::Runtimes => Some("runtimes"),
            Self::Pairs => Some("pairs"),
        }
    }
}

/// Container type argument accepted by `simctl get_app_container`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SimAppContainerKind {
    /// Application `.app` bundle directory.
    #[default]
    App,
    /// Sandbox `data` container directory.
    Data,
    /// App group containers (`groups`).
    Groups,
}

impl SimAppContainerKind {
    /// Returns the canonical `simctl get_app_container` argument string.
    #[must_use]
    pub const fn as_arg(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Data => "data",
            Self::Groups => "groups",
        }
    }
}

/// Driver flavor for planning host-specific `simctl` command-line invocations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SimctlDriverFlavor {
    /// Standalone `simctl` binary (for example `XTOOLBOX_SIMCTL` or direct `simctl`).
    Direct,
    /// Linux `xtoolbox simctl ...` wrapper.
    Xtoolbox,
    /// macOS `/usr/bin/xcrun simctl ...` wrapper.
    Xcrun,
}

/// One simulator device record matching Apple `simctl list --json` and `xsim-simctl` schemas.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SimDeviceEntry {
    /// Unique simulator device UUID (`UDID`).
    pub udid: String,
    /// Human-readable simulator name (for example `"iPhone 17e"`).
    pub name: String,
    /// Current runtime state (`"Booted"`, `"Shutdown"`, `"Standby"`, etc.).
    pub state: String,
    /// Whether the device's backing runtime and device type are available.
    #[serde(default)]
    pub is_available: bool,
    /// Optional unavailability diagnostic reported by `CoreSimulator`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub availability_error: Option<String>,
    /// Optional `CoreSimulator` device type identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_type_identifier: Option<String>,
    /// Optional host data container root path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_path: Option<String>,
    /// Optional data container byte size emitted by Apple `simctl`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_path_size: Option<u64>,
    /// Optional host simulator log directory path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
    /// Optional last boot timestamp string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_booted_at: Option<String>,
}

/// Device type summary nested under [`SimRuntimeEntry::supported_device_types`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SimSupportedDeviceTypeEntry {
    /// Bundle path for the device type profile.
    #[serde(default)]
    pub bundle_path: String,
    /// Canonical `CoreSimulator` device type identifier.
    pub identifier: String,
    /// Human-readable device model name.
    pub name: String,
    /// Apple product family (`"iPhone"`, `"iPad"`, `"Apple TV"`, `"Apple Watch"`, `"Apple Vision"`).
    #[serde(default)]
    pub product_family: String,
}

/// One simulator OS runtime entry matching Apple `simctl list runtimes --json`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SimRuntimeEntry {
    /// Bundle or prepared runtime path.
    #[serde(default)]
    pub bundle_path: String,
    /// Apple OS build version string (for example `"23F77"`).
    #[serde(default)]
    pub buildversion: String,
    /// Canonical `CoreSimulator` runtime identifier.
    pub identifier: String,
    /// Whether this runtime is available on the host.
    #[serde(default)]
    pub is_available: bool,
    /// Human-readable runtime name (for example `"iOS 26.5"`).
    pub name: String,
    /// Platform name (`"iOS"`, `"tvOS"`, `"watchOS"`, `"xrOS"`, `"visionOS"`).
    #[serde(default)]
    pub platform: String,
    /// CPU architectures supported by this runtime (for example `["arm64", "x86_64"]` or `["arm64"]`).
    #[serde(default)]
    pub supported_architectures: Vec<String>,
    /// Supported device types for this runtime.
    #[serde(default)]
    pub supported_device_types: Vec<SimSupportedDeviceTypeEntry>,
    /// Semantic OS version string (for example `"26.5"` or `"27.0"`).
    #[serde(default)]
    pub version: String,
}

/// One hardware profile entry matching Apple `simctl list devicetypes --json`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SimDeviceTypeEntry {
    /// Bundle path for the device type.
    #[serde(default)]
    pub bundle_path: String,
    /// Canonical `CoreSimulator` device type identifier.
    pub identifier: String,
    /// Human-readable device model name.
    pub name: String,
    /// Apple product family (`"iPhone"`, `"iPad"`, etc.).
    #[serde(default)]
    pub product_family: String,
    /// Optional minimum supported OS version integer encoded by Apple `CoreSimulator`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_runtime_version: Option<u64>,
    /// Optional maximum supported OS version integer encoded by Apple `CoreSimulator`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_runtime_version: Option<u64>,
}

/// Endpoint summary inside a [`SimPairEntry`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SimPairDeviceRef {
    /// Simulator device display name.
    pub name: String,
    /// Simulator device `UDID`.
    pub udid: String,
    /// Current state (`"Booted"`, `"Shutdown"`, etc.).
    #[serde(default)]
    pub state: String,
}

/// One paired Apple Watch + iPhone entry matching Apple `simctl list pairs --json`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SimPairEntry {
    /// Paired `watchOS` simulator reference.
    pub watch: SimPairDeviceRef,
    /// Paired `iOS` companion simulator reference.
    pub phone: SimPairDeviceRef,
    /// Human-readable pair status string (for example `"(active, disconnected)"`).
    #[serde(default)]
    pub state: String,
}

/// Complete typed inventory parsed from `simctl list --json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SimFullInventory {
    /// Available simulator device hardware profiles.
    #[serde(default)]
    pub devicetypes: Vec<SimDeviceTypeEntry>,
    /// Available simulator OS runtimes.
    #[serde(default)]
    pub runtimes: Vec<SimRuntimeEntry>,
    /// Simulator devices grouped deterministically by runtime identifier.
    #[serde(default)]
    pub devices: BTreeMap<String, Vec<SimDeviceEntry>>,
    /// Paired Watch + iPhone device pairs keyed deterministically by pair `UDID`.
    #[serde(default)]
    pub pairs: BTreeMap<String, SimPairEntry>,
}

/// Parses bounded `simctl list --json` output into [`SimFullInventory`].
///
/// # Errors
///
/// Returns [`XdevError`] when `bytes` exceeds [`SIMCTL_JSON_BYTES_MAX`] or fails JSON schema
/// validation.
pub fn parse_simctl_inventory_json(bytes: &[u8]) -> Result<SimFullInventory, XdevError> {
    if bytes.len() > SIMCTL_JSON_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!(
                "simctl list --json output exceeds {SIMCTL_JSON_BYTES_MAX} bytes ({} bytes)",
                bytes.len()
            ),
        ));
    }

    let raw: serde_json::Value = serde_json::from_slice(bytes).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid JSON from `simctl list --json`: {err}"),
        )
    })?;
    let Some(obj) = raw.as_object() else {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "expected top-level JSON object from `simctl list --json`",
        ));
    };
    let has_known_key = ["devices", "runtimes", "devicetypes", "pairs"]
        .iter()
        .any(|key| obj.contains_key(*key));
    if !has_known_key {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "JSON from `simctl list --json` is missing expected keys (devices/runtimes/devicetypes/pairs)",
        ));
    }

    serde_json::from_value(raw).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("failed decoding `simctl list --json` inventory: {err}"),
        )
    })
}

impl SimFullInventory {
    /// Filter in place, looking up each runtime once for the whole group of devices.
    pub fn filter_devices(
        &mut self,
        available_only: bool,
        os: Option<SimOsPlatform>,
        arch: Option<SimArch>,
    ) {
        let mut groups = std::mem::take(&mut self.devices);
        groups.retain(|id, devices| {
            let rt = self.runtimes.iter().find(|rt| rt.identifier == *id);
            let version = rt.map_or_else(|| fallback_runtime_version(id), |rt| rt.version.clone());
            devices.retain(|device| {
                if !device.is_available && (available_only || os.is_some() || arch.is_some()) {
                    return false;
                }
                if os.is_none() && arch.is_none() {
                    return true;
                }
                let family = infer_device_os(self, rt, id, device);
                os.is_none_or(|target| target == family)
                    && arch.is_none_or(|target| {
                        runtime_supports_arch(&infer_supported_arches(rt, family, &version), target)
                    })
            });
            !devices.is_empty()
        });
        self.devices = groups;
    }
}

/// Resolve a profile and its newest compatible runtime, honoring an explicit selection.
///
/// # Errors
///
/// Returns an error for unknown or ambiguous device types and unavailable or incompatible runtimes.
pub fn resolve_creation<'a>(
    inventory: &'a SimFullInventory,
    device_type: &str,
    runtime: Option<&str>,
) -> Result<(&'a SimDeviceTypeEntry, &'a SimRuntimeEntry), XdevError> {
    let mut profiles = inventory.devicetypes.iter().filter(|dt| {
        dt.identifier.eq_ignore_ascii_case(device_type) || dt.name.eq_ignore_ascii_case(device_type)
    });
    let profile = profiles.next().ok_or_else(|| {
        XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("unknown simulator device type `{device_type}`"),
        )
        .with_hint("xdev sim list devicetypes")
    })?;
    if profiles.next().is_some() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "ambiguous simulator device type",
        )
        .with_hint("pass an identifier from `xdev sim list devicetypes`"));
    }
    let mut compatible = inventory.runtimes.iter().filter(|rt| {
        rt.is_available
            && runtime.is_none_or(|value| {
                rt.identifier.eq_ignore_ascii_case(value)
                    || rt.name.eq_ignore_ascii_case(value)
                    || rt.version == value
            })
            && supports_profile(rt, profile)
    });
    let selected = if runtime.is_some() {
        let first = compatible.next();
        if compatible.next().is_some() {
            return Err(
                XdevError::new(ErrorCode::InvalidArgument, "ambiguous simulator runtime")
                    .with_hint("pass an identifier from `xdev sim list runtimes`"),
            );
        }
        first
    } else {
        compatible.max_by_key(|rt| (parse_version_tuple(&rt.version), &rt.identifier))
    }
    .ok_or_else(|| {
        let requested = runtime.map_or_else(String::new, |value| format!(" matching `{value}`"));
        XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("no available runtime{requested} compatible with `{device_type}`"),
        )
        .with_hint("xdev sim list runtimes --available")
    })?;
    Ok((profile, selected))
}

fn supports_profile(rt: &SimRuntimeEntry, profile: &SimDeviceTypeEntry) -> bool {
    if !rt.supported_device_types.is_empty() {
        return rt
            .supported_device_types
            .iter()
            .any(|dt| dt.identifier == profile.identifier);
    }
    // Older inventories omit supportedDeviceTypes. Use family and encoded OS bounds instead.
    let family = if profile.product_family.is_empty() {
        &profile.name
    } else {
        &profile.product_family
    };
    let platform = if rt.platform.is_empty() {
        rt.name.split_whitespace().next().unwrap_or_default()
    } else {
        &rt.platform
    };
    let matches = match SimOsPlatform::parse(platform) {
        Ok(SimOsPlatform::Ios) => {
            family.starts_with("iPhone") || family.starts_with("iPad") || family.starts_with("iPod")
        }
        Ok(SimOsPlatform::IpadOs) => family.starts_with("iPad"),
        Ok(SimOsPlatform::TvOs) => family.starts_with("Apple TV"),
        Ok(SimOsPlatform::WatchOs) => family.starts_with("Apple Watch"),
        Ok(SimOsPlatform::VisionOs) => family.starts_with("Apple Vision"),
        Err(_) => false,
    };
    let (major, minor, patch) = parse_version_tuple(&rt.version);
    let encoded = (u64::from(major) << 16) | (u64::from(minor) << 8) | u64::from(patch);
    matches
        && profile.min_runtime_version.is_none_or(|min| encoded >= min)
        && profile.max_runtime_version.is_none_or(|max| encoded <= max)
}

/// Resolve a single destructive target without ranking devices that share a name.
///
/// # Errors
///
/// Rejects ambiguous selectors and invalid inventory entries that could target multiple devices.
pub fn resolve_destructive_target<'a>(
    inventory: &'a SimFullInventory,
    selector: &str,
) -> Result<&'a SimDeviceEntry, XdevError> {
    let devices = inventory.devices.values().flatten();
    let mut matches = devices.clone().filter(|device| {
        if selector.eq_ignore_ascii_case("booted") {
            device.state.eq_ignore_ascii_case("Booted")
        } else {
            device.name == selector
        }
    });
    let device = if let Some(exact) = devices
        .clone()
        .find(|dev| dev.udid.eq_ignore_ascii_case(selector))
    {
        exact
    } else {
        let first = matches.next().ok_or_else(|| {
            XdevError::new(
                ErrorCode::ProjectNotFound,
                format!("simulator device not found: `{selector}`"),
            )
        })?;
        if matches.next().is_some() {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!("multiple simulators match `{selector}`"),
            )
            .with_hint("pass a UDID from `xdev sim list devices`"));
        }
        first
    };
    if device.udid.is_empty()
        || device.udid.starts_with('-')
        || ["all", "unavailable", "booted"]
            .iter()
            .any(|key| device.udid.eq_ignore_ascii_case(key))
    {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "invalid simulator UDID",
        ));
    }
    Ok(device)
}

/// Concrete simulator device resolved from [`SimFullInventory`] with OS and architecture metadata.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ResolvedSimDevice {
    /// Matched device entry.
    pub device: SimDeviceEntry,
    /// Owning `CoreSimulator` runtime identifier.
    pub runtime_identifier: String,
    /// Owning runtime human name.
    pub runtime_name: String,
    /// Owning runtime version string.
    pub runtime_version: String,
    /// Classified Apple simulator OS platform.
    pub os: SimOsPlatform,
    /// Concrete CPU architectures supported by the runtime.
    pub supported_architectures: Vec<SimArch>,
    /// Selected simulator architecture for builds/tests.
    pub effective_arch: SimArch,
    /// Resolved LLVM/Swift simulator target triple.
    pub target_triple: String,
}

#[derive(Debug, Clone)]
struct CandidateDevice<'a> {
    device: &'a SimDeviceEntry,
    runtime_identifier: &'a str,
    runtime_name: String,
    runtime_version: String,
    os: SimOsPlatform,
    supported_architectures: Vec<SimArch>,
}

/// Resolves a target simulator device from `inventory` according to `selector`, `os_filter`, and
/// `arch_filter`.
///
/// Validates runtime architecture support and rejects `x86_64` on `arm64`-only runtimes (such as
/// `iOS` 27+ or `visionOS`) with an actionable diagnostic.
///
/// # Errors
///
/// Returns [`XdevError`] when `--device generic` is supplied, no matching device exists, a matched
/// device is unavailable, or the selected runtime does not support `arch_filter`.
pub fn resolve_sim_device(
    inventory: &SimFullInventory,
    selector: &DeviceSelector,
    os_filter: Option<SimOsPlatform>,
    arch_filter: Option<SimArch>,
) -> Result<ResolvedSimDevice, XdevError> {
    if matches!(selector, DeviceSelector::GenericBuildOnly) {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "cannot resolve a concrete simulator for `--device generic`",
        )
        .with_hint("pass a simulator name, UDID, `booted`, or omit `-d` to auto-select"));
    }

    let candidates = collect_candidates(inventory);
    match selector {
        DeviceSelector::GenericBuildOnly => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "cannot resolve a concrete simulator for `--device generic`",
        )),
        DeviceSelector::Auto | DeviceSelector::Ask => {
            resolve_auto_candidate(&candidates, os_filter, arch_filter)
        }
        DeviceSelector::Named(raw) if raw.eq_ignore_ascii_case("booted") => {
            resolve_booted_candidate(&candidates, os_filter, arch_filter)
        }
        DeviceSelector::Named(raw) => {
            resolve_named_candidate(&candidates, raw, os_filter, arch_filter)
        }
    }
}

fn collect_candidates(inventory: &SimFullInventory) -> Vec<CandidateDevice<'_>> {
    let mut out = Vec::new();
    for (runtime_id, entries) in &inventory.devices {
        let rt = inventory
            .runtimes
            .iter()
            .find(|item| item.identifier == *runtime_id);
        let runtime_name = rt.map_or_else(
            || fallback_runtime_name(runtime_id),
            |item| item.name.clone(),
        );
        let runtime_version = rt.map_or_else(
            || fallback_runtime_version(runtime_id),
            |item| item.version.clone(),
        );

        for device in entries {
            let os = infer_device_os(inventory, rt, runtime_id, device);
            let supported_architectures = infer_supported_arches(rt, os, &runtime_version);
            out.push(CandidateDevice {
                device,
                runtime_identifier: runtime_id.as_str(),
                runtime_name: runtime_name.clone(),
                runtime_version: runtime_version.clone(),
                os,
                supported_architectures,
            });
        }
    }
    out
}

fn resolve_auto_candidate(
    candidates: &[CandidateDevice<'_>],
    os_filter: Option<SimOsPlatform>,
    arch_filter: Option<SimArch>,
) -> Result<ResolvedSimDevice, XdevError> {
    let available: Vec<&CandidateDevice<'_>> = candidates
        .iter()
        .filter(|cand| cand.device.is_available)
        .filter(|cand| os_filter.is_none_or(|os| cand.os == os))
        .collect();

    if available.is_empty() {
        return Err(match os_filter {
            Some(os) => XdevError::new(
                ErrorCode::ProjectNotFound,
                format!(
                    "no available {} simulator devices found",
                    os.canonical_apple_name()
                ),
            )
            .with_hint("run `xdev sim list` to inspect available runtimes and devices"),
            None => XdevError::new(
                ErrorCode::ProjectNotFound,
                "no available simulator devices found",
            )
            .with_hint("create or prepare a simulator runtime before targeting a simulator"),
        });
    }

    pick_best_candidate(&available, arch_filter, "auto-selection")
}

fn resolve_booted_candidate(
    candidates: &[CandidateDevice<'_>],
    os_filter: Option<SimOsPlatform>,
    arch_filter: Option<SimArch>,
) -> Result<ResolvedSimDevice, XdevError> {
    let booted: Vec<&CandidateDevice<'_>> = candidates
        .iter()
        .filter(|cand| cand.device.is_available)
        .filter(|cand| cand.device.state.eq_ignore_ascii_case("Booted"))
        .filter(|cand| os_filter.is_none_or(|os| cand.os == os))
        .collect();

    if booted.is_empty() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            "no booted simulator device found (simctl exit 148: No devices are booted)",
        )
        .with_hint(
            "boot a simulator first with `xdev sim boot <device>` or pass `-d <name|udid>`",
        ));
    }

    pick_best_candidate(&booted, arch_filter, "booted simulator")
}

fn resolve_named_candidate(
    candidates: &[CandidateDevice<'_>],
    selector: &str,
    os_filter: Option<SimOsPlatform>,
    arch_filter: Option<SimArch>,
) -> Result<ResolvedSimDevice, XdevError> {
    if let Some(exact) = candidates
        .iter()
        .find(|cand| cand.device.udid.eq_ignore_ascii_case(selector))
    {
        if !exact.device.is_available {
            return Err(unavailable_device_error(exact));
        }
        if let Some(os) = os_filter
            && exact.os != os
        {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "simulator `{}` ({}) is {}, not requested `--os {}`",
                    exact.device.name,
                    exact.device.udid,
                    exact.os.canonical_apple_name(),
                    os.as_str()
                ),
            ));
        }
        return finalize_candidate(exact, arch_filter);
    }

    let name_matches: Vec<&CandidateDevice<'_>> = candidates
        .iter()
        .filter(|cand| cand.device.name == selector)
        .collect();
    if name_matches.is_empty() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("simulator device not found: `{selector}`"),
        )
        .with_hint("run `xdev sim list` to inspect available simulator devices"));
    }

    let available: Vec<&CandidateDevice<'_>> = name_matches
        .iter()
        .copied()
        .filter(|cand| cand.device.is_available)
        .collect();
    if available.is_empty()
        && let Some(first) = name_matches.first()
    {
        return Err(unavailable_device_error(first));
    }

    let os_matched: Vec<&CandidateDevice<'_>> = available
        .iter()
        .copied()
        .filter(|cand| os_filter.is_none_or(|os| cand.os == os))
        .collect();
    if os_matched.is_empty() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!(
                "simulator `{selector}` is not available for OS `{}`",
                os_filter.map_or("unknown", SimOsPlatform::as_str)
            ),
        ));
    }

    pick_best_candidate(&os_matched, arch_filter, selector)
}

fn unavailable_device_error(cand: &CandidateDevice<'_>) -> XdevError {
    let reason = cand
        .device
        .availability_error
        .as_deref()
        .unwrap_or("runtime unavailable");
    XdevError::new(
        ErrorCode::ProjectNotFound,
        format!(
            "simulator `{}` ({}) is unavailable: {reason}",
            cand.device.name, cand.device.udid
        ),
    )
}

fn pick_best_candidate(
    pool: &[&CandidateDevice<'_>],
    arch_filter: Option<SimArch>,
    label: &str,
) -> Result<ResolvedSimDevice, XdevError> {
    let best = pool
        .iter()
        .copied()
        .filter(|cand| {
            arch_filter
                .is_none_or(|arch| runtime_supports_arch(&cand.supported_architectures, arch))
        })
        .min_by(|a, b| compare_candidates(a, b));
    let Some(best) = best else {
        if let Some(first) = pool.first()
            && let Some(req_arch) = arch_filter
        {
            return Err(arch_mismatch_error(first, req_arch));
        }
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("no compatible simulator found for `{label}`"),
        ));
    };
    finalize_candidate(best, arch_filter)
}

fn compare_candidates(a: &CandidateDevice<'_>, b: &CandidateDevice<'_>) -> std::cmp::Ordering {
    let state_rank = |state: &str| -> u8 {
        if state.eq_ignore_ascii_case("Booted") {
            0
        } else if state.eq_ignore_ascii_case("Standby") {
            1
        } else {
            2
        }
    };
    let os_rank = |os: SimOsPlatform| -> u8 {
        match os {
            SimOsPlatform::Ios => 0,
            SimOsPlatform::IpadOs => 1,
            SimOsPlatform::TvOs => 2,
            SimOsPlatform::WatchOs => 3,
            SimOsPlatform::VisionOs => 4,
        }
    };

    state_rank(&a.device.state)
        .cmp(&state_rank(&b.device.state))
        .then_with(|| os_rank(a.os).cmp(&os_rank(b.os)))
        .then_with(|| {
            parse_version_tuple(&b.runtime_version).cmp(&parse_version_tuple(&a.runtime_version))
        })
        .then_with(|| a.device.name.cmp(&b.device.name))
        .then_with(|| a.device.udid.cmp(&b.device.udid))
}

fn finalize_candidate(
    cand: &CandidateDevice<'_>,
    arch_filter: Option<SimArch>,
) -> Result<ResolvedSimDevice, XdevError> {
    let effective_arch = match arch_filter {
        Some(requested) => {
            if !runtime_supports_arch(&cand.supported_architectures, requested) {
                return Err(arch_mismatch_error(cand, requested));
            }
            requested
        }
        None => {
            if cand.supported_architectures.contains(&SimArch::Arm64) {
                SimArch::Arm64
            } else {
                cand.supported_architectures
                    .first()
                    .copied()
                    .unwrap_or(SimArch::Arm64)
            }
        }
    };

    let triple = match effective_arch {
        SimArch::Universal => resolve_simulator_target_triple(cand.os, SimArch::Arm64)?,
        specific => resolve_simulator_target_triple(cand.os, specific)?,
    };

    Ok(ResolvedSimDevice {
        device: cand.device.clone(),
        runtime_identifier: cand.runtime_identifier.to_owned(),
        runtime_name: cand.runtime_name.clone(),
        runtime_version: cand.runtime_version.clone(),
        os: cand.os,
        supported_architectures: cand.supported_architectures.clone(),
        effective_arch,
        target_triple: triple.to_owned(),
    })
}

fn runtime_supports_arch(supported: &[SimArch], requested: SimArch) -> bool {
    match requested {
        SimArch::Universal => {
            supported.contains(&SimArch::Arm64) && supported.contains(&SimArch::X86_64)
        }
        specific => supported.contains(&specific),
    }
}

fn arch_mismatch_error(cand: &CandidateDevice<'_>, requested: SimArch) -> XdevError {
    let supported_list: Vec<&str> = cand
        .supported_architectures
        .iter()
        .map(|a| a.as_str())
        .collect();
    XdevError::new(
        ErrorCode::InvalidArgument,
        format!(
            "simulator runtime `{}` ({}) does not support architecture `{}`; supported architectures: [{}]",
            cand.runtime_name,
            cand.runtime_identifier,
            requested.as_str(),
            supported_list.join(", ")
        ),
    )
    .with_hint(
        "pass `--arch arm64` for arm64-only runtimes (such as iOS 27+ or visionOS), or target an x86_64-capable iOS 26.x runtime",
    )
}

fn infer_device_os(
    inventory: &SimFullInventory,
    rt: Option<&SimRuntimeEntry>,
    runtime_id: &str,
    device: &SimDeviceEntry,
) -> SimOsPlatform {
    let platform_hint = rt.map_or("", |entry| entry.platform.as_str());
    if platform_hint.eq_ignore_ascii_case("tvOS") || runtime_id.contains(".tvOS-") {
        return SimOsPlatform::TvOs;
    }
    if platform_hint.eq_ignore_ascii_case("watchOS") || runtime_id.contains(".watchOS-") {
        return SimOsPlatform::WatchOs;
    }
    if platform_hint.eq_ignore_ascii_case("xrOS")
        || platform_hint.eq_ignore_ascii_case("visionOS")
        || runtime_id.contains(".xrOS-")
        || runtime_id.contains(".visionOS-")
    {
        return SimOsPlatform::VisionOs;
    }
    if platform_hint.eq_ignore_ascii_case("iPadOS") || runtime_id.contains(".iPadOS-") {
        return SimOsPlatform::IpadOs;
    }
    if is_ipad_device(inventory, rt, device) {
        return SimOsPlatform::IpadOs;
    }
    SimOsPlatform::Ios
}

fn is_ipad_device(
    inventory: &SimFullInventory,
    rt: Option<&SimRuntimeEntry>,
    device: &SimDeviceEntry,
) -> bool {
    if let Some(dt_id) = &device.device_type_identifier {
        if let Some(dt) = inventory
            .devicetypes
            .iter()
            .find(|item| item.identifier == *dt_id)
            && !dt.product_family.is_empty()
        {
            return dt.product_family.eq_ignore_ascii_case("iPad");
        }
        if let Some(rt_entry) = rt
            && let Some(dt) = rt_entry
                .supported_device_types
                .iter()
                .find(|item| item.identifier == *dt_id)
            && !dt.product_family.is_empty()
        {
            return dt.product_family.eq_ignore_ascii_case("iPad");
        }
        if dt_id.contains(".iPhone-") {
            return false;
        }
        if dt_id.to_ascii_lowercase().contains("ipad") {
            return true;
        }
    }
    device.name.to_ascii_lowercase().contains("ipad")
}

fn infer_supported_arches(
    rt: Option<&SimRuntimeEntry>,
    os: SimOsPlatform,
    version: &str,
) -> Vec<SimArch> {
    if let Some(entry) = rt
        && !entry.supported_architectures.is_empty()
    {
        let mut parsed = Vec::new();
        for token in &entry.supported_architectures {
            if let Ok(arch) = SimArch::parse(token)
                && !parsed.contains(&arch)
            {
                parsed.push(arch);
            }
        }
        if !parsed.is_empty() {
            return parsed;
        }
    }

    if os == SimOsPlatform::VisionOs {
        return vec![SimArch::Arm64];
    }
    if matches!(os, SimOsPlatform::Ios | SimOsPlatform::IpadOs)
        && parse_version_tuple(version).0 >= 27
    {
        return vec![SimArch::Arm64];
    }
    vec![SimArch::Arm64, SimArch::X86_64]
}

fn parse_version_tuple(raw: &str) -> (u32, u32, u32) {
    let mut parts = raw.trim().split('.');
    let major = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    let minor = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    let patch = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    (major, minor, patch)
}

fn fallback_runtime_name(runtime_id: &str) -> String {
    runtime_id
        .rsplit('.')
        .next()
        .unwrap_or(runtime_id)
        .replace('-', " ")
}

fn fallback_runtime_version(runtime_id: &str) -> String {
    let tail = runtime_id.rsplit('.').next().unwrap_or("");
    let Some((_, ver)) = tail.split_once('-') else {
        return String::new();
    };
    ver.replace('-', ".")
}

/// Prepends wrapper subcommand prefix (`["simctl"]` for `xcrun` / `xtoolbox`) to `simctl_args`.
#[must_use]
pub fn plan_simctl_command_args(flavor: SimctlDriverFlavor, simctl_args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(simctl_args.len() + 1);
    match flavor {
        SimctlDriverFlavor::Direct => {}
        SimctlDriverFlavor::Xtoolbox | SimctlDriverFlavor::Xcrun => {
            out.push("simctl".to_owned());
        }
    }
    out.extend(simctl_args.iter().cloned());
    out
}

/// Builds `simctl list [filter] [available] [--json]`.
#[must_use]
pub fn args_list(filter: Option<SimListFilter>, available_only: bool, json: bool) -> Vec<String> {
    let mut args = vec!["list".to_owned()];
    if let Some(arg) = filter.and_then(SimListFilter::as_arg) {
        args.push(arg.to_owned());
    }
    if available_only {
        args.push("available".to_owned());
    }
    if json {
        args.push("--json".to_owned());
    }
    args
}

/// Builds `simctl create` with canonical identifiers from the inventory.
#[must_use]
pub fn args_create(name: &str, device_type: &str, runtime: &str) -> Vec<String> {
    vec![
        "create".to_owned(),
        name.to_owned(),
        device_type.to_owned(),
        runtime.to_owned(),
    ]
}

/// Builds `simctl delete` for one resolved device.
#[must_use]
pub fn args_delete(udid: &str) -> Vec<String> {
    vec!["delete".to_owned(), udid.to_owned()]
}

/// Builds `simctl erase` for one resolved device.
#[must_use]
pub fn args_erase(udid: &str) -> Vec<String> {
    vec!["erase".to_owned(), udid.to_owned()]
}

/// Builds `simctl boot <device>`.
#[must_use]
pub fn args_boot(device: &str) -> Vec<String> {
    vec!["boot".to_owned(), device.to_owned()]
}

/// Builds `simctl bootstatus <device> [-b]`.
#[must_use]
pub fn args_bootstatus(device: &str, boot_if_needed: bool) -> Vec<String> {
    let mut args = vec!["bootstatus".to_owned(), device.to_owned()];
    if boot_if_needed {
        args.push("-b".to_owned());
    }
    args
}

/// Builds `simctl shutdown <device>`.
#[must_use]
pub fn args_shutdown(device: &str) -> Vec<String> {
    vec!["shutdown".to_owned(), device.to_owned()]
}

/// Builds `simctl clone <device> <new-name>`.
#[must_use]
pub fn args_clone(device: &str, new_name: &str) -> Vec<String> {
    vec!["clone".to_owned(), device.to_owned(), new_name.to_owned()]
}

/// Builds `simctl pair <watch-device> <phone-device>`.
#[must_use]
pub fn args_pair(watch_device: &str, phone_device: &str) -> Vec<String> {
    vec![
        "pair".to_owned(),
        watch_device.to_owned(),
        phone_device.to_owned(),
    ]
}

/// Builds `simctl unpair <pair-udid>`.
#[must_use]
pub fn args_unpair(pair_udid: &str) -> Vec<String> {
    vec!["unpair".to_owned(), pair_udid.to_owned()]
}

/// Identify Xcode archives before resolving an install path on the host.
///
/// # Errors
///
/// Reject parent traversal in paths involving an archive, including paths that
/// would leave the archive and appear to be a plain app bundle.
pub fn is_xcarchive_input(path: &Path) -> Result<bool, XdevError> {
    let archive = |path: &Path| {
        path.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("xcarchive"))
    };
    if path
        .components()
        .any(|part| part == std::path::Component::ParentDir)
        && path
            .components()
            .any(|part| archive(Path::new(part.as_os_str())))
    {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "simulator archive paths cannot contain `..`",
        ));
    }
    Ok(archive(path))
}

/// Builds `simctl install <device> <app-path>`.
#[must_use]
pub fn args_install(device: &str, app_path: &Path) -> Vec<String> {
    vec![
        "install".to_owned(),
        device.to_owned(),
        app_path.to_string_lossy().into_owned(),
    ]
}

/// Builds `simctl uninstall <device> <bundle-id>`.
#[must_use]
pub fn args_uninstall(device: &str, bundle_id: &str) -> Vec<String> {
    vec![
        "uninstall".to_owned(),
        device.to_owned(),
        bundle_id.to_owned(),
    ]
}

/// Builds `simctl launch <device> <bundle-id> [args...]`.
#[must_use]
pub fn args_launch(device: &str, bundle_id: &str, launch_args: &[String]) -> Vec<String> {
    let mut args = Vec::with_capacity(3 + launch_args.len());
    args.push("launch".to_owned());
    args.push(device.to_owned());
    args.push(bundle_id.to_owned());
    args.extend(launch_args.iter().cloned());
    args
}

/// Builds `simctl terminate <device> <bundle-id>`.
#[must_use]
pub fn args_terminate(device: &str, bundle_id: &str) -> Vec<String> {
    vec![
        "terminate".to_owned(),
        device.to_owned(),
        bundle_id.to_owned(),
    ]
}

/// Builds `simctl spawn <device> <binary> [args...]`.
#[must_use]
pub fn args_spawn(device: &str, binary: &str, spawn_args: &[String]) -> Vec<String> {
    let mut args = Vec::with_capacity(3 + spawn_args.len());
    args.push("spawn".to_owned());
    args.push(device.to_owned());
    args.push(binary.to_owned());
    args.extend(spawn_args.iter().cloned());
    args
}

/// Builds `simctl listapps <device>`.
#[must_use]
pub fn args_listapps(device: &str) -> Vec<String> {
    vec!["listapps".to_owned(), device.to_owned()]
}

/// Builds `simctl getenv <device> <variable-name>`.
#[must_use]
pub fn args_getenv(device: &str, variable_name: &str) -> Vec<String> {
    vec![
        "getenv".to_owned(),
        device.to_owned(),
        variable_name.to_owned(),
    ]
}

/// Builds `simctl get_app_container <device> <bundle-id> [app|data|groups]`.
#[must_use]
pub fn args_get_app_container(
    device: &str,
    bundle_id: &str,
    kind: Option<SimAppContainerKind>,
) -> Vec<String> {
    let mut args = vec![
        "get_app_container".to_owned(),
        device.to_owned(),
        bundle_id.to_owned(),
    ];
    if let Some(container) = kind {
        args.push(container.as_arg().to_owned());
    }
    args
}

/// Builds `simctl io <device> screenshot <output-path>`.
#[must_use]
pub fn args_io_screenshot(device: &str, output_path: &Path) -> Vec<String> {
    vec![
        "io".to_owned(),
        device.to_owned(),
        "screenshot".to_owned(),
        output_path.to_string_lossy().into_owned(),
    ]
}

/// Builds `simctl openurl <device> <url>`.
#[must_use]
pub fn args_openurl(device: &str, url: &str) -> Vec<String> {
    vec!["openurl".to_owned(), device.to_owned(), url.to_owned()]
}

/// Builds `simctl log <device> stream [--predicate ...] [--style ...] [--timeout ...]` matching
/// `xtoolbox simctl` / `xsim-simctl` contract.
#[must_use]
pub fn args_log_stream(
    device: &str,
    predicate: Option<&str>,
    style: Option<&str>,
    timeout_secs: Option<u64>,
) -> Vec<String> {
    let mut args = vec!["log".to_owned(), device.to_owned(), "stream".to_owned()];
    if let Some(pred) = predicate {
        args.push("--predicate".to_owned());
        args.push(pred.to_owned());
    }
    if let Some(sty) = style {
        args.push("--style".to_owned());
        args.push(sty.to_owned());
    }
    if let Some(secs) = timeout_secs {
        args.push("--timeout".to_owned());
        args.push(secs.to_string());
    }
    args
}

/// Builds macOS `xcrun simctl spawn <device> log stream [--predicate ...] [--style ...]` arguments.
#[must_use]
pub fn args_macos_log_stream(
    device: &str,
    predicate: Option<&str>,
    style: Option<&str>,
) -> Vec<String> {
    let mut inner = vec!["log".to_owned(), "stream".to_owned()];
    if let Some(pred) = predicate {
        inner.push("--predicate".to_owned());
        inner.push(pred.to_owned());
    }
    if let Some(sty) = style {
        inner.push("--style".to_owned());
        inner.push(sty.to_owned());
    }
    let mut args = vec!["spawn".to_owned(), device.to_owned()];
    args.extend(inner);
    args
}

/// Apple `simctl` exit code classification.
///
/// Older versions of `xsim` exit with `64` and `164` where Apple's tool has `117` and `148`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", content = "code", rename_all = "snake_case")]
pub enum SimctlExitClass {
    /// Exit `0`: command succeeded.
    Ok,
    /// Exit `2`: requested bridge/operation is unsupported.
    Unsupported,
    /// Exit `117`: invalid CLI flags or arguments.
    Usage,
    /// Exit `149`: invalid device state (for example already booted or already shutdown).
    InvalidState,
    /// Exit `148`: invalid or missing device (`No devices are booted` / `Invalid device`).
    InvalidDevice,
    /// Any other non-zero exit status.
    Other(i32),
}

impl SimctlExitClass {
    /// Classifies a process exit code returned by `simctl`.
    #[must_use]
    pub const fn from_code(code: i32) -> Self {
        match code {
            0 => Self::Ok,
            2 => Self::Unsupported,
            64 | 117 => Self::Usage,
            149 => Self::InvalidState,
            148 | 164 => Self::InvalidDevice,
            other => Self::Other(other),
        }
    }

    /// Returns the numeric exit code for this classification.
    #[must_use]
    pub const fn code(self) -> i32 {
        match self {
            Self::Ok => 0,
            Self::Unsupported => 2,
            Self::Usage => 117,
            Self::InvalidState => 149,
            Self::InvalidDevice => 148,
            Self::Other(code) => code,
        }
    }

    /// Returns `true` when `simctl boot` reported exit `149` because the device is already booted.
    #[must_use]
    pub fn is_already_booted(self, stderr: &str) -> bool {
        if self != Self::InvalidState {
            return false;
        }
        let lower = stderr.to_ascii_lowercase();
        if lower.contains("creating")
            || lower.contains("shutting down")
            || lower.contains("deleting")
        {
            return false;
        }
        lower.is_empty()
            || lower.contains("booted")
            || lower.contains("current state")
            || lower.contains("already")
    }

    /// Returns `true` when `simctl shutdown` reported exit `149` because the device is already shutdown.
    #[must_use]
    pub fn is_already_shutdown(self, stderr: &str) -> bool {
        if self != Self::InvalidState {
            return false;
        }
        let lower = stderr.to_ascii_lowercase();
        lower.is_empty() || lower.contains("shutdown") || lower.contains("current state")
    }
}

/// Extracts a launched process ID from `simctl launch` stdout (`"<bundle_id>: <pid>"` or `"pid=<pid>"`).
#[must_use]
pub fn parse_launch_pid(stdout: &str) -> Option<u32> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(after_eq) = trimmed.strip_prefix("pid=")
            && let Some(pid) = parse_leading_nonzero_u32(after_eq)
        {
            return Some(pid);
        }
        if let Some((_, rhs)) = trimmed.rsplit_once(':')
            && let Some(pid) = parse_leading_nonzero_u32(rhs.trim())
        {
            return Some(pid);
        }
        if let Some(pid) = parse_exact_nonzero_u32(trimmed) {
            return Some(pid);
        }
    }
    None
}

fn parse_leading_nonzero_u32(raw: &str) -> Option<u32> {
    let digits: String = raw.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u32>().ok().filter(|&pid| pid > 0)
}

fn parse_exact_nonzero_u32(raw: &str) -> Option<u32> {
    if !raw.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u32>().ok().filter(|&pid| pid > 0)
}

const PERMANENT_LAUNCH_MARKERS: [&str; 4] = [
    "is not installed",
    "no such file",
    "invalid device",
    "usage:",
];

const TRANSIENT_LAUNCH_MARKERS: [&str; 6] = [
    "fbsopenapplicationservice",
    "fbssystemservice",
    "springboard",
    "the request to open",
    "connection was invalidated",
    "timed out",
];

/// Returns `true` when a `simctl launch` failure matches transient `SpringBoard` / `FrontBoardServices`
/// startup errors (`FBSOpenApplicationService` / `FBSSystemService`) safe for bounded retry.
#[must_use]
pub fn is_transient_launch_error(exit_code: i32, stderr: &str) -> bool {
    if exit_code == 0 {
        return false;
    }
    if matches!(
        SimctlExitClass::from_code(exit_code),
        SimctlExitClass::Usage | SimctlExitClass::InvalidDevice | SimctlExitClass::Unsupported
    ) {
        return false;
    }
    let lower = stderr.to_ascii_lowercase();
    if PERMANENT_LAUNCH_MARKERS.iter().any(|m| lower.contains(m)) {
        return false;
    }
    TRANSIENT_LAUNCH_MARKERS.iter().any(|m| lower.contains(m))
}

impl TestOptions {
    /// Whether the runner should collect profiles, including implicit export requests.
    #[must_use]
    pub const fn wants_coverage(&self) -> bool {
        self.coverage || self.profdata_out.is_some() || self.lcov_out.is_some()
    }
}

/// Builds the Linux `simctl xctest run` arguments for a resolved test product.
#[must_use]
pub fn args_xctest_run(
    device: &str,
    plan: &Path,
    options: &TestOptions,
    sdk_root: Option<&Path>,
) -> Vec<String> {
    let mut args = vec![
        "xctest".to_owned(),
        "run".to_owned(),
        device.to_owned(),
        "--xctestrun".to_owned(),
        plan.display().to_string(),
    ];
    for (flag, ids) in [
        ("--only-testing", &options.only_testing),
        ("--skip-testing", &options.skip_testing),
    ] {
        for id in ids {
            args.extend([flag.to_owned(), id.clone()]);
        }
    }
    for (flag, path) in [
        ("--result-bundle", &options.result_bundle),
        ("--junit", &options.junit_out),
        ("--lcov", &options.lcov_out),
    ] {
        if let Some(path) = path {
            args.extend([flag.to_owned(), path.display().to_string()]);
        }
    }
    if options.wants_coverage() {
        args.push("--coverage".to_owned());
    }
    if let Some(root) = sdk_root {
        args.extend(["--sdk-root".to_owned(), root.display().to_string()]);
    }
    args.push("--json".to_owned());
    args
}

/// Builds arguments for `xcrun xcodebuild` with a prebuilt Apple test plan.
#[must_use]
pub fn args_macos_xcodebuild_test_without_building(
    device: &str,
    plan: &Path,
    options: &TestOptions,
) -> Vec<String> {
    let mut args = vec![
        "xcodebuild".to_owned(),
        "test-without-building".to_owned(),
        "-xctestrun".to_owned(),
        plan.display().to_string(),
        "-destination".to_owned(),
        format!("id={device}"),
    ];
    for id in &options.only_testing {
        args.push(format!("-only-testing:{id}"));
    }
    for id in &options.skip_testing {
        args.push(format!("-skip-testing:{id}"));
    }
    if let Some(path) = &options.result_bundle {
        args.extend(["-resultBundlePath".to_owned(), path.display().to_string()]);
    }
    if options.wants_coverage() {
        args.extend(["-enableCodeCoverage".to_owned(), "YES".to_owned()]);
    }
    args
}

/// Test framework reported by the simulator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TestFramework {
    /// Unit or integration tests.
    Xctest,
    /// UI automation.
    Xcuitest,
    /// Swift Testing executable or bundle.
    SwiftTesting,
}

/// Outcome of an individual `XCTest` / `XCUITest` test case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum XctestCaseStatus {
    /// Test case passed.
    Passed,
    /// Test case failed.
    Failed,
    /// Test case was skipped.
    Skipped,
}

/// One parsed `XCTest` / `XCUITest` case result.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct XctestCaseResult {
    /// Full test case identifier (for example `"-[AppTests testLogin]"`).
    pub name: String,
    /// Source framework, when provided by the runner.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub framework: Option<TestFramework>,
    /// Execution status.
    pub status: XctestCaseStatus,
    /// Execution duration in integer milliseconds, if reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// Structured summary parsed from `XCTest` / `XCUITest` runner output.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct XctestRunSummary {
    /// Total test cases executed.
    pub total: u32,
    /// Passed test cases.
    pub passed: u32,
    /// Failed test cases.
    pub failed: u32,
    /// Skipped test cases.
    pub skipped: u32,
    /// Unexpected failure count reported by the summary line.
    pub unexpected_failures: u32,
    /// Total suite duration in integer milliseconds, if reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Whether the overall suite reported success.
    pub suite_passed: bool,
    /// Runner-provided coverage counts and percentages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage: Option<BTreeMap<String, serde_json::Number>>,
    /// Parsed individual test cases (bounded by [`XCTEST_CASES_MAX`]).
    pub cases: Vec<XctestCaseResult>,
}

#[derive(serde::Deserialize)]
struct TestRunSummary {
    schema: String,
    run_id: String,
    status: XctestCaseStatus,
    total_count: u32,
    passed_count: u32,
    failed_count: u32,
    skipped_count: u32,
    duration_ms: u64,
    cases: Vec<TestCaseOutcome>,
    coverage: Option<BTreeMap<String, serde_json::Number>>,
}

#[derive(serde::Deserialize)]
struct TestCaseOutcome {
    #[serde(default)]
    identifier: String,
    #[serde(default)]
    name: String,
    framework: TestFramework,
    status: XctestCaseStatus,
    duration_ms: Option<u64>,
}

/// Parses a bounded `simctl xctest run --json` summary, including unsuccessful runs.
///
/// # Errors
///
/// Rejects malformed, oversized or unsupported result schemas.
pub fn parse_xsim_xctest_json(bytes: &[u8]) -> Result<XctestRunSummary, XdevError> {
    if bytes.len() > SIMCTL_JSON_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            "test summary exceeds size limit",
        ));
    }
    let run: TestRunSummary = serde_json::from_slice(bytes).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid test summary: {err}"),
        )
    })?;
    if run.schema != "xsim.xcresult.v1" || run.run_id.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "invalid test result schema or run ID",
        ));
    }
    if run.cases.len() > XCTEST_CASES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            "too many test cases",
        ));
    }
    let mut suite_passed = run.status == XctestCaseStatus::Passed
        && run.total_count > 0
        && run.failed_count == 0
        && usize::try_from(run.total_count).ok() == Some(run.cases.len())
        && run.passed_count.checked_add(run.skipped_count) == Some(run.total_count);
    let mut cases = Vec::with_capacity(run.cases.len());
    for case in run.cases {
        let name = if case.identifier.is_empty() {
            case.name.clone()
        } else {
            case.identifier
        };
        if case.status == XctestCaseStatus::Failed
            || case.name == "__zero_events__"
            || name.rsplit('/').next() == Some("__zero_events__")
            || name.is_empty()
        {
            suite_passed = false;
        }
        cases.push(XctestCaseResult {
            name,
            framework: Some(case.framework),
            status: case.status,
            duration_ms: case.duration_ms,
        });
    }
    Ok(XctestRunSummary {
        total: run.total_count,
        passed: run.passed_count,
        failed: run.failed_count,
        skipped: run.skipped_count,
        unexpected_failures: 0,
        duration_ms: Some(run.duration_ms),
        suite_passed,
        coverage: run.coverage,
        cases,
    })
}

/// Parses `XCTest` / `XCUITest` stdout/stderr text into an [`XctestRunSummary`].
#[must_use]
pub fn parse_xctest_output(output: &str) -> XctestRunSummary {
    let mut summary = XctestRunSummary::default();
    let mut saw_suite_fail = false;
    let mut exec_totals: Option<(u32, u32, u32, Option<u64>)> = None;

    for line in output.lines() {
        let trimmed = line.trim();
        if summary.cases.len() < XCTEST_CASES_MAX
            && let Some(case) = parse_xctest_case_line(trimmed)
        {
            summary.cases.push(case);
            continue;
        }
        if let Some(parsed) = parse_xctest_executed_line(trimmed) {
            exec_totals = Some(parsed);
            continue;
        }
        if trimmed.starts_with("Test Suite '") && trimmed.contains("' failed") {
            saw_suite_fail = true;
        }
    }

    finalize_xctest_summary(&mut summary, exec_totals, saw_suite_fail);
    summary
}

fn finalize_xctest_summary(
    summary: &mut XctestRunSummary,
    exec_totals: Option<(u32, u32, u32, Option<u64>)>,
    saw_suite_fail: bool,
) {
    if !summary.cases.is_empty() {
        for case in &summary.cases {
            match case.status {
                XctestCaseStatus::Passed => summary.passed = summary.passed.saturating_add(1),
                XctestCaseStatus::Failed => summary.failed = summary.failed.saturating_add(1),
                XctestCaseStatus::Skipped => summary.skipped = summary.skipped.saturating_add(1),
            }
        }
        summary.total = summary
            .passed
            .saturating_add(summary.failed)
            .saturating_add(summary.skipped);
    }

    if let Some((exec_total, exec_failed, unexpected, dur_ms)) = exec_totals {
        if summary.total == 0 {
            summary.total = exec_total;
            summary.failed = exec_failed;
            summary.passed = exec_total.saturating_sub(exec_failed);
        }
        summary.unexpected_failures = unexpected;
        summary.duration_ms = dur_ms;
    }

    summary.suite_passed = !saw_suite_fail && summary.failed == 0 && summary.total > 0;
}

fn parse_xctest_case_line(line: &str) -> Option<XctestCaseResult> {
    let rest = line.strip_prefix("Test Case '")?;
    let (name, after_name) = rest.split_once('\'')?;
    let tail = after_name.trim();
    let (status, after_status) = if let Some(s) = tail.strip_prefix("passed") {
        (XctestCaseStatus::Passed, s)
    } else if let Some(s) = tail.strip_prefix("failed") {
        (XctestCaseStatus::Failed, s)
    } else {
        let s = tail.strip_prefix("skipped")?;
        (XctestCaseStatus::Skipped, s)
    };

    let duration_ms = after_status
        .split_once('(')
        .and_then(|(_, inner)| inner.split_whitespace().next())
        .and_then(parse_seconds_to_ms);

    Some(XctestCaseResult {
        name: name.to_owned(),
        framework: None,
        status,
        duration_ms,
    })
}

fn parse_xctest_executed_line(line: &str) -> Option<(u32, u32, u32, Option<u64>)> {
    let after_exec = line.strip_prefix("Executed ")?;
    let total_token = after_exec.split_whitespace().next()?;
    let total = total_token.parse::<u32>().ok()?;

    let (_, after_with) = after_exec.split_once("with ")?;
    let failed_token = after_with.split_whitespace().next()?;
    let failed = failed_token.parse::<u32>().ok()?;

    let unexpected = after_with
        .split_once('(')
        .and_then(|(_, paren)| paren.split_whitespace().next())
        .and_then(|tok| tok.parse::<u32>().ok())
        .unwrap_or(0);

    let duration_ms = after_with
        .split_once(" in ")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .and_then(parse_seconds_to_ms);

    Some((total, failed, unexpected, duration_ms))
}

fn parse_seconds_to_ms(raw: &str) -> Option<u64> {
    let cleaned = raw.trim().trim_end_matches([')', '.', 's']);
    if cleaned.is_empty() {
        return None;
    }
    if let Some((whole_str, frac_str)) = cleaned.split_once('.') {
        let whole = whole_str.parse::<u64>().ok()?;
        let mut frac_ms: u64 = 0;
        let mut scale: u64 = 100;
        for ch in frac_str.chars().take(3) {
            let digit = u64::from(ch.to_digit(10)?);
            frac_ms = frac_ms.saturating_add(digit.saturating_mul(scale));
            scale /= 10;
        }
        Some(whole.saturating_mul(1000).saturating_add(frac_ms))
    } else {
        cleaned.parse::<u64>().ok().map(|s| s.saturating_mul(1000))
    }
}

/// Renders an [`XctestRunSummary`] as a deterministic `JUnit` XML test report.
#[must_use]
pub fn render_junit_xml(summary: &XctestRunSummary, suite_name: &str) -> String {
    let escaped_suite = escape_xml(suite_name);
    let suite_time = format_ms_as_seconds(summary.duration_ms.unwrap_or(0));
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    append_fmt(
        &mut out,
        format_args!(
            "<testsuites tests=\"{}\" failures=\"{}\" skipped=\"{}\" time=\"{suite_time}\">\n",
            summary.total, summary.failed, summary.skipped
        ),
    );
    append_fmt(
        &mut out,
        format_args!(
            "  <testsuite name=\"{escaped_suite}\" tests=\"{}\" failures=\"{}\" skipped=\"{}\" time=\"{suite_time}\">\n",
            summary.total, summary.failed, summary.skipped
        ),
    );
    for case in &summary.cases {
        let case_name = escape_xml(&case.name);
        let case_time = format_ms_as_seconds(case.duration_ms.unwrap_or(0));
        match case.status {
            XctestCaseStatus::Passed => append_fmt(
                &mut out,
                format_args!(
                    "    <testcase classname=\"{escaped_suite}\" name=\"{case_name}\" time=\"{case_time}\"/>\n"
                ),
            ),
            XctestCaseStatus::Failed => append_fmt(
                &mut out,
                format_args!(
                    "    <testcase classname=\"{escaped_suite}\" name=\"{case_name}\" time=\"{case_time}\">\n      <failure message=\"XCTest case failed\"/>\n    </testcase>\n"
                ),
            ),
            XctestCaseStatus::Skipped => append_fmt(
                &mut out,
                format_args!(
                    "    <testcase classname=\"{escaped_suite}\" name=\"{case_name}\" time=\"{case_time}\">\n      <skipped/>\n    </testcase>\n"
                ),
            ),
        }
    }
    out.push_str("  </testsuite>\n</testsuites>\n");
    out
}

fn append_fmt(out: &mut String, args: fmt::Arguments<'_>) {
    if fmt::write(out, args).is_err() {
        out.clear();
    }
}

fn format_ms_as_seconds(ms: u64) -> String {
    let secs = ms / 1000;
    let rem = ms % 1000;
    format!("{secs}.{rem:03}")
}

fn escape_xml(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

/// Parsed `xdev sim <subcommand>` action and options.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SimCommand {
    /// `xdev sim list [devices|runtimes|devicetypes|pairs] [--available] [--os <os>] [--arch <arch>] [--json]`
    List {
        /// Section filter (`All` when omitted).
        filter: SimListFilter,
        /// Show only available entries.
        available_only: bool,
        /// Optional OS filter.
        os: Option<SimOsPlatform>,
        /// Optional architecture filter.
        arch: Option<SimArch>,
        /// Human or JSON output mode.
        output_format: OutputFormat,
    },
    /// Create a simulator from a listed profile and compatible runtime.
    Create {
        /// Display name of the new simulator.
        name: String,
        /// Device type name or identifier.
        device_type: String,
        /// Runtime name, version or identifier. Defaults to the newest compatible runtime.
        runtime: Option<String>,
        /// Human or JSON output mode.
        output_format: OutputFormat,
    },
    /// Delete one simulator.
    Delete {
        /// Simulator name or UDID.
        device: String,
        /// Human or JSON output mode.
        output_format: OutputFormat,
    },
    /// Erase the contents and settings of one simulator.
    Erase {
        /// Simulator name or UDID.
        device: String,
        /// Human or JSON output mode.
        output_format: OutputFormat,
    },
    /// Wait for simulator readiness.
    BootStatus {
        /// Simulator name, UDID or "booted".
        device: String,
        /// Start the simulator if necessary.
        boot_if_needed: bool,
        /// Human or JSON output mode.
        output_format: OutputFormat,
    },
    /// `xdev sim boot <device> [--os <os>] [--arch <arch>] [--json]`
    Boot {
        /// Simulator name, UDID, or `"booted"`.
        device: String,
        /// Optional OS filter.
        os: Option<SimOsPlatform>,
        /// Optional architecture validation filter.
        arch: Option<SimArch>,
        /// Human or JSON output mode.
        output_format: OutputFormat,
    },
    /// `xdev sim shutdown <device> [--json]`
    Shutdown {
        /// Simulator name, UDID, or `"booted"`.
        device: String,
        /// Human or JSON output mode.
        output_format: OutputFormat,
    },
    /// `xdev sim clone <device> <new-name> [--json]`
    Clone {
        /// Source simulator name or UDID.
        device: String,
        /// Display name for the cloned simulator.
        new_name: String,
        /// Human or JSON output mode.
        output_format: OutputFormat,
    },
    /// `xdev sim pair <watch-device> <phone-device> [--json]`
    Pair {
        /// `watchOS` simulator name or UDID.
        watch_device: String,
        /// `iOS` companion simulator name or UDID.
        phone_device: String,
        /// Human or JSON output mode.
        output_format: OutputFormat,
    },
    /// `xdev sim unpair <pair-udid> [--json]`
    Unpair {
        /// Pair UUID (`UDID`) to unpair.
        pair_udid: String,
        /// Human or JSON output mode.
        output_format: OutputFormat,
    },
    /// `xdev sim install <device> <app-or-archive> [--os <os>] [--arch <arch>] [--json]`
    Install {
        /// Target simulator name, UDID, or `"booted"`.
        device: String,
        /// An `.app` or `.xcarchive` directory, or a Linux `.ipa` or `.zip` file.
        app_path: PathBuf,
        /// Optional OS filter.
        os: Option<SimOsPlatform>,
        /// Optional architecture validation filter.
        arch: Option<SimArch>,
        /// Human or JSON output mode.
        output_format: OutputFormat,
    },
    /// `xdev sim launch <device> <bundle-id> [--os <os>] [--arch <arch>] [--json] [-- <args>...]`
    Launch {
        /// Target simulator name, UDID, or `"booted"`.
        device: String,
        /// Application `CFBundleIdentifier`.
        bundle_id: String,
        /// Arguments passed to the launched app process.
        launch_args: Vec<String>,
        /// Optional OS filter.
        os: Option<SimOsPlatform>,
        /// Optional architecture validation filter.
        arch: Option<SimArch>,
        /// Human or JSON output mode.
        output_format: OutputFormat,
    },
    /// `xdev sim logs <device> [--predicate <pred>] [--style <style>] [--timeout <secs>] [--json]`
    Logs {
        /// Target simulator name, UDID, or `"booted"`.
        device: String,
        /// Optional unified log predicate filter.
        predicate: Option<String>,
        /// Optional log style (`compact`, `default`, `json`, `syslog`).
        style: Option<String>,
        /// Stream duration bound in seconds.
        timeout_secs: u64,
        /// Human or JSON output mode.
        output_format: OutputFormat,
    },
}

impl SimCommand {
    /// Returns the selected output format (`Human` or `Json`) for this `xdev sim` subcommand.
    #[must_use]
    pub const fn output_format(&self) -> OutputFormat {
        match self {
            Self::List { output_format, .. }
            | Self::Create { output_format, .. }
            | Self::Delete { output_format, .. }
            | Self::Erase { output_format, .. }
            | Self::BootStatus { output_format, .. }
            | Self::Boot { output_format, .. }
            | Self::Shutdown { output_format, .. }
            | Self::Clone { output_format, .. }
            | Self::Pair { output_format, .. }
            | Self::Unpair { output_format, .. }
            | Self::Install { output_format, .. }
            | Self::Launch { output_format, .. }
            | Self::Logs { output_format, .. } => *output_format,
        }
    }
}

/// Parsed options for `xdev test`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TestOptions {
    /// Application or test project root directory.
    pub project_dir: PathBuf,
    /// Simulator target selector (`-d` / `--device`).
    pub device: DeviceSelector,
    /// Optional target Apple simulator OS (`--os`).
    pub os: Option<SimOsPlatform>,
    /// Optional target simulator CPU architecture (`--arch`).
    pub arch: Option<SimArch>,
    /// Optional explicit `.xctest` or `XCUITest` runner `.app` bundle path (`--xctest-bundle`).
    pub xctest_bundle: Option<PathBuf>,
    /// Explicit test plan (`--xctestrun`).
    pub xctestrun: Option<PathBuf>,
    /// Identifiers selected by repeated `--only-testing` arguments.
    pub only_testing: Vec<String>,
    /// Identifiers excluded by repeated `--skip-testing` arguments.
    pub skip_testing: Vec<String>,
    /// Requested result directory (`--result-bundle`).
    pub result_bundle: Option<PathBuf>,
    /// Propagate `SIMCTL_CHILD_LLVM_PROFILE_FILE` and collect `.profraw` coverage (`--coverage`).
    pub coverage: bool,
    /// Optional merged `.profdata` output path (`--profdata-out`).
    pub profdata_out: Option<PathBuf>,
    /// Optional exported LCOV report output path (`--lcov-out`).
    pub lcov_out: Option<PathBuf>,
    /// Optional `JUnit` XML report output path (`--junit-out`).
    pub junit_out: Option<PathBuf>,
    /// Human or JSON output mode.
    pub output_format: OutputFormat,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_inventory() -> SimFullInventory {
        let json = r#"{
            "devicetypes": [
                {"bundlePath": "/cs", "identifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-17e", "name": "iPhone 17e", "productFamily": "iPhone"},
                {"bundlePath": "/cs", "identifier": "com.apple.CoreSimulator.SimDeviceType.iPad-Air-M3", "name": "iPad Air", "productFamily": "iPad"},
                {"bundlePath": "/cs", "identifier": "com.apple.CoreSimulator.SimDeviceType.Apple-TV-4K", "name": "Apple TV 4K", "productFamily": "Apple TV"},
                {"bundlePath": "/cs", "identifier": "com.apple.CoreSimulator.SimDeviceType.Apple-Watch-Series-10", "name": "Apple Watch Series 10", "productFamily": "Apple Watch"},
                {"bundlePath": "/cs", "identifier": "com.apple.CoreSimulator.SimDeviceType.Apple-Vision-Pro", "name": "Apple Vision Pro", "productFamily": "Apple Vision"}
            ],
            "runtimes": [
                {"bundlePath": "/rt/26.5", "buildversion": "23F77", "identifier": "com.apple.CoreSimulator.SimRuntime.iOS-26-5", "isAvailable": true, "name": "iOS 26.5", "platform": "iOS", "supportedArchitectures": ["arm64", "x86_64"], "supportedDeviceTypes": [], "version": "26.5"},
                {"bundlePath": "/rt/27.0", "buildversion": "24A1", "identifier": "com.apple.CoreSimulator.SimRuntime.iOS-27-0", "isAvailable": true, "name": "iOS 27.0", "platform": "iOS", "supportedArchitectures": ["arm64"], "supportedDeviceTypes": [], "version": "27.0"},
                {"bundlePath": "/rt/tv", "buildversion": "22J1", "identifier": "com.apple.CoreSimulator.SimRuntime.tvOS-18-2", "isAvailable": true, "name": "tvOS 18.2", "platform": "tvOS", "supportedArchitectures": ["arm64", "x86_64"], "supportedDeviceTypes": [], "version": "18.2"},
                {"bundlePath": "/rt/watch", "buildversion": "22S1", "identifier": "com.apple.CoreSimulator.SimRuntime.watchOS-11-2", "isAvailable": true, "name": "watchOS 11.2", "platform": "watchOS", "supportedArchitectures": ["arm64", "x86_64"], "supportedDeviceTypes": [], "version": "11.2"},
                {"bundlePath": "/rt/vision", "buildversion": "22N1", "identifier": "com.apple.CoreSimulator.SimRuntime.xrOS-2-2", "isAvailable": true, "name": "visionOS 2.2", "platform": "xrOS", "supportedArchitectures": ["arm64"], "supportedDeviceTypes": [], "version": "2.2"}
            ],
            "devices": {
                "com.apple.CoreSimulator.SimRuntime.iOS-26-5": [
                    {"udid": "11111111-1111-4111-8111-111111111111", "name": "iPhone 17e", "state": "Shutdown", "isAvailable": true, "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-17e"},
                    {"udid": "22222222-2222-4222-8222-222222222222", "name": "iPad Air", "state": "Booted", "isAvailable": true, "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.iPad-Air-M3"}
                ],
                "com.apple.CoreSimulator.SimRuntime.iOS-27-0": [
                    {"udid": "33333333-3333-4333-8333-333333333333", "name": "iPhone 18", "state": "Shutdown", "isAvailable": true, "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-17e"}
                ],
                "com.apple.CoreSimulator.SimRuntime.tvOS-18-2": [
                    {"udid": "44444444-4444-4444-8444-444444444444", "name": "Apple TV 4K", "state": "Shutdown", "isAvailable": true, "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.Apple-TV-4K"}
                ],
                "com.apple.CoreSimulator.SimRuntime.watchOS-11-2": [
                    {"udid": "55555555-5555-4555-8555-555555555555", "name": "Apple Watch Series 10", "state": "Shutdown", "isAvailable": true, "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.Apple-Watch-Series-10"}
                ],
                "com.apple.CoreSimulator.SimRuntime.xrOS-2-2": [
                    {"udid": "66666666-6666-4666-8666-666666666666", "name": "Apple Vision Pro", "state": "Shutdown", "isAvailable": true, "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.Apple-Vision-Pro"}
                ]
            },
            "pairs": {
                "77777777-7777-4777-8777-777777777777": {
                    "watch": {"name": "Apple Watch Series 10", "udid": "55555555-5555-4555-8555-555555555555", "state": "Shutdown"},
                    "phone": {"name": "iPhone 17e", "udid": "11111111-1111-4111-8111-111111111111", "state": "Shutdown"},
                    "state": "(active, disconnected)"
                }
            }
        }"#;
        parse_simctl_inventory_json(json.as_bytes()).unwrap()
    }

    #[test]
    fn archive_detection_preserves_plain_app_paths_and_rejects_parent_traversal() {
        assert!(is_xcarchive_input(Path::new("Demo.XCARCHIVE/")).unwrap());
        assert!(!is_xcarchive_input(Path::new("../Demo.app")).unwrap());
        assert!(is_xcarchive_input(Path::new("Demo.xcarchive/../Elsewhere.app")).is_err());
        assert!(is_xcarchive_input(Path::new("../Demo.xcarchive")).is_err());
    }

    #[test]
    fn filtered_devices_use_hardware_family_even_after_renaming() {
        let mut inv = fixture_inventory();
        let devices = inv
            .devices
            .get_mut("com.apple.CoreSimulator.SimRuntime.iOS-26-5")
            .unwrap();
        devices[0].name = "iPad companion".into();
        devices[1].name = "Test tablet".into();
        let selected = resolve_sim_device(
            &inv,
            &DeviceSelector::Named("iPad companion".into()),
            Some(SimOsPlatform::Ios),
            None,
        )
        .unwrap();
        inv.filter_devices(true, Some(SimOsPlatform::Ios), Some(SimArch::X86_64));
        assert_eq!(
            inv.devices.values().flatten().collect::<Vec<_>>(),
            [&selected.device]
        );
    }

    #[test]
    fn creation_uses_latest_compatible_available_runtime_and_respects_explicit_requests() {
        let mut inv = fixture_inventory();
        let dt = &inv.devicetypes[0];
        let identifier = dt.identifier.clone();
        let newest = &mut inv.runtimes[1];
        newest
            .supported_device_types
            .push(SimSupportedDeviceTypeEntry {
                bundle_path: String::new(),
                identifier: "other".into(),
                name: "Other".into(),
                product_family: String::new(),
            });
        assert_eq!(
            resolve_creation(&inv, &identifier, None).unwrap().1.version,
            "26.5"
        );
        assert!(resolve_creation(&inv, &identifier, Some("27.0")).is_err());
        inv.runtimes[1].supported_device_types.clear();
        inv.runtimes[1].is_available = false;
        assert!(resolve_creation(&inv, &identifier, Some("iOS 27.0")).is_err());
        assert_eq!(
            resolve_creation(&inv, &identifier, Some("26.5"))
                .unwrap()
                .1
                .version,
            "26.5"
        );
        inv.devicetypes[0].min_runtime_version = Some(27 << 16);
        assert!(resolve_creation(&inv, &identifier, None).is_err());
        inv.runtimes.clear();
        assert!(resolve_creation(&inv, &identifier, None).is_err());
    }

    #[test]
    fn resolves_target_triples_across_apple_sim_platforms() {
        assert_eq!(
            resolve_simulator_target_triple(SimOsPlatform::Ios, SimArch::Arm64).unwrap(),
            "arm64-apple-ios-simulator"
        );
        assert_eq!(
            resolve_simulator_target_triple(SimOsPlatform::Ios, SimArch::X86_64).unwrap(),
            "x86_64-apple-ios-simulator"
        );
        assert_eq!(
            resolve_simulator_target_triple(SimOsPlatform::IpadOs, SimArch::Arm64).unwrap(),
            "arm64-apple-ios-simulator"
        );
        assert_eq!(
            resolve_simulator_target_triple(SimOsPlatform::TvOs, SimArch::Arm64).unwrap(),
            "arm64-apple-tvos-simulator"
        );
        assert_eq!(
            resolve_simulator_target_triple(SimOsPlatform::WatchOs, SimArch::Arm64).unwrap(),
            "arm64-apple-watchos-simulator"
        );
        assert_eq!(
            resolve_simulator_target_triple(SimOsPlatform::VisionOs, SimArch::Arm64).unwrap(),
            "arm64-apple-xros-simulator"
        );
        assert!(resolve_simulator_target_triple(SimOsPlatform::Ios, SimArch::Universal).is_err());
        assert_eq!(
            resolve_simulator_target_triples(SimOsPlatform::Ios, SimArch::Universal),
            vec!["arm64-apple-ios-simulator", "x86_64-apple-ios-simulator"]
        );
    }

    #[test]
    fn resolves_devices_across_oses_and_rejects_x86_64_on_ios27_arm64_only() {
        let inv = fixture_inventory();
        assert_eq!(inv.pairs.len(), 1);

        let booted = resolve_sim_device(
            &inv,
            &DeviceSelector::Named("booted".to_owned()),
            None,
            None,
        )
        .unwrap();
        assert_eq!(booted.device.name, "iPad Air");
        assert_eq!(booted.os, SimOsPlatform::IpadOs);
        assert_eq!(booted.target_triple, "arm64-apple-ios-simulator");

        let tv = resolve_sim_device(&inv, &DeviceSelector::Auto, Some(SimOsPlatform::TvOs), None)
            .unwrap();
        assert_eq!(tv.device.name, "Apple TV 4K");
        assert_eq!(tv.target_triple, "arm64-apple-tvos-simulator");

        let x86_ios26 = resolve_sim_device(
            &inv,
            &DeviceSelector::Named("iPhone 17e".to_owned()),
            Some(SimOsPlatform::Ios),
            Some(SimArch::X86_64),
        )
        .unwrap();
        assert_eq!(x86_ios26.target_triple, "x86_64-apple-ios-simulator");

        let rejected = resolve_sim_device(
            &inv,
            &DeviceSelector::Named("iPhone 18".to_owned()),
            Some(SimOsPlatform::Ios),
            Some(SimArch::X86_64),
        )
        .unwrap_err();
        assert_eq!(rejected.code(), ErrorCode::InvalidArgument);
        assert!(rejected.message().contains("does not support architecture"));
        assert!(rejected.hint().unwrap().contains("--arch arm64"));
    }

    #[test]
    fn test_plan_arguments_are_platform_specific() {
        let flags = "--xctestrun A.xctestrun --skip-testing C --only-testing A --only-testing B \
                     --skip-testing D --result-bundle tests.xcresult --junit-out out.xml \
                     --lcov-out out.lcov --coverage";
        let args: Vec<_> = flags.split_whitespace().map(str::to_owned).collect();
        let crate::cli::Command::Test(opts) =
            crate::cli_sim::parse_test_args(&args, Path::new(".")).unwrap()
        else {
            panic!("expected test options");
        };
        let plan = opts.xctestrun.as_deref().unwrap();
        let linux = args_xctest_run("U1", plan, &opts, Some(Path::new("/sdk")));
        let expected = "xctest run U1 --xctestrun A.xctestrun --only-testing A --only-testing B \
                        --skip-testing C --skip-testing D --result-bundle tests.xcresult \
                        --junit out.xml --lcov out.lcov --coverage --sdk-root /sdk --json";
        assert_eq!(linux, expected.split_whitespace().collect::<Vec<_>>());
        let apple = args_macos_xcodebuild_test_without_building("U1", plan, &opts);
        let expected = "xcodebuild test-without-building -xctestrun A.xctestrun -destination id=U1 \
                        -only-testing:A -only-testing:B -skip-testing:C -skip-testing:D \
                        -resultBundlePath tests.xcresult -enableCodeCoverage YES";
        assert_eq!(apple, expected.split_whitespace().collect::<Vec<_>>());
    }

    #[test]
    fn parses_mixed_frameworks_and_rejects_silent_success() {
        let raw = r#"{"schema":"xsim.xcresult.v1","run_id":"demo","status":"passed",
            "total_count":3,"passed_count":2,"failed_count":0,"skipped_count":1,"duration_ms":41,
            "cases":[{"framework":"xctest","identifier":"A/foo","status":"passed","duration_ms":10},
                {"framework":"xcuitest","name":"bar","status":"skipped","duration_ms":0},
                {"framework":"swift-testing","name":"baz","status":"passed","duration_ms":20}],
            "coverage":{"lines_hit":12,"line_coverage_pct":75.0}}"#;
        let summary = parse_xsim_xctest_json(raw.as_bytes()).unwrap();
        assert!(summary.suite_passed);
        assert_eq!(summary.duration_ms, Some(41));
        assert_eq!(summary.passed, 2);
        assert_eq!(summary.skipped, 1);
        assert_eq!(summary.cases[0].name, "A/foo");
        assert_eq!(summary.cases[0].framework, Some(TestFramework::Xctest));
        assert_eq!(summary.cases[1].framework, Some(TestFramework::Xcuitest));
        assert_eq!(
            summary.cases[2].framework,
            Some(TestFramework::SwiftTesting)
        );
        assert_eq!(summary.coverage.unwrap()["lines_hit"].as_u64(), Some(12));
        for bad in [
            raw.replace("A/foo", "A/__zero_events__"),
            raw.replace("baz", "__zero_events__"),
            raw.replace("total_count\":3", "total_count\":0"),
        ] {
            assert!(!parse_xsim_xctest_json(bad.as_bytes()).unwrap().suite_passed);
        }
        assert!(parse_xsim_xctest_json(b"{}").is_err());
        assert!(parse_xsim_xctest_json(raw.replace("xctest", "unknown").as_bytes()).is_err());
        assert!(!parse_xctest_output("Test Suite 'Empty' passed.").suite_passed);
    }

    #[test]
    fn parses_xctest_output_and_renders_junit_xml() {
        let log = "\
Test Suite 'All tests' started at 2026-12-11 10:00:00.000 +0000.\n\
Test Case '-[AppTests testFast]' passed (0.012 seconds).\n\
Test Case '-[AppTests testBroken]' failed (0.105 seconds).\n\
Test Case '-[AppTests testLater]' skipped (0.001 seconds).\n\
Executed 3 tests, with 1 failure (0 unexpected) in 0.118 (0.125) seconds\n\
Test Suite 'All tests' failed at 2026-12-11 10:00:00.125 +0000.\n";
        let summary = parse_xctest_output(log);
        assert_eq!(summary.total, 3);
        assert_eq!(summary.passed, 1);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.skipped, 1);
        assert_eq!(summary.duration_ms, Some(118));
        assert!(!summary.suite_passed);

        let xml = render_junit_xml(&summary, "AppTests");
        assert!(xml.contains("<testsuites tests=\"3\" failures=\"1\" skipped=\"1\""));
        assert!(xml.contains("<failure message=\"XCTest case failed\"/>"));
        assert!(xml.contains("<skipped/>"));
    }

    #[test]
    fn classifies_exit_codes_launch_pids_and_transient_errors() {
        assert_eq!(SimctlExitClass::from_code(0), SimctlExitClass::Ok);
        assert_eq!(SimctlExitClass::from_code(2), SimctlExitClass::Unsupported);
        for code in [117, 64] {
            assert_eq!(SimctlExitClass::from_code(code), SimctlExitClass::Usage);
        }
        assert_eq!(
            SimctlExitClass::from_code(149),
            SimctlExitClass::InvalidState
        );
        for code in [148, 164] {
            assert_eq!(
                SimctlExitClass::from_code(code),
                SimctlExitClass::InvalidDevice
            );
        }
        assert!(
            SimctlExitClass::InvalidState
                .is_already_booted("Unable to boot device in current state: Booted")
        );
        assert_eq!(parse_launch_pid("dev.stackflip.App: 4242\n"), Some(4242));
        assert_eq!(parse_launch_pid("dev.stackflip.App: 0\n"), None);
        assert!(is_transient_launch_error(
            1,
            "An error was encountered processing the command (domain=FBSOpenApplicationServiceErrorDomain, code=4)"
        ));
        assert!(is_transient_launch_error(
            1,
            "FBSSystemService failed to open application"
        ));
        assert!(!is_transient_launch_error(148, "Invalid device: foo"));
        assert!(!is_transient_launch_error(1, "app is not installed"));
    }

    #[test]
    fn rejects_oversized_and_malformed_simctl_json() {
        assert_eq!(
            parse_simctl_inventory_json(b"{bad json")
                .unwrap_err()
                .code(),
            ErrorCode::InvalidManifest
        );
        assert_eq!(
            parse_simctl_inventory_json(br#"{"foo":1}"#)
                .unwrap_err()
                .code(),
            ErrorCode::InvalidManifest
        );
        let too_big = vec![b' '; SIMCTL_JSON_BYTES_MAX + 1];
        assert_eq!(
            parse_simctl_inventory_json(&too_big).unwrap_err().code(),
            ErrorCode::ManifestTooLarge
        );
    }
}
