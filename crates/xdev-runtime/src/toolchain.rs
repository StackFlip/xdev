//! Explicit environment snapshot and Linux/macOS toolchain discovery (`xdev doctor`).
//!
//! Never calls `std::env::var` directly; callers pass an [`EnvSnapshot`] captured once at the
//! binary process boundary.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use semver::Version;
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::{HostPlatform, ProjectKind};

/// Routes subprocess stdout onto parent `stderr` (like `cargo` does) so `xdev`'s `stdout` stays
/// strictly reserved for final structured output (and valid JSON under `--json`).
#[must_use]
pub(crate) fn child_stderr_stdio() -> Stdio {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        if let Ok(fd) = std::io::stderr().as_fd().try_clone_to_owned() {
            return Stdio::from(fd);
        }
    }
    Stdio::null()
}

/// Minimum recommended `xtool` version (fixes Apple GSA 503 sign-in regressions).
pub const MIN_XTOOL_VERSION: (u64, u64, u64) = (1, 24, 0);

/// Default Linux `usbmuxd` UNIX domain socket path.
pub const DEFAULT_USBMUXD_SOCKET: &str = "/var/run/usbmuxd";
/// Alternate Linux `usbmuxd` runtime socket path (tmpfiles/systemd setups).
pub const ALT_USBMUXD_SOCKET: &str = "/run/usbmuxd";

/// Immutable snapshot of relevant process environment variables passed explicitly to runtime code.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvSnapshot {
    /// `PATH` variable value.
    pub path: String,
    /// `HOME` directory path.
    pub home: Option<PathBuf>,
    /// Optional `XTOOLBOX_HOME` override.
    pub xtoolbox_home: Option<PathBuf>,
    /// Optional explicit `XTOOLBOX_DATA_DIR` root injected by `xtoolbox xdev`.
    pub xtoolbox_data_dir: Option<PathBuf>,
    /// Optional explicit `XTOOLBOX_XTOOL` executable path injected by `xtoolbox xdev`.
    pub xtoolbox_xtool: Option<PathBuf>,
    /// Optional explicit `XTOOLBOX_SWIFT` executable path injected by `xtoolbox xdev`.
    pub xtoolbox_swift: Option<PathBuf>,
    /// Optional explicit `XTOOLBOX_DARWIN_SDK` bundle path injected by `xtoolbox xdev`.
    pub xtoolbox_darwin_sdk: Option<PathBuf>,
    /// Optional explicit `XTOOLBOX_CACHE_DIR` root injected by `xtoolbox xdev`.
    pub xtoolbox_cache_dir: Option<PathBuf>,
    /// Optional explicit `XTOOLBOX_SIMCTL` binary path injected by `xtoolbox xdev`.
    pub xtoolbox_simctl: Option<PathBuf>,
    /// Optional `XDG_DATA_HOME` override.
    pub xdg_data_home: Option<PathBuf>,
    /// Optional `XDG_CACHE_HOME` override.
    pub xdg_cache_home: Option<PathBuf>,
    /// Optional `USBMUXD_SOCKET_ADDRESS` override.
    pub usbmuxd_socket_address: Option<String>,
    /// Optional `XDEV_MAVEN_BASE_URL` mirror override.
    pub xdev_maven_base_url: Option<String>,
    /// Optional `XDEV_OFFLINE` offline-only artifact cache flag.
    pub xdev_offline: bool,
    /// Optional `REACT_NATIVE_PACKAGER_HOSTNAME` override.
    pub packager_hostname: Option<String>,
    /// Optional `XDEV_EXCLUDE_EXPO` comma-separated exclusion override.
    pub exclude_expo: Option<String>,
    /// Optional `XDEV_BUILD_DIR` override (defaults to `<project_dir>/.xdev/build`).
    pub xdev_build_dir: Option<PathBuf>,
    /// Optional `XDEV_CACHE_DIR` override for shared Maven / framework downloads.
    pub xdev_cache_dir: Option<PathBuf>,
}

/// Target execution environment selected for native builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildTarget {
    /// Physical iOS/iPadOS device (`arm64-apple-ios`).
    IosDevice,
    /// iOS Simulator (`simctl` / macOS or future Stage 4 Linux xsim).
    IosSimulator,
}

/// JavaScript runtime family required by a mobile framework project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JsRuntimeKind {
    /// Node.js (required for Expo and Bare React Native).
    Node,
    /// Bun (required for NitroUI).
    Bun,
}

