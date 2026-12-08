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
use xdev_core::model::HostPlatform;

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

/// Immutable snapshot of relevant process environment variables passed explicitly to runtime code.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvSnapshot {
    /// `PATH` variable value.
    pub path: String,
    /// `HOME` directory path.
    pub home: Option<PathBuf>,
    /// Optional `XTOOLBOX_HOME` override.
    pub xtoolbox_home: Option<PathBuf>,
    /// Optional `REACT_NATIVE_PACKAGER_HOSTNAME` override.
    pub packager_hostname: Option<String>,
    /// Optional `XDEV_EXCLUDE_EXPO` comma-separated exclusion override.
    pub exclude_expo: Option<String>,
    /// Optional `XDEV_BUILD_DIR` override (defaults to `<project_dir>/.xdev/build`).
    pub xdev_build_dir: Option<PathBuf>,
    /// Optional `XDEV_CACHE_DIR` override for shared Maven / framework downloads.
    pub xdev_cache_dir: Option<PathBuf>,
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
    /// Discovered Darwin SDK bundle details.
    pub darwin_sdk: Option<DarwinSdkInfo>,
    /// System `ruby` binary path (used only for legacy `.podspec` pods).
    pub ruby_bin: Option<PathBuf>,
    /// Node.js binary path.
    pub node_bin: Option<PathBuf>,
    /// Bun binary path (used by NitroUI in Stage 3).
    pub bun_bin: Option<PathBuf>,
    /// Whether `/var/run/usbmuxd` exists for USB device access and reverse tunneling.
    pub usbmuxd_available: bool,
    /// Actionable diagnostic warnings or blockers.
    pub issues: Vec<String>,
}

impl ToolchainProbe {
    /// Returns `true` when all Linux Expo build prerequisites are present with zero blockers.
    #[must_use]
    pub fn ready_for_linux_build(&self) -> bool {
        self.swift_bin.is_some()
            && self.swift_cpp_include.is_some()
            && self.xtool_bin.is_some()
            && self.darwin_sdk.is_some()
            && self.ruby_bin.is_some()
            && self.node_bin.is_some()
    }
}

/// Probes the local toolchain using only the supplied [`EnvSnapshot`] (no ambient env reads).
#[must_use]
pub fn probe_toolchain(host: HostPlatform, env: &EnvSnapshot) -> ToolchainProbe {
    let mut issues = Vec::new();
    let search_dirs = build_search_dirs(env);

    let swift_bin = find_swift_binary(&search_dirs, env.home.as_deref());
    let (swift_version, swift_cpp_include) = if let Some(bin) = &swift_bin {
        inspect_swift_toolchain(bin, &mut issues)
    } else {
        if host == HostPlatform::Linux {
            issues.push(
                "swift toolchain not found on PATH or mise; install Swift 6.4+ (e.g. via xtoolbox)"
                    .to_owned(),
            );
        }
        (None, None)
    };

    let xtool_bin = find_in_dirs(&search_dirs, "xtool");
    let (xtool_version, xtool_meets_floor) = inspect_xtool(xtool_bin.as_deref(), host, &mut issues);

    let darwin_sdk = locate_darwin_sdk(env, &mut issues, host);
    let ruby_bin = find_in_dirs(&search_dirs, "ruby");
    if ruby_bin.is_none() && host == HostPlatform::Linux {
        issues.push(
            "system ruby not found (required for legacy .podspec pods without spm.config.json)"
                .to_owned(),
        );
    }
    let node_bin = find_in_dirs(&search_dirs, "node");
    if node_bin.is_none() {
        issues.push("node not found on PATH (required for Expo autolinking and Metro)".to_owned());
    }
    let bun_bin = find_in_dirs(&search_dirs, "bun");
    let usbmuxd_available = Path::new(DEFAULT_USBMUXD_SOCKET).exists();

    ToolchainProbe {
        host,
        swift_bin,
        swift_version,
        swift_cpp_include,
        xtool_bin,
        xtool_version,
        xtool_meets_floor,
        darwin_sdk,
        ruby_bin,
        node_bin,
        bun_bin,
        usbmuxd_available,
        issues,
    }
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

    let clang_rt_ios = find_clang_rt_ios(&swift_resources)?;
    let library_search_paths = triple
        .library_search_paths
        .iter()
        .map(|rel| bundle_root.join(rel))
        .collect();

    Ok(DarwinSdkInfo {
        bundle_root: bundle_root.to_path_buf(),
        toolset_swb_json,
        ld64_lld,
        sdk_root,
        swift_resources,
        sdk_version: settings.version,
        clang_rt_ios,
        library_search_paths,
    })
}

fn find_clang_rt_ios(swift_resources: &Path) -> Result<PathBuf, XdevError> {
    let clang_dir = swift_resources
        .parent()
        .unwrap_or(swift_resources)
        .join("clang");
    if clang_dir.is_dir()
        && let Ok(entries) = fs::read_dir(&clang_dir)
    {
        for entry in entries.flatten() {
            let candidate = entry
                .path()
                .join("lib")
                .join("darwin")
                .join("libclang_rt.ios.a");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(XdevError::new(
        ErrorCode::ProjectNotFound,
        format!(
            "Darwin SDK missing libclang_rt.ios.a under {}",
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
    if let Some(home) = &env.home {
        candidates.push(home.join(".swiftpm/swift-sdks/darwin.artifactbundle"));
    }
    if let Some(tb) = &env.xtoolbox_home {
        candidates.push(tb.join("sdks/darwin.artifactbundle"));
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
        issues.push("Darwin SDK bundle (~/.swiftpm/swift-sdks/darwin.artifactbundle) not found; run `xtool setup`".to_owned());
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
}
