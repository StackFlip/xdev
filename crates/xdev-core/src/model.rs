//! Canonical domain types for `xdev`.
//!
//! Names match `GLOSSARY.md` across every public type and serialized JSON field.

use std::path::PathBuf;

/// Default Metro bundler port matching Expo CLI (`@expo/cli`).
pub const DEFAULT_METRO_PORT: u16 = 8081;

/// Host operating system running `xdev`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostPlatform {
    /// Linux host using the native cross-compilation and device backend.
    Linux,
    /// macOS host passing through to upstream Expo / React Native and Xcode tooling.
    MacOs,
    /// Host operating system outside supported platforms.
    Unsupported,
}

impl HostPlatform {
    /// Returns the compile-time host platform for the running binary.
    #[must_use]
    pub const fn current() -> Self {
        if cfg!(target_os = "linux") {
            Self::Linux
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Unsupported
        }
    }

    /// Returns the recommended execution backend for this host platform.
    #[must_use]
    pub const fn recommended_backend(self) -> ExecutionBackend {
        match self {
            Self::Linux => ExecutionBackend::LinuxNative,
            Self::MacOs => ExecutionBackend::MacOsPassthrough,
            Self::Unsupported => ExecutionBackend::Unsupported,
        }
    }
}

/// Execution backend selected according to ADR-001.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionBackend {
    /// Native Linux SwiftPM/Darwin-SDK build and USB/LAN runtime backend.
    LinuxNative,
    /// Direct passthrough to upstream `expo`, `react-native`, or `nitro-ui` and Xcode on macOS.
    MacOsPassthrough,
    /// Host OS is not supported by `xdev`.
    Unsupported,
}

/// Recognized project kind in a workspace directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectKind {
    /// Managed or prebuilt Expo application (`expo` dependency or Expo `app.config.*`).
    Expo,
    /// Bare React Native application (`react-native` dependency without `expo`).
    BareReactNative,
    /// NitroUI application (`nitro-ui-renderer`, `nitro-ui-cli`, or `nitro-ui-core`).
    NitroUi,
    /// Native Swift Package (`Package.swift` without a JavaScript mobile app manifest).
    SwiftPackage,
    /// Native `Xcode` project or workspace (`.xcodeproj` / `.xcworkspace`).
    XcodeProject,
    /// `Flutter` iOS application (`pubspec.yaml` declaring `flutter` SDK).
    Flutter,
    /// `Kotlin` Multiplatform (`KMP` / `Compose` Multiplatform) iOS project.
    KotlinMultiplatform,
    /// `Rust` iOS application (`Tauri`, `Dioxus`, `Bevy`, or generic `Cargo` crate).
    RustIos,
    /// `.NET` for `iOS` application (`*.csproj` with `net*-ios` target framework).
    DotnetIos,
}

/// Xcode-compatible build configuration name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
pub enum BuildConfiguration {
    /// Debug configuration with development Metro/dev-client support.
    Debug,
    /// Release configuration with embedded production bundle.
    Release,
}

/// Target device selector matching `expo run:ios -d/--device`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum DeviceSelector {
    /// Pick a simulator, or else a connected device, without asking.
    Auto,
    /// `--device` without a value: let the user choose, or act as [`Self::Auto`] when nobody can
    /// answer.
    Ask,
    /// Build without targeting a concrete device (`--device generic`).
    GenericBuildOnly,
    /// Target a named or UDID-identified device or simulator.
    Named(String),
}

/// Metro host reachability mode matching `expo start --host/--lan/--tunnel/--localhost`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MetroHostMode {
    /// Advertise the host machine's LAN IP address.
    Lan,
    /// Tunnel Metro over a public relay.
    Tunnel,
    /// Bind Metro to loopback (`127.0.0.1`), paired with a USB `usbmuxd` reverse tunnel.
    Localhost,
}