/// Resolved project-specific JavaScript runtime binary.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct JsRuntime {
    /// Runtime family (`Node` or `Bun`).
    pub kind: JsRuntimeKind,
    /// Executable path on disk.
    pub binary: PathBuf,
}

/// Discovered Darwin SDK metadata parsed from `darwin.artifactbundle/swift-sdk.json`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DarwinSdkInfo {
    /// Root path of `darwin.artifactbundle`.
    pub bundle_root: PathBuf,
    /// Path to `toolset-swb.json`.
    pub toolset_swb_json: PathBuf,
    /// Path to `toolset/bin/ld64.lld`.
    pub ld64_lld: PathBuf,
    /// Path to iOS SDK sysroot (`iPhoneOS.sdk`).
    pub sdk_root: PathBuf,
    /// Path to Swift runtime resources inside the SDK bundle.
    pub swift_resources: PathBuf,
    /// iOS SDK version string read from `SDKSettings.json`.
    pub sdk_version: String,
    /// Path to `libclang_rt.ios.a`.
    pub clang_rt_ios: PathBuf,
    /// Additional library search paths from `swift-sdk.json`.
    pub library_search_paths: Vec<PathBuf>,
    /// Optional iOS Simulator SDK sysroot (`iPhoneSimulator.sdk`).
    pub sim_sdk_root: Option<PathBuf>,
    /// Optional path to `libclang_rt.iossim.a`.
    pub sim_clang_rt: Option<PathBuf>,
    /// Additional simulator library search paths from `swift-sdk.json`.
    pub sim_library_search_paths: Vec<PathBuf>,
}

/// Discovered host toolchain state reported by `xdev doctor` and consumed by Stage 1 builds.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ToolchainProbe {
    /// Host operating system.
    pub host: HostPlatform,
    /// Resolved `swift` binary path.
    pub swift_bin: Option<PathBuf>,
    /// First line of `swift --version`.
    pub swift_version: Option<String>,
    /// Swift C++ include directory containing `swift/bridging` (from `swiftc -print-target-info`).
    pub swift_cpp_include: Option<PathBuf>,
    /// Resolved `xtool` binary path.
    pub xtool_bin: Option<PathBuf>,
    /// Parsed `xtool` version string.
    pub xtool_version: Option<String>,
    /// Whether `xtool` satisfies `>= 1.24.0`.
    pub xtool_meets_floor: bool,
    /// Optional `simctl` binary resolved from `XTOOLBOX_SIMCTL`, `xtoolbox which simctl`, or PATH.
    pub simctl_bin: Option<PathBuf>,
    /// Discovered Darwin SDK bundle details.
    pub darwin_sdk: Option<DarwinSdkInfo>,
    /// Optional system `ruby` binary path (Tier-4 fallback only for uncached dynamic `.podspec`s).
    pub ruby_bin: Option<PathBuf>,
    /// Node.js binary path (required for Expo & Bare React Native).
    pub node_bin: Option<PathBuf>,
    /// Bun binary path (required for NitroUI).
    pub bun_bin: Option<PathBuf>,
    /// Resolved `usbmuxd` socket path.
    pub usbmuxd_socket: PathBuf,
    /// Whether the resolved `usbmuxd` socket exists for USB device access.
    pub usbmuxd_available: bool,
    /// Actionable diagnostic warnings or blockers.
    pub issues: Vec<String>,
}

impl ToolchainProbe {
    /// Returns `true` when all core Linux iOS build prerequisites (`swift`, `swift/bridging`,
    /// `xtool`, and Darwin SDK) are present. Ruby and JS runtimes are checked per project.
    #[must_use]
    pub fn ready_for_linux_build(&self) -> bool {
        self.swift_bin.is_some()
            && self.swift_cpp_include.is_some()
            && self.xtool_bin.is_some()
            && self.darwin_sdk.is_some()
    }

    /// Returns `true` when prerequisites for building `kind` on [`Self::host`] are satisfied.
    ///
    /// On `macOS`, passthrough delegates to upstream Xcode/SwiftPM/framework CLIs, so Linux-only
    /// `xtool` and `darwin.artifactbundle` checks are skipped while project JS runtimes (`node`
    /// for Expo/Bare RN, `bun` for NitroUI) are still enforced. On Linux, delegates to
    /// [`Self::ready_for_project_linux_build`].
    #[must_use]
    pub fn ready_for_project(&self, kind: ProjectKind, needs_ruby: bool) -> bool {
        match self.host {
            HostPlatform::MacOs => self.js_runtime_ready(kind),
            HostPlatform::Linux | HostPlatform::Unsupported => {
                self.ready_for_project_linux_build(kind, needs_ruby)
            }
        }
    }

    /// Returns `true` when prerequisites for building `kind` on Linux are satisfied, including
    /// project-specific JS runtime (`node` vs `bun`) and `ruby` only when uncached dynamic
    /// podspecs require it.
    #[must_use]
    pub fn ready_for_project_linux_build(&self, kind: ProjectKind, needs_ruby: bool) -> bool {
        if !self.ready_for_linux_build() {
            return false;
        }
        let ruby_ok = !needs_ruby || self.ruby_bin.is_some();
        self.js_runtime_ready(kind) && ruby_ok
    }

    fn js_runtime_ready(&self, kind: ProjectKind) -> bool {
        match kind {
            ProjectKind::SwiftPackage
            | ProjectKind::XcodeProject
            | ProjectKind::Flutter
            | ProjectKind::KotlinMultiplatform
            | ProjectKind::RustIos
            | ProjectKind::DotnetIos => true,
            ProjectKind::Expo | ProjectKind::BareReactNative | ProjectKind::NitroUi => {
                resolve_js_runtime(kind, self).is_ok()
            }
        }
    }
}

/// Resolves the required JavaScript runtime binary for a given mobile `kind`.
///
/// Expo and Bare React Native require Node.js; NitroUI requires Bun.
///
/// # Errors
///
/// Returns [`XdevError`] when the required runtime is missing or `kind` does not use JS.
pub fn resolve_js_runtime(
    kind: ProjectKind,
    probe: &ToolchainProbe,
) -> Result<JsRuntime, XdevError> {
    match kind {
        ProjectKind::Expo | ProjectKind::BareReactNative => probe
            .node_bin
            .clone()
            .map(|binary| JsRuntime {
                kind: JsRuntimeKind::Node,
                binary,
            })
            .ok_or_else(|| {
                XdevError::new(
                    ErrorCode::ProjectNotFound,
                    "node not found on PATH (required for Expo and Bare React Native)",
                )
                .with_hint("install Node.js 20+ (managed by user/system package manager)")
            }),
        ProjectKind::NitroUi => probe
            .bun_bin
            .clone()
            .map(|binary| JsRuntime {
                kind: JsRuntimeKind::Bun,
                binary,
            })
            .ok_or_else(|| {
                XdevError::new(
                    ErrorCode::ProjectNotFound,
                    "bun not found on PATH (required for NitroUI projects)",
                )
                .with_hint("install Bun (https://bun.sh)")
            }),
        ProjectKind::SwiftPackage
        | ProjectKind::XcodeProject
        | ProjectKind::Flutter
        | ProjectKind::KotlinMultiplatform
        | ProjectKind::RustIos
        | ProjectKind::DotnetIos => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("{kind:?} project does not use a JavaScript runtime"),
        )),
    }
}

/// Resolves the `usbmuxd` UNIX socket path from `USBMUXD_SOCKET_ADDRESS`, `/var/run/usbmuxd`,
/// or `/run/usbmuxd`.
#[must_use]
pub fn resolve_usbmuxd_socket(env: &EnvSnapshot) -> PathBuf {
    if let Some(raw) = env
        .usbmuxd_socket_address
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let cleaned = raw
            .strip_prefix("UNIX:")
            .or_else(|| raw.strip_prefix("unix:"))
            .unwrap_or(raw);
        return PathBuf::from(cleaned);
    }
    let default_sock = Path::new(DEFAULT_USBMUXD_SOCKET);
    if default_sock.exists() {
        return default_sock.to_path_buf();
    }
    let alt_sock = Path::new(ALT_USBMUXD_SOCKET);
    if alt_sock.exists() {
        return alt_sock.to_path_buf();
    }
    default_sock.to_path_buf()
}