/// Output stream formatting choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputFormat {
    /// Human-readable output.
    Human,
    /// Machine-readable JSON emitted cleanly on stdout.
    Json,
}

/// Native build-cache policy (`--no-build-cache`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildCachePolicy {
    /// Reuse cached native fingerprints and build products when unchanged.
    Reuse,
    /// Ignore cached build artifacts and recompile from inputs.
    Bypass,
}

/// Device installation policy (`--no-install`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallPolicy {
    /// Sign and install the built app onto the target device.
    Install,
    /// Stop after producing the app bundle without installing.
    SkipInstall,
}

/// Metro bundler lifecycle policy (`--no-bundler`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BundlerPolicy {
    /// Start or attach to the Metro bundler automatically.
    Start,
    /// Do not start the Metro bundler.
    Skip,
}

/// Experimental rebundling mode (`--unstable-rebundle`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RebundlePolicy {
    /// Standard build behavior.
    Default,
    /// Re-embed JavaScript without rebuilding native targets.
    UnstableRebundle,
}

/// Runtime client target selected for `xdev start`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StartRuntimeTarget {
    /// Let project dependencies decide between Dev Client and Expo Go.
    Default,
    /// Target an installed Dev Client (`-d` / `--dev-client`).
    DevClient,
    /// Target Expo Go (`-g` / `--go`).
    ExpoGo,
}

/// Metro cache reset policy (`-c` / `--clear` / `--reset-cache`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheResetPolicy {
    /// Preserve existing bundler caches.
    Keep,
    /// Clear bundler caches before starting.
    Clear,
}

/// JavaScript bundle mode (`--no-dev`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BundleMode {
    /// Development bundle with Fast Refresh and warnings enabled.
    Development,
    /// Production bundle (`--no-dev`).
    Production,
}

/// JavaScript minification choice (`--minify`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MinifyPolicy {
    /// Follow bundle mode default.
    Default,
    /// Force JavaScript minification.
    Minify,
}

/// Offline mode for `xdev start` (`--offline`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkMode {
    /// Standard online mode.
    Online,
    /// Bypass network requests.
    Offline,
}

/// Dev server transport scheme (`--https`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportScheme {
    /// Standard HTTP dev server.
    Http,
    /// Deprecated HTTPS dev server flag preserved for CLI parity.
    Https,
}

/// Platforms requested to auto-open on `xdev start`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct StartPlatforms {
    /// Open on iOS (`-i` / `--ios`).
    pub ios: bool,
    /// Open on Android (`-a` / `--android`).
    pub android: bool,
    /// Open in web browser (`-w` / `--web`).
    pub web: bool,
}

/// Parsed options for `xdev run:ios` matching upstream `expo run:ios` plus ADR-003 fast-path.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RunIosOptions {
    /// Path to the project root directory.
    pub project_dir: PathBuf,
    /// Build configuration (`Debug` or `Release`).
    pub configuration: BuildConfiguration,
    /// Device or simulator target selector.
    pub device: DeviceSelector,
    /// Metro bundler port.
    pub port: u16,
    /// Optional Xcode scheme name (`--scheme`).
    pub scheme: Option<String>,
    /// Optional prebuilt `.app` or `.ipa` binary path (`--binary`).
    pub binary: Option<PathBuf>,
    /// Optional artifact output path (`-o` / `--output`).
    pub output: Option<PathBuf>,
    /// Linux build directory override for this invocation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_dir: Option<PathBuf>,
    /// Optional prebuilt Dev Client app, IPA or Xcode archive (ADR-003, `--dev-client <path>`).
    pub dev_client_ipa: Option<PathBuf>,
    /// Native build-cache policy.
    pub build_cache: BuildCachePolicy,
    /// Device installation policy.
    pub install: InstallPolicy,
    /// Metro bundler startup policy.
    pub bundler: BundlerPolicy,
    /// Experimental rebundling policy.
    pub rebundle: RebundlePolicy,
    /// Target an Apple simulator via `simctl` (`--simulator`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub simulator: bool,
    /// Optional target Apple simulator OS (`--os`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sim_os: Option<crate::simctl::SimOsPlatform>,
    /// Optional target simulator CPU architecture (`--arch`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sim_arch: Option<crate::simctl::SimArch>,
    /// Build without first checking Apple sign-in through `xtool` (`--skip-preflight`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub skip_preflight: bool,
    /// Output format (`Human` or `Json`).
    pub output_format: OutputFormat,
}