/// Probes the local toolchain using only the supplied [`EnvSnapshot`] (no ambient env reads).
#[must_use]
pub fn probe_toolchain(host: HostPlatform, env: &EnvSnapshot) -> ToolchainProbe {
    let mut issues = Vec::new();
    let search_dirs = build_search_dirs(env);
    let xtoolbox_bin = find_in_dirs(&search_dirs, "xtoolbox");

    let swift_bin = resolve_managed_binary(
        env.xtoolbox_swift.as_deref(),
        xtoolbox_bin.as_deref(),
        "swift",
        env,
    )
    .or_else(|| find_swift_binary(&search_dirs, env.home.as_deref()));

    let (swift_version, swift_cpp_include) = if let Some(bin) = &swift_bin {
        inspect_swift_toolchain(bin, &mut issues)
    } else {
        if host == HostPlatform::Linux {
            issues.push(
                "swift toolchain not found via XTOOLBOX_SWIFT, xtoolbox, PATH, or mise".to_owned(),
            );
        }
        (None, None)
    };

    let xtool_bin = resolve_managed_binary(
        env.xtoolbox_xtool.as_deref(),
        xtoolbox_bin.as_deref(),
        "xtool",
        env,
    )
    .or_else(|| find_in_dirs(&search_dirs, "xtool"));
    let (xtool_version, xtool_meets_floor) = inspect_xtool(xtool_bin.as_deref(), host, &mut issues);

    let simctl_bin = resolve_managed_binary(
        env.xtoolbox_simctl.as_deref(),
        xtoolbox_bin.as_deref(),
        "simctl",
        env,
    )
    .or_else(|| find_in_dirs(&search_dirs, "simctl"))
    .or_else(|| {
        (host == HostPlatform::MacOs && Path::new("/usr/bin/xcrun").is_file())
            .then(|| PathBuf::from("/usr/bin/xcrun"))
    });

    let darwin_sdk = locate_darwin_sdk(env, &mut issues, host);
    let ruby_bin = find_in_dirs(&search_dirs, "ruby");
    let node_bin = find_in_dirs(&search_dirs, "node");
    let bun_bin = find_in_dirs(&search_dirs, "bun");
    let usbmuxd_socket = resolve_usbmuxd_socket(env);
    let usbmuxd_available = usbmuxd_socket.exists();

    ToolchainProbe {
        host,
        swift_bin,
        swift_version,
        swift_cpp_include,
        xtool_bin,
        xtool_version,
        xtool_meets_floor,
        simctl_bin,
        darwin_sdk,
        ruby_bin,
        node_bin,
        bun_bin,
        usbmuxd_socket,
        usbmuxd_available,
        issues,
    }
}

fn resolve_managed_binary(
    override_path: Option<&Path>,
    xtoolbox_bin: Option<&Path>,
    tool: &str,
    env: &EnvSnapshot,
) -> Option<PathBuf> {
    if let Some(explicit) = override_path
        && explicit.is_file()
    {
        return Some(explicit.to_path_buf());
    }
    xtoolbox_bin.and_then(|bin| query_xtoolbox_which(bin, tool, env))
}

fn query_xtoolbox_which(xtoolbox_bin: &Path, tool: &str, env: &EnvSnapshot) -> Option<PathBuf> {
    let mut cmd = Command::new(xtoolbox_bin);
    cmd.args(["which", tool, "--json"])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    if let Some(home) = &env.xtoolbox_home {
        cmd.env("XTOOLBOX_HOME", home);
    }
    if let Some(data_dir) = &env.xtoolbox_data_dir {
        cmd.env("XTOOLBOX_DATA_DIR", data_dir);
    }
    if let Some(cache_dir) = &env.xtoolbox_cache_dir {
        cmd.env("XTOOLBOX_CACHE_DIR", cache_dir);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let path_str = val.get("path")?.as_str()?;
    let resolved = PathBuf::from(path_str);
    resolved.is_file().then_some(resolved)
}

/// Parses an `xtool --version` string (for example `"xtool 1.24.0"`) and checks the `>= 1.24.0` floor.
#[must_use]
pub fn parse_and_check_xtool_version(raw: &str) -> (Option<String>, bool) {
    let token = raw
        .split_whitespace()
        .find(|part| part.chars().next().is_some_and(|c| c.is_ascii_digit()));
    let Some(ver_str) = token else {
        return (None, false);
    };
    let floor = Version::new(
        MIN_XTOOL_VERSION.0,
        MIN_XTOOL_VERSION.1,
        MIN_XTOOL_VERSION.2,
    );
    let ok = Version::parse(ver_str).is_ok_and(|ver| ver >= floor);
    (Some(ver_str.to_owned()), ok)
}

#[derive(serde::Deserialize)]
struct SwiftSdkDoc {
    #[serde(rename = "targetTriples")]
    target_triples: BTreeMap<String, TripleSpec>,
}

#[derive(serde::Deserialize)]
struct TripleSpec {
    #[serde(rename = "sdkRootPath")]
    sdk_root_path: String,
    #[serde(rename = "swiftResourcesPath")]
    swift_resources_path: String,
    #[serde(default, rename = "librarySearchPaths")]
    library_search_paths: Vec<String>,
}

#[derive(serde::Deserialize)]
struct SdkSettings {
    #[serde(rename = "Version")]
    version: String,
}

/// Parses `darwin.artifactbundle/swift-sdk.json` and `SDKSettings.json` into [`DarwinSdkInfo`].
///
/// # Errors
///
/// Returns [`XdevError`] when required SDK files, target triple metadata, or `libclang_rt.ios.a`
/// are absent or invalid.
pub fn inspect_darwin_sdk_bundle(bundle_root: &Path) -> Result<DarwinSdkInfo, XdevError> {
    let toolset_swb_json = bundle_root.join("toolset-swb.json");
    let ld64_lld = bundle_root.join("toolset").join("bin").join("ld64.lld");
    let sdk_json_path = bundle_root.join("swift-sdk.json");
    if !toolset_swb_json.is_file() || !sdk_json_path.is_file() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("Darwin SDK bundle incomplete at {}", bundle_root.display()),
        )
        .with_hint(
            "run `xtool setup` (or `xtoolbox apple import`) to install darwin.artifactbundle",
        ));
    }

    let sdk_bytes = fs::read(&sdk_json_path).map_err(|err| XdevError::io(&sdk_json_path, &err))?;
    let sdk_doc: SwiftSdkDoc = serde_json::from_slice(&sdk_bytes).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid {}: {err}", sdk_json_path.display()),
        )
    })?;
    let triple = sdk_doc
        .target_triples
        .get("arm64-apple-ios")
        .ok_or_else(|| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                "swift-sdk.json is missing target triple arm64-apple-ios",
            )
        })?;

    let sdk_root = bundle_root.join(&triple.sdk_root_path);
    let swift_resources = bundle_root.join(&triple.swift_resources_path);
    let settings_path = sdk_root.join("SDKSettings.json");
    let settings_bytes =
        fs::read(&settings_path).map_err(|err| XdevError::io(&settings_path, &err))?;
    let settings: SdkSettings = serde_json::from_slice(&settings_bytes).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid {}: {err}", settings_path.display()),
        )
    })?;

    let clang_rt_ios = find_clang_rt_file(&swift_resources, "libclang_rt.ios.a")?;
    let library_search_paths = triple
        .library_search_paths
        .iter()
        .map(|rel| bundle_root.join(rel))
        .collect();
    let (sim_sdk_root, sim_clang_rt, sim_library_search_paths) =
        inspect_simulator_sdk_fields(bundle_root, &sdk_doc, &swift_resources);

    Ok(DarwinSdkInfo {
        bundle_root: bundle_root.to_path_buf(),
        toolset_swb_json,
        ld64_lld,
        sdk_root,
        swift_resources,
        sdk_version: settings.version,
        clang_rt_ios,
        library_search_paths,
        sim_sdk_root,
        sim_clang_rt,
        sim_library_search_paths,
    })
}

fn inspect_simulator_sdk_fields(
    bundle_root: &Path,
    sdk_doc: &SwiftSdkDoc,
    swift_resources: &Path,
) -> (Option<PathBuf>, Option<PathBuf>, Vec<PathBuf>) {
    let Some(sim_triple) = sdk_doc
        .target_triples
        .get("x86_64-apple-ios-simulator")
        .or_else(|| sdk_doc.target_triples.get("arm64-apple-ios-simulator"))
    else {
        return (None, None, Vec::new());
    };
    let sim_sdk_root = bundle_root.join(&sim_triple.sdk_root_path);
    let sim_clang_rt = find_clang_rt_file(swift_resources, "libclang_rt.iossim.a").ok();
    let sim_libs = sim_triple
        .library_search_paths
        .iter()
        .map(|rel| bundle_root.join(rel))
        .collect();
    (Some(sim_sdk_root), sim_clang_rt, sim_libs)
}