/// Parsed options for `xdev start` matching upstream `expo start`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct StartOptions {
    /// Path to the project root directory.
    pub project_dir: PathBuf,
    /// Platforms requested to launch on startup.
    pub platforms: StartPlatforms,
    /// Target client runtime (Dev Client vs Expo Go).
    pub runtime_target: StartRuntimeTarget,
    /// Bundler cache policy.
    pub cache_reset: CacheResetPolicy,
    /// Optional Metro worker count cap (`--max-workers`).
    pub max_workers: Option<u32>,
    /// Development vs production JS bundle mode.
    pub bundle_mode: BundleMode,
    /// Minification setting.
    pub minify: MinifyPolicy,
    /// Reachability mode (`lan`, `tunnel`, `localhost`).
    pub host_mode: MetroHostMode,
    /// Optional custom tunnel provider argument.
    pub tunnel_provider: Option<String>,
    /// Online vs offline network policy.
    pub network_mode: NetworkMode,
    /// HTTP vs HTTPS transport.
    pub transport: TransportScheme,
    /// Optional custom URI scheme (`--scheme`).
    pub scheme: Option<String>,
    /// Metro bundler port.
    pub port: u16,
    /// Optional code-signing private key path (`--private-key-path`).
    pub private_key_path: Option<PathBuf>,
    /// Output format (`Human` or `Json`).
    pub output_format: OutputFormat,
}

/// Filesystem layout facts discovered inside a project root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct ProjectLayout {
    /// Whether an `ios/` directory exists.
    pub has_ios_dir: bool,
    /// Whether `ios/Podfile` exists.
    pub has_podfile: bool,
    /// Whether `app.json` or `app.config.{js,ts,cjs,mjs}` exists.
    pub has_app_config: bool,
}

/// Native module capabilities detected from `package.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct NativeCapabilities {
    /// Whether `expo-dev-client` is declared.
    pub has_expo_dev_client: bool,
    /// Whether `expo-updates` is declared.
    pub has_expo_updates: bool,
    /// Whether `react-native-nitro-modules` is declared.
    pub has_nitro_modules: bool,
}

/// Complete Stage 0 project inspection report.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ProjectSummary {
    /// Project root directory inspected.
    pub project_dir: PathBuf,
    /// Detected project kind.
    pub kind: ProjectKind,
    /// Package name from `package.json`, when present.
    pub package_name: Option<String>,
    /// Declared `expo` version specifier, when present.
    pub expo_version: Option<String>,
    /// Declared `react-native` version specifier, when present.
    pub react_native_version: Option<String>,
    /// Declared NitroUI (`nitro-ui-renderer` / `nitro-ui-cli` / `nitro-ui-core`) version, when present.
    pub nitro_ui_version: Option<String>,
    /// Filesystem layout flags.
    pub layout: ProjectLayout,
    /// Native capability flags.
    pub capabilities: NativeCapabilities,
    /// Whether a root `Package.swift` manifest is present.
    pub has_package_swift: bool,
    /// Whether a NitroUI `.nitro/` SwiftPM wrapper directory is present.
    pub has_nitro_dir: bool,
    /// Execution backend selected for the active host platform.
    pub recommended_backend: ExecutionBackend,
    /// Optional Stage 5.1 multi-framework and auxiliary ecosystem tool indicators.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ecosystem: Option<crate::ecosystem::EcosystemTools>,
}