fn find_clang_rt_file(swift_resources: &Path, file_name: &str) -> Result<PathBuf, XdevError> {
    let clang_dir = swift_resources
        .parent()
        .unwrap_or(swift_resources)
        .join("clang");
    if clang_dir.is_dir()
        && let Ok(entries) = fs::read_dir(&clang_dir)
    {
        for entry in entries.flatten() {
            let candidate = entry.path().join("lib").join("darwin").join(file_name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(XdevError::new(
        ErrorCode::ProjectNotFound,
        format!(
            "Darwin SDK missing {file_name} under {}",
            clang_dir.display()
        ),
    ))
}

fn build_search_dirs(env: &EnvSnapshot) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = env
        .path
        .split(':')
        .filter(|entry| !entry.is_empty())
        .map(PathBuf::from)
        .collect();
    if let Some(home) = &env.home {
        dirs.push(home.join(".local").join("bin"));
        dirs.push(home.join("Applications"));
        dirs.push(home.join(".bun").join("bin"));
    }
    dirs
}

fn find_in_dirs(dirs: &[PathBuf], name: &str) -> Option<PathBuf> {
    for dir in dirs {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn find_swift_binary(search_dirs: &[PathBuf], home: Option<&Path>) -> Option<PathBuf> {
    if let Some(found) = find_in_dirs(search_dirs, "swift") {
        return Some(found);
    }
    if let Some(home_dir) = home {
        let mise_latest = home_dir.join(".local/share/mise/installs/swift/latest/usr/bin/swift");
        if mise_latest.is_file() {
            return Some(mise_latest);
        }
    }
    None
}

fn inspect_swift_toolchain(
    swift_bin: &Path,
    issues: &mut Vec<String>,
) -> (Option<String>, Option<PathBuf>) {
    let version = capture_first_line(swift_bin, &["--version"]);
    let compiler_bin = swift_bin.with_file_name("swiftc");
    let mut cpp_include = None;

    if let Ok(output) = Command::new(&compiler_bin)
        .arg("-print-target-info")
        .stdin(Stdio::null())
        .output()
        && output.status.success()
        && let Ok(doc) = serde_json::from_slice::<serde_json::Value>(&output.stdout)
        && let Some(runtime_res) = doc
            .get("paths")
            .and_then(|paths| paths.get("runtimeResourcePath"))
            .and_then(serde_json::Value::as_str)
    {
        let include_dir = Path::new(runtime_res)
            .parent()
            .and_then(Path::parent)
            .map(|root| root.join("include"));
        if let Some(dir) = include_dir
            && dir.join("swift").join("bridging").is_file()
        {
            cpp_include = Some(dir);
        }
    }

    if cpp_include.is_none() {
        issues.push(
            "selected Swift toolchain is missing C++ bridging header (include/swift/bridging)"
                .to_owned(),
        );
    }
    (version, cpp_include)
}

fn inspect_xtool(
    xtool_bin: Option<&Path>,
    host: HostPlatform,
    issues: &mut Vec<String>,
) -> (Option<String>, bool) {
    let Some(bin) = xtool_bin else {
        if host == HostPlatform::Linux {
            issues.push("xtool not found on PATH; install xtool >= 1.24.0".to_owned());
        }
        return (None, false);
    };
    let Some(line) = capture_first_line(bin, &["--version"]) else {
        issues.push(format!("failed querying version from {}", bin.display()));
        return (None, false);
    };
    let (ver, ok) = parse_and_check_xtool_version(&line);
    if !ok {
        issues.push(format!(
            "xtool version '{}' is below recommended floor 1.24.0 (needed for Apple GSA sign-in fixes)",
            ver.as_deref().unwrap_or("unknown")
        ));
    }
    (ver, ok)
}

fn locate_darwin_sdk(
    env: &EnvSnapshot,
    issues: &mut Vec<String>,
    host: HostPlatform,
) -> Option<DarwinSdkInfo> {
    let mut candidates = Vec::new();
    if let Some(explicit) = &env.xtoolbox_darwin_sdk {
        candidates.push(explicit.clone());
    }
    if let Some(data_dir) = &env.xtoolbox_data_dir {
        candidates.push(data_dir.join("sdks/darwin.artifactbundle"));
    }
    if let Some(tb) = &env.xtoolbox_home {
        candidates.push(tb.join("data/sdks/darwin.artifactbundle"));
    }
    if let Some(xdg) = &env.xdg_data_home {
        candidates.push(xdg.join("xtoolbox/sdks/darwin.artifactbundle"));
    }
    if let Some(home) = &env.home {
        candidates.push(home.join(".local/share/xtoolbox/sdks/darwin.artifactbundle"));
        candidates.push(home.join(".swiftpm/swift-sdks/darwin.artifactbundle"));
    }
    for path in candidates {
        if path.is_dir() {
            match inspect_darwin_sdk_bundle(&path) {
                Ok(info) => return Some(info),
                Err(err) => issues.push(err.message().to_owned()),
            }
        }
    }
    if host == HostPlatform::Linux {
        issues.push("Darwin SDK bundle (XTOOLBOX_DARWIN_SDK, xtoolbox sdks, or ~/.swiftpm/swift-sdks/darwin.artifactbundle) not found; run `xtool setup`".to_owned());
    }
    None
}

fn capture_first_line(bin: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().next().map(|line| line.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn checks_xtool_version_floor_correctly() {
        assert_eq!(
            parse_and_check_xtool_version("xtool 1.24.0"),
            (Some("1.24.0".to_owned()), true)
        );
        assert_eq!(
            parse_and_check_xtool_version("xtool 1.25.2"),
            (Some("1.25.2".to_owned()), true)
        );
        assert_eq!(
            parse_and_check_xtool_version("xtool 1.21.0"),
            (Some("1.21.0".to_owned()), false)
        );
        assert_eq!(parse_and_check_xtool_version("unknown"), (None, false));
    }

    #[test]
    fn inspects_synthetic_darwin_sdk_bundle() {
        let dir = TempDir::new().unwrap();
        let bundle = dir.path().join("darwin.artifactbundle");
        fs::create_dir_all(bundle.join("toolset/bin")).unwrap();
        fs::write(bundle.join("toolset-swb.json"), "{}").unwrap();
        fs::write(bundle.join("toolset/bin/ld64.lld"), "").unwrap();

        let sdk_root =
            bundle.join("Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk");
        fs::create_dir_all(&sdk_root).unwrap();
        fs::write(sdk_root.join("SDKSettings.json"), r#"{"Version": "18.2"}"#).unwrap();

        let clang_rt = bundle.join("usr/lib/clang/17/lib/darwin/libclang_rt.ios.a");
        fs::create_dir_all(clang_rt.parent().unwrap()).unwrap();
        fs::write(&clang_rt, b"!<arch>\n").unwrap();

        fs::write(
            bundle.join("swift-sdk.json"),
            r#"{
                "targetTriples": {
                    "arm64-apple-ios": {
                        "sdkRootPath": "Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk",
                        "swiftResourcesPath": "usr/lib/swift",
                        "librarySearchPaths": ["usr/lib/swift/iphoneos"]
                    }
                }
            }"#,
        )
        .unwrap();

        let info = inspect_darwin_sdk_bundle(&bundle).unwrap();
        assert_eq!(info.sdk_version, "18.2");
        assert_eq!(info.clang_rt_ios, clang_rt);
    }

    #[test]
    fn resolves_managed_sibling_overrides_js_runtime_and_usbmuxd_socket() {
        let dir = TempDir::new().unwrap();
        let fake_swift = dir.path().join("swift");
        let fake_xtool = dir.path().join("xtool");
        let fake_node = dir.path().join("node");
        let fake_bun = dir.path().join("bun");
        for bin in [&fake_swift, &fake_xtool, &fake_node, &fake_bun] {
            fs::write(bin, "#!/bin/sh\nexit 0\n").unwrap();
        }

        let custom_sock = dir.path().join("custom.sock");
        let env = EnvSnapshot {
            xtoolbox_xtool: Some(fake_xtool.clone()),
            xtoolbox_swift: Some(fake_swift.clone()),
            usbmuxd_socket_address: Some(format!("UNIX:{}", custom_sock.display())),
            ..EnvSnapshot::default()
        };
        assert_eq!(resolve_usbmuxd_socket(&env), custom_sock);

        let mut probe = ToolchainProbe {
            host: HostPlatform::Linux,
            swift_bin: Some(fake_swift),
            swift_version: Some("6.4".to_owned()),
            swift_cpp_include: Some(dir.path().to_path_buf()),
            xtool_bin: Some(fake_xtool),
            xtool_version: Some("1.24.0".to_owned()),
            xtool_meets_floor: true,
            simctl_bin: None,
            darwin_sdk: None,
            ruby_bin: None,
            node_bin: None,
            bun_bin: Some(fake_bun),
            usbmuxd_socket: custom_sock,
            usbmuxd_available: false,
            issues: Vec::new(),
        };
        assert_eq!(
            resolve_js_runtime(ProjectKind::NitroUi, &probe)
                .unwrap()
                .kind,
            JsRuntimeKind::Bun
        );
        assert!(resolve_js_runtime(ProjectKind::Expo, &probe).is_err());

        // ready_for_linux_build stays false while darwin_sdk is None, then succeeds for NitroUI without ruby/node.
        assert!(!probe.ready_for_linux_build());
        probe.darwin_sdk = Some(DarwinSdkInfo {
            bundle_root: dir.path().to_path_buf(),
            toolset_swb_json: dir.path().join("t.json"),
            ld64_lld: dir.path().join("ld"),
            sdk_root: dir.path().join("sdk"),
            swift_resources: dir.path().join("res"),
            sdk_version: "18.2".to_owned(),
            clang_rt_ios: dir.path().join("rt.a"),
            library_search_paths: Vec::new(),
            sim_sdk_root: None,
            sim_clang_rt: None,
            sim_library_search_paths: Vec::new(),
        });
        assert!(probe.ready_for_linux_build());
        assert!(probe.ready_for_project_linux_build(ProjectKind::NitroUi, false));
        assert!(!probe.ready_for_project_linux_build(ProjectKind::Expo, false));
        assert!(!probe.ready_for_project_linux_build(ProjectKind::NitroUi, true));
        probe.node_bin = Some(fake_node);
        assert!(probe.ready_for_project_linux_build(ProjectKind::Expo, false));
    }

    #[test]
    fn macos_ready_for_project_enforces_js_runtime_without_linux_tools() {
        let mut probe = ToolchainProbe {
            host: HostPlatform::MacOs,
            swift_bin: None,
            swift_version: None,
            swift_cpp_include: None,
            xtool_bin: None,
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

        assert!(!probe.ready_for_project(ProjectKind::Expo, false));
        assert!(!probe.ready_for_project(ProjectKind::BareReactNative, false));
        assert!(!probe.ready_for_project(ProjectKind::NitroUi, false));
        assert!(probe.ready_for_project(ProjectKind::SwiftPackage, false));
        assert!(probe.ready_for_project(ProjectKind::XcodeProject, false));
        assert!(probe.ready_for_project(ProjectKind::Flutter, false));
        assert!(probe.ready_for_project(ProjectKind::KotlinMultiplatform, false));
        assert!(probe.ready_for_project(ProjectKind::RustIos, false));
        assert!(probe.ready_for_project(ProjectKind::DotnetIos, false));

        probe.bun_bin = Some(PathBuf::from("/usr/local/bin/bun"));
        assert!(probe.ready_for_project(ProjectKind::NitroUi, false));
        assert!(!probe.ready_for_project(ProjectKind::Expo, false));

        probe.node_bin = Some(PathBuf::from("/usr/local/bin/node"));
        assert!(probe.ready_for_project(ProjectKind::Expo, false));
        assert!(probe.ready_for_project(ProjectKind::BareReactNative, true));
    }

    #[cfg(unix)]
    #[test]
    fn forwards_xtoolbox_home_and_discovers_sdk_under_data_dir() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new().unwrap();
        let tb_home = dir.path().join("tb-home");
        let sdk = tb_home.join("data/sdks/darwin.artifactbundle");
        fs::create_dir_all(&sdk).unwrap();
        fs::write(sdk.join("swift-sdk.json"), "{}").unwrap();

        let fake_tb = dir.path().join("xtoolbox");
        let fake_tool = dir.path().join("real-tool");
        fs::write(&fake_tool, "#!/bin/sh\n").unwrap();
        fs::write(
            &fake_tb,
            format!(
                "#!/bin/sh\nif [ \"$XTOOLBOX_HOME\" = \"{}\" ]; then printf '{{\"path\":\"{}\"}}\\n'; else exit 1; fi\n",
                tb_home.display(),
                fake_tool.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&fake_tb, fs::Permissions::from_mode(0o755)).unwrap();

        let env = EnvSnapshot {
            xtoolbox_home: Some(tb_home.clone()),
            xtoolbox_data_dir: Some(tb_home.join("data")),
            ..EnvSnapshot::default()
        };
        assert_eq!(
            query_xtoolbox_which(&fake_tb, "xtool", &env),
            Some(fake_tool)
        );
        let mut issues = Vec::new();
        assert!(locate_darwin_sdk(&env, &mut issues, HostPlatform::Linux).is_none());
        assert_ne!(issues, Vec::<String>::new());
    }
}
